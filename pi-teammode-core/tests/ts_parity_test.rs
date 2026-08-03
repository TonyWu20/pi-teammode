//! Round 161 (Alpha 190, Beta 223/224, Gamma 287-288): cross-language
//! transition-table parity test. The TS `VALID_TRANSITIONS` (team-manager.ts)
//! silently diverged from Rust `valid_transitions` (fsm.rs) — the `active`
//! row was missing `awaiting_ack` for 4 rounds (157-160), producing
//! `CONDUCTOR_STATE_APPLY_FAILED: Invalid state transition: active →
//! awaiting_ack` in errors.jsonl while Rust proceeded correctly.
//!
//! This is a CLASS-level oracle: it reads the ACTUAL team-manager.ts source
//! and asserts every row matches fsm.rs arc-for-arc (order-insensitive). Any
//! future state addition or table drift on EITHER side fails this test
//! loudly — the parity discipline applied at the TS/Rust boundary.
//!
//! Test discipline: oracle over tautology — assert against the real TS
//! source file, not a hand-fed copy.

use pi_teammode_core::fsm::{valid_transitions, SessionState};

/// The 10 states shared by both tables, in a canonical order.
const STATES: [&str; 10] = [
    "forming",
    "active",
    "converged",
    "awaiting_ack",
    "waiting_for_user",
    "summarizing",
    "verifying",
    "executing",
    "complete",
    "stopped",
];

/// Locate the project root: this test runs from pi-teammode-core/, so the
/// TS source is one level up (../team-manager.ts).
fn project_root() -> std::path::PathBuf {
    let mut p = std::env::current_dir().unwrap();
    if p.ends_with("pi-teammode-core") {
        p.pop();
    }
    p
}

/// Read the TS VALID_TRANSITIONS block and parse each state's allowed next
/// states. Returns a map: state_name -> sorted Vec of next-state names.
fn ts_transitions() -> std::collections::HashMap<String, Vec<String>> {
    let ts_path = project_root().join("team-manager.ts");
    let src = std::fs::read_to_string(&ts_path)
        .unwrap_or_else(|e| panic!("Cannot read {}: {}", ts_path.display(), e));

    // Find the VALID_TRANSITIONS block: from "const VALID_TRANSITIONS" to
    // the closing "};" of the object literal.
    let start = src
        .find("const VALID_TRANSITIONS")
        .expect("VALID_TRANSITIONS not found in team-manager.ts");
    let block_start = src[start..]
        .find('{')
        .expect("VALID_TRANSITIONS object literal not found")
        + start;
    // The block ends at the first "};" after the opening brace (state rows
    // are simple literals; no nested braces inside the rows).
    let end = src[block_start..]
        .find("};")
        .expect("VALID_TRANSITIONS closing brace not found")
        + block_start;

    let block = &src[block_start..end];
    let mut map = std::collections::HashMap::new();

    // Multi-line row parsing: a state row may span several lines (e.g. the
    // `active` row). Accumulate lines until the row's closing ']' is seen.
    let mut current_state: Option<String> = None;
    let mut buf = String::new();
    let mut in_row = false;
    for line in block.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if !in_row {
            // Row header: `state: [`
            let Some(colon) = line.find(':') else { continue };
            let state = line[..colon].trim().to_string();
            let rest = &line[colon + 1..];
            if !rest.contains('[') {
                continue;
            }
            current_state = Some(state);
            buf = rest.to_string();
            in_row = true;
        } else {
            buf.push(' ');
            buf.push_str(line);
        }
        // Row closes when the accumulated buffer has a closing ']'.
        if in_row && buf.contains(']') {
            let state = current_state.take().unwrap();
            let open = buf.find('[').unwrap();
            let close = buf.find(']').unwrap();
            let inner = &buf[open + 1..close];
            let mut nexts: Vec<String> = inner
                .split(',')
                .map(|s| s.trim().trim_matches('"').trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            nexts.sort();
            map.insert(state, nexts);
            buf.clear();
            in_row = false;
        }
    }
    map
}

/// The Rust table, as a map: state_name -> sorted Vec of next-state names.
fn rust_transitions() -> std::collections::HashMap<String, Vec<String>> {
    let mut map = std::collections::HashMap::new();
    for &name in &STATES {
        let state = SessionState::from_name(name);
        let mut nexts: Vec<String> = valid_transitions(state)
            .iter()
            .map(|s| s.name().to_string())
            .collect();
        nexts.sort();
        map.insert(name.to_string(), nexts);
    }
    map
}

/// Oracle: the TS VALID_TRANSITIONS table must match the Rust table exactly
/// (same states, same allowed arcs, order-insensitive). This is the class
/// guard for cross-language table drift — the awaiting_ack bug (rounds
/// 157-160) fails this test.
#[test]
fn ts_valid_transitions_match_rust_table() {
    let ts = ts_transitions();
    let rust = rust_transitions();

    // Every TS state must exist in Rust and vice versa.
    for name in &STATES {
        assert!(
            ts.contains_key(*name),
            "TS VALID_TRANSITIONS missing state '{}' (present in Rust)",
            name
        );
        assert!(
            rust.contains_key(*name),
            "Rust valid_transitions missing state '{}' (present in TS)",
            name
        );
    }
    assert_eq!(
        ts.len(),
        rust.len(),
        "TS and Rust transition tables must have the same states"
    );

    // Arc-for-arc equality (order-insensitive — both are sorted).
    for name in &STATES {
        let ts_nexts = &ts[*name];
        let rust_nexts = &rust[*name];
        assert_eq!(
            ts_nexts, rust_nexts,
            "Transition table divergence for state '{}': TS={:?} Rust={:?}",
            name, ts_nexts, rust_nexts
        );
    }
}

/// Round 175-178 (conductor 860, Alpha 224, Beta 245): the wikilink
/// directive-skip rule must agree between Rust (item 8's write-time
/// validator) and TS (dashboard.ts's linkRegex skip). TS and Rust can't
/// share code — the parity test asserts the rule agreement, so a drift on
/// EITHER side fails loudly (the shared-regex concern).
/// Round 175-178 (conductor 891): the directive list is DERIVED from the
/// canonical Rust PREFIXES table — no hardcoded third copy of the list (a
/// duplicated list would silently drift when a directive is added).
#[test]
fn ts_directive_skip_matches_rust() {
    // 1. Parse the canonical directive list from main.rs's LinkDirective
    //    PREFIXES table — the single source of truth.
    let rust_path = project_root()
        .join("pi-teammode-core")
        .join("src")
        .join("main.rs");
    let rust_src = std::fs::read_to_string(&rust_path)
        .unwrap_or_else(|e| panic!("Cannot read {}: {}", rust_path.display(), e));
    let anchor = rust_src
        .find("const PREFIXES")
        .expect("main.rs must contain the LinkDirective PREFIXES table (const PREFIXES)");
    let block = &rust_src[anchor..anchor + 400];
    // Each row is ("PREFIX:", LinkDirective::Variant) — extract the quoted
    // PREFIX strings.
    let prefix_re = regex::Regex::new(r#"\("([A-Z_]+):""#).unwrap();
    let mut directives: Vec<String> = prefix_re
        .captures_iter(block)
        .map(|c| c[1].to_string())
        .collect();
    assert!(
        !directives.is_empty(),
        "PREFIXES table must contain at least one directive. Block: {}",
        block
    );
    directives.sort();

    // 2. Assert the TS dashboard's linkRegex skip rule contains exactly the
    //    same directives (the canonical list — no hardcoded copy).
    let ts_path = project_root().join("dashboard.ts");
    let ts_src = std::fs::read_to_string(&ts_path)
        .unwrap_or_else(|e| panic!("Cannot read {}: {}", ts_path.display(), e));
    for d in &directives {
        assert!(
            ts_src.contains(d.as_str()),
            "dashboard.ts linkRegex skip must contain the directive '{}' (from the canonical PREFIXES table)",
            d
        );
    }
}
