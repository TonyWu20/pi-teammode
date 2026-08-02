use serde::{Deserialize, Serialize};

// ── Semantic Newtypes ───────────────────────────────────────
// Prevents mixing up semantically different String values at compile time.

/// Agent identity — prevents passing state name, reason, or path where agent expected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentName(pub String);

impl std::ops::Deref for AgentName {
    type Target = str;
    fn deref(&self) -> &str { &self.0 }
}

impl std::fmt::Display for AgentName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for AgentName {
    fn from(s: &str) -> Self { AgentName(s.to_string()) }
}

/// Binary-upgrade-safe state name (from/to in StateTransition).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateName(pub String);

impl std::ops::Deref for StateName {
    type Target = str;
    fn deref(&self) -> &str { &self.0 }
}

impl std::fmt::Display for StateName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for StateName {
    fn from(s: &str) -> Self { StateName(s.to_string()) }
}

/// Actor identity (agent or system) for state transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorName(pub String);

impl std::ops::Deref for ActorName {
    type Target = str;
    fn deref(&self) -> &str { &self.0 }
}

impl ActorName {
    pub fn system() -> Self { ActorName("system".into()) }
}

impl From<&str> for ActorName {
    fn from(s: &str) -> Self { ActorName(s.to_string()) }
}

/// Trigger reason for a state transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger(pub String);

impl std::ops::Deref for Trigger {
    type Target = str;
    fn deref(&self) -> &str { &self.0 }
}

impl Trigger {
    pub fn unknown() -> Self { Trigger("unknown".into()) }
}

impl From<&str> for Trigger {
    fn from(s: &str) -> Self { Trigger(s.to_string()) }
}

/// Messages sent by agents to the Rust socket server.
/// Discriminated by the `op` field — matches TS `write.sock` format exactly.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum ClientMessage {
    #[serde(rename = "subscribe")]
    Subscribe { agent: AgentName },

    #[serde(rename = "notify")]
    Notify {
        agent: AgentName,
        #[serde(rename = "type")]
        notify_type: Option<String>,
    },

    #[serde(rename = "vote")]
    Vote {
        agent: AgentName,
        vote: VoteType,
        reason: Option<String>,
    },

    /// Round 151 (conductor 674): explicit FINAL_CALL acknowledgment.
    /// Agent replies ok (confirm) or needs_discussion (dissent). Consensus
    /// claims only when ALL agents acked ok.
    #[serde(rename = "final_call_ack")]
    FinalCallAck {
        agent: AgentName,
        ack: String,
        /// TS tool sends `comment` (index.ts:503) — without this field,
        /// deny_unknown_fields rejects every ack with PARSE_ERROR (the
        /// Round 155 false-success bug: tool said ok, server recorded
        /// nothing). Match the payload; the event drops it.
        #[serde(default)]
        comment: Option<String>,
    },

    #[serde(rename = "summary_verify")]
    SummaryVerify {
        agent: AgentName,
        action: VerifyAction,
        comment: Option<String>,
    },

    #[serde(rename = "whiteboard_write")]
    WhiteboardWrite {
        section: String,
        content: String,
        agent: AgentName,
    },

    #[serde(rename = "topic_write")]
    TopicWrite {
        path: String,
        content: String,
        /// TS sends camelCase `replyTo` (index.ts:389).
        /// Wire bug found (Round 31): without the rename, deny_unknown_fields
        /// rejected every real topic_write with PARSE_ERROR.
        #[serde(rename = "replyTo")]
        reply_to: Option<String>,
        agent: AgentName,
    },

    #[serde(rename = "get_state")]
    GetState,
}

/// Vote type — TS sends "converged" or "needs_discussion" as strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoteType {
    Converged,
    NeedsDiscussion,
}

/// Verification action — TS sends "approved" or "revision_needed" as strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyAction {
    Approved,
    RevisionNeeded,
}

/// Response sent back to the agent.
/// Single struct with optional error fields — matches TS `SafeResult<T>`.
#[derive(Debug, Serialize)]
pub struct ServerResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recoverable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

impl ServerResponse {
    pub fn ok() -> Self {
        ServerResponse {
            ok: true,
            code: None,
            message: None,
            recoverable: None,
            suggestion: None,
        }
    }

    pub fn error(code: &str, message: &str, recoverable: bool, suggestion: Option<&str>) -> Self {
        ServerResponse {
            ok: false,
            code: Some(code.to_string()),
            message: Some(message.to_string()),
            recoverable: Some(recoverable),
            suggestion: suggestion.map(|s| s.to_string()),
        }
    }
}

impl From<crate::TeamError> for ServerResponse {
    fn from(err: crate::TeamError) -> Self {
        ServerResponse::error(err.code(), &err.to_string(), err.recoverable(), err.suggestion())
    }
}

/// Consensus events serialized to JSONL (consensus.jsonl).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConsensusEvent {
    RoundStart { round: u32, ts: u64 },
    Vote {
        round: u32,
        agent: AgentName,
        vote: VoteType,
        reason: Option<String>,
        ts: u64,
    },
    ConsensusReached {
        round: u32,
        outcome: ConsensusOutcomeTag,
        voters: Vec<AgentName>,
        ts: u64,
    },
    /// Legacy event type written by TS fallback. Tolerated, not produced by Rust.
    #[serde(rename = "final_call")]
    FinalCall { round: u32, ts: u64 },
    /// Round 151 (conductor 674): explicit FINAL_CALL acknowledgment. Each
    /// agent replies ok (confirm) or needs_discussion (dissent) to the
    /// FINAL_CALL. Consensus claims only when ALL agents acked ok. The ack
    /// is a FIRST-CLASS event (the RoundVoided lesson: event taxonomy IS
    /// the semantic) — distinct from a re-vote.
    #[serde(rename = "final_call_ack")]
    FinalCallAck {
        round: u32,
        agent: AgentName,
        /// "ok" = confirm; "needs_discussion" = dissent (voids the round).
        ack: String,
        ts: u64,
    },
    /// Round 128 (conductor 567, Read C): guidance-void marker. Appended
    /// when new conductor guidance voids an in-flight round. NOT a
    /// ConsensusReached — the round counter holds (re-vote in the SAME
    /// round), unlike a real dissent (ConsensusReached{NeedsDiscussion}
    /// which advances). The reference (consensus_reference_ts) reads it for
    /// the one-shot guarantee.
    #[serde(rename = "round_voided")]
    RoundVoided {
        round: u32,
        ts: u64,
        #[serde(default)]
        reason: Option<String>,
    },
    /// TS execution lifecycle events. Tolerated, not produced by Rust.
    #[serde(rename = "execution_begin")]
    ExecutionBegin { agent: AgentName, ts: u64 },
    #[serde(rename = "execution_end")]
    ExecutionEnd { agent: AgentName, ts: u64 },
    /// State transition event — Phase 2 FSM checkpoint.
    /// from/to are StateName for version tolerance across binary upgrades.
    #[serde(rename = "state_transition")]
    StateTransition {
        from: StateName,
        to: StateName,
        #[serde(default = "Trigger::unknown")]
        trigger: Trigger,
        #[serde(default = "ActorName::system")]
        actor: ActorName,
        ts: u64,
    },
    /// Catch-all for any other TS-specific event types.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_vote_message() {
        let json = r#"{"op":"vote","agent":"Alpha","vote":"converged","reason":"agreed"}"#;
        let msg: ClientMessage = serde_json::from_str(json).unwrap();
        assert!(matches!(msg, ClientMessage::Vote { .. }));
    }

    #[test]
    fn deserialize_rejects_unknown_op() {
        let json = r#"{"op":"nonexistent"}"#;
        assert!(serde_json::from_str::<ClientMessage>(json).is_err());
    }

    #[test]
    fn deserialize_rejects_unknown_field() {
        let json =
            r#"{"op":"vote","agent":"Alpha","vote":"converged","extra_field":123}"#;
        assert!(serde_json::from_str::<ClientMessage>(json).is_err());
    }

    #[test]
    fn final_call_event_deserialized_as_tolerated() {
        let json = r#"{"type":"final_call","round":1,"ts":1000}"#;
        let event: ConsensusEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(event, ConsensusEvent::FinalCall { .. }));
    }

    #[test]
    fn state_transition_deserialized() {
        let json = r#"{"type":"state_transition","from":"active","to":"converged","trigger":"consensus_reached","actor":"system","ts":1000}"#;
        let event: ConsensusEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(event, ConsensusEvent::StateTransition { ref from, ref to, .. } if from.0 == "active" && to.0 == "converged"));
    }

    #[test]
    fn state_transition_tolerates_missing_trigger_actor() {
        // TS writes without trigger/actor — must deserialize with defaults
        let json = r#"{"type":"state_transition","from":"active","to":"converged","ts":1000}"#;
        let event: ConsensusEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(event, ConsensusEvent::StateTransition { ref from, ref to, ref trigger, ref actor, .. }
            if from.0 == "active" && to.0 == "converged" && trigger.0 == "unknown" && actor.0 == "system"));
    }
}

/// Tag stored in ConsensusReached events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsensusOutcomeTag {
    Converged,
    NeedsDiscussion,
}

/// Side effects produced by the consensus engine.
/// The dispatch layer executes these, keeping check_consensus() pure.
#[derive(Debug, Clone, PartialEq)]
pub enum SideEffect {
    AppendConsensusEvent(ConsensusEvent),
    SetTeamState { new_state: String },
    WriteInbox { agent: String, message: String },
    UpdateWhiteboardStatus(String),
    NotifyConductor { message: String },
}
