//! FSM shadow replay integration tests.
//!
//! Follows the consensus replay pattern (session_integration_test.rs):
//! spawn the real binary in shadow mode, drive it with fixture data,
//! assert on stderr output (FsmShadowWatcher uses eprintln!).
//!
//! Design (Rounds 25-26, all 3 agents converged):
//! - Capture stderr, NOT stdout (eprintln!)
//! - Initial state = LAST transition's `to` value
//! - Negative case uses complete→forming (genuinely invalid arc)
//! - Live session fixture sourced verbatim from team-ms7fouqk/state.jsonl

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;
use std::thread;

/// Transitions recorded by the real TS session (team-ms7fouqk/state.jsonl),
/// verbatim order. All 37-arc table checks pass for these.
const LIVE_SESSION_TRANSITIONS: &[(&str, &str)] = &[
    ("forming", "active"),
    ("active", "converged"),
    ("converged", "verifying"),
    ("verifying", "active"),
    ("active", "verifying"),
    ("verifying", "active"),
    ("active", "verifying"),
    ("verifying", "waiting_for_user"),
    ("waiting_for_user", "active"),
    ("active", "converged"),
    ("converged", "active"),
    ("active", "verifying"),
    ("verifying", "stopped"),
    ("stopped", "active"),
    ("active", "converged"),
    ("converged", "verifying"),
    ("verifying", "complete"),
    ("complete", "active"),
    ("active", "stopped"),
    ("stopped", "active"),
    ("active", "converged"),
    ("converged", "verifying"),
    ("verifying", "complete"),
    ("complete", "executing"),
    ("executing", "active"),
    ("active", "executing"),
    ("executing", "active"),
    ("active", "converged"),
    ("converged", "verifying"),
    ("verifying", "complete"),
    ("complete", "active"),
];

/// A valid happy-path chain not present verbatim in the live fixture.
const VALID_CHAIN: &[(&str, &str)] = &[
    ("forming", "active"),
    ("active", "converged"),
    ("converged", "verifying"),
    ("verifying", "complete"),
];

/// Write state_transition JSONL lines to a file.
fn write_state_jsonl(path: &std::path::Path, transitions: &[(&str, &str)]) {
    let mut f = std::fs::File::create(path).expect("create state.jsonl");
    let mut ts: u64 = 1000;
    for (from, to) in transitions {
        writeln!(
            f,
            r#"{{"type":"state_transition","from":"{}","to":"{}","ts":{}}}"#,
            from, to, ts
        )
        .expect("write transition");
        ts += 1000;
    }
}

/// Append ONE transition to an existing state.jsonl (simulates TS writing live).
fn append_transition(path: &std::path::Path, from: &str, to: &str) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open state.jsonl for append");
    writeln!(
        f,
        r#"{{"type":"state_transition","from":"{}","to":"{}","ts":{}}}"#,
        from, to, ts
    )
    .expect("append transition");
}

/// Spawn the shadow binary against the given state.jsonl, returning the child.
/// Caller must write consensus.jsonl first (shadow loop waits on it).
fn spawn_shadow(dir: &tempfile::TempDir) -> std::process::Child {
    let consensus_path = dir.path().join("consensus.jsonl");
    std::fs::write(&consensus_path, "").expect("write consensus.jsonl");
    Command::new("target/debug/pi-teammode-core")
        .arg("--shadow")
        .arg("--consensus-path")
        .arg(&consensus_path)
        .arg("--state-jsonl")
        .arg(dir.path().join("state.jsonl"))
        .arg("--output-dir")
        .arg(dir.path().join("shadow-output"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn shadow binary")
}

/// Kill the child and drain stderr to EOF (robust capture).
fn kill_and_capture(mut child: std::process::Child) -> String {
    child.kill().expect("kill shadow binary");
    let output = child.wait_with_output().expect("wait for shadow binary");
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// Spawn the shadow binary, wait for initial poll, kill, return stderr.
fn run_shadow_capture(dir: &tempfile::TempDir) -> String {
    // Empty consensus.jsonl must exist — shadow loop waits on it otherwise
    let consensus_path = dir.path().join("consensus.jsonl");
    std::fs::write(&consensus_path, "").expect("write consensus.jsonl");

    let output_dir = dir.path().join("shadow-output");
    let child = Command::new("target/debug/pi-teammode-core")
        .arg("--shadow")
        .arg("--consensus-path")
        .arg(&consensus_path)
        .arg("--state-jsonl")
        .arg(dir.path().join("state.jsonl"))
        .arg("--output-dir")
        .arg(&output_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn shadow binary");

    // Poll interval is 500ms — 1800ms = 3.6 cycles for slow CI
    thread::sleep(Duration::from_millis(1800));

    let mut child = child;
    child.kill().expect("kill shadow binary");
    let output = child.wait_with_output().expect("wait for shadow binary");
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// Test 1: the live session's own transitions replay consistently.
/// Shadow must derive the same final state TS recorded (Active) with
/// zero FSM MISMATCH warnings.
#[test]
fn fsm_replay_live_session_consistent() {
    let dir = tempfile::TempDir::new().unwrap();
    write_state_jsonl(&dir.path().join("state.jsonl"), LIVE_SESSION_TRANSITIONS);

    let stderr = run_shadow_capture(&dir);

    // TS's last recorded transition is complete→active → initial state Active
    assert!(
        stderr.contains("FSM initial state: Active"),
        "Shadow must derive Active (TS last state). stderr: {}",
        stderr
    );
    // A consistent replay must not flag any MISMATCH
    assert!(
        !stderr.contains("FSM MISMATCH"),
        "Live session replay must have zero mismatches. stderr: {}",
        stderr
    );
}

/// Test 2: a valid transition chain is detected transition-by-transition
/// with no false MISMATCH positives.
#[test]
fn fsm_valid_transition_chain() {
    let dir = tempfile::TempDir::new().unwrap();
    write_state_jsonl(&dir.path().join("state.jsonl"), VALID_CHAIN);

    let stderr = run_shadow_capture(&dir);

    assert!(
        stderr.contains("FSM initial state: Complete"),
        "Chain ends at complete. stderr: {}",
        stderr
    );
    assert!(
        !stderr.contains("FSM MISMATCH"),
        "Valid chain must not flag mismatches. stderr: {}",
        stderr
    );
}

/// Test 3: an illegal transition (complete→forming) is flagged as MISMATCH.
/// complete→forming is genuinely invalid: Complete's targets are
/// [Active, Executing, Stopped, Complete] — Forming is unreachable.
#[test]
fn fsm_illegal_transition_flagged() {
    let dir = tempfile::TempDir::new().unwrap();
    write_state_jsonl(
        &dir.path().join("state.jsonl"),
        &[("complete", "forming")],
    );

    let stderr = run_shadow_capture(&dir);

    assert!(
        stderr.contains("FSM MISMATCH"),
        "complete→forming must be flagged. stderr: {}",
        stderr
    );
}

/// Test 5: THE real use case — shadow watches a LIVE session.
/// TS appends transitions after the initial poll; the watcher must
/// detect each one incrementally via the report_changes path.
/// Includes a self-loop (active→active) which must produce no spurious output.
#[test]
fn fsm_live_append_detected_incrementally() {
    let dir = tempfile::TempDir::new().unwrap();
    let state_path = dir.path().join("state.jsonl");

    // Initial history exists before shadow starts (session in progress)
    write_state_jsonl(&state_path, &[("forming", "active")]);

    let child = spawn_shadow(&dir);

    // Let initial poll complete
    thread::sleep(Duration::from_millis(1200));

    // Self-loop FIRST: derived is still Active (from init), so active→active
    // must be a genuine no-op — no change line, no mismatch.
    append_transition(&state_path, "active", "active");
    thread::sleep(Duration::from_millis(1200));

    // TS appends transitions WHILE shadow is watching (legal arcs)
    append_transition(&state_path, "active", "converged");
    thread::sleep(Duration::from_millis(1200));
    append_transition(&state_path, "converged", "verifying");
    thread::sleep(Duration::from_millis(1200));

    let stderr = kill_and_capture(child);

    assert!(
        stderr.contains("FSM initial state: Active"),
        "Initial history must derive Active. stderr: {}",
        stderr
    );
    // Watcher prints unicode arrow (→)
    assert!(
        stderr.contains("FSM: Active → Converged"),
        "Live append must be detected. stderr: {}",
        stderr
    );
    assert!(
        stderr.contains("FSM: Converged → Verifying"),
        "Second live append must be detected. stderr: {}",
        stderr
    );
    // Self-loop must NOT produce an FSM change line (to != derived guard)
    assert!(
        !stderr.contains("FSM: Active → Active"),
        "Self-loop must not produce a change line. stderr: {}",
        stderr
    );
    assert!(
        !stderr.contains("FSM MISMATCH"),
        "Valid live appends must not flag mismatches. stderr: {}",
        stderr
    );
}

/// Test 6: live append of an ILLEGAL transition must be flagged on the
/// incremental path (not just at init).
#[test]
fn fsm_live_append_illegal_flagged() {
    let dir = tempfile::TempDir::new().unwrap();
    let state_path = dir.path().join("state.jsonl");

    write_state_jsonl(&state_path, &[("forming", "active")]);

    let child = spawn_shadow(&dir);

    // Let initial poll complete
    thread::sleep(Duration::from_millis(1200));

    // TS records a genuinely illegal transition live: complete→forming
    append_transition(&state_path, "complete", "forming");
    thread::sleep(Duration::from_millis(1200));

    let stderr = kill_and_capture(child);

    assert!(
        stderr.contains("FSM MISMATCH"),
        "Live illegal append must be flagged. stderr: {}",
        stderr
    );
}

/// Test 7: empty state.jsonl at start → Forming initial state.
#[test]
fn fsm_empty_state_file() {
    let dir = tempfile::TempDir::new().unwrap();
    let state_path = dir.path().join("state.jsonl");
    std::fs::write(&state_path, "").expect("write empty state.jsonl");

    let stderr = run_shadow_capture(&dir);

    assert!(
        stderr.contains("FSM initial state: Forming"),
        "Empty file must derive Forming. stderr: {}",
        stderr
    );
}

/// Test 8: a recreated/truncated state.jsonl must self-heal — reset offset,
/// re-scan from start, and continue detecting transitions.
#[test]
fn fsm_truncation_recovery() {
    let dir = tempfile::TempDir::new().unwrap();
    let state_path = dir.path().join("state.jsonl");

    // Original file is LARGER (3 transitions) so the recreated file
    // (1 shorter transition) is genuinely smaller — triggers the shrink path.
    write_state_jsonl(
        &state_path,
        &[
            ("forming", "active"),
            ("active", "converged"),
            ("converged", "verifying"),
        ],
    );

    let child = spawn_shadow(&dir);

    // Let initial poll complete (last_offset = size of initial file)
    thread::sleep(Duration::from_millis(1200));

    // Recreate the file (truncate + fresh content) — simulates session restart.
    // forming→active is valid (Forming only allows Active/Stopped/Forming).
    write_state_jsonl(&state_path, &[("forming", "active")]);
    thread::sleep(Duration::from_millis(1200));

    let stderr = kill_and_capture(child);

    assert!(
        stderr.contains("state.jsonl shrunk"),
        "Truncation must be detected. stderr: {}",
        stderr
    );
    assert!(
        stderr.contains("FSM: Forming → Active"),
        "Re-scan must detect the fresh content. stderr: {}",
        stderr
    );
}

/// Test 4: step-by-step typed replay — every derived state must match
/// the transition's `to` value, using the library (not the binary).
#[test]
fn fsm_replay_step_by_step_typed() {
    use pi_teammode_core::fsm::{derive_current_state, SessionState};
    use pi_teammode_core::ConsensusEvent;

    let mut events: Vec<ConsensusEvent> = Vec::new();
    for (i, (from, to)) in LIVE_SESSION_TRANSITIONS.iter().enumerate() {
        events.push(ConsensusEvent::StateTransition {
            from: (*from).into(),
            to: (*to).into(),
            trigger: "replay".into(),
            actor: "system".into(),
            ts: 1000 + i as u64,
        });
        let derived = derive_current_state(&events);
        let expected = SessionState::from_name(to);
        assert_eq!(
            derived, expected,
            "Step {}: derived {:?} must equal transition target {:?}",
            i + 1, derived, expected
        );
    }
}
