//! Unified extraction and classification of ComfyUI workflow media outputs.
//!
//! ComfyUI node packs report produced files under several history keys:
//! `images`, `videos`, `gifs` and `audio`. The same extension can appear under
//! different keys (`VHS_VideoCombine` reports MP4 files under `gifs`), so the
//! file extension is the primary classifier and the source array is only a
//! fallback. Saved `output` entries are preferred over regenerated `temp`
//! previews, exactly as images were before, and entries are deduplicated by
//! `(subfolder, filename)`.

use serde_json::Value;
use std::collections::BTreeSet;

/// Media kind reported in the tool result and `media` array.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ComfyUiMediaKind {
    Image,
    Video,
    Audio,
}

impl ComfyUiMediaKind {
    /// Model-facing kind name.
    #[must_use]
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

/// How one produced media file is stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ComfyUiMediaRoute {
    /// Read under the 32 MiB image bound and kept through the image store.
    ImportImage,
    /// Stream directly to the published media directory under the 512 MiB bound.
    Stream,
}

/// One classified media file produced by a ComfyUI history entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ComfyUiOutputMedia {
    /// File name inside the ComfyUI output tree.
    pub(super) filename: String,
    /// Subfolder inside the ComfyUI output tree.
    pub(super) subfolder: String,
    /// ComfyUI file type (`output`, `temp` or another preview type).
    pub(super) source_kind: String,
    /// Media kind reported to the model.
    pub(super) kind: ComfyUiMediaKind,
    /// MIME type derived from the extension or source array.
    pub(super) mime_type: &'static str,
    /// Storage route for this kind.
    pub(super) route: ComfyUiMediaRoute,
}

/// Every media file a ComfyUI history entry produced, in deterministic order.
///
/// Outputs are scanned in node order and arrays in a fixed
/// `images`, `videos`, `gifs`, `audio` order. Entries typed `output` are
/// preferred over previews; when the entry carries only previews they are
/// returned as the fallback. A `(subfolder, filename)` reported twice is listed
/// once, and an `output` report wins over an earlier preview of the same name.
#[must_use]
pub(super) fn output_media(entry: &Value) -> Vec<ComfyUiOutputMedia> {
    let Some(outputs) = entry.get("outputs").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut saved = Vec::new();
    let mut previews = Vec::new();
    let mut saved_keys = BTreeSet::new();
    let mut preview_keys = BTreeSet::new();
    for output in outputs.values() {
        for source_array in ["images", "videos", "gifs", "audio"] {
            let Some(items) = output.get(source_array).and_then(Value::as_array) else {
                continue;
            };
            for item in items {
                let Some(filename) = item.get("filename").and_then(Value::as_str) else {
                    continue;
                };
                let subfolder = item
                    .get("subfolder")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let source_kind = item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("output")
                    .to_owned();
                let Some((kind, mime_type, route)) = classify(filename, source_array) else {
                    continue;
                };
                let media = ComfyUiOutputMedia {
                    filename: filename.to_owned(),
                    subfolder,
                    source_kind: source_kind.clone(),
                    kind,
                    mime_type,
                    route,
                };
                let key = (media.subfolder.clone(), media.filename.clone());
                if source_kind == "output" {
                    if saved_keys.insert(key) {
                        saved.push(media);
                    }
                } else if !saved_keys.contains(&key) && preview_keys.insert(key) {
                    previews.push(media);
                }
            }
        }
    }
    if saved.is_empty() { previews } else { saved }
}

/// Classifies one filename, using its extension first and its source array
/// only when the extension is not one of the documented media types.
fn classify(
    filename: &str,
    source_array: &str,
) -> Option<(ComfyUiMediaKind, &'static str, ComfyUiMediaRoute)> {
    let extension = filename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    let classified = match extension.as_str() {
        "png" => (
            ComfyUiMediaKind::Image,
            "image/png",
            ComfyUiMediaRoute::ImportImage,
        ),
        "jpg" | "jpeg" => (
            ComfyUiMediaKind::Image,
            "image/jpeg",
            ComfyUiMediaRoute::ImportImage,
        ),
        "webp" => (
            ComfyUiMediaKind::Image,
            "image/webp",
            ComfyUiMediaRoute::ImportImage,
        ),
        "gif" => (
            ComfyUiMediaKind::Image,
            "image/gif",
            ComfyUiMediaRoute::Stream,
        ),
        "mp4" => (
            ComfyUiMediaKind::Video,
            "video/mp4",
            ComfyUiMediaRoute::Stream,
        ),
        "mov" => (
            ComfyUiMediaKind::Video,
            "video/quicktime",
            ComfyUiMediaRoute::Stream,
        ),
        "webm" => (
            ComfyUiMediaKind::Video,
            "video/webm",
            ComfyUiMediaRoute::Stream,
        ),
        "mkv" => (
            ComfyUiMediaKind::Video,
            "video/x-matroska",
            ComfyUiMediaRoute::Stream,
        ),
        "wav" => (
            ComfyUiMediaKind::Audio,
            "audio/wav",
            ComfyUiMediaRoute::Stream,
        ),
        "mp3" => (
            ComfyUiMediaKind::Audio,
            "audio/mpeg",
            ComfyUiMediaRoute::Stream,
        ),
        "flac" => (
            ComfyUiMediaKind::Audio,
            "audio/flac",
            ComfyUiMediaRoute::Stream,
        ),
        "ogg" => (
            ComfyUiMediaKind::Audio,
            "audio/ogg",
            ComfyUiMediaRoute::Stream,
        ),
        _ => match source_array {
            "images" | "gifs" => (
                ComfyUiMediaKind::Image,
                "application/octet-stream",
                ComfyUiMediaRoute::ImportImage,
            ),
            "videos" => (
                ComfyUiMediaKind::Video,
                "application/octet-stream",
                ComfyUiMediaRoute::Stream,
            ),
            "audio" => (
                ComfyUiMediaKind::Audio,
                "application/octet-stream",
                ComfyUiMediaRoute::Stream,
            ),
            _ => return None,
        },
    };
    Some(classified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(entry: &Value) -> Vec<(String, String, ComfyUiMediaKind, &'static str)> {
        output_media(entry)
            .into_iter()
            .map(|media| (media.filename, media.subfolder, media.kind, media.mime_type))
            .collect()
    }

    #[test]
    fn output_media_scans_all_four_arrays_and_classifies_by_extension() {
        // Node keys are visited in serde_json's deterministic map order and the
        // four arrays in a fixed order, so the result order is reproducible.
        let entry = json!({
            "outputs": {
                "9": {"images": [
                    {"filename": "still.png", "subfolder": "", "type": "output"},
                    {"filename": "animated.gif", "subfolder": "gifs", "type": "output"},
                ]},
                "12": {"videos": [
                    {"filename": "clip.mp4", "subfolder": "v", "type": "output"},
                ]},
                "15": {"gifs": [
                    {"filename": "combine.mp4", "subfolder": "g", "type": "output"},
                ]},
                "18": {"audio": [
                    {"filename": "voice.wav", "subfolder": "a", "type": "output"},
                    {"filename": "track.mp3", "subfolder": "a", "type": "output"},
                ]},
            }
        });
        assert_eq!(
            names(&entry),
            vec![
                (
                    "clip.mp4".into(),
                    "v".into(),
                    ComfyUiMediaKind::Video,
                    "video/mp4"
                ),
                (
                    "combine.mp4".into(),
                    "g".into(),
                    ComfyUiMediaKind::Video,
                    "video/mp4"
                ),
                (
                    "voice.wav".into(),
                    "a".into(),
                    ComfyUiMediaKind::Audio,
                    "audio/wav"
                ),
                (
                    "track.mp3".into(),
                    "a".into(),
                    ComfyUiMediaKind::Audio,
                    "audio/mpeg"
                ),
                (
                    "still.png".into(),
                    String::new(),
                    ComfyUiMediaKind::Image,
                    "image/png"
                ),
                (
                    "animated.gif".into(),
                    "gifs".into(),
                    ComfyUiMediaKind::Image,
                    "image/gif"
                ),
            ]
        );
        let media = output_media(&entry);
        assert_eq!(media.len(), 6);
        let by_name = |name: &str| media.iter().find(|item| item.filename == name).unwrap();
        assert_eq!(by_name("still.png").route, ComfyUiMediaRoute::ImportImage);
        assert_eq!(by_name("animated.gif").route, ComfyUiMediaRoute::Stream);
        assert_eq!(by_name("clip.mp4").route, ComfyUiMediaRoute::Stream);
    }

    #[test]
    fn output_entries_win_over_temp_previews_and_duplicates_collapse() {
        let entry = json!({
            "outputs": {
                "1": {"images": [
                    {"filename": "preview.png", "subfolder": "", "type": "temp"},
                    {"filename": "saved.png", "subfolder": "", "type": "output"},
                ]},
                "2": {"videos": [
                    {"filename": "saved.png", "subfolder": "", "type": "temp"},
                    {"filename": "saved.png", "subfolder": "", "type": "output"},
                ]},
            }
        });
        let media = output_media(&entry);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].filename, "saved.png");
        assert_eq!(media[0].source_kind, "output");

        // A preview-only entry falls back to the previews exactly as images did,
        // collapsing repeated names.
        let previews = json!({
            "outputs": {
                "1": {"images": [{"filename": "only.png", "subfolder": "", "type": "temp"}]},
                "2": {"videos": [{"filename": "only.mp4", "subfolder": "", "type": "temp"}]},
                "3": {"videos": [{"filename": "only.mp4", "subfolder": "", "type": "temp"}]},
            }
        });
        assert_eq!(
            output_media(&previews)
                .into_iter()
                .map(|media| media.filename)
                .collect::<Vec<_>>(),
            vec!["only.png".to_owned(), "only.mp4".to_owned()]
        );
    }

    #[test]
    fn like_named_entries_in_an_unknown_array_use_the_array_kind() {
        let entry = json!({
            "outputs": {
                "1": {"videos": [{"filename": "clip.bin", "type": "output"}]},
                "2": {"audio": [{"filename": "track.bin", "type": "output"}]},
                "3": {"images": [{"filename": "still.bin", "type": "output"}]},
            }
        });
        let media = output_media(&entry);
        assert_eq!(media[0].kind, ComfyUiMediaKind::Video);
        assert_eq!(media[1].kind, ComfyUiMediaKind::Audio);
        assert_eq!(media[2].kind, ComfyUiMediaKind::Image);
        assert_eq!(media[2].route, ComfyUiMediaRoute::ImportImage);
    }

    #[test]
    fn missing_outputs_and_missing_filenames_report_nothing() {
        assert!(output_media(&json!({})).is_empty());
        assert!(output_media(&json!({"outputs": {}})).is_empty());
        assert!(output_media(&json!({"outputs": {"1": {"images": [{}]}}})).is_empty());
    }
}
