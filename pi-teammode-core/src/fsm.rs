//! The typed state machine — the state is the code you're in.
//!
//! The machine is the per-state typed methods (sealed construction). The
//! runtime shape is the actor model: one machine thread owns a concrete
//! `TypedSession<S>` as a LOCAL variable; a transition is a typed return
//! into the target state's function (machine.rs); the call graph IS the
//! transition table. There is no stored-state enum, no dispatch match, no
//! generic transition builder. Every arc is a named per-state method with a
//! fixed target (the finiteness doctrine, 150).
//!
//! SessionState lives in protocol.rs (the wire/derive representation). The
//! machine observes the world ONLY through its channel; the mark is read
//! once at boot (one state-name branch); the tracing audit is a best-effort
//! projection, never a machine dependency.

use std::collections::HashSet;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::consensus::{check_consensus, ConsensusOutcome};
use crate::protocol::{AgentName, ConsensusEvent, Round, SessionState, SideEffect, Trigger};

/// Epoch-ms clock. Pre-epoch failure logs once via the audit, then 0
/// (visible, never silent — no stderr spam).
/// The raw epoch-ms clock (u64 — the newtype constructor's source).
pub(crate) fn now_ms_raw() -> u64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as u64,
        Err(e) => {
            static LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::error!(target = "teammode", error = %e, "clock before UNIX_EPOCH; using 0");
            }
            0
        }
    }
}

/// Epoch-ms clock — returns the typed `Timestamp` (the origin fix: every
/// stamp site is typed at birth; no repeated conversions). Pre-epoch
/// failure logs once via the audit, then 0 (visible, never silent).
pub fn now_ms() -> crate::protocol::Timestamp {
    crate::protocol::Timestamp::from(now_ms_raw())
}

// ── State tags: the compile-time machine surface ─────────────
/// The type-level state marker. The state IS the local's type (168) — the
/// tag carries no runtime method surface; the per-state impl blocks are the
/// machine's arcs.
pub trait SessionStateTag {}

macro_rules! define_state {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name;
    };
}

define_state!(ActiveTag);
define_state!(ConvergedTag);
define_state!(AwaitingAckTag);
define_state!(VerifyingTag);
define_state!(WaitingForUserTag);
define_state!(CompleteTag);

macro_rules! impl_tag {
    ($tag:ident, $state:ident) => {
        impl SessionStateTag for $tag {}
    };
}

impl_tag!(ActiveTag, Active);
impl_tag!(ConvergedTag, Converged);
impl_tag!(AwaitingAckTag, AwaitingAck);
impl_tag!(VerifyingTag, Verifying);
impl_tag!(WaitingForUserTag, WaitingForUser);
impl_tag!(CompleteTag, Complete);

// ── The recorder: the mark write (Result) + the round (atomic) ──
/// Machine-owned persistence. The MARK is the only durable machine state —
/// Result-gated: a failed mark write aborts the move (A2). The AUDIT is the
/// tracing projection (tracing macros, best-effort, never a dependency).
#[derive(Clone)]
pub struct StateRecorder {
    mark_path: Arc<std::path::PathBuf>,
    round: Arc<std::sync::atomic::AtomicU32>,
}

impl StateRecorder {
    pub fn new(mark_path: Arc<std::path::PathBuf>, round: u32) -> Self {
        StateRecorder {
            mark_path,
            round: Arc::new(std::sync::atomic::AtomicU32::new(round)),
        }
    }

    /// Audit emit — best-effort-with-surfacing. The from is this session's
    /// tag; the to + trigger are the method's own declaration (162).
    pub fn emit_audit(&self, to: SessionState, trigger: Trigger) {
        let round = self.round();
        tracing::info!(
            target = "teammode.audit",
            kind = "transition",
            round,
            trigger = trigger.as_str(),
            to = to.name(),
            "transition",
        );
    }

    /// The durable mark write — a failure ABORTS the move (the caller stays
    /// in its current state function and surfaces the error).
    pub fn write_mark(&self, state: SessionState) -> Result<(), crate::error::TeamError> {
        let round = self.round();
        let line = serde_json::json!({ "state": state.name(), "round": round });
        crate::persistence::append_line_durable(&self.mark_path, &line.to_string())
    }

    /// Advance the atomic round — called ONLY at the two new-round points
    /// (user_responded / return_to_active), as ONE unit with the working-set
    /// field (the machine calls set_round + the mark-writer writes it).
    pub fn set_round(&self, round: u32) {
        self.round
            .store(round, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn round(&self) -> u32 {
        self.round.load(std::sync::atomic::Ordering::Relaxed)
    }
}

// ── The machine: tag-only session ────────────────────────────
/// The session is its state: `TypedSession<S>` holds only the tag (the
/// phantom) + the recorder. No event log, no storage enum. Construction is
/// private; the only doors are the state functions' locals (boot) and the
/// per-state method returns.
pub struct TypedSession<S> {
    _state: PhantomData<S>,
    recorder: Arc<StateRecorder>,
}

impl<S: SessionStateTag> TypedSession<S> {
    pub(crate) fn new(recorder: Arc<StateRecorder>) -> Self {
        TypedSession {
            _state: PhantomData,
            recorder,
        }
    }

    pub fn recorder(&self) -> &Arc<StateRecorder> {
        &self.recorder
    }
}

// ── The executed methods: 12, every arc explicit in its per-state impl ──

impl TypedSession<ActiveTag> {
    /// The vote surface — Active-gated consensus check on the store snapshot.
    /// Pure: check_consensus over the given events with the working-set round.
    pub fn cast_vote(
        &self,
        round: Round,
        consensus_events: &[ConsensusEvent],
        active_agents: &HashSet<AgentName>,
    ) -> (ConsensusOutcome, Vec<SideEffect>) {
        check_consensus(round, consensus_events, active_agents, now_ms())
    }

    /// Active → AwaitingAck: the FINAL_CALL issued. Pure move (audit only).
    pub fn issue_final_call(self) -> TypedSession<AwaitingAckTag> {
        self.recorder
            .emit_audit(SessionState::AwaitingAck, Trigger::FinalCallIssued);
        TypedSession::new(self.recorder.clone())
    }
}

impl TypedSession<AwaitingAckTag> {
    /// The ack surface — AwaitingAck-gated consensus check on the store
    /// snapshot. Pure. Zero policy.
    pub fn record_ack(
        &self,
        round: Round,
        consensus_events: &[ConsensusEvent],
        active_agents: &HashSet<AgentName>,
    ) -> (ConsensusOutcome, Vec<SideEffect>) {
        check_consensus(round, consensus_events, active_agents, now_ms())
    }

    /// AwaitingAck → Converged: ALL agents acked ok. Pure move.
    pub fn all_acked_ok(self) -> TypedSession<ConvergedTag> {
        self.recorder
            .emit_audit(SessionState::Converged, Trigger::AllAckedOk);
        TypedSession::new(self.recorder.clone())
    }

    /// AwaitingAck → Active: a needs_discussion ack voided the round.
    /// Pure move.
    pub fn ack_dissented(self) -> TypedSession<ActiveTag> {
        self.recorder
            .emit_audit(SessionState::Active, Trigger::AckDissented);
        TypedSession::new(self.recorder.clone())
    }

    /// AwaitingAck → Active: guidance voided the round (RoundVoided).
    /// Distinct semantic from a dissent — distinct method + trigger.
    /// Pure move.
    pub fn round_voided(self) -> TypedSession<ActiveTag> {
        self.recorder
            .emit_audit(SessionState::Active, Trigger::RoundVoided);
        TypedSession::new(self.recorder.clone())
    }
}

impl TypedSession<ConvergedTag> {
    /// Converged → Verifying: the op-driven verify entry (the first
    /// SummaryVerify is the signal; the machine transitions itself on it).
    /// Pure move.
    pub fn start_verification(self) -> TypedSession<VerifyingTag> {
        self.recorder
            .emit_audit(SessionState::Verifying, Trigger::VerificationStarted);
        TypedSession::new(self.recorder.clone())
    }

    /// Converged → Active: human guidance superseded the convergence (A5,
    /// guidance 459/464 — the old injectHumanMessage cleared the stuck
    /// states to active). The same semantic as the awaiting_ack void — the
    /// round's working set resets and re-votes; the RoundVoided append
    /// (raised by the state function) seals the guidance as handled. Pure
    /// move.
    pub fn round_voided(self) -> TypedSession<ActiveTag> {
        self.recorder
            .emit_audit(SessionState::Active, Trigger::RoundVoided);
        TypedSession::new(self.recorder.clone())
    }
}

impl TypedSession<VerifyingTag> {
    /// Verifying → Active: revisions requested (G9). Pure move.
    pub fn verify_revision_needed(self) -> TypedSession<ActiveTag> {
        self.recorder
            .emit_audit(SessionState::Active, Trigger::RevisionNeeded);
        TypedSession::new(self.recorder.clone())
    }

    /// Verifying → Active: human guidance superseded the verify phase (A5,
    /// guidance 459/464). The round's working set resets and re-votes — the
    /// same semantic as the awaiting_ack void. Pure move.
    pub fn round_voided(self) -> TypedSession<ActiveTag> {
        self.recorder
            .emit_audit(SessionState::Active, Trigger::RoundVoided);
        TypedSession::new(self.recorder.clone())
    }

    /// Verifying → WaitingForUser: revision cap reached (G8). Pure move.
    pub fn wait_for_user(self) -> TypedSession<WaitingForUserTag> {
        self.recorder
            .emit_audit(SessionState::WaitingForUser, Trigger::WaitingForUser);
        TypedSession::new(self.recorder.clone())
    }

    /// Verifying → Complete: all non-initiator agents approved (G10).
    /// MARK-WRITER: writes the durable "complete" mark; a failure aborts
    /// the move (the state function logs + surfaces + stays).
    pub fn verify_approved(self) -> Result<TypedSession<CompleteTag>, crate::error::TeamError> {
        self.recorder
            .emit_audit(SessionState::Complete, Trigger::VerifyApproved);
        self.recorder.write_mark(SessionState::Complete)?;
        Ok(TypedSession::new(self.recorder.clone()))
    }
}

impl TypedSession<WaitingForUserTag> {
    /// WaitingForUser → Active: the human responded to the G8 at-cap
    /// deadlock. MARK-WRITER: the new-round point — the state function
    /// advances the round (recorder + working set, one unit) FIRST, then
    /// this writes the durable active mark at the new round.
    pub fn user_responded(self) -> Result<TypedSession<ActiveTag>, crate::error::TeamError> {
        self.recorder
            .emit_audit(SessionState::Active, Trigger::UserResponded);
        self.recorder.write_mark(SessionState::Active)?;
        Ok(TypedSession::new(self.recorder.clone()))
    }
}

impl TypedSession<CompleteTag> {
    /// Complete → Active: the conductor reopens the session.
    /// MARK-WRITER: the new-round point (the state function advances the
    /// round first; this writes the durable active mark).
    pub fn return_to_active(self) -> Result<TypedSession<ActiveTag>, crate::error::TeamError> {
        self.recorder
            .emit_audit(SessionState::Active, Trigger::ConductorReopen);
        self.recorder.write_mark(SessionState::Active)?;
        Ok(TypedSession::new(self.recorder.clone()))
    }
}

// ── The source-guard contract (enforced by tests/source_guard_test.rs) ──
// • The 12 methods above are called ONLY from the state functions (machine.rs).
// • No stored-state enum, no generic transition builder, no unwraps/panics.
// • One state-name branch in the codebase: boot construction (machine.rs).
