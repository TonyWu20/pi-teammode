use std::io::{BufRead, BufReader, Write};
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

    // Phase 7: Error — unknown agent
    let resp = session.send(&mut alpha, r#"{"op":"vote","agent":"Delta","vote":"converged"}"#);
    assert!(!resp["ok"].as_bool().unwrap(), "Unknown agent must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "INVALID_VOTE");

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
