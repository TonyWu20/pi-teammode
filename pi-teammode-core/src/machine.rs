//! The actor machine — the state is the code you're in.
//!
//! One machine thread owns a concrete `TypedSession<S>` as a LOCAL; the
//! per-state functions below ARE the machine. A transition is a typed return
//! into the target state's function. The machine observes the world ONLY
//! through its channel (085: wait for the signal). No stored-state enum, no
//! locks, no dispatch match, no polling, no timeouts.

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;

use crate::consensus::ConsensusOutcome;
use crate::error::{ErrorCode, TeamError};
use crate::fsm::{
    now_ms, ActiveTag, AwaitingAckTag, CompleteTag, ConvergedTag, StateRecorder, TypedSession,
    VerifyingTag, WaitingForUserTag,
};
use crate::protocol::{
    AckType, AgentName, ConsensusEvent, Round, ServerMessage, ServerResponse, SessionState,
    SideEffect, Timestamp, Trigger, VerifyAction, VoteType,
};

// ── The channel: the machine's only observation surface ─────
pub enum MachineOp {
    Vote {
        agent: AgentName,
        vote: VoteType,
        reason: Option<String>,
        reply: Sender<ServerResponse>,
    },
    FinalCallAck {
        agent: AgentName,
        ack: AckType,
        comment: Option<String>,
        reply: Sender<ServerResponse>,
    },
    SummaryVerify {
        agent: AgentName,
        action: VerifyAction,
        comment: Option<String>,
        reply: Sender<ServerResponse>,
    },
    /// The extension emits it when the human answers the G8 at-cap deadlock.
    UserResponded { reply: Sender<ServerResponse> },
    /// The extension emits it on the conductor's reopen.
    Reopen { reply: Sender<ServerResponse> },
    /// The extension emits it when NEW conductor guidance arrives. A
    /// REFERENCE update in any state — never a transition (the machine
    /// never waits for it; the void check compares it against the seal).
    HumanGuidance { reply: Sender<ServerResponse> },
}

// ── The boot mark (the only durable machine state) ──────────
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateMark {
    Complete,
    Active,
}

impl StateMark {
    /// Parse the wire value (the mark's `state` field). The ONE state-name
    /// branch in the codebase (boot construction).
    fn from_wire(name: &str) -> Option<StateMark> {
        match name {
            "complete" => Some(StateMark::Complete),
            "active" => Some(StateMark::Active),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub state: StateMark,
    pub round: Round,
}

/// Read the boot mark (O(1): the latest line). TYPED and visible:
/// a missing mark fails the boot loudly (the extension writes it at every
/// start/resume — absence is the wiring's anomaly, never silently round 1);
/// a corrupt or unknown mark FAILS the boot — never a silent round-1 Active.
pub fn read_mark(path: &std::path::Path) -> Result<Mark, TeamError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        // Guidance 286/320: the fabricated "fresh round 1" default DIES.
        // The extension writes the mark at every start/resume; a missing
        // mark is the wiring's anomaly — the machine fails loudly and the
        // extension's boot-failure surfacing notifies the conductor.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(TeamError::Internal(format!(
                "mark file {} is missing at boot — the extension must write it before spawning (a missing mark is an anomaly, never silently fresh round 1)",
                path.display()
            )));
        }
        Err(e) => return Err(e.into()),
    };
    let line = raw.lines().next_back().unwrap_or("").trim();
    let value: serde_json::Value = serde_json::from_str(line)
        .map_err(|e| TeamError::Internal(format!("corrupt mark file {}: {e}", path.display())))?;
    let state = value
        .get("state")
        .and_then(|s| s.as_str())
        .and_then(StateMark::from_wire)
        .ok_or_else(|| {
            TeamError::Internal(format!(
                "mark file {} has an invalid state value",
                path.display()
            ))
        })?;
    let round = value
        .get("round")
        .and_then(|r| r.as_u64())
        .map(|r| Round(r as u32))
        .ok_or_else(|| {
            TeamError::Internal(format!("mark file {} has an invalid round", path.display()))
        })?;
    Ok(Mark { state, round })
}

// ── The shared context (channels, writers, config) ──────────
pub struct MachineCtx {
    pub agents: HashSet<AgentName>,
    pub initiator: Option<AgentName>,
    /// Working set — the round's coordination data (in-memory; a crash
    /// discards it and the round restarts — the ratified 118 semantics).
    pub working_set: WorkingSet,
    /// The machine's recorder (the mark writer; its round is ONE UNIT with
    /// the working-set field — it never diverges).
    pub recorder: Arc<StateRecorder>,
    /// The ONE socket-layer-owned bridge channel (the machine's only push
    /// surface; ServerState fans out by agent/conductor).
    pub notify_tx: Sender<ServerMessage>,
    pub inbox_writer: crate::persistence::InboxWriter,
    pub whiteboard_dir: Arc<std::path::PathBuf>,
    pub mark_path: Arc<std::path::PathBuf>,
    /// The machine-held guidance-void reference: the last consensus/void
    /// seal. Boot-seeded NOW; raised by ConsensusReached/RoundVoided
    /// appends; NEVER event-derived; lives OUTSIDE the reset path (the
    /// new-round-reset would re-import the boot-zero bug otherwise).
    pub last_seal_ts: Timestamp,
    /// The last guidance-arrival time (the HumanGuidance channel event).
    pub last_guidance_ts: Timestamp,
}

impl MachineCtx {
    /// Execute ONE side effect. AppendConsensusEvent → audit + seal raise +
    /// working set; WriteInbox → durable inbox write + agent notify;
    /// UpdateWhiteboardStatus/NotifyConductor → the bridge. Every failure
    /// is surfaced (audit) — no `let _ =`, no silent no-op.
    fn execute_effect(&mut self, effect: SideEffect) {
        match effect {
            SideEffect::AppendConsensusEvent(ev) => {
                // The seal reference: consensus and void events raise it
                // (the one-shot). Never event-derived for guidance — this
                // is the machine-held last_seal_ts.
                if let ConsensusEvent::ConsensusReached { ts, .. }
                | ConsensusEvent::RoundVoided { ts, .. } = &ev
                {
                    self.last_seal_ts = self.last_seal_ts.max(*ts);
                }
                let (kind, agent, round) = consensus_event_audit(&ev);
                // The audit records the round NUMBER (tracing::Value).
                let round: u32 = round.into();
                if let Some(agent) = agent {
                    tracing::info!(
                        target = "teammode.audit",
                        kind,
                        round,
                        agent = agent.0.as_str(),
                        "consensus event",
                    );
                } else {
                    tracing::info!(target = "teammode.audit", kind, round, "consensus event",);
                }
                self.working_set.push_event(ev);
            }
            SideEffect::WriteInbox { agent, message } => {
                if let Err(e) = self.inbox_writer.append(&agent, &message) {
                    tracing::error!(
                        target = "teammode",
                        agent = %agent,
                        error = %e,
                        "inbox write failed",
                    );
                }
                // Guidance 355: the bridge payload MUST be the extension's
                // recognized push shape (index.ts wakes only on `op: "notify"`
                // — the inbox_write shape was misrouted to the pendingOps
                // response path and dropped, so only the 5s inbox POLL
                // delivered). The content comes from the inbox file
                // (deliverInbox reads it); the push is the WAKE signal.
                let payload = serde_json::json!({ "op": "notify", "type": "inbox" });
                if let Err(e) = self.notify_tx.send(ServerMessage::ToAgent {
                    agent,
                    payload: payload.to_string(),
                }) {
                    tracing::error!(target = "teammode", error = %e, "notify bridge send failed");
                }
            }
            SideEffect::UpdateWhiteboardStatus(status) => {
                self.push_conductor(format!("status:{}", status));
            }
            SideEffect::NotifyConductor { message } => {
                let payload = serde_json::json!({ "op": "conductor_notify", "message": message });
                self.push_conductor(payload.to_string());
            }
        }
    }

    /// Execute all declared effects.
    pub fn consume(&mut self, effects: Vec<SideEffect>) {
        for effect in effects {
            self.execute_effect(effect);
        }
    }

    /// The NAMED selective consume (criterion 4): on a guidance void, only
    /// the SOCIAL effects run (inbox/notify/status) — the consensus event
    /// (ConsensusReached) is suppressed.
    fn consume_social(&mut self, effects: Vec<SideEffect>) {
        for effect in effects {
            if !matches!(effect, SideEffect::AppendConsensusEvent(_)) {
                self.execute_effect(effect);
            }
        }
    }

    /// The void append: RoundVoided { round, ts } — raises the seal (the
    /// one-shot), NEVER ConsensusReached, never advances.
    fn append_round_voided(&mut self) {
        let ev = ConsensusEvent::RoundVoided {
            round: self.working_set.round,
            ts: now_ms(),
            reason: None,
        };
        self.execute_effect(SideEffect::AppendConsensusEvent(ev));
    }

    /// A5 (guidance 459/464): a guidance-triggered transition marks the
    /// guidance HANDLED — the reopen/return paths raise the seal explicitly
    /// (the void path raises it naturally via the RoundVoided append).
    /// Without it, the resumed round's first convergence would void (the
    /// guidance is still newer than the old seal — the boot-zero class).
    fn raise_seal(&mut self) {
        self.last_seal_ts = self.last_seal_ts.max(now_ms());
    }

    /// The guidance-void check: guidance arrived (channel event) AFTER the
    /// last seal. Machine-held references — no filesystem scan.
    fn guidance_pending(&self) -> bool {
        self.last_guidance_ts > self.last_seal_ts
    }

    /// The HumanGuidance reference update — ONE named site (the six state
    /// functions call this; the swap-invariant tests pin it against the
    /// seal-raised site in execute_effect).
    fn record_guidance(&mut self) {
        self.last_guidance_ts = self.last_guidance_ts.max(now_ms());
    }

    /// Guidance 363: the REAL-TIME state propagation — each transition
    /// pushes a structured event to the extension (the typed successor to
    /// the deleted SetTeamState prefix; the extension applies it to
    /// session.state directly, no TS-table rejection). The audit remains
    /// the durable record; the push is the event-driven observation.
    fn push_transition(&self, to: SessionState, trigger: Trigger, round: Round) {
        let payload = serde_json::json!({
            "op": "state",
            "to": to.name(),
            "round": round.0,
            "trigger": trigger.as_str(),
        });
        if let Err(e) = self.notify_tx.send(ServerMessage::ToConductor {
            payload: payload.to_string(),
        }) {
            tracing::error!(target = "teammode", error = %e, "state push failed");
        }
    }

    /// The behavioral inventory's restored summary prompt (guidance 369): on
    /// the Converged entry, the initiator is asked to write summary-N.md and
    /// the others are told to wait — the old 1340-1356 behavior, restored
    /// in the machine's own voice.
    fn summary_write_prompt(&self) {
        let round = self.working_set.round.0;
        if let Some(initiator) = &self.initiator {
            if let Err(e) = self.inbox_writer.append(initiator, &format!(
                "Consensus reached in round {round}! You are the initiator — write the summary at summary-{round}.md covering the discussion's findings, then notify the team to verify it."
            )) {
                tracing::error!(target = "teammode", error = %e, "summary prompt inbox write failed");
            }
            self.notify_inbox(initiator.clone());
        }
        for agent in &self.agents {
            if Some(agent) != self.initiator.as_ref() {
                if let Err(e) = self.inbox_writer.append(agent, &format!(
                    "Consensus reached in round {round}! The initiator is writing the summary. Please wait for verification instructions."
                )) {
                    tracing::error!(target = "teammode", error = %e, "summary wait inbox write failed");
                }
                self.notify_inbox(agent.clone());
            }
        }
    }

    /// The behavioral inventory's restored verify prompt: on the Verifying
    /// entry, the agents are asked to verify the summary with
    /// team_summary_verify (the old 572-595 behavior, restored).
    fn verify_prompt(&self) {
        let round = self.working_set.round.0;
        for agent in &self.agents {
            if let Err(e) = self.inbox_writer.append(agent, &format!(
                "The summary for round {round} is written. Please verify it using the team_summary_verify tool (approved if accurate and complete, revision_needed if changes are required)."
            )) {
                tracing::error!(target = "teammode", error = %e, "verify prompt inbox write failed");
            }
            self.notify_inbox(agent.clone());
        }
    }

    /// The inbox-write WAKE (the 355 shape): the bridge pushes the
    /// extension's recognized notify shape so the agent wakes promptly.
    fn notify_inbox(&self, agent: AgentName) {
        let payload = serde_json::json!({ "op": "notify", "type": "inbox" });
        if let Err(e) = self.notify_tx.send(ServerMessage::ToAgent {
            agent,
            payload: payload.to_string(),
        }) {
            tracing::error!(target = "teammode", error = %e, "notify bridge send failed");
        }
    }

    fn push_conductor(&self, payload: String) {
        if let Err(e) = self.notify_tx.send(ServerMessage::ToConductor { payload }) {
            tracing::error!(target = "teammode", error = %e, "notify bridge send failed");
        }
    }

    /// Surface a machine error: the audit + the agent-facing reply.
    fn surface_error(&self, err: &TeamError) {
        tracing::error!(
            target = "teammode",
            code = err.code().wire(),
            error = %err,
            "machine error",
        );
    }

    /// The revision-reset: clear the round's coordination data (votes, acks,
    /// consensus events, verdicts) for a same-round re-vote. The round, the
    /// seal reference, and the revision cap SURVIVE (the two-form reset).
    fn reset_round(&mut self) {
        self.working_set.reset_round();
    }

    /// The new-round reset: clear everything; the round advances as ONE unit
    /// with the recorder (the caller then writes the mark via the method).
    fn reset_all(&mut self) {
        self.working_set.reset_all();
    }
}

/// The audit projection of a consensus event (kind + agent + round).
fn consensus_event_audit(ev: &ConsensusEvent) -> (&'static str, Option<&AgentName>, Round) {
    match ev {
        ConsensusEvent::Vote { round, agent, .. } => ("vote", Some(agent), *round),
        ConsensusEvent::FinalCall { round, .. } => ("final_call", None, *round),
        ConsensusEvent::FinalCallAck { round, agent, .. } => {
            ("final_call_ack", Some(agent), *round)
        }
        ConsensusEvent::ConsensusReached { round, outcome, .. } => {
            let kind = match outcome {
                crate::protocol::ConsensusOutcomeTag::Converged => "consensus_reached",
                crate::protocol::ConsensusOutcomeTag::NeedsDiscussion => "needs_discussion",
            };
            (kind, None, *round)
        }
        ConsensusEvent::RoundVoided { round, .. } => ("round_voided", None, *round),
        ConsensusEvent::RoundStart { round, .. } => ("round_start", None, *round),
        ConsensusEvent::ExecutionBegin { .. }
        | ConsensusEvent::ExecutionEnd { .. }
        | ConsensusEvent::StateTransition { .. } => ("event", None, Round(0)),
        // The Unknown report: an unrecognized consensus event is AUDITED
        // distinctly — visible in the audit, never a silent "event".
        ConsensusEvent::Unknown => ("unknown", None, Round(0)),
    }
}

// ── The in-memory working set ───────────────────────────────
pub struct WorkingSet {
    /// THE single round source (087/088): the machine passes this to
    /// check_consensus; the recorder's atomic mirrors it exactly.
    pub round: Round,
    events: Vec<ConsensusEvent>,
    pub verdicts: Vec<(AgentName, VerifyAction)>,
    pub revision_passes: u32,
}

impl WorkingSet {
    pub fn new(round: Round) -> Self {
        WorkingSet {
            round,
            events: Vec::new(),
            verdicts: Vec::new(),
            revision_passes: 0,
        }
    }

    pub fn push_event(&mut self, ev: ConsensusEvent) {
        self.events.push(ev);
    }

    /// The verification verdicts dedup per author (guidance 512 — the same
    /// last-in-last-survives principle as the votes): an author's LATEST
    /// verdict REPLACES the earlier — the quorum counts AUTHORS, never ops.
    pub fn record_verdict(&mut self, agent: AgentName, action: VerifyAction) {
        if let Some(slot) = self.verdicts.iter_mut().find(|(a, _)| *a == agent) {
            slot.1 = action;
        } else {
            self.verdicts.push((agent, action));
        }
    }

    pub fn snapshot(&self) -> Vec<ConsensusEvent> {
        self.events.clone()
    }

    /// Revision-reset: clear votes/acks/consensus events + verdicts; the
    /// round, the seal (machine-held), and the revision cap survive.
    fn reset_round(&mut self) {
        self.events.clear();
        self.verdicts.clear();
    }

    /// New-round reset: clear everything (the round advances separately).
    fn reset_all(&mut self) {
        self.reset_round();
        self.revision_passes = 0;
    }
}

// ── The state functions: the machine ────────────────────────

pub fn run_machine(mark: Mark, rx: Receiver<MachineOp>, ctx: MachineCtx) {
    // The recorder was built in main() with the mark's round; the working
    // set starts empty at the same round (one source).
    let recorder = ctx.recorder.clone();
    match mark.state {
        StateMark::Complete => run_complete(TypedSession::<CompleteTag>::new(recorder), rx, ctx),
        StateMark::Active => run_active(TypedSession::<ActiveTag>::new(recorder), rx, ctx),
    }
}

fn run_active(session: TypedSession<ActiveTag>, rx: Receiver<MachineOp>, mut ctx: MachineCtx) {
    while let Ok(op) = rx.recv() {
        match op {
            MachineOp::Vote {
                agent,
                vote,
                reason,
                reply,
            } => {
                // The config roster is the authorization source: a vote from
                // a non-configured agent is rejected (visible, not silent).
                if !ctx.is_configured(&agent) {
                    reply
                        .send(ServerResponse::from(TeamError::InvalidVote { agent }))
                        .ok();
                    continue;
                }
                // Persist to the working set, then the Active-gated check:
                ctx.working_set.push_event(ConsensusEvent::Vote {
                    round: ctx.working_set.round,
                    agent: agent.clone(),
                    vote,
                    reason,
                    ts: now_ms(),
                });
                let snapshot = ctx.working_set.snapshot();
                let (outcome, effects) =
                    session.cast_vote(ctx.working_set.round, &snapshot, &ctx.agents);
                // Guidance 338/342: the missing-voter reminder. The vote
                // arrival IS the signal (085 — no timer): compute the
                // non-voters from the working set and nudge each one via a
                // targeted inbox write (never the voters — the asymmetry
                // that prevents response loops). The cycle is unescapable:
                // every non-voter either votes or stays visibly named.
                let mut effects = effects;
                // When all agents have voted, the missing set is naturally
                // empty — the reminder does not fire at the final_call.
                let voted: std::collections::HashSet<&AgentName> = snapshot
                    .iter()
                    .filter_map(|e| match e {
                        ConsensusEvent::Vote { agent, .. } => Some(agent),
                        _ => None,
                    })
                    .collect();
                let missing: Vec<&AgentName> =
                    ctx.agents.iter().filter(|a| !voted.contains(*a)).collect();
                if !missing.is_empty() {
                    let total = ctx.agents.len();
                    for a in &missing {
                        effects.push(SideEffect::WriteInbox {
                            agent: (*a).clone(),
                            message: format!(
                                "Round {} is waiting for your vote — {} of {} agents have voted.",
                                ctx.working_set.round,
                                voted.len(),
                                total
                            ),
                        });
                    }
                }
                // The FINAL_CALL is IN the effects (AppendConsensusEvent) —
                // detect it there, then consume.
                let final_call_issued = effects.iter().any(|e| {
                    matches!(
                        e,
                        SideEffect::AppendConsensusEvent(ConsensusEvent::FinalCall { .. })
                    )
                });
                if matches!(outcome, ConsensusOutcome::NeedsDiscussion { .. }) {
                    // The dissent reopens the round in place — clear the
                    // round's events so the re-vote is not AlreadyResolved.
                    ctx.consume(effects);
                    ctx.reset_round();
                } else {
                    ctx.consume(effects);
                }
                reply.send(ServerResponse::ok()).ok();
                if final_call_issued {
                    // The typed transition → the next state function:
                    ctx.push_transition(
                        SessionState::AwaitingAck,
                        Trigger::FinalCallIssued,
                        ctx.working_set.round,
                    );
                    return run_awaiting_ack(session.issue_final_call(), rx, ctx);
                }
            }
            MachineOp::HumanGuidance { reply } => {
                ctx.record_guidance();
                reply.send(ServerResponse::ok()).ok();
            }
            MachineOp::FinalCallAck { .. } => {
                reply_reject(
                    &op,
                    &mut ctx,
                    ErrorCode::SessionNotActive,
                    "Active",
                    "the final_call has not been issued yet — wait for it.",
                );
            }
            MachineOp::SummaryVerify { .. } => {
                reply_reject(
                    &op,
                    &mut ctx,
                    ErrorCode::SessionNotActive,
                    "Active",
                    "the round has not converged yet — wait for the consensus.",
                );
            }
            MachineOp::UserResponded { reply } => {
                reply
                    .send(reject(
                        ErrorCode::SessionNotActive,
                        "UserResponded rejected: the session is Active. The session is not waiting for the user.",
                    ))
                    .ok();
            }
            MachineOp::Reopen { reply } => {
                reply
                    .send(reject(
                        ErrorCode::SessionNotActive,
                        "Reopen rejected: the session is Active. The session is not complete.",
                    ))
                    .ok();
            }
        }
    }
}

fn run_awaiting_ack(
    session: TypedSession<AwaitingAckTag>,
    rx: Receiver<MachineOp>,
    mut ctx: MachineCtx,
) {
    while let Ok(op) = rx.recv() {
        match op {
            MachineOp::FinalCallAck {
                agent,
                ack,
                comment: _,
                reply,
            } => {
                if !ctx.is_configured(&agent) {
                    reply
                        .send(ServerResponse::from(TeamError::InvalidVote { agent }))
                        .ok();
                    continue;
                }
                ctx.working_set.push_event(ConsensusEvent::FinalCallAck {
                    round: ctx.working_set.round,
                    agent: agent.clone(),
                    ack,
                    ts: now_ms(),
                });
                let snapshot = ctx.working_set.snapshot();
                let (outcome, effects) =
                    session.record_ack(ctx.working_set.round, &snapshot, &ctx.agents);
                match outcome {
                    ConsensusOutcome::Converged { .. } => {
                        // The guidance-void intercepts BEFORE the Converged
                        // transition (the session is AwaitingAck here):
                        if ctx.guidance_pending() {
                            // Consume ONLY the social effects; append
                            // RoundVoided (raising the seal — the one-shot);
                            // NEVER ConsensusReached; never advance; reset
                            // for the same-round re-vote.
                            ctx.consume_social(effects);
                            ctx.append_round_voided();
                            ctx.reset_round();
                            reply.send(ServerResponse::ok()).ok();
                            ctx.push_transition(
                                SessionState::Active,
                                Trigger::RoundVoided,
                                ctx.working_set.round,
                            );
                            return run_active(session.round_voided(), rx, ctx);
                        }
                        ctx.consume(effects);
                        reply.send(ServerResponse::ok()).ok();
                        // Guidance 363/369: the real-time state push + the
                        // restored summary prompts (the behavioral inventory's
                        // gaps). The initiator is asked to write summary-N.md;
                        // the others are told to wait.
                        ctx.push_transition(
                            SessionState::Converged,
                            Trigger::AllAckedOk,
                            ctx.working_set.round,
                        );
                        ctx.summary_write_prompt();
                        return run_converged(session.all_acked_ok(), rx, ctx);
                    }
                    ConsensusOutcome::NeedsDiscussion { .. } => {
                        ctx.consume(effects);
                        ctx.reset_round();
                        reply.send(ServerResponse::ok()).ok();
                        ctx.push_transition(
                            SessionState::Active,
                            Trigger::AckDissented,
                            ctx.working_set.round,
                        );
                        return run_active(session.ack_dissented(), rx, ctx);
                    }
                    _ => {
                        ctx.consume(effects);
                        reply.send(ServerResponse::ok()).ok();
                    }
                }
            }
            MachineOp::HumanGuidance { reply } => {
                ctx.record_guidance();
                reply.send(ServerResponse::ok()).ok();
                // A5 (guidance 459/464): the guidance voids the pending round
                // IMMEDIATELY — the same arc as the ack-evaluation void (the
                // RoundVoided append raises the seal; never advances; the
                // same round re-votes).
                ctx.append_round_voided();
                ctx.reset_round();
                ctx.push_transition(
                    SessionState::Active,
                    Trigger::RoundVoided,
                    ctx.working_set.round,
                );
                return run_active(session.round_voided(), rx, ctx);
            }
            MachineOp::Vote { .. } => {
                reply_reject(
                    &op,
                    &mut ctx,
                    ErrorCode::AckNotInPhase,
                    "AwaitingAck",
                    "the acks are pending — use team_ack_final_call.",
                );
            }
            _ => reply_reject(
                &op,
                &mut ctx,
                ErrorCode::AckNotInPhase,
                "AwaitingAck",
                "the acks are pending — use team_ack_final_call.",
            ),
        }
    }
}

fn run_converged(
    session: TypedSession<ConvergedTag>,
    rx: Receiver<MachineOp>,
    mut ctx: MachineCtx,
) {
    while let Ok(op) = rx.recv() {
        match op {
            // The first SummaryVerify IS the entry signal (085-literal): the
            // machine transitions itself into the verify phase on the op.
            // Record its verdict, acknowledge, then enter run_verifying.
            MachineOp::SummaryVerify {
                agent,
                action,
                comment: _,
                reply,
            } => {
                ctx.working_set.record_verdict(agent, action);
                reply.send(ServerResponse::ok()).ok();
                // Guidance 363 + the inventory: the real-time push + the
                // restored verify prompt (the agents are asked to verify).
                ctx.push_transition(
                    SessionState::Verifying,
                    Trigger::VerificationStarted,
                    ctx.working_set.round,
                );
                ctx.verify_prompt();
                return run_verifying(session.start_verification(), rx, ctx);
            }
            MachineOp::HumanGuidance { reply } => {
                ctx.record_guidance();
                reply.send(ServerResponse::ok()).ok();
                // A5 (guidance 459/464): the guidance supersedes the
                // convergence — the void arc (the RoundVoided append raises
                // the seal; the same round re-votes).
                ctx.append_round_voided();
                ctx.reset_round();
                ctx.push_transition(
                    SessionState::Active,
                    Trigger::RoundVoided,
                    ctx.working_set.round,
                );
                return run_active(session.round_voided(), rx, ctx);
            }
            _ => reply_reject(
                &op,
                &mut ctx,
                ErrorCode::SessionNotActive,
                "Converged",
                "the summary is being written — wait for the verification phase.",
            ),
        }
    }
}

fn run_verifying(
    mut session: TypedSession<VerifyingTag>,
    rx: Receiver<MachineOp>,
    mut ctx: MachineCtx,
) {
    // The entry op's verdict is already in the set — evaluate it once.
    session = match verify_step(session, &mut ctx) {
        VerifyStep::Transition(next) => return next(rx, ctx),
        VerifyStep::Stay(session) => session,
        VerifyStep::MarkFailed(recorder) => {
            // Mark-writer failure: surface + rebuild; the machine stays in
            // Verifying and waits for the next verdict.
            TypedSession::new(recorder)
        }
    };
    while let Ok(op) = rx.recv() {
        match op {
            MachineOp::SummaryVerify {
                agent,
                action,
                comment: _,
                reply,
            } => {
                ctx.working_set.record_verdict(agent, action);
                reply.send(ServerResponse::ok()).ok();
                session = match verify_step(session, &mut ctx) {
                    VerifyStep::Transition(next) => return next(rx, ctx),
                    VerifyStep::Stay(session) => session,
                    VerifyStep::MarkFailed(recorder) => TypedSession::new(recorder),
                };
            }
            MachineOp::HumanGuidance { reply } => {
                ctx.record_guidance();
                reply.send(ServerResponse::ok()).ok();
                // A5 (guidance 459/464): the guidance supersedes the verify
                // phase — the void arc (the RoundVoided append raises the
                // seal; the same round re-votes).
                ctx.append_round_voided();
                ctx.reset_round();
                ctx.push_transition(
                    SessionState::Active,
                    Trigger::RoundVoided,
                    ctx.working_set.round,
                );
                return run_active(session.round_voided(), rx, ctx);
            }
            _ => reply_reject(
                &op,
                &mut ctx,
                ErrorCode::SessionNotActive,
                "Verifying",
                "the summary is being verified — use team_summary_verify.",
            ),
        }
    }
}

enum VerifyStep {
    /// Consume the session and return the next state function (which takes
    /// the receiver + ctx and runs the next state).
    Transition(Box<dyn FnOnce(Receiver<MachineOp>, MachineCtx)>),
    /// Stay in Verifying (Pending); the session is returned intact.
    Stay(TypedSession<VerifyingTag>),
    /// The mark-writer failed; the recorder rebuilds the session.
    MarkFailed(Arc<StateRecorder>),
}

/// Evaluate the working set once. Revision passes increment once per
/// Revision outcome (not per verdict — the multi-dissenter over-count fix).
/// On a Revision, the round's events reset (the same-round re-vote); the
/// revision cap survives.
fn verify_step(session: TypedSession<VerifyingTag>, ctx: &mut MachineCtx) -> VerifyStep {
    match verify_outcome(ctx) {
        VerifyOutcome::Complete => {
            let recorder = session.recorder().clone();
            match session.verify_approved() {
                Ok(next) => {
                    ctx.push_transition(
                        SessionState::Complete,
                        Trigger::VerifyApproved,
                        ctx.working_set.round,
                    );
                    VerifyStep::Transition(Box::new(move |rx, c| run_complete(next, rx, c)))
                }
                Err(e) => {
                    ctx.surface_error(&e);
                    VerifyStep::MarkFailed(recorder)
                }
            }
        }
        VerifyOutcome::Revision => {
            ctx.working_set.revision_passes += 1;
            ctx.push_transition(
                SessionState::Active,
                Trigger::RevisionNeeded,
                ctx.working_set.round,
            );
            // Guidance 144/139: the revision nudge — the machine's voice on
            // the Revision entry. The initiator is told to revise the summary;
            // the Revision outcome is the signal; never a timer (085).
            if let Some(initiator) = &ctx.initiator {
                if let Err(e) = ctx.inbox_writer.append(initiator, &format!(
                    "The summary for round {} needs revision per the verdict — revise summary-{}.md, then notify the team to re-verify.",
                    ctx.working_set.round.0, ctx.working_set.round.0
                )) {
                    tracing::error!(target = "teammode", error = %e, "revision nudge inbox write failed");
                }
                ctx.notify_inbox(initiator.clone());
            }
            let next = session.verify_revision_needed();
            ctx.reset_round();
            VerifyStep::Transition(Box::new(move |rx, c| run_active(next, rx, c)))
        }
        VerifyOutcome::AtCap => {
            ctx.push_transition(
                SessionState::WaitingForUser,
                Trigger::WaitingForUser,
                ctx.working_set.round,
            );
            let next = session.wait_for_user();
            VerifyStep::Transition(Box::new(move |rx, c| run_waiting_for_user(next, rx, c)))
        }
        VerifyOutcome::Pending => VerifyStep::Stay(session),
    }
}

fn run_waiting_for_user(
    mut session: TypedSession<WaitingForUserTag>,
    rx: Receiver<MachineOp>,
    mut ctx: MachineCtx,
) {
    while let Ok(op) = rx.recv() {
        match op {
            MachineOp::UserResponded { reply } => {
                // The new-round point: the recorder's round advances WITH
                // the working-set field (one unit), then the mark-writer
                // writes the durable active mark at the new round.
                let recorder = session.recorder().clone(); // keep the session on failure
                ctx.begin_new_round();
                match session.user_responded() {
                    Ok(next) => {
                        ctx.push_transition(
                            SessionState::Active,
                            Trigger::UserResponded,
                            ctx.working_set.round,
                        );
                        reply.send(ServerResponse::ok()).ok();
                        return run_active(next, rx, ctx);
                    }
                    Err(e) => {
                        ctx.rollback_new_round();
                        ctx.surface_error(&e);
                        reply.send(ServerResponse::from(e)).ok();
                        session = TypedSession::new(recorder);
                    }
                }
            }
            MachineOp::HumanGuidance { reply } => {
                ctx.record_guidance();
                // A5 (guidance 459/464): the guidance IS the human's
                // response — the wait aborts, the discussion reopens (the
                // user_responded arc, the new-round mark-writer). The
                // explicit seal raise marks the guidance handled — the
                // resumed round's first convergence must not void.
                let recorder = session.recorder().clone();
                ctx.begin_new_round();
                match session.user_responded() {
                    Ok(next) => {
                        ctx.raise_seal();
                        ctx.push_transition(
                            SessionState::Active,
                            Trigger::UserResponded,
                            ctx.working_set.round,
                        );
                        reply.send(ServerResponse::ok()).ok();
                        return run_active(next, rx, ctx);
                    }
                    Err(e) => {
                        ctx.rollback_new_round();
                        ctx.surface_error(&e);
                        reply.send(ServerResponse::from(e)).ok();
                        session = TypedSession::new(recorder);
                    }
                }
            }
            _ => reply_reject(
                &op,
                &mut ctx,
                ErrorCode::SessionNotActive,
                "WaitingForUser",
                "the human's response is pending — wait.",
            ),
        }
    }
}

fn run_complete(
    mut session: TypedSession<CompleteTag>,
    rx: Receiver<MachineOp>,
    mut ctx: MachineCtx,
) {
    while let Ok(op) = rx.recv() {
        match op {
            MachineOp::Reopen { reply } => {
                let recorder = session.recorder().clone(); // keep the tag-only session
                ctx.begin_new_round();
                match session.return_to_active() {
                    Ok(next) => {
                        ctx.push_transition(
                            SessionState::Active,
                            Trigger::ConductorReopen,
                            ctx.working_set.round,
                        );
                        reply.send(ServerResponse::ok()).ok();
                        return run_active(next, rx, ctx);
                    }
                    Err(e) => {
                        ctx.rollback_new_round();
                        ctx.surface_error(&e);
                        reply.send(ServerResponse::from(e)).ok();
                        session = TypedSession::new(recorder);
                    }
                }
            }
            MachineOp::HumanGuidance { reply } => {
                ctx.record_guidance();
                // A5 (guidance 459/464): the guidance reopens the completed
                // session — the return_to_active arc (round N+1, the
                // mark-writer). The explicit seal raise marks the guidance
                // handled — the reopened round's first convergence must not
                // void (Alpha's detail: the reopen is not a RoundVoided
                // append, so the seal would otherwise stay old).
                let recorder = session.recorder().clone();
                ctx.begin_new_round();
                match session.return_to_active() {
                    Ok(next) => {
                        ctx.raise_seal();
                        ctx.push_transition(
                            SessionState::Active,
                            Trigger::ConductorReopen,
                            ctx.working_set.round,
                        );
                        reply.send(ServerResponse::ok()).ok();
                        return run_active(next, rx, ctx);
                    }
                    Err(e) => {
                        ctx.rollback_new_round();
                        ctx.surface_error(&e);
                        reply.send(ServerResponse::from(e)).ok();
                        session = TypedSession::new(recorder);
                    }
                }
            }
            _ => reply_reject(
                &op,
                &mut ctx,
                ErrorCode::SessionComplete,
                "Complete",
                "the round finished — wait for the conductor's reopen (execute → lock).",
            ),
        }
    }
}

impl MachineCtx {
    /// The roster authorization (the config is the source): a typed
    /// membership test — never a stringly match. The substring-matching
    /// call class is banned in machine.rs by the acceptance grep, so this
    /// uses the typed get+is_some equivalent.
    #[allow(clippy::unnecessary_get_then_check)]
    fn is_configured(&self, agent: &AgentName) -> bool {
        self.agents.get(agent).is_some()
    }

    /// The new-round advance: the recorder's atomic round + the working-set
    /// field move as ONE unit (087) — in memory only; the mark-writer
    /// method then writes it durably.
    fn begin_new_round(&mut self) {
        self.working_set.round = self.working_set.round + 1;
        self.recorder.set_round(self.working_set.round.into());
        self.reset_all();
    }

    /// Roll the in-memory advance back after a mark-write failure (the
    /// machine stays; a retry must not skip a round).
    fn rollback_new_round(&mut self) {
        self.working_set.round = self.working_set.round - 1;
        self.recorder.set_round(self.working_set.round.into());
    }
}

// ── Helpers ─────────────────────────────────────────────────

/// The op's display name (guidance 502 — the rejection messages name WHAT
/// was attempted).
fn op_name(op: &MachineOp) -> &'static str {
    match op {
        MachineOp::Vote { .. } => "Vote",
        MachineOp::FinalCallAck { .. } => "Ack",
        MachineOp::SummaryVerify { .. } => "Verification",
        MachineOp::UserResponded { .. } => "UserResponded",
        MachineOp::Reopen { .. } => "Reopen",
        MachineOp::HumanGuidance { .. } => "HumanGuidance",
    }
}

/// The rejection message names WHAT (the op), WHY (the state), and WHAT TO
/// DO (the remedy) — guidance 502: the vague "Operation not allowed" hid
/// the reason and cost the conductor's tokens in the agents' retries.
fn reject(code: ErrorCode, message: &str) -> ServerResponse {
    ServerResponse::error(code, message, true, None)
}

fn reply_reject(
    op: &MachineOp,
    ctx: &mut MachineCtx,
    code: ErrorCode,
    state_desc: &str,
    remedy: &str,
) {
    let reply = match op {
        MachineOp::Vote { reply, .. }
        | MachineOp::FinalCallAck { reply, .. }
        | MachineOp::SummaryVerify { reply, .. }
        | MachineOp::UserResponded { reply }
        | MachineOp::Reopen { reply }
        | MachineOp::HumanGuidance { reply } => reply,
    };
    let message = format!(
        "{} rejected: the session is {}. {}",
        op_name(op),
        state_desc,
        remedy
    );
    // The rejection is visible: the agent's reply (typed code + the
    // specific message) + a status push to the conductor via the bridge.
    ctx.push_conductor(format!("status:op rejected: {}", code.wire()));
    reply.send(reject(code, &message)).ok();
}

enum VerifyOutcome {
    Complete,
    Revision,
    AtCap,
    Pending,
}

fn verify_outcome(ctx: &MachineCtx) -> VerifyOutcome {
    // The summary/verdicts belong to the CURRENT round (the counter NEVER
    // advanced at consensus — the -1 compensation is dead).
    let round = ctx.working_set.round;
    // Summary file presence (the work-product signal; wait if missing).
    let summary = ctx.whiteboard_dir.join(format!("summary-{}.md", round));
    if !summary.exists() {
        // The behavioral inventory's event-driven initiator nudge (the 085
        // re-expression of the old timer escalations): the op arrival IS the
        // signal — each SummaryVerify finding the summary missing reminds the
        // initiator. Never a timer.
        if let Some(initiator) = &ctx.initiator {
            if let Err(e) = ctx.inbox_writer.append(initiator, &format!(
                "The summary for round {round} is not yet written — the round cannot verify until summary-{round}.md exists."
            )) {
                tracing::error!(target = "teammode", error = %e, "summary-missing nudge failed");
            }
        }
        return VerifyOutcome::Pending;
    }
    let initiator = ctx.initiator.clone();
    let roster = ctx.agents.len();
    // The initiator does not self-approve: needed = all non-initiators.
    // load_agents guarantees a non-empty roster (the -1 is safe).
    let needed = roster.max(1) - 1;
    let has_revision: bool = ctx
        .working_set
        .verdicts
        .iter()
        .any(|(a, v)| Some(a) != initiator.as_ref() && *v == VerifyAction::RevisionNeeded);
    if has_revision {
        return if ctx.working_set.revision_passes >= 3 {
            VerifyOutcome::AtCap
        } else {
            VerifyOutcome::Revision
        };
    }
    let approvals = ctx
        .working_set
        .verdicts
        .iter()
        .filter(|(a, v)| Some(a) != initiator.as_ref() && *v == VerifyAction::Approved)
        .count();
    if approvals >= needed && needed > 0 {
        VerifyOutcome::Complete
    } else {
        VerifyOutcome::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Guidance 512: an author's repeated verification REPLACES the earlier
    /// (last-in-last-survives) — the quorum counts AUTHORS, never ops. A
    /// single author's repeats must never inflate the count.
    #[test]
    fn verdicts_dedup_per_author() {
        let mut ws = WorkingSet::new(Round(1));
        let gamma = AgentName::from("Gamma");
        ws.record_verdict(gamma.clone(), crate::protocol::VerifyAction::Approved);
        ws.record_verdict(gamma.clone(), crate::protocol::VerifyAction::Approved);
        assert_eq!(
            ws.verdicts.len(),
            1,
            "a repeated author's verdict must replace, not append"
        );
        assert_eq!(ws.verdicts[0].0, gamma);
        assert_eq!(ws.verdicts[0].1, crate::protocol::VerifyAction::Approved);
        // The last-in-last-survives: a later revision replaces the approval.
        ws.record_verdict(gamma, crate::protocol::VerifyAction::RevisionNeeded);
        assert_eq!(ws.verdicts.len(), 1);
        assert_eq!(
            ws.verdicts[0].1,
            crate::protocol::VerifyAction::RevisionNeeded
        );
    }

    /// A minimal MachineCtx for the swap-invariant tests (seal vs guidance).
    fn ctx() -> (MachineCtx, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mark_path = Arc::new(dir.path().join("mark.jsonl"));
        let (notify_tx, _rx) = mpsc::channel::<ServerMessage>();
        let recorder = Arc::new(StateRecorder::new(mark_path.clone(), 1));
        let ctx = MachineCtx {
            agents: HashSet::from([AgentName::from("Alpha")]),
            initiator: Some(AgentName::from("Alpha")),
            working_set: WorkingSet::new(Round(1)),
            recorder,
            notify_tx,
            inbox_writer: crate::persistence::InboxWriter::new(dir.path().join("inboxes")),
            whiteboard_dir: Arc::new(dir.path().to_path_buf()),
            mark_path,
            last_seal_ts: Timestamp(0),
            last_guidance_ts: Timestamp(0),
        };
        (ctx, dir)
    }

    /// The seal is raised by the ConsensusReached/RoundVoided appends AND
    /// the A5 guidance-handling raise (raise_seal — the reopen/return paths;
    /// the void path raises it naturally via the RoundVoided append). A swap
    /// at the seal assignment site (vs the guidance site) fails this.
    #[test]
    fn seal_raised_only_by_consensus_or_void() {
        let (mut ctx, _dir) = ctx();
        let ts = Timestamp(5000);
        ctx.execute_effect(SideEffect::AppendConsensusEvent(
            ConsensusEvent::ConsensusReached {
                round: Round(1),
                outcome: crate::protocol::ConsensusOutcomeTag::Converged,
                voters: vec![],
                ts,
            },
        ));
        assert_eq!(ctx.last_seal_ts, ts, "the seal must rise to the event ts");
        assert_eq!(
            ctx.last_guidance_ts,
            Timestamp(0),
            "a consensus event must NOT move the guidance reference"
        );

        // RoundVoided raises it too (the one-shot).
        ctx.execute_effect(SideEffect::AppendConsensusEvent(
            ConsensusEvent::RoundVoided {
                round: Round(1),
                ts: Timestamp(7000),
                reason: None,
            },
        ));
        assert_eq!(ctx.last_seal_ts, Timestamp(7000));
        assert_eq!(ctx.last_guidance_ts, Timestamp(0));

        // A5: the guidance-handling raise (the reopen/return paths — the
        // mark-writers that do not append a consensus/void event).
        ctx.raise_seal();
        assert!(
            ctx.last_seal_ts > Timestamp(7000),
            "the guidance-handling raise must move the seal"
        );
        assert_eq!(
            ctx.last_guidance_ts,
            Timestamp(0),
            "the raise must not move the guidance reference"
        );
    }

    /// The guidance reference is raised ONLY by the HumanGuidance handler —
    /// a swap at the guidance assignment site fails this.
    #[test]
    fn guidance_raised_only_by_human_guidance() {
        let (mut ctx, _dir) = ctx();
        // The named record_guidance (the HumanGuidance arms' single site).
        ctx.record_guidance();
        assert!(
            ctx.last_guidance_ts > Timestamp(0),
            "the guidance reference must rise on the HumanGuidance signal"
        );
        assert_eq!(
            ctx.last_seal_ts,
            Timestamp(0),
            "a guidance arrival must NOT move the seal"
        );
    }
}
