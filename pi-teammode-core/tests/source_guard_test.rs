//! The source-guard contract (CI, first — the anti-fooling mechanism).
//!
//! Enforces the executed-set doctrine (150) against the SOURCE:
//! 1. The executed set is exactly 14 methods / 12 arcs (fsm.rs).
//! 2. The machine (machine.rs) calls ONLY the executed methods + the
//!    construction/query helpers — no generic transition builder.
//! 3. The machine path has NO unwrap/expect/panic (criterion 5).
//! 4. No stringly rejections in the machine (typed ErrorCode).

use std::path::Path;

const EXECUTED_METHODS: [&str; 14] = [
    // ops (2)
    "cast_vote",
    "record_ack",
    // arcs (12: the 10 + the A5 guidance voids — Converged/Verifying → Active)
    "issue_final_call",
    "all_acked_ok",
    "ack_dissented",
    "round_voided",
    "round_voided",
    "round_voided",
    "start_verification",
    "verify_revision_needed",
    "wait_for_user",
    "verify_approved",
    "user_responded",
    "return_to_active",
];

const ALLOWED_SESSION_CALLS: [&str; 14] = [
    "cast_vote",
    "record_ack",
    "issue_final_call",
    "all_acked_ok",
    "ack_dissented",
    "round_voided",
    "start_verification",
    "verify_revision_needed",
    "wait_for_user",
    "verify_approved",
    "user_responded",
    "return_to_active",
    // construction/query helpers (not arcs)
    "new",
    "recorder",
];

fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The executed set: every `pub fn` inside an `impl TypedSession<...>` block
/// in fsm.rs is one of the 14; all 14 are present (round_voided ×3 — the
/// AwaitingAck + the A5 Converged/Verifying guidance voids).
#[test]
fn executed_set_is_exactly_14_methods() {
    let fsm = read("src/fsm.rs");
    let mut methods = Vec::new();
    let mut in_impl = false;
    let mut depth = 0usize;
    for line in fsm.lines() {
        if !in_impl {
            if line.trim_start().starts_with("impl TypedSession<") {
                in_impl = true;
                depth = line.matches('{').count();
            }
            continue;
        }
        let opens = line.matches('{').count();
        let closes = line.matches('}').count();
        // Capture a method signature only at the impl top level (depth 1,
        // i.e. inside the impl but not inside a method body).
        if depth == 1 {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("pub fn ") {
                methods.push(rest.split('(').next().unwrap_or("").to_string());
            }
        }
        depth = depth.saturating_add(opens).saturating_sub(closes);
        if depth == 0 {
            in_impl = false;
        }
    }
    methods.sort();
    let mut expected: Vec<String> = EXECUTED_METHODS.iter().map(|s| s.to_string()).collect();
    expected.sort();
    assert_eq!(
        methods, expected,
        "The executed set must be exactly the 14 methods (no drift, no extras)"
    );
}

/// The machine calls ONLY the executed methods + the construction helpers —
/// no `session.something_else()` can exist (the call graph IS the FSM).
#[test]
fn machine_calls_only_executed_methods() {
    let machine = read("src/machine.rs");
    for line in machine.lines() {
        let line = line.trim();
        // A `session.<name>(` call (the typed transition surface).
        if let Some(rest) = line.strip_prefix("session.") {
            let call = rest.split('(').next().unwrap_or("");
            assert!(
                ALLOWED_SESSION_CALLS.contains(&call),
                "machine.rs calls session.{call}(...) — not in the executed set"
            );
        }
    }
}

/// No unwrap/expect/panic in the machine path (criterion 5: no panic).
/// The `#[cfg(test)]` module is excluded — test assertions are the standard
/// exception (Alpha 096 verified this boundary).
#[test]
fn machine_path_has_no_panics() {
    for rel in ["src/machine.rs", "src/fsm.rs"] {
        let full = read(rel);
        // Cut at the first test module (everything after is test code).
        let src = match full.find("\n#[cfg(test)]") {
            Some(i) => &full[..i],
            None => full.as_str(),
        };
        for (i, line) in src.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("///") {
                continue;
            }
            assert!(
                !line.contains("unwrap(")
                    && !line.contains("unwrap_or_else")
                    && !line.contains(".expect(")
                    && !line.contains("panic!("),
                "{rel}:{}: panic-site found: {}",
                i + 1,
                line.trim()
            );
        }
    }
}

/// No stringly rejections in the machine (typed ErrorCode; the all-caps
/// wire literals live in error.rs's wire() table only).
#[test]
fn machine_rejects_typed() {
    let re = regex::Regex::new(r#""[A-Z_]{4,}""#).unwrap();
    let machine = read("src/machine.rs");
    for line in machine.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with("///") {
            continue;
        }
        assert!(
            !re.is_match(line),
            "machine.rs contains a raw all-caps code literal: {}",
            line.trim()
        );
    }
}

/// The reachability gate (Beta 109, empty-start closed whitelist): every
/// `pub fn` in the lib must be CALLED somewhere — across src (lib + bin)
/// and the tests dir. A definition-only occurrence (count == 1) is
/// dead-by-definition. The whitelist starts EMPTY (the bin's calls count as
/// callers); an entry requires a citation comment, and adding one is a
/// visible reviewed act.
#[test]
fn every_pub_fn_is_reachable() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");

    // Collect all src files + test files.
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&src_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().map(|e| e == "rs").unwrap_or(false) {
            files.push(p);
        }
    }
    for entry in std::fs::read_dir(&tests_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().map(|e| e == "rs").unwrap_or(false) {
            files.push(p);
        }
    }

    // The lib's pub fn surface (definitions).
    let mut defined: Vec<String> = Vec::new();
    for f in &files {
        let src = std::fs::read_to_string(f).unwrap();
        for line in src.lines() {
            let trimmed = line.trim();
            // Inherent/module-level pub fns (trait impls use bare `fn`).
            if let Some(rest) = trimmed.strip_prefix("pub fn ") {
                defined.push(rest.split('(').next().unwrap_or("").to_string());
            }
        }
    }

    // The whitelist — starts EMPTY (Beta 109). An entry requires a citation
    // comment naming the extension's consumption.
    const WHITELIST: [(&str, &str); 0] = [];

    let all_src: String = files
        .iter()
        .map(|f| std::fs::read_to_string(f).unwrap())
        .collect::<Vec<_>>()
        .join("\n");

    let mut dead: Vec<String> = Vec::new();
    for name in &defined {
        let count = all_src.match_indices(name.as_str()).count();
        if count == 1 {
            // definition-only — dead unless whitelisted with a citation.
            let whitelisted = WHITELIST.iter().any(|(w, _)| w == name);
            if !whitelisted {
                dead.push(name.clone());
            }
        }
    }
    dead.sort();
    assert!(
        dead.is_empty(),
        "dead pub fns (definition-only, no caller across src+tests): {:?}",
        dead
    );
}

/// The F1-F4 deleted names are the gate's first absence assertions.
#[test]
fn deleted_dead_code_stays_deleted() {
    for rel in [
        "src/persistence.rs",
        "src/error.rs",
        "src/fsm.rs",
        "src/links.rs",
        "src/main.rs",
    ] {
        let src = read(rel);
        for name in [
            "log_error",
            "ErrorLogEntry",
            "state_name",
            "LinkDirective",
            "extract_wikilinks",
        ] {
            assert!(
                !src.contains(name),
                "{rel} must not contain the deleted symbol {name}"
            );
        }
    }
    // The duplication class is dead: main.rs has no local is_inside/
    // normalize_path DEFINITION (it imports the lib copy).
    let main = read("src/main.rs");
    assert!(
        !main.contains("fn is_inside(base: &std::path::Path")
            && !main.contains("fn normalize_path(path: &std::path::Path)"),
        "main.rs must not redefine the path helpers (the lib owns them)"
    );
}
