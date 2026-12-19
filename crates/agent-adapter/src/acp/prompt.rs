//! ACP v1 prompt content blocks and bounded attachment validation.
use super::Result;
use serde_json::{Value, json};

pub const MAX_PROMPT_BYTES: usize = 65_536;
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_IMAGE_BASE64_BYTES: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;
pub const MAX_IMAGES_PER_PROMPT: usize = 8;
pub const MAX_ATTACHMENTS_PER_PROMPT: usize = 16;
pub const MAX_RESOURCE_TEXT_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptAttachment {
    Image {
        name: String,
        mime_type: String,
        data: String,
    },
    ResourceLink {
        uri: String,
        name: String,
        mime_type: Option<String>,
        description: Option<String>,
    },
    TextResource {
        uri: String,
        text: String,
        mime_type: Option<String>,
    },
}

impl PromptAttachment {
    pub fn label(&self) -> &str {
        match self {
            Self::Image { name, .. } | Self::ResourceLink { name, .. } => name,
            Self::TextResource { uri, .. } => uri,
        }
    }
}

/// Detect raster image MIME type from file header bytes.
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Build a validated, base64-encoded image attachment from raw bytes.
pub fn encode_image_attachment(name: String, bytes: &[u8]) -> Result<PromptAttachment> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err("Image must be between 1 byte and 5 MiB");
    }
    let mime_type = detect_image_mime(bytes)
        .ok_or("Unsupported image format (PNG, JPEG, GIF or WebP required)")?;
    Ok(PromptAttachment::Image {
        name: name.chars().take(120).collect(),
        mime_type: mime_type.to_owned(),
        data: base64_encode(bytes),
    })
}

/// Standard RFC 4648 base64 encoding without line breaks.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(super) fn validate_prompt(text: &str, attachments: &[PromptAttachment]) -> Result<()> {
    if text.len() > MAX_PROMPT_BYTES {
        return Err("Enter a prompt up to 64 KiB");
    }
    if text.trim().is_empty() && attachments.is_empty() {
        return Err("Enter a prompt up to 64 KiB");
    }
    if attachments.len() > MAX_ATTACHMENTS_PER_PROMPT {
        return Err("Too many attachments (maximum 16)");
    }
    let mut images = 0usize;
    for attachment in attachments {
        match attachment {
            PromptAttachment::Image {
                mime_type, data, ..
            } => {
                images += 1;
                if images > MAX_IMAGES_PER_PROMPT {
                    return Err("Too many images (maximum 8)");
                }
                if !matches!(
                    mime_type.as_str(),
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                ) {
                    return Err("Unsupported image MIME type");
                }
                if data.is_empty() || data.len() > MAX_IMAGE_BASE64_BYTES {
                    return Err("Image attachment exceeds 5 MiB limit");
                }
            }
            PromptAttachment::ResourceLink {
                uri,
                name,
                description,
                ..
            } => {
                if uri.trim().is_empty() || uri.len() > 2048 || name.trim().is_empty() {
                    return Err("Invalid resource link attachment");
                }
                if description.as_deref().is_some_and(|d| d.len() > 1024) {
                    return Err("Resource link description is too long");
                }
            }
            PromptAttachment::TextResource { uri, text, .. } => {
                if uri.trim().is_empty() || uri.len() > 2048 || text.len() > MAX_RESOURCE_TEXT_BYTES
                {
                    return Err("Invalid or oversized text resource attachment");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn to_wire_blocks(text: String, attachments: Vec<PromptAttachment>) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(attachments.len() + 1);
    if !text.trim().is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    for attachment in attachments {
        match attachment {
            PromptAttachment::Image {
                mime_type, data, ..
            } => {
                blocks.push(json!({
                    "type": "image",
                    "mimeType": mime_type,
                    "data": data,
                }));
            }
            PromptAttachment::ResourceLink {
                uri,
                name,
                mime_type,
                description,
            } => {
                let mut obj = json!({
                    "type": "resource_link",
                    "uri": uri,
                    "name": name,
                });
                if let Some(mime) = mime_type {
                    obj["mimeType"] = json!(mime);
                }
                if let Some(desc) = description {
                    obj["description"] = json!(desc);
                }
                blocks.push(obj);
            }
            PromptAttachment::TextResource {
                uri,
                text,
                mime_type,
            } => {
                let mut resource = json!({
                    "uri": uri,
                    "text": text,
                });
                if let Some(mime) = mime_type {
                    resource["mimeType"] = json!(mime);
                }
                blocks.push(json!({
                    "type": "resource",
                    "resource": resource,
                }));
            }
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64_and_detects_image_mime() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");

        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 1];
        let attachment = encode_image_attachment("shot.png".into(), &png).expect("png");
        assert!(matches!(
            attachment,
            PromptAttachment::Image { mime_type, .. } if mime_type == "image/png"
        ));
        assert!(encode_image_attachment("bad.bin".into(), b"not-an-image").is_err());
    }

    #[test]
    fn validates_limits_and_serializes_wire_blocks() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1];
        let image = encode_image_attachment("a.png".into(), &png).expect("png");
        let link = PromptAttachment::ResourceLink {
            uri: "file:///tmp/notes.md".into(),
            name: "notes.md".into(),
            mime_type: Some("text/markdown".into()),
            description: Some("Draft".into()),
        };
        let resource = PromptAttachment::TextResource {
            uri: "mera://board/selection".into(),
            text: "Item 1".into(),
            mime_type: Some("text/plain".into()),
        };
        validate_prompt("", std::slice::from_ref(&image)).expect("image-only prompt valid");
        assert!(validate_prompt("   ", &[]).is_err());
        assert!(validate_prompt("hi", &vec![image.clone(); MAX_IMAGES_PER_PROMPT + 1]).is_err());

        let blocks = to_wire_blocks("Look".into(), vec![image, link, resource]);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        assert_eq!(blocks[2]["type"], "resource_link");
        assert_eq!(blocks[2]["uri"], "file:///tmp/notes.md");
        assert_eq!(blocks[3]["type"], "resource");
        assert_eq!(blocks[3]["resource"]["uri"], "mera://board/selection");
    }
}
