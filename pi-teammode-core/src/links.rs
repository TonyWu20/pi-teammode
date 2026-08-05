//! Wikilink types — the extraction of [[links]] in topic content.
//!
//! The only consumer (the socket layer's topic_write) validates that every
//! `[[link]]` in the content resolves to an existing file. The directive
//! classification (VOTE:/PROPOSE:/...) was deleted — it did dead work (the
//! Directive variant was always discarded by the consumer).

use std::path::{Path, PathBuf};

/// A topic-file reference — a PathBuf-wrapped newtype.
/// The File subject has clear intent as a file — a bare String is the wrong
/// type. The intent lives in the TYPE; resolution is native (Deref to &Path)
/// and encapsulated (the candidate list lives in the newtype, not the
/// caller).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTarget(pub PathBuf);

impl std::ops::Deref for LinkTarget {
    type Target = Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl LinkTarget {
    /// Resolve against the session dir; Some if any candidate exists inside
    /// it. Candidates: topics/<t>.md, topics/<t>, <t>.md, <t>.
    pub fn resolve(&self, whiteboard_dir: &Path) -> Option<PathBuf> {
        let s = self.0.to_string_lossy();
        let candidates: Vec<PathBuf> = if s.starts_with("topics/") {
            vec![whiteboard_dir.join(&self.0)]
        } else {
            vec![
                whiteboard_dir.join("topics").join(&self.0),
                whiteboard_dir.join("topics").join(format!("{}.md", s)),
                whiteboard_dir.join(&self.0),
                whiteboard_dir.join(format!("{}.md", s)),
            ]
        };
        candidates
            .into_iter()
            .find(|c| c.exists() && is_inside(whiteboard_dir, c))
    }
}

/// The wikilink extraction regex — compiled ONCE (LazyLock), not per call.
static WIKILINK_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    // The pattern is a compile-time constant — a failure here is a coding
    // error, not a runtime condition (the socket layer is not a panic site).
    regex::Regex::new(r"\[\[([^\]]+)\]\]").expect("wikilink regex is a valid constant")
});

/// Fenced code block (```...```) — the FP-004 mask.
static FENCE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"```[\s\S]*?```").expect("fence regex is a valid constant")
});

/// Inline code span (`...`) — the FP-004 mask.
static INLINE_CODE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"`[^`\n]+`").expect("inline-code regex is a valid constant")
});

/// Replace fenced blocks + inline code spans with SAME-LENGTH spaces (the
/// dashboard's contentWithoutCode derivation, byte-offset-preserving — the
/// strip and the edge derivation truncate/read the ORIGINAL at positions
/// found in this mask). A `[[...]]` inside a code span is documentation,
/// not a link (FP-004 parity, round 2 contract 2b — the machine's raw
/// regex used to flag backtick-quoted mentions, proven by this session's
/// audit).
pub fn strip_code_spans(content: &str) -> String {
    let fenced = FENCE_RE.replace_all(content, |caps: &regex::Captures| " ".repeat(caps[0].len()));
    INLINE_CODE_RE
        .replace_all(&fenced, |caps: &regex::Captures| " ".repeat(caps[0].len()))
        .into_owned()
}

/// Remove a hand-written `**Links**:` section from topic content — the
/// machine owns the Links metadata (contract 2a, the PRIMARY gate: an
/// agent-authored Links line in a root topic silently creates a false
/// reply edge — the false-edge class). Code-span aware: a `**Links**:`
/// mention inside a code block is content, never a header. The strip
/// truncates from the LAST outside-code `**Links**:` line (the section is
/// trailing by construction — the tool contract says never author it).
pub fn strip_handwritten_links_section(content: &str) -> String {
    let masked = strip_code_spans(content);
    let mut truncate_at: Option<usize> = None;
    let mut line_start = 0usize;
    for line in masked.split_inclusive('\n') {
        if line.trim_start().starts_with("**Links**:") {
            // The section header position within the line: truncate at the
            // byte IMMEDIATELY before "**Links**:" — the old
            // rfind("\n**Links**:") semantics (a blank line above the
            // section is dropped, not kept).
            let header_offset = line.find("**Links**:").unwrap_or(0);
            truncate_at = Some((line_start + header_offset).saturating_sub(1));
        }
        line_start += line.len();
    }
    match truncate_at {
        Some(idx) => content[..idx].to_string(),
        None => content.to_string(),
    }
}

/// The reply edge the dashboard derives (contract 2c parity): the FIRST
/// `**Links**:` line's first `[[target]]`, after code-span stripping.
/// The machine's cycle check walks this exact derivation — machine and
/// dashboard cannot disagree about what a reply edge is.
pub fn first_links_target(content: &str) -> Option<String> {
    let masked = strip_code_spans(content);
    for line in masked.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("**Links**:") {
            if let Some(caps) = WIKILINK_RE.captures(rest) {
                let raw = caps[1].trim().to_string();
                return Some(if raw.starts_with("topics/") {
                    raw
                } else {
                    format!("topics/{raw}")
                });
            }
        }
    }
    None
}

/// Extract every `[[...]]` target in the content (the directive prefix
/// classification is dead — the consumer only validates file resolution).
/// Code spans are stripped FIRST (FP-004 parity, contract 2b) — a
/// backtick-quoted `[[link]]` mention is documentation, not a link.
/// A NAMED function — not ad-hoc inline — one source of truth for the
/// extraction rule.
pub fn extract_wikilink_targets(content: &str) -> Vec<LinkTarget> {
    let without_code = strip_code_spans(content);
    WIKILINK_RE
        .captures_iter(&without_code)
        .filter_map(|caps| {
            let raw = caps[1].trim().to_string();
            if raw.is_empty() {
                None
            } else {
                Some(LinkTarget(PathBuf::from(raw)))
            }
        })
        .collect()
}

/// Uses component-normalized paths — Path::starts_with alone is vulnerable
/// to `..` components (Rust join does NOT normalize like Node path.join).
/// THE single lib-owned copy (main.rs's traversal guard imports this — the
/// duplication class is dead).
pub fn is_inside(base: &Path, target: &Path) -> bool {
    normalize_path(target).starts_with(normalize_path(base))
}

/// Remove `.` and resolve `..` components lexically.
pub fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backtick-quoted `[[link]]` is documentation, never a link
    /// (FP-004 parity — contract 2b; the machine's raw regex used to flag
    /// these, proven by this session's audit warnings).
    #[test]
    fn extraction_ignores_code_spans() {
        let content = "Use the tool like `[[topics/002-foo.md]]` here.\n\n```\n[[topics/003-bar.md]]\n```\n\nReal link: [[topics/004-real.md]]\n";
        let targets = extract_wikilink_targets(content);
        let names: Vec<String> = targets
            .iter()
            .map(|t| t.0.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["topics/004-real.md"]);
    }

    /// The strip removes a hand-written Links section ALWAYS (contract 2a
    /// — the PRIMARY gate for the false-edge class).
    #[test]
    fn strip_removes_handwritten_links() {
        let content = "Some body\n\n**Links**: [[topics/002-foo.md]]\n";
        assert_eq!(strip_handwritten_links_section(content), "Some body\n");
    }

    /// A `**Links**:` mention inside a code block is content — the strip
    /// must NOT truncate there (the code-span-aware strip, contract 2a).
    #[test]
    fn strip_ignores_links_inside_code() {
        let content = "Format: ```\n**Links**: [[topics/x.md]]\n```\n\nReal body text.\n";
        assert_eq!(strip_handwritten_links_section(content), content);
    }

    /// The strip keeps the LAST outside-code Links line only — a body with
    /// a trailing machine-style Links section loses exactly that section.
    #[test]
    fn strip_keeps_body_and_removes_trailing_section() {
        let content =
            "Body with a [[topics/001-real.md]] cross-ref.\n\n**Links**: [[topics/001-real.md]]\n";
        assert_eq!(
            strip_handwritten_links_section(content),
            "Body with a [[topics/001-real.md]] cross-ref.\n"
        );
    }

    /// The reply-edge derivation matches the dashboard: the FIRST
    /// `**Links**:` line's first target, code-span stripped.
    #[test]
    fn first_links_target_derivation() {
        let content = "Body.\n\n**Links**: [[topics/002-parent.md]], [[topics/003-other.md]]\n";
        assert_eq!(
            first_links_target(content).as_deref(),
            Some("topics/002-parent.md")
        );
        // A code-span'd mention is not the edge.
        let coded = "See `**Links**: [[topics/x.md]]` in the docs.\n";
        assert_eq!(first_links_target(coded), None);
    }

    /// The `...` placeholder class: never a legitimate file — the narrow
    /// hard guard (contract 2e).
    #[test]
    fn placeholder_target_detected() {
        let targets = extract_wikilink_targets("[[topics/002-...]]");
        assert_eq!(targets.len(), 1);
        assert!(targets[0].0.to_string_lossy().contains("..."));
    }
}
