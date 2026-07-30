use std::collections::HashMap;
use std::collections::HashSet;
use std::cell::Cell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use pi_teammode_core::*;

/// Maximum message size in bytes (1MB). Prevents OOM DoS (A3 fix).
const MAX_MSG_SIZE: usize = 1_000_000;

/// Shared state accessible from all connection handler threads.
struct ServerState {
    events: EventStore,
    /// Maps agent name -> socket thread name (A1 fix: socket-to-agent identity binding).
    agents: Mutex<HashMap<String, String>>,
    started_at: u64,
    whiteboard_dir: PathBuf,
}

impl ServerState {
    fn new(events: EventStore, whiteboard_dir: PathBuf) -> Self {
        ServerState {
            events,
            agents: Mutex::new(HashMap::new()),
            started_at: now_ms(),
            whiteboard_dir,
        }
    }

    fn uptime_ms(&self) -> u64 {
        now_ms().saturating_sub(self.started_at)
    }

    fn lock_agents(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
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

fn main() -> Result<()> {
    let args = parse_args().context("Failed to parse CLI arguments")?;

    // Shadow mode: connect to running TS session, observe traffic
    if args.shadow {
        return run_shadow(args);
    }

    // Server mode: bind socket and handle connections
    let _ = fs::remove_file(&args.socket_path);

    // Load consensus events from disk
    let jsonl_path = args.whiteboard_dir.join("consensus.jsonl");
    let event_store =
        EventStore::open(&jsonl_path).context(format!("Cannot open {}", jsonl_path.display()))?;

    let state = Arc::new(ServerState::new(event_store, args.whiteboard_dir.clone()));

    // Bind Unix socket
    let listener = UnixListener::bind(&args.socket_path)
        .with_context(|| format!("Cannot bind {}", args.socket_path.display()))?;

    // Set socket permissions to 0o600 (owner-only access)
    fs::set_permissions(&args.socket_path, fs::Permissions::from_mode(0o600))
        .context("Cannot set socket permissions")?;

    eprintln!("teammode: listening on {}", args.socket_path.display());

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

    // Track subscription for cleanup on disconnect
    let subscribed_agent = Cell::new(None::<String>);

    // Drop guard — removes subscription on thread exit
    struct CleanupGuard<'a> {
        state: &'a Arc<ServerState>,
        agent: &'a Cell<Option<String>>,
    }
    impl Drop for CleanupGuard<'_> {
        fn drop(&mut self) {
            if let Some(agent) = self.agent.take() {
                self.state.lock_agents().remove(&agent);
            }
        }
    }
    let _guard = CleanupGuard {
        state: &state,
        agent: &subscribed_agent,
    };

    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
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
            process_message(line, &state, &subscribed_agent)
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
    subscribed_agent: &Cell<Option<String>>,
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

    let response = dispatch(msg, state, subscribed_agent);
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
    if !response.ok {
        if let (Some(code), Some(message)) = (&response.code, &response.message) {
            state.log_team_error(
                &TeamError::Internal(format!("{}: {}", code, message)),
                agent,
                Some("dispatch"),
            );
        }
    }

    let json = serde_json::to_string(response).unwrap_or_else(|_| {
        r#"{"ok":false,"code":"SERIALIZE_ERROR","message":"Cannot serialize response","recoverable":true}"#.to_string()
    });

    writeln!(writer, "{}", json).is_ok()
}

fn dispatch(
    msg: ClientMessage,
    state: &Arc<ServerState>,
    subscribed_agent: &Cell<Option<String>>,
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
            // A1 fix: socket-to-agent identity binding — map agent to thread name
            let thread_name = std::thread::current().name().unwrap_or("unknown").to_string();
            state.lock_agents().insert(agent.clone(), thread_name);
            subscribed_agent.set(Some(agent));
            ServerResponse::ok()
        }

        ClientMessage::Notify {
            agent: _,
            notify_type: _,
        } => {
            // Notify is a no-op for Phase 1 (push notifications are Phase 2).
            // Agent-side TS handles inbox polling independently.
            ServerResponse::ok()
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
                Some(registered) if registered != agent => {
                    // Socket subscribed as X, trying to vote as Y — identity spoofing
                    subscribed_agent.set(Some(registered.to_string()));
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

            // Validate agent membership before any operation
            let active = state.lock_agents().clone();
            if !active.contains_key(&agent) {
                return ServerResponse::error(
                    "INVALID_VOTE",
                    &format!("Agent '{}' not recognized in this session", agent),
                    true,
                    Some("Check your agent name matches the session. Agents must subscribe before voting."),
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
            let active_agents: std::collections::HashSet<String> = state.lock_agents().keys().cloned().collect();
            let events = state.events.all_events();
            let (_outcome, side_effects) = check_consensus(&events, &active_agents);

            // Execute side effects
            for effect in side_effects {
                match effect {
                    SideEffect::AppendConsensusEvent(consensus_event) => {
                        state.events.push(consensus_event);
                        let _ = state.events.flush();
                    }
                    _ => {
                        // Placeholder for future Phase 1.5/2 side effects
                        // (SetTeamState, WriteInbox, etc. are TS-side for now)
                    }
                }
            }

            ServerResponse::ok()
        }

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

        _ => ServerResponse::error(
            "UNKNOWN_OP",
            "Operation not yet implemented in Rust core. Falling back to TS handler.",
            true,
            None,
        ),
    }
}

/// Shadow mode: connect to a running TS session socket and observe all messages.
/// Rust processes every message through its consensus engine and writes
/// shadow output for post-session comparison with TS results.
/// Shadow mode: watch consensus.jsonl for changes, process through consensus engine.
/// Works by polling the file — no socket protocol dependency.
fn run_shadow(args: Args) -> Result<()> {
    let consensus_path = args
        .consensus_path
        .as_ref()
        .expect("consensus_path required in shadow mode");
    let output_dir = &args.whiteboard_dir;

    eprintln!(
        "teammode: shadow — watching {}",
        consensus_path.display()
    );

    fs::create_dir_all(output_dir).context("Failed to create shadow output directory")?;

    let shadow_path = output_dir.join("shadow-consensus.jsonl");
    let mut agents: HashSet<String> = HashSet::new();
    let mut last_size = 0u64;
    let mut last_event_count = 0usize;
    let mut poll_count = 0u64;

    loop {
        poll_count += 1;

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
            let (outcome, _effects) = check_consensus(&all_events, &agents);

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

fn parse_args() -> Result<Args> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        anyhow::bail!(
            "Usage: pi-teammode-core [--whiteboard-dir <DIR> --socket-path <PATH>]\n  or: pi-teammode-core --shadow --consensus-path <JSONL> --output-dir <DIR>"
        );
    }
    let mut whiteboard_dir = None;
    let mut socket_path = None;
    let mut consensus_path = None;
    let mut output_dir = None;
    let mut shadow = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--shadow" => {
                shadow = true;
            }
            "--whiteboard-dir" => {
                i += 1;
                whiteboard_dir = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing --whiteboard-dir value"))?
                        .clone(),
                );
            }
            "--socket-path" => {
                i += 1;
                socket_path = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing --socket-path value"))?
                        .clone(),
                );
            }
            "--consensus-path" => {
                i += 1;
                consensus_path = Some(
                    args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing --consensus-path value")
                    })?
                    .clone(),
                );
            }
            "--output-dir" => {
                i += 1;
                output_dir = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing --output-dir value"))?
                        .clone(),
                );
            }
            other => anyhow::bail!("Unknown argument: {}", other),
        }
        i += 1;
    }
    if shadow {
        Ok(Args {
            whiteboard_dir: output_dir
                .ok_or_else(|| anyhow::anyhow!("--output-dir required in shadow mode"))?
                .into(),
            socket_path: PathBuf::from(""),
            consensus_path: Some(
                consensus_path
                    .ok_or_else(|| anyhow::anyhow!("--consensus-path required in shadow mode"))?
                    .into(),
            ),
            shadow: true,
        })
    } else {
        Ok(Args {
            whiteboard_dir: whiteboard_dir
                .ok_or_else(|| anyhow::anyhow!("--whiteboard-dir is required"))?
                .into(),
            socket_path: socket_path
                .ok_or_else(|| anyhow::anyhow!("--socket-path is required"))?
                .into(),
            consensus_path: None,
            shadow: false,
        })
    }
}

struct Args {
    whiteboard_dir: PathBuf,
    socket_path: PathBuf,
    consensus_path: Option<PathBuf>,
    shadow: bool,
}
