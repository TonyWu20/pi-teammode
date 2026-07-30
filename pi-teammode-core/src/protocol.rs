use serde::{Deserialize, Serialize};

/// Messages sent by agents to the Rust socket server.
/// Discriminated by the `op` field — matches TS `write.sock` format exactly.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum ClientMessage {
    #[serde(rename = "subscribe")]
    Subscribe { agent: String },

    #[serde(rename = "notify")]
    Notify {
        agent: String,
        #[serde(rename = "type")]
        notify_type: Option<String>,
    },

    #[serde(rename = "vote")]
    Vote {
        agent: String,
        vote: VoteType,
        reason: Option<String>,
    },

    #[serde(rename = "summary_verify")]
    SummaryVerify {
        agent: String,
        action: VerifyAction,
        comment: Option<String>,
    },

    #[serde(rename = "whiteboard_write")]
    WhiteboardWrite {
        section: String,
        content: String,
        agent: String,
    },

    #[serde(rename = "topic_write")]
    TopicWrite {
        path: String,
        content: String,
        reply_to: Option<String>,
        agent: String,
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
        agent: String,
        vote: VoteType,
        reason: Option<String>,
        ts: u64,
    },
    ConsensusReached {
        round: u32,
        outcome: ConsensusOutcomeTag,
        voters: Vec<String>,
        ts: u64,
    },
    /// Legacy event type written by TS fallback. Tolerated, not produced by Rust.
    #[serde(rename = "final_call")]
    FinalCall { round: u32, ts: u64 },
    /// TS execution lifecycle events. Tolerated, not produced by Rust.
    #[serde(rename = "execution_begin")]
    ExecutionBegin { agent: String, ts: u64 },
    #[serde(rename = "execution_end")]
    ExecutionEnd { agent: String, ts: u64 },
    /// State transition event — Phase 2 FSM checkpoint.
    /// from/to are String (not SessionState) for version tolerance across binary upgrades.
    #[serde(rename = "state_transition")]
    StateTransition {
        from: String,
        to: String,
        trigger: String,
        actor: String,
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
        assert!(matches!(event, ConsensusEvent::StateTransition { from, to, .. } if from == "active" && to == "converged"));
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
