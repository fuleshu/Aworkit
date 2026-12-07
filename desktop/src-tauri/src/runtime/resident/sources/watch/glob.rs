//! The glob syntax used by a watch source's `ignoreGlobs`.
//!
//! This is deliberately smaller than a general glob library and follows the
//! familiar `.gitignore` reading of the shapes the specification names:
//!
//! - `*` matches any run of characters inside one path segment;
//! - `?` matches exactly one character inside a segment;
//! - `**` as a whole segment matches zero or more segments, so `.git/**`
//!   ignores `.git` itself and everything below it;
//! - a pattern without `/` is matched against the basename at any depth, so
//!   `*.tmp` and `.DS_Store` ignore those names wherever they appear.
//!
//! Paths are compared as relative, `/`-separated strings, so a Windows `\` in
//! a pattern is read as a separator too and the matcher has no platform-specific
//! branch.

/// A set of ignore patterns. An empty set ignores nothing.
#[derive(Clone, Debug, Default)]
pub(crate) struct GlobSet {
    patterns: Vec<Pattern>,
}

#[derive(Clone, Debug)]
struct Pattern {
    segments: Vec<String>,
    /// A pattern without a separator matches the basename at any depth.
    basename_only: bool,
}

impl GlobSet {
    /// Compiles `patterns`, dropping empty ones silently: an empty ignore
    /// entry is a configuration artefact, not a reason to refuse the watcher.
    pub(crate) fn new<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            patterns: patterns
                .into_iter()
                .filter_map(|pattern| Pattern::parse(pattern.as_ref()))
                .collect(),
        }
    }

    /// Whether a path inside the watched root is ignored.
    pub(crate) fn is_ignored(&self, relative_path: &str) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let normalized = relative_path.replace('\\', "/");
        let segments = normalized
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        if segments.is_empty() {
            return false;
        }
        self.patterns
            .iter()
            .any(|pattern| pattern.matches(&segments))
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
}

impl Pattern {
    fn parse(pattern: &str) -> Option<Self> {
        let trimmed = pattern
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_matches('/')
            .to_owned();
        if trimmed.is_empty() {
            return None;
        }
        let basename_only = !trimmed.contains('/');
        Some(Self {
            segments: trimmed.split('/').map(str::to_owned).collect(),
            basename_only,
        })
    }

    fn matches(&self, segments: &[&str]) -> bool {
        if self.basename_only {
            let Some(basename) = segments.last() else {
                return false;
            };
            return segment_match(&self.segments[0], basename);
        }
        path_match(&self.segments, segments)
    }
}

/// Matches whole path segments, where `**` consumes zero or more of them.
fn path_match(pattern: &[String], segments: &[&str]) -> bool {
    let Some((head, tail)) = pattern.split_first() else {
        return segments.is_empty();
    };
    if head == "**" {
        return (0..=segments.len()).any(|skip| path_match(tail, &segments[skip..]));
    }
    let Some((segment, rest)) = segments.split_first() else {
        return false;
    };
    segment_match(head, segment) && path_match(tail, rest)
}

/// Matches one path segment against one pattern segment.
///
/// An embedded `**` (a segment such as `foo**bar`) is read as `*`, because a
/// segment boundary is the only place a recursive wildcard can mean anything.
fn segment_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let text = text.chars().collect::<Vec<_>>();
    let (mut pattern_index, mut text_index) = (0, 0);
    let mut star: Option<usize> = None;
    let mut star_text_index = 0;
    while text_index < text.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == '*' {
            star = Some(pattern_index);
            pattern_index += 1;
            star_text_index = text_index;
        } else if let Some(star_index) = star {
            // Backtrack: let the last `*` swallow one more character.
            pattern_index = star_index + 1;
            star_text_index += 1;
            text_index = star_text_index;
        } else {
            return false;
        }
    }
    pattern[pattern_index..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set() -> GlobSet {
        GlobSet::new([".git/**", "node_modules/**", "*.tmp", ".DS_Store"])
    }

    #[test]
    fn a_recursive_wildcard_matches_the_directory_and_every_descendant() {
        assert!(set().is_ignored(".git"));
        assert!(set().is_ignored(".git/HEAD"));
        assert!(set().is_ignored(".git/objects/ab/cdef"));
        assert!(set().is_ignored("node_modules/@scope/pkg/index.js"));
        assert!(!set().is_ignored("src/gitignore.txt"));
        assert!(!set().is_ignored("node_modules.txt"));
    }

    #[test]
    fn a_bare_name_matches_at_any_depth() {
        assert!(set().is_ignored(".DS_Store"));
        assert!(set().is_ignored("docs/.DS_Store"));
        assert!(set().is_ignored("a/b/c/.DS_Store"));
        assert!(set().is_ignored("draft.tmp"));
        assert!(set().is_ignored("src/deep/draft.tmp"));
        assert!(!set().is_ignored("src/deep/draft.tmp.txt"));
    }

    #[test]
    fn a_star_and_a_question_mark_stay_inside_one_segment() {
        let globs = GlobSet::new(["src/*.rs", "log?.txt", "docs/**/*.md", "exact.path"]);
        assert!(globs.is_ignored("src/main.rs"), "`*` matches a segment");
        assert!(
            !globs.is_ignored("src/nested/main.rs"),
            "`*` does not cross `/`"
        );
        assert!(globs.is_ignored("log1.txt"));
        assert!(!globs.is_ignored("log10.txt"));
        assert!(
            globs.is_ignored("docs/readme.md"),
            "`**` matches zero segments"
        );
        assert!(globs.is_ignored("docs/a/b/readme.md"));
        assert!(!globs.is_ignored("docs/a/b/readme.txt"));
        assert!(globs.is_ignored("exact.path"), "`.` is a literal");
        assert!(!globs.is_ignored("exactXpath"));
    }

    #[test]
    fn separators_are_compared_independently_of_the_stored_form() {
        let globs = GlobSet::new(["build/**/*.o"]);
        assert!(globs.is_ignored("build/x.o"));
        assert!(globs.is_ignored("build/a/b/x.o"));
        assert!(
            globs.is_ignored("build\\a\\b\\x.o"),
            "a Windows path is read as `/`"
        );

        // A leading separator, `./` prefix or trailing separator is noise.
        let noisy = GlobSet::new(["/root/**/", "./cache/*"]);
        assert!(noisy.is_ignored("root/a/b"));
        assert!(noisy.is_ignored("cache/a"));
    }

    #[test]
    fn an_empty_set_and_an_empty_pattern_ignore_nothing() {
        assert!(GlobSet::new(Vec::<String>::new()).is_empty());
        assert!(!GlobSet::new(Vec::<String>::new()).is_ignored(".git/HEAD"));
        assert!(!GlobSet::new(["", "  "]).is_ignored("anything"));
    }
}
