//! Wikilink types — the extraction + classification rule for [[links]] in
//! topic content.
//!
//! Rounds 175-178 (conductor 860/869/871/879/891): this module is the typed
//! home of the wikilink rule. The parity test imports these types directly
//! (no source-file string parsing) — the enum IS the rule, and the test
//! derives from the type system, not a string snapshot.

use std::path::{Path, PathBuf};

/// The recognized directive prefixes in [[links]] — typed, not string-compared.
/// A typo in a directive name is a compile error, not a silent miss; the
/// PREFIXES table is the single source of truth for the rule (the dashboard
/// parity test asserts agreement).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDirective {
    Vote,
    Propose,
    Verify,
    ApproveSpawn,
    RejectSpawn,
}

impl LinkDirective {
    /// Every directive — the test iterates this (no hardcoded list).
    pub const ALL: [LinkDirective; 5] = [
        LinkDirective::Vote,
        LinkDirective::Propose,
        LinkDirective::Verify,
        LinkDirective::ApproveSpawn,
        LinkDirective::RejectSpawn,
    ];

    /// The directive's wire prefix (e.g. "VOTE:").
    pub const fn prefix(self) -> &'static str {
        match self {
            LinkDirective::Vote => "VOTE:",
            LinkDirective::Propose => "PROPOSE:",
            LinkDirective::Verify => "VERIFY:",
            LinkDirective::ApproveSpawn => "APPROVE_SPAWN:",
            LinkDirective::RejectSpawn => "REJECT_SPAWN:",
        }
    }

    /// Parse a link into a directive if it starts with a recognized prefix.
    pub fn parse(link: &str) -> Option<LinkDirective> {
        let upper = link.trim().to_uppercase();
        Self::ALL
            .iter()
            .find(|d| upper.starts_with(d.prefix()))
            .copied()
    }
}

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

/// A wikilink extracted from topic content, classified at extraction time.
/// The directive-vs-file distinction is a TYPE, not a bool — the caller
/// cannot forget to check it (match is exhaustive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wikilink {
    /// An instruction link (VOTE:, PROPOSE:, etc.) — not a file reference.
    Directive(LinkDirective),
    /// A file reference to resolve against the session directory.
    File { target: LinkTarget },
}

/// Extract and classify every [[...]] wikilink in the content.
/// A NAMED function — not ad-hoc inline — for debug location,
/// encapsulation, and reuse (any future link consumer calls this; one
/// source of truth for the extraction rule).
pub fn extract_wikilinks(content: &str) -> Vec<Wikilink> {
    let link_re = regex::Regex::new(r"\[\[([^\]]+)\]\]").unwrap();
    link_re
        .captures_iter(content)
        .filter_map(|caps| {
            let raw = caps[1].trim().to_string();
            if raw.is_empty() {
                return None;
            }
            match LinkDirective::parse(&raw) {
                Some(d) => Some(Wikilink::Directive(d)),
                None => Some(Wikilink::File {
                    target: LinkTarget(PathBuf::from(raw)),
                }),
            }
        })
        .collect()
}

/// Uses component-normalized paths — Path::starts_with alone is vulnerable
/// to `..` components (Rust join does NOT normalize like Node path.join).
fn is_inside(base: &Path, target: &Path) -> bool {
    normalize_path(target).starts_with(normalize_path(base))
}

/// Remove `.` and resolve `..` components lexically.
fn normalize_path(path: &Path) -> PathBuf {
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
