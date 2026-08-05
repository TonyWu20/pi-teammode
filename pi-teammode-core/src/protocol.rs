use serde::{Deserialize, Serialize};

// ── Semantic Newtypes ───────────────────────────────────────
// Prevents mixing up semantically different String values at compile time.

// ── Semantic newtypes: the clock + the round index ─────────
/// Epoch-millisecond timestamp — the machine's clock domain. Serde-
/// transparent: the wire bytes are the bare integer (the coexistence
/// discipline — the ErrorCode wire() table pattern). Distinguishes a
/// timestamp from any other u64 at the type level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub u64);

impl Timestamp {
    /// The current epoch-ms time (the monotonic clock source).
    pub fn now() -> Self {
        Timestamp(crate::fsm::now_ms_raw())
    }
}

impl From<u64> for Timestamp {
    fn from(v: u64) -> Self {
        Timestamp(v)
    }
}

impl std::fmt::Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A consensus round index — the working set's single round source.
/// Serde-transparent; the wire bytes are the bare integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Round(pub u32);

impl From<u32> for Round {
    fn from(v: u32) -> Self {
        Round(v)
    }
}

impl From<Round> for u32 {
    fn from(r: Round) -> Self {
        r.0
    }
}

impl std::ops::Add<u32> for Round {
    type Output = Round;
    fn add(self, n: u32) -> Round {
        Round(self.0 + n)
    }
}

impl std::ops::Sub<u32> for Round {
    type Output = Round;
    fn sub(self, n: u32) -> Round {
        Round(self.0 - n)
    }
}

impl std::fmt::Display for Round {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Agent identity — prevents passing state name, reason, or path where agent expected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentName(pub String);

impl std::ops::Deref for AgentName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AgentName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for AgentName {
    fn from(s: &str) -> Self {
        AgentName(s.to_string())
    }
}

/// Binary-upgrade-safe state name (from/to in StateTransition).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateName(pub String);

impl std::ops::Deref for StateName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for StateName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for StateName {
    fn from(s: &str) -> Self {
        StateName(s.to_string())
    }
}

/// Actor identity (agent or system) for state transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorName(pub String);

impl std::ops::Deref for ActorName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl ActorName {
    pub fn system() -> Self {
        ActorName("system".into())
    }
}

impl From<&str> for ActorName {
    fn from(s: &str) -> Self {
        ActorName(s.to_string())
    }
}

/// Trigger reason for a state transition — typed taxonomy. Every production
/// transition records a named variant (the why is never lost). Unknown
/// tolerates TS-lifecycle strings during coexistence (parse-only; Rust never
/// writes it). Wire names are snake_case, byte-identical to the legacy strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    FinalCallIssued,
    AllAckedOk,
    AckDissented,
    RoundVoided,
    VerificationStarted,
    RevisionNeeded,
    WaitingForUser,
    VerifyApproved,
    UserResponded,
    ConductorReopen,
    /// Coexistence tolerance for TS-lifecycle triggers. Never produced by
    /// Rust production (no method encodes it).
    #[serde(other)]
    Unknown,
}

impl Trigger {
    /// The wire name (snake_case, the legacy transition-trigger string).
    pub fn as_str(&self) -> &'static str {
        match self {
            Trigger::FinalCallIssued => "final_call_issued",
            Trigger::AllAckedOk => "all_acked_ok",
            Trigger::AckDissented => "ack_dissented",
            Trigger::RoundVoided => "round_voided",
            Trigger::VerificationStarted => "verification_started",
            Trigger::RevisionNeeded => "revision_needed",
            Trigger::WaitingForUser => "waiting_for_user",
            Trigger::VerifyApproved => "verify_approved",
            Trigger::UserResponded => "user_responded",
            Trigger::ConductorReopen => "conductor_reopen",
            Trigger::Unknown => "unknown",
        }
    }
}

/// Serde default for the StateTransition trigger (TS writes without it).
/// Unknown is parse-only — there is no constructor for it.
fn unknown_trigger() -> Trigger {
    Trigger::Unknown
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
        ack: AckType,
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

    /// The extension emits it when the human answers the G8 at-cap deadlock.
    #[serde(rename = "user_responded")]
    UserResponded,

    /// The extension emits it on the conductor's reopen.
    #[serde(rename = "reopen")]
    Reopen,

    /// The extension emits it when NEW conductor guidance arrives (the
    /// guidance-void signal; the machine stamps the arrival time).
    #[serde(rename = "human_guidance")]
    HumanGuidance,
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

/// Ack outcome — kills `ack: String` + eq_ignore_ascii_case at parse time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AckType {
    Ok,
    NeedsDiscussion,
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
    /// The typed handshake (the extension's boot probe): the wire
    /// protocol version. Carried ONLY by get_state; bumped ONLY on
    /// wire-protocol changes. A stale binary (pre-handshake or skewed)
    /// lacks the field — the probe rejects it (round 4, team-msedver6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
}

/// The wire protocol version. Bumped ONLY on wire-protocol changes (new
/// ops, changed payloads, renamed fields). The extension's boot probe
/// requires an exact match — the typed handshake that rejects stale or
/// skewed binaries (the stale store binary answers get_state with ok:true
/// but lacks this field, so it fails the version check).
pub const PROTOCOL_VERSION: u32 = 1;

impl ServerResponse {
    pub fn ok() -> Self {
        ServerResponse {
            ok: true,
            code: None,
            message: None,
            recoverable: None,
            suggestion: None,
            protocol_version: None,
        }
    }

    /// Typed error code — the wire bytes come from `ErrorCode::wire()`.
    pub fn error(
        code: crate::error::ErrorCode,
        message: &str,
        recoverable: bool,
        suggestion: Option<&str>,
    ) -> Self {
        ServerResponse {
            ok: false,
            code: Some(code.wire().to_string()),
            message: Some(message.to_string()),
            recoverable: Some(recoverable),
            suggestion: suggestion.map(|s| s.to_string()),
            protocol_version: None,
        }
    }
}

impl From<crate::TeamError> for ServerResponse {
    fn from(err: crate::TeamError) -> Self {
        ServerResponse::error(
            err.code(),
            &err.to_string(),
            err.recoverable(),
            err.suggestion(),
        )
    }
}

/// Messages the machine pushes to the socket layer — the channel bridge
/// (ONE socket-layer-owned channel; ServerState fans out by agent/conductor).
#[derive(Debug, Clone)]
pub enum ServerMessage {
    /// A push for one agent's subscribed socket (the inbox write notify).
    ToAgent { agent: AgentName, payload: String },
    /// A push for the conductor's socket (status / conductor_notify).
    ToConductor { payload: String },
}

/// Consensus events serialized to JSONL (consensus.jsonl).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConsensusEvent {
    RoundStart {
        round: Round,
        ts: Timestamp,
    },
    Vote {
        round: Round,
        agent: AgentName,
        vote: VoteType,
        reason: Option<String>,
        ts: Timestamp,
    },
    ConsensusReached {
        round: Round,
        outcome: ConsensusOutcomeTag,
        voters: Vec<AgentName>,
        ts: Timestamp,
    },
    /// Legacy event type written by TS fallback. Tolerated, not produced by Rust.
    #[serde(rename = "final_call")]
    FinalCall {
        round: Round,
        ts: Timestamp,
    },
    /// Round 151 (conductor 674): explicit FINAL_CALL acknowledgment. Each
    /// agent replies ok (confirm) or needs_discussion (dissent) to the
    /// FINAL_CALL. Consensus claims only when ALL agents acked ok. The ack
    /// is a FIRST-CLASS event (the RoundVoided lesson: event taxonomy IS
    /// the semantic) — distinct from a re-vote.
    #[serde(rename = "final_call_ack")]
    FinalCallAck {
        round: Round,
        agent: AgentName,
        /// Ok = confirm; NeedsDiscussion = dissent (voids the round).
        ack: AckType,
        ts: Timestamp,
    },
    /// Round 128 (conductor 567, Read C): guidance-void marker. Appended
    /// when new conductor guidance voids an in-flight round. NOT a
    /// ConsensusReached — the round counter holds (re-vote in the SAME
    /// round), unlike a real dissent (ConsensusReached{NeedsDiscussion}
    /// which advances). The reference (consensus_reference_ts) reads it for
    /// the one-shot guarantee.
    #[serde(rename = "round_voided")]
    RoundVoided {
        round: Round,
        ts: Timestamp,
        #[serde(default)]
        reason: Option<String>,
    },
    /// TS execution lifecycle events. Tolerated, not produced by Rust.
    #[serde(rename = "execution_begin")]
    ExecutionBegin {
        agent: AgentName,
        ts: Timestamp,
    },
    #[serde(rename = "execution_end")]
    ExecutionEnd {
        agent: AgentName,
        ts: Timestamp,
    },
    /// State transition event — Phase 2 FSM checkpoint.
    /// from/to are StateName for version tolerance across binary upgrades.
    #[serde(rename = "state_transition")]
    StateTransition {
        from: StateName,
        to: StateName,
        #[serde(default = "unknown_trigger")]
        trigger: Trigger,
        #[serde(default = "ActorName::system")]
        actor: ActorName,
        ts: Timestamp,
    },
    /// Catch-all for any other TS-specific event types.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stale binary (pre-handshake) answers get_state with ok:true
    /// but LACKS the protocol_version field — the extension's boot probe
    /// rejects it (the typed handshake). The payload carries the version
    /// const; the extension requires an exact match.
    #[test]
    fn get_state_protocol_version_shape() {
        let resp = ServerResponse {
            ok: true,
            code: None,
            message: Some("uptime=0ms".to_string()),
            recoverable: None,
            suggestion: None,
            protocol_version: Some(PROTOCOL_VERSION),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(
            json.contains(&format!("\"protocol_version\":{}", PROTOCOL_VERSION)),
            "get_state must carry the protocol_version field: {json}"
        );
        // The other constructors never carry it — a stale response shape
        // is distinguishable from the handshake by the field's absence.
        let ok = serde_json::to_string(&ServerResponse::ok()).unwrap();
        assert!(
            !ok.contains("protocol_version"),
            "ok() must not carry protocol_version: {ok}"
        );
    }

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
        let json = r#"{"op":"vote","agent":"Alpha","vote":"converged","extra_field":123}"#;
        assert!(serde_json::from_str::<ClientMessage>(json).is_err());
    }

    #[test]
    fn deserialize_lifecycle_signals() {
        let json = r#"{"op":"human_guidance"}"#;
        assert!(matches!(
            serde_json::from_str::<ClientMessage>(json).unwrap(),
            ClientMessage::HumanGuidance
        ));
        let json = r#"{"op":"user_responded"}"#;
        assert!(matches!(
            serde_json::from_str::<ClientMessage>(json).unwrap(),
            ClientMessage::UserResponded
        ));
        let json = r#"{"op":"reopen"}"#;
        assert!(matches!(
            serde_json::from_str::<ClientMessage>(json).unwrap(),
            ClientMessage::Reopen
        ));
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
        assert!(
            matches!(event, ConsensusEvent::StateTransition { ref from, ref to, .. } if from.0 == "active" && to.0 == "converged")
        );
    }

    #[test]
    fn state_transition_tolerates_missing_trigger_actor() {
        // TS writes without trigger/actor — must deserialize with defaults
        let json = r#"{"type":"state_transition","from":"active","to":"converged","ts":1000}"#;
        let event: ConsensusEvent = serde_json::from_str(json).unwrap();
        assert!(
            matches!(event, ConsensusEvent::StateTransition { ref from, ref to, ref trigger, ref actor, .. }
            if from.0 == "active" && to.0 == "converged" && trigger == &crate::protocol::Trigger::Unknown && actor.0 == "system")
        );
    }
}

/// Tag stored in ConsensusReached events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsensusOutcomeTag {
    Converged,
    NeedsDiscussion,
}

/// Team session states — the wire/derive representation. The MACHINE is the
/// per-state typed methods (fsm.rs); this enum is the wire boundary and the
/// boot mark's value. Unknown quarantines an unrecognized wire state name
/// (A6): never silently Active.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SessionState {
    Forming,
    Active,
    Converged,
    AwaitingAck,
    WaitingForUser,
    Summarizing,
    Verifying,
    Executing,
    Complete,
    Stopped,
    Unknown(String),
}

impl SessionState {
    /// Wire name. Unknown emits its raw string (display only).
    pub fn name(&self) -> &str {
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
            SessionState::Unknown(raw) => raw,
        }
    }
}

/// Side effects produced by the consensus engine.
/// The dispatch layer (the machine's state functions) executes these,
/// keeping check_consensus() pure.
#[derive(Debug, Clone, PartialEq)]
pub enum SideEffect {
    AppendConsensusEvent(ConsensusEvent),
    /// Inbox delivery to ONE agent (the sender fans out per-agent — no
    /// broadcast sentinels). The state change is NOT an effect: the typed
    /// transition IS the state record (the transition-effect class is dead).
    WriteInbox {
        agent: AgentName,
        message: String,
    },
    UpdateWhiteboardStatus(String),
    NotifyConductor {
        message: String,
    },
}

#[cfg(test)]
mod wire_truth_tests {
    use super::*;

    /// THE WIRE-TRUTH FIXTURES (guidance 290, Beta 114, Alpha 114):
    /// the extension's REAL serialized bytes — captured from index.ts /
    /// team-manager.ts call sites, byte-for-byte as JSON.stringify would
    /// produce them, each with a source citation. A hand-authored fixture
    /// is a hypothesis; these are evidence. A field-name disagreement
    /// between the extension and the parser FAILS these tests.
    const WIRE_TRUTH: [(&str, &str, &str); 5] = [
        // team_vote — index.ts:474-479 — reason is REQUIRED (Type.String),
        // so the real bytes always carry it.
        (
            "vote",
            "index.ts:474-479",
            r#"{"op":"vote","agent":"Alpha","vote":"converged","reason":"Reason for the vote"}"#,
        ),
        // team_ack_final_call — index.ts:509-513 — comment is ALWAYS present
        // (params.comment || "").
        (
            "final_call_ack",
            "index.ts:509-513",
            r#"{"op":"final_call_ack","agent":"Alpha","ack":"ok","comment":""}"#,
        ),
        // team_ack_final_call dissent — index.ts:509-513.
        (
            "final_call_ack_dissent",
            "index.ts:509-513",
            r#"{"op":"final_call_ack","agent":"Beta","ack":"needs_discussion","comment":"Dissenting"}"#,
        ),
        // team_summary_verify — index.ts:570-575 — comment is ALWAYS present.
        (
            "summary_verify",
            "index.ts:570-575",
            r#"{"op":"summary_verify","agent":"Gamma","action":"approved","comment":""}"#,
        ),
        // conductor subscribe — team-manager.ts:2219.
        (
            "subscribe_conductor",
            "team-manager.ts:2219",
            r#"{"op":"subscribe","agent":"conductor"}"#,
        ),
    ];

    /// Every wire-truth fixture parses into the correct typed op — the
    /// machine consumes the extension's real bytes.
    #[test]
    fn real_extension_bytes_parse() {
        for (label, _cite, bytes) in WIRE_TRUTH {
            let msg: ClientMessage =
                serde_json::from_str(bytes).unwrap_or_else(|e| panic!("{label}: {e}: {bytes}"));
            match label {
                "vote" => assert!(matches!(msg, ClientMessage::Vote { .. })),
                "final_call_ack" | "final_call_ack_dissent" => {
                    assert!(matches!(msg, ClientMessage::FinalCallAck { .. }))
                }
                "summary_verify" => assert!(matches!(msg, ClientMessage::SummaryVerify { .. })),
                "subscribe_conductor" => assert!(matches!(msg, ClientMessage::Subscribe { .. })),
                _ => panic!("unknown label {label}"),
            }
        }
    }

    /// The citation-format guard (Beta 120): every wire fixture MUST carry
    /// a source citation naming the extension's real call site — the same
    /// citation discipline as the reachability gate's whitelist. A fixture
    /// without a citation is a hypothesis, not evidence.
    #[test]
    fn wire_fixtures_carry_citations() {
        for (label, cite, _bytes) in WIRE_TRUTH {
            assert!(
                cite.starts_with("index.ts:") || cite.starts_with("team-manager.ts:"),
                "{label}: the citation must name the extension source: {cite}"
            );
            let nums: Vec<&str> = cite
                .split(|c: char| !c.is_ascii_digit())
                .filter(|p| !p.is_empty())
                .collect();
            assert!(
                !nums.is_empty(),
                "{label}: the citation must carry a line number: {cite}"
            );
        }
    }
}
