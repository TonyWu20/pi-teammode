use thiserror::Error;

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
    InvalidVote { agent: String },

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
    InvalidTransition { from: String, to: String },
}

impl TeamError {
    /// Error code string for wire protocol (ServerResponse.code).
    pub fn code(&self) -> &'static str {
        match self {
            TeamError::ParseError(_) => "PARSE_ERROR",
            TeamError::Io(_) => "IO_ERROR",
            TeamError::DiskFull(_) => "DISK_FULL",
            TeamError::Internal(_) => "INTERNAL",
            TeamError::LockPoisoned(_) => "LOCK_POISONED",
            TeamError::InvalidVote { .. } => "INVALID_VOTE",
            TeamError::RoundStale(_) => "ROUND_STALE",
            TeamError::SerializeError(_) => "SERIALIZE_ERROR",
            TeamError::EncodingError(_) => "ENCODING_ERROR",
            TeamError::UnknownOp { .. } => "UNKNOWN_OP",
            TeamError::PayloadTooLarge { .. } => "PAYLOAD_TOO_LARGE",
            TeamError::InvalidTransition { .. } => "INVALID_TRANSITION",
        }
    }

    /// Whether the agent can retry this operation.
    pub fn recoverable(&self) -> bool {
        match self {
            TeamError::DiskFull(_) | TeamError::Io(_) => false,
            TeamError::SerializeError(_) => false,
            _ => true,
        }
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
            TeamError::InvalidTransition { .. } => Some("This operation is not allowed in the current session state."),
        }
    }
}

/// Log entry for persistent error audit trail (errors.jsonl).
#[derive(Debug, serde::Serialize)]
pub struct ErrorLogEntry {
    pub ts: u64,
    pub code: String,
    pub message: String,
    pub agent: Option<String>,
    pub op: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ServerResponse;

    #[test]
    fn parse_error_is_recoverable() {
        let err = TeamError::ParseError(
            serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
        );
        assert!(err.recoverable());
        assert_eq!(err.code(), "PARSE_ERROR");
    }

    #[test]
    fn io_error_is_not_recoverable() {
        let err = TeamError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        assert!(!err.recoverable());
        assert_eq!(err.code(), "IO_ERROR");
    }

    #[test]
    fn lock_poisoned_is_recoverable() {
        let err = TeamError::LockPoisoned("test".into());
        assert!(err.recoverable());
        assert_eq!(err.code(), "LOCK_POISONED");
    }

    #[test]
    fn disk_full_is_not_recoverable() {
        let err = TeamError::DiskFull("no space".into());
        assert!(!err.recoverable());
        assert_eq!(err.code(), "DISK_FULL");
    }

    #[test]
    fn payload_too_large_check() {
        let err = TeamError::PayloadTooLarge {
            max: 10240,
            size: 50000,
        };
        assert_eq!(err.code(), "PAYLOAD_TOO_LARGE");
        assert!(err.recoverable());
        assert!(err.suggestion().unwrap().contains("Reduce"));
    }

    #[test]
    fn invalid_transition_check() {
        let err = TeamError::InvalidTransition {
            from: "active".into(),
            to: "complete".into(),
        };
        assert_eq!(err.code(), "INVALID_TRANSITION");
        assert!(err.recoverable());
        assert!(err.suggestion().unwrap().contains("session state"));
        assert!(err.to_string().contains("active"));
        assert!(err.to_string().contains("complete"));
    }

    #[test]
    fn error_into_response_produces_valid_json() {
        let err = TeamError::Internal("test".into());
        let resp: ServerResponse = err.into();
        assert!(!resp.ok);
        assert_eq!(resp.code.unwrap(), "INTERNAL");
    }
}

