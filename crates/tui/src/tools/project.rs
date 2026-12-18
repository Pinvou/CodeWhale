//! Project mapping tool for understanding codebase structure.

use crate::utils::{is_key_file, project_tree_filtered, summarize_project_filtered};
use anyhow::Result;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    can_discover_path, optional_u64,
};

type DiscoveryFilter = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

pub struct ProjectMapTool;

#[derive(Debug, Serialize)]
struct ProjectMap {
    tree: String,
    summary: String,
    key_files: Vec<String>,
}

#[async_trait]
impl ToolSpec for ProjectMapTool {
    fn name(&self) -> &'static str {
        "project_map"
    }

    fn description(&self) -> &'static str {
        "Get a high-level map of the project structure, including key files and a tree view."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_depth": {
                    "type": "integer",
                    "description": "Maximum depth for the tree view (default: 3)."
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let max_depth = optional_u64(&input, "max_depth", 3)? as usize;
        let protected_transcripts = context.protected_subagent_transcripts();
        let host_path_policy = context.host_path_policy.clone();
        let filter: DiscoveryFilter = Arc::new(move |path: &Path| {
            can_discover_path(
                path,
                host_path_policy.as_ref(),
                protected_transcripts.as_deref(),
            )
        });
        let map = generate_project_map(
            &context.workspace,
            max_depth,
            context.follow_symlinks,
            filter,
        )?;
        ToolResult::json(&map).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

fn generate_project_map(
    root: &Path,
    max_depth: usize,
    follow_symlinks: bool,
    filter: DiscoveryFilter,
) -> Result<ProjectMap, ToolError> {
    let tree = project_tree_filtered(root, max_depth, follow_symlinks, {
        let filter = Arc::clone(&filter);
        move |path: &Path| filter(path)
    });
    let summary = summarize_project_filtered(root, {
        let filter = Arc::clone(&filter);
        move |path: &Path| filter(path)
    });

    // For key_files, we can just do a quick scan since summarize_project doesn't return them directly anymore
    let mut key_files = Vec::new();
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(follow_symlinks)
        .max_depth(Some(2))
        .filter_entry(move |entry| filter(entry.path()));
    let walker = builder.build();

    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|ft| ft.is_symlink()) && !follow_symlinks {
            continue;
        }
        if is_key_file(entry.path())
            && let Ok(rel) = entry.path().strip_prefix(root)
        {
            key_files.push(rel.to_string_lossy().to_string());
        }
    }

    Ok(ProjectMap {
        tree,
        summary,
        key_files,
    })
}
