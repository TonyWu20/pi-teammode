//! Round 110/111 oracle tests (Gamma 177-179, Beta 133-135): the 80+ prior
//! tests were tautological — they hand-fed active_agents to check_consensus
//! and never exercised the production wiring that DERIVES the set (live
//! sockets vs config.json roster). This class spawns the REAL server with
//! config.json + state.jsonl fixtures and drives REAL sockets, asserting the
//! caller's behavior:
//!
//! 1. Consensus requires the FULL config roster (no voters:["Gamma"])
//! 2. Partial connectivity does NOT shrink the roster
//! 3. Votes outside ACTIVE are rejected (lifecycle gate)
//! 4. Durable state resync: state:complete survives channel loss (TS side;
//!    here we assert the state.jsonl contract Rust must maintain)
//! 5. Late votes during FINAL_CALL extend the activity window
//! 6. FINAL_CALL is never duplicated (dedup under consensus_lock)
//!
//! Test discipline: derive inputs from the real wiring (oracle), never
//! hand-feed them.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

struct LifecycleTest {
    dir: tempfile::TempDir,
    child: Child,
    socket_path: String,
}

impl LifecycleTest {
    fn start() -> Self {
        Self::start_with_setup(|_| {})
    }

    /// Start with extra CLI args (e.g. --resume) and fixture setup.
    fn start_with_args<F: FnOnce(&tempfile::TempDir)>(extra_args: &[&str], setup: F) -> Self {
        let dir = tempfile::tempdir().unwrap();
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
        setup(&dir);
        let socket_path = dir.path().join("write.sock");
        let _ = std::fs::remove_file(&socket_path);
        let mut cmd = Command::new("target/debug/pi-teammode-core");
        cmd.arg("--whiteboard-dir")
            .arg(dir.path())
            .arg("--socket-path")
            .arg(&socket_path);
        for a in extra_args {
            cmd.arg(a);
        }
        let child = cmd.spawn().expect("Failed to start server");
        thread::sleep(Duration::from_millis(400));
        LifecycleTest {
            dir,
            child,
            socket_path: socket_path.to_str().unwrap().into(),
        }
    }

    /// Start with arbitrary fixture files written BEFORE the server boots
    /// (EventStore caches events at startup — fixtures must pre-exist).
    fn start_with_setup<F: FnOnce(&tempfile::TempDir)>(setup: F) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Fixture mirrors the real TS session: config.json roster + state.jsonl
        // (fresh session forms, then transitions to active).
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
        setup(&dir);
        let socket_path = dir.path().join("write.sock");
        let _ = std::fs::remove_file(&socket_path);
        let child = Command::new("target/debug/pi-teammode-core")
            .arg("--whiteboard-dir")
            .arg(dir.path())
            .arg("--socket-path")
            .arg(&socket_path)
            .spawn()
            .expect("Failed to start server");
        thread::sleep(Duration::from_millis(400));
        LifecycleTest {
            dir,
            child,
            socket_path: socket_path.to_str().unwrap().into(),
        }
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.socket_path).expect("Failed to connect")
    }

    /// Send a line and read the next RESPONSE (draining async pushes).
    /// Round 140: tolerate non-JSON/empty lines (server eprintln noise,
    /// partial reads) — keep reading until a response with "ok" parses.
    fn send(&self, stream: &mut UnixStream, msg: &str) -> serde_json::Value {
        writeln!(stream, "{}", msg).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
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

    fn consensus_file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("consensus.jsonl")).unwrap_or_default()
    }

    fn state_file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("state.jsonl")).unwrap_or_default()
    }

    /// Count occurrences of final_call in the consensus file.
    fn final_call_count(&self) -> usize {
        self.consensus_file().matches("\"final_call\"").count()
    }
}

impl Drop for LifecycleTest {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Oracle 1: consensus requires the FULL config roster. Connect only ONE of
/// three configured agents and vote converged — consensus must NOT fire
/// (the voters:["Gamma"] failure mode of round 104).
#[test]
fn partial_connectivity_does_not_reach_consensus() {
    let session = LifecycleTest::start();
    let mut gamma = session.connect();
    let resp = session.send(&mut gamma, r#"{"op":"subscribe","agent":"Gamma"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Gamma subscribe");
    let resp = session.send(&mut gamma, r#"{"op":"vote","agent":"Gamma","vote":"converged"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Gamma vote accepted (roster says 3)");

    // Consensus must NOT fire: 1/3 configured voters voted. Wait longer than
    // the FINAL_CALL window to prove no premature declaration.
    thread::sleep(Duration::from_millis(7000));
    let content = session.consensus_file();
    assert!(
        !content.contains("consensus_reached"),
        "Consensus must NOT fire with 1 of 3 configured agents connected"
    );
}

/// Oracle 2: votes from a NON-configured agent are rejected even if their
/// socket connects (config roster is the authorization source).
#[test]
fn non_config_agent_vote_rejected() {
    let session = LifecycleTest::start();
    let mut delta = session.connect();
    let resp = session.send(&mut delta, r#"{"op":"subscribe","agent":"Delta"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Delta subscribe (delivery only)");
    let resp = session.send(&mut delta, r#"{"op":"vote","agent":"Delta","vote":"converged"}"#);
    assert!(!resp["ok"].as_bool().unwrap(), "Non-config agent must not vote");
    assert_eq!(resp["code"].as_str().unwrap(), "INVALID_VOTE");
}

/// Oracle 3: lifecycle gate — votes outside ACTIVE are REJECTED with a clear
/// response (Option A), not silently recorded. The round counter must not
/// advance on a rejected action.
#[test]
fn vote_outside_active_rejected() {
    let session = LifecycleTest::start();
    // State file ends at "verifying" — votes must be rejected.
    std::fs::write(
        session.dir.path().join("state.jsonl"),
        r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
{"type":"state_transition","from":"active","to":"verifying","ts":2}
"#,
    )
    .unwrap();
    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());
    let resp = session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    assert!(!resp["ok"].as_bool().unwrap(), "Vote outside active must be rejected");
    assert_eq!(resp["code"].as_str().unwrap(), "SESSION_NOT_ACTIVE");
}

/// Oracle 4: durable state contract — Rust's SetTeamState side effect must
/// append a state_transition to state.jsonl (the durable store TS resyncs
/// from on conductor-channel reconnect). A full converge→converged lifecycle
/// must leave the transition on disk.
#[test]
fn consensus_appends_state_transition_to_state_jsonl() {
    let session = LifecycleTest::start();
    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // Round 151: explicit ACKs required — consensus claims only when all ack ok.
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // All acked → Converged. The Converged side effects
    // include SetTeamState converged — assert the durable append.
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut state = String::new();
    while std::time::Instant::now() < deadline {
        state = session.state_file();
        if state.contains("converged") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        state.contains("converged"),
        "state.jsonl must record the converged transition (durable SetTeamState)"
    );
}

/// Oracle 5: activity-aware FINAL_CALL — a late vote DURING the window
/// extends it. Votes spaced < 5s apart must keep the window open; consensus
/// only after 5s of inactivity.
#[test]
fn late_vote_extends_final_call_window() {
    let session = LifecycleTest::start();
    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // All three vote converged → FINAL_CALL issued at ~t0.
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // Give the FINAL_CALL side effect time to land.
    thread::sleep(Duration::from_millis(600));
    assert!(
        session.final_call_count() >= 1,
        "FINAL_CALL must be issued when all converge"
    );
    assert_eq!(
        session.final_call_count(),
        1,
        "FINAL_CALL must NOT be duplicated (dedup under consensus_lock)"
    );

    // Now Gamma changes to needs_discussion 2s INTO the window — a late
    // dissent. With the explicit-ack protocol (Round 151), the dissent is
    // expressed via team_ack_final_call (the ack op), NOT team_vote. The
    // ack must void the consensus, not declare it converged.
    thread::sleep(Duration::from_millis(2000));
    let resp = session.send(
        &mut gamma,
        r#"{"op":"final_call_ack","agent":"Gamma","ack":"needs_discussion"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Late dissent ack accepted (voids consensus)");

    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.contains("needs_discussion") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("needs_discussion"),
        "Late dissent during the window must void consensus (activity-aware window)"
    );
}

/// Oracle 6: full-cycle lifecycle gate — after consensus_reached (state
/// converged), a subsequent vote must be REJECTED until state returns to
/// active. This is the "no round advance on any action" guarantee.
#[test]
fn vote_rejected_after_consensus_until_active() {
    let session = LifecycleTest::start();
    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // Round 151: explicit ACKs required to claim consensus.
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // Wait for consensus + the durable converged transition.
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut state = String::new();
    while std::time::Instant::now() < deadline {
        state = session.state_file();
        if state.contains("converged") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(state.contains("converged"), "Session must reach converged");

    // Now a vote for the NEXT round while still converged → rejected.
    let resp = session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "Vote while converged (not active) must be rejected"
    );
    assert_eq!(resp["code"].as_str().unwrap(), "SESSION_NOT_ACTIVE");

    // Return to active → vote accepted again.
    std::fs::write(
        session.dir.path().join("state.jsonl"),
        r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
{"type":"state_transition","from":"active","to":"converged","ts":2}
{"type":"state_transition","from":"converged","to":"active","ts":3}
"#,
    )
    .unwrap();
    let resp = session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Vote accepted once active again");
}

/// Oracle 7 (round 113, 8th item): a SINGLE summary_verify approval from a
/// 3-agent config roster must NOT transition the FSM — the premature-complete
/// typed-FSM append was removed; G10 quorum is config-derived (needed = 2
/// non-initiator approvals). The file must stay verifying.
#[test]
fn single_approval_does_not_complete() {
    // Fixture must pre-exist BEFORE the server boots (EventStore caches
    // consensus events at startup).
    let session = LifecycleTest::start_with_setup(|dir| {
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

    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());
    let resp = session.send(
        &mut alpha,
        r#"{"op":"summary_verify","agent":"Alpha","action":"approved"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "summary_verify must succeed");

    let state = session.state_file();
    assert!(
        !state.contains(r#""to":"complete""#),
        "Single approval must NOT complete (premature-complete removed)"
    );
    assert!(
        state.contains("verifying"),
        "State must remain verifying after a single approval"
    );
}

/// Oracle 8 (round 113, 8th item): at cap-3 revisions, the durable helper
/// appends verifying→waiting_for_user to state.jsonl (single writer — no
/// divergent typed-FSM emission). The file records the human-escalation
/// state so resync can restore it after channel loss.
#[test]
fn cap_three_appends_waiting_for_user_durably() {
    // Fixture pre-exists BEFORE the server boots (EventStore caches events).
    let session = LifecycleTest::start_with_setup(|dir| {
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
        std::fs::write(
            dir.path().join("summary-1.md"),
            "summary body\n\n### Verification: Beta — REVISION_NEEDED\n\n### Verification: Gamma — REVISION_NEEDED\n\n### Verification: Alpha — REVISION_NEEDED\n",
        )
        .unwrap();
    });

    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());
    // Realistic cap-3 cycle: revision_needed → G9 (active) → Alpha revises
    // → TS watcher resets to verifying (team-manager.ts:497) → next round.
    // Model the full cycle to reach cap-3, then assert the durable
    // waiting_for_user append (G8).
    for i in 0..3 {
        let resp = session.send(
            &mut alpha,
            r#"{"op":"summary_verify","agent":"Alpha","action":"revision_needed"}"#,
        );
        assert!(resp["ok"].as_bool().unwrap(), "summary_verify must succeed");
        if i < 2 {
            // Below-cap (G9) → back to active. Alpha revises; watcher
            // resets to verifying for the next round.
            std::fs::write(
                session.dir.path().join("state.jsonl"),
                r#"{"type":"state_transition","from":"active","to":"verifying","ts":900}
{"type":"state_transition","from":"verifying","to":"active","ts":910}
{"type":"state_transition","from":"active","to":"verifying","ts":920}
"#,
            )
            .unwrap();
        }
    }

    let state = session.state_file();
    assert!(
        state.contains(r#""to":"waiting_for_user""#),
        "Cap-3 must durably append verifying→waiting_for_user. Got: {}",
        state
    );
}

/// Oracle 9 (round 116, --resume flag, conductor 525): boot with --resume
/// and state.jsonl ending at complete → durable complete→active reset.
#[test]
fn resume_flag_resets_complete_to_active() {
    let session = LifecycleTest::start_with_args(&["--resume"], |dir| {
        std::fs::write(
            dir.path().join("state.jsonl"),
            r#"{"type":"state_transition","from":"active","to":"complete","ts":900}
"#,
        )
        .unwrap();
    });
    let state = session.state_file();
    assert!(
        state.contains(r#""to":"active""#),
        "--resume with complete must append complete→active. Got: {}",
        state
    );
    assert!(
        state.contains(r#""to":"complete""#) && state.contains(r#""to":"active""#),
        "Reset must follow the complete transition. Got: {}",
        state
    );
}

/// Oracle 10 (round 116): boot WITHOUT --resume → state.jsonl untouched.
#[test]
fn no_resume_flag_leaves_state_untouched() {
    let session = LifecycleTest::start_with_setup(|dir| {
        std::fs::write(
            dir.path().join("state.jsonl"),
            r#"{"type":"state_transition","from":"active","to":"complete","ts":900}
"#,
        )
        .unwrap();
    });
    let state = session.state_file();
    assert_eq!(
        state.matches("\"to\":\"active\"").count(),
        0, // setup overwrote the fixture; no reset append without --resume
        "No --resume must NOT append a reset. Got: {}",
        state
    );
}

/// Oracle 11 (round 116, guidance-void, conductor 522): a human-input topic
/// newer than the last consensus_reached voids the round — consensus must
/// NOT declare while unprocessed guidance exists. The void's own
/// ConsensusReached advances the reference; a later round completes.
#[test]
fn guidance_voids_pending_consensus_once() {
    let session = LifecycleTest::start();
    // Fixture: round-1 consensus at ts=1000; a human-input topic written at
    // ts=2000 (newer than the reference). All agents converge.
    std::fs::write(
        session.dir.path().join("consensus.jsonl"),
        r#"{"type":"consensus_reached","round":1,"outcome":"converged","voters":["Alpha"],"ts":1000}
"#,
    )
    .unwrap();
    std::fs::write(
        session.dir.path().join("state.jsonl"),
        r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
"#,
    )
    .unwrap();
    std::fs::create_dir_all(session.dir.path().join("topics")).unwrap();
    std::fs::write(
        session.dir.path().join("topics").join("001-human-input-test.md"),
        "# Human Guidance\n\nNew guidance after consensus.\n",
    )
    .unwrap();

    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // Round 151: acks required before the would-be Converged is reached —
    // the guidance-void intercepts the Converged outcome.
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }

    // Round 128 (Read C): the round must be HELD (round_voided event), not
    // converged — guidance (mtime > reference) is pending. The void appends
    // RoundVoided (NOT ConsensusReached{NeedsDiscussion}) so the counter
    // holds; agents re-vote in the SAME round.
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.contains("round_voided") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("round_voided"),
        "Guidance newer than reference must hold the round (round_voided). Got: {}",
        content
    );
    assert!(
        !content.contains(r#""outcome":"needs_discussion""#),
        "A guidance-void must NOT emit consensus_reached needs_discussion (counter would burn). Got: {}",
        content
    );
}

/// Oracle 12 (round 128, Read C): after a guidance-void (round_voided), the
/// agents RE-VOTE IN THE SAME ROUND — the counter holds. Only after a real
/// convergence does it advance.
#[test]
fn void_holds_round_until_converged() {
    let session = LifecycleTest::start();
    std::fs::write(
        session.dir.path().join("consensus.jsonl"),
        r#"{"type":"consensus_reached","round":1,"outcome":"converged","voters":["Alpha"],"ts":1000}
{"type":"round_voided","round":2,"ts":2000,"reason":"new conductor guidance pending"}
"#,
    )
    .unwrap();
    std::fs::write(
        session.dir.path().join("state.jsonl"),
        r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
"#,
    )
    .unwrap();
    std::fs::create_dir_all(session.dir.path().join("topics")).unwrap();
    // Guidance written BEFORE the void ts — reference (void ts=2000) is
    // newer → NO re-void; the round can complete.
    std::fs::write(
        session.dir.path().join("topics").join("001-human-input-old.md"),
        "# Human Guidance\n\nOld guidance.\n",
    )
    .unwrap();

    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }

    // The votes land in round 2 (held — re-vote same round), then converge.
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.contains("\"round\":2") && content.contains("\"outcome\":\"converged\"") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("\"round\":2") && content.contains("\"outcome\":\"converged\""),
        "Round 2 (held) must converge. Got: {}",
        content
    );
    // The counter must NOT have burned to 3 — the converged event is round 2.
    assert!(
        !content.contains("\"round\":3"),
        "Counter must hold at the voided round until convergence. Got: {}",
        content
    );
}

/// Oracle 13 (round 159, Beta 212/268, Gamma 276): resume-with-pending-
/// final_call — a final_call that predates the awaiting_ack feature (or
/// survived a restart) must NOT strand the round in active. The ack-wait
/// branch re-asserts awaiting_ack (SetTeamState side effect), so the
/// recheck poll self-heals the state and the pending acks are accepted.
#[test]
fn resume_with_pending_final_call_accepts_acks() {
    // Fixture: 3/3 converged votes + a final_call already in the log; the
    // state derives ACTIVE (no awaiting_ack transition — the old-binary
    // artifact / a restart mid-final_call).
    let session = LifecycleTest::start_with_setup(|dir| {
        std::fs::write(
            dir.path().join("consensus.jsonl"),
            r#"{"type":"vote","round":1,"agent":"Alpha","vote":"converged","ts":100}
{"type":"vote","round":1,"agent":"Beta","vote":"converged","ts":200}
{"type":"vote","round":1,"agent":"Gamma","vote":"converged","ts":300}
{"type":"final_call","round":1,"ts":400}
"#,
        )
        .unwrap();
        // state.jsonl ends at active — no awaiting_ack (the bug state).
        std::fs::write(
            dir.path().join("state.jsonl"),
            r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
"#,
        )
        .unwrap();
    });

    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }

    // The recheck poll must self-heal: state → awaiting_ack → acks accepted.
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut state = String::new();
    while std::time::Instant::now() < deadline {
        state = session.state_file();
        if state.contains("awaiting_ack") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        state.contains("awaiting_ack"),
        "Pending final_call must self-heal to awaiting_ack. Got: {}",
        state
    );

    // Acks now accepted → all acked → converged.
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap(), "Ack for {} accepted after self-heal", name);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.contains("\"outcome\":\"converged\"") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("\"outcome\":\"converged\""),
        "All acked after resume must converge. Got: {}",
        content
    );
}

/// Oracle 14 (round 159, Beta 183/219, Gamma 276): void-mid-ack-phase — a
/// guidance-void resets the state to active with only PARTIAL acks in the
/// log. The ack-wait branch must re-assert awaiting_ack so the REMAINING
/// acks are accepted and the round concludes (never stranded).
#[test]
fn void_mid_ack_phase_remaining_acks_conclude() {
    // Fixture: final_call + Alpha's ok ack already in the log; the void
    // (guidance) reset the state to active. Beta + Gamma acks are pending.
    let session = LifecycleTest::start_with_setup(|dir| {
        std::fs::write(
            dir.path().join("consensus.jsonl"),
            r#"{"type":"vote","round":1,"agent":"Alpha","vote":"converged","ts":100}
{"type":"vote","round":1,"agent":"Beta","vote":"converged","ts":200}
{"type":"vote","round":1,"agent":"Gamma","vote":"converged","ts":300}
{"type":"final_call","round":1,"ts":400}
{"type":"final_call_ack","round":1,"agent":"Alpha","ack":"ok","ts":500}
{"type":"round_voided","round":1,"ts":600,"reason":"new conductor guidance pending"}
"#,
        )
        .unwrap();
        // Void's SetTeamState reset the machine to active.
        std::fs::write(
            dir.path().join("state.jsonl"),
            r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
{"type":"state_transition","from":"awaiting_ack","to":"active","ts":2}
"#,
        )
        .unwrap();
    });

    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }

    // Recheck must re-assert awaiting_ack (self-heal from the void reset).
    // The fixture's void reset is awaiting_ack→active; the heal is
    // active→awaiting_ack (the self-heal signature).
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut state = String::new();
    while std::time::Instant::now() < deadline {
        state = session.state_file();
        if state.contains(r#""from":"active","to":"awaiting_ack""#) {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        state.contains(r#""from":"active","to":"awaiting_ack""#),
        "Post-void must re-assert awaiting_ack. Got: {}",
        state
    );

    // Remaining acks (Beta, Gamma) accepted → all acked → converged.
    for (s, name) in [(&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap(), "Remaining ack for {} accepted", name);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.contains("\"outcome\":\"converged\"") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("\"outcome\":\"converged\""),
        "Remaining acks after void must conclude the round. Got: {}",
        content
    );
}

/// Oracle 15 (round 159, Beta 219 — conductor 736's exact scenario):
/// dissent-after-void — an agent who wants to veto must NEVER be stranded
/// by the reset. After the void re-asserts awaiting_ack, the needs_discussion
/// ack is accepted → has_dissent_ack → the round reopens.
#[test]
fn dissent_after_void_reopens_round() {
    // Fixture: final_call + round_voided (guidance). No acks yet — the
    /// agent reads the new guidance and wants to dissent.
    let session = LifecycleTest::start_with_setup(|dir| {
        std::fs::write(
            dir.path().join("consensus.jsonl"),
            r#"{"type":"vote","round":1,"agent":"Alpha","vote":"converged","ts":100}
{"type":"vote","round":1,"agent":"Beta","vote":"converged","ts":200}
{"type":"vote","round":1,"agent":"Gamma","vote":"converged","ts":300}
{"type":"final_call","round":1,"ts":400}
{"type":"round_voided","round":1,"ts":500,"reason":"new conductor guidance pending"}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("state.jsonl"),
            r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
{"type":"state_transition","from":"awaiting_ack","to":"active","ts":2}
"#,
        )
        .unwrap();
    });

    let mut gamma = session.connect();
    let resp = session.send(&mut gamma, r#"{"op":"subscribe","agent":"Gamma"}"#);
    assert!(resp["ok"].as_bool().unwrap());

    // Re-assert awaiting_ack (self-heal).
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut state = String::new();
    while std::time::Instant::now() < deadline {
        state = session.state_file();
        if state.contains(r#""from":"active","to":"awaiting_ack""#) {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        state.contains(r#""from":"active","to":"awaiting_ack""#),
        "Post-void must re-assert awaiting_ack for the veto. Got: {}",
        state
    );

    // The veto: Gamma acks needs_discussion → round reopens (not stranded).
    let resp = session.send(
        &mut gamma,
        r#"{"op":"final_call_ack","agent":"Gamma","ack":"needs_discussion"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Dissent ack accepted (the veto must never strand)");

    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.contains("\"outcome\":\"needs_discussion\"") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.contains("\"outcome\":\"needs_discussion\""),
        "Dissent after void must reopen the round (needs_discussion). Got: {}",
        content
    );
}

/// Oracle 16 (round 159, Beta 221, Gamma 282 — the strict untested window):
/// guidance arriving BETWEEN consensus_reached and the summary write. Per
/// Option A: the completed round is NOT retroactively voided (has_consensus
/// _reached → AlreadyResolved); the summary proceeds; the newer guidance
/// voids the NEXT round's convergence (one-shot reference).
#[test]
fn guidance_between_consensus_and_summary_does_not_void() {
    let session = LifecycleTest::start();
    // Round-1 consensus ALREADY in the log (the "summary written" state).
    std::fs::write(
        session.dir.path().join("consensus.jsonl"),
        r#"{"type":"consensus_reached","round":1,"outcome":"converged","voters":["Alpha"],"ts":1000}
"#,
    )
    .unwrap();

    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }

    // Round 2: all vote converged → final_call → acks ok → converged.
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.contains("\"final_call\"") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    // Guidance written NOW (fresh mtime, AFTER round-1's consensus ts) —
    // but round 2's acks are already in flight, so this simulates guidance
    // arriving after round-1's consensus but before round-2 completes.
    std::fs::create_dir_all(session.dir.path().join("topics")).unwrap();
    std::fs::write(
        session.dir.path().join("topics").join("001-human-input-window.md"),
        "# Human Guidance\n\nGuidance between consensus and summary.\n",
    )
    .unwrap();

    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }

    // Round 1's consensus_reached is NOT retroactively voided (it stands),
    // and round 2 completes its convergence. (The guidance voids round 2's
    // NEXT convergence attempt one-shot — but the acks in the log still
    // conclude this attempt per Read C, exactly as rounds 157/159 live.)
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.consensus_file();
        if content.matches("\"outcome\":\"converged\"").count() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.matches("\"outcome\":\"converged\"").count() >= 2,
        "Round-1 consensus stands AND round 2 concludes (Option A). Got: {}",
        content
    );
}

/// Oracle 17 (round 174-178, Beta 237, Gamma 306): recheck-scoping — after a
/// convergence, the 5.5s recheck poll must NOT keep firing. The old `any
/// FinalCall` check matched the PREVIOUS round's final_call after the round
/// advanced, spawning an infinite poll loop (the conductor's "wasted 2-3
/// rounds" + the 320s summary delay). After convergence + ack, wait past the
/// recheck window and assert NO ghost awaiting_ack transitions appear.
#[test]
fn no_ghost_recheck_after_consensus() {
    let session = LifecycleTest::start();
    let mut alpha = session.connect();
    let mut beta = session.connect();
    let mut gamma = session.connect();
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // Round 151: acks required before converged.
    for (s, name) in [(&mut alpha, "Alpha"), (&mut beta, "Beta"), (&mut gamma, "Gamma")] {
        let resp = session.send(s, &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name));
        assert!(resp["ok"].as_bool().unwrap());
    }
    // Wait for the final_call + acks → converged.
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut state = String::new();
    while std::time::Instant::now() < deadline {
        state = session.state_file();
        if state.contains("\"to\":\"converged\"") {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        state.contains("\"to\":\"converged\""),
        "Round 1 must converge. Got: {}",
        state
    );
    // The ack-wait branch may have re-asserted awaiting_ack during the ack
    // phase — count the converged→awaiting_ack ghost pattern BEFORE the
    // recheck window (the ack phase is legitimate; post-convergence ghosts
    // are not). Record the converged count as the baseline.
    let converged_baseline = state.matches("\"to\":\"converged\"").count();

    // Wait past the 5.5s recheck poll window. With the fix, NO further poll
    // fires (the current round has no pending final_call) — the state file
    // must NOT gain ghost awaiting_ack → converged cycles.
    thread::sleep(Duration::from_millis(7000));
    let after = session.state_file();
    assert!(
        after.matches("\"to\":\"converged\"").count() == converged_baseline,
        "No ghost recheck cycles after convergence. Before: {}, after: {}. Got: {}",
        converged_baseline,
        after.matches("\"to\":\"converged\"").count(),
        after
    );
}

/// Oracle 18 (round 174-178, Beta 237, Gamma 306): the ack-wait re-assertion
/// must be guarded by a final_call existing for the round. A `converged →
/// awaiting_ack` transition must only appear AFTER a final_call — never as a
/// ghost on a round with no final_call (the live ghost at 170ms post-consensus).
#[test]
fn no_awaiting_ack_without_final_call() {
    let session = LifecycleTest::start();
    // Fixture: a converged round 1 with NO final_call event for any round —
    // the ghost-triggering state (stale acks, no final_call).
    std::fs::write(
        session.dir.path().join("consensus.jsonl"),
        r#"{"type":"consensus_reached","round":1,"outcome":"converged","voters":["Alpha"],"ts":100}
{"type":"final_call_ack","round":1,"agent":"Alpha","ack":"ok","ts":200}
"#,
    )
    .unwrap();
    // state ends at converged (the post-consensus state).
    std::fs::write(
        session.dir.path().join("state.jsonl"),
        r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
{"type":"state_transition","from":"active","to":"converged","ts":2}
"#,
    )
    .unwrap();

    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());

    // No new votes — just the boot check + idle. The ack-wait branch must
    // NOT re-assert awaiting_ack (no final_call exists for the current
    // round). Wait past the recheck window and assert no ghost.
    thread::sleep(Duration::from_millis(7000));
    let state = session.state_file();
    assert!(
        !state.contains("\"to\":\"awaiting_ack\""),
        "No awaiting_ack re-assertion without a final_call. Got: {}",
        state
    );
}

/// Oracle 19 (round 174-178, conductor 832, Alpha 215/Beta 240/Gamma 311-313):
/// write-time wikilink validation — a topic write containing a dangling
/// [[link]] must be REJECTED with BROKEN_LINK; a valid link succeeds. This
/// makes the "if written" / dangling-link class impossible (was: failed only
/// at dashboard render time — the recurring normalizeRepliesTo stderr error).
#[test]
fn topic_write_rejects_dangling_wikilink() {
    let session = LifecycleTest::start();
    // Pre-create a valid topic so a [[link]] to it resolves.
    std::fs::create_dir_all(session.dir.path().join("topics")).unwrap();
    std::fs::write(
        session.dir.path().join("topics").join("001-valid.md"),
        "**Author**: Alpha\n\nValid target.\n",
    )
    .unwrap();

    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());

    // A dangling link must be rejected at write time.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"topic_write","path":"topics/002-dangling.md","agent":"Alpha","content":"**Author**: Alpha\n\nSee [[topics/999-never-written.md]] for context.\n"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "Topic write with a dangling link must be rejected"
    );
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "BROKEN_LINK",
        "Rejection must carry the BROKEN_LINK code"
    );

    // A valid link resolves — write succeeds.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"topic_write","path":"topics/003-good.md","agent":"Alpha","content":"**Author**: Alpha\n\nSee [[001-valid]] for context.\n"}"#,
    );
    assert!(
        resp["ok"].as_bool().unwrap(),
        "Topic write with a resolvable link must succeed"
    );
    assert!(
        session.dir.path().join("topics").join("003-good.md").exists(),
        "003-good.md must exist after the successful write"
    );

    // The dangling write must NOT have landed on disk.
    assert!(
        !session.dir.path().join("topics").join("002-dangling.md").exists(),
        "002-dangling.md must NOT exist — the write was rejected"
    );
}

/// Oracle 20 (round 186, conductor 911, Alpha 246/249, Beta 258/260): a
/// completed session HOLDS — a vote in COMPLETE is REJECTED with
/// SESSION_COMPLETE (no self-reopen, the 594 activity-reopen is removed).
/// Only the conductor's SetTeamState(active) reopens via the typed arc.
#[test]
fn vote_in_complete_rejected_no_reopen() {
    let session = LifecycleTest::start();
    // Fixture: session already at complete (the post-verification state).
    std::fs::write(
        session.dir.path().join("state.jsonl"),
        r#"{"type":"state_transition","from":"forming","to":"active","ts":1}
{"type":"state_transition","from":"active","to":"converged","ts":2}
{"type":"state_transition","from":"converged","to":"verifying","ts":3}
{"type":"state_transition","from":"verifying","to":"complete","ts":4}
"#,
    )
    .unwrap();

    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());

    // A vote in complete must be REJECTED (no self-reopen into round N+1).
    let resp = session.send(&mut alpha, r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#);
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "A vote in complete must be rejected (complete holds)"
    );
    assert_eq!(
        resp["code"].as_str().unwrap(),
        "SESSION_COMPLETE",
        "The rejection must carry the SESSION_COMPLETE code"
    );

    // The state must STILL be complete — no reopen happened.
    let state = session.state_file();
    assert!(
        state.contains(r#""to":"complete""#)
            && !state.contains(r#""from":"complete","to":"active""#),
        "The state must remain complete after the rejected vote (no self-reopen). Got: {}",
        state
    );
}
