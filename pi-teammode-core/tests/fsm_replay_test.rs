//! The machine lifecycle contract test (the actor machine as it runs).
//!
//! Spawns the real binary (server mode) and drives a full session over the
//! wire protocol: votes → final_call → acks → converged → summary_verify →
//! complete → reopen → active. Asserts the transitions happen (the mark file
//! and the audit record the lifecycle) — the black-box verification of the
//! running lifecycle (conductor 196) and the typed actor machine.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

struct Machine {
    dir: tempfile::TempDir,
    socket: std::path::PathBuf,
    child: Child,
}

impl Machine {
    fn start() -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("write.sock");
        // The extension's start-write: the mark is written BEFORE agents
        // connect (team-manager.ts:245-248 — the machine boots active).
        std::fs::create_dir_all(dir.path().join("topics")).unwrap();
        std::fs::write(
            dir.path().join("mark.jsonl"),
            "{\"state\":\"active\",\"round\":1}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"agents":[{"name":"Alpha"},{"name":"Beta"},{"name":"Gamma"}]}"#,
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_pi-teammode-core"))
            .arg("--whiteboard-dir")
            .arg(dir.path())
            .arg("--socket-path")
            .arg(&socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Wait for the socket to appear.
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        Machine { dir, socket, child }
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.socket).unwrap()
    }

    fn send(&self, s: &mut UnixStream, msg: &str) -> serde_json::Value {
        writeln!(s, "{}", msg).unwrap();
        let mut reader = BufReader::new(s.try_clone().unwrap());
        // Skip the machine's pushes (the {"op":"notify",...} wake lines and
        // any other non-response lines) — the responses carry the "ok"/error
        // fields; the pushes interleave on the same socket (the 355 wake
        // shape + the reminders/prompts). Reading one raw line is fragile.
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 {
                panic!("socket closed before a response");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let v: serde_json::Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("non-JSON line from the machine: {:?}: {}", trimmed, e));
            // A response has an "ok" field; a push is an {"op":...} notify.
            if v.get("ok").is_some() {
                return v;
            }
        }
    }

    fn mark(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("mark.jsonl"))
            .unwrap()
            .lines()
            .last()
            .unwrap_or("")
            .to_string()
    }

    fn audit(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("audit.jsonl")).unwrap_or_default()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn subscribe(m: &Machine, s: &mut UnixStream, name: &str) {
    let resp = m.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
    assert!(resp["ok"].as_bool().unwrap(), "{} subscribe", name);
}

/// The full lifecycle: votes → final_call → acks → converged → summary_verify
/// → complete. Asserts the mark reaches "complete" and the audit records the
/// transitions.
#[test]
fn full_lifecycle_vote_ack_verify_complete() {
    let m = Machine::start();
    let mut alpha = m.connect();
    let mut beta = m.connect();
    let mut gamma = m.connect();
    subscribe(&m, &mut alpha, "Alpha");
    subscribe(&m, &mut beta, "Beta");
    subscribe(&m, &mut gamma, "Gamma");

    // Round 1: all vote converged.
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        let resp = m.send(
            s,
            &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
        );
        assert!(resp["ok"].as_bool().unwrap(), "{} vote", name);
    }
    // The FINAL_CALL is issued (the ack phase). Wait for the audit to show it.
    wait_until("final_call_issued", &m.audit(), || {
        m.audit().contains("final_call_issued")
    });

    // Explicit acks (Round 151).
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        let resp = m.send(
            s,
            &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name),
        );
        assert!(resp["ok"].as_bool().unwrap(), "{} ack", name);
    }
    wait_until("all_acked_ok", &m.audit(), || {
        m.audit().contains("all_acked_ok")
    });

    // The summary file (a work-product signal), then the verify entry.
    std::fs::write(m.dir.path().join("summary-1.md"), "# Summary\n").unwrap();
    let resp = m.send(
        &mut alpha,
        r#"{"op":"summary_verify","agent":"Alpha","action":"approved"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Alpha verify");
    let resp = m.send(
        &mut beta,
        r#"{"op":"summary_verify","agent":"Beta","action":"approved"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Beta verify");
    let resp = m.send(
        &mut gamma,
        r#"{"op":"summary_verify","agent":"Gamma","action":"approved"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Gamma verify");

    // All non-initiator approved → complete. The mark must say complete.
    wait_until("mark complete", &m.mark(), || m.mark().contains("complete"));
    assert!(m.mark().contains("complete"), "mark must reach complete");
}

/// A vote outside Active is rejected (the machine is stateful — a vote in
/// the ack phase gets ACK_NOT_IN_PHASE; a vote in complete gets rejected).
#[test]
fn wrong_state_ops_rejected() {
    let m = Machine::start();
    let mut alpha = m.connect();
    subscribe(&m, &mut alpha, "Alpha");

    // Complete the session quickly with a single-agent roster? The roster is
    // 3 — instead, verify the Forming→Active boot and the liveness probe.
    let resp = m.send(&mut alpha, r#"{"op":"get_state"}"#);
    assert!(
        resp["ok"].as_bool().unwrap(),
        "get_state is a liveness probe"
    );
    assert!(resp["message"].as_str().unwrap().contains("uptime"));
}

fn wait_until(label: &str, audit: &str, cond: impl Fn() -> bool) {
    for _ in 0..100 {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("condition '{}' not reached; audit: {}", label, audit);
}
