//! The production spawn test (Beta 111, Alpha 112, guidance 260/282/290).
//!
//! Launches the binary EXACTLY as the extension does — the same args
//! (`--whiteboard-dir <dir> --socket-path <path>`), the same cwd, stderr
//! captured — and asserts the boot contract: the socket binds, get_state
//! answers, and the lifecycle ops flow. The fresh AND the mark-based resume
//! variants are covered (the `--resume` CLI mismatch class that let the
//! machine never boot in production). The 62-green direct-socket suite never
//! exercised the real entry point; this gate makes "runs in production" a
//! checkable claim at the boundary.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

struct Spawned {
    socket: std::path::PathBuf,
    child: Child,
}

impl Spawned {
    /// The extension's spawn: `--whiteboard-dir <dir> --socket-path <path>`
    /// (team-manager.ts:2064-2070, post-fix — the stale `--resume` is gone).
    fn start(whiteboard_dir: &std::path::Path) -> Self {
        let socket = whiteboard_dir.join("write.sock");
        let _ = std::fs::remove_file(&socket);
        let child = Command::new(env!("CARGO_BIN_EXE_pi-teammode-core"))
            .arg("--whiteboard-dir")
            .arg(whiteboard_dir)
            .arg("--socket-path")
            .arg(&socket)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("Failed to spawn the binary");
        // Wait for the socket to appear (the extension polls similarly).
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        Spawned { socket, child }
    }

    fn socket_bound(&self) -> bool {
        self.socket.exists()
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.socket).expect("Failed to connect")
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Send one line on a persistent connection and read the RESPONSE (draining
/// async pushes — the other suites' pattern).
fn send_on(s: &mut UnixStream, msg: &str) -> Option<serde_json::Value> {
    writeln!(s, "{}", msg).ok()?;
    let mut reader = BufReader::new(s.try_clone().ok()?);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
            if v.get("ok").is_some() {
                return Some(v);
            }
        }
    }
}

fn session_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let wb = dir.path().to_path_buf();
    // The extension's pre-boot fixtures: config roster + the boot mark
    // (the extension writes it at every start/resume — a missing mark now
    // fails the boot loudly per guidance 286/320).
    std::fs::write(
        wb.join("config.json"),
        r#"{"id":"spawn-test","agents":[{"name":"Alpha"},{"name":"Beta"}]}"#,
    )
    .unwrap();
    std::fs::write(
        wb.join("mark.jsonl"),
        "{\"state\":\"active\",\"round\":1}\n",
    )
    .unwrap();
    std::fs::create_dir_all(wb.join("topics")).unwrap();
    (dir, wb)
}

/// A MISSING mark fails the boot loudly (guidance 286/320) — the extension
/// must write it before spawning; the machine never fabricates round 1.
#[test]
fn missing_mark_fails_boot_loudly() {
    let (_dir, wb) = session_dir();
    std::fs::remove_file(wb.join("mark.jsonl")).unwrap();
    let socket = wb.join("write.sock");
    let out = Command::new(env!("CARGO_BIN_EXE_pi-teammode-core"))
        .arg("--whiteboard-dir")
        .arg(&wb)
        .arg("--socket-path")
        .arg(&socket)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("the binary must run");
    assert!(
        !out.status.success(),
        "a missing mark must fail the boot (never silently fresh round 1)"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("mark file"),
        "the boot failure must name the missing mark. Got: {}",
        err
    );
}

/// The FRESH spawn: no mark → the machine boots active/1, the socket binds,
/// get_state answers, and a vote flows (the machine is reachable).
#[test]
fn fresh_spawn_boots_and_answers() {
    let (_dir, wb) = session_dir();
    let m = Spawned::start(&wb);
    assert!(
        m.socket_bound(),
        "the socket must bind (the machine booted)"
    );

    // One persistent connection (the identity gate requires the vote on the
    // subscribed socket — the extension's agents hold their connection).
    let mut s = m.connect();
    let probe = send_on(&mut s, r#"{"op":"get_state"}"#).expect("get_state must answer");
    assert!(
        probe["ok"].as_bool().unwrap(),
        "get_state is a liveness probe"
    );

    let sub =
        send_on(&mut s, r#"{"op":"subscribe","agent":"Alpha"}"#).expect("subscribe must answer");
    assert!(sub["ok"].as_bool().unwrap(), "subscribe ok");

    let vote = send_on(
        &mut s,
        r#"{"op":"vote","agent":"Alpha","vote":"converged","reason":"t"}"#,
    )
    .expect("vote must answer");
    assert!(
        vote["ok"].as_bool().unwrap(),
        "vote accepted (1 of 2 — no consensus)"
    );
}

/// The RESUME spawn (mark-based): a `complete` mark boots the machine into
/// Complete — the vote is rejected with SESSION_COMPLETE. This is the
/// restart-after-complete case the `--resume` CLI break made unreachable.
#[test]
fn complete_mark_boots_complete_and_holds() {
    let (_dir, wb) = session_dir();
    std::fs::write(
        wb.join("mark.jsonl"),
        "{\"state\":\"active\",\"round\":1}\n{\"state\":\"complete\",\"round\":1}\n",
    )
    .unwrap();
    let m = Spawned::start(&wb);
    assert!(m.socket_bound(), "the socket must bind on the resume spawn");

    let mut s = m.connect();
    let sub =
        send_on(&mut s, r#"{"op":"subscribe","agent":"Alpha"}"#).expect("subscribe must answer");
    assert!(sub["ok"].as_bool().unwrap());

    let vote = send_on(
        &mut s,
        r#"{"op":"vote","agent":"Alpha","vote":"converged","reason":"t"}"#,
    )
    .expect("vote must answer");
    assert!(
        !vote["ok"].as_bool().unwrap(),
        "a vote in complete must be rejected"
    );
    assert_eq!(
        vote["code"].as_str().unwrap(),
        "SESSION_COMPLETE",
        "the complete-holds defense must survive restart (the mark is the boot state)"
    );
}
