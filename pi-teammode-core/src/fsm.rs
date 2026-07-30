/// FSM transition validator for pi-teammode sessions.
///
/// Phase 2: Runtime enum (not type-state) with exhaustive match guard.
/// Event-sourced: derives current state from last StateTransition event in the log.
///
/// Architecture decision (11 rounds adversarial review, unanimous):
/// - Runtime enum over PhantomData<S> type-state: type-state can't survive restart
/// - Event-sourced: FSM gatekeeper, not oracle — event log is single source of truth
/// - String-based from/to in StateTransition events survive enum renames across upgrades

use crate::protocol::ConsensusEvent;

/// Team session states — matches TS TeamState exactly (9 variants).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Forming,
    Active,
    Converged,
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
            SessionState::Verifying, SessionState::Active,
        ],
        SessionState::Converged => &[
            SessionState::Summarizing, SessionState::Verifying,
            SessionState::Active, SessionState::Stopped,
            SessionState::Converged,
        ],
        SessionState::WaitingForUser => &[
            SessionState::Active, SessionState::Stopped, SessionState::WaitingForUser,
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
}
