//! HTTP upload, download, and delete for agent-home attachments.

use std::collections::BTreeSet;
use std::path::Path;

use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kbshff_attachments::{Attachment, AttachmentError};
use serde_json::{json, Value};

use crate::api::{err, reject_missing_studio_header, studio_header_ok};
use crate::jobs::{agent_home, default_chat_history_path};
use crate::server::StudioState;

const INLINE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

pub(crate) async fn upload_attachment(
    State(state): State<StudioState>,
    headers: HeaderMap,
    AxumPath(agent_id): AxumPath<String>,
    mut multipart: Multipart,
) -> Response {
    if !studio_header_ok(&headers) {
        return reject_missing_studio_header();
    }
    let home = match agent_home(&state.project_root, &agent_id) {
        Ok(home) => home,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    if !state.jobs.begin_upload(&agent_id).await {
        return err(StatusCode::TOO_MANY_REQUESTS, "too many attachment uploads");
    }
    let result = receive_upload(&state, &home, &agent_id, &mut multipart).await;
    state.jobs.end_upload(&agent_id).await;
    match result {
        Ok(body) => (StatusCode::CREATED, Json(body)).into_response(),
        Err(response) => response,
    }
}

async fn receive_upload(
    state: &StudioState,
    home: &Path,
    agent_id: &str,
    multipart: &mut Multipart,
) -> Result<Value, Response> {
    let history = default_chat_history_path(&state.project_root, agent_id)
        .map_err(|message| err(StatusCode::BAD_REQUEST, message))?;
    let active = state.jobs.active_attachment_ids().await;
    let _ = kbshff_attachments::sweep(home, &history, &active, std::time::SystemTime::now());
    let mut display_name = None;
    let mut writer = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|error| err(StatusCode::BAD_REQUEST, error.to_string()))?
    {
        let field_name = field.name().map(str::to_string);
        match field_name.as_deref() {
            Some("name") => {
                display_name = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| err(StatusCode::BAD_REQUEST, error.to_string()))?,
                );
            }
            Some("file") => {
                let file_name = field.file_name().map(str::to_string);
                let name = display_name
                    .clone()
                    .or_else(|| file_name.clone())
                    .unwrap_or_else(|| "file".to_string());
                let mut upload = kbshff_attachments::AttachmentWriter::begin(home, &name)
                    .map_err(attachment_response)?;
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|error| err(StatusCode::BAD_REQUEST, error.to_string()))?
                {
                    upload.write_chunk(&chunk).map_err(attachment_response)?;
                }
                writer = Some(upload);
            }
            _ => {}
        }
    }
    let Some(upload) = writer else {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "multipart field `file` is required",
        ));
    };
    let saved = upload.finish().map_err(attachment_response)?;
    Ok(public_upload(agent_id, &saved))
}

pub(crate) async fn download_attachment(
    State(state): State<StudioState>,
    AxumPath((agent_id, attachment_id)): AxumPath<(String, String)>,
) -> Response {
    let home = match agent_home(&state.project_root, &agent_id) {
        Ok(home) => home,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let (attachment, bytes) = match load_bytes(&home, &attachment_id) {
        Ok(value) => value,
        Err(error) => return attachment_response(error),
    };
    let inline = INLINE_TYPES.contains(&attachment.media_type.as_str());
    let content_type = if inline {
        attachment.media_type.clone()
    } else {
        "application/octet-stream".to_string()
    };
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(value) = HeaderValue::from_str(&content_disposition(&attachment.name, inline)) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

pub(crate) async fn delete_attachment(
    State(state): State<StudioState>,
    headers: HeaderMap,
    AxumPath((agent_id, attachment_id)): AxumPath<(String, String)>,
) -> Response {
    if !studio_header_ok(&headers) {
        return reject_missing_studio_header();
    }
    let home = match agent_home(&state.project_root, &agent_id) {
        Ok(home) => home,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let history = match default_chat_history_path(&state.project_root, &agent_id) {
        Ok(path) => path,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let referenced = if history.exists() {
        match std::fs::read(&history).and_then(|bytes| {
            kbshff_attachments::referenced_ids(&bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        }) {
            Ok(ids) => ids,
            Err(_) => return err(StatusCode::CONFLICT, "chat history could not be read"),
        }
    } else {
        BTreeSet::new()
    };
    let active = state.jobs.active_attachment_ids().await;
    match kbshff_attachments::delete_unbound(&home, &attachment_id, &referenced, &active) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(error) => attachment_response(error),
    }
}

pub(crate) fn message_attachments(message: &Value, home: &Path) -> Vec<Value> {
    let Some(list) = message.get("attachments").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            let available = kbshff_attachments::load_ready(home, id).is_ok();
            Some(json!({
                "id": id,
                "name": item.get("name").and_then(Value::as_str).unwrap_or("file"),
                "media_type": item.get("media_type").and_then(Value::as_str).unwrap_or("application/octet-stream"),
                "size_bytes": item.get("size_bytes").and_then(Value::as_u64).unwrap_or(0),
                "kind": item.get("kind").and_then(Value::as_str).unwrap_or("binary"),
                "available": available,
            }))
        })
        .collect()
}

fn load_bytes(home: &Path, id: &str) -> Result<(Attachment, Vec<u8>), AttachmentError> {
    let attachment = kbshff_attachments::load_ready(home, id)?;
    let bytes = kbshff_attachments::read_verified(home, &attachment)?;
    Ok((attachment, bytes))
}

fn public_upload(agent_id: &str, attachment: &Attachment) -> Value {
    let info = attachment.info(true);
    json!({
        "id": info.id,
        "name": info.name,
        "media_type": info.media_type,
        "size_bytes": info.size_bytes,
        "kind": info.kind,
        "url": format!("/api/agents/{}/attachments/{}", encode_path(agent_id), encode_path(&attachment.id)),
    })
}

fn encode_path(value: &str) -> String {
    urlencoding_min(value)
}

fn urlencoding_min(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn content_disposition(name: &str, inline: bool) -> String {
    let kind = if inline { "inline" } else { "attachment" };
    let fallback: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for byte in name.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn attachment_response(error: AttachmentError) -> Response {
    let status = match &error {
        AttachmentError::NotFound(_) => StatusCode::NOT_FOUND,
        AttachmentError::InUse(_) | AttachmentError::Busy => StatusCode::CONFLICT,
        AttachmentError::Quota { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        AttachmentError::Size(message)
            if message.contains("exceeds") || message.contains("limit") =>
        {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        AttachmentError::Size(_) | AttachmentError::Invalid(_) | AttachmentError::ReparsePoint => {
            StatusCode::BAD_REQUEST
        }
        AttachmentError::Integrity { .. } | AttachmentError::Io { .. } => StatusCode::BAD_REQUEST,
    };
    err(status, error.to_string())
}
