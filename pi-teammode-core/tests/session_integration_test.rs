use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::time::Duration;
use std::thread;

struct TestSession {
    dir: tempfile::TempDir,
    child: Child,
    socket_path: String,
}

impl TestSession {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("write.sock");
        let _ = std::fs::remove_file(&socket_path);
        let child = Command::new("target/debug/pi-teammode-core")
            .arg("--whiteboard-dir")
            .arg(dir.path())
            .arg("--socket-path")
            .arg(&socket_path)
            .spawn()
            .expect("Failed to start server");
        thread::sleep(Duration::from_millis(300));
        TestSession {
            dir,
            child,
            socket_path: socket_path.to_str().unwrap().into(),
        }
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.socket_path).expect("Failed to connect")
    }

    fn send(&self, stream: &mut UnixStream, msg: &str) -> serde_json::Value {
        writeln!(stream, "{}", msg).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        serde_json::from_str(&response).unwrap()
    }

    fn consensus_file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("consensus.jsonl")).unwrap_or_default()
    }
}

impl Drop for TestSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[test]
fn session_multi_round_converge_dissent_and_vote_change() {
    let session = TestSession::start();
    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();

    // Phase 1: Three agents subscribe
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Alpha subscribe");
    let resp = session.send(&mut beta, r#"{"op":"subscribe","agent":"Beta"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Beta subscribe");
    let resp = session.send(&mut gamma, r#"{"op":"subscribe","agent":"Gamma"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Gamma subscribe");

    // Phase 2: Round 1 — all converge
    session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    session.send(&mut beta, r#"{"op":"vote","agent":"Beta","vote":"converged"}"#);
    session.send(&mut gamma, r#"{"op":"vote","agent":"Gamma","vote":"converged"}"#);

    let content = session.consensus_file();
    assert!(content.contains("consensus_reached"), "Round 1 must reach consensus");
    assert!(content.contains("\"round\":1"), "Round 1 consensus event");

    // Phase 3: Health check
    let state = session.send(&mut alpha, r#"{"op":"get_state"}"#);
    assert!(state["ok"].as_bool().unwrap());
    assert!(state["message"].as_str().unwrap().contains("uptime"));

    // Phase 4: Round 2 — 2 converge, 1 dissents
    session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    session.send(&mut beta, r#"{"op":"vote","agent":"Beta","vote":"converged"}"#);
    session.send(&mut gamma, r#"{"op":"vote","agent":"Gamma","vote":"needs_discussion"}"#);

    let content = session.consensus_file();
    assert!(content.contains("needs_discussion"), "Round 2 must be needs_discussion");

    // Phase 5: Round 3 — vote change (dissent → converge)
    session.send(&mut gamma, r#"{"op":"vote","agent":"Gamma","vote":"needs_discussion"}"#);
    session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    session.send(&mut beta, r#"{"op":"vote","agent":"Beta","vote":"converged"}"#);
    // Gamma changes to converged
    session.send(&mut gamma, r#"{"op":"vote","agent":"Gamma","vote":"converged"}"#);
    // Alpha and Beta vote again
    session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    session.send(&mut beta, r#"{"op":"vote","agent":"Beta","vote":"converged"}"#);

    let content = session.consensus_file();
    let count = content.matches("consensus_reached").count();
    assert!(count >= 3, "Expected 3+ consensus_reached events (one per round), got {}", count);

    // Phase 6: Error — malformed JSON
    let mut err_stream = session.connect();
    let bad_msg = "{\"op\":\"vote\",\"agent\":\"Alpha\"";
    writeln!(err_stream, "{}", bad_msg).unwrap();
    let mut reader = BufReader::new(err_stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let err: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(!err["ok"].as_bool().unwrap(), "Malformed JSON must return error");
    assert_eq!(err["code"].as_str().unwrap(), "PARSE_ERROR");

    // Phase 7: Error — identity mismatch (A1 fix: socket subscribed as Alpha cannot vote as Delta)
    let resp = session.send(&mut alpha, r#"{"op":"vote","agent":"Delta","vote":"converged"}"#);
    assert!(!resp["ok"].as_bool().unwrap(), "Identity mismatch must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "IDENTITY_MISMATCH",
        "A1 fix: socket subscribed as Alpha cannot vote as Delta");

    // Also test: truly unknown agent (not subscribed at all) via its own socket
    let mut delta = session.connect();
    let resp = session.send(&mut delta, r#"{"op":"vote","agent":"Delta","vote":"converged"}"#);
    assert!(!resp["ok"].as_bool().unwrap(), "Unsubscribed agent must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "INVALID_VOTE",
        "Delta not subscribed — must get INVALID_VOTE");

    // Phase 8: All responses are valid JSON with "ok" field
    let tests = vec![
        r#"{"op":"get_state"}"#,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
        r#"{"op":"subscribe","agent":"Extra"}"#,
    ];
    for msg in tests {
        let resp = session.send(&mut alpha, msg);
        assert!(resp.get("ok").is_some(), "Every response must have 'ok' field: {}", msg);
    }
}

/// A3 adversarial test: payload size gate over real socket.
/// 1.5MB payload must be rejected with PAYLOAD_TOO_LARGE.
#[test]
fn a3_payload_gate_rejects_oversized_message() {
    let session = TestSession::start();
    let mut client = session.connect();

    // Build a 1.5MB JSON message (exceeds 1MB MAX_MSG_SIZE)
    let oversized_reason = "x".repeat(1_500_000);
    let large_msg = format!(
        r#"{{"op":"vote","agent":"Test","vote":"converged","reason":"{}"}}"#,
        oversized_reason
    );

    // Must be rejected before deserialization
    let resp = session.send(&mut client, &large_msg);
    assert!(!resp["ok"].as_bool().unwrap(),
        "A3: Oversized payload must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "PAYLOAD_TOO_LARGE",
        "A3: Must return PAYLOAD_TOO_LARGE, not a parse error");
    assert!(resp["recoverable"].as_bool().unwrap(),
        "A3: Payload error must be recoverable");
}

/// A4 adversarial test: empty agent name rejected over real socket.
#[test]
fn a4_empty_agent_name_rejected() {
    let session = TestSession::start();
    let mut client = session.connect();

    // Subscribe with empty agent name
    let resp = session.send(&mut client, r#"{"op":"subscribe","agent":""}"#);
    assert!(!resp["ok"].as_bool().unwrap(),
        "A4: Empty agent subscribe must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "INVALID_AGENT",
        "A4: Must return INVALID_AGENT");

    // Also test: 65-char agent name (exceeds max 64)
    let long_name = "A".repeat(65);
    let msg = format!(r#"{{"op":"subscribe","agent":"{}"}}"#, long_name);
    let resp = session.send(&mut client, &msg);
    assert!(!resp["ok"].as_bool().unwrap(),
        "A4: 65-char agent name must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "INVALID_AGENT",
        "A4: Long name must return INVALID_AGENT");
}

/// A4 (variant): vote with empty agent name — identity check fires first (A1 before A4)
/// Subscribed as "Real", voting as "" → IDENTITY_MISMATCH from A1 gate
#[test]
fn a4_vote_with_empty_agent_triggers_identity_check_first() {
    let session = TestSession::start();
    let mut client = session.connect();
    session.send(&mut client, r#"{"op":"subscribe","agent":"Real"}"#);

    let resp = session.send(&mut client, r#"{"op":"vote","agent":"","vote":"converged"}"#);
    assert!(!resp["ok"].as_bool().unwrap(),
        "A4: Empty agent in vote must be rejected");
    // A1 identity gate fires before A4 name validation
    assert_eq!(resp["code"].as_str().unwrap(), "IDENTITY_MISMATCH",
        "A4: Empty agent triggers identity mismatch first (Real vs '')");
}

/// A8 adversarial test: events survive a flush failure (read-only filesystem).
/// Tests the fix: last_flushed advanced AFTER successful I/O, not before.
#[test]
fn a8_flush_failure_does_not_lose_events() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("test.jsonl");
    let store = pi_teammode_core::persistence::EventStore::open(&path).unwrap();

    // Push a base event and flush successfully
    store.push(pi_teammode_core::ConsensusEvent::RoundStart { round: 1, ts: 1000 });
    store.flush().unwrap();
    assert_eq!(
        pi_teammode_core::persistence::EventStore::open(&path).unwrap().all_events().len(),
        1
    );

    // Make file read-only so subsequent writes fail
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

    // Push a second event (in memory)
    store.push(pi_teammode_core::ConsensusEvent::Vote {
        round: 1,
        agent: "Alpha".into(),
        vote: pi_teammode_core::VoteType::Converged,
        reason: None,
        ts: 2000,
    });

    // Flush MUST fail — file is read-only
    let result = store.flush();
    assert!(result.is_err(), "A8: Flush must fail on read-only filesystem");

    // Restore permissions
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Re-open from disk — should have ONLY 1 event (RoundStart)
    // The Vote event was in pending but never flushed due to I/O failure
    let store_reloaded = pi_teammode_core::persistence::EventStore::open(&path).unwrap();
    assert_eq!(
        store_reloaded.all_events().len(),
        1,
        "A8: Only RoundStart should be on disk (Vote flush failed and was not advanced)"
    );

    // The in-memory store should still have both events (pending for retry)
    assert_eq!(
        store.all_events().len(),
        2,
        "A8: In-memory store should still have both events for retry"
    );

    // Retry flush — should succeed now
    store.flush().unwrap();
    let store_retried = pi_teammode_core::persistence::EventStore::open(&path).unwrap();
    assert_eq!(
        store_retried.all_events().len(),
        2,
        "A8: After retry, both events should be on disk"
    );
}
