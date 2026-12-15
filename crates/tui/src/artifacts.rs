//! Session-scoped artifact metadata.
//!
//! Large tool outputs are written under the owning session directory and saved
//! sessions keep a durable metadata index for resume/listing flows.

use std::io;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const ARTIFACTS_DIR_NAME: &str = "artifacts";

type SessionArtifactDirectory = fn(&str) -> Option<PathBuf>;
static HOST_SESSION_ARTIFACT_DIRECTORY: OnceLock<SessionArtifactDirectory> = OnceLock::new();

/// Let an embedding host reserve stable storage for its private session
/// namespaces. The resolver returns a full session directory. Returning None
/// keeps the embedded session on the ordinary CodeWhale layout.
pub fn set_host_session_artifact_directory(resolver: fn(&str) -> Option<PathBuf>) -> bool {
    HOST_SESSION_ARTIFACT_DIRECTORY.set(resolver).is_ok()
}

fn host_session_artifact_directory(session_id: &str) -> Option<PathBuf> {
    (HOST_SESSION_ARTIFACT_DIRECTORY.get()?)(session_id)
}

pub(crate) fn uses_host_session_artifacts(session_id: &str) -> bool {
    host_session_artifact_directory(session_id).is_some()
}

#[cfg(test)]
static TEST_ARTIFACT_SESSIONS_ROOT: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) static TEST_ARTIFACT_SESSIONS_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    ToolOutput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub id: String,
    pub kind: ArtifactKind,
    #[serde(default)]
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub created_at: DateTime<Utc>,
    pub byte_size: u64,
    pub preview: String,
    pub storage_path: PathBuf,
}

fn sanitize_id_component(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[must_use]
pub fn artifact_id_for_tool_call(tool_call_id: &str) -> String {
    format!("art_{}", sanitize_id_component(tool_call_id))
}

#[must_use]
pub fn session_artifact_relative_path(artifact_id: &str) -> PathBuf {
    PathBuf::from(ARTIFACTS_DIR_NAME).join(format!("{artifact_id}.txt"))
}

fn session_artifact_relative_path_with_extension(
    artifact_id: &str,
    extension: &str,
) -> io::Result<PathBuf> {
    let artifact_id = sanitize_id_component(artifact_id);
    let extension = extension.trim_start_matches('.').to_ascii_lowercase();
    if artifact_id.is_empty()
        || extension.is_empty()
        || !extension
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "artifact id and extension must contain safe ASCII characters",
        ));
    }
    Ok(PathBuf::from(ARTIFACTS_DIR_NAME).join(format!("{artifact_id}.{extension}")))
}

/// Current and legacy storage locations for session-owned artifacts, in write
/// preference order. Hosts can protect existing and future archives without
/// needing to know which layout the writer currently uses.
#[must_use]
pub fn session_artifact_storage_roots() -> Vec<PathBuf> {
    #[cfg(test)]
    if let Some(root) = TEST_ARTIFACT_SESSIONS_ROOT
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone()
    {
        return vec![root];
    }

    crate::config::effective_home_dir().map_or_else(Vec::new, |home| {
        vec![
            home.join(".codewhale").join("sessions"),
            home.join(".deepseek").join("sessions"),
        ]
    })
}

fn artifact_sessions_root() -> Option<PathBuf> {
    let mut roots = session_artifact_storage_roots().into_iter();
    let preferred = roots.next()?;
    if preferred.exists() {
        return Some(preferred);
    }
    Some(roots.find(|root| root.exists()).unwrap_or(preferred))
}

#[cfg(test)]
pub(crate) fn set_test_artifact_sessions_root(root: Option<PathBuf>) -> Option<PathBuf> {
    let mut guard = TEST_ARTIFACT_SESSIONS_ROOT
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    std::mem::replace(&mut *guard, root)
}

fn valid_artifact_path(session_id: &str, relative_path: &Path) -> bool {
    is_valid_session_id(session_id)
        && !relative_path.is_absolute()
        && !relative_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

fn session_artifact_write_path(session_id: &str, relative_path: &Path) -> Option<PathBuf> {
    if !valid_artifact_path(session_id, relative_path) {
        return None;
    }
    let directory = match host_session_artifact_directory(session_id) {
        Some(directory) if directory.is_absolute() => directory,
        Some(_) => return None,
        None => artifact_sessions_root()?.join(session_id),
    };
    Some(directory.join(relative_path))
}

/// Resolve the active layout first and then the previous locations for a
/// host-owned session. Standalone sessions keep the ordinary layout.
#[must_use]
pub(crate) fn session_artifact_read_paths(session_id: &str, relative_path: &Path) -> Vec<PathBuf> {
    if !valid_artifact_path(session_id, relative_path) {
        return Vec::new();
    }
    let mut paths: Vec<_> = session_artifact_write_path(session_id, relative_path)
        .into_iter()
        .collect();
    if uses_host_session_artifacts(session_id) {
        paths.extend(
            session_artifact_storage_roots()
                .into_iter()
                .map(|root| root.join(session_id).join(relative_path)),
        );
    }
    paths
}

#[must_use]
pub fn session_artifact_absolute_path(session_id: &str, relative_path: &Path) -> Option<PathBuf> {
    let mut paths = session_artifact_read_paths(session_id, relative_path).into_iter();
    let preferred = paths.next()?;
    if paths.len() == 0 || preferred.exists() {
        return Some(preferred);
    }
    Some(paths.find(|path| path.exists()).unwrap_or(preferred))
}

pub fn write_session_artifact(
    session_id: &str,
    artifact_id: &str,
    content: &str,
) -> io::Result<(PathBuf, PathBuf)> {
    let relative_path = session_artifact_relative_path(artifact_id);
    let absolute_path =
        session_artifact_write_path(session_id, &relative_path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not resolve session artifact path (missing home directory)",
            )
        })?;
    if let Some(parent) = absolute_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::utils::write_atomic(&absolute_path, content.as_bytes())?;
    Ok((absolute_path, relative_path))
}

/// Publish immutable session-owned bytes without replacing an earlier handle.
/// A duplicate replay with identical bytes is idempotent; a different payload
/// for the same relative path fails closed.
pub fn write_session_relative_immutable(
    session_id: &str,
    relative_path: &Path,
    content: &[u8],
) -> io::Result<PathBuf> {
    let absolute_path =
        session_artifact_write_path(session_id, relative_path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid session artifact path")
        })?;
    if let Some(existing) = session_artifact_absolute_path(session_id, relative_path)
        && existing.exists()
    {
        return if std::fs::read(&existing)? == content {
            Ok(existing)
        } else {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "immutable artifact handle already contains different bytes",
            ))
        };
    }
    if let Some(parent) = absolute_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp_path = absolute_path.with_file_name(format!(
        ".artifact.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let publish = (|| -> io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // The temporary inode must already be private before any payload
            // is written or published through the immutable hard link.
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        match std::fs::hard_link(&temp_path, &absolute_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if std::fs::read(&absolute_path)? == content {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "immutable artifact handle raced with different bytes",
                    ))
                }
            }
            Err(err) => Err(err),
        }
    })();
    let _ = std::fs::remove_file(&temp_path);
    publish?;
    Ok(absolute_path)
}

pub fn write_session_artifact_immutable(
    session_id: &str,
    artifact_id: &str,
    content: &[u8],
) -> io::Result<(PathBuf, PathBuf)> {
    let relative_path = session_artifact_relative_path(artifact_id);
    let absolute_path = write_session_relative_immutable(session_id, &relative_path, content)?;
    Ok((absolute_path, relative_path))
}

/// Write arbitrary fetched bytes into a session artifact with a validated
/// extension. Media fetches use this after magic-byte validation.
pub fn write_session_artifact_bytes(
    session_id: &str,
    artifact_id: &str,
    extension: &str,
    content: &[u8],
) -> io::Result<(PathBuf, PathBuf)> {
    let relative_path = session_artifact_relative_path_with_extension(artifact_id, extension)?;
    let absolute_path =
        session_artifact_write_path(session_id, &relative_path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not resolve session artifact path (missing home directory)",
            )
        })?;
    if let Some(parent) = absolute_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::utils::write_atomic(&absolute_path, content)?;
    Ok((absolute_path, relative_path))
}

fn preview_text(content: &str, max_chars: usize) -> String {
    let mut preview: String = content.chars().take(max_chars).collect();
    if content.chars().count() > max_chars {
        preview.push_str("...");
    }
    preview
}

pub fn record_tool_output_artifact(
    session_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    storage_path: impl Into<PathBuf>,
    content: &str,
) -> ArtifactRecord {
    let storage_path = storage_path.into();
    let byte_size = std::fs::metadata(&storage_path)
        .map(|metadata| metadata.len())
        .unwrap_or_else(|_| content.len() as u64);
    record_tool_output_artifact_with_size(
        session_id,
        tool_call_id,
        tool_name,
        storage_path,
        byte_size,
        &preview_text(content, 200),
    )
}

pub fn record_tool_output_artifact_with_size(
    session_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    storage_path: impl Into<PathBuf>,
    byte_size: u64,
    preview: &str,
) -> ArtifactRecord {
    ArtifactRecord {
        id: artifact_id_for_tool_call(tool_call_id),
        kind: ArtifactKind::ToolOutput,
        session_id: session_id.to_string(),
        tool_call_id: tool_call_id.to_string(),
        tool_name: tool_name.to_string(),
        created_at: Utc::now(),
        byte_size,
        preview: preview_text(preview, 200),
        storage_path: storage_path.into(),
    }
}

#[must_use]
pub fn format_artifact_relative_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

#[must_use]
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if bytes >= MIB {
        format!("{} MB", bytes.div_ceil(MIB))
    } else if bytes >= KIB {
        format!("{} KB", bytes.div_ceil(KIB))
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestArtifactSessionsRoot {
        prior: Option<PathBuf>,
    }

    impl Drop for TestArtifactSessionsRoot {
        fn drop(&mut self) {
            set_test_artifact_sessions_root(self.prior.take());
        }
    }

    fn set_test_sessions_root(root: PathBuf) -> TestArtifactSessionsRoot {
        TestArtifactSessionsRoot {
            prior: set_test_artifact_sessions_root(Some(root)),
        }
    }

    #[test]
    fn session_artifact_absolute_path_uses_test_sessions_root() {
        let _guard = TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _root = set_test_sessions_root(tmp.path().join("sessions"));
        assert_eq!(
            session_artifact_storage_roots(),
            vec![tmp.path().join("sessions")]
        );

        let path = session_artifact_absolute_path(
            "session-123",
            &PathBuf::from("artifacts").join("art_call-big.txt"),
        )
        .expect("path");

        assert_eq!(
            path,
            tmp.path()
                .join("sessions")
                .join("session-123")
                .join("artifacts")
                .join("art_call-big.txt")
        );
    }

    #[test]
    fn forkguard_host_private_artifacts_keep_existing_handles_and_use_protected_storage() {
        let _guard = TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let temporary = tempfile::tempdir().unwrap();
        let previous = temporary.path().join("sessions");
        let _root = set_test_sessions_root(previous.clone());
        let session = "host-private-fixture";
        let older = session_artifact_relative_path("earlier");
        let historical = previous.join(session).join(&older);
        std::fs::create_dir_all(historical.parent().unwrap()).unwrap();
        std::fs::write(&historical, b"saved receipt").unwrap();

        assert!(set_host_session_artifact_directory(|session| {
            if session != "host-private-fixture" {
                return None;
            }
            let previous = TEST_ARTIFACT_SESSIONS_ROOT
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            Some(
                previous
                    .as_ref()?
                    .parent()?
                    .join("host-private")
                    .join(session),
            )
        }));

        let (current, relative) =
            write_session_artifact_immutable(session, "current", b"new receipt").unwrap();
        assert_eq!(
            current,
            temporary
                .path()
                .join("host-private")
                .join(session)
                .join(&relative)
        );
        assert!(!previous.join(session).join(relative).exists());
        assert_eq!(
            session_artifact_absolute_path(session, &older),
            Some(historical.clone())
        );
        assert_eq!(
            write_session_relative_immutable(session, &older, b"saved receipt").unwrap(),
            historical
        );
        assert_eq!(
            write_session_relative_immutable(session, &older, b"replacement")
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        let (ordinary, _) =
            write_session_artifact_immutable("work-fixture", "current", b"work receipt").unwrap();
        assert!(ordinary.starts_with(previous));
    }

    #[test]
    fn binary_session_artifact_uses_validated_extension_and_exact_bytes() {
        let _guard = TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _root = set_test_sessions_root(tmp.path().join("sessions"));
        let bytes = b"\x89PNG\r\n\x1a\nfixture";

        let (absolute, relative) =
            write_session_artifact_bytes("session-123", "web/media", ".PNG", bytes)
                .expect("write binary artifact");

        assert_eq!(relative, PathBuf::from("artifacts/web_media.png"));
        assert_eq!(std::fs::read(absolute).unwrap(), bytes);
        assert!(write_session_artifact_bytes("session-123", "bad", "../png", bytes).is_err());
    }

    #[test]
    fn adaptive_evidence_publication_is_immutable_and_replay_safe() {
        let _guard = TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _root = set_test_sessions_root(tmp.path().join("sessions"));
        let relative = PathBuf::from("artifacts/art_call.txt");
        let bytes = b"first exact payload";

        let first = write_session_relative_immutable("session-a", &relative, bytes).unwrap();
        let replay = write_session_relative_immutable("session-a", &relative, bytes).unwrap();
        assert_eq!(first, replay);
        let err = write_session_relative_immutable("session-a", &relative, b"different")
            .expect_err("handle aliasing must fail");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(first).unwrap(), bytes);
    }

    #[test]
    fn adaptive_evidence_failed_publication_creates_no_handle() {
        let _guard = TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        let _root = set_test_sessions_root(sessions.clone());
        std::fs::create_dir_all(sessions.join("session-a")).unwrap();
        std::fs::write(sessions.join("session-a/artifacts"), b"block directory").unwrap();
        let relative = PathBuf::from("artifacts/art_failed.txt");

        assert!(write_session_relative_immutable("session-a", &relative, b"payload").is_err());
        assert!(!sessions.join("session-a/artifacts/art_failed.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn forkguard_immutable_artifacts_are_private_and_replay_safe() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = TEST_ARTIFACT_SESSIONS_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let _root = set_test_sessions_root(tmp.path().join("sessions"));
        let relative = PathBuf::from("artifacts/art_private.txt");
        let bytes = b"private complete output";
        let path = write_session_relative_immutable("private-session", &relative, bytes).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
            0
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            write_session_relative_immutable("private-session", &relative, bytes).unwrap(),
            path
        );
        assert!(
            write_session_relative_immutable("private-session", &relative, b"changed").is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }
}
