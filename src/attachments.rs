//! Prompt text for attachments. Bytes and hashes stay out of this block.

use std::path::Path;

use kbshff_attachments::Attachment;

use crate::access::{HomeFsPolicy, PathOperation};

/// Describes attachments for the model without including file bytes.
#[must_use]
pub(crate) fn prompt_block(attachments: &[Attachment], policy: &HomeFsPolicy) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let mut lines = Vec::with_capacity(attachments.len().saturating_add(1));
    lines.push("Attachments:".to_string());
    for attachment in attachments {
        let readable = policy
            .read
            .allows_relative(Path::new(&attachment.storage_ref), PathOperation::Read)
            .is_ok();
        let access = if readable {
            "tool-read: yes"
        } else {
            "tool-read: no (home access policy does not grant read)"
        };
        lines.push(format!(
            "- {} ({}, {} bytes, {}) path: {} {access}",
            attachment.name,
            attachment.media_type,
            attachment.size_bytes,
            attachment.kind.as_str(),
            attachment.storage_ref
        ));
    }
    lines.join("\n")
}
