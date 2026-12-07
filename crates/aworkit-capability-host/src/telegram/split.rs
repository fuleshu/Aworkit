//! Turning one answer into Telegram-sized messages.
//!
//! Telegram measures a message in UTF-16 code units after entity parsing:
//! 4096 for text, 1024 for a photo caption. A split therefore has to count
//! UTF-16 units, never bytes, and it must not leave a fenced code block open in
//! one message and closed in another.

/// The text bound of `sendMessage`.
pub const MAX_MESSAGE_UNITS: usize = 4096;
/// The caption bound of `sendPhoto`.
pub const MAX_CAPTION_UNITS: usize = 1024;
/// Room reserved for the fence markers a split has to insert.
const FENCE_RESERVE: usize = 24;

/// Length in UTF-16 code units, which is what Telegram counts.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Splits one answer for `sendMessage`. An empty answer produces no message.
pub fn split_for_telegram(text: &str) -> Vec<String> {
    split_with_limit(text, MAX_MESSAGE_UNITS)
}

/// Splits `text` into chunks of at most `limit` UTF-16 units.
///
/// Boundaries are preferred in this order: a paragraph break, then any
/// whitespace, then a hard cut. Every character of the input survives exactly
/// once, so concatenating the plain (unfenced) chunks reproduces the answer.
pub fn split_with_limit(text: &str, limit: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let limit = limit.max(2);
    if utf16_len(text) <= limit {
        return vec![text.to_owned()];
    }
    let budget = if text.contains("```") {
        limit.saturating_sub(FENCE_RESERVE).max(2)
    } else {
        limit
    };
    let chunks = split_plain(text, budget);
    if text.contains("```") {
        balance_fences(chunks)
    } else {
        chunks
    }
}

/// Chooses between a caption and a body for one answer.
///
/// Returns the caption when the whole answer fits Telegram's caption bound,
/// otherwise no caption and the full body for `sendMessage`.
pub fn caption_with_body(text: &str) -> (Option<String>, String) {
    if !text.is_empty() && utf16_len(text) <= MAX_CAPTION_UNITS {
        (Some(text.to_owned()), String::new())
    } else {
        (None, text.to_owned())
    }
}

fn split_plain(text: &str, budget: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut units = 0usize;
    let mut last_space: Option<usize> = None;
    let mut last_para: Option<usize> = None;

    for (offset, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > budget && offset > start {
            // Prefer a paragraph break in the second half of the chunk, so a
            // chunk is never cut at the first blank line it happens to meet.
            let midway = start + (offset - start) / 2;
            let cut = last_para
                .filter(|break_at| *break_at > midway)
                .or(last_space.filter(|break_at| *break_at > start))
                .unwrap_or(offset);
            chunks.push(text[start..cut].to_owned());
            // The tail from `cut` to `offset` already belongs to the next
            // chunk; the character at `offset` is counted below, once.
            start = cut;
            units = text[cut..offset].encode_utf16().count();
            last_space = None;
            last_para = None;
        }
        units += width;
        let after = offset + ch.len_utf8();
        if ch == '\n' {
            last_para = Some(after);
            last_space = Some(after);
        } else if ch.is_whitespace() {
            last_space = Some(after);
        }
    }
    if start < text.len() {
        chunks.push(text[start..].to_owned());
    }
    chunks
}

/// Closes a fence at the end of a chunk and reopens it, with its language, at
/// the start of the next one.
fn balance_fences(chunks: Vec<String>) -> Vec<String> {
    let mut balanced = Vec::with_capacity(chunks.len());
    let mut open_language: Option<String> = None;
    for chunk in chunks {
        let mut body = String::new();
        if let Some(language) = open_language.take() {
            body.push_str("```");
            body.push_str(&language);
            body.push('\n');
        }
        body.push_str(&chunk);

        let mut fence_language: Option<String> = None;
        let mut inside = false;
        for line in body.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("```") {
                if inside {
                    inside = false;
                    fence_language = None;
                } else {
                    inside = true;
                    fence_language = Some(rest.trim().chars().take(12).collect());
                }
            }
        }
        if inside {
            body.push_str("\n```");
            open_language = fence_language;
        }
        balanced.push(body);
    }
    balanced
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_answer_is_one_message() {
        assert_eq!(split_for_telegram("hello"), vec!["hello".to_owned()]);
        assert!(split_for_telegram("").is_empty());
    }

    #[test]
    fn every_chunk_respects_the_utf16_bound() {
        let text = "word ".repeat(4000);
        let chunks = split_for_telegram(&text);
        assert!(chunks.len() > 1);
        assert!(
            chunks
                .iter()
                .all(|chunk| utf16_len(chunk) <= MAX_MESSAGE_UNITS)
        );
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn emoji_are_counted_as_utf16_units() {
        // Each of these is two UTF-16 units, so 3000 of them do not fit.
        let text = "😀".repeat(3000);
        let chunks = split_for_telegram(&text);
        assert!(chunks.len() > 1);
        assert!(
            chunks
                .iter()
                .all(|chunk| utf16_len(chunk) <= MAX_MESSAGE_UNITS)
        );
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn a_split_never_leaves_a_fence_open() {
        let code = (0..1200)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("before\n```rust\n{code}\n```\nafter");
        let chunks = split_for_telegram(&text);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            let fences = chunk
                .lines()
                .filter(|line| line.trim_start().starts_with("```"))
                .count();
            assert_eq!(fences % 2, 0, "unbalanced fence in: {chunk}");
            assert!(utf16_len(chunk) <= MAX_MESSAGE_UNITS);
        }
        let rejoined = chunks.concat();
        assert!(rejoined.contains("line 0"));
        assert!(rejoined.contains("line 399"));
        assert!(rejoined.contains("after"));
    }

    #[test]
    fn a_short_answer_becomes_a_caption() {
        let (caption, body) = caption_with_body("look at this");
        assert_eq!(caption.as_deref(), Some("look at this"));
        assert!(body.is_empty());
    }

    #[test]
    fn a_long_answer_becomes_a_body() {
        let text = "x".repeat(MAX_CAPTION_UNITS + 1);
        let (caption, body) = caption_with_body(&text);
        assert!(caption.is_none());
        assert_eq!(body, text);
    }

    #[test]
    fn a_hard_cut_still_produces_bounded_chunks() {
        let text = "a".repeat(10_000);
        let chunks = split_with_limit(&text, 1000);
        assert!(chunks.iter().all(|chunk| utf16_len(chunk) <= 1000));
        assert_eq!(chunks.concat(), text);
    }
}
