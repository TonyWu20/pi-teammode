use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;

use pi_teammode_core::error::ErrorCode;
use pi_teammode_core::machine::*;
use pi_teammode_core::persistence::{atomic_write, InboxWriter};
use pi_teammode_core::protocol::*;
use pi_teammode_core::*;

/// Maximum message size in bytes (1MB). Prevents OOM DoS (A3 fix).
const MAX_MSG_SIZE: usize = 1_000_000;

/// Shared socket-layer state.
///
/// The channel bridge (P0): the machine pushes into ONE socket-layer-owned
/// channel (`notify_rx`); the router thread fans out by agent/conductor.
/// Delivery failures are surfaced via a conductor status — never silent.
struct ServerState {
    /// The machine's push channel (the bridge).
    notify_tx: mpsc::Sender<ServerMessage>,
    /// Agent name -> notify forward channel (the subscribed agent's socket
    /// thread drains this and writes notifications to its socket).
    notify_channels: Mutex<HashMap<AgentName, mpsc::Sender<String>>>,
    /// The conductor channel (the TS extension subscribes as "conductor").
    conductor_channel: Mutex<Option<mpsc::Sender<String>>>,
    /// The machine's op channel (state-gated ops; reply senders return the
    /// response to the waiting socket thread).
    machine_tx: mpsc::Sender<MachineOp>,
    whiteboard_dir: PathBuf,
    started_at: Timestamp,
    /// A1 (guidance 426): the write handlers notify the other agents — the
    /// inbox message + the wake (the machine's own voice for write events).
    inbox_writer: crate::persistence::InboxWriter,
}

impl ServerState {
    /// Create the state + the bridge channel. The RECEIVER is returned
    /// separately — it is owned by the router thread, never shared.
    fn new(
        whiteboard_dir: PathBuf,
        machine_tx: mpsc::Sender<MachineOp>,
    ) -> (Self, mpsc::Receiver<ServerMessage>) {
        let (notify_tx, notify_rx) = mpsc::channel::<ServerMessage>();
        (
            ServerState {
                notify_tx,
                notify_channels: Mutex::new(HashMap::new()),
                conductor_channel: Mutex::new(None),
                machine_tx,
                whiteboard_dir: whiteboard_dir.clone(),
                started_at: now_ms(),
                inbox_writer: crate::persistence::InboxWriter::new(whiteboard_dir.join("inboxes")),
            },
            notify_rx,
        )
    }

    fn uptime_ms(&self) -> u64 {
        match now_ms().0.checked_sub(self.started_at.0) {
            Some(ms) => ms,
            None => {
                // A clock regression — visible, never silent.
                tracing::warn!(
                    target = "teammode",
                    "clock moved backward; uptime clamped to 0"
                );
                0
            }
        }
    }

    /// Push a message to the conductor's channel.
    fn push_conductor(&self, message: &str) {
        let tx = match self.conductor_channel.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Some(tx) = tx {
            if let Err(e) = tx.send(message.to_string()) {
                tracing::error!(target = "teammode", error = %e, "conductor push failed");
            }
        }
    }

    /// Forward a notification to the target agent's subscribed socket.
    fn forward_notify(&self, target: &AgentName, payload: String) -> Result<(), AgentName> {
        let tx = match self.notify_channels.lock() {
            Ok(m) => m.get(target).cloned(),
            Err(poisoned) => poisoned.into_inner().get(target).cloned(),
        };
        match tx {
            Some(tx) => tx.send(payload).map_err(|_| target.clone()),
            None => Err(target.clone()),
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let whiteboard_dir = args
        .whiteboard_dir
        .ok_or_else(|| anyhow::anyhow!("whiteboard_dir required in server mode"))?;
    let socket_path = args
        .socket_path
        .ok_or_else(|| anyhow::anyhow!("socket_path required in server mode"))?;

    // The tracing audit (138 Option B): the machine's audit projection.
    // .lossy(true) is MANDATORY — default backpressure would block the
    // machine. The subscriber guard is held for the process lifetime.
    let appender = tracing_appender::rolling::never(&whiteboard_dir, "audit.jsonl");
    let (non_blocking, _guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .lossy(true)
        .finish(appender);
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(non_blocking)
        .with_target(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    if let Err(e) = tracing::subscriber::set_global_default(subscriber) {
        return Err(anyhow::anyhow!(
            "failed to install the tracing subscriber: {e}"
        ));
    }

    // The mark: the machine's only durable boot-read (one state-name branch).
    let mark_path = whiteboard_dir.join("mark.jsonl");
    let mark = read_mark(&mark_path)?;

    // The socket layer FIRST (the channel bridge is socket-layer-owned; the
    // machine ctx takes a clone of its push channel).
    let (machine_tx, machine_rx) = mpsc::channel::<MachineOp>();
    let (server, notify_rx) = ServerState::new(whiteboard_dir.clone(), machine_tx);
    let state = Arc::new(server);
    let router_state = Arc::clone(&state);
    thread::Builder::new()
        .name("notify-router".into())
        .spawn(move || router_loop(router_state, notify_rx))
        .context("Failed to spawn the notify router thread")?;

    // The machine thread.
    let agents = load_agents(&whiteboard_dir)?;
    let initiator = agents.first().cloned();
    let agents_set: std::collections::HashSet<AgentName> = agents.into_iter().collect();
    let recorder = Arc::new(StateRecorder::new(
        Arc::new(mark_path.clone()),
        mark.round.into(),
    ));
    let ctx = MachineCtx {
        agents: agents_set,
        initiator,
        working_set: WorkingSet::new(mark.round),
        recorder,
        notify_tx: state.notify_tx.clone(),
        inbox_writer: InboxWriter::new(whiteboard_dir.join("inboxes")),
        whiteboard_dir: Arc::new(whiteboard_dir.clone()),
        mark_path: Arc::new(mark_path),
        last_seal_ts: now_ms(),
        last_guidance_ts: Timestamp(0),
    };
    thread::spawn(move || run_machine(mark, machine_rx, ctx));

    // The socket layer. The stale-socket removal is a real Result check —
    // a swallowed remove failure (criterion 5) would surface only as the
    // confusing bind failure behind it (guidance 266: the code=2 class).
    if let Err(e) = fs::remove_file(&socket_path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(target = "teammode", error = %e, path = %socket_path.display(), "stale socket removal failed");
        }
    }
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("Cannot bind {}", socket_path.display()))?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
        .context("Cannot set socket permissions")?;

    // Connection counter for thread naming.
    let next_id = AtomicU64::new(1);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state = Arc::clone(&state);
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                thread::Builder::new()
                    .name(format!("pi-client-{}", id))
                    .spawn(move || handle_client(stream, state))
                    .context("Failed to spawn client thread")?;
            }
            Err(e) => {
                tracing::error!(target = "teammode", error = %e, "socket accept error");
            }
        }
    }
    Ok(())
}

fn handle_client(stream: UnixStream, state: Arc<ServerState>) {
    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(e) => {
            tracing::error!(target = "teammode", error = %e, "failed to clone the socket stream");
            return;
        }
    };
    let mut writer = stream;

    // The 100ms notify-drain poll (socket mechanics, not a protocol timeout).
    if let Ok(clone) = writer.try_clone() {
        let _ = clone.set_read_timeout(Some(Duration::from_millis(100)));
    }

    let (notify_tx, notify_rx) = mpsc::channel::<String>();
    let subscribed_agent = std::cell::Cell::new(None::<AgentName>);

    struct CleanupGuard<'a> {
        state: &'a Arc<ServerState>,
        agent: &'a std::cell::Cell<Option<AgentName>>,
    }
    impl Drop for CleanupGuard<'_> {
        fn drop(&mut self) {
            if let Some(agent) = self.agent.take() {
                if let Ok(mut map) = self.state.notify_channels.lock() {
                    map.remove(&agent);
                }
            }
        }
    }
    let _guard = CleanupGuard {
        state: &state,
        agent: &subscribed_agent,
    };

    let mut buf = String::new();
    loop {
        // Drain pending notifications to this agent's socket.
        while let Ok(payload) = notify_rx.try_recv() {
            if writeln!(writer, "{}", payload).is_err() {
                return;
            }
        }

        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }

        if buf.len() > MAX_MSG_SIZE {
            let response = ServerResponse::error(
                ErrorCode::PayloadTooLarge,
                "Line exceeds max size",
                true,
                None,
            );
            // A failed response write means the client is gone — end the
            // handler (never a silent loss; the cleanup guard unregisters).
            if writeln!(&mut writer, "{}", serialize(&response)).is_err() {
                return;
            }
            buf.clear();
            continue;
        }

        let line = buf.trim();
        if line.is_empty() {
            continue;
        }

        let response = process_message(line, &state, &subscribed_agent, &notify_tx);
        if let Some(response) = response {
            if writeln!(&mut writer, "{}", serialize(&response)).is_err() {
                return;
            }
        }
    }
}

/// Serialize a response. The response struct is total (String/bool fields) —
/// the Err arm is unreachable in practice but must not panic.
fn serialize(response: &ServerResponse) -> String {
    match serde_json::to_string(response) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(target = "teammode", error = %e, "response serialization failed");
            format!(
                r#"{{"ok":false,"code":"{}","recoverable":true}}"#,
                ErrorCode::SerializeError.wire()
            )
        }
    }
}

/// Dispatch one wire line. Non-gated ops are handled directly by the socket
/// layer; state-gated ops (Vote / FinalCallAck / SummaryVerify / UserResponded
/// / Reopen / HumanGuidance) are forwarded to the machine channel with a
/// reply sender.
fn process_message(
    line: &str,
    state: &Arc<ServerState>,
    subscribed_agent: &std::cell::Cell<Option<AgentName>>,
    notify_tx: &mpsc::Sender<String>,
) -> Option<ServerResponse> {
    if line.len() > MAX_MSG_SIZE {
        return Some(ServerResponse::error(
            ErrorCode::PayloadTooLarge,
            &format!(
                "Message too large: {} bytes (max {})",
                line.len(),
                MAX_MSG_SIZE
            ),
            true,
            Some("Reduce your message size."),
        ));
    }

    let msg = match serde_json::from_str::<ClientMessage>(line) {
        Ok(m) => m,
        Err(e) => {
            return Some(ServerResponse::error(
                ErrorCode::ParseError,
                &format!("{}", e),
                true,
                Some("Check JSON format with 'op' field"),
            ));
        }
    };

    match msg {
        ClientMessage::Subscribe { agent } => {
            let trimmed = agent.trim();
            if trimmed.is_empty() || trimmed.len() > 64 {
                return Some(ServerResponse::error(
                    ErrorCode::InvalidAgent,
                    &format!("Invalid agent name: '{}' (must be 1-64 chars)", agent),
                    true,
                    Some("Use a non-empty agent name."),
                ));
            }
            if agent.0 == "conductor" {
                if let Ok(mut slot) = state.conductor_channel.lock() {
                    *slot = Some(notify_tx.clone());
                }
                return Some(ServerResponse::ok());
            }
            if let Ok(mut map) = state.notify_channels.lock() {
                map.insert(agent.clone(), notify_tx.clone());
            }
            subscribed_agent.set(Some(agent));
            Some(ServerResponse::ok())
        }
        ClientMessage::Notify {
            agent: target,
            notify_type,
        } => {
            let payload = format!(
                r#"{{"op":"notify","type":"{}"}}"#,
                notify_type.as_deref().unwrap_or("inbox")
            );
            match state.forward_notify(&target, payload) {
                Ok(()) => Some(ServerResponse::ok()),
                Err(_) => {
                    // The target has no subscribed socket — the inbox poll
                    // fallback delivers. Visible, not silent.
                    state.push_conductor(&format!("status:notify target {} not connected", target));
                    Some(ServerResponse::error(
                        ErrorCode::NotifyTargetOffline,
                        "Target agent has no connected socket; the inbox poll will deliver.",
                        true,
                        None,
                    ))
                }
            }
        }
        ClientMessage::Vote {
            agent,
            vote,
            reason,
        } => {
            // Identity gate: the socket's subscribed identity must match.
            let registered = subscribed_agent.take();
            let mismatch = match &registered {
                None => true,
                Some(r) => agent.0 != r.0,
            };
            if registered.is_none() {
                return Some(ServerResponse::error(
                    ErrorCode::InvalidVote,
                    &format!("Agent '{}' has not subscribed to this session", agent),
                    true,
                    Some("Subscribe to the session before voting."),
                ));
            }
            if mismatch {
                subscribed_agent.set(registered);
                return Some(ServerResponse::error(
                    ErrorCode::IdentityMismatch,
                    &format!("Vote agent '{}' does not match subscribed identity", agent),
                    true,
                    Some("Use your own agent name for voting."),
                ));
            }
            subscribed_agent.set(registered);
            if agent.trim().is_empty() || agent.len() > 64 {
                return Some(ServerResponse::error(
                    ErrorCode::InvalidAgent,
                    &format!("Invalid agent name: '{}'", agent),
                    true,
                    Some("Use a valid non-empty agent name."),
                ));
            }
            forward_to_machine(state, |reply| MachineOp::Vote {
                agent,
                vote,
                reason,
                reply,
            })
        }
        ClientMessage::FinalCallAck {
            agent,
            ack,
            comment,
        } => forward_to_machine(state, |reply| MachineOp::FinalCallAck {
            agent,
            ack,
            comment,
            reply,
        }),
        ClientMessage::SummaryVerify {
            agent,
            action,
            comment,
        } => forward_to_machine(state, |reply| MachineOp::SummaryVerify {
            agent,
            action,
            comment,
            reply,
        }),
        ClientMessage::UserResponded => {
            forward_to_machine(state, |reply| MachineOp::UserResponded { reply })
        }
        ClientMessage::Reopen => forward_to_machine(state, |reply| MachineOp::Reopen { reply }),
        ClientMessage::HumanGuidance => {
            forward_to_machine(state, |reply| MachineOp::HumanGuidance { reply })
        }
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
            // Liveness probe + the typed handshake: the payload carries
            // PROTOCOL_VERSION — the extension requires ok && an exact
            // version match before declaring the binary primary (a stale
            // pre-handshake binary lacks the field and is rejected).
            Some(ServerResponse {
                ok: true,
                code: None,
                message: Some(format!("uptime={}ms", state.uptime_ms())),
                recoverable: None,
                suggestion: None,
                protocol_version: Some(pi_teammode_core::protocol::PROTOCOL_VERSION),
            })
        }
    }
}

/// The router thread: drains the bridge channel and fans out by
/// agent/conductor. Delivery failures surface via a conductor status.
fn router_loop(state: Arc<ServerState>, rx: mpsc::Receiver<ServerMessage>) {
    while let Ok(msg) = rx.recv() {
        match msg {
            ServerMessage::ToAgent { agent, payload } => {
                if state.forward_notify(&agent, payload).is_err() {
                    // The target has no subscribed socket — the inbox
                    // poll fallback delivers. Visible, not silent.
                    state.push_conductor(&format!("status:notify target {} not connected", agent));
                }
            }
            ServerMessage::ToConductor { payload } => {
                state.push_conductor(&payload);
            }
        }
    }
}

/// Forward a state-gated op to the machine channel with a reply sender.
fn forward_to_machine(
    state: &Arc<ServerState>,
    build: impl FnOnce(mpsc::Sender<ServerResponse>) -> MachineOp,
) -> Option<ServerResponse> {
    let (reply_tx, reply_rx) = mpsc::channel();
    if state.machine_tx.send(build(reply_tx)).is_err() {
        return Some(ServerResponse::error(
            ErrorCode::Internal,
            "The machine is not running.",
            false,
            None,
        ));
    }
    reply_rx.recv().ok()
}

/// A1 (guidance 426): a whiteboard/topic write is a TEAM event — notify the
/// other subscribed agents (the inbox message + the wake). The writer is
/// skipped. Failures surface — never silent.
fn notify_whiteboard_update(state: &Arc<ServerState>, agent: &AgentName, label: &str) {
    let message = format!("Whiteboard updated by {}: {}", agent.0, label);
    let targets: Vec<AgentName> = match state.notify_channels.lock() {
        Ok(m) => m.keys().cloned().collect(),
        Err(poisoned) => poisoned.into_inner().keys().cloned().collect(),
    };
    for target in targets {
        if target == *agent {
            continue;
        }
        if let Err(e) = state.inbox_writer.append(&target, &message) {
            tracing::error!(target = "teammode", error = %e, "whiteboard-update inbox write failed");
            state.push_conductor(&format!(
                "status:whiteboard-update inbox write failed for {}",
                target.0
            ));
            continue;
        }
        let payload = r#"{"op":"notify","type":"inbox"}"#.to_string();
        if let Err(e) = state.notify_tx.send(ServerMessage::ToAgent {
            agent: target,
            payload,
        }) {
            tracing::error!(target = "teammode", error = %e, "whiteboard-update wake send failed");
        }
    }
}

/// Whiteboard write — read-modify-write the named section (direct, non-gated).
fn handle_whiteboard_write(
    state: &Arc<ServerState>,
    section: &str,
    content: &str,
    agent: &AgentName,
) -> Option<ServerResponse> {
    // A2 (guidance 443): the empty write is a silent backdoor — it satisfied
    // the nudge, was accepted (the extension guard checks the merged
    // content, which never fails for the section merge), and changed
    // nothing. The machine is the rustActive write path — reject it visibly.
    if content.trim().is_empty() {
        return Some(ServerResponse::error(
            ErrorCode::ParseError,
            "content is required and must be a non-empty string",
            false,
            None,
        ));
    }
    let whiteboard_path = state.whiteboard_dir.join("whiteboard.md");
    let existing = match fs::read_to_string(&whiteboard_path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(), // first write
        Err(e) => {
            return Some(ServerResponse::error(
                ErrorCode::IoError,
                &e.to_string(),
                false,
                None,
            ))
        }
    };
    let merged = apply_section_insert(&existing, section, content);
    if let Err(e) = atomic_write(&whiteboard_path, &merged) {
        return Some(ServerResponse::error(
            ErrorCode::IoError,
            &e.to_string(),
            false,
            None,
        ));
    }
    // A1 (guidance 426): the write is a team event — the machine says so.
    notify_whiteboard_update(state, agent, section);
    Some(ServerResponse::ok())
}

/// Port of TS applySectionInsert (team-manager.ts:2042).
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

    if section == "status" {
        return regex_replace_status(current, content);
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

fn regex_replace_status(current: &str, content: &str) -> String {
    if let Some(line_start) = current.find("## Status") {
        let line_end = match current[line_start..].find('\n') {
            Some(i) => line_start + i,
            None => current.len(),
        };
        let new_line = format!("## Status: {}", content);
        format!(
            "{}{}{}",
            &current[..line_start],
            new_line,
            &current[line_end..]
        )
    } else {
        format!("{}\n\n## Status: {}", current, content)
    }
}

/// Topic write — path guard + author injection + replyTo Links + atomic write
/// (direct, non-gated; wikilink validation via links.rs).
fn handle_topic_write(
    state: &Arc<ServerState>,
    path: &str,
    content: &str,
    reply_to: Option<&str>,
    agent: &AgentName,
) -> Option<ServerResponse> {
    // A2 (guidance 443): the empty topic write is meaningless — reject it
    // visibly (the same backdoor class as the empty whiteboard write).
    if content.trim().is_empty() {
        return Some(ServerResponse::error(
            ErrorCode::ParseError,
            "content is required and must be a non-empty string",
            false,
            None,
        ));
    }
    let target = state.whiteboard_dir.join(path);
    // The lib-owned traversal guard (the duplication class is dead).
    if !pi_teammode_core::links::is_inside(&state.whiteboard_dir, &target) {
        return Some(ServerResponse::error(
            ErrorCode::PathTraversal,
            "Path outside session directory",
            true,
            Some("Use a path under the session directory."),
        ));
    }

    let mut content = content.to_string();

    // Author metadata injection.
    if !content
        .lines()
        .next()
        .unwrap_or("")
        .starts_with("**Author**:")
    {
        let now = now_ms();
        content = format!(
            "**Author**: {}\n**Created**: {}\n\n{}",
            agent,
            iso_from_ms(now.0),
            content
        );
    }

    // 2a (the PRIMARY gate): the machine owns the Links metadata — strip a
    // hand-written `**Links**:` section ALWAYS (code-span aware). An
    // agent-authored Links line dies here — the root-topic false reply
    // edge (the 013/018 class) can never reach the disk. The replyTo
    // branch below regenerates the section when given; a root topic ends
    // with no Links line.
    content = pi_teammode_core::links::strip_handwritten_links_section(&content);

    // replyTo Links generation.
    if let Some(reply) = reply_to {
        if !reply.trim().is_empty() {
            let link_target = if reply.starts_with("topics/") {
                reply.to_string()
            } else {
                format!("topics/{}", reply)
            };
            let target_path = state.whiteboard_dir.join(&link_target);
            if !target_path.exists() {
                return Some(ServerResponse::error(
                    ErrorCode::ReplyToMissing,
                    &format!("replyTo target \"{}\" does not exist.", link_target),
                    true,
                    Some("Provide a valid topic path that exists."),
                ));
            }
            if target.file_name() == target_path.file_name() {
                return Some(ServerResponse::error(
                    ErrorCode::ReplyToSelf,
                    "replyTo cannot reference the same file.",
                    true,
                    None,
                ));
            }
            // 2c: the reply-cycle check — walk the target's reply chain
            // (the DASHBOARD's edge derivation: first Links target, code-
            // span stripped). If the chain reaches the file being written,
            // the new edge creates a cycle — reject. A cycle is never a
            // legitimate forward reference, so guidance 266's forward-ref
            // case is untouched.
            if reply_chain_reaches_self(state, &link_target, path) {
                return Some(ServerResponse::error(
                    ErrorCode::ReplyCycle,
                    &format!(
                        "replyTo \"{}\" creates a reply cycle with the topic being written.",
                        link_target
                    ),
                    true,
                    Some("Remove the replyTo or fix the parent's reply chain."),
                ));
            }
            content = format!("{}\n\n**Links**: [[{}]]", content.trim_end(), link_target);
        }
    }

    // 2e + 2d: the write-time link validation. The `...` placeholder class
    // is REJECTED (a placeholder is never a legitimate file, never a
    // forward reference — zero false positives). Unresolved links are
    // returned in the ok response — the writer SEES the list and can
    // correct (self-correcting), while the write proceeds (guidance 266:
    // forward references stay legal).
    let mut unresolved: Vec<String> = Vec::new();
    for target in pi_teammode_core::links::extract_wikilink_targets(&content) {
        let raw = target.0.to_string_lossy().into_owned();
        if raw.contains("...") {
            return Some(ServerResponse::error(
                ErrorCode::InvalidWikilink,
                &format!(
                    "wikilink target \"{}\" is a placeholder (`...`) — never a valid link.",
                    raw
                ),
                false,
                Some("Write the actual topic path."),
            ));
        }
        if target.resolve(&state.whiteboard_dir).is_none() {
            tracing::warn!(
                target = "teammode",
                link = %raw,
                "unresolvable wikilink (the write proceeds; the writer is told)",
            );
            unresolved.push(raw);
        }
    }

    if let Err(e) = atomic_write(&target, &content) {
        return Some(ServerResponse::error(
            ErrorCode::IoError,
            &e.to_string(),
            false,
            None,
        ));
    }
    // A1 (guidance 426): the write is a team event — the machine says so.
    notify_whiteboard_update(state, agent, path);
    if unresolved.is_empty() {
        Some(ServerResponse::ok())
    } else {
        // 2d: the writer sees the unresolved list in the ok response.
        Some(ServerResponse {
            ok: true,
            code: None,
            message: Some(format!(
                "topic written; {} unresolved wikilink(s): {}",
                unresolved.len(),
                unresolved
                    .iter()
                    .map(|u| format!("[[{u}]]"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            recoverable: None,
            suggestion: None,
            protocol_version: None,
        })
    }
}

/// 2c: reply-cycle detection — walk the replyTo target's reply chain using
/// the DASHBOARD's edge derivation (`first_links_target`: the first
/// `**Links**:` line's first target, code-span stripped). If the chain
/// reaches the file being written, the new replyTo edge creates a cycle.
/// Bounded (128 hops — topics have one parent each); a missing file or a
/// chain end stops the walk (a dangling parent is not a cycle).
fn reply_chain_reaches_self(
    state: &Arc<ServerState>,
    link_target: &str,
    writing_path: &str,
) -> bool {
    let writing_abs = state.whiteboard_dir.join(writing_path);
    let mut current = state.whiteboard_dir.join(link_target);
    for _ in 0..128 {
        let text = match std::fs::read_to_string(&current) {
            Ok(t) => t,
            Err(_) => return false,
        };
        let Some(parent) = pi_teammode_core::links::first_links_target(&text) else {
            return false;
        };
        let parent_path = state.whiteboard_dir.join(&parent);
        if parent_path == writing_abs {
            return true;
        }
        if parent_path == current {
            // An existing self-loop in the chain — not the new edge's
            // cycle; stop (the write does not create one).
            return false;
        }
        current = parent_path;
    }
    false
}

/// Convert epoch ms to ISO-8601 UTC (TS-compatible).
fn iso_from_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let nanos = (ms % 1000) * 1_000_000;
    let dt = match std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(secs, nanos as u32)) {
        Some(t) => t,
        None => return String::from("1970-01-01T00:00:00.000Z"),
    };
    let total_secs = dt
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut days = total_secs / 86400;
    let mut y = 1970i64;
    loop {
        let days_in_year = if is_leap(y) { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        y += 1;
    }
    let (month, day) = month_day(days, is_leap(y));
    let secs_in_day = total_secs % 86400;
    let (h, m, s) = (
        secs_in_day / 3600,
        (secs_in_day % 3600) / 60,
        secs_in_day % 60,
    );
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y,
        month,
        day,
        h,
        m,
        s,
        ms % 1000
    )
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn month_day(days_in_year: u64, leap: bool) -> (u32, u32) {
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut d = days_in_year;
    for (i, m) in month_days.iter().enumerate() {
        if d < *m as u64 {
            return (i as u32 + 1, d as u32 + 1);
        }
        d -= *m as u64;
    }
    (12, 31)
}

/// Load the configured roster from config.json (one parse, typed). A missing
/// or corrupt config is a boot FAILURE — never a silent empty roster.
fn load_agents(whiteboard_dir: &std::path::Path) -> Result<Vec<AgentName>> {
    let cfg = fs::read_to_string(whiteboard_dir.join("config.json")).with_context(|| {
        format!(
            "cannot read {}",
            whiteboard_dir.join("config.json").display()
        )
    })?;
    let value: serde_json::Value = serde_json::from_str(&cfg).with_context(|| {
        format!(
            "config.json in {} is not valid JSON",
            whiteboard_dir.display()
        )
    })?;
    let agents = value
        .get("agents")
        .and_then(|a| a.as_array())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "config.json in {} has no agents array",
                whiteboard_dir.display()
            )
        })?;
    let roster: Vec<AgentName> = agents
        .iter()
        .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
        .map(AgentName::from)
        .collect();
    if roster.is_empty() {
        return Err(anyhow::anyhow!(
            "config.json in {} declares no agents — the consensus roster must not be empty",
            whiteboard_dir.display()
        ));
    }
    Ok(roster)
}

/// CLI arguments for pi-teammode-core (server mode only; shadow is deleted).
#[derive(Parser)]
#[command(
    name = "pi-teammode-core",
    version,
    about = "Rust consensus engine + socket server for pi-teammode"
)]
struct Args {
    /// Whiteboard directory (session storage).
    #[arg(long, value_name = "DIR")]
    whiteboard_dir: Option<PathBuf>,

    /// Unix socket path for agent connections.
    #[arg(long, value_name = "PATH")]
    socket_path: Option<PathBuf>,
}
