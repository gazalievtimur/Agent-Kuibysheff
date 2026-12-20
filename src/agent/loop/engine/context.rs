use super::*;
use std::io::{self, Read, Seek, SeekFrom};

use cap_std::fs::{Dir, OpenOptions};

// UTF-8 needs at most four bytes per character. Read one extra byte to detect
// truncation without loading the rest of a potentially very large file.
const PINNED_MAX_BYTES: usize = PINNED_MAX_CHARS * 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextBeforeModelPayload {
    messages: Vec<ChatMessage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelAfterResponsePayload {
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunBeforeOutputPayload {
    result: String,
}

pub(super) fn decode_context_before_model(
    canonical: &[ChatMessage],
    payload: Value,
) -> Result<Vec<ChatMessage>, EventMcpError> {
    let mut transformed: ContextBeforeModelPayload =
        serde_json::from_value(payload).map_err(|error| EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: error.to_string(),
        })?;
    let Some(original_system) = canonical.first() else {
        return Err(EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: "canonical message list is empty".to_string(),
        });
    };
    let Some(transformed_system) = transformed.messages.first() else {
        return Err(EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: "messages must not be empty".to_string(),
        });
    };
    if !matches!(original_system.role, ChatRole::System)
        || !matches!(transformed_system.role, ChatRole::System)
        || transformed_system.content != original_system.content
    {
        return Err(EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: "the original system message must remain the first message unchanged"
                .to_string(),
        });
    }
    restore_attachments(canonical, &mut transformed.messages)?;
    Ok(transformed.messages)
}

fn restore_attachments(
    canonical: &[ChatMessage],
    transformed: &mut [ChatMessage],
) -> Result<(), EventMcpError> {
    let mut by_id = std::collections::BTreeMap::new();
    for message in canonical {
        for attachment in &message.attachments {
            if by_id
                .insert(attachment.id.clone(), attachment.clone())
                .is_some()
            {
                return Err(EventMcpError::InvalidPayload {
                    event: EventStage::ContextBeforeModel,
                    reason: format!("duplicate attachment id `{}`", attachment.id),
                });
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for message in transformed.iter_mut() {
        for attachment in &mut message.attachments {
            let Some(original) = by_id.get(&attachment.id) else {
                return Err(EventMcpError::InvalidPayload {
                    event: EventStage::ContextBeforeModel,
                    reason: format!("unknown attachment id `{}`", attachment.id),
                });
            };
            if !seen.insert(attachment.id.clone()) {
                return Err(EventMcpError::InvalidPayload {
                    event: EventStage::ContextBeforeModel,
                    reason: format!("duplicate attachment id `{}`", attachment.id),
                });
            }
            *attachment = original.clone();
        }
    }
    if seen.len() != by_id.len() {
        return Err(EventMcpError::InvalidPayload {
            event: EventStage::ContextBeforeModel,
            reason: "attachments must be preserved".to_string(),
        });
    }
    Ok(())
}

pub(super) fn verify_sent_attachments(
    home: &Path,
    messages: &[ChatMessage],
) -> Result<(), AgentError> {
    for message in messages {
        for attachment in &message.attachments {
            kbshff_attachments::verify(home, attachment)
                .map_err(|error| AgentError::Attachment(error.to_string()))?;
        }
    }
    Ok(())
}

pub(super) fn messages_for_event(messages: &[ChatMessage]) -> Value {
    let mut value = serde_json::to_value(messages).unwrap_or_else(|_| Value::Array(Vec::new()));
    if let Some(items) = value.as_array_mut() {
        for item in items {
            let Some(list) = item.get_mut("attachments").and_then(Value::as_array_mut) else {
                continue;
            };
            for attachment in list {
                if let Some(object) = attachment.as_object_mut() {
                    object.remove("storage_ref");
                }
            }
        }
    }
    json!({ "messages": value })
}

pub(super) fn decode_model_after_response(payload: Value) -> Result<String, EventMcpError> {
    serde_json::from_value::<ModelAfterResponsePayload>(payload)
        .map(|value| value.content)
        .map_err(|error| EventMcpError::InvalidPayload {
            event: EventStage::ModelAfterResponse,
            reason: error.to_string(),
        })
}

pub(super) fn decode_run_before_output(payload: Value) -> Result<String, EventMcpError> {
    serde_json::from_value::<RunBeforeOutputPayload>(payload)
        .map(|value| value.result)
        .map_err(|error| EventMcpError::InvalidPayload {
            event: EventStage::RunBeforeOutput,
            reason: error.to_string(),
        })
}

pub(super) fn upsert_pinned_message(messages: &mut Vec<ChatMessage>, text: &str) {
    let message = ChatMessage::new(ChatRole::User, text.to_string());
    if messages.len() > HISTORY_PREFIX_LEN
        && messages[HISTORY_PREFIX_LEN]
            .content
            .as_ref()
            .starts_with(PINNED_HEADER)
    {
        messages[HISTORY_PREFIX_LEN] = message;
    } else {
        messages.insert(HISTORY_PREFIX_LEN, message);
    }
}

pub(super) async fn load_pinned_message(
    home: &Path,
    files: &[String],
    cancel: &RunCancel,
) -> io::Result<String> {
    let home = home.to_path_buf();
    let files = files.to_vec();
    let cancel = cancel.clone();
    // cap-std has synchronous APIs. Keep path resolution and bounded reads off
    // Tokio workers; the caller can stop waiting when the run is cancelled.
    tokio::task::spawn_blocking(move || {
        let home = Dir::open_ambient_dir(home, cap_std::ambient_authority())?;
        load_pinned_from_dir(&home, &files, &cancel)
    })
    .await
    .map_err(io::Error::other)?
}

fn load_pinned_from_dir(home: &Dir, files: &[String], cancel: &RunCancel) -> io::Result<String> {
    let mut out = String::from(PINNED_HEADER);
    out.push('\n');
    for relative in files {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "run cancelled"));
        }
        out.push('\n');
        out.push_str("--- ");
        // A malformed or excessively long configured path must not defeat the
        // context budget, even when it fails before opening a file.
        out.extend(relative.chars().take(PINNED_MAX_CHARS));
        out.push_str(" ---\n");
        if out.chars().count() >= PINNED_MAX_CHARS {
            break;
        }
        if !is_safe_relative(relative) || relative.len() > PINNED_MAX_BYTES {
            out.push_str("(skipped: path must be relative and stay inside home)\n");
        } else {
            match read_pinned_file(home, relative) {
                Ok(text) => out.push_str(&text),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    out.push_str("(absent)\n");
                }
                Err(error) => {
                    // Report the kind, not an OS message that may expose the
                    // resolved target of a denied link outside home.
                    out.push_str(&format!("(unavailable: {})\n", error.kind()));
                }
            }
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if out.chars().count() >= PINNED_MAX_CHARS {
            break;
        }
    }
    Ok(truncate_chars(&out, PINNED_MAX_CHARS))
}

fn read_pinned_file(home: &Dir, relative: &str) -> io::Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        // A FIFO substituted for a file must not block opening indefinitely.
        options.custom_flags(libc::O_NONBLOCK);
    }
    // Resolution is relative to an open directory capability, including every
    // symlink component. No canonicalize-then-open race can escape home.
    let mut file = home.open_with(relative, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pinned path is not a regular file",
        ));
    }
    if metadata.len() <= PINNED_MAX_BYTES as u64 {
        return read_pinned_prefix(file);
    }
    // Keep the same head/tail context as truncate_chars without reading the
    // middle of a large file. Both windows share the fixed byte budget.
    let window = (PINNED_MAX_BYTES / 2) as u64;
    let mut head = Vec::new();
    (&mut file).take(window).read_to_end(&mut head)?;
    file.seek(SeekFrom::End(-(window as i64)))?;
    let mut tail = Vec::new();
    file.take(window).read_to_end(&mut tail)?;
    // The tail can start inside a UTF-8 code point (at most three continuation
    // bytes). Other invalid UTF-8 still produces an explicit read error.
    let start = tail
        .iter()
        .take(3)
        .take_while(|byte| (**byte & 0xc0) == 0x80)
        .count();
    drop(tail.drain(..start));
    let tail = decode_pinned_bytes(tail, false)?;
    let head = decode_pinned_bytes(head, true)?;
    Ok(format!(
        "{head}\n...[pinned file byte limit reached]...\n{tail}"
    ))
}

fn read_pinned_prefix(reader: impl Read) -> io::Result<String> {
    let mut bytes = Vec::new();
    reader
        .take((PINNED_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > PINNED_MAX_BYTES;
    if truncated {
        bytes.truncate(PINNED_MAX_BYTES);
    }
    let mut text = decode_pinned_bytes(bytes, truncated)?;
    if truncated {
        text.push_str("\n...[pinned file byte limit reached]...\n");
    }
    Ok(text)
}

fn decode_pinned_bytes(mut bytes: Vec<u8>, allow_incomplete: bool) -> io::Result<String> {
    let valid_len = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        Err(error) if allow_incomplete && error.error_len().is_none() => error.valid_up_to(),
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
    };
    bytes.truncate(valid_len);
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(super) fn is_safe_relative(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return false;
    }
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

pub(super) fn initial_messages(
    prompt: &str,
    system_prompt: String,
    input_files_context: &str,
    available_tools: &[String],
    resume_messages: Option<Vec<ChatMessage>>,
    attachments: Vec<crate::provider::Attachment>,
    attachment_note: &str,
) -> Vec<ChatMessage> {
    let has_turn =
        !prompt.trim().is_empty() || !input_files_context.is_empty() || !attachments.is_empty();
    if let Some(mut messages) = resume_messages.filter(|messages| !messages.is_empty()) {
        apply_current_system_prompt(&mut messages, system_prompt);
        if has_turn {
            messages.push(user_turn(
                prompt,
                input_files_context,
                available_tools,
                attachments,
                attachment_note,
            ));
        }
        return messages;
    }
    vec![
        ChatMessage::new(ChatRole::System, system_prompt),
        user_turn(
            prompt,
            input_files_context,
            available_tools,
            attachments,
            attachment_note,
        ),
    ]
}

fn user_turn(
    prompt: &str,
    input_files_context: &str,
    available_tools: &[String],
    attachments: Vec<crate::provider::Attachment>,
    attachment_note: &str,
) -> ChatMessage {
    let mut text = build_user_message(prompt, input_files_context, available_tools);
    if !attachment_note.is_empty() {
        text.push_str("\n\n");
        text.push_str(attachment_note);
    }
    ChatMessage::with_attachments(ChatRole::User, text, attachments)
        .unwrap_or_else(|_| ChatMessage::new(ChatRole::User, ""))
}

pub(super) fn apply_current_system_prompt(messages: &mut Vec<ChatMessage>, system_prompt: String) {
    if let Some(first) = messages.first_mut() {
        if first.role == ChatRole::System {
            first.content = system_prompt.into();
            return;
        }
    }
    messages.insert(0, ChatMessage::new(ChatRole::System, system_prompt));
}

pub(super) fn build_user_message(
    prompt: &str,
    input_files_context: &str,
    available_tools: &[String],
) -> String {
    let attached_files = if input_files_context.is_empty() {
        "Attached input files: none".to_string()
    } else {
        format!("Attached input files (read-only context):\n{input_files_context}")
    };
    format!(
        "Goal: {prompt}\n\n{attached_files}\n\nAvailable tools: {tools}\n\nRespond with one JSON object. No markdown fences.\n\nRequired response shape:\n{{\"done\": bool, \"thought\": string, \"tool_calls\": [{{\"server\":\"home\", \"tool\":\"write\", \"arguments\": {{\"path\":\"out/file.md\", \"content\":\"file text\"}}}}], \"result\": string|null}}\n\n{agent_as_mcp}\n\nRules:\n- Use done=false and tool_calls while files still need to be written.\n- Use server=\"home\" for filesystem tools.\n- One home.write per turn.\n- Set done=true only after required files were written.\n- Never describe tool calls in plain text.",
        agent_as_mcp = AGENT_AS_MCP_BLOCK,
        tools = available_tools.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_read_stops_at_byte_budget() {
        let mut reader = io::Cursor::new(vec![b'a'; 1_000_000]);
        let text = read_pinned_prefix(&mut reader).expect("bounded prefix");
        assert_eq!(reader.position(), 48_001);
        assert!(text.contains("pinned file byte limit reached"));
        assert!(text.len() < 49_000);
    }

    #[test]
    fn pinned_read_accepts_utf8_cut_by_byte_budget() {
        let input = format!("{}😀tail", "a".repeat(47_999));
        let text = read_pinned_prefix(input.as_bytes()).expect("UTF-8 prefix");
        assert!(text.starts_with(&"a".repeat(47_999)));
        assert!(!text.contains('\u{fffd}'));
        assert!(text.contains("pinned file byte limit reached"));
    }

    #[test]
    fn pinned_read_reports_invalid_utf8() {
        let error = read_pinned_prefix(&b"invalid\xff"[..]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn pinned_errors_distinguish_missing_invalid_and_directory() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(home.path().join("invalid"), [0xff]).expect("invalid UTF-8");
        std::fs::create_dir(home.path().join("directory")).expect("directory");
        let text = load_pinned_message(
            home.path(),
            &["missing".into(), "invalid".into(), "directory".into()],
            &RunCancel::new(),
        )
        .await
        .expect("context");
        assert_eq!(text.matches("(absent)").count(), 1);
        assert_eq!(text.matches("(unavailable:").count(), 2);
    }

    #[tokio::test]
    async fn pinned_invalid_paths_and_large_files_respect_context_budget() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(home.path().join("large"), "界".repeat(100_000)).expect("large file");
        for files in [
            vec!["../outside".to_string(); 1_000],
            vec!["x".repeat(100_000)],
            vec!["large".into()],
        ] {
            let text = load_pinned_message(home.path(), &files, &RunCancel::new())
                .await
                .expect("context");
            assert!(text.chars().count() <= 12_000);
            assert!(text.contains("truncated for model context"));
        }
    }

    #[tokio::test]
    async fn pinned_read_observes_cancellation() {
        let home = tempfile::tempdir().expect("home");
        let cancel = RunCancel::new();
        cancel.cancel();
        let error = load_pinned_message(home.path(), &["missing".into()], &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[tokio::test]
    async fn pinned_large_file_keeps_head_and_tail_with_utf8_window_boundaries() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(
            home.path().join("memory"),
            format!("HEAD_MARKER{}TAIL_MARKER", "😀".repeat(100_000)),
        )
        .expect("memory");
        let text = load_pinned_message(home.path(), &["memory".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(text.contains("HEAD_MARKER"));
        assert!(text.contains("TAIL_MARKER"));
        assert!(!text.contains('\u{fffd}'));
        assert!(text.chars().count() <= 12_000);
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn pinned_directory_link_cannot_escape_home() {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        let outside = root.path().join("outside");
        std::fs::create_dir(&home).expect("home");
        std::fs::create_dir(&outside).expect("outside");
        std::fs::write(outside.join("secret"), "OUTSIDE_HOME_SECRET").expect("secret");
        let link = home.join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).expect("directory symlink");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Junctions work without the administrator privilege needed by
            // Windows symlinks. Keep the helper window hidden (CREATE_NO_WINDOW).
            let output = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile", "-NonInteractive", "-Command",
                    "New-Item -ItemType Junction -Path $env:PINNED_TEST_LINK -Target $env:PINNED_TEST_TARGET -ErrorAction Stop | Out-Null",
                ])
                .env("PINNED_TEST_LINK", &link)
                .env("PINNED_TEST_TARGET", &outside)
                .creation_flags(0x0800_0000)
                .output()
                .expect("create junction");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let text = load_pinned_message(&home, &["escape/secret".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(!text.contains("OUTSIDE_HOME_SECRET"), "{text}");
        assert!(text.contains("(unavailable:"), "{text}");
        assert!(!text.contains(&outside.display().to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_file_link_cannot_escape_home() {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        std::fs::create_dir(&home).expect("home");
        std::fs::write(root.path().join("secret"), "OUTSIDE_HOME_SECRET").expect("secret");
        std::os::unix::fs::symlink("../secret", home.join("escape")).expect("file symlink");
        let text = load_pinned_message(&home, &["escape".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(!text.contains("OUTSIDE_HOME_SECRET"));
        assert!(text.contains("(unavailable:"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_relative_link_inside_home_remains_readable() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(home.path().join("memory"), "remember this").expect("memory");
        std::os::unix::fs::symlink("memory", home.path().join("link")).expect("internal link");
        let text = load_pinned_message(home.path(), &["link".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(text.contains("remember this"));
    }

    #[cfg(unix)]
    #[test]
    fn pinned_open_directory_stays_anchored_when_home_is_replaced() {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        let outside = root.path().join("outside");
        std::fs::create_dir(&home).expect("home");
        std::fs::create_dir(&outside).expect("outside");
        std::fs::write(home.join("memory"), "INSIDE_HOME").expect("memory");
        std::fs::write(outside.join("memory"), "OUTSIDE_HOME_SECRET").expect("secret");
        let dir = Dir::open_ambient_dir(&home, cap_std::ambient_authority()).expect("open home");
        std::fs::rename(&home, root.path().join("original-home")).expect("rename home");
        std::os::unix::fs::symlink(&outside, &home).expect("replace home with link");
        let text = load_pinned_from_dir(&dir, &["memory".into()], &RunCancel::new())
            .expect("anchored context");
        assert!(text.contains("INSIDE_HOME"));
        assert!(!text.contains("OUTSIDE_HOME_SECRET"));
    }
}
