/// FSM transition validator for pi-teammode sessions.
///
/// Phase 2: Runtime enum (not type-state) with exhaustive match guard.
/// Event-sourced: derives current state from last StateTransition event in the log.
///
/// Architecture decision (11 rounds adversarial review, unanimous):
/// - Runtime enum over PhantomData<S> type-state: type-state can't survive restart
/// - Event-sourced: FSM gatekeeper, not oracle — event log is single source of truth
/// - String-based from/to in StateTransition events survive enum renames across upgrades

use std::io::BufRead;
use std::collections::HashSet;

use crate::consensus::{check_consensus, current_round, ConsensusOutcome};
use crate::protocol::{ActorName, AgentName, ConsensusEvent, StateName, Trigger, VoteType};
use crate::protocol::SideEffect;

/// Team session states — matches TS TeamState exactly (9 variants).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SessionState {
    Forming,
    Active,
    Converged,
    /// Round 155 (conductor 682/697): the explicit-ack phase. The session
    /// enters this state when the FINAL_CALL is issued and leaves when all
    /// agents acked ok (→ Converged) or any dissented (→ Active, void).
    /// The ack op is only valid in this state — the machine enforces
    /// one-tool-one-usage.
    AwaitingAck,
    WaitingForUser,
    Summarizing,
    Verifying,
    Executing,
    Complete,
    Stopped,
}

impl SessionState {
    /// Parse from string — handles current and legacy/upgrade names.
    /// Unknown names default to Active (safe fallback).
    pub fn from_name(name: &str) -> Self {
        match name {
            "forming" => SessionState::Forming,
            "active" => SessionState::Active,
            "converged" => SessionState::Converged,
            "awaiting_ack" => SessionState::AwaitingAck,
            "waiting_for_user" => SessionState::WaitingForUser,
            "summarizing" => SessionState::Summarizing,
            "verifying" => SessionState::Verifying,
            "executing" => SessionState::Executing,
            "complete" => SessionState::Complete,
            "stopped" => SessionState::Stopped,
            _ => SessionState::Active,
        }
    }

    /// Serialize to string (for StateTransition events).
    pub fn name(&self) -> &'static str {
        match self {
            SessionState::Forming => "forming",
            SessionState::Active => "active",
            SessionState::Converged => "converged",
            SessionState::AwaitingAck => "awaiting_ack",
            SessionState::WaitingForUser => "waiting_for_user",
            SessionState::Summarizing => "summarizing",
            SessionState::Verifying => "verifying",
            SessionState::Executing => "executing",
            SessionState::Complete => "complete",
            SessionState::Stopped => "stopped",
        }
    }
}

/// Transition validation error.
#[derive(Debug, Clone)]
pub struct TransitionError {
    pub from: SessionState,
    pub to: SessionState,
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid transition from {:?} to {:?}", self.from, self.to)
    }
}

// ── Valid Transition Table ────────────────────────────────
// Extracted from TS VALID_TRANSITIONS (team-manager.ts).
// 36 arcs total: 9 states × self-loops included.

/// Returns the set of valid next states from a given state.
pub fn valid_transitions(state: SessionState) -> &'static [SessionState] {
    match state {
        SessionState::Forming => &[
            SessionState::Active, SessionState::Stopped, SessionState::Forming,
        ],
        SessionState::Active => &[
            SessionState::Converged, SessionState::WaitingForUser,
            SessionState::Executing, SessionState::Stopped,
            SessionState::Verifying, SessionState::AwaitingAck, SessionState::Active,
        ],
        SessionState::Converged => &[
            SessionState::AwaitingAck, SessionState::Summarizing, SessionState::Verifying,
            SessionState::Active, SessionState::Stopped,
            SessionState::Converged,
        ],
        SessionState::AwaitingAck => &[
            SessionState::Converged, SessionState::Active,
            SessionState::Stopped, SessionState::AwaitingAck,
        ],
        SessionState::WaitingForUser => &[
            SessionState::Active, SessionState::Stopped,
            SessionState::Executing, SessionState::WaitingForUser,
        ],
        SessionState::Summarizing => &[
            SessionState::Verifying, SessionState::Active,
            SessionState::Stopped, SessionState::Summarizing,
        ],
        SessionState::Verifying => &[
            SessionState::Complete, SessionState::Active,
            SessionState::Executing, SessionState::Stopped,
            SessionState::WaitingForUser, SessionState::Verifying,
        ],
        SessionState::Executing => &[
            SessionState::Active, SessionState::Stopped, SessionState::Executing,
        ],
        SessionState::Complete => &[
            SessionState::Active, SessionState::Executing,
            SessionState::Stopped, SessionState::Complete,
        ],
        SessionState::Stopped => &[
            SessionState::Active, SessionState::Stopped,
        ],
    }
}

/// Check whether a state-to-state transition is valid.
pub fn is_valid_transition(from: SessionState, to: SessionState) -> bool {
    valid_transitions(from).contains(&to)
}

/// Validate a transition. Returns Ok(()) or Err(TransitionError).
pub fn validate_transition(from: SessionState, to: SessionState) -> Result<(), TransitionError> {
    if is_valid_transition(from, to) {
        Ok(())
    } else {
        Err(TransitionError { from, to })
    }
}

/// Derive current session state from the event log.
///
/// Scans events in reverse for the last StateTransition event.
/// Returns Forming if no StateTransition event exists.
pub fn derive_current_state(events: &[ConsensusEvent]) -> SessionState {
    for event in events.iter().rev() {
        if let ConsensusEvent::StateTransition { to, .. } = event {
            return SessionState::from_name(to);
        }
    }
    SessionState::Forming
}

/// Derive current state from TS-produced state.jsonl.
/// Reads raw JSON lines (not ConsensusEvent enum) for TS compatibility.
/// Returns Forming if file doesn't exist or has no state_transition events.
pub fn derive_current_state_from_state_jsonl(path: &std::path::Path) -> SessionState {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return SessionState::Forming,
    };
    let reader = std::io::BufReader::new(file);
    let mut last_to = None;
    for line in reader.lines() {
        let line = match line { Ok(l) => l, Err(_) => continue };
        if line.trim().is_empty() { continue; }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
            if val.get("type").and_then(|v| v.as_str()) == Some("state_transition") {
                if let Some(to) = val.get("to").and_then(|v| v.as_str()) {
                    last_to = Some(to.to_string());
                }
            }
        }
    }
    match last_to {
        Some(s) => SessionState::from_name(&s),
        None => SessionState::Forming,
    }
}

// ── Real Type-State Layer ─────────────────────────────────
//
// Per-state impl blocks with state-specific methods.
// Invalid operations in a state are COMPILE errors, not runtime warnings.
// Marker traits gate side-effect operations shared across states.
//
// Adversarial history (Rounds 17-21): cosmetic PhantomData rejected by
// conductor. Real type-state: per-state methods + with_transition helper.

use std::marker::PhantomData;

/// State tag trait — each tag knows its runtime state name.
pub trait SessionStateTag {
    fn state_name() -> SessionState;
}

impl SessionStateTag for FormingTag {
    fn state_name() -> SessionState { SessionState::Forming }
}
impl SessionStateTag for ActiveTag {
    fn state_name() -> SessionState { SessionState::Active }
}
impl SessionStateTag for ConvergedTag {
    fn state_name() -> SessionState { SessionState::Converged }
}
impl SessionStateTag for AwaitingAckTag {
    fn state_name() -> SessionState { SessionState::AwaitingAck }
}
impl SessionStateTag for WaitingForUserTag {
    fn state_name() -> SessionState { SessionState::WaitingForUser }
}
impl SessionStateTag for SummarizingTag {
    fn state_name() -> SessionState { SessionState::Summarizing }
}
impl SessionStateTag for VerifyingTag {
    fn state_name() -> SessionState { SessionState::Verifying }
}
impl SessionStateTag for ExecutingTag {
    fn state_name() -> SessionState { SessionState::Executing }
}
impl SessionStateTag for CompleteTag {
    fn state_name() -> SessionState { SessionState::Complete }
}
impl SessionStateTag for StoppedTag {
    fn state_name() -> SessionState { SessionState::Stopped }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// State marker types — compile-time state tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateTag {}

macro_rules! define_state {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name;
    };
}

define_state!(FormingTag);
define_state!(ActiveTag);
define_state!(ConvergedTag);
define_state!(AwaitingAckTag);
define_state!(WaitingForUserTag);
define_state!(SummarizingTag);
define_state!(VerifyingTag);
define_state!(ExecutingTag);
define_state!(CompleteTag);
define_state!(StoppedTag);

/// Type-state session — operations are only available in valid states.
#[derive(Debug, Clone)]
pub struct TypedSession<S> {
    _state: PhantomData<S>,
    pub events: Vec<ConsensusEvent>,
}

impl<S: SessionStateTag> TypedSession<S> {
    pub fn new(events: Vec<ConsensusEvent>) -> Self {
        TypedSession { _state: PhantomData, events }
    }

    /// Runtime state derived from events — must match S for consistent sessions.
    pub fn state_tag(&self) -> SessionState {
        derive_current_state(&self.events)
    }

    /// Single transition event builder. Per-state methods are thin wrappers.
    /// Not public — the compile-time gate is the per-state method existence.
    fn with_transition<R>(
        self,
        target: SessionState,
        trigger: &str,
        f: impl FnOnce(Vec<ConsensusEvent>) -> R,
    ) -> R {
        let mut events = self.events;
        events.push(ConsensusEvent::StateTransition {
            from: StateName(S::state_name().name().into()),
            to: StateName(target.name().into()),
            trigger: Trigger::from(trigger),
            actor: ActorName::system(),
            ts: now_ms(),
        });
        f(events)
    }
}

// ── Marker Traits: Compile-Time Allowlists ────────────────
// States implementing a trait may call the operations in its blanket impl.
// States NOT implementing it get a COMPILE ERROR on those operations.

/// States that may transition to Executing.
pub trait CanExecute: SessionStateTag {}
impl CanExecute for ActiveTag {}
impl CanExecute for VerifyingTag {}
impl CanExecute for WaitingForUserTag {}
impl CanExecute for CompleteTag {}

impl<T: CanExecute> TypedSession<T> {
    /// Transition to Executing — only allowed from states implementing CanExecute.
    pub fn go_to_executing(self) -> TypedSession<ExecutingTag> {
        self.with_transition(SessionState::Executing, "execute_started", TypedSession::new)
    }
}

/// States that may write topics.
pub trait CanWriteTopic: SessionStateTag {}
impl CanWriteTopic for ActiveTag {}
impl CanWriteTopic for ConvergedTag {}
impl CanWriteTopic for VerifyingTag {}
impl CanWriteTopic for WaitingForUserTag {}
impl CanWriteTopic for SummarizingTag {}
impl CanWriteTopic for ExecutingTag {}

impl<T: CanWriteTopic> TypedSession<T> {
    /// Topic write gate — compile-time gated by CanWriteTopic.
    /// Validates input; the write itself is executed by the TS layer.
    pub fn write_topic(&mut self, path: &str, content: &str) -> Result<(), String> {
        if path.trim().is_empty() {
            return Err("topic path must be non-empty".to_string());
        }
        if content.trim().is_empty() {
            return Err("topic content must be non-empty".to_string());
        }
        Ok(())
    }
}

/// States that may write whiteboard sections.
pub trait CanWriteWhiteboard: SessionStateTag {}
impl CanWriteWhiteboard for ActiveTag {}
impl CanWriteWhiteboard for ConvergedTag {}
impl CanWriteWhiteboard for VerifyingTag {}
impl CanWriteWhiteboard for SummarizingTag {}
impl CanWriteWhiteboard for ExecutingTag {}

impl<T: CanWriteWhiteboard> TypedSession<T> {
    /// Whiteboard write gate — compile-time gated by CanWriteWhiteboard.
    pub fn write_whiteboard(&mut self, section: &str, content: &str) -> Result<(), String> {
        if section.trim().is_empty() {
            return Err("whiteboard section must be non-empty".to_string());
        }
        if content.trim().is_empty() {
            return Err("whiteboard content must be non-empty".to_string());
        }
        Ok(())
    }
}

// ── Per-State Operation Methods ───────────────────────────
// Each state exposes ONLY its valid operations — compile-time enforced.

impl TypedSession<FormingTag> {
    /// Forming → Active: session starts.
    pub fn start(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "session_start", TypedSession::new)
    }
}

impl TypedSession<ActiveTag> {
    /// Active → Converged (or stays Active): record a vote, check consensus.
    /// Returns Some(Converged session) if consensus reached, None otherwise.
    #[must_use = "vote may reach consensus — check the returned Option and transition"]
    pub fn cast_vote(
        &mut self,
        agent: AgentName,
        vote: VoteType,
        reason: Option<String>,
        active_agents: &HashSet<AgentName>,
    ) -> Option<TypedSession<ConvergedTag>> {
        let round = current_round(&self.events);
        self.events.push(ConsensusEvent::Vote {
            round,
            agent,
            vote,
            reason,
            ts: now_ms(),
        });
        let (outcome, side_effects) = check_consensus(&self.events, active_agents, now_ms());
        for effect in side_effects {
            if let SideEffect::AppendConsensusEvent(event) = effect {
                self.events.push(event);
            }
        }
        match outcome {
            ConsensusOutcome::Converged { .. } => {
                // Consensus reached — construct the Converged session with a transition event.
                let temp = TypedSession::<ActiveTag>::new(self.events.clone());
                Some(temp.with_transition(
                    SessionState::Converged,
                    "consensus_reached",
                    TypedSession::new,
                ))
            }
            _ => None,
        }
    }

    /// Active → WaitingForUser: ask the user a question.
    pub fn go_to_waiting_for_user(self) -> TypedSession<WaitingForUserTag> {
        self.with_transition(SessionState::WaitingForUser, "question_asked", TypedSession::new)
    }

    /// Active → Verifying: start verification.
    pub fn go_to_verifying(self) -> TypedSession<VerifyingTag> {
        self.with_transition(SessionState::Verifying, "verification_started", TypedSession::new)
    }

    /// Active → Stopped: stop the session.
    pub fn stop(self) -> TypedSession<StoppedTag> {
        self.with_transition(SessionState::Stopped, "stop_requested", TypedSession::new)
    }
}

impl TypedSession<ConvergedTag> {
    /// Converged → Summarizing: start the summary.
    pub fn start_summary(self) -> TypedSession<SummarizingTag> {
        self.with_transition(SessionState::Summarizing, "summary_started", TypedSession::new)
    }

    /// Round 155 (conductor 682/697): Converged → AwaitingAck — the
    /// FINAL_CALL issued. The ack phase is a distinct state: the ack op is
    /// only valid there (one-tool-one-usage enforced by the machine).
    pub fn issue_final_call(self) -> TypedSession<AwaitingAckTag> {
        self.with_transition(SessionState::AwaitingAck, "final_call_issued", TypedSession::new)
    }

    /// Converged → Active: return to active without summarizing.
    pub fn return_to_active(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "return_to_active", TypedSession::new)
    }
}

impl TypedSession<WaitingForUserTag> {
    /// WaitingForUser → Active: user responded.
    pub fn user_responded(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "user_responded", TypedSession::new)
    }
}

impl TypedSession<SummarizingTag> {
    /// Summarizing → Verifying: summary submitted for verification.
    pub fn submit_summary(self) -> TypedSession<VerifyingTag> {
        self.with_transition(SessionState::Verifying, "summary_submitted", TypedSession::new)
    }

    /// Summarizing → Active: abandon summary, return to active.
    pub fn return_to_active(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "return_to_active", TypedSession::new)
    }
}

impl TypedSession<AwaitingAckTag> {
    /// Round 155 (conductor 682/697): AwaitingAck → Converged — ALL agents
    /// acked ok. Consensus declared; the summary phase may start.
    pub fn all_acked_ok(self) -> TypedSession<ConvergedTag> {
        self.with_transition(SessionState::Converged, "all_acked_ok", TypedSession::new)
    }

    /// Round 155: AwaitingAck → Active — a needs_discussion ack voided the
    /// round (RoundVoided-style reopen).
    pub fn ack_dissented(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "ack_dissented", TypedSession::new)
    }
}

impl TypedSession<VerifyingTag> {
    /// Verifying → Complete: summary approved.
    pub fn verify_approved(self) -> TypedSession<CompleteTag> {
        self.with_transition(SessionState::Complete, "verify_approved", TypedSession::new)
    }

    /// Verifying → Active: summary needs revision.
    pub fn verify_revision_needed(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "revision_needed", TypedSession::new)
    }

    /// Verifying → WaitingForUser: verification needs user input.
    pub fn wait_for_user(self) -> TypedSession<WaitingForUserTag> {
        self.with_transition(SessionState::WaitingForUser, "waiting_for_user", TypedSession::new)
    }
}

impl TypedSession<ExecutingTag> {
    /// Executing → Active: implementation released.
    pub fn release(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "execute_released", TypedSession::new)
    }
}

impl TypedSession<CompleteTag> {
    /// Complete → Active: return to active.
    pub fn return_to_active(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "return_to_active", TypedSession::new)
    }
}

impl TypedSession<StoppedTag> {
    /// Stopped → Active: resume the session.
    pub fn resume(self) -> TypedSession<ActiveTag> {
        self.with_transition(SessionState::Active, "resume", TypedSession::new)
    }
}

/// Runtime dispatch wrapper — single match boundary into type-safe handlers.
#[derive(Debug, Clone)]
pub enum AnySession {
    Forming(TypedSession<FormingTag>),
    Active(TypedSession<ActiveTag>),
    Converged(TypedSession<ConvergedTag>),
    AwaitingAck(TypedSession<AwaitingAckTag>),
    WaitingForUser(TypedSession<WaitingForUserTag>),
    Summarizing(TypedSession<SummarizingTag>),
    Verifying(TypedSession<VerifyingTag>),
    Executing(TypedSession<ExecutingTag>),
    Complete(TypedSession<CompleteTag>),
    Stopped(TypedSession<StoppedTag>),
}

impl AnySession {
    /// Create from event log — single runtime match boundary.
    pub fn from_events(events: Vec<ConsensusEvent>) -> Self {
        match derive_current_state(&events) {
            SessionState::Forming => AnySession::Forming(TypedSession::new(events)),
            SessionState::Active => AnySession::Active(TypedSession::new(events)),
            SessionState::Converged => AnySession::Converged(TypedSession::new(events)),
            SessionState::AwaitingAck => AnySession::AwaitingAck(TypedSession::new(events)),
            SessionState::WaitingForUser => AnySession::WaitingForUser(TypedSession::new(events)),
            SessionState::Summarizing => AnySession::Summarizing(TypedSession::new(events)),
            SessionState::Verifying => AnySession::Verifying(TypedSession::new(events)),
            SessionState::Executing => AnySession::Executing(TypedSession::new(events)),
            SessionState::Complete => AnySession::Complete(TypedSession::new(events)),
            SessionState::Stopped => AnySession::Stopped(TypedSession::new(events)),
        }
    }

    /// Get the current session state (runtime, derived from events).
    pub fn current_state(&self) -> SessionState {
        match self {
            AnySession::Forming(_) => SessionState::Forming,
            AnySession::Active(_) => SessionState::Active,
            AnySession::Converged(_) => SessionState::Converged,
            AnySession::AwaitingAck(_) => SessionState::AwaitingAck,
            AnySession::WaitingForUser(_) => SessionState::WaitingForUser,
            AnySession::Summarizing(_) => SessionState::Summarizing,
            AnySession::Verifying(_) => SessionState::Verifying,
            AnySession::Executing(_) => SessionState::Executing,
            AnySession::Complete(_) => SessionState::Complete,
            AnySession::Stopped(_) => SessionState::Stopped,
        }
    }

    /// Validate that an operation is allowed in the current state.
    /// Returns Ok(()) or Err with the forbidden transition error.
    pub fn validate_op(&self, target: SessionState) -> Result<(), TransitionError> {
        validate_transition(self.current_state(), target)
    }

    /// Convenience topic write — runtime-checked fallback.
    /// Compile-time guarantee is on TypedSession<S> via CanWriteTopic;
    /// this path exists for callers holding only an AnySession.
    pub fn write_topic(&mut self, path: &str, content: &str) -> Result<(), String> {
        match self {
            AnySession::Active(s) => s.write_topic(path, content),
            AnySession::Converged(s) => s.write_topic(path, content),
            AnySession::Verifying(s) => s.write_topic(path, content),
            AnySession::WaitingForUser(s) => s.write_topic(path, content),
            AnySession::Summarizing(s) => s.write_topic(path, content),
            AnySession::Executing(s) => s.write_topic(path, content),
            _ => Err(format!(
                "write_topic not allowed in state {:?}",
                self.current_state()
            )),
        }
    }

    /// Convenience whiteboard write — runtime-checked fallback.
    pub fn write_whiteboard(&mut self, section: &str, content: &str) -> Result<(), String> {
        match self {
            AnySession::Active(s) => s.write_whiteboard(section, content),
            AnySession::Converged(s) => s.write_whiteboard(section, content),
            AnySession::Verifying(s) => s.write_whiteboard(section, content),
            AnySession::Summarizing(s) => s.write_whiteboard(section, content),
            AnySession::Executing(s) => s.write_whiteboard(section, content),
            _ => Err(format!(
                "write_whiteboard not allowed in state {:?}",
                self.current_state()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ConsensusEvent, VoteType};

    #[test]
    fn stopped_reachable_from_all_states() {
        for state in &[
            SessionState::Forming, SessionState::Active, SessionState::Converged,
            SessionState::WaitingForUser, SessionState::Summarizing,
            SessionState::Verifying, SessionState::Executing,
            SessionState::Complete, SessionState::Stopped,
        ] {
            assert!(is_valid_transition(*state, SessionState::Stopped),
                "Stopped must be reachable from {:?}", state);
        }
    }

    #[test]
    fn forming_valid_transitions() {
        assert!(is_valid_transition(SessionState::Forming, SessionState::Active));
        assert!(is_valid_transition(SessionState::Forming, SessionState::Stopped));
        assert!(is_valid_transition(SessionState::Forming, SessionState::Forming));
    }

    #[test]
    fn active_valid_transitions() {
        assert!(is_valid_transition(SessionState::Active, SessionState::Converged));
        assert!(is_valid_transition(SessionState::Active, SessionState::WaitingForUser));
        assert!(is_valid_transition(SessionState::Active, SessionState::Executing));
        assert!(is_valid_transition(SessionState::Active, SessionState::Stopped));
        assert!(is_valid_transition(SessionState::Active, SessionState::Verifying));
        assert!(is_valid_transition(SessionState::Active, SessionState::Active));
    }

    #[test]
    fn converged_valid_transitions() {
        assert!(is_valid_transition(SessionState::Converged, SessionState::Summarizing));
        assert!(is_valid_transition(SessionState::Converged, SessionState::Verifying));
        assert!(is_valid_transition(SessionState::Converged, SessionState::Active));
        assert!(is_valid_transition(SessionState::Converged, SessionState::Stopped));
        assert!(is_valid_transition(SessionState::Converged, SessionState::Converged));
    }

    #[test]
    fn waiting_for_user_valid_transitions() {
        assert!(is_valid_transition(SessionState::WaitingForUser, SessionState::Active));
        assert!(is_valid_transition(SessionState::WaitingForUser, SessionState::Stopped));
        // Arc #37: waiting_for_user → executing (Beta 027, D14)
        assert!(is_valid_transition(SessionState::WaitingForUser, SessionState::Executing));
        assert!(is_valid_transition(SessionState::WaitingForUser, SessionState::WaitingForUser));
    }

    #[test]
    fn summarizing_valid_transitions() {
        assert!(is_valid_transition(SessionState::Summarizing, SessionState::Verifying));
        assert!(is_valid_transition(SessionState::Summarizing, SessionState::Active));
        assert!(is_valid_transition(SessionState::Summarizing, SessionState::Stopped));
        assert!(is_valid_transition(SessionState::Summarizing, SessionState::Summarizing));
    }

    #[test]
    fn verifying_valid_transitions() {
        assert!(is_valid_transition(SessionState::Verifying, SessionState::Complete));
        assert!(is_valid_transition(SessionState::Verifying, SessionState::Active));
        assert!(is_valid_transition(SessionState::Verifying, SessionState::Executing));
        assert!(is_valid_transition(SessionState::Verifying, SessionState::Stopped));
        assert!(is_valid_transition(SessionState::Verifying, SessionState::WaitingForUser));
        assert!(is_valid_transition(SessionState::Verifying, SessionState::Verifying));
    }

    #[test]
    fn executing_valid_transitions() {
        assert!(is_valid_transition(SessionState::Executing, SessionState::Active));
        assert!(is_valid_transition(SessionState::Executing, SessionState::Stopped));
        assert!(is_valid_transition(SessionState::Executing, SessionState::Executing));
    }

    #[test]
    fn complete_valid_transitions() {
        assert!(is_valid_transition(SessionState::Complete, SessionState::Active));
        assert!(is_valid_transition(SessionState::Complete, SessionState::Executing));
        assert!(is_valid_transition(SessionState::Complete, SessionState::Stopped));
        assert!(is_valid_transition(SessionState::Complete, SessionState::Complete));
    }

    #[test]
    fn stopped_valid_transitions() {
        assert!(is_valid_transition(SessionState::Stopped, SessionState::Active));
        assert!(is_valid_transition(SessionState::Stopped, SessionState::Stopped));
    }

    #[test]
    fn invalid_transitions_rejected() {
        assert!(!is_valid_transition(SessionState::Forming, SessionState::Executing));
        assert!(!is_valid_transition(SessionState::Active, SessionState::Complete));
        assert!(!is_valid_transition(SessionState::Complete, SessionState::Forming));
        assert!(!is_valid_transition(SessionState::Stopped, SessionState::Verifying));
    }

    #[test]
    fn derive_initial_state_is_forming() {
        assert_eq!(derive_current_state(&[]), SessionState::Forming);
    }

    #[test]
    fn derive_from_single_transition() {
        let events = vec![ConsensusEvent::StateTransition {
            from: "forming".into(), to: "active".into(),
            trigger: "session_start".into(), actor: "system".into(), ts: 1000,
        }];
        assert_eq!(derive_current_state(&events), SessionState::Active);
    }

    #[test]
    fn derive_last_transition_wins() {
        let events = vec![
            ConsensusEvent::StateTransition {
                from: "forming".into(), to: "active".into(),
                trigger: "session_start".into(), actor: "system".into(), ts: 1000,
            },
            ConsensusEvent::StateTransition {
                from: "active".into(), to: "converged".into(),
                trigger: "consensus_reached".into(), actor: "system".into(), ts: 2000,
            },
            ConsensusEvent::StateTransition {
                from: "converged".into(), to: "summarizing".into(),
                trigger: "summary_started".into(), actor: "Alpha".into(), ts: 3000,
            },
        ];
        assert_eq!(derive_current_state(&events), SessionState::Summarizing);
    }

    #[test]
    fn derive_ignores_non_transition_events() {
        let events = vec![
            ConsensusEvent::RoundStart { round: 1, ts: 1000 },
            ConsensusEvent::Vote { round: 1, agent: "Alpha".into(), vote: VoteType::Converged, reason: None, ts: 2000 },
        ];
        assert_eq!(derive_current_state(&events), SessionState::Forming);
    }

    #[test]
    fn derive_unknown_state_defaults_to_active() {
        let events = vec![ConsensusEvent::StateTransition {
            from: "forming".into(), to: "future_state_x".into(),
            trigger: "upgrade".into(), actor: "system".into(), ts: 1000,
        }];
        assert_eq!(derive_current_state(&events), SessionState::Active);
    }

    #[test]
    fn validate_valid_ok() {
        assert!(validate_transition(SessionState::Active, SessionState::Converged).is_ok());
    }

    #[test]
    fn validate_invalid_err() {
        let err = validate_transition(SessionState::Forming, SessionState::Executing).unwrap_err();
        assert_eq!(err.from, SessionState::Forming);
        assert_eq!(err.to, SessionState::Executing);
    }

    #[test]
    fn double_transition_last_wins() {
        let events = vec![
            ConsensusEvent::StateTransition {
                from: "forming".into(), to: "active".into(),
                trigger: "session_start".into(), actor: "system".into(), ts: 1000,
            },
            ConsensusEvent::StateTransition {
                from: "active".into(), to: "converged".into(),
                trigger: "consensus_reached".into(), actor: "system".into(), ts: 1001,
            },
            ConsensusEvent::StateTransition {
                from: "converged".into(), to: "active".into(),
                trigger: "revision_needed".into(), actor: "system".into(), ts: 1002,
            },
        ];
        assert_eq!(derive_current_state(&events), SessionState::Active);
    }

    #[test]
    fn out_of_order_by_position() {
        let events = vec![
            ConsensusEvent::StateTransition {
                from: "forming".into(), to: "converged".into(),
                trigger: "consensus_reached".into(), actor: "system".into(), ts: 3000,
            },
            ConsensusEvent::StateTransition {
                from: "forming".into(), to: "active".into(),
                trigger: "session_start".into(), actor: "system".into(), ts: 1000,
            },
        ];
        assert_eq!(derive_current_state(&events), SessionState::Active);
    }

    #[test]
    fn rapid_cycling() {
        let events = vec![
            ConsensusEvent::StateTransition {
                from: "forming".into(), to: "active".into(),
                trigger: "session_start".into(), actor: "system".into(), ts: 1000,
            },
            ConsensusEvent::StateTransition {
                from: "active".into(), to: "converged".into(),
                trigger: "consensus_reached".into(), actor: "system".into(), ts: 1050,
            },
            ConsensusEvent::StateTransition {
                from: "converged".into(), to: "active".into(),
                trigger: "revision_needed".into(), actor: "system".into(), ts: 1100,
            },
            ConsensusEvent::StateTransition {
                from: "active".into(), to: "converged".into(),
                trigger: "consensus_reached".into(), actor: "system".into(), ts: 1150,
            },
        ];
        assert_eq!(derive_current_state(&events), SessionState::Converged);
    }

    #[test]
    fn session_state_name_roundtrip() {
        for state in &[
            SessionState::Forming, SessionState::Active, SessionState::Converged,
            SessionState::WaitingForUser, SessionState::Summarizing,
            SessionState::Verifying, SessionState::Executing,
            SessionState::Complete, SessionState::Stopped,
        ] {
            let name = state.name();
            assert_eq!(*state, SessionState::from_name(name), "Roundtrip failed for {:?}", state);
        }
    }

    // ── Data-Driven Meta-Test: Arc Table Completeness ─────
    // Single source of expected arcs. If valid_transitions() drifts
    // from this table, the test fails — no assertion gaps possible.

    fn all_states() -> Vec<SessionState> {
        vec![
            SessionState::Forming, SessionState::Active, SessionState::Converged,
            SessionState::AwaitingAck,
            SessionState::WaitingForUser, SessionState::Summarizing,
            SessionState::Verifying, SessionState::Executing,
            SessionState::Complete, SessionState::Stopped,
        ]
    }

    fn expected_arcs() -> std::collections::HashMap<SessionState, Vec<SessionState>> {
        use SessionState::*;
        let mut m = std::collections::HashMap::new();
        m.insert(Forming, vec![Active, Stopped, Forming]);
        m.insert(Active, vec![Converged, WaitingForUser, Executing, Stopped, Verifying, AwaitingAck, Active]);
        m.insert(Converged, vec![AwaitingAck, Summarizing, Verifying, Active, Stopped, Converged]);
        m.insert(AwaitingAck, vec![Converged, Active, Stopped, AwaitingAck]);
        m.insert(WaitingForUser, vec![Active, Stopped, Executing, WaitingForUser]);
        m.insert(Summarizing, vec![Verifying, Active, Stopped, Summarizing]);
        m.insert(Verifying, vec![Complete, Active, Executing, Stopped, WaitingForUser, Verifying]);
        m.insert(Executing, vec![Active, Stopped, Executing]);
        m.insert(Complete, vec![Active, Executing, Stopped, Complete]);
        m.insert(Stopped, vec![Active, Stopped]);
        m
    }

    #[test]
    fn transition_table_matches_expected_arcs() {
        let expected = expected_arcs();
        let mut total = 0usize;
        for state in all_states() {
            let mut actual: Vec<SessionState> = valid_transitions(state).to_vec();
            actual.sort();
            let mut want = expected[&state].clone();
            want.sort();
            assert_eq!(
                actual, want,
                "Arc set mismatch for state {:?}",
                state
            );
            total += actual.len();
        }
        assert_eq!(total, 43, "Expected 43 arcs total, got {}", total);
    }

    // ── Typed-Session Tests ───────────────────────────────
    // Exercise the real type-state layer: per-state methods build
    // valid transition events; runtime derive matches the type tag.

    fn active_events() -> Vec<ConsensusEvent> {
        vec![ConsensusEvent::StateTransition {
            from: "forming".into(), to: "active".into(),
            trigger: "session_start".into(), actor: "system".into(), ts: 1000,
        }]
    }

    fn agents(names: &[&str]) -> HashSet<AgentName> {
        names.iter().map(|s| AgentName::from(*s)).collect()
    }

    #[test]
    fn typed_converged_to_summarizing_produces_valid_transition() {
        let events = vec![
            active_events(),
            vec![ConsensusEvent::StateTransition {
                from: "active".into(), to: "converged".into(),
                trigger: "consensus_reached".into(), actor: "system".into(), ts: 1500,
            }],
        ].concat();
        let session = TypedSession::<ConvergedTag>::new(events);
        let summarizing: TypedSession<SummarizingTag> = session.start_summary();
        assert_eq!(summarizing.state_tag(), SessionState::Summarizing);
        // The last event must be a StateTransition converged → summarizing
        if let Some(ConsensusEvent::StateTransition { from, to, .. }) = summarizing.events.last() {
            assert_eq!(from.0, "converged");
            assert_eq!(to.0, "summarizing");
        } else {
            panic!("Expected StateTransition event");
        }
    }

    #[test]
    fn typed_verifying_approve_and_revision() {
        let events = vec![
            active_events(),
            vec![ConsensusEvent::StateTransition {
                from: "active".into(), to: "verifying".into(),
                trigger: "verification_started".into(), actor: "system".into(), ts: 2000,
            }],
        ].concat();
        let approving = TypedSession::<VerifyingTag>::new(events.clone());
        let complete: TypedSession<CompleteTag> = approving.verify_approved();
        assert_eq!(complete.state_tag(), SessionState::Complete);

        let revising = TypedSession::<VerifyingTag>::new(events);
        let active: TypedSession<ActiveTag> = revising.verify_revision_needed();
        assert_eq!(active.state_tag(), SessionState::Active);
    }

    #[test]
    fn typed_waiting_for_user_can_execute() {
        let events = vec![
            active_events(),
            vec![ConsensusEvent::StateTransition {
                from: "active".into(), to: "waiting_for_user".into(),
                trigger: "question_asked".into(), actor: "system".into(), ts: 2000,
            }],
        ].concat();
        // Arc #37 through the typed layer: WaitingForUser → Executing
        let wfu = TypedSession::<WaitingForUserTag>::new(events);
        let executing: TypedSession<ExecutingTag> = wfu.go_to_executing();
        assert_eq!(executing.state_tag(), SessionState::Executing);
    }

    #[test]
    fn typed_cast_vote_reaches_consensus_and_transitions() {
        let mut session = TypedSession::<ActiveTag>::new(active_events());
        let team: HashSet<AgentName> = agents(&["Alpha", "Beta"]);
        let converged = session.cast_vote(
            AgentName::from("Alpha"),
            VoteType::Converged,
            None,
            &team,
        );
        assert!(converged.is_none(), "Partial votes must not reach consensus");
        let converged = session.cast_vote(
            AgentName::from("Beta"),
            VoteType::Converged,
            None,
            &team,
        );
        // FINAL_CALL phase: all converged but the 5s dissent window is open.
        // cast_vote must NOT return Converged immediately (D6 protocol).
        assert!(converged.is_none(), "FINAL_CALL window must be open — no immediate consensus");
        // The FinalCall event must have been appended to the session log
        assert!(
            session.events.iter().any(|e| matches!(e, ConsensusEvent::FinalCall { .. })),
            "FINAL_CALL must be issued before consensus is declared"
        );
    }

    #[test]
    fn typed_side_effect_gates_work() {
        let mut active = TypedSession::<ActiveTag>::new(active_events());
        assert!(active.write_topic("007-test.md", "content").is_ok());
        assert!(active.write_topic("", "content").is_err());
        assert!(active.write_whiteboard("status", "ok").is_ok());
    }
}
