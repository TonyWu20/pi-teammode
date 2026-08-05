use crate::protocol::{AgentName, StateName};
use thiserror::Error;

/// The typed wire error-code taxonomy. Every code is a variant — no string
/// literals scattered through the machine or the socket layer. The wire
/// bytes (the legacy all-caps codes) live in ONE place: `wire()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    ParseError,
    IoError,
    DiskFull,
    Internal,
    LockPoisoned,
    InvalidVote,
    RoundStale,
    SerializeError,
    EncodingError,
    UnknownOp,
    PayloadTooLarge,
    InvalidTransition,
    InvalidAgent,
    IdentityMismatch,
    NotifyTargetOffline,
    SessionNotActive,
    AckNotInPhase,
    SessionComplete,
    PathTraversal,
    ReplyToMissing,
    ReplyToSelf,
    BrokenLink,
    /// The replyTo edge would create a reply cycle (contract 2c — a cycle
    /// is never a legitimate forward reference).
    ReplyCycle,
    /// The content carries a placeholder-class wikilink (contract 2e —
    /// `...` targets are never valid).
    InvalidWikilink,
}

impl ErrorCode {
    /// The wire bytes (byte-identical to the legacy codes — the extension
    /// matches on them). The parity test asserts this table.
    pub fn wire(self) -> &'static str {
        match self {
            ErrorCode::ParseError => "PARSE_ERROR",
            ErrorCode::IoError => "IO_ERROR",
            ErrorCode::DiskFull => "DISK_FULL",
            ErrorCode::Internal => "INTERNAL",
            ErrorCode::LockPoisoned => "LOCK_POISONED",
            ErrorCode::InvalidVote => "INVALID_VOTE",
            ErrorCode::RoundStale => "ROUND_STALE",
            ErrorCode::SerializeError => "SERIALIZE_ERROR",
            ErrorCode::EncodingError => "ENCODING_ERROR",
            ErrorCode::UnknownOp => "UNKNOWN_OP",
            ErrorCode::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            ErrorCode::InvalidTransition => "INVALID_TRANSITION",
            ErrorCode::InvalidAgent => "INVALID_AGENT",
            ErrorCode::IdentityMismatch => "IDENTITY_MISMATCH",
            ErrorCode::NotifyTargetOffline => "NOTIFY_TARGET_OFFLINE",
            ErrorCode::SessionNotActive => "SESSION_NOT_ACTIVE",
            ErrorCode::AckNotInPhase => "ACK_NOT_IN_PHASE",
            ErrorCode::SessionComplete => "SESSION_COMPLETE",
            ErrorCode::PathTraversal => "PATH_TRAVERSAL",
            ErrorCode::ReplyToMissing => "REPLYTO_MISSING",
            ErrorCode::ReplyToSelf => "REPLYTO_SELF",
            ErrorCode::ReplyCycle => "REPLY_CYCLE",
            ErrorCode::InvalidWikilink => "INVALID_WIKILINK",
            ErrorCode::BrokenLink => "BROKEN_LINK",
        }
    }
}

/// Structured error types for pi-teammode consensus engine.
/// Uses thiserror derive — callers match on variants, binary converts to ServerResponse.
#[derive(Debug, Error)]
pub enum TeamError {
    #[error("Invalid JSON: {0}")]
    ParseError(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Disk full: {0}")]
    DiskFull(String),

    #[error("Internal error: {0}")]
    Internal(String),

    #[error("Mutex poisoned and recovered: {0}")]
    LockPoisoned(String),

    #[error("Invalid vote from unknown agent: {agent}")]
    InvalidVote { agent: AgentName },

    #[error("Round already concluded (round {0})")]
    RoundStale(u32),

    #[error("Serialization error: {0}")]
    SerializeError(String),

    #[error("Encoding error: {0}")]
    EncodingError(String),

    #[error("Operation not implemented in Rust: {op}")]
    UnknownOp { op: String },

    #[error("Payload too large: {size} bytes (max {max})")]
    PayloadTooLarge { size: usize, max: usize },

    #[error("Invalid state transition: {from} → {to}")]
    InvalidTransition { from: StateName, to: StateName },
}

impl TeamError {
    /// The typed error code — the wire bytes come from `ErrorCode::wire()`.
    pub fn code(&self) -> ErrorCode {
        match self {
            TeamError::ParseError(_) => ErrorCode::ParseError,
            TeamError::Io(_) => ErrorCode::IoError,
            TeamError::DiskFull(_) => ErrorCode::DiskFull,
            TeamError::Internal(_) => ErrorCode::Internal,
            TeamError::LockPoisoned(_) => ErrorCode::LockPoisoned,
            TeamError::InvalidVote { .. } => ErrorCode::InvalidVote,
            TeamError::RoundStale(_) => ErrorCode::RoundStale,
            TeamError::SerializeError(_) => ErrorCode::SerializeError,
            TeamError::EncodingError(_) => ErrorCode::EncodingError,
            TeamError::UnknownOp { .. } => ErrorCode::UnknownOp,
            TeamError::PayloadTooLarge { .. } => ErrorCode::PayloadTooLarge,
            TeamError::InvalidTransition { .. } => ErrorCode::InvalidTransition,
        }
    }

    /// Whether the agent can retry this operation.
    pub fn recoverable(&self) -> bool {
        !matches!(
            self,
            TeamError::DiskFull(_) | TeamError::Io(_) | TeamError::SerializeError(_)
        )
    }

    /// Agent-actionable suggestion, or None if escalated to conductor.
    pub fn suggestion(&self) -> Option<&'static str> {
        match self {
            TeamError::ParseError(_) => Some("Check JSON format with 'op' field"),
            TeamError::Io(_) => None,
            TeamError::DiskFull(_) => None,
            TeamError::Internal(_) => Some("Retry. If persists, escalate to conductor."),
            TeamError::LockPoisoned(_) => Some("Internal state recovered. Retry your operation."),
            TeamError::InvalidVote { .. } => Some("Check your agent name matches the session."),
            TeamError::RoundStale(_) => Some("This round already has a consensus decision."),
            TeamError::SerializeError(_) => Some("Internal error. Retry."),
            TeamError::EncodingError(_) => Some("Use valid UTF-8 in your message."),
            TeamError::UnknownOp { .. } => Some("TS fallback will handle this operation."),
            TeamError::PayloadTooLarge { .. } => Some("Reduce your message size."),
            TeamError::InvalidTransition { .. } => {
                Some("This operation is not allowed in the current session state.")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ServerResponse;

    /// The wire byte-parity contract: every typed code's wire bytes match
    /// the legacy all-caps string the extension matches on. One table.
    #[test]
    fn wire_codes_are_byte_identical_to_legacy() {
        assert_eq!(ErrorCode::ParseError.wire(), "PARSE_ERROR");
        assert_eq!(ErrorCode::IoError.wire(), "IO_ERROR");
        assert_eq!(ErrorCode::DiskFull.wire(), "DISK_FULL");
        assert_eq!(ErrorCode::Internal.wire(), "INTERNAL");
        assert_eq!(ErrorCode::LockPoisoned.wire(), "LOCK_POISONED");
        assert_eq!(ErrorCode::InvalidVote.wire(), "INVALID_VOTE");
        assert_eq!(ErrorCode::RoundStale.wire(), "ROUND_STALE");
        assert_eq!(ErrorCode::SerializeError.wire(), "SERIALIZE_ERROR");
        assert_eq!(ErrorCode::EncodingError.wire(), "ENCODING_ERROR");
        assert_eq!(ErrorCode::UnknownOp.wire(), "UNKNOWN_OP");
        assert_eq!(ErrorCode::PayloadTooLarge.wire(), "PAYLOAD_TOO_LARGE");
        assert_eq!(ErrorCode::InvalidTransition.wire(), "INVALID_TRANSITION");
        assert_eq!(ErrorCode::InvalidAgent.wire(), "INVALID_AGENT");
        assert_eq!(ErrorCode::IdentityMismatch.wire(), "IDENTITY_MISMATCH");
        assert_eq!(
            ErrorCode::NotifyTargetOffline.wire(),
            "NOTIFY_TARGET_OFFLINE"
        );
        assert_eq!(ErrorCode::SessionNotActive.wire(), "SESSION_NOT_ACTIVE");
        assert_eq!(ErrorCode::AckNotInPhase.wire(), "ACK_NOT_IN_PHASE");
        assert_eq!(ErrorCode::SessionComplete.wire(), "SESSION_COMPLETE");
        assert_eq!(ErrorCode::PathTraversal.wire(), "PATH_TRAVERSAL");
        assert_eq!(ErrorCode::ReplyToMissing.wire(), "REPLYTO_MISSING");
        assert_eq!(ErrorCode::ReplyToSelf.wire(), "REPLYTO_SELF");
        assert_eq!(ErrorCode::BrokenLink.wire(), "BROKEN_LINK");
        assert_eq!(ErrorCode::ReplyCycle.wire(), "REPLY_CYCLE");
        assert_eq!(ErrorCode::InvalidWikilink.wire(), "INVALID_WIKILINK");
    }

    #[test]
    fn parse_error_is_recoverable() {
        let err =
            TeamError::ParseError(serde_json::from_str::<serde_json::Value>("{").unwrap_err());
        assert!(err.recoverable());
        assert_eq!(err.code().wire(), "PARSE_ERROR");
    }

    #[test]
    fn io_error_is_not_recoverable() {
        let err = TeamError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        assert!(!err.recoverable());
        assert_eq!(err.code().wire(), "IO_ERROR");
    }

    #[test]
    fn lock_poisoned_is_recoverable() {
        let err = TeamError::LockPoisoned("test".into());
        assert!(err.recoverable());
        assert_eq!(err.code().wire(), "LOCK_POISONED");
    }

    #[test]
    fn disk_full_is_not_recoverable() {
        let err = TeamError::DiskFull("no space".into());
        assert!(!err.recoverable());
        assert_eq!(err.code().wire(), "DISK_FULL");
    }

    #[test]
    fn payload_too_large_check() {
        let err = TeamError::PayloadTooLarge {
            max: 10240,
            size: 50000,
        };
        assert_eq!(err.code().wire(), "PAYLOAD_TOO_LARGE");
        assert!(err.recoverable());
        assert!(err.suggestion().unwrap().contains("Reduce"));
    }

    #[test]
    fn invalid_transition_error_contract() {
        // The InvalidTransition error's wire contract (the machine's arcs are
        // enforced by the typed methods; the error surfaces rejections).
        use crate::protocol::StateName;
        let team_err = TeamError::InvalidTransition {
            from: StateName("active".into()),
            to: StateName("complete".into()),
        };
        assert_eq!(team_err.code().wire(), "INVALID_TRANSITION");
        assert!(team_err.recoverable());
        assert!(team_err.suggestion().unwrap().contains("session state"));
        let resp: crate::protocol::ServerResponse = team_err.into();
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("INVALID_TRANSITION"));
    }

    #[test]
    fn error_into_response_produces_valid_json() {
        let err = TeamError::Internal("test".into());
        let resp: ServerResponse = err.into();
        assert!(!resp.ok);
        assert_eq!(resp.code.unwrap(), "INTERNAL");
    }
}
