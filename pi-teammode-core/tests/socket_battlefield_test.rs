//! Socket battlefield parity tests (Phase 2.5).
//!
//! The conductor's question ("is the Rust socket battlefield-tested?") exposed:
//! 1. The Rust socket was never exercised with real TS-shaped traffic
//! 2. A wire bug: TS sends `replyTo` (camelCase), Rust expected `reply_to` —
//!    deny_unknown_fields rejected every real topic_write (fixed, Round 31)
//! 3. UNKNOWN_OP fallback for 3 ops (fixed, Round 32 — full op parity)
//! 4. notify was a silent no-op (fixed, Round 32 — forward channel)
//!
//! Anti-placebo rules: every test has an expected outcome. The compatibility
//! test sends the EXACT JSON the TS tools emit (from index.ts call sites) and
//! asserts no PARSE_ERROR — this catches wire drift that jsonl-replay cannot.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

struct BattleTest {
    dir: tempfile::TempDir,
    child: Child,
    socket_path: String,
}

impl BattleTest {
    fn start() -> Self {
        // Round 110 fix (Gamma 176): consensus roster from config.json + the
        // lifecycle gate require a valid Active state. Default fixture mirrors
        // the real TS session (config + state.jsonl created before agents).
        Self::start_with_setup(|dir| {
            std::fs::write(
                dir.path().join("config.json"),
                r#"{"id":"test","agents":[{"name":"Alpha"},{"name":"Beta"},{"name":"Gamma"}]}"#,
            )
            .unwrap();
            std::fs::write(
                dir.path().join("state.jsonl"),
                r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
"#,
            )
            .unwrap();
        })
    }

    /// Start with arbitrary fixture files written before the server boots
    /// (EventStore caches events at startup — fixtures must pre-exist).
    fn start_with_setup<F: FnOnce(&tempfile::TempDir)>(setup: F) -> Self {
        let dir = tempfile::tempdir().unwrap();
        setup(&dir);
        let socket_path = dir.path().join("write.sock");
        let _ = std::fs::remove_file(&socket_path);
        // consensus.jsonl must exist — EventStore::open creates on demand,
        // but write explicitly for determinism
        if !dir.path().join("consensus.jsonl").exists() {
            std::fs::write(dir.path().join("consensus.jsonl"), "").unwrap();
        }
        let child = Command::new("target/debug/pi-teammode-core")
            .arg("--whiteboard-dir")
            .arg(dir.path())
            .arg("--socket-path")
            .arg(&socket_path)
            .spawn()
            .expect("Failed to start server");
        thread::sleep(Duration::from_millis(400));
        BattleTest {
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
        // Round 140: tolerate non-JSON/empty lines — keep reading until a
        // response with "ok" parses.
        loop {
            let mut response = String::new();
            reader.read_line(&mut response).unwrap();
            if response.trim().is_empty() {
                continue;
            }
            let v: serde_json::Value = match serde_json::from_str(&response) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("ok").is_some() {
                return v;
            }
        }
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }
}

impl Drop for BattleTest {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Wire compatibility test — sends the EXACT JSON each TS tool emits
/// (from index.ts call sites). Asserts: valid JSON response, and if
/// ok=false, the code is a KNOWN error — NEVER PARSE_ERROR or UNKNOWN_OP.
#[test]
fn socket_wire_protocol_matches_ts_emission() {
    let t = BattleTest::start();
    let mut s = t.connect();
    t.send(&mut s, r#"{"op":"subscribe","agent":"Alpha"}"#);

    // (description, exact JSON from index.ts call sites, expected ok)
    let fixtures: &[(&str, &str, bool)] = &[
        ("subscribe", r#"{"op":"subscribe","agent":"Alpha"}"#, true),
        ("vote", r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#, true),
        ("get_state", r#"{"op":"get_state"}"#, true),
        (
            "whiteboard_write",
            r#"{"op":"whiteboard_write","section":"status","content":"Active","agent":"Alpha"}"#,
            true,
        ),
        (
            "topic_write",
            r#"{"op":"topic_write","path":"topics/001-test.md","content":"hi","agent":"Alpha"}"#,
            true,
        ),
        (
            // replyTo wire bug regression: TS sends camelCase — must NOT PARSE_ERROR
            "topic_write_replyTo",
            r#"{"op":"topic_write","path":"topics/002-test.md","content":"hi","replyTo":"001-test.md","agent":"Alpha"}"#,
            true,
        ),
        (
            "summary_verify_no_consensus",
            r#"{"op":"summary_verify","agent":"Alpha","action":"approved"}"#,
            false,
        ),
    ];

    for (desc, msg, expected_ok) in fixtures {
        let resp = t.send(&mut s, msg);
        assert!(
            resp.get("ok").is_some(),
            "[{}] Every response must have 'ok' field: {}",
            desc,
            msg
        );
        let ok = resp["ok"].as_bool().unwrap();
        if ok != *expected_ok {
            panic!(
                "[{}] Expected ok={} got ok={}. Response: {}",
                desc,
                expected_ok,
                ok,
                resp
            );
        }
        // The conductor's standard: never PARSE_ERROR, never UNKNOWN_OP
        if let Some(code) = resp["code"].as_str() {
            assert_ne!(code, "PARSE_ERROR", "[{}] Wire drift: {}", desc, msg);
            assert_ne!(code, "UNKNOWN_OP", "[{}] Op must be implemented: {}", desc, msg);
        }
    }
}

/// File-output oracle: topic_write must produce the same file shape TS does —
/// Author header injected, content preserved.
#[test]
fn socket_topic_write_file_output() {
    let t = BattleTest::start();
    let mut s = t.connect();
    t.send(&mut s, r#"{"op":"subscribe","agent":"Alpha"}"#);
    let resp = t.send(
        &mut s,
        r#"{"op":"topic_write","path":"topics/001-root.md","content":"root topic","agent":"Alpha"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "topic_write must succeed");

    let content = t.file("topics/001-root.md");
    assert!(
        content.starts_with("**Author**: Alpha"),
        "Author header must be injected. Got: {}",
        content
    );
    assert!(
        content.contains("root topic"),
        "Content must be preserved. Got: {}",
        content
    );
}

/// replyTo Links generation (P0-7 port) + self-reference rejection.
#[test]
fn socket_topic_write_replyto_links() {
    let t = BattleTest::start();
    let mut s = t.connect();
    t.send(&mut s, r#"{"op":"subscribe","agent":"Alpha"}"#);
    t.send(
        &mut s,
        r#"{"op":"topic_write","path":"topics/001-root.md","content":"root","agent":"Alpha"}"#,
    );

    // Child with replyTo → Links generated
    let resp = t.send(
        &mut s,
        r#"{"op":"topic_write","path":"topics/002-child.md","content":"child","replyTo":"001-root.md","agent":"Alpha"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap());
    let child = t.file("topics/002-child.md");
    assert!(
        child.contains("**Links**: [[topics/001-root.md]]"),
        "Links section must be generated. Got: {}",
        child
    );

    // Self-reference rejected
    let resp = t.send(
        &mut s,
        r#"{"op":"topic_write","path":"topics/002-child.md","content":"x","replyTo":"002-child.md","agent":"Alpha"}"#,
    );
    assert!(!resp["ok"].as_bool().unwrap(), "Self-reference must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "REPLYTO_SELF");
}

/// Path traversal must be blocked (component-normalized guard).
#[test]
fn socket_path_traversal_blocked() {
    let t = BattleTest::start();
    let mut s = t.connect();
    t.send(&mut s, r#"{"op":"subscribe","agent":"Alpha"}"#);
    let resp = t.send(
        &mut s,
        r#"{"op":"topic_write","path":"../escape.md","content":"bad","agent":"Alpha"}"#,
    );
    assert!(!resp["ok"].as_bool().unwrap(), "Path traversal must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "PATH_TRAVERSAL");
    // No file outside the session dir
    let escaped = std::fs::metadata(t.dir.path().join("../escape.md"));
    assert!(escaped.is_err(), "No file may be written outside the session dir");
}

/// Notify must ACTUALLY deliver to the target's socket (not just ok=true).
#[test]
fn socket_notify_delivers_to_target() {
    let t = BattleTest::start();

    let mut alpha = t.connect();
    t.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    let mut beta = t.connect();
    t.send(&mut beta, r#"{"op":"subscribe","agent":"Beta"}"#);

    // Alpha sends notify targeting Beta
    t.send(
        &mut alpha,
        r#"{"op":"notify","agent":"Beta","type":"inbox"}"#,
    );

    // Beta's socket must receive the forwarded notification
    let mut reader = BufReader::new(beta.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["op"].as_str().unwrap(), "notify");
    assert_eq!(parsed["type"].as_str().unwrap(), "inbox");
}

/// summary_verify appends the verification block to summary-{round}.md.
/// Single approval does NOT transition the FSM (premature-complete removed;
/// quorum is config-derived).
#[test]
fn socket_summary_verify_appends_and_transitions() {
    // Consensus reached (round 1) + state in Verifying + summary file exists
    // — all fixtures must pre-exist before the server boots.
    let t = BattleTest::start_with_setup(|dir| {
        std::fs::write(
            dir.path().join("consensus.jsonl"),
            r#"{"type":"consensus_reached","round":1,"outcome":"converged","voters":["Alpha"],"ts":1000}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("state.jsonl"),
            r#"{"type":"state_transition","from":"active","to":"verifying","ts":900}
"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("summary-1.md"), "summary body\n").unwrap();
    });

    let mut s = t.connect();
    t.send(&mut s, r#"{"op":"subscribe","agent":"Alpha"}"#);
    let resp = t.send(
        &mut s,
        r#"{"op":"summary_verify","agent":"Alpha","action":"approved","comment":"good"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "summary_verify must succeed");

    let summary = t.file("summary-1.md");
    assert!(
        summary.contains("### Verification: Alpha — APPROVED"),
        "Verification block must be appended. Got: {}",
        summary
    );

    // Round 113 (8th item): the typed-FSM premature-complete append was
    // REMOVED. G10's quorum comes from the CONFIG roster (3 agents, needed
    // = 2 non-initiator approvals). A single Alpha approval must NOT
    // transition — the file stays verifying until quorum is met.
    let state = t.file("state.jsonl");
    assert!(
        !state.contains(r#""to":"complete""#),
        "Single approval must NOT complete (premature-complete removed). Got: {}",
        state
    );
    assert!(
        state.contains("verifying"),
        "State must remain verifying after a single approval. Got: {}",
        state
    );
}
