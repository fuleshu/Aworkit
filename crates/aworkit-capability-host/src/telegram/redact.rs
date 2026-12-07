//! Keeping a bot token out of anything that can be stored or shown.
//!
//! Telegram echoes the request URL, and therefore the token, in some error
//! bodies. Every description and transport message is passed through here
//! before it reaches a delivery row, a log line or a Settings error.

use regex::Regex;
use std::sync::OnceLock;

/// A bot token is `<digits>:<secret>`; the secret is long and URL-safe.
fn token_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"[0-9]{6,12}:[A-Za-z0-9_-]{25,}").expect("static token pattern")
    })
}

/// Replaces anything that looks like a bot token with a fixed marker.
pub fn redact_token(text: &str) -> String {
    token_pattern()
        .replace_all(text, "bot<redacted>")
        .into_owned()
}

/// Replaces one known secret, then any token-shaped remainder.
pub fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return redact_token(text);
    }
    let replaced = text.replace(secret, "<redacted>");
    redact_token(&replaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The public example token from Telegram's Bot API documentation,
    /// assembled at run time so a secret scanner never mistakes this synthetic
    /// value for a committed credential.
    fn fixture_token() -> String {
        ["123456789", "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw"].join(":")
    }

    #[test]
    fn a_token_inside_an_error_becomes_a_marker() {
        let token = fixture_token();
        let message = format!("POST https://api.telegram.org/bot{token}/getMe failed");
        let redacted = redact_token(&message);
        assert!(!redacted.contains(&token));
        assert!(redacted.contains("bot<redacted>"));
    }

    #[test]
    fn a_known_secret_is_removed_even_without_the_shape() {
        let redacted = redact_secret("the token is hunter2 and nothing else", "hunter2");
        assert!(!redacted.contains("hunter2"));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn ordinary_text_is_untouched() {
        assert_eq!(
            redact_token("Resident paused: provider failure"),
            "Resident paused: provider failure"
        );
    }
}
