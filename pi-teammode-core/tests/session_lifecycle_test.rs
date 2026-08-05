//! The lifecycle oracle tests (v8.3, mark-based actor machine).
//!
//! These spawn the REAL server with config.json + mark.jsonl fixtures and
//! drive REAL sockets, asserting the machine's authoritative outputs:
//! replies, the mark file, the audit, and work products (G.16 — lossy-
//! tolerant assertions; the machine's truth is never a stringy event file).
//!
//! The guidance-void tests drive the HumanGuidance channel event (the
//! extension's signal; the machine stamps the arrival time).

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
    /// Start with a fresh session fixture: config roster (Alpha initiator)
    /// + the extension's pre-boot mark (active, round 1).
    fn start() -> Self {
        Self::start_with_setup(|_| {})
    }

    fn start_with_setup<F: FnOnce(&tempfile::TempDir)>(setup: F) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"id":"test","agents":[{"name":"Alpha"},{"name":"Beta"},{"name":"Gamma"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("mark.jsonl"),
            "{\"state\":\"active\",\"round\":1}\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("topics")).unwrap();
        setup(&dir);
        let socket_path = dir.path().join("write.sock");
        let _ = std::fs::remove_file(&socket_path);
        let child = Command::new(env!("CARGO_BIN_EXE_pi-teammode-core"))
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

    fn audit(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("audit.jsonl")).unwrap_or_default()
    }

    fn mark(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("mark.jsonl"))
            .unwrap_or_default()
            .lines()
            .last()
            .unwrap_or("")
            .to_string()
    }

    fn wait_for_audit(&self, needle: &str, label: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(9);
        let mut content = String::new();
        while std::time::Instant::now() < deadline {
            content = self.audit();
            if content.contains(needle) {
                return content;
            }
            thread::sleep(Duration::from_millis(200));
        }
        panic!("condition '{}' not reached; audit: {}", label, content);
    }

    fn subscribe_all(&self) -> (UnixStream, UnixStream, UnixStream) {
        let mut alpha = self.connect();
        let mut beta = self.connect();
        let mut gamma = self.connect();
        for (s, name) in [
            (&mut alpha, "Alpha"),
            (&mut beta, "Beta"),
            (&mut gamma, "Gamma"),
        ] {
            let resp = self.send(s, &format!(r#"{{"op":"subscribe","agent":"{}"}}"#, name));
            assert!(resp["ok"].as_bool().unwrap(), "{} subscribe", name);
        }
        (alpha, beta, gamma)
    }

    /// All three vote converged, then ack ok — reaching the Converged state.
    fn converge_round(
        &self,
        alpha: &mut UnixStream,
        beta: &mut UnixStream,
        gamma: &mut UnixStream,
    ) {
        for (s, name) in [
            (&mut *alpha, "Alpha"),
            (&mut *beta, "Beta"),
            (&mut *gamma, "Gamma"),
        ] {
            let resp = self.send(
                s,
                &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
            );
            assert!(resp["ok"].as_bool().unwrap(), "{} vote", name);
        }
        for (s, name) in [
            (&mut *alpha, "Alpha"),
            (&mut *beta, "Beta"),
            (&mut *gamma, "Gamma"),
        ] {
            let resp = self.send(
                s,
                &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name),
            );
            assert!(resp["ok"].as_bool().unwrap(), "{} ack", name);
        }
        self.wait_for_audit("consensus_reached", "round converged");
    }
}

impl Drop for LifecycleTest {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Consensus requires the FULL config roster — one of three connected must
/// NOT reach consensus (the voters:["Gamma"] failure mode of round 104).
#[test]
fn partial_connectivity_does_not_reach_consensus() {
    let session = LifecycleTest::start();
    let mut gamma = session.connect();
    let resp = session.send(&mut gamma, r#"{"op":"subscribe","agent":"Gamma"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "Gamma subscribe");
    let resp = session.send(
        &mut gamma,
        r#"{"op":"vote","agent":"Gamma","vote":"converged"}"#,
    );
    assert!(
        resp["ok"].as_bool().unwrap(),
        "Gamma vote accepted (roster says 3)"
    );

    thread::sleep(Duration::from_millis(2000));
    let audit = session.audit();
    assert!(
        !audit.contains("consensus_reached") && !audit.contains("final_call"),
        "Consensus must NOT fire with 1 of 3 configured agents connected"
    );
}

/// Votes from a NON-configured agent are rejected (the config roster is the
/// authorization source).
#[test]
fn non_config_agent_vote_rejected() {
    let session = LifecycleTest::start();
    let mut delta = session.connect();
    let resp = session.send(&mut delta, r#"{"op":"subscribe","agent":"Delta"}"#);
    assert!(
        resp["ok"].as_bool().unwrap(),
        "Delta subscribe (delivery only)"
    );
    let resp = session.send(
        &mut delta,
        r#"{"op":"vote","agent":"Delta","vote":"converged"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "Non-config agent must not vote"
    );
    assert_eq!(resp["code"].as_str().unwrap(), "INVALID_VOTE");
}

/// The lifecycle gate: a vote outside Active is REJECTED with a clear typed
/// response (SESSION_NOT_ACTIVE), never silently recorded.
#[test]
fn vote_outside_active_rejected() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();
    session.converge_round(&mut alpha, &mut beta, &mut gamma);

    // Now converged — a vote for the next round must be rejected.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "Vote while converged must be rejected"
    );
    assert_eq!(resp["code"].as_str().unwrap(), "SESSION_NOT_ACTIVE");
}

/// The audit records the lifecycle: the converged transition (all_acked_ok)
/// lands in audit.jsonl — the durable observable of the state change (the
/// state.jsonl mechanism is dead; the audit + the mark are the machine's
/// authoritative outputs).
#[test]
fn consensus_records_lifecycle_in_audit() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();
    session.converge_round(&mut alpha, &mut beta, &mut gamma);

    // The audit is a best-effort projection (async write) — poll for both
    // records rather than reading once.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut audit = String::new();
    while std::time::Instant::now() < deadline {
        audit = session.audit();
        if audit.contains("all_acked_ok") && audit.contains("consensus_reached") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        audit.contains("all_acked_ok"),
        "The converged transition must be audited. Got: {}",
        audit
    );
    assert!(
        audit.contains("consensus_reached"),
        "The consensus event must be audited. Got: {}",
        audit
    );
}

/// FINAL_CALL is issued exactly once per convergence; a dissent ack voids
/// the consensus (needs_discussion) — the activity-aware window, signal-
/// driven (no timers).
#[test]
fn final_call_issued_once_dissent_ack_voids() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        let resp = session.send(
            s,
            &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
        );
        assert!(resp["ok"].as_bool().unwrap());
    }
    let content = session.wait_for_audit(r#""kind":"final_call""#, "FINAL_CALL issued");
    assert_eq!(
        content.matches(r#""kind":"final_call""#).count(),
        1,
        "FINAL_CALL must be issued exactly once. Got: {}",
        content
    );

    // A dissent ack voids the consensus.
    let resp = session.send(
        &mut gamma,
        r#"{"op":"final_call_ack","agent":"Gamma","ack":"needs_discussion"}"#,
    );
    assert!(
        resp["ok"].as_bool().unwrap(),
        "Dissent ack accepted (voids consensus)"
    );
    let content = session.wait_for_audit("needs_discussion", "dissent voided");
    assert!(
        !content.contains("consensus_reached"),
        "A dissent ack must not claim consensus. Got: {}",
        content
    );
}

/// After consensus the machine is Converged; a revision verdict (G9)
/// returns it to Active — a fresh vote is accepted again.
#[test]
fn vote_rejected_after_consensus_until_active() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();
    session.converge_round(&mut alpha, &mut beta, &mut gamma);

    // Vote while converged → rejected.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    assert!(!resp["ok"].as_bool().unwrap());
    assert_eq!(resp["code"].as_str().unwrap(), "SESSION_NOT_ACTIVE");

    // A revision verdict (G9) returns the machine to Active (same round).
    std::fs::write(session.dir.path().join("summary-1.md"), "# Summary\n").unwrap();
    // Beta (a NON-initiator) requests the revision — the initiator's verdict
    // does not count toward the revision/approval math.
    let resp = session.send(
        &mut beta,
        r#"{"op":"summary_verify","agent":"Beta","action":"revision_needed"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "revision verdict accepted");
    session.wait_for_audit("revision_needed", "revision transition");

    // Active again → a vote is accepted.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    assert!(
        resp["ok"].as_bool().unwrap(),
        "Vote accepted once active again"
    );
}

/// G10 quorum: a SINGLE approval (even the initiator's) must NOT complete.
/// Two non-initiator approvals complete the session (the mark reaches
/// complete).
#[test]
fn single_approval_does_not_complete() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();
    session.converge_round(&mut alpha, &mut beta, &mut gamma);

    std::fs::write(session.dir.path().join("summary-1.md"), "# Summary\n").unwrap();

    // The initiator (Alpha) approves — 0 non-initiator approvals → Pending.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"summary_verify","agent":"Alpha","action":"approved"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Alpha verify");
    thread::sleep(Duration::from_millis(300));
    assert!(
        !session.mark().contains("complete"),
        "A single approval must NOT complete the session. Mark: {}",
        session.mark()
    );

    // Beta approves — 1/2 → still Pending.
    let resp = session.send(
        &mut beta,
        r#"{"op":"summary_verify","agent":"Beta","action":"approved"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Beta verify");
    thread::sleep(Duration::from_millis(300));
    assert!(
        !session.mark().contains("complete"),
        "One non-initiator approval must NOT complete. Mark: {}",
        session.mark()
    );

    // Gamma approves — 2/2 non-initiators → Complete.
    let resp = session.send(
        &mut gamma,
        r#"{"op":"summary_verify","agent":"Gamma","action":"approved"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Gamma verify");
    session.wait_for_audit("verify_approved", "verify_approved transition");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !session.mark().contains("complete") {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        session.mark().contains("complete"),
        "Two non-initiator approvals must complete. Mark: {}",
        session.mark()
    );
}

/// G8 cap-3: three revision cycles reach the at-cap deadlock → the machine
/// moves to WaitingForUser (a further verify is rejected there).
#[test]
fn cap_three_reaches_waiting_for_user() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();

    std::fs::write(session.dir.path().join("summary-1.md"), "# Summary\n").unwrap();

    // Cycle: converge → verify revision → back to active → re-converge.
    for pass in 1..=3 {
        session.converge_round(&mut alpha, &mut beta, &mut gamma);
        let resp = session.send(
            &mut beta,
            r#"{"op":"summary_verify","agent":"Beta","action":"revision_needed"}"#,
        );
        assert!(resp["ok"].as_bool().unwrap(), "revision pass {}", pass);
        session.wait_for_audit("revision_needed", &format!("revision pass {}", pass));
    }

    // The 3rd revision hits the cap → WaitingForUser.
    session.converge_round(&mut alpha, &mut beta, &mut gamma);
    let resp = session.send(
        &mut beta,
        r#"{"op":"summary_verify","agent":"Beta","action":"revision_needed"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "cap-reaching revision");
    session.wait_for_audit("waiting_for_user", "waiting_for_user transition");

    // In WaitingForUser, a verify is rejected.
    let resp = session.send(
        &mut beta,
        r#"{"op":"summary_verify","agent":"Beta","action":"approved"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "verify in waiting_for_user must be rejected"
    );

    // The human's UserResponded reopens round N+1 → active.
    let resp = session.send(&mut alpha, r#"{"op":"user_responded"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "user_responded accepted");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut mark = String::new();
    while std::time::Instant::now() < deadline {
        mark = session.mark();
        if mark.contains(r#""round":2"#) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        mark.contains(r#""round":2"#),
        "user_responded must advance the round (mark: {})",
        mark
    );
}

/// A NEW human-input topic (the HumanGuidance channel event) voids the
/// in-flight convergence IMMEDIATELY — round_voided, NEVER consensus_reached
/// (the P0 cluster + A5, guidance 459/464: the guidance returns the machine
/// to Active from any non-active state, here the ack phase).
#[test]
fn guidance_voids_pending_consensus_once() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();

    // The votes reach the ack phase.
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        let resp = session.send(
            s,
            &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
        );
        assert!(resp["ok"].as_bool().unwrap());
    }
    session.wait_for_audit("final_call", "final_call issued");

    // A5: the guidance voids the pending round immediately (the machine is
    // AwaitingAck — the arm runs the void arc, not a reference-only update).
    let resp = session.send(&mut alpha, r#"{"op":"human_guidance"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "human_guidance accepted");
    let content = session.wait_for_audit("round_voided", "round voided");
    assert!(
        !content.contains("consensus_reached"),
        "A guidance-void must NOT emit consensus_reached. Got: {}",
        content
    );

    // The machine is Active again — the stale acks are rejected; the round
    // re-votes.
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        let resp = session.send(
            s,
            &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name),
        );
        assert!(
            !resp["ok"].as_bool().unwrap(),
            "{} ack rejected after the void (the machine is Active)",
            name
        );
    }
}

/// After a guidance-void the agents RE-VOTE IN THE SAME ROUND (the counter
/// holds — no advance on void); the re-vote converges.
#[test]
fn void_holds_round_until_converged() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();

    // Guidance → all ack → void.
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        session.send(
            s,
            &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
        );
    }
    session.wait_for_audit("final_call", "final_call issued");
    let resp = session.send(&mut alpha, r#"{"op":"human_guidance"}"#);
    assert!(resp["ok"].as_bool().unwrap());
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        session.send(
            s,
            &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name),
        );
    }
    session.wait_for_audit("round_voided", "round voided");

    // Re-vote in the SAME round (1) — the one-shot: no re-void (the seal
    // was raised by the void). Converges.
    session.converge_round(&mut alpha, &mut beta, &mut gamma);
    let audit = session.audit();
    assert_eq!(
        audit.matches(r#""kind":"round_voided""#).count(),
        1,
        "The same guidance must not re-void (the one-shot). Got: {}",
        audit
    );
    let mark = session.mark();
    assert!(
        !mark.contains(r#""round":2"#),
        "The round must NOT advance on the void/re-vote. Mark: {}",
        mark
    );
}

/// Guidance arriving MID-ack-phase voids the would-be convergence (the same
/// P0 as the pre-ack void).
#[test]
fn guidance_mid_ack_phase_voids_convergence() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();

    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        session.send(
            s,
            &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
        );
    }
    session.wait_for_audit("final_call", "final_call issued");

    // Alpha acks, then guidance arrives, then the remaining acks.
    session.send(
        &mut alpha,
        r#"{"op":"final_call_ack","agent":"Alpha","ack":"ok"}"#,
    );
    let resp = session.send(&mut beta, r#"{"op":"human_guidance"}"#);
    assert!(resp["ok"].as_bool().unwrap());
    session.send(
        &mut beta,
        r#"{"op":"final_call_ack","agent":"Beta","ack":"ok"}"#,
    );
    session.send(
        &mut gamma,
        r#"{"op":"final_call_ack","agent":"Gamma","ack":"ok"}"#,
    );

    let content = session.wait_for_audit("round_voided", "round voided");
    assert!(
        !content.contains("consensus_reached"),
        "Guidance mid-ack must void, not conclude. Got: {}",
        content
    );
}

/// After a void, an agent who wants to veto is NEVER stranded: the round is
/// Active again, the re-vote issues a fresh FINAL_CALL, and a
/// needs_discussion ack reopens the round (needs_discussion).
#[test]
fn dissent_after_void_reopens_round() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();

    // Guidance void.
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        session.send(
            s,
            &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
        );
    }
    session.wait_for_audit("final_call", "final_call issued");
    session.send(&mut alpha, r#"{"op":"human_guidance"}"#);
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        session.send(
            s,
            &format!(r#"{{"op":"final_call_ack","agent":"{}","ack":"ok"}}"#, name),
        );
    }
    session.wait_for_audit("round_voided", "round voided");

    // Re-vote, then Gamma dissents on the FINAL_CALL. The re-vote issues a
    // SECOND final_call (the round's events were reset by the void).
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        session.send(
            s,
            &format!(r#"{{"op":"vote","agent":"{}","vote":"converged"}}"#, name),
        );
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let mut content = String::new();
    while std::time::Instant::now() < deadline {
        content = session.audit();
        if content.matches(r#""kind":"final_call""#).count() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        content.matches(r#""kind":"final_call""#).count() >= 2,
        "The re-vote must issue a fresh FINAL_CALL. Got: {}",
        content
    );
    let resp = session.send(
        &mut gamma,
        r#"{"op":"final_call_ack","agent":"Gamma","ack":"needs_discussion"}"#,
    );
    assert!(
        resp["ok"].as_bool().unwrap(),
        "Dissent ack accepted (the veto must never strand)"
    );

    session.wait_for_audit("ack_dissented", "dissent transitions back to active");
}

/// Guidance arriving in Converged (between the consensus and the summary)
/// returns the machine to ACTIVE (A5, guidance 459/464 — the RESTORED old
/// behavior: injectHumanMessage cleared the stuck states to active). The
/// same round re-votes; the summary/verify phase aborts.
#[test]
fn guidance_in_converged_returns_to_active() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, mut gamma) = session.subscribe_all();
    session.converge_round(&mut alpha, &mut beta, &mut gamma);

    // A5: the guidance in Converged runs the void arc — back to Active.
    let resp = session.send(&mut alpha, r#"{"op":"human_guidance"}"#);
    assert!(resp["ok"].as_bool().unwrap());
    let content = session.wait_for_audit("round_voided", "the guidance voids the convergence");
    // The audit legitimately holds the earlier consensus_reached (the round
    // converged before the guidance) — the VOID LINE itself must not be a
    // consensus_reached event.
    let void_line = content
        .lines()
        .find(|l| l.contains("round_voided"))
        .expect("round_voided line present");
    assert!(
        !void_line.contains("consensus_reached"),
        "The guidance void must NOT emit consensus_reached. Got: {}",
        void_line
    );

    // The machine is Active — the summary/verify phase is aborted; the ops
    // are rejected; the same round re-votes.
    std::fs::write(session.dir.path().join("summary-1.md"), "# Summary\n").unwrap();
    for (s, name) in [
        (&mut alpha, "Alpha"),
        (&mut beta, "Beta"),
        (&mut gamma, "Gamma"),
    ] {
        let resp = session.send(
            s,
            &format!(
                r#"{{"op":"summary_verify","agent":"{}","action":"approved"}}"#,
                name
            ),
        );
        assert!(
            !resp["ok"].as_bool().unwrap(),
            "{} summary_verify rejected after the void (the machine is Active)",
            name
        );
    }
}

/// Write-time wikilink validation is AUDIT-ONLY (guidance 266): a topic
/// write containing an unresolvable [[link]] SUCCEEDS (forward references
/// are legitimate — the rejection band-aid is dead) and the audit records
/// the warning; a resolvable link also succeeds.
#[test]
fn topic_write_dangling_wikilink_audits_not_rejects() {
    let session = LifecycleTest::start();
    std::fs::write(
        session.dir.path().join("topics").join("001-valid.md"),
        "**Author**: Alpha\n\nValid target.\n",
    )
    .unwrap();

    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());

    // A dangling link must NOT reject the write (the band-aid class is dead).
    let resp = session.send(
        &mut alpha,
        r#"{"op":"topic_write","path":"topics/002-dangling.md","agent":"Alpha","content":"**Author**: Alpha\n\nSee [[topics/999-never-written.md]] for context.\n"}"#,
    );
    assert!(
        resp["ok"].as_bool().unwrap(),
        "A dangling link must not reject the write"
    );
    assert!(
        session
            .dir
            .path()
            .join("topics")
            .join("002-dangling.md")
            .exists(),
        "002-dangling.md must exist — the write proceeds (audit-only)"
    );

    // A resolvable link succeeds too.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"topic_write","path":"topics/003-good.md","agent":"Alpha","content":"**Author**: Alpha\n\nSee [[001-valid]] for context.\n"}"#,
    );
    assert!(
        resp["ok"].as_bool().unwrap(),
        "Resolvable link must succeed"
    );
}

/// A completed session HOLDS: a vote in COMPLETE is rejected with
/// SESSION_COMPLETE; only the conductor's Reopen (the typed arc) reopens.
#[test]
fn vote_in_complete_rejected_no_reopen() {
    // Fixture: the mark says complete (the post-verification durable state).
    let session = LifecycleTest::start_with_setup(|dir| {
        std::fs::write(
            dir.path().join("mark.jsonl"),
            "{\"state\":\"active\",\"round\":1}\n{\"state\":\"complete\",\"round\":1}\n",
        )
        .unwrap();
    });

    let mut alpha = session.connect();
    let resp = session.send(&mut alpha, r#"{"op":"subscribe","agent":"Alpha"}"#);
    assert!(resp["ok"].as_bool().unwrap());

    let resp = session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#,
    );
    assert!(
        !resp["ok"].as_bool().unwrap(),
        "A vote in complete must be rejected"
    );
    assert_eq!(resp["code"].as_str().unwrap(), "SESSION_COMPLETE");

    // The state must STILL be complete — no self-reopen.
    assert!(
        session.mark().contains("complete"),
        "The mark must remain complete after the rejected vote. Mark: {}",
        session.mark()
    );

    // The conductor's Reopen transitions to active, round 2.
    let resp = session.send(&mut alpha, r#"{"op":"reopen"}"#);
    assert!(resp["ok"].as_bool().unwrap(), "reopen accepted");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut mark = String::new();
    while std::time::Instant::now() < deadline {
        mark = session.mark();
        if mark.contains(r#""state":"active""#) && mark.contains(r#""round":2"#) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        mark.contains(r#""state":"active""#) && mark.contains(r#""round":2"#),
        "Reopen must advance to active round 2. Mark: {}",
        mark
    );
}

/// A CORRUPT mark is VISIBLE at boot (never a silent round-1 Active) — the
/// server refuses to start with a clear failure.
#[test]
fn corrupt_mark_fails_boot_visibly() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.json"),
        r#"{"agents":[{"name":"Alpha"}]}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("mark.jsonl"), "not json at all\n").unwrap();
    let socket_path = dir.path().join("write.sock");

    let output = Command::new(env!("CARGO_BIN_EXE_pi-teammode-core"))
        .arg("--whiteboard-dir")
        .arg(dir.path())
        .arg("--socket-path")
        .arg(&socket_path)
        .output()
        .expect("server must run");
    assert!(
        !output.status.success(),
        "A corrupt mark must fail the boot (visible, not silent round-1 Active)"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("corrupt mark"),
        "The boot failure must name the corrupt mark. Got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A MISSING mark fails the boot loudly (guidance 286/320): the extension
/// writes the mark at every start/resume; absence is the wiring's anomaly.
#[test]
fn missing_mark_fails_boot_visibly() {
    // Guidance 286/320: a missing mark at boot is the wiring's anomaly — the
    // fabricated "fresh round 1" default DIES. The server refuses to start
    // loudly (the extension writes the mark at every start/resume).
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.json"),
        r#"{"agents":[{"name":"Alpha"}]}"#,
    )
    .unwrap();
    let socket_path = dir.path().join("write.sock");
    let output = Command::new(env!("CARGO_BIN_EXE_pi-teammode-core"))
        .arg("--whiteboard-dir")
        .arg(dir.path())
        .arg("--socket-path")
        .arg(&socket_path)
        .output()
        .expect("server must run");
    assert!(
        !output.status.success(),
        "A missing mark must fail the boot (never silently fresh round 1)"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("mark file"),
        "The boot failure must name the missing mark. Got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Guidance 338/342 + Alpha 130's wake-chain condition: when a vote arrives,
/// the machine nudges the NON-voters via their inbox (the reminder targets
/// only the missing — the voter is never re-triggered). The wake chain
/// (WriteInbox → ToAgent → the agent's socket → deliverInbox) is the
/// mechanism that makes the vote stall unescapable.
#[test]
fn vote_reminder_nudges_only_the_non_voters() {
    let session = LifecycleTest::start();
    let (mut alpha, mut beta, _gamma) = session.subscribe_all();

    // Alpha votes — Beta and Gamma are the non-voters.
    let resp = session.send(
        &mut alpha,
        r#"{"op":"vote","agent":"Alpha","vote":"converged","reason":"t"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Alpha vote");

    // The reminder lands in Beta's inbox (the wake chain's durable record).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut inbox = String::new();
    while std::time::Instant::now() < deadline {
        inbox = std::fs::read_to_string(session.dir.path().join("inboxes").join("Beta.json"))
            .unwrap_or_default();
        if inbox.contains("waiting for your vote") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        inbox.contains("waiting for your vote"),
        "Beta (a non-voter) must receive the vote reminder. Inbox: {}",
        inbox
    );
    assert!(
        inbox.contains("1 of 3 agents have voted"),
        "The reminder carries the current count. Inbox: {}",
        inbox
    );

    // Beta votes — Gamma is now the only non-voter.
    let resp = session.send(
        &mut beta,
        r#"{"op":"vote","agent":"Beta","vote":"converged","reason":"t"}"#,
    );
    assert!(resp["ok"].as_bool().unwrap(), "Beta vote");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut inbox = String::new();
    while std::time::Instant::now() < deadline {
        inbox = std::fs::read_to_string(session.dir.path().join("inboxes").join("Gamma.json"))
            .unwrap_or_default();
        if inbox.contains("waiting for your vote") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        inbox.contains("2 of 3 agents have voted"),
        "Gamma (the remaining non-voter) must be reminded with the updated count. Inbox: {}",
        inbox
    );
}
