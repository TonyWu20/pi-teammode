use std::collections::{HashMap, HashSet};

use crate::protocol::{ConsensusEvent, ConsensusOutcomeTag, VoteType};

/// Result of checking consensus from a sequence of events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsensusOutcome {
    /// No change — insufficient votes or no consensus.
    NoChange,
    /// All agents have voted converged — consensus reached.
    Converged { round: u32 },
    /// Dissenting votes detected — needs discussion.
    NeedsDiscussion { round: u32 },
    /// This round already has a ConsensusReached event.
    AlreadyResolved,
}

/// A single agent's vote record.
#[derive(Debug, Clone)]
pub struct VoteRecord {
    pub agent: String,
    pub vote: VoteType,
    pub reason: Option<String>,
    pub ts: u64,
}

/// Compute the current round from events.
/// Round starts at 1. Increments when the latest round has a ConsensusReached event.
pub fn current_round(events: &[ConsensusEvent]) -> u32 {
    let mut max_round = 0u32;
    for event in events {
        if let Some(r) = event_round(event) {
            max_round = max_round.max(r);
        }
    }
    let round_events: Vec<&ConsensusEvent> = events
        .iter()
        .filter(|e| event_round(e) == Some(max_round))
        .collect();
    let has_consensus = round_events
        .iter()
        .any(|e| matches!(e, ConsensusEvent::ConsensusReached { .. }));
    if has_consensus {
        max_round + 1
    } else if max_round == 0 {
        1
    } else {
        max_round
    }
}

fn event_round(event: &ConsensusEvent) -> Option<u32> {
    match event {
        ConsensusEvent::RoundStart { round, .. } => Some(*round),
        ConsensusEvent::Vote { round, .. } => Some(*round),
        ConsensusEvent::ConsensusReached { round, .. } => Some(*round),
        ConsensusEvent::FinalCall { round, .. } => Some(*round),
    ConsensusEvent::ExecutionBegin { .. } => None,
    ConsensusEvent::ExecutionEnd { .. } => None,
    ConsensusEvent::StateTransition { .. } => None,
    ConsensusEvent::Unknown => None,
    }
}

/// Collect votes for a given round, deduped to latest per agent (append-only friendly).
pub fn round_votes(
    events: &[ConsensusEvent],
    round: u32,
    active_agents: &HashSet<String>,
) -> Vec<VoteRecord> {
    let mut latest_per_agent: HashMap<String, VoteRecord> = HashMap::new();
    for event in events {
        if let ConsensusEvent::Vote {
            round: r,
            agent,
            vote,
            reason,
            ts,
        } = event
        {
            if *r == round && active_agents.contains(agent.as_str()) {
                let record = VoteRecord {
                    agent: agent.clone(),
                    vote: *vote,
                    reason: reason.clone(),
                    ts: *ts,
                };
                if let Some(existing) = latest_per_agent.get(agent.as_str()) {
                    if *ts > existing.ts {
                        latest_per_agent.insert(agent.clone(), record);
                    }
                } else {
                    latest_per_agent.insert(agent.clone(), record);
                }
            }
        }
    }
    let mut result: Vec<VoteRecord> = latest_per_agent.into_values().collect();
    result.sort_by_key(|v| v.ts);
    result
}

/// Check whether consensus has been reached for this round already.
pub fn has_consensus_reached(events: &[ConsensusEvent], round: u32) -> bool {
    events
        .iter()
        .any(|e| matches!(e, ConsensusEvent::ConsensusReached { round: r, .. } if *r == round))
}

/// Main consensus check — pure function over events.
/// Returns (outcome, side_effects) — side effects are declared, not executed.
pub fn check_consensus(
    events: &[ConsensusEvent],
    active_agents: &HashSet<String>,
) -> (ConsensusOutcome, Vec<crate::protocol::SideEffect>) {
    let round = current_round(events);
    let total = active_agents.len();

    // Check if the current round already reached consensus
    if has_consensus_reached(events, round) {
        return (ConsensusOutcome::AlreadyResolved, vec![]);
    }

    if total == 0 {
        return (ConsensusOutcome::NoChange, vec![]);
    }

    let votes = round_votes(events, round, active_agents);
    let converged = votes
        .iter()
        .filter(|v| v.vote == VoteType::Converged)
        .count();

    // Wait for all agents to vote before determining outcome
    if votes.len() < total {
        return (ConsensusOutcome::NoChange, vec![]);
    }

    // All agents have voted — determine outcome
    if converged >= total {
        let round_num = round;
        let voters: Vec<String> = votes.iter().map(|v| v.agent.clone()).collect();
        (
            ConsensusOutcome::Converged { round: round_num },
            vec![crate::protocol::SideEffect::AppendConsensusEvent(
                ConsensusEvent::ConsensusReached {
                    round: round_num,
                    outcome: ConsensusOutcomeTag::Converged,
                    voters,
                    ts: now_ms(),
                },
            )],
        )
    } else {
        let round_num = round;
        let voters: Vec<String> = votes.iter().map(|v| v.agent.clone()).collect();
        (
            ConsensusOutcome::NeedsDiscussion { round: round_num },
            vec![crate::protocol::SideEffect::AppendConsensusEvent(
                ConsensusEvent::ConsensusReached {
                    round: round_num,
                    outcome: ConsensusOutcomeTag::NeedsDiscussion,
                    voters,
                    ts: now_ms(),
                },
            )],
        )
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SideEffect;

    fn make_agents(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn vote(round: u32, agent: &str, vote: VoteType, ts: u64) -> ConsensusEvent {
        ConsensusEvent::Vote {
            round,
            agent: agent.to_string(),
            vote,
            reason: None,
            ts,
        }
    }

    fn round_start(round: u32, ts: u64) -> ConsensusEvent {
        ConsensusEvent::RoundStart { round, ts }
    }

    #[test]
    fn all_converged() {
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
            vote(1, "Beta", VoteType::Converged, 3000),
        ];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::Converged { round: 1 });
    }

    #[test]
    fn one_dissent_after_all_vote() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
            vote(1, "Beta", VoteType::NeedsDiscussion, 3000),
            vote(1, "Gamma", VoteType::Converged, 4000),
        ];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::NeedsDiscussion { round: 1 });
    }

    #[test]
    fn partial_votes_no_consensus() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
        ];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn partial_votes_with_dissent_returns_nochange() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::NeedsDiscussion, 2000),
        ];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn already_resolved() {
        // After consensus, check_consensus returns NoChange for next round
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
            vote(1, "Beta", VoteType::Converged, 3000),
            ConsensusEvent::ConsensusReached {
                round: 1,
                outcome: ConsensusOutcomeTag::Converged,
                voters: vec!["Alpha".into(), "Beta".into()],
                ts: 4000,
            },
        ];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn dedup_votes_keeps_latest() {
        let agents = make_agents(&["Alpha"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::NeedsDiscussion, 2000),
            vote(1, "Alpha", VoteType::Converged, 3000),
        ];
        let votes = round_votes(&events, 1, &agents);
        assert_eq!(votes.len(), 1);
        assert_eq!(votes[0].vote, VoteType::Converged);
    }

    #[test]
    fn vote_change_from_dissent_to_converged() {
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::NeedsDiscussion, 2000),
            vote(1, "Beta", VoteType::Converged, 3000),
            vote(1, "Alpha", VoteType::Converged, 4000),
        ];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::Converged { round: 1 });
    }

    #[test]
    fn current_round_increments_after_consensus() {
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
            vote(1, "Beta", VoteType::Converged, 3000),
            ConsensusEvent::ConsensusReached {
                round: 1,
                outcome: ConsensusOutcomeTag::Converged,
                voters: vec!["Alpha".into(), "Beta".into()],
                ts: 4000,
            },
        ];
        assert_eq!(current_round(&events), 2);
    }

    #[test]
    fn single_agent_immediate_consensus() {
        let agents = make_agents(&["Alpha"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
        ];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::Converged { round: 1 });
    }

    #[test]
    fn empty_agent_set() {
        let agents = make_agents(&[]);
        let events = vec![round_start(1, 1000)];
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn multiple_rounds() {
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
            vote(1, "Beta", VoteType::Converged, 3000),
            ConsensusEvent::ConsensusReached {
                round: 1,
                outcome: ConsensusOutcomeTag::Converged,
                voters: vec!["Alpha".into(), "Beta".into()],
                ts: 4000,
            },
            round_start(2, 5000),
            vote(2, "Alpha", VoteType::Converged, 6000),
        ];
        assert_eq!(current_round(&events), 2);
        let (outcome, _) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn round_votes_filters_inactive_agents() {
        let agents = make_agents(&["Alpha"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Stranger", VoteType::Converged, 2000),
        ];
        let votes = round_votes(&events, 1, &agents);
        assert!(votes.is_empty());
    }

    #[test]
    fn concurrent_votes_dont_corrupt() {
        use std::sync::Arc;
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::persistence::EventStore::open(
            dir.path().join("test.jsonl"),
        ).unwrap());
        store.push(round_start(1, 1000));
        let mut handles = vec![];
        for agent in ["Alpha", "Beta", "Gamma"] {
            let store = Arc::clone(&store);
            let agent = agent.to_string();
            handles.push(std::thread::spawn(move || {
                store.push(ConsensusEvent::Vote {
                    round: 1,
                    agent,
                    vote: VoteType::Converged,
                    reason: None,
                    ts: 2000,
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        store.flush().unwrap();
        let store2 = crate::persistence::EventStore::open(dir.path().join("test.jsonl")).unwrap();
        // 1 round_start + 3 votes = 4 events
        assert_eq!(store2.all_events().len(), 4);
    }

    #[test]
    fn full_vote_pipeline_writes_consensus_reached_to_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::persistence::EventStore::open(
            dir.path().join("consensus.jsonl"),
        )
        .unwrap();

        store.push(round_start(1, 1000));
        store.push(vote(1, "Alpha", VoteType::Converged, 2000));
        store.push(vote(1, "Beta", VoteType::Converged, 3000));
        store.flush().unwrap();

        // Check consensus on in-memory events
        let events = store.all_events();
        let agents: HashSet<String> =
            ["Alpha".into(), "Beta".into()].into();
        let (outcome, effects) = check_consensus(&events, &agents);
        assert_eq!(outcome, ConsensusOutcome::Converged { round: 1 });

        // Apply side effect — write ConsensusReached
        for effect in &effects {
            if let SideEffect::AppendConsensusEvent(event) = effect {
                store.push(event.clone());
            }
        }
        store.flush().unwrap();

        // Re-read from disk — verify full pipeline
        let store2 = crate::persistence::EventStore::open(
            dir.path().join("consensus.jsonl"),
        )
        .unwrap();
        let all = store2.all_events();
        assert_eq!(all.len(), 4);
        assert!(matches!(
            all[3],
            ConsensusEvent::ConsensusReached {
                outcome: ConsensusOutcomeTag::Converged,
                ..
            }
        ));
    }

    #[test]
    fn agent_receives_parse_error_then_retries_successfully() {
        // Step 1: Agent sends malformed JSON
        let bad_json = r#"{"op":"vote","agent":"Alpha","vote":"converged""#;
        let parse_result: Result<crate::protocol::ClientMessage, _> =
            serde_json::from_str(bad_json);
        assert!(parse_result.is_err());

        // Step 2: Server returns PARSE_ERROR with actionable suggestion
        let err = crate::error::TeamError::from(parse_result.unwrap_err());
        let resp: crate::protocol::ServerResponse = err.into();
        assert!(!resp.ok);
        assert_eq!(resp.code.as_deref(), Some("PARSE_ERROR"));
        assert!(resp.recoverable.unwrap());
        assert!(resp.suggestion.unwrap().contains("JSON"));

        // Step 3: Agent corrects & retries — parse succeeds
        let good_json = r#"{"op":"vote","agent":"Alpha","vote":"converged"}"#;
        let msg: crate::protocol::ClientMessage =
            serde_json::from_str(good_json).unwrap();
        assert!(
            matches!(msg, crate::protocol::ClientMessage::Vote { .. }),
            "Corrected JSON must parse successfully"
        );
    }
}
