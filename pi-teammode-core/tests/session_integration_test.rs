use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

struct TestSession {
    dir: tempfile::TempDir,
    child: Child,
    socket_path: String,
}

impl TestSession {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Round 110 fix (Gamma 176): the consensus roster comes from
        // config.json and the lifecycle gate requires state.jsonl to show
        // active. The real TS session creates both before agents connect —
        // the test fixture must mirror that (oracle over tautology: derive
        // inputs from the real wiring).
        std::fs::write(
            dir.path().join("config.json"),
            r#"
            {
              "id": "test-session",
              "agents": [
                { "name": "Alpha" },
                { "name": "Beta" },
                { "name": "Gamma" }
              ]
            }
            "#,
        )
        .unwrap();
        // v8.3: the machine's durable state is the MARK (written by the
        // extension before agents connect — team-manager.ts:245-248). The
        // machine boots active; the audit records the lifecycle.
        std::fs::create_dir_all(dir.path().join("topics")).unwrap();
        std::fs::write(
            dir.path().join("mark.jsonl"),
            "{\"state\":\"active\",\"round\":1}\n",
        )
        .unwrap();
        let socket_path = dir.path().join("write.sock");
        let _ = std::fs::remove_file(&socket_path);
        let child = Command::new(env!("CARGO_BIN_EXE_pi-teammode-core"))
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
        // Round 110 fix: drain async pushes (inbox_write etc.) until the
        // actual RESPONSE arrives. Consensus side effects push notifications
        // to agent sockets asynchronously; a single read_line can consume a
        // push instead of the reply (mirrors how the TS extension routes
        // socket lines by op).
        // Round 140: tolerate non-JSON/partial lines (server eprintln can
        // interleave; a line may be split across reads) — keep reading until
        // a response with "ok" is parsed.
        loop {
            let mut response = String::new();
            reader.read_line(&mut response).unwrap();
            if response.trim().is_empty() {
                continue;
            }
            let v: serde_json::Value = match serde_json::from_str(&response) {
                Ok(v) => v,
                Err(_) => continue, // non-JSON noise — keep reading
            };
            if v.get("ok").is_some() {
                return v;
            }
            // Skip pushes (e.g. {"op":"inbox_write",...}) — keep reading.
        }
    }

    fn audit_file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("audit.jsonl")).unwrap_or_default()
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

    // Phase 2: Round 1 — all converge. FINAL_CALL issued first; consensus
    // declared only after ALL agents explicitly ack ok (Round 151, conductor
    // 674). Send the acks, then wait for consensus.
    session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    session.send(
        &mut beta,
        r#"{"op":"vote","agent":"Beta","vote":"converged"}"#,
    );
    session.send(
        &mut gamma,
        r#"{"op":"vote","agent":"Gamma","vote":"converged"}"#,
    );

    // Wait for the FINAL_CALL event to land, then ack ok from all three.
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.audit_file();
        if content.contains("final_call") && content.contains("\"round\":1") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(content.contains("final_call"), "FINAL_CALL must be issued");

    // Explicit ACKs (Round 151): consensus claims only when ALL ack ok.
    session.send(
        &mut alpha,
        r#"{"op":"final_call_ack","agent":"Alpha","ack":"ok"}"#,
    );
    session.send(
        &mut beta,
        r#"{"op":"final_call_ack","agent":"Beta","ack":"ok"}"#,
    );
    session.send(
        &mut gamma,
        r#"{"op":"final_call_ack","agent":"Gamma","ack":"ok"}"#,
    );

    // Wait for consensus_reached (after all acks)
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.audit_file();
        if content.contains("consensus_reached") && content.contains("\"round\":1") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("consensus_reached"),
        "Round 1 must reach consensus (after all acks)"
    );
    assert!(content.contains("\"round\":1"), "Round 1 consensus event");

    // Phase 3: Health check
    let state = session.send(&mut alpha, r#"{"op":"get_state"}"#);
    assert!(state["ok"].as_bool().unwrap());
    assert!(state["message"].as_str().unwrap().contains("uptime"));

    // Round 110 lifecycle gate: votes outside ACTIVE are rejected. After
    // v8.3 lifecycle: after round-1 consensus the machine is in Converged;
    // a revision verdict (G9) returns it to Active — the machine's own
    // transition, no state.jsonl writes.
    std::fs::write(session.dir.path().join("summary-1.md"), "# Summary\n").unwrap();
    session.send(
        &mut beta,
        r#"{"op":"summary_verify","agent":"Beta","action":"revision_needed"}"#,
    );
    thread::sleep(Duration::from_millis(300));

    // Phase 4: Round 2 — 2 converge, 1 dissents
    session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    session.send(
        &mut beta,
        r#"{"op":"vote","agent":"Beta","vote":"converged"}"#,
    );
    session.send(
        &mut gamma,
        r#"{"op":"vote","agent":"Gamma","vote":"needs_discussion"}"#,
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.audit_file();
        if content.contains("needs_discussion") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("needs_discussion"),
        "Round 2 must be needs_discussion; audit: {}",
        content
    );

    // Round 2 dissent → the machine stays active (a needs_discussion
    // outcome is a self-loop — the round restarts in-place). Round 3
    // proceeds directly.
    // Phase 5: Round 3 — vote change (dissent → converge)
    session.send(
        &mut gamma,
        r#"{"op":"vote","agent":"Gamma","vote":"needs_discussion"}"#,
    );
    session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    session.send(
        &mut beta,
        r#"{"op":"vote","agent":"Beta","vote":"converged"}"#,
    );
    // Gamma changes to converged
    session.send(
        &mut gamma,
        r#"{"op":"vote","agent":"Gamma","vote":"converged"}"#,
    );
    // Alpha and Beta vote again
    session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    session.send(
        &mut beta,
        r#"{"op":"vote","agent":"Beta","vote":"converged"}"#,
    );

    // Round 3 all converge → FINAL_CALL → all agents must ACK ok (Round
    // 151) → consensus. Send acks, then wait.
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut content;
    loop {
        content = session.audit_file();
        if content.matches("final_call").count() >= 2 {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    session.send(
        &mut alpha,
        r#"{"op":"final_call_ack","agent":"Alpha","ack":"ok"}"#,
    );
    session.send(
        &mut beta,
        r#"{"op":"final_call_ack","agent":"Beta","ack":"ok"}"#,
    );
    session.send(
        &mut gamma,
        r#"{"op":"final_call_ack","agent":"Gamma","ack":"ok"}"#,
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut content;
    loop {
        content = session.audit_file();
        let count = content.matches("consensus_reached").count()
            + content.matches("needs_discussion").count();
        if count >= 3 {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    let count =
        content.matches("consensus_reached").count() + content.matches("needs_discussion").count();
    assert!(
        count >= 3,
        "Expected 3+ consensus outcomes (one per round), got {}",
        count
    );

    // Phase 6: Error — malformed JSON
    let mut err_stream = session.connect();
    let bad_msg = "{\"op\":\"vote\",\"agent\":\"Alpha\"";
    writeln!(err_stream, "{}", bad_msg).unwrap();
    let mut reader = BufReader::new(err_stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let err: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(
        !err["ok"].as_bool().unwrap(),
        "Malformed JSON must return error"
    );
    assert_eq!(err["code"].as_str().unwrap(), "PARSE_ERROR");

    // Phase 7: Error — identity mismatch (A1 fix: socket subscribed as Alpha cannot vote as Delta)
    let resp = session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Delta","vote":"converged"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "Identity mismatch must be rejected"
    );
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "IDENTITY_MISMATCH",
        "A1 fix: socket subscribed as Alpha cannot vote as Delta"
    );

    // Also test: truly unknown agent (not subscribed at all) via its own socket
    let mut delta = session.connect();
    let resp = session.send(
        &mut delta,
        r#"{"op":"vote","agent":"Delta","vote":"converged"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "Unsubscribed agent must be rejected"
    );
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "INVALID_VOTE",
        "Delta not subscribed — must get INVALID_VOTE"
    );

    // Phase 8: All responses are valid JSON with "ok" field
    let tests = vec![
        r#"{"op":"get_state"}"#,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
        r#"{"op":"subscribe","agent":"Extra"}"#,
    ];
    for msg in tests {
        let resp = session.send(&mut alpha, msg);
        assert!(
            resp.get("ok").is_some(),
            "Every response must have 'ok' field: {}",
            msg
        );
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
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "A3: Oversized payload must be rejected"
    );
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "PAYLOAD_TOO_LARGE",
        "A3: Must return PAYLOAD_TOO_LARGE, not a parse error"
    );
    assert!(
        resp["recoverable"].as_bool().unwrap(),
        "A3: Payload error must be recoverable"
    );
}

/// A4 adversarial test: empty agent name rejected over real socket.
#[test]
fn a4_empty_agent_name_rejected() {
    let session = TestSession::start();
    let mut client = session.connect();

    // Subscribe with empty agent name
    let resp = session.send(&mut client, r#"{"op":"subscribe","agent":""}"#);
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "A4: Empty agent subscribe must be rejected"
    );
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "INVALID_AGENT",
        "A4: Must return INVALID_AGENT"
    );

    // Also test: 65-char agent name (exceeds max 64)
    let long_name = "A".repeat(65);
    let msg = format!(r#"{{"op":"subscribe","agent":"{}"}}"#, long_name);
    let resp = session.send(&mut client, &msg);
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "A4: 65-char agent name must be rejected"
    );
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "INVALID_AGENT",
        "A4: Long name must return INVALID_AGENT"
    );
}

/// A4 (variant): vote with empty agent name — identity check fires first (A1 before A4)
/// Subscribed as "Real", voting as "" → IDENTITY_MISMATCH from A1 gate
#[test]
fn a4_vote_with_empty_agent_triggers_identity_check_first() {
    let session = TestSession::start();
    let mut client = session.connect();
    session.send(&mut client, r#"{"op":"subscribe","agent":"Real"}"#);

    let resp = session.send(
        &mut client,
        r#"{"op":"vote","agent":"","vote":"converged"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "A4: Empty agent in vote must be rejected"
    );
    // A1 identity gate fires before A4 name validation
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "IDENTITY_MISMATCH",
        "A4: Empty agent triggers identity mismatch first (Real vs '')"
    );
}
