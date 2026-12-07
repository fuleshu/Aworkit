//! How one Resident wake-up becomes the prompt its pass carries.
//!
//! Every trigger resolves the same way, and this module is the only place that
//! decides it:
//!
//! 1. an explicit source prompt template wins;
//! 2. else the Resident's standing prompt;
//! 3. else the trigger's deterministic default.
//!
//! Placeholders render identically whichever template won: `{source}` is the
//! Resident title the operator sees, `{time}` the moment the trigger names, and
//! `{paths}` the changed paths a watch burst reports. A placeholder with no
//! value for this trigger stays literal, exactly like an unknown placeholder.
//! The rendered text is bounded to [`MAX_RENDERED_PROMPT_BYTES`] after
//! substitution, so the bound covers a title that grew at render time.

/// Maximum rendered prompt size, in UTF-8 bytes.
pub(crate) const MAX_RENDERED_PROMPT_BYTES: usize = 8 * 1024;

/// Renders the prompt for one wake-up.
///
/// `source_template` is the trigger's own template and `resident_prompt` the
/// Resident's standing prompt. The default is a closure so a trigger only
/// builds its deterministic sentence when neither template exists.
pub(crate) fn render_prompt(
    source_template: Option<&str>,
    resident_prompt: Option<&str>,
    resident_title: &str,
    at: Option<&str>,
    paths: Option<&str>,
    default: impl FnOnce() -> String,
) -> String {
    let rendered = match select_template(source_template, resident_prompt) {
        Some(template) => expand(template, resident_title, at, paths),
        None => default(),
    };
    truncate_bytes(rendered, MAX_RENDERED_PROMPT_BYTES)
}

/// The resolution order, stated once.
///
/// A blank template is treated as absent: it was never storable for a source,
/// and a Resident prompt normalizes blank text to `None`, so this only keeps a
/// legacy row from rendering an empty pass.
fn select_template<'a>(
    source_template: Option<&'a str>,
    resident_prompt: Option<&'a str>,
) -> Option<&'a str> {
    source_template
        .filter(|template| !template.trim().is_empty())
        .or_else(|| resident_prompt.filter(|template| !template.trim().is_empty()))
}

/// Substitutes `{source}`, `{time}` and `{paths}` in one pass.
///
/// A single pass means a title or path that itself contains a placeholder is
/// never expanded again. Unknown placeholders are copied literally.
fn expand(template: &str, resident_title: &str, at: Option<&str>, paths: Option<&str>) -> String {
    let mut expanded = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(index) = rest.find('{') {
        expanded.push_str(&rest[..index]);
        let placeholder = &rest[index..];
        if let Some(tail) = placeholder.strip_prefix("{source}") {
            expanded.push_str(resident_title);
            rest = tail;
        } else if let (Some(value), Some(tail)) = (at, placeholder.strip_prefix("{time}")) {
            expanded.push_str(value);
            rest = tail;
        } else if let (Some(value), Some(tail)) = (paths, placeholder.strip_prefix("{paths}")) {
            expanded.push_str(value);
            rest = tail;
        } else {
            expanded.push('{');
            rest = &placeholder[1..];
        }
    }
    expanded.push_str(rest);
    expanded
}

/// Truncates `text` to at most `limit` bytes on a character boundary.
fn truncate_bytes(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_template_wins_then_the_resident_prompt_then_the_default() {
        let default = || "the default".to_owned();
        assert_eq!(
            render_prompt(Some("source"), Some("resident"), "T", None, None, default),
            "source"
        );
        assert_eq!(
            render_prompt(None, Some("resident"), "T", None, None, default),
            "resident"
        );
        assert_eq!(
            render_prompt(None, None, "T", None, None, default),
            "the default"
        );
    }

    #[test]
    fn both_templates_render_the_same_placeholders() {
        let template = "Check {source} at {time} for {paths}; {unknown} stays.";
        let source = render_prompt(
            Some(template),
            None,
            "Nightly triage",
            Some("09:00"),
            Some("a.txt"),
            String::new,
        );
        let resident = render_prompt(
            None,
            Some(template),
            "Nightly triage",
            Some("09:00"),
            Some("a.txt"),
            String::new,
        );
        assert_eq!(source, resident);
        assert_eq!(
            source,
            "Check Nightly triage at 09:00 for a.txt; {unknown} stays."
        );
    }

    #[test]
    fn a_placeholder_without_a_value_stays_literal() {
        assert_eq!(
            render_prompt(Some("{time}"), None, "T", None, None, String::new),
            "{time}"
        );
        assert_eq!(
            render_prompt(Some("{paths}"), None, "T", None, None, String::new),
            "{paths}"
        );
    }

    #[test]
    fn a_title_that_contains_a_placeholder_is_never_expanded_twice() {
        assert_eq!(
            render_prompt(
                Some("{source}"),
                None,
                "Team {time}",
                Some("09:00"),
                None,
                String::new
            ),
            "Team {time}"
        );
    }

    #[test]
    fn a_rendered_prompt_is_bounded_to_eight_kibibytes() {
        let template = "€".repeat(4_000);
        let rendered = render_prompt(
            Some(&template),
            None,
            "Nightly triage",
            None,
            None,
            String::new,
        );
        assert!(
            rendered.len() <= MAX_RENDERED_PROMPT_BYTES,
            "{}",
            rendered.len()
        );
        assert_eq!(rendered.len(), 8_190, "truncated on a character boundary");
        assert!(rendered.is_char_boundary(rendered.len()));
    }

    #[test]
    fn a_blank_source_template_falls_through_to_the_resident_prompt() {
        assert_eq!(
            render_prompt(Some("   "), Some("resident"), "T", None, None, String::new),
            "resident"
        );
    }
}
