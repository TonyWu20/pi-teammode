use std::collections::HashMap;
use std::collections::HashSet;
use std::cell::Cell;
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Parser;

use pi_teammode_core::*;

/// Maximum message size in bytes (1MB). Prevents OOM DoS (A3 fix).
const MAX_MSG_SIZE: usize = 1_000_000;

/// Shared state accessible from all connection handler threads.
struct ServerState {
    events: EventStore,
    /// Maps agent name -> socket thread name (A1 fix: socket-to-agent identity binding).
    agents: Mutex<HashMap<AgentName, String>>,
    /// Maps agent name -> notify forward channel (Phase 2.5 notify parity).
    /// The subscribed agent's connection thread drains this channel and
    /// writes the notification to its socket.
    notify_channels: Mutex<HashMap<AgentName, std::sync::mpsc::Sender<String>>>,
    /// Dedicated conductor channel (Round 46/53): the TS extension subscribes
    /// as agent:"conductor" and receives NotifyConductor/status pushes here.
    /// Kept SEPARATE from notify_channels so an agent named "conductor"
    /// cannot hijack conductor notifications.
    conductor_channel: Mutex<Option<std::sync::mpsc::Sender<String>>>,
    /// G7: per-round revision counts (TS parity: in-memory, cap at 3).
    revision_counts: Mutex<std::collections::HashMap<u32, u32>>,
    /// Round 94 fix (Alpha 108): serializes check_verification_complete.
    /// TS runs verdict analysis on a single thread; Rust's thread-per-
    /// connection model can interleave two summary_verify ops. The lock
    /// restores TS's implicit serialization so the verdict analysis and
    /// resulting state push cannot race (last-writer-wins overwriting
    /// `complete` with a stale revision verdict).
    verification_lock: Mutex<()>,
    /// Round 110 fix (Gamma 176/Beta 129): serializes run_consensus_check.
    /// TS's checkConsensus runs single-threaded; Rust's vote handler + the
    /// 5.5s re-check thread can both run check_consensus concurrently,
    /// issuing duplicate FINAL_CALLs (rounds 104/106 showed triple-fire at
    /// identical ts). The lock makes check-append atomic.
    consensus_lock: Mutex<()>,
    started_at: u64,
    whiteboard_dir: PathBuf,
}

impl ServerState {
    fn new(events: EventStore, whiteboard_dir: PathBuf) -> Self {
        ServerState {
            events,
            agents: Mutex::new(HashMap::new()),
            notify_channels: Mutex::new(HashMap::new()),
            conductor_channel: Mutex::new(None),
            revision_counts: Mutex::new(std::collections::HashMap::new()),
            verification_lock: Mutex::new(()),
            consensus_lock: Mutex::new(()),
            started_at: now_ms(),
            whiteboard_dir,
        }
    }

    /// Register the conductor channel (TS extension subscription).
    fn register_conductor(&self, tx: std::sync::mpsc::Sender<String>) {
        if let Ok(mut slot) = self.conductor_channel.lock() {
            *slot = Some(tx);
        }
    }

    /// Push a message to the conductor's channel.
    fn push_conductor(&self, message: &str) {
        let tx = match self.conductor_channel.lock() {
            Ok(slot) => slot.clone(),
            Err(_) => None,
        };
        if let Some(tx) = tx {
            let _ = tx.send(format!(
                r#"{{"op":"conductor_notify","message":{}}}"#,
                serde_json::to_string(message).unwrap_or_else(|_| "\"\"".to_string())
            ));
        }
    }

    /// Round 53 follow-up: durable inbox write. Appends a message to the
    /// agent's inbox FILE ({sessionDir}/inboxes/{agent}.json) atomically.
    /// This is the source of truth — the socket push is only the accelerator.
    fn append_inbox(&self, agent: &str, message: &str) {
        let inbox_path = self.whiteboard_dir.join("inboxes").join(format!("{}.json", agent));
        // Read existing messages (JSON array)
        let mut msgs: Vec<serde_json::Value> = Vec::new();
        if let Ok(content) = fs::read_to_string(&inbox_path) {
            if let Ok(v) = serde_json::from_str::<Vec<serde_json::Value>>(&content) {
                msgs = v;
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let timestamp_ms = now.as_millis() as u64;
        let entry = serde_json::json!({
            "from": "conductor",
            "text": message,
            "timestamp": format!("{}", timestamp_ms),
            "read": false,
        });
        msgs.push(entry);
        let content = serde_json::to_string_pretty(&msgs).unwrap_or_default();
        // Atomic write (tmp + rename)
        if let Some(parent) = inbox_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = inbox_path.with_extension(format!("tmp.{}", timestamp_ms));
        if fs::write(&tmp, content).is_ok() {
            let _ = fs::rename(&tmp, &inbox_path);
        }
    }

    /// G9/G10: broadcast an inbox message to ALL subscribed agents.
    fn broadcast_inbox(&self, message: &str) {
        let targets: Vec<AgentName> = self
            .notify_channels
            .lock()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        for t in targets {
            self.append_inbox(&t.to_string(), message);
            let payload = format!(
                r#"{{"op":"inbox_write","to":"{}","message":{}}}"#,
                t,
                serde_json::to_string(message).unwrap_or_else(|_| "\"\"".to_string())
            );
            let _ = self.forward_notify(&t, payload);
        }
    }

    /// Register a notify forward channel for a subscribed agent.
    fn register_notify(&self, agent: AgentName, tx: std::sync::mpsc::Sender<String>) {
        if let Ok(mut map) = self.notify_channels.lock() {
            map.insert(agent, tx);
        }
    }

    /// Forward a notification to the target agent's subscribed socket.
    /// Returns Ok(()) if delivered, Err(agent) if target not subscribed.
    fn forward_notify(&self, target: &AgentName, payload: String) -> Result<(), AgentName> {
        let tx = match self.notify_channels.lock() {
            Ok(m) => m.get(target).cloned(),
            Err(_) => return Err(target.clone()),
        };
        match tx {
            Some(tx) => tx.send(payload).map_err(|_| target.clone()),
            None => Err(target.clone()),
        }
    }

    /// Unregister a notify channel (disconnect cleanup).
    fn unregister_notify(&self, agent: &AgentName) {
        if let Ok(mut map) = self.notify_channels.lock() {
            map.remove(agent);
        }
    }

    fn uptime_ms(&self) -> u64 {
        now_ms().saturating_sub(self.started_at)
    }

    fn lock_agents(&self) -> std::sync::MutexGuard<'_, HashMap<AgentName, String>> {
        self.agents.lock().unwrap_or_else(|poisoned| {
            let msg = "Mutex poisoned — agent list reset".to_string();
            log_error(
                &self.whiteboard_dir,
                &ErrorLogEntry {
                    ts: now_ms(),
                    code: "LOCK_POISONED".into(),
                    message: msg,
                    agent: None,
                    op: None,
                },
            );
            let mut guard = poisoned.into_inner();
            *guard = HashMap::new();
            guard
        })
    }

    fn log_team_error(&self, err: &TeamError, agent: Option<&str>, op: Option<&str>) {
        log_error(
            &self.whiteboard_dir,
            &ErrorLogEntry {
                ts: now_ms(),
                code: err.code().into(),
                message: err.to_string(),
                agent: agent.map(|s| s.to_string()),
                op: op.map(|s| s.to_string()),
            },
        );
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Check whether a PID is alive via /proc (Linux, zero dependencies).
fn pid_alive(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{}", pid)).exists()
}

fn main() -> Result<()> {
    let args = Args::parse();

    // Shadow mode: connect to running TS session, observe traffic
    if args.shadow {
        // Unwrap shadow-specific args (validated by clap requires="shadow")
        let shadow_args = Args {
            whiteboard_dir: args.output_dir,
            socket_path: None,
            consensus_path: args.consensus_path,
            shadow: true,
            output_dir: None,
            state_jsonl: args.state_jsonl,
            resume: false,
        };
        return run_shadow(shadow_args);
    }

    // Server mode: unwrap required args (validated by clap required_unless_present="shadow")
    let whiteboard_dir = args.whiteboard_dir.unwrap();
    let socket_path = args.socket_path.unwrap();

    // Bug 2 fix (Beta 060): PID self-protection — refuse to start if another
    // instance is alive. Uses /proc (Linux) — no libc dependency. Server mode
    // only: shadow mode is a read-only observer that must coexist with a live
    // server. Prevents double-writers on consensus.jsonl/state.jsonl after
    // a /reload orphans the previous Rust child.
    let pid_path = whiteboard_dir.join("rust.pid");
    if let Ok(existing) = fs::read_to_string(&pid_path) {
        if let Ok(pid) = existing.trim().parse::<i32>() {
            if pid_alive(pid) && pid != std::process::id() as i32 {
                eprintln!(
                    "teammode: another instance is running (pid={}) — exiting",
                    pid
                );
                return Ok(());
            }
        }
    }
    if let Err(e) = fs::write(&pid_path, format!("{}", std::process::id())) {
        eprintln!("teammode: cannot write rust.pid: {}", e);
    }

    let _ = fs::remove_file(&socket_path);

    // Load consensus events from disk
    let jsonl_path = whiteboard_dir.join("consensus.jsonl");
    let event_store =
        EventStore::open(&jsonl_path).context(format!("Cannot open {}", jsonl_path.display()))?;

    let state = Arc::new(ServerState::new(event_store, whiteboard_dir.clone()));

    // Round 116 (conductor 525): --resume boot-time reset. TS knows the
    // session was resumed and passes it explicitly. On boot with --resume,
    // mirror TS's restoreState rule (team-manager.ts:1667-1674): reset
    // complete/stopped → active BEFORE any agent connects. Without this,
    // Rust derives `complete` from state.jsonl and gates every vote
    // (SESSION_NOT_ACTIVE storm) until TS's racy reset append lands.
    if args.resume {
        // Round 140 (633 cleanup): typed boot reset. Match the typed
        // session — Complete → return_to_active, Stopped → resume. Both
        // arcs are compile-time-gated on their tags.
        let boot_session = AnySession::from_events(read_state_transitions(
            &whiteboard_dir.join("state.jsonl"),
        ));
        let reset = match boot_session {
            AnySession::Complete(s) => {
                let active: TypedSession<ActiveTag> = s.return_to_active();
                active.events.last().cloned()
            }
            AnySession::Stopped(s) => {
                let active: TypedSession<ActiveTag> = s.resume();
                active.events.last().cloned()
            }
            _ => None,
        };
        if let Some(ev) = reset {
            if let Ok(line) = serde_json::to_string(&ev) {
                let state_path = whiteboard_dir.join("state.jsonl");
                if let Ok(mut f) = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&state_path)
                {
                    let _ = writeln!(f, "{}", line);
                }
            }
            state.push_conductor(&format!("state:active"));
            state.push_conductor(&format!("status:Resumed"));
        }
    }

    // Bind Unix socket
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("Cannot bind {}", socket_path.display()))?;

    // Set socket permissions to 0o600 (owner-only access)
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
        .context("Cannot set socket permissions")?;

    // Round 159 (Beta 212, Gamma 268/276): boot-time consensus check. A
    // final_call pending across a restart (or a mid-ack void reset) leaves
    // the machine deriving ACTIVE with no trigger to re-run the check — the
    // recheck poll only schedules after a vote/ack, and the ack gate
    // (ACK_NOT_IN_PHASE) rejects acks BEFORE they could trigger it
    // (circular). Running the check once at boot makes the self-heal
    // deterministic: the consensus.rs ack-wait branch emits
    // SetTeamState(awaiting_ack), healing the state before any ack arrives.
    let boot_agents = configured_agents(&state);
    run_consensus_check(&state, &boot_agents);

    eprintln!("teammode: listening on {}", socket_path.display());

    // Connection counter for thread naming
    let next_id = AtomicU64::new(1);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state = Arc::clone(&state);
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                thread::Builder::new()
                    .name(format!("pi-client-{}", id))
                    .spawn(move || {
                        handle_client(stream, state);
                    })
                    .context("Failed to spawn client thread")?;
            }
            Err(e) => {
                eprintln!("teammode: accept error: {e}");
            }
        }
    }
    Ok(())
}

fn handle_client(stream: UnixStream, state: Arc<ServerState>) {
    let mut reader =
        BufReader::new(stream.try_clone().expect("teammode: failed to clone stream"));
    let mut writer = stream;

    // Phase 2.5: notify delivery requires periodic wake-ups to drain the
    // forward channel. Set a read timeout so read_line returns periodically
    // even with no incoming data, letting the loop check for notifications.
    if let Ok(clone) = writer.try_clone() {
        let _ = clone.set_read_timeout(Some(Duration::from_millis(100)));
    }

    // Track subscription for cleanup on disconnect
    let subscribed_agent = Cell::new(None::<AgentName>);

    // Phase 2.5: notify forward channel — this connection's agent receives
    // notifications via this channel; drained below and written to its socket.
    let (notify_tx, notify_rx) = std::sync::mpsc::channel::<String>();

    // Drop guard — removes subscription on thread exit
    struct CleanupGuard<'a> {
        state: &'a Arc<ServerState>,
        agent: &'a Cell<Option<AgentName>>,
    }
    impl Drop for CleanupGuard<'_> {
        fn drop(&mut self) {
            if let Some(agent) = self.agent.take() {
                self.state.lock_agents().remove(&agent);
                self.state.unregister_notify(&agent);
            }
        }
    }
    let _guard = CleanupGuard {
        state: &state,
        agent: &subscribed_agent,
    };

    let mut buf = String::new();
    loop {
        // Phase 2.5: drain pending notifications to this agent's socket
        while let Ok(payload) = notify_rx.try_recv() {
            if writeln!(writer, "{}", payload).is_err() {
                // Socket write failed — connection is gone; clean up and exit
                return;
            }
        }

        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            // Read timeout: no incoming data — loop to drain notifications
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => {
                eprintln!("teammode: read error: {e}");
                break;
            }
        }

        // A5 fix: check buffer length BEFORE processing.
        // read_line() can grow unbounded for newline-less payloads — OOM before process_message.
        if buf.len() > MAX_MSG_SIZE {
            let fallback = r#"{"ok":false,"code":"PAYLOAD_TOO_LARGE","message":"Line exceeds max size","recoverable":true}"#;
            let _ = writeln!(&mut writer, "{}", fallback);
            buf.clear();
            continue;
        }

        let line = buf.trim();
        if line.is_empty() {
            continue;
        }

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            process_message(line, &state, &subscribed_agent, &notify_tx)
        }));

        match result {
            Ok(Some(response)) => { send_response(&mut writer, &response, &state, None); }
            Ok(None) => {} // Client disconnected, handled in send_response
            Err(panic) => {
                let msg = if let Some(s) = panic.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = panic.downcast_ref::<&str>() {
                    s.to_string()
                } else {
                    "unknown panic".to_string()
                };
                state.log_team_error(
                    &TeamError::Internal(msg.clone()),
                    None,
                    Some("panic"),
                );
                // Static fallback — no allocation, no serialization risk
                let fallback = r#"{"ok":false,"code":"INTERNAL","message":"Handler panicked","recoverable":true}"#;
                let _ = writeln!(&mut writer, "{}", fallback);
            }
        }
    }
}

fn process_message(
    line: &str,
    state: &Arc<ServerState>,
    subscribed_agent: &Cell<Option<AgentName>>,
    notify_tx: &std::sync::mpsc::Sender<String>,
) -> Option<ServerResponse> {
    // A3 fix: payload size gate before deserialization (prevents OOM DoS)
    if line.len() > MAX_MSG_SIZE {
        return Some(ServerResponse::error(
            "PAYLOAD_TOO_LARGE",
            &format!("Message too large: {} bytes (max {})", line.len(), MAX_MSG_SIZE),
            true,
            Some("Reduce your message size."),
        ));
    }

    let msg = match serde_json::from_str::<ClientMessage>(line) {
        Ok(m) => m,
        Err(e) => {
            return Some(ServerResponse::error(
                "PARSE_ERROR",
                &format!("{}", e),
                true,
                Some("Check JSON format with 'op' field"),
            ));
        }
    };

    let response = dispatch(msg, state, subscribed_agent, notify_tx);
    Some(response)
}

/// Send a structured response to the agent. Returns None on write failure (disconnect).
fn send_response(
    writer: &mut UnixStream,
    response: &ServerResponse,
    state: &Arc<ServerState>,
    agent: Option<&str>,
) -> bool {
    // If the response is an error, also log to errors.jsonl
    // Round 174-178 (Beta 237, Gamma 306): SESSION_NOT_ACTIVE is a NORMAL
    // lifecycle rejection (agents vote during converged/verifying/
    // awaiting_ack) — it was logged per-rejection, spamming errors.jsonl
    // and contributing to the TUI lag. The agent sees the rejection in the
    // tool response; skip the error-log for this code.
    if !response.ok {
        if let (Some(code), Some(message)) = (&response.code, &response.message) {
            if code != "SESSION_NOT_ACTIVE" {
                state.log_team_error(
                    &TeamError::Internal(format!("{}: {}", code, message)),
                    agent,
                    Some("dispatch"),
                );
            }
        }
    }

    let json = serde_json::to_string(response).unwrap_or_else(|_| {
        r#"{"ok":false,"code":"SERIALIZE_ERROR","message":"Cannot serialize response","recoverable":true}"#.to_string()
    });

    writeln!(writer, "{}", json).is_ok()
}

/// Round 116 (conductor 522, Beta 153): latest human-input guidance mtime.
/// Scans topics/ for NNN-human-input-*.md files (naming verified at
/// team-manager.ts:1482-1501). Returns the newest mtime as unix-ms, or 0.
fn latest_guidance_mtime(state: &ServerState) -> u64 {
    let topics_dir = state.whiteboard_dir.join("topics");
    let mut latest = 0u64;
    let entries = match fs::read_dir(&topics_dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.contains("human-input") {
            continue;
        }
        // Round 175-178 (conductor 860, Alpha 224): flatten the triple
        // nested if-let with let-else chains (error-handling structure,
        // not parsing).
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        let Ok(ms) = mtime.duration_since(std::time::UNIX_EPOCH) else {
            continue;
        };
        latest = latest.max(ms.as_millis() as u64);
    }
    latest
}

/// Round 116 (Beta 153): consensus reference — the latest ConsensusReached
/// OR RoundVoided event ts (or 0 if none). Guidance newer than this voids
/// the round. RoundVoided is included so the void's own ts advances the
/// reference (one-shot guarantee — no infinite re-void).
fn consensus_reference_ts(state: &ServerState) -> u64 {
    state
        .events
        .all_events()
        .iter()
        .filter_map(|e| match e {
            ConsensusEvent::ConsensusReached { ts, .. } => Some(*ts),
            ConsensusEvent::RoundVoided { ts, .. } => Some(*ts),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Run the consensus check and execute ALL side effects (shared by the vote
/// handler and the FINAL_CALL delayed re-check thread).
fn run_consensus_check(
    state: &Arc<ServerState>,
    active_agents: &std::collections::HashSet<AgentName>,
) {
    // Round 110 fix: serialize check-append. Two threads (vote handler +
    // re-check) could both see "no final_call" and issue duplicates — the
    // triple-fire at identical ts (rounds 104/106). Lock makes the
    // read-check-append sequence atomic, mirroring TS's single thread.
    let _consensus_guard = state
        .consensus_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let events = state.events.all_events();
    let (mut outcome, mut side_effects) = check_consensus(&events, active_agents, now_ms());

    // Round 116 (conductor 522, Beta 153): guidance-void. If the round
    // WOULD reach consensus but a human-input topic exists newer than the
    // last consensus_reached, void it (NeedsDiscussion-style) — the
    // guidance must be surfaced to the team before the round completes.
    // Reference advances on the void's own ConsensusReached event, so the
    // next round completes (one-shot restart guarantee, no deadlock).
    //
    // NAMED INVARIANT (Round 159, Beta 220, Gamma 280 — Option A):
    // "Guidance voids an IN-FLIGHT round; a round with all acks recorded
    // is concluded — guidance applies to the next round; dissent remains
    // the post-guidance veto." This check runs ONLY when the outcome is
    // Converged (i.e. BEFORE consensus_reached is recorded). Once
    // consensus_reached exists, has_consensus_reached → AlreadyResolved,
    // so a round that already recorded its outcome is never retroactively
    // voided — the acks are complete expressions (Read C: a round advances
    // iff it recorded an outcome).
    if matches!(outcome, ConsensusOutcome::Converged { .. }) {
        let guidance = latest_guidance_mtime(state);
        let reference = consensus_reference_ts(state);
        if guidance > reference {
            let round_num = match outcome {
                ConsensusOutcome::Converged { round } => round,
                _ => unreachable!(),
            };
            let now = now_ms();
            // Round 128 (Read C): append RoundVoided, NOT
            // ConsensusReached{NeedsDiscussion}. The void HOLDS the round —
            // agents re-vote in the SAME round (counter doesn't burn). A
            // real dissent still appends ConsensusReached{NeedsDiscussion}
            // and advances (TS parity). The reference advances on the
            // RoundVoided ts (one-shot guarantee preserved).
            outcome = ConsensusOutcome::NeedsDiscussion { round: round_num };
            side_effects = vec![
                SideEffect::AppendConsensusEvent(ConsensusEvent::RoundVoided {
                    round: round_num,
                    ts: now,
                    reason: Some("new conductor guidance pending".to_string()),
                }),
                SideEffect::NotifyConductor {
                    message: format!(
                        "Round {} held — new conductor guidance pending. Agents must process it before consensus. Re-vote in round {}.",
                        round_num, round_num
                    ),
                },
                SideEffect::UpdateWhiteboardStatus(format!(
                    "Round {} held — new guidance pending",
                    round_num
                )),
                SideEffect::WriteInbox {
                    agent: "*all*".to_string(),
                    message: format!(
                        "Round {} held — new conductor guidance pending. Read the latest human-input topic, then re-vote in round {}.",
                        round_num, round_num
                    ),
                },
                SideEffect::SetTeamState {
                    new_state: "active".to_string(),
                },
            ];
        }
    }

    // Gap 8: if this re-check itself issues a FINAL_CALL (edge case) or the
    // window is still pending, schedule another re-check.
    // Round 174-178 (Beta 237, Gamma 306): scope to the CURRENT round's
    // final_call — `any FinalCall` in the WHOLE log matched the OLD round's
    // final_call after a consensus advanced the round, scheduling an
    // infinite 5.5s poll loop that kept the machine busy and delayed the
    // summary phase by minutes (the conductor's "wasted 2-3 rounds").
    let current_rnd = current_round(&state.events.all_events());
    let needs_recheck = matches!(outcome, ConsensusOutcome::NoChange)
        && state.events.all_events().iter().any(|e| matches!(e, ConsensusEvent::FinalCall { round, .. } if *round == current_rnd));
    if needs_recheck {
        let state_for_recheck = Arc::clone(state);
        let agents_for_recheck = active_agents.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5500));
            run_consensus_check(&state_for_recheck, &agents_for_recheck);
        });
    }

    for effect in side_effects {
        match effect {
            SideEffect::AppendConsensusEvent(consensus_event) => {
                state.events.push(consensus_event);
                let _ = state.events.flush();
            }
            // Round 46/53: execute ALL side effects over the socket
            // channel — TS displays via conductor_channel / notify_channels.
            SideEffect::NotifyConductor { message } => {
                state.push_conductor(&message);
            }
            SideEffect::UpdateWhiteboardStatus(status) => {
                // Round 94 fix: prefix with `status:` so TS routes it to
                // updateWhiteboardStatus instead of the toast-only else
                // branch (bare messages never updated the status bar).
                state.push_conductor(&format!("status:{}", status));
            }
            SideEffect::WriteInbox { agent, message } => {
                // Round 53 follow-up (Alpha 081): WriteInbox must be
                // DURABLE — write the inbox FILE (source of truth) AND
                // push the socket (prompt accelerator). Socket-only
                // delivery loses messages when agents are disconnected
                // (the round-55 broadcast failure).
                //
                // Gap 6 (Round 53 audit): *converged* marker means
                // "summary-nudge" — resolve initiator (config agents[0])
                // and others (agents[1..]) per TS spec.
                let targets: Vec<(String, String)> = if agent == "*all*" {
                    state.notify_channels.lock()
                        .map(|m| m.keys().map(|k| (k.to_string(), message.clone())).collect())
                        .unwrap_or_default()
                } else if agent == "*converged*" {
                    // Resolve config.json agents order (TS spec: agents[0] = initiator)
                    let mut initiator: Option<String> = None;
                    let mut others: Vec<String> = Vec::new();
                    if let Ok(cfg) = fs::read_to_string(state.whiteboard_dir.join("config.json")) {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cfg) {
                            if let Some(arr) = v.get("agents").and_then(|a| a.as_array()) {
                                for (i, a) in arr.iter().enumerate() {
                                    if let Some(name) = a.get("name").and_then(|n| n.as_str()) {
                                        if i == 0 {
                                            initiator = Some(name.to_string());
                                        } else {
                                            others.push(name.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let round_num = message.trim_end_matches('!').rsplit(' ').next().unwrap_or("");
                    let mut out = Vec::new();
                    if let Some(init) = initiator {
                        out.push((init.clone(), format!(
                            "Consensus reached in round {}! You are the initiator. Please write a comprehensive final summary to summary-{}.md covering: 1. Core question and context, 2. Key findings and conclusions, 3. Dissenting perspectives, 4. Open questions, 5. Recommendations. When done, notify the team.",
                            round_num, round_num
                        )));
                        for other in others {
                            out.push((other.clone(), format!(
                                "Consensus reached in round {}! **{}** is writing the summary. Please wait for verification instructions.",
                                round_num, init
                            )));
                        }
                    }
                    out
                } else {
                    vec![(agent.clone(), message.clone())]
                };
                for (t, m) in targets {
                    // Durable layer: append to inbox file
                    state.append_inbox(&t, &m);
                    // Prompt layer: push via socket if connected
                    let agent_name = AgentName::from(t.as_str());
                    let payload = format!(
                        r#"{{"op":"inbox_write","to":"{}","message":{}}}"#,
                        agent_name,
                        serde_json::to_string(&m).unwrap_or_else(|_| "\"\"".to_string())
                    );
                    let _ = state.forward_notify(&agent_name, payload);
                }
            }
            SideEffect::SetTeamState { new_state } => {
                // Round 140 (633 cleanup): typed validation. Derive the
                // typed session and validate the target arc through the
                // machine (validate_op → validate_transition), replacing
                // the string from_name + is_valid_transition pair. The
                // append stays durable-first (file authoritative before the
                // push); same-state skip preserved.
                let state_path = state.whiteboard_dir.join("state.jsonl");
                let session = current_session(state);
                let to_state = SessionState::from_name(&new_state);
                let prev = session.current_state();
                if prev != to_state {
                    if session.validate_op(to_state).is_err() {
                        // Illegal arc — log, still notify intent.
                        state.log_team_error(
                            &TeamError::Internal(format!(
                                "SetTeamState: illegal transition {} -> {}",
                                prev.name(),
                                new_state
                            )),
                            None,
                            Some("SetTeamState"),
                        );
                        state.push_conductor(&format!("state:{}", new_state));
                    } else {
                        let ev = ConsensusEvent::StateTransition {
                            from: pi_teammode_core::protocol::StateName(prev.name().to_string()),
                            to: pi_teammode_core::protocol::StateName(new_state.clone()),
                            trigger: pi_teammode_core::protocol::Trigger::unknown(),
                            actor: pi_teammode_core::protocol::ActorName::system(),
                            ts: now_ms(),
                        };
                        if let Ok(line) = serde_json::to_string(&ev) {
                            if let Ok(mut f) = fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(&state_path)
                            {
                                let _ = writeln!(f, "{}", line);
                            }
                        }
                    }
                }
                // Beta 139: push AFTER the append. The socket push can land
                // at TS before Rust's file write (ordering race) — TS would
                // read a stale file, append its own line, then Rust's append
                // doubles it. Appending first makes the file authoritative
                // before the notification goes out; TS's to-idempotent dedup
                // then sees lastTo === target and skips. Single write always.
                state.push_conductor(&format!("state:{}", new_state));
            }
        }
    }
}

fn dispatch(
    msg: ClientMessage,
    state: &Arc<ServerState>,
    subscribed_agent: &Cell<Option<AgentName>>,
    notify_tx: &std::sync::mpsc::Sender<String>,
) -> ServerResponse {
    match msg {
        ClientMessage::Subscribe { agent } => {
            // A4 fix: validate agent name is non-empty and reasonable length
            let trimmed = agent.trim();
            if trimmed.is_empty() || trimmed.len() > 64 {
                return ServerResponse::error(
                    "INVALID_AGENT",
                    &format!("Invalid agent name: '{}' (must be 1-64 chars)", agent),
                    true,
                    Some("Use a non-empty agent name."),
                );
            }
            // Round 46/53: the TS extension subscribes as agent:"conductor" to
            // receive NotifyConductor/status pushes. Kept in a SEPARATE channel
            // so an agent named "conductor" cannot hijack conductor notifications.
            if agent.0 == "conductor" {
                state.register_conductor(notify_tx.clone());
                return ServerResponse::ok();
            }
            // A1 fix: socket-to-agent identity binding — map agent to thread name
            let thread_name = std::thread::current().name().unwrap_or("unknown").to_string();
            state.lock_agents().insert(agent.clone(), thread_name);
            // Phase 2.5: register this connection's notify forward channel
            state.register_notify(agent.clone(), notify_tx.clone());
            subscribed_agent.set(Some(agent));
            ServerResponse::ok()
        }

        ClientMessage::Notify {
            agent: target,
            notify_type,
        } => {
            // Phase 2.5: forward the notification to the target agent's
            // subscribed socket (mirrors TS agentSockets map).
            // Matches TS semantics: ok regardless, warn if target not subscribed.
            let payload = format!(
                r#"{{"op":"notify","type":"{}"}}"#,
                notify_type.as_deref().unwrap_or("inbox")
            );
            match state.forward_notify(&target, payload) {
                Ok(()) => ServerResponse::ok(),
                Err(agent) => {
                    eprintln!("teammode: notify target '{}' has no subscribed socket", agent);
                    ServerResponse::ok()
                }
            }
        }

        ClientMessage::Vote { agent, vote, reason } => {
            // A1 fix: validate agent in vote matches subscribed identity on this socket
            let is_subscribed = subscribed_agent.take();
            match is_subscribed.as_deref() {
                None => {
                    // Socket never subscribed — can't vote at all
                    return ServerResponse::error(
                        "INVALID_VOTE",
                        &format!("Agent '{}' has not subscribed to this session", agent),
                        true,
                        Some("Subscribe to the session before voting."),
                    );
                }
                Some(registered) if agent.0 != registered => {
                    // Socket subscribed as X, trying to vote as Y — identity spoofing
                    subscribed_agent.set(Some(AgentName::from(registered)));
                    return ServerResponse::error(
                        "IDENTITY_MISMATCH",
                        &format!("Vote agent '{}' does not match subscribed identity '{}'", agent, registered),
                        true,
                        Some("Use your own agent name for voting, not another agent's."),
                    );
                }
                _ => {
                    // Identity matches — restore and proceed
                    subscribed_agent.set(is_subscribed);
                }
            }

            // A4 fix: validate agent name
            if agent.trim().is_empty() || agent.len() > 64 {
                return ServerResponse::error(
                    "INVALID_AGENT",
                    &format!("Invalid agent name: '{}'", agent),
                    true,
                    Some("Use a valid non-empty agent name."),
                );
            }

            let events = state.events.all_events();
            let round = current_round(&events);

            // Round 110 fix (Gamma 176): membership check against the
            // CONFIGURED roster, not live sockets. A disconnected agent is a
            // pending voter, not an absent one — consensus must never fire
            // with voters:["Gamma"] because only Gamma reconnected.
            let configured = configured_agents(state);
            if configured.is_empty() {
                return ServerResponse::error(
                    "INVALID_VOTE",
                    "No agents configured in config.json — cannot vote",
                    true,
                    Some("Check config.json has an agents array."),
                );
            }
            if !configured.contains(&agent) {
                return ServerResponse::error(
                    "INVALID_VOTE",
                    &format!("Agent '{}' not in the configured roster", agent),
                    true,
                    Some("Check your agent name matches config.json agents."),
                );
            }

            // Check if round already resolved
            if has_consensus_reached(&events, round) {
                return ServerResponse::error(
                    "ROUND_STALE",
                    &format!("Round {} already has a consensus decision", round),
                    true,
                    Some("This round has already concluded. No further votes accepted."),
                );
            }

            // Round 140 (633 cleanup): typed state gate. The runtime derives
            // the TYPED session (AnySession) and matches — replacing the
            // string comparison. Votes outside ACTIVE are REJECTED before
            // recording (Option A — the round counter can't advance on any
            // action). Forming = pre-convergence (fresh session).
            // 594 activity-reopen: a vote in COMPLETE returns the session
            // to active via the typed arc (return_to_active), so the team's
            // continued discussion forms the next round.
            let session = current_session(state);
            match session {
                AnySession::Active(_) | AnySession::Forming(_) => {}
                AnySession::Complete(s) => {
                    // Activity-driven reopen: complete → active via the
                    // compile-time-gated typed transition.
                    let active: TypedSession<ActiveTag> = s.return_to_active();
                    if let Some(ev) = active.events.last().cloned() {
                        if let Ok(line) = serde_json::to_string(&ev) {
                            let state_path = state.whiteboard_dir.join("state.jsonl");
                            if let Ok(mut f) = fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(&state_path)
                            {
                                let _ = writeln!(f, "{}", line);
                            }
                        }
                    }
                    state.push_conductor(&format!("state:active"));
                }
                other => {
                    // Round 174-178 (Beta 237, Gamma 306): SESSION_NOT_ACTIVE
                    // is a NORMAL lifecycle rejection (agents vote during
                    // converged/verifying/awaiting_ack), not an error — it
                    // was logged per-rejection at dispatch (see the log
                    // skip), spamming errors.jsonl and contributing to the
                    // TUI lag. The agent sees the rejection in the tool
                    // response.
                    return ServerResponse::error(
                        "SESSION_NOT_ACTIVE",
                        &format!(
                            "Vote rejected: session is in state '{}' — current round not settled. Votes are only accepted while ACTIVE.",
                            other.current_state().name()
                        ),
                        true,
                        Some("Wait until the session returns to active before voting."),
                    );
                }
            }

            let event = ConsensusEvent::Vote {
                round,
                agent: agent.clone(),
                vote,
                reason,
                ts: now_ms(),
            };

            // Push under lock, flush outside lock
            state.events.push(event);

            if let Err(e) = state.events.flush() {
                state.log_team_error(
                    &e,
                    Some(&agent),
                    Some("vote_flush"),
                );
                return ServerResponse::error(
                    e.code(),
                    &e.to_string(),
                    e.recoverable(),
                    e.suggestion(),
                );
            }

            // Check consensus after vote
            // Round 110 fix (Alpha 115 Option A, Beta 130): votes outside
            // Round 110 fix (Gamma 176): consensus denominator = CONFIGURED
            // roster, not live sockets. A disconnected agent is a pending
            // voter — consensus must never fire with voters:["Gamma"] only.
            let active_agents = configured_agents(state);
            let events = state.events.all_events();
            let (outcome, side_effects) = check_consensus(&events, &active_agents, now_ms());

            // Gap 8 (D6): FINAL_CALL 5s dissent window. TS schedules a re-check
            // via setTimeout(5500). Rust has no timers in check_consensus (pure),
            // but the DISPATCH layer schedules a delayed re-check thread when a
            // FinalCall is issued (or pending).
            let final_call_issued = side_effects.iter().any(|e| matches!(
                e,
                SideEffect::AppendConsensusEvent(ConsensusEvent::FinalCall { .. })
            ));
            // Round 174-178 (Beta 237, Gamma 306): scope to the current
            // round's final_call — same infinite-loop fix as the recheck poll.
            let current_rnd = current_round(&events);
            let needs_recheck = final_call_issued
                || (matches!(outcome, ConsensusOutcome::NoChange)
                    && events.iter().any(|e| matches!(e, ConsensusEvent::FinalCall { round, .. } if *round == current_rnd)));
            if needs_recheck {
                let state_for_recheck = Arc::clone(state);
                let agents_for_recheck = active_agents.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(5500));
                    run_consensus_check(&state_for_recheck, &agents_for_recheck);
                });
            }

            // Execute side effects
            run_consensus_check(state, &active_agents);

            ServerResponse::ok()
        }

        ClientMessage::FinalCallAck { agent, ack, comment: _ } => {
            // Round 151 (conductor 674): explicit FINAL_CALL acknowledgment.
            // Round 155 (conductor 682/697): the ack op is only valid in the
            // AwaitingAck state — routed through the typed machine
            // (one-tool-one-usage). Record the ack event and re-run the
            // consensus check — which claims consensus only when ALL agents
            // acked ok (or voids on any needs_discussion ack).
            //
            // NAMED INVARIANT (Round 159, Beta 212/183, Gamma 268/276):
            // "After ANY reset (restart/void/disconnect), the machine must
            // re-assert awaiting_ack — never strand in active with a
            // pending final_call." The consensus.rs ack-wait branch emits
            // SetTeamState(awaiting_ack) whenever acks are pending, so the
            // recheck poll self-heals the state after external resets and
            // this gate stays open for the round's remaining acks.
            let session = current_session(state);
            if !matches!(session, AnySession::AwaitingAck(_)) {
                return ServerResponse::error(
                    "ACK_NOT_IN_PHASE",
                    &format!(
                        "FINAL_CALL ack rejected: session is in state '{}' — acks are only accepted while AWAITING_ACK.",
                        session.current_state().name()
                    ),
                    true,
                    Some("Wait until the FINAL_CALL is issued before acknowledging."),
                );
            }
            let events = state.events.all_events();
            let round = current_round(&events);
            let configured = configured_agents(state);
            if !configured.contains(&agent) {
                return ServerResponse::error(
                    "INVALID_VOTE",
                    &format!("Agent '{}' not in the configured roster", agent),
                    true,
                    Some("Check your agent name matches config.json agents."),
                );
            }
            let event = ConsensusEvent::FinalCallAck {
                round,
                agent: agent.clone(),
                ack: ack.clone(),
                ts: now_ms(),
            };
            state.events.push(event);
            if let Err(e) = state.events.flush() {
                state.log_team_error(&e, Some(&agent), Some("final_call_ack_flush"));
                return ServerResponse::error(e.code(), &e.to_string(), e.recoverable(), e.suggestion());
            }
            let active_agents = configured_agents(state);
            run_consensus_check(state, &active_agents);
            ServerResponse::ok()
        }

        ClientMessage::SummaryVerify {
            agent,
            action,
            comment,
        } => handle_summary_verify(state, agent, action, comment),

        ClientMessage::WhiteboardWrite {
            section,
            content,
            agent,
        } => handle_whiteboard_write(state, &section, &content, &agent),

        ClientMessage::TopicWrite {
            path,
            content,
            reply_to,
            agent,
        } => handle_topic_write(state, &path, &content, reply_to.as_deref(), &agent),

        ClientMessage::GetState => {
            ServerResponse {
                ok: true,
                code: None,
                message: Some(format!(
                    "uptime={}ms events={}",
                    state.uptime_ms(),
                    state.events.all_events().len(),
                )),
                recoverable: None,
                suggestion: None,
            }
        }
    }
}

/// Atomic write: tmp file + rename (FP-010 class). Mirrors TS writeFileAtomic.
/// Creates parent directories as needed.
fn atomic_write(target: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension(format!("tmp.{}", now_ms()));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, target)
}

/// Path traversal guard: target must be inside the whiteboard directory.
/// Uses component-normalized paths — Path::starts_with alone is vulnerable to
/// `..` components (Rust join does NOT normalize like Node path.join does).
fn is_inside(base: &Path, target: &Path) -> bool {
    normalize_path(target).starts_with(normalize_path(base))
}

/// Remove `.` and resolve `..` components lexically.
fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Phase 2.5: whiteboard_write — read-modify-write the whiteboard section.
/// Ports TS applySectionInsert (team-manager.ts:2042).
fn handle_whiteboard_write(
    state: &Arc<ServerState>,
    section: &str,
    content: &str,
    agent: &AgentName,
) -> ServerResponse {
    let whiteboard_path = state.whiteboard_dir.join("whiteboard.md");
    let existing = fs::read_to_string(&whiteboard_path).unwrap_or_default();
    let merged = apply_section_insert(&existing, section, content);
    if let Err(e) = atomic_write(&whiteboard_path, &merged) {
        state.log_team_error(&TeamError::Io(e), Some(agent), Some("whiteboard_write"));
        return ServerResponse::error(
            "IO_ERROR",
            "Cannot write whiteboard.md",
            false,
            None,
        );
    }
    ServerResponse::ok()
}

/// Port of TS applySectionInsert (team-manager.ts:2042):
/// merges content into the named section, preserving other sections.
fn apply_section_insert(current: &str, section: &str, content: &str) -> String {
    let markers: &[(&str, &str)] = &[
        ("status", "## Status"),
        ("topics", "## Topics"),
        ("open-questions", "## Open Questions"),
        ("decisions", "## Decisions"),
        ("contributions", "## Topics"),
        ("vote", "## Convergence Points"),
    ];
    let marker = markers.iter().find(|(s, _)| *s == section).map(|(_, m)| *m);
    let marker = match marker {
        Some(m) => m,
        None => return format!("{}\n\n{}", current, content),
    };

    // status section replaces the status line
    if section == "status" {
        let re = regex_replace_status(current, content);
        return re;
    }

    let start_idx = match current.find(marker) {
        Some(i) => i,
        None => return format!("{}\n\n{}", current, content),
    };
    let rest = &current[start_idx + marker.len()..];
    let next_section_idx = rest.find("\n## ").map(|i| start_idx + marker.len() + i);
    let insert_idx = next_section_idx.unwrap_or(current.len());

    format!(
        "{}\n{}\n{}",
        &current[..insert_idx],
        content,
        &current[insert_idx..]
    )
}

/// Status section replace: `## Status: X` becomes `## Status: {content}`.
fn regex_replace_status(current: &str, content: &str) -> String {
    if let Some(line_start) = current.find("## Status") {
        let line_end = match current[line_start..].find('\n') {
            Some(i) => line_start + i,
            None => current.len(),
        };
        let new_line = format!("## Status: {}", content);
        format!("{}{}{}", &current[..line_start], new_line, &current[line_end..])
    } else {
        format!("{}\n\n## Status: {}", current, content)
    }
}

/// The recognized directive prefixes in [[links]] — typed, not string-compared.
/// Round 175-178 (conductor 871, Beta 247, Alpha 229): consistent with the
/// session's typed discipline (AgentName, StateName newtypes — rounds
/// 050-051). A typo in a directive name is a compile error, not a silent
/// miss; the PREFIXES table is the single source of truth for the rule
/// (the dashboard parity test asserts agreement).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDirective {
    Vote,
    Propose,
    Verify,
    ApproveSpawn,
    RejectSpawn,
}

impl LinkDirective {
    /// Parse a link into a directive if it starts with a recognized prefix.
    pub fn parse(link: &str) -> Option<LinkDirective> {
        let upper = link.trim().to_uppercase();
        const PREFIXES: &[(&str, LinkDirective)] = &[
            ("VOTE:", LinkDirective::Vote),
            ("PROPOSE:", LinkDirective::Propose),
            ("VERIFY:", LinkDirective::Verify),
            ("APPROVE_SPAWN:", LinkDirective::ApproveSpawn),
            ("REJECT_SPAWN:", LinkDirective::RejectSpawn),
        ];
        PREFIXES
            .iter()
            .find_map(|(p, d)| upper.starts_with(p).then_some(*d))
    }
}

/// A topic-file reference — a PathBuf-wrapped newtype.
/// Round 175-178 (conductor 879, Alpha 232, Beta 249): the File subject
/// has clear intent as a file — a bare String is the wrong type. The
/// intent (a file in the session dir) lives in the TYPE; resolution is
/// native (Deref to &Path) and encapsulated (the candidate list lives in
/// the newtype, not the handler).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTarget(pub std::path::PathBuf);

impl std::ops::Deref for LinkTarget {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl LinkTarget {
    /// Resolve against the session dir; Some if any candidate exists inside
    /// it. Candidates: topics/<t>.md, topics/<t>, <t>.md, <t>.
    pub fn resolve(&self, whiteboard_dir: &std::path::Path) -> Option<std::path::PathBuf> {
        let s = self.0.to_string_lossy();
        let candidates: Vec<std::path::PathBuf> = if s.starts_with("topics/") {
            vec![whiteboard_dir.join(&self.0)]
        } else {
            vec![
                whiteboard_dir.join("topics").join(&self.0),
                whiteboard_dir.join("topics").join(format!("{}.md", s)),
                whiteboard_dir.join(&self.0),
                whiteboard_dir.join(format!("{}.md", s)),
            ]
        };
        candidates
            .into_iter()
            .find(|c| c.exists() && is_inside(whiteboard_dir, c))
    }
}

/// A wikilink extracted from topic content, classified at extraction time.
/// The directive-vs-file distinction is a TYPE, not a bool — the caller
/// cannot forget to check it (match is exhaustive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wikilink {
    /// An instruction link (VOTE:, PROPOSE:, etc.) — not a file reference.
    Directive(LinkDirective),
    /// A file reference to resolve against the session directory.
    File { target: LinkTarget },
}

/// Extract and classify every [[...]] wikilink in the content.
/// Round 175-178 (conductor 869, Alpha 227): a NAMED function — not ad-hoc
/// inline — for debug location, encapsulation, and reuse (any future link
/// consumer calls this; one source of truth for the extraction rule).
fn extract_wikilinks(content: &str) -> Vec<Wikilink> {
    let link_re = regex::Regex::new(r"\[\[([^\]]+)\]\]").unwrap();
    link_re
        .captures_iter(content)
        .filter_map(|caps| {
            let raw = caps[1].trim().to_string();
            if raw.is_empty() {
                return None;
            }
            match LinkDirective::parse(&raw) {
                Some(d) => Some(Wikilink::Directive(d)),
                None => Some(Wikilink::File {
                    target: LinkTarget(std::path::PathBuf::from(raw)),
                }),
            }
        })
        .collect()
}

/// Phase 2.5: topic_write — path guard + author injection + replyTo Links + atomic write.
/// Ports handleWriteOp topic branch (team-manager.ts:1985-2040).
fn handle_topic_write(
    state: &Arc<ServerState>,
    path: &str,
    content: &str,
    reply_to: Option<&str>,
    agent: &AgentName,
) -> ServerResponse {
    // Path traversal protection
    let target = state.whiteboard_dir.join(path);
    if !is_inside(&state.whiteboard_dir, &target) {
        return ServerResponse::error(
            "PATH_TRAVERSAL",
            "Path outside session directory",
            true,
            Some("Use a path under the session directory."),
        );
    }

    let mut content = content.to_string();

    // Author metadata injection (P0-6: anchor regex instead of includes)
    if !regex_has_author(&content) {
        let now = now_ms();
        content = format!(
            "**Author**: {}\n**Created**: {}\n\n{}",
            agent,
            iso_from_ms(now),
            content
        );
    }

    // replyTo Links generation (P0-7)
    if let Some(reply) = reply_to {
        if !reply.trim().is_empty() {
            // Strip any agent-written **Links**: section
            if let Some(idx) = content.rfind("\n**Links**:") {
                content.truncate(idx);
            }
            let link_target = if reply.starts_with("topics/") {
                reply.to_string()
            } else {
                format!("topics/{}", reply)
            };
            let target_path = state.whiteboard_dir.join(&link_target);
            if !target_path.exists() {
                return ServerResponse::error(
                    "REPLYTO_MISSING",
                    &format!("replyTo target \"{}\" does not exist.", link_target),
                    true,
                    Some("Provide a valid topic path that exists."),
                );
            }
            // Reject self-references
            if target.file_name() == target_path.file_name() {
                return ServerResponse::error(
                    "REPLYTO_SELF",
                    "replyTo cannot reference the same file. Root topics should omit replyTo.",
                    true,
                    None,
                );
            }
            content = format!("{}\n\n**Links**: [[{}]]", content.trim_end(), link_target);
        }
    }

    // Round 174-178 (conductor 832, Alpha 215, Beta 240, Gamma 311-313):
    // write-time wikilink validation. Every [[link]] in the content must
    // resolve to an existing file — the dangling-link class ("if written"
    // placeholders) previously passed through and failed only at dashboard
    // render time (the recurring normalizeRepliesTo stderr error). Error
    // immediately on the first unresolvable link so the agent fixes it
    // before the file exists. Directive links are skipped — instructions,
    // not file refs (the LinkDirective enum is the canonical rule; the
    // dashboard parity test asserts agreement).
    for link in extract_wikilinks(&content) {
        let Wikilink::File { target } = link else {
            // Directive — an instruction, not a file reference.
            continue;
        };
        // Round 175-178 (conductor 879): the resolution lives in the
        // LinkTarget newtype — the handler just calls it.
        if target.resolve(&state.whiteboard_dir).is_none() {
            return ServerResponse::error(
                "BROKEN_LINK",
                &format!(
                    "Link \"{}\" does not resolve to an existing file. Fix or remove it before writing.",
                    target.to_string_lossy()
                ),
                true,
                Some("Provide a link that resolves to an existing topic or session file."),
            );
        }
    }

    if let Err(e) = atomic_write(&target, &content) {
        state.log_team_error(&TeamError::Io(e), Some(agent), Some("topic_write"));
        return ServerResponse::error("IO_ERROR", "Cannot write topic file", false, None);
    }
    ServerResponse::ok()
}

/// Author-header check: content already starts with an Author header.
fn regex_has_author(content: &str) -> bool {
    let first_line = content.lines().next().unwrap_or("");
    first_line.starts_with("**Author**:")
}

/// Convert epoch ms to ISO-8601 UTC (TS-compatible `new Date().toISOString()`).
fn iso_from_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let nanos = (ms % 1000) * 1_000_000;
    let dt = match std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(secs, nanos as u32)) {
        Some(t) => t,
        None => return String::from("1970-01-01T00:00:00.000Z"),
    };
    let total_secs = dt.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // Simple UTC formatting without chrono dependency
    let mut days = total_secs / 86400;
    let mut y = 1970i64;
    loop {
        let days_in_year = if is_leap(y) { 366 } else { 365 };
        if days < days_in_year { break; }
        days -= days_in_year;
        y += 1;
    }
    let (month, day) = month_day(days, is_leap(y));
    let secs_in_day = total_secs % 86400;
    let (h, m, s) = (secs_in_day / 3600, (secs_in_day % 3600) / 60, secs_in_day % 60);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y, month, day, h, m, s, ms % 1000
    )
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn month_day(days_in_year: u64, leap: bool) -> (u32, u32) {
    let month_days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut d = days_in_year;
    for (i, m) in month_days.iter().enumerate() {
        if d < *m as u64 {
            return (i as u32 + 1, d as u32 + 1);
        }
        d -= *m as u64;
    }
    (12, 31)
}

/// Phase 2.5: summary_verify — round resolution + verification block append
/// + typed FSM transition (first consumer of Phase 2 type-state layer).
/// Mirrors TS handleSummaryVerify (team-manager.ts:1926) + FSM gating.
fn handle_summary_verify(
    state: &Arc<ServerState>,
    agent: AgentName,
    action: VerifyAction,
    comment: Option<String>,
) -> ServerResponse {
    // Round 113: typed-FSM imports removed with the premature-complete
    // append block; durable_state_push is the single state writer.

    // Resolve round from last consensus_reached event
    let events = state.events.all_events();
    let round = match events.iter().rev().find_map(|e| match e {
        ConsensusEvent::ConsensusReached { round, .. } => Some(*round),
        _ => None,
    }) {
        Some(r) => r,
        None => {
            return ServerResponse::error(
                "NO_CONSENSUS",
                "No consensus reached yet. Wait for consensus before verifying.",
                true,
                None,
            );
        }
    };

    let summary_file = format!("summary-{}.md", round);
    let summary_path = state.whiteboard_dir.join(&summary_file);

    // N1: verify summary file exists
    if !summary_path.exists() {
        return ServerResponse::error(
            "SUMMARY_MISSING",
            &format!(
                "Summary file {} does not exist. Alpha must write the summary first.",
                summary_file
            ),
            true,
            Some("Wait for the summary writer to produce the file."),
        );
    }

    // Append structured verification block (atomic append semantics)
    let comment_str = match &comment {
        Some(c) => format!("\n{}", c),
        None => String::new(),
    };
    let action_upper = match action {
        VerifyAction::Approved => "APPROVED",
        VerifyAction::RevisionNeeded => "REVISION_NEEDED",
    };
    let block = format!(
        "\n\n### Verification: {} — {}{}\n",
        agent, action_upper, comment_str
    );
    let existing = fs::read_to_string(&summary_path).unwrap_or_default();
    if let Err(e) = atomic_write(&summary_path, &format!("{}{}", existing, block)) {
        state.log_team_error(&TeamError::Io(e), Some(&agent), Some("summary_verify"));
        return ServerResponse::error("IO_ERROR", "Cannot write summary file", false, None);
    }

    // G5-G10 (Round 88 audit): structural parity — TS's handleSummaryVerify
    // delegates verdict analysis to checkVerificationComplete BEFORE any
    // transition. checkVerificationComplete parses ALL verdicts, applies
    // dedup/revision-cap/broadcasts, and performs the state change
    // (revision → active, all-approved → complete).
    // Round 94 fix (Alpha 108): serialize verdict analysis. TS runs
    // checkVerificationComplete on a single thread; Rust's thread-per-
    // connection model can interleave two summary_verify ops. The lock
    // restores TS's implicit serialization so a stale revision verdict
    // cannot overwrite `complete` (the round-91 desync: verifying→complete
    // then verifying→active from a later summary_verify).
    let _verification_guard = state
        .verification_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    check_verification_complete(state);
    drop(_verification_guard);

    // Round 113 (8th item): the typed-FSM append block was REMOVED here.
    // It fired verify_approved()/verify_revision_needed() on ANY single
    // verdict from Verifying — bypassing G10's quorum gate and appending
    // verifying→complete on the FIRST approval (the premature-complete
    // mechanism, confirmed live in state.jsonl ts=1785594198563). The
    // typed layer stays as pure validation (AnySession derive), with zero
    // writes; durable_state_push is the single state writer.
    ServerResponse::ok()
}

/// Read state_transition events from state.jsonl as ConsensusEvent list.
/// G5-G10 (Round 88 audit): port of TS checkVerificationComplete
/// (team-manager.ts:1273-1427). Called from handle_summary_verify AFTER the
/// block is appended. Parses verdicts, applies dedup, revision cap-3,
/// broadcasts, and completion detection — structural parity with TS's
/// handleSummaryVerify → checkVerificationComplete delegation.
fn check_verification_complete(state: &Arc<ServerState>) {
    // G5 guard: only in verifying state — typed match (633 cleanup).
    if !matches!(current_session(state), AnySession::Verifying(_)) {
        return;
    }

    // Resolve round from last consensus_reached
    let events = state.events.all_events();
    let last_consensus = events.iter().rev().find_map(|e| match e {
        ConsensusEvent::ConsensusReached { round, .. } => Some(*round),
        _ => None,
    });
    let round = match last_consensus {
        Some(r) => r,
        None => return,
    };
    let summary_file = format!("summary-{}.md", round);
    let summary_path = state.whiteboard_dir.join(&summary_file);

    // G5: 5-min timeout auto-recover (no summary file)
    if !summary_path.exists() {
        if let Some(cre) = events.iter().rev().find_map(|e| match e {
            ConsensusEvent::ConsensusReached { ts, .. } => Some(*ts),
            _ => None,
        }) {
            if now_ms().saturating_sub(cre) > 300_000 {
                // Round 113 (8th item): durable state push — file-first,
                // push-after. The timeout recovery must survive channel loss
                // (previously a raw push, lost on hiccup).
                durable_state_push(
                    state,
                    "active",
                    &format!(
                        "Active (verification timed out — no summary file {})",
                        summary_file
                    ),
                );
                state.append_inbox(
                    &initiator_name(state),
                    &format!(
                        "Verification timed out. The summary file {} was never written. Resuming discussion.",
                        summary_file
                    ),
                );
            }
        }
        return;
    }

    // Parse verdicts: ### Verification: {Agent} — APPROVED|REVISION_NEEDED
    let content = match fs::read_to_string(&summary_path) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut verdicts: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for line in content.lines() {
        if let Some(idx) = line.find("### Verification:") {
            let rest = &line[idx + "### Verification:".len()..];
            let parts: Vec<&str> = rest.split("—").collect();
            if parts.len() >= 2 {
                let agent = parts[0].trim().to_string();
                let verdict = parts[1].trim().to_string();
                verdicts.insert(agent, verdict);
            }
        }
    }

    let alpha = initiator_name(state);
    let revisions: Vec<String> = verdicts
        .iter()
        .filter(|(a, v)| *a != &alpha && v.to_uppercase().contains("REVISION"))
        .map(|(a, _)| a.clone())
        .collect();

    // G7-G8: revision count + cap at 3
    if !revisions.is_empty() {
        let rev_key = format!("revisionCount_{}", round);
        let rev_count = state
            .revision_counts
            .lock()
            .map(|mut m| {
                let c = m.entry(round).or_insert(0);
                *c += 1;
                *c
            })
            .unwrap_or(1);
        let _ = rev_key;

        if rev_count >= 3 {
            // G8: at-cap — waiting_for_user + dissent append + broadcast + notify
            let dissent_section: String = revisions
                .iter()
                .map(|a| format!("- **{}**: requested revision\n", a))
                .collect();
            if let Ok(mut f) = fs::OpenOptions::new().append(true).open(&summary_path) {
                let _ = writeln!(f, "\n### Unresolved Dissents\n{}", dissent_section);
            }
            // Round 113 (8th item): G8 at-cap — durable push to
            // waiting_for_user (valid arc fsm.rs:125). Previously a raw push
            // that diverged from the typed FSM's verifying→active emission;
            // the helper is now the single writer so file and push agree.
            durable_state_push(
                state,
                "waiting_for_user",
                &format!(
                    "Round {} revised {} times — waiting for human conductor",
                    round, rev_count
                ),
            );
            state.broadcast_inbox(&format!(
                "Round {} revised {} times. Waiting for human conductor to resolve the deadlock.",
                round, rev_count
            ));
            return;
        }

        // G9: below-cap — durable push to active + writeInbox(Alpha) + broadcast
        let reasons = revisions.join(", ");
        durable_state_push(
            state,
            "active",
            &format!("Revisions requested (round {}) - {}", round, reasons),
        );
        state.append_inbox(
            &alpha,
            &format!(
                "{} requested revisions to the summary (round {}). Update summary-{}.md with the requested changes.",
                reasons, round, round
            ),
        );
        state.broadcast_inbox(&format!(
            "{} agent(s) requested revisions to round {} summary. Alpha is revising.",
            revisions.len(),
            round
        ));
        return;
    }

    // G10: all non-Alpha approved → complete
    let approvals = verdicts
        .iter()
        .filter(|(a, v)| *a != &alpha && v.to_uppercase().contains("APPROVED"))
        .count();
    // Round 113 (8th item): G10 denominator = CONFIG roster minus initiator,
    // NOT notify_channels (live sockets). The volatile-set class (Fix 1)
    // recurs here — with 2 sockets connected, needed=1 lets the FIRST
    // approval complete prematurely. Config roster is stable.
    let roster = configured_agents(state);
    let needed = roster.len().saturating_sub(1);
    if approvals >= needed && needed > 0 {
        // Durable push: file-first, push-after (single writer).
        durable_state_push(
            state,
            "complete",
            &format!("Complete (round {})", round),
        );
        state.broadcast_inbox(&format!(
            "All agents have verified the summary (round {}). Discussion complete!",
            round
        ));
    }
}

/// Resolve the initiator (config.json agents[0]) — TS spec.
fn initiator_name(state: &ServerState) -> String {
    if let Ok(cfg) = fs::read_to_string(state.whiteboard_dir.join("config.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cfg) {
            if let Some(name) = v
                .get("agents")
                .and_then(|a| a.as_array())
                .and_then(|arr| arr.first())
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
            {
                return name.to_string();
            }
        }
    }
    "Alpha".to_string()
}

/// Round 110 fix (Gamma 176): consensus agent roster comes from config.json,
/// NOT live socket subscriptions. TS uses session.agents (always the full
/// roster); Rust used lock_agents() (volatile — agents removed on disconnect
/// at handle_disconnect). This caused round-104's voters:["Gamma"] consensus
/// when only Gamma had reconnected after a stop/resume.
///
/// Sockets gate DELIVERY (notify_channels); config gates VOTING.
fn configured_agents(state: &ServerState) -> std::collections::HashSet<AgentName> {
    let mut set = std::collections::HashSet::new();
    if let Ok(cfg) = fs::read_to_string(state.whiteboard_dir.join("config.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cfg) {
            if let Some(arr) = v.get("agents").and_then(|a| a.as_array()) {
                for a in arr {
                    if let Some(name) = a.get("name").and_then(|n| n.as_str()) {
                        set.insert(AgentName::from(name));
                    }
                }
            }
        }
    }
    set
}

/// Round 112/113 fix (8th item, Beta 142/145/146, Alpha 128, Gamma 187):
/// durable state push for the verification lifecycle (G5/G8/G9/G10).
/// Mirrors the SetTeamState side effect: derive prev from state.jsonl →
/// validate the arc → append the StateTransition FIRST (durable store —
/// the file is authoritative and survives channel loss; TS resyncs from
/// it) → THEN push state:{to} + status:{msg} over the conductor channel
/// (unconditional — TS must receive the state even if the file write
/// failed). Same-state (self-loop) is skipped. This is the SINGLE state
/// writer for the verification lifecycle; the typed-FSM append in
/// handle_summary_verify is removed (premature-complete mechanism).
/// Read state_transition events from state.jsonl as ConsensusEvent list.
/// Round 140 (633 cleanup): restored — needed to build AnySession from the
/// durable state file (the typed consolidation replaces string derivation).
fn read_state_transitions(path: &std::path::Path) -> Vec<ConsensusEvent> {
    let mut out = Vec::new();
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return out,
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<ConsensusEvent>(line) {
            if matches!(ev, ConsensusEvent::StateTransition { .. }) {
                out.push(ev);
            }
        }
    }
    out
}

/// Round 140 (633 cleanup): derive the TYPED session from state.jsonl.
/// Replaces `derive_current_state_from_state_jsonl` + string comparison at
/// state-decision sites — the typed machine (AnySession) is the runtime.
fn current_session(state: &ServerState) -> AnySession {
    AnySession::from_events(read_state_transitions(
        &state.whiteboard_dir.join("state.jsonl"),
    ))
}

fn durable_state_push(state: &ServerState, to: &str, status_msg: &str) {
    let state_path = state.whiteboard_dir.join("state.jsonl");
    // Round 140 (633 cleanup): typed arc validation via the machine —
    // validate_op (AnySession) replaces the string from_name + is_valid
    // transition pair. The durable append stays identical.
    let session = current_session(state);
    let to_state = SessionState::from_name(to);
    let prev = session.current_state();
    // Arc validation: skip + log if illegal (defense in depth).
    if prev != to_state {
        if session.validate_op(to_state).is_err() {
            let msg = format!(
                "durable_state_push: illegal transition {} -> {}",
                prev.name(),
                to
            );
            state.log_team_error(
                &TeamError::Internal(msg.clone()),
                None,
                Some("durable_state_push"),
            );
            // Still push the notification so the conductor sees the intent;
            // the file remains authoritative and unchanged.
            state.push_conductor(&format!("state:{}", to));
            state.push_conductor(&format!("status:{}", status_msg));
            return;
        }
        let ev = ConsensusEvent::StateTransition {
            from: pi_teammode_core::protocol::StateName(prev.name().to_string()),
            to: pi_teammode_core::protocol::StateName(to.to_string()),
            trigger: pi_teammode_core::protocol::Trigger::unknown(),
            actor: pi_teammode_core::protocol::ActorName::system(),
            ts: now_ms(),
        };
        if let Ok(line) = serde_json::to_string(&ev) {
            if let Ok(mut f) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&state_path)
            {
                let _ = writeln!(f, "{}", line);
            }
        }
    }
    // Push AFTER the append — the file is authoritative before the
    // notification goes out (Beta 139 pattern). Unconditional.
    state.push_conductor(&format!("state:{}", to));
    state.push_conductor(&format!("status:{}", status_msg));
}

/// Shadow mode: connect to a running TS session socket and observe all messages.
/// Rust processes every message through its consensus engine and writes
/// shadow output for post-session comparison with TS results.
/// Shadow mode: watch consensus.jsonl for changes, process through consensus engine.
/// Works by polling the file — no socket protocol dependency.
/// Shadow-mode FSM watcher: memoized incremental reader for state.jsonl.
/// Tracks byte offset to avoid re-parsing the whole file each poll (O(n) total).
/// Cross-validates each recorded transition against the FSM table.
struct FsmShadowWatcher {
    path: PathBuf,
    last_offset: u64,
    current_state: SessionState,
    initialized: bool,
}

impl FsmShadowWatcher {
    fn new(path: PathBuf) -> Self {
        FsmShadowWatcher {
            path,
            last_offset: 0,
            current_state: SessionState::Forming,
            initialized: false,
        }
    }

    /// Poll for new state_transition lines. Returns true if state changed.
    fn poll(&mut self) -> bool {
        let size = match fs::metadata(&self.path) {
            Ok(m) => m.len(),
            Err(_) => return false,
        };

        if !self.initialized {
            // First read: validate the full recorded history against the FSM
            // table and derive the current state. Reports pre-existing
            // mismatches that happened before shadow mode started watching.
            self.initialized = true;
            self.current_state = self.scan_transitions(0, false);
            self.last_offset = size;
            eprintln!(
                "teammode: shadow — FSM initial state: {:?}",
                self.current_state
            );
            return false;
        }

        // Self-healing: if the file was truncated/recreated (smaller than
        // our tracked offset), reset and re-scan from the start. Without this,
        // a recreated state.jsonl would silently stop being monitored forever.
        if size < self.last_offset {
            eprintln!(
                "teammode: shadow — state.jsonl shrunk (was {}, now {}); re-scanning from start",
                self.last_offset, size
            );
            // Recreated file = fresh session — reset state and re-scan
            self.last_offset = 0;
            self.current_state = SessionState::Forming;
            self.current_state = self.scan_transitions(0, true);
            self.last_offset = size;
            return true;
        }

        if size <= self.last_offset {
            return false;
        }

        let old_offset = self.last_offset;
        self.last_offset = size;
        let new_state = self.scan_transitions(old_offset, true);
        if new_state != self.current_state {
            self.current_state = new_state;
            true
        } else {
            false
        }
    }

    /// Read state_transition lines from `from_offset`, cross-validate each
    /// against the FSM table, and return the derived current state.
    /// `report_changes` controls whether valid transitions are logged.
    fn scan_transitions(&mut self, from_offset: u64, report_changes: bool) -> SessionState {
        let file = match fs::File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return self.current_state,
        };

        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(from_offset)).is_err() {
            return self.current_state;
        }

        let mut derived = self.current_state;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            // Parse raw JSON — TS-compatible (state.jsonl format)
            let val: serde_json::Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if val.get("type").and_then(|v| v.as_str()) != Some("state_transition") {
                continue;
            }
            let from = val
                .get("from")
                .and_then(|v| v.as_str())
                .map(SessionState::from_name)
                .unwrap_or(SessionState::Forming);
            let to = val
                .get("to")
                .and_then(|v| v.as_str())
                .map(SessionState::from_name)
                .unwrap_or(SessionState::Forming);

            // Cross-validation: TS-recorded transition must be legal per FSM table
            if !is_valid_transition(from, to) {
                eprintln!(
                    "teammode: shadow — FSM MISMATCH: TS recorded {:?} → {:?} which is NOT a valid transition",
                    from, to
                );
            } else if report_changes && to != derived {
                eprintln!("teammode: shadow — FSM: {:?} → {:?}", derived, to);
            }
            derived = to;
        }
        derived
    }
}

fn run_shadow(args: Args) -> Result<()> {
    let consensus_path = args
        .consensus_path
        .as_ref()
        .expect("consensus_path required in shadow mode");
    let output_dir = args.whiteboard_dir.as_ref().expect("whiteboard_dir required in shadow mode");

    eprintln!(
        "teammode: shadow — watching {}",
        consensus_path.display()
    );

    fs::create_dir_all(output_dir).context("Failed to create shadow output directory")?;

    let shadow_path = output_dir.join("shadow-consensus.jsonl");
    let mut agents: HashSet<AgentName> = HashSet::new();
    let mut last_size = 0u64;
    let mut last_event_count = 0usize;
    let mut poll_count = 0u64;

    // Phase 2: FSM shadow cross-validation watcher
    let state_path = args
        .state_jsonl
        .as_ref()
        .expect("state_jsonl required in shadow mode");
    let mut fsm_watcher = FsmShadowWatcher::new(state_path.clone());

    loop {
        poll_count += 1;

        // Phase 2: FSM shadow — poll state.jsonl for transitions
        fsm_watcher.poll();

        // Check if consensus.jsonl exists and has grown
        let current_size = match fs::metadata(consensus_path) {
            Ok(m) => m.len(),
            Err(_) => {
                if poll_count == 1 {
                    eprintln!("teammode: shadow — waiting for consensus.jsonl to appear...");
                }
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };

        if current_size > last_size {
            // Read all events from disk
            let all_events = match EventStore::open(consensus_path) {
                Ok(store) => store.all_events(),
                Err(_) => {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };

            if all_events.is_empty() {
                last_size = current_size;
                thread::sleep(Duration::from_millis(500));
                continue;
            }

            // Process only NEW events since last poll
            let new_events = if last_event_count > 0 && last_event_count < all_events.len() {
                &all_events[last_event_count..]
            } else {
                &all_events[..]
            };
            last_event_count = all_events.len();

            // Extract agent names from new vote events
            for event in new_events {
                if let ConsensusEvent::Vote { agent, .. } = event {
                    agents.insert(agent.clone());
                }
            }

            // Write new events to shadow output (append only)
            let shadow_store = EventStore::open(&shadow_path)?;
            for event in new_events {
                shadow_store.push(event.clone());
            }
            shadow_store.flush()?;

            // Run consensus check on FULL event set (need all history)
            let (outcome, _effects) = check_consensus(&all_events, &agents, now_ms());

            match outcome {
                ConsensusOutcome::Converged { round } => {
                    eprintln!(
                        "teammode: shadow — CONSENSUS REACHED round {} ({} agents, {} events)",
                        round,
                        agents.len(),
                        all_events.len()
                    );
                    // Append consensus_reached to shadow output
                    let shadow_store = EventStore::open(&shadow_path)?;
                    shadow_store.push(ConsensusEvent::ConsensusReached {
                        round,
                        outcome: ConsensusOutcomeTag::Converged,
                        voters: agents.iter().cloned().collect(),
                        ts: now_ms(),
                    });
                    shadow_store.flush()?;
                }
                ConsensusOutcome::NeedsDiscussion { round } => {
                    eprintln!(
                        "teammode: shadow — NEEDS DISCUSSION round {} ({} agents, {} events)",
                        round,
                        agents.len(),
                        all_events.len()
                    );
                }
                _ => {
                    if poll_count % 10 == 0 {
                        eprintln!(
                            "teammode: shadow — watching ({} events, {} agents)",
                            all_events.len(),
                            agents.len()
                        );
                    }
                }
            }

            last_size = current_size;
        }

        thread::sleep(Duration::from_millis(500));
    }
}

/// CLI arguments for pi-teammode-core.
#[derive(Parser)]
#[command(name = "pi-teammode-core", about = "Rust consensus engine + socket server for pi-teammode")]
struct Args {
    /// Whiteboard directory (session storage) — required in server mode
    #[arg(long, required_unless_present = "shadow", value_name = "DIR")]
    whiteboard_dir: Option<PathBuf>,

    /// Unix socket path for agent connections — required in server mode
    #[arg(long, required_unless_present = "shadow", value_name = "PATH")]
    socket_path: Option<PathBuf>,

    /// Run in shadow mode (observe live session)
    #[arg(long)]
    shadow: bool,

    /// Consensus JSONL path — required in shadow mode
    #[arg(long, requires = "shadow", value_name = "JSONL")]
    consensus_path: Option<PathBuf>,

    /// State JSONL path (state_transition events) — required in shadow mode
    #[arg(long, requires = "shadow", value_name = "JSONL")]
    state_jsonl: Option<PathBuf>,

    /// Output directory for shadow results — required in shadow mode
    #[arg(long, requires = "shadow", value_name = "DIR")]
    output_dir: Option<PathBuf>,

    /// Server-mode only: session was RESUMED (not freshly created). TS
    /// (conductor 525) knows the context and passes it explicitly — Rust
    /// must not infer from state.jsonl (a derived `complete`/`stopped`
    /// would gate all votes until TS's racy reset lands). On boot with
    /// --resume, reset complete/stopped → active via durable_state_push,
    /// mirroring TS's restoreState rule (team-manager.ts:1667-1674).
    #[arg(long)]
    resume: bool,
}
