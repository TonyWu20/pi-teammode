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

/// Extract every `[[...]]` target in the content (the directive prefix
/// classification is dead — the consumer only validates file resolution).
/// A NAMED function — not ad-hoc inline — one source of truth for the
/// extraction rule.
pub fn extract_wikilink_targets(content: &str) -> Vec<LinkTarget> {
    WIKILINK_RE
        .captures_iter(content)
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
