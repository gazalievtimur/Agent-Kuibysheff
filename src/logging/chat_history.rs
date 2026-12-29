use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::output::{StopReason, UsageReport};
use crate::provider::ChatMessage;

use super::LoggingError;

pub const CHAT_HISTORY_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize)]
pub struct ChatHistoryRecord {
    pub schema_version: u32,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageReport>,
}

#[derive(Debug, Deserialize)]
struct ChatHistoryResumeFile {
    schema_version: u32,
    messages: Vec<ChatMessage>,
}

impl ChatHistoryRecord {
    #[must_use]
    pub fn new(messages: Vec<ChatMessage>) -> Self {
        Self {
            schema_version: CHAT_HISTORY_SCHEMA_VERSION,
            messages,
            result: None,
            stop_reason: None,
            usage: None,
        }
    }

    #[must_use]
    pub fn with_run_output(mut self, output: &crate::output::RunOutput) -> Self {
        self.result = Some(output.result.clone());
        self.stop_reason = Some(output.stop_reason.clone());
        self.usage = Some(output.usage.clone());
        self
    }
}

/// Writes the compacted chat window to a JSON file.
///
/// # Errors
///
/// Returns [`LoggingError`] when the directory cannot be created or the file
/// cannot be written.
pub async fn write_chat_history(
    path: &Path,
    record: &ChatHistoryRecord,
) -> Result<(), LoggingError> {
    let path = path.to_path_buf();
    let record = record.clone();
    tokio::task::spawn_blocking(move || write_chat_history_sync(&path, &record))
        .await
        .map_err(|error| LoggingError::TaskJoin(error.to_string()))?
}

fn write_chat_history_sync(path: &Path, record: &ChatHistoryRecord) -> Result<(), LoggingError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|source| LoggingError::CreateDir {
                path: parent.display().to_string(),
                source,
            })?;
        }
    }

    let temp = temp_history_path(path);
    let file = std::fs::File::create(&temp).map_err(|source| LoggingError::WriteFile {
        path: temp.display().to_string(),
        source,
    })?;
    let mut writer = BufWriter::new(file);
    if let Err(error) = serde_json::to_writer_pretty(&mut writer, record) {
        drop(writer);
        let _ = std::fs::remove_file(&temp);
        return Err(LoggingError::Encode(error));
    }
    if let Err(source) = writer.flush().and_then(|()| writer.get_ref().sync_all()) {
        drop(writer);
        let _ = std::fs::remove_file(&temp);
        return Err(LoggingError::WriteFile {
            path: path.display().to_string(),
            source,
        });
    }
    drop(writer);
    if let Err(source) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(LoggingError::WriteFile {
            path: path.display().to_string(),
            source,
        });
    }
    Ok(())
}

fn temp_history_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("chat_history.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let temp_name = format!(".{name}.{}.{nanos}.tmp", std::process::id());
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    }
}

/// Loads messages from a previously written chat transcript.
///
/// # Errors
///
/// Returns [`LoggingError`] when the file cannot be read or the schema/messages are invalid.
pub async fn load_chat_history(path: &Path) -> Result<Vec<ChatMessage>, LoggingError> {
    let payload = tokio::fs::read(path)
        .await
        .map_err(|source| LoggingError::ReadFile {
            path: path.display().to_string(),
            source,
        })?;
    let record: ChatHistoryResumeFile =
        serde_json::from_slice(&payload).map_err(|source| LoggingError::InvalidChatHistory {
            path: path.display().to_string(),
            reason: source.to_string(),
        })?;
    if !matches!(record.schema_version, 2 | CHAT_HISTORY_SCHEMA_VERSION) {
        return Err(LoggingError::InvalidChatHistory {
            path: path.display().to_string(),
            reason: format!(
                "unsupported schema_version {} (expected {CHAT_HISTORY_SCHEMA_VERSION})",
                record.schema_version
            ),
        });
    }
    if record.messages.is_empty() {
        return Err(LoggingError::InvalidChatHistory {
            path: path.display().to_string(),
            reason: "messages is empty".to_string(),
        });
    }
    Ok(record.messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Attachment, AttachmentKind, ChatMessage, ChatRole};
    use kbshff_attachments::blob_rel;

    #[tokio::test]
    async fn write_chat_history_persists_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        let record = ChatHistoryRecord::new(vec![
            ChatMessage::new(ChatRole::System, "system"),
            ChatMessage::new(ChatRole::User, "hello"),
        ]);

        write_chat_history(&path, &record)
            .await
            .expect("write chat history");

        let contents = std::fs::read_to_string(&path).expect("read");
        assert!(contents.contains("\"role\": \"system\""));
        assert!(contents.contains("hello"));

        let loaded = load_chat_history(&path).await.expect("load chat history");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1].content.as_ref(), "hello");
    }

    fn sample_attachment() -> Attachment {
        Attachment {
            id: "att-0123456789abcdef0123456789abcdef".to_string(),
            name: "shot.png".to_string(),
            media_type: "image/png".to_string(),
            size_bytes: 4,
            kind: AttachmentKind::Image,
            storage_ref: blob_rel("att-0123456789abcdef0123456789abcdef"),
            sha256: "abcd".to_string(),
        }
    }

    #[tokio::test]
    async fn schema_v2_history_loads_without_attachments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        std::fs::write(
            &path,
            r#"{"schema_version":2,"messages":[{"role":"user","content":"hello"}]}"#,
        )
        .expect("write");
        let loaded = load_chat_history(&path).await.expect("load");
        assert!(loaded[0].attachments.is_empty());
        assert_eq!(loaded[0].content.as_ref(), "hello");
    }

    #[tokio::test]
    async fn schema_v3_round_trips_attachment_metadata_without_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        let record = ChatHistoryRecord::new(vec![ChatMessage::with_attachments(
            ChatRole::User,
            "",
            vec![sample_attachment()],
        )
        .expect("message")]);
        write_chat_history(&path, &record).await.expect("write");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"schema_version\": 3"));
        assert!(text.contains("shot.png"));
        assert!(!text.contains("base64"));
        let loaded = load_chat_history(&path).await.expect("load");
        assert_eq!(loaded[0].attachments[0].id, sample_attachment().id);
        assert!(loaded[0].content.is_empty());
    }

    #[tokio::test]
    async fn unknown_schema_version_names_the_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        std::fs::write(
            &path,
            r#"{"schema_version":9,"messages":[{"role":"user","content":"hello"}]}"#,
        )
        .expect("write");
        let err = load_chat_history(&path).await.expect_err("version");
        assert!(err.to_string().contains('9'));
    }

    #[tokio::test]
    async fn replacing_history_keeps_the_new_document() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        write_chat_history(
            &path,
            &ChatHistoryRecord::new(vec![ChatMessage::new(ChatRole::User, "old")]),
        )
        .await
        .expect("old");
        write_chat_history(
            &path,
            &ChatHistoryRecord::new(vec![ChatMessage::new(ChatRole::User, "new")]),
        )
        .await
        .expect("new");
        let loaded = load_chat_history(&path).await.expect("load");
        assert_eq!(loaded[0].content.as_ref(), "new");
        let temps = dir
            .path()
            .read_dir()
            .expect("dir")
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().contains(".tmp"));
        assert!(!temps);
    }

    #[tokio::test]
    async fn load_chat_history_rejects_empty_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        std::fs::write(&path, r#"{"schema_version":2,"messages":[]}"#).expect("write");
        let err = load_chat_history(&path).await.expect_err("empty messages");
        assert!(err.to_string().contains("empty"));
    }
}
