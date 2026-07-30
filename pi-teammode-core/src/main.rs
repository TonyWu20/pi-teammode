use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use pi_teammode_core::*;

/// Shared state accessible from all connection handler threads.
struct ServerState {
    events: EventStore,
    agents: Mutex<HashSet<String>>,
    started_at: u64,
    whiteboard_dir: PathBuf,
}

impl ServerState {
    fn new(events: EventStore, whiteboard_dir: PathBuf) -> Self {
        ServerState {
            events,
            agents: Mutex::new(HashSet::new()),
            started_at: now_ms(),
            whiteboard_dir,
        }
    }

    fn uptime_ms(&self) -> u64 {
        now_ms().saturating_sub(self.started_at)
    }

    fn lock_agents(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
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
            *guard = HashSet::new();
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

    // Clean stale socket file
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

        let line = buf.trim();
        if line.is_empty() {
            continue;
        }

        // Process one message with panic containment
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
            state.lock_agents().insert(agent.clone());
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
            let events = state.events.all_events();
            let round = current_round(&events);

            // Validate agent membership before any operation
            let active = state.lock_agents().clone();
            if !active.contains(&agent) {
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
            let active_agents = state.lock_agents().clone();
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

fn parse_args() -> Result<Args> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        anyhow::bail!("Usage: pi-teammode-core --whiteboard-dir <DIR> --socket-path <PATH>");
    }
    let mut whiteboard_dir = None;
    let mut socket_path = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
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
            other => anyhow::bail!("Unknown argument: {}", other),
        }
        i += 1;
    }
    Ok(Args {
        whiteboard_dir: whiteboard_dir
            .ok_or_else(|| anyhow::anyhow!("--whiteboard-dir is required"))?
            .into(),
        socket_path: socket_path
            .ok_or_else(|| anyhow::anyhow!("--socket-path is required"))?
            .into(),
    })
}

struct Args {
    whiteboard_dir: PathBuf,
    socket_path: PathBuf,
}
