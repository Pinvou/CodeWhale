//! Canonical action-based wrapper for web tools.
//!
//! The model sees one tool: `Web` with an `action` parameter
//! (search | fetch | wait). The per-action legacy execution aliases were
//! removed in v0.9.3.

use async_trait::async_trait;
use serde_json::{Value, json};

use super::canonical_action::required_action;
use super::dev_server_readiness::WaitForDevServerTool;
use super::fetch_url::FetchUrlTool;
use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
};
use super::web_search::WebSearchTool;

pub struct WebTool {
    name: &'static str,
    forced_action: Option<&'static str>,
}

impl WebTool {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            forced_action: None,
        }
    }

    const ACTIONS: &'static [&'static str] = &["search", "fetch", "wait"];

    /// Policy-side resolution: approval and parallel-safety predicates cannot
    /// fail, so a missing action resolves to the most conservative answer.
    /// Execution does not share this fallback — see `required_action`.
    fn resolve_action<'a>(&self, input: &'a Value) -> &'a str {
        self.forced_action.unwrap_or_else(|| {
            input
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("search")
        })
    }

    fn required_action(&self, input: &Value) -> Result<String, ToolError> {
        if let Some(forced) = self.forced_action {
            return Ok(forced.to_string());
        }
        required_action(input, self.name, Self::ACTIONS)
    }

    fn strip_action(&self, input: Value) -> Result<Value, ToolError> {
        let mut input = input;
        if let Some(obj) = input.as_object_mut() {
            obj.remove("action");
            Ok(input)
        } else {
            Err(ToolError::invalid_input("Web tool input must be an object"))
        }
    }
}

#[async_trait]
impl ToolSpec for WebTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn model_visible(&self) -> bool {
        self.name == "Web"
    }

    fn description(&self) -> &'static str {
        "Search the web, fetch a known URL, or wait for a local dev server. Prefer fetch for a canonical URL and search when the source is unknown. search/fetch are network-policy aware; wait only reaches loopback and does not evaluate network policy."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["search", "fetch", "wait"],
                    "description": "Action to perform"
                },
                "query": {
                    "type": "string",
                    "description": "Search query (action=search)"
                },
                "q": {
                    "type": "string",
                    "description": "Search query alias (action=search)"
                },
                "search_query": {
                    "type": "array",
                    "description": "Advanced search query array (action=search)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "q": { "type": "string" },
                            "query": { "type": "string" },
                            "max_results": { "type": "integer" },
                            "recency": {
                                "oneOf": [
                                    { "type": "string", "enum": ["day", "week", "month", "year"] },
                                    { "type": "integer", "minimum": 1, "maximum": 3650 }
                                ]
                            },
                            "domains": { "type": "array", "items": { "type": "string" } },
                            "locale": {
                                "type": "string",
                                "description": "BCP 47-style result locale tag such as zh-CN or ja-JP"
                            }
                        }
                    }
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum search results (action=search; 1-25, default 10)"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Timeout in milliseconds (action=search, fetch, or wait; default 15000 for search and fetch, 30000 for wait; hard-caps at 60000 for search, 300000 for fetch, and 120000 for wait)"
                },
                "recency": {
                    "oneOf": [
                        { "type": "string", "enum": ["day", "week", "month", "year"] },
                        { "type": "integer", "minimum": 1, "maximum": 3650 }
                    ],
                    "description": "Requested freshness window (action=search)"
                },
                "domains": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Restrict search results to domains (action=search)"
                },
                "locale": {
                    "type": "string",
                    "description": "Requested result locale as a BCP 47-style tag such as zh-CN or ja-JP (action=search); malformed values are ignored and backends that cannot honor the region report it as degraded"
                },
                "url": {
                    "type": "string",
                    "description": "URL to fetch (action=fetch) or healthcheck URL (action=wait). Loopback and private-address targets are refused for fetch; only action=wait may reach loopback."
                },
                "format": {
                    "type": "string",
                    "enum": ["text", "markdown", "raw"],
                    "description": "Post-processing for fetched response (action=fetch)"
                },
                "max_bytes": {
                    "type": "integer",
                    "description": "Truncate fetched response after this many bytes (action=fetch)"
                },
                "fields": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional JSONPath projections for JSON responses (action=fetch). Supports $, .field, [index], [*], and ['field']; for example $.items[*].name. Recursive descent (..) and filters are not supported; returns matches under fields."
                },
                "host": {
                    "type": "string",
                    "description": "Loopback host to poll (action=wait)"
                },
                "port": {
                    "type": "integer",
                    "description": "TCP port to wait for (action=wait). action=wait requires `port`; the `url` port must match and the host must be loopback."
                },
                "poll_interval_ms": {
                    "type": "integer",
                    "description": "Delay between readiness probes in milliseconds (action=wait)"
                }
            },
            "required": ["action"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Network]
    }

    fn approval_requirement_for(&self, _input: &Value) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn is_read_only_for(&self, _input: &Value) -> bool {
        true
    }

    fn supports_parallel_for(&self, input: &Value) -> bool {
        self.resolve_action(input) == "search"
    }

    fn starts_detached_for(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let action = self.required_action(&input)?;
        let input = self.strip_action(input)?;

        match action.as_str() {
            "search" => WebSearchTool.execute(input, context).await,
            "fetch" => FetchUrlTool.execute(input, context).await,
            "wait" => WaitForDevServerTool.execute(input, context).await,
            other => Err(ToolError::invalid_input(format!(
                "Unknown Web action \"{other}\"; nothing was run. Pass one of: {}.",
                Self::ACTIONS.join(", ")
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    async fn err(input: Value) -> String {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        WebTool::new("Web")
            .execute(input, &ctx)
            .await
            .expect_err("call must be refused")
            .to_string()
    }

    /// `Web{url: ...}` meant `fetch`; defaulting turned it into a search.
    #[tokio::test]
    async fn missing_action_does_not_silently_search() {
        let message = err(json!({"url": "https://example.com"})).await;
        assert!(message.contains("requires an `action`"), "{message}");
        assert!(message.contains("nothing was run"), "{message}");
        assert!(message.contains("search, fetch, wait"), "{message}");
    }

    #[tokio::test]
    async fn unknown_action_names_the_actions_that_dispatch() {
        let message = err(json!({"action": "get", "url": "https://example.com"})).await;
        assert!(message.contains("get"), "{message}");
        assert!(message.contains("search, fetch, wait"), "{message}");
    }

    #[test]
    fn advertised_actions_match_the_actions_that_dispatch() {
        let schema = WebTool::new("Web").input_schema();
        let advertised: Vec<&str> = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .map(|value| value.as_str().expect("string"))
            .collect();
        assert_eq!(advertised, WebTool::ACTIONS);
    }

    #[test]
    fn strict_mode_fails_the_web_tool_closed_by_name() {
        // Every action runtime-requires a parameter the schema marks
        // optional (`search` a query, `fetch` a `url`, `wait` a `port`),
        // so after the optional-removal pass the tool would ship
        // `strict: true` callable only with `action` while the generic
        // removal note tells the model never to send exactly the values
        // every action needs — the update_goal/send_later class. The
        // pipeline fails the tool closed by name
        // (`STRICT_UNUSABLE_TOOLS`). Binding note: this census test DOES
        // bind the list entry. The schema's only `oneOf`s (root `recency`
        // and the one under `search_query` items) ride optional
        // properties, which the enforce pass removes wholesale before the
        // composition gate judges the enforced clone — so without the
        // `"Web"` entry the enforced shape is a flat `{action}` that
        // passes the gate, `prepare` flips true, and the asserts below go
        // red. (The literal membership pin in schema_sanitize.rs is a
        // second, independent binding; both must hold.)
        let tool = WebTool::new("Web");
        let schema = tool.input_schema();
        assert_eq!(schema["required"], json!(["action"]));
        assert!(schema["properties"]["query"].is_object());
        assert!(schema["properties"]["url"].is_object());
        assert!(schema["properties"]["port"].is_object());
        let mut tools = vec![crate::models::Tool {
            tool_type: None,
            name: tool.name().to_string(),
            description: tool.description().to_string(),
            input_schema: schema.clone(),
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
            strict_preparer_refusal: false,
        }];

        assert!(
            !crate::tools::schema_sanitize::prepare_tools_for_strict_mode(&mut tools),
            "Web must fail closed, not ship strict with only `action`"
        );
        assert_eq!(tools[0].strict, Some(false));
        assert_eq!(tools[0].input_schema, schema);
        assert_eq!(tools[0].description, tool.description());
    }
}
