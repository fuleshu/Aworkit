//! MCP image content blocks are binary attachments, never transcript text.
//!
//! A server advertises an image as a base64 block beside its text. Left in the
//! JSON result, that base64 would be counted against the tool-output bound,
//! could truncate the whole envelope, and would be stored in durable history.
//! This projection decodes each image once into the profile image store,
//! replaces the block with an explicit attachment handle, and leaves a clear
//! placeholder when an image cannot be stored. The bytes never enter the
//! durable tool result or the model's text context; the vision request reads
//! them through the existing image store, which also prepares a reduced copy
//! for oversized originals.

use super::super::images::ChatImageStore;
use aworkit_capability_host::model_images::{
    ImageAttachmentV1, MAX_IMAGE_SOURCE_BYTES,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

const DEFAULT_IMAGE_LIMIT: usize = MAX_IMAGE_SOURCE_BYTES;

/// Replaces every MCP image block in `result.content` with a stored attachment
/// handle, or an explicit omitted-image placeholder. Text, structured content,
/// annotations and metadata are preserved. The function never returns an error:
/// one bad image must not fail an otherwise valid tool call.
pub(crate) fn project_image_blocks(result: &mut Value, images: &ChatImageStore) {
    project_image_blocks_with_limit(result, images, DEFAULT_IMAGE_LIMIT);
}

fn project_image_blocks_with_limit(result: &mut Value, images: &ChatImageStore, limit: usize) {
    let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    let mut ordinal = 0_usize;
    for block in content.iter_mut() {
        let Some(object) = block.as_object_mut() else {
            continue;
        };
        match object
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("image") => {
                ordinal += 1;
                sanitize_payload(object, "data", images, ordinal, limit);
            }
            Some("resource") => {
                let mime = object
                    .get("resource")
                    .and_then(|resource| resource.get("mimeType"))
                    .and_then(Value::as_str)
                    .map(str::to_ascii_lowercase);
                let has_blob = object
                    .get("resource")
                    .and_then(|resource| resource.get("blob"))
                    .is_some();
                let is_image = mime
                    .as_deref()
                    .is_some_and(|mime| mime.starts_with("image/"))
                    || (mime.is_none() && has_blob);
                if is_image
                    && let Some(resource) = object.get_mut("resource").and_then(Value::as_object_mut)
                {
                    ordinal += 1;
                    sanitize_payload(resource, "blob", images, ordinal, limit);
                }
            }
            _ => {}
        }
    }
}

/// Removes the base64 payload from one block and writes either its attachment
/// handle or an explicit, bounded omission reason into the same object.
fn sanitize_payload(
    object: &mut Map<String, Value>,
    data_key: &str,
    images: &ChatImageStore,
    ordinal: usize,
    limit: usize,
) {
    let declared_mime = object
        .get("mimeType")
        .or_else(|| {
            object
                .get("resource")
                .and_then(|resource| resource.get("mimeType"))
        })
        .and_then(Value::as_str)
        .map(str::to_owned);
    let payload = object.remove(data_key);
    let Some(payload) = payload.and_then(|value| value.as_str().map(str::to_owned)) else {
        omit(
            object,
            declared_mime,
            None,
            "image omitted: image data is missing or is not base64 text",
        );
        return;
    };
    if payload.is_empty() {
        omit(
            object,
            declared_mime,
            Some(0),
            "image omitted: image data is empty",
        );
        return;
    }
    // Refuse an obviously oversized encoded payload before allocating its
    // decoded copy. `base64` expands every three bytes to four characters.
    if payload.len() > limit.div_ceil(3).saturating_mul(4) {
        let approximate = payload.len() / 4 * 3;
        omit(
            object,
            declared_mime,
            Some(approximate),
            &format!(
                "image omitted: {} exceeds the {} image attachment limit",
                size_label(approximate),
                size_label(limit)
            ),
        );
        return;
    }
    let bytes = match STANDARD.decode(payload.as_bytes()) {
        Ok(bytes) => bytes,
        Err(_) => {
            omit(
                object,
                declared_mime,
                None,
                "image omitted: image payload is not valid base64",
            );
            return;
        }
    };
    if bytes.len() > limit {
        omit(
            object,
            declared_mime,
            Some(bytes.len()),
            &format!(
                "image omitted: {} exceeds the {} image attachment limit",
                size_label(bytes.len()),
                size_label(limit)
            ),
        );
        return;
    }
    let name = attachment_name(ordinal, &bytes);
    match images.import_bytes(name, &bytes) {
        Ok(attachment) => {
            object.insert("mimeType".into(), json!(attachment.mime_type));
            object.insert("name".into(), json!(attachment.name));
            object.insert("byteLength".into(), json!(attachment.byte_length));
            object.insert("artifactId".into(), json!(attachment.id));
            match serde_json::to_value(&attachment) {
                Ok(value) => {
                    object.insert("attachment".into(), value);
                }
                Err(_) => {
                    object.remove("artifactId");
                }
            }
        }
        Err(reason) => {
            let detail = if reason.trim().is_empty() {
                "image could not be stored".to_owned()
            } else {
                reason
            };
            omit(
                object,
                declared_mime,
                Some(bytes.len()),
                &format!("image omitted: {detail}"),
            );
        }
    }
}

fn omit(
    object: &mut Map<String, Value>,
    mime_type: Option<String>,
    byte_length: Option<usize>,
    reason: &str,
) {
    object.remove("attachment");
    object.remove("artifactId");
    object.insert("omitted".into(), json!(true));
    object.insert("reason".into(), json!(reason));
    if let Some(mime) = mime_type {
        object.insert("mimeType".into(), json!(mime));
    }
    if let Some(bytes) = byte_length {
        object.insert("byteLength".into(), json!(bytes));
    }
}

fn attachment_name(ordinal: usize, bytes: &[u8]) -> String {
    let extension = match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => "png",
        Ok(image::ImageFormat::Jpeg) => "jpg",
        Ok(image::ImageFormat::WebP) => "webp",
        _ => "img",
    };
    format!("mcp-image-{ordinal}.{extension}")
}

fn size_label(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KiB", bytes.div_ceil(1024))
    } else {
        format!("{bytes} bytes")
    }
}

/// Extracts the attachments that `project_image_blocks` stored in an MCP tool
/// result. Invalid or omitted entries are skipped so one bad block cannot end a
/// Run. Returns an empty list for results without stored images.
pub(crate) fn result_attachments(content: &Value) -> Vec<ImageAttachmentV1> {
    let result = content.get("result").unwrap_or(content);
    let Some(blocks) = result.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut attachments = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for block in blocks {
        let handle = block
            .get("attachment")
            .or_else(|| block.get("resource").and_then(|r| r.get("attachment")));
        let Some(handle) = handle else {
            continue;
        };
        let Ok(attachment) = serde_json::from_value::<ImageAttachmentV1>(handle.clone()) else {
            continue;
        };
        if attachment.validate().is_err() || !seen.insert(attachment.id.clone()) {
            continue;
        }
        attachments.push(attachment);
    }
    attachments
}

#[cfg(test)]
mod tests {
    use super::*;
    use aworkit_capability_host::model_images::ModelImageResolver;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;
    use tempfile::TempDir;

    fn tiny_png() -> Vec<u8> {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
        STANDARD.decode(PNG).expect("fixture png")
    }

    #[test]
    fn image_blocks_become_attachment_handles_without_base64() {
        let root = TempDir::new().unwrap();
        let store = ChatImageStore::new(root.path());
        let bytes = tiny_png();
        let encoded = STANDARD.encode(&bytes);
        let mut result = json!({
            "isError": false,
            "content": [
                {"type": "text", "text": "Here is the chart."},
                {"type": "image", "mimeType": "image/png", "data": encoded}
            ]
        });
        project_image_blocks(&mut result, &store);
        let encoded_json = serde_json::to_string(&result).unwrap();
        assert!(!encoded_json.contains(&encoded));
        assert!(encoded_json.len() < 2048);
        let block = &result["content"][1];
        assert_eq!(block["type"], "image");
        assert_eq!(block["omitted"], Value::Null);
        assert_eq!(block["artifactId"].as_str().unwrap().len(), 64);
        assert_eq!(block["attachment"]["id"], block["artifactId"]);
        assert_eq!(block["attachment"]["mimeType"], "image/png");
        let attachment: ImageAttachmentV1 =
            serde_json::from_value(block["attachment"].clone()).unwrap();
        assert!(store.read(&attachment).unwrap() == bytes);
        let extracted = result_attachments(&result);
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].id, attachment.id);
    }

    #[test]
    fn invalid_or_oversized_images_leave_explicit_placeholders() {
        let root = TempDir::new().unwrap();
        let store = ChatImageStore::new(root.path());
        let mut result = json!({
            "content": [
                {"type": "image", "mimeType": "image/png", "data": "not base64!",
                 "annotations": {"audience": ["assistant"]}},
                {"type": "image", "mimeType": "image/png", "data": STANDARD.encode(tiny_png())}
            ]
        });
        project_image_blocks_with_limit(&mut result, &store, 8);
        let encoded_json = serde_json::to_string(&result).unwrap();
        assert!(!encoded_json.contains(&STANDARD.encode(tiny_png())));
        for block in result["content"].as_array().unwrap() {
            assert_eq!(block["omitted"], true);
            assert!(block["reason"].as_str().unwrap().starts_with("image omitted:"));
            assert!(block.get("data").is_none());
            assert!(block.get("attachment").is_none());
        }
        assert_eq!(result["content"][0]["annotations"]["audience"][0], "assistant");
        assert!(
            result["content"][1]["reason"]
                .as_str()
                .unwrap()
                .contains("exceeds")
        );
        assert!(result_attachments(&result).is_empty());
    }

    #[test]
    fn oversized_stored_mcp_image_gets_a_reduced_vision_copy() {
        let root = TempDir::new().unwrap();
        let store = ChatImageStore::new(root.path());
        let mut bytes = tiny_png();
        bytes.resize(6 * 1024 * 1024, 0);
        let encoded = STANDARD.encode(&bytes);
        let mut result = json!({
            "content": [{"type": "image", "mimeType": "image/png", "data": encoded}]
        });
        project_image_blocks(&mut result, &store);
        let block = &result["content"][0];
        assert_eq!(block["omitted"], Value::Null);
        let attachment: ImageAttachmentV1 =
            serde_json::from_value(block["attachment"].clone()).unwrap();
        assert_eq!(attachment.byte_length, bytes.len());
        let (model_bytes, copy) = store
            .read_for_model(&attachment)
            .expect("the vision copy is prepared automatically");
        let copy = copy.expect("an oversized image receives a reduced dispatch copy");
        assert_eq!(copy.original_byte_length, bytes.len());
        assert!(copy.byte_length < bytes.len());
        assert_eq!(model_bytes.len(), copy.byte_length);
    }

    #[test]
    fn embedded_image_resources_are_also_stored_as_attachments() {
        let root = TempDir::new().unwrap();
        let store = ChatImageStore::new(root.path());
        let bytes = tiny_png();
        let mut result = json!({
            "content": [{
                "type": "resource",
                "resource": {
                    "uri": "mcp://fixture/image",
                    "mimeType": "image/png",
                    "blob": STANDARD.encode(&bytes)
                }
            }]
        });
        project_image_blocks(&mut result, &store);
        let encoded_json = serde_json::to_string(&result).unwrap();
        assert!(!encoded_json.contains(&STANDARD.encode(&bytes)));
        let resource = &result["content"][0]["resource"];
        assert!(resource.get("blob").is_none());
        assert_eq!(resource["attachment"]["mimeType"], "image/png");
        assert_eq!(result_attachments(&result).len(), 1);
    }
}
