use std::collections::{HashMap, HashSet};

use crate::protocol::{AgentName, ConsensusEvent, ConsensusOutcomeTag, VoteType};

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
    pub agent: AgentName,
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
        ConsensusEvent::FinalCallAck { round, .. } => Some(*round),
        // Round 128 (Read C): RoundVoided MUST return Some(round) — the
        // voided round number stays visible to current_round's max_round so
        // the counter holds at the voided round (re-vote in the SAME round).
        // Returning None would roll the counter back to the previous round.
        ConsensusEvent::RoundVoided { round, .. } => Some(*round),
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
    active_agents: &HashSet<AgentName>,
) -> Vec<VoteRecord> {
    let mut latest_per_agent: HashMap<AgentName, VoteRecord> = HashMap::new();
    for event in events {
        if let ConsensusEvent::Vote {
            round: r,
            agent,
            vote,
            reason,
            ts,
        } = event
        {
            if *r == round && active_agents.contains(agent) {
                let record = VoteRecord {
                    agent: agent.clone(),
                    vote: *vote,
                    reason: reason.clone(),
                    ts: *ts,
                };
                if let Some(existing) = latest_per_agent.get(agent) {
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
    active_agents: &HashSet<AgentName>,
    now: u64,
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
        // Gap 11 (G2): TS notifies at 60% convergence (team-manager.ts:1255-1260):
        // "Round X building — N/M converged". Partial-vote progress notification.
        if total > 0 && converged >= (total as f64 * 0.6).ceil() as usize && converged > 0 {
            return (
                ConsensusOutcome::NoChange,
                vec![crate::protocol::SideEffect::NotifyConductor {
                    message: format!(
                        "Round {} building — {}/{} converged.",
                        round, converged, total
                    ),
                }],
            );
        }
        return (ConsensusOutcome::NoChange, vec![]);
    }

    // FINAL_CALL protocol (D6, Round 53 audit): TS issues final_call, waits
    // 5s for dissent, then resolves. Rust must replicate — agents lose the
    // dissent right otherwise (functional divergence, not just notifications).
    let round_events: Vec<&ConsensusEvent> = events
        .iter()
        .filter(|e| event_round(e) == Some(round))
        .collect();
    let final_call_ts = round_events.iter().find_map(|e| match e {
        ConsensusEvent::FinalCall { ts, .. } => Some(*ts),
        _ => None,
    });

    // All agents have voted — determine outcome
    if converged >= total {
        // Gap 8: FINAL_CALL 5s dissent window.
        // TS flow: all converged + no final_call → issue final_call + wait.
        //          final_call + <5s → dissent window open (return).
        //          final_call + ≥5s + no dissent → converged.
        //          final_call + ≥5s + dissent → voided → needs_discussion.
        if final_call_ts.is_none() {
            // First time all converged — issue FINAL_CALL, nudge ALL agents
            // (Round 151, C3: every agent must know to reply — the ack is
            // REQUIRED, not optional), and WAIT for explicit acks.
            // Consensus is NOT declared until every agent acked ok.
            let round_num = round;
            let mut effects: Vec<crate::protocol::SideEffect> = vec![
                crate::protocol::SideEffect::AppendConsensusEvent(
                    ConsensusEvent::FinalCall {
                        round: round_num,
                        ts: now,
                    },
                ),
                crate::protocol::SideEffect::NotifyConductor {
                    message: format!(
                        "FINAL_CALL issued for round {}.",
                        round_num
                    ),
                },
                // 648 observability: the dissent-wait phase shows in the
                // status bar while acks are pending.
                crate::protocol::SideEffect::UpdateWhiteboardStatus(format!(
                    "Final call — round {} — awaiting acknowledgments",
                    round_num
                )),
                // Round 155 (conductor 682/697): the ack phase is a DISTINCT
                // state — Converged → AwaitingAck. The ack op is only valid
                // there (one-tool-one-usage enforced by the machine).
                crate::protocol::SideEffect::SetTeamState {
                    new_state: "awaiting_ack".to_string(),
                },
            ];
            // Nudge ALL configured agents (C3): reply REQUIRED.
            for agent in active_agents {
                effects.push(crate::protocol::SideEffect::WriteInbox {
                    agent: agent.to_string(),
                    message: format!(
                        "FINAL_CALL round {}: reply REQUIRED. Use team_ack_final_call with ack: ok to confirm, or ack: needs_discussion to dissent.",
                        round_num
                    ),
                });
            }
            return (ConsensusOutcome::NoChange, effects);
        }

        // FinalCall exists — wait for EXPLICIT ACKS (Round 151, conductor
        // 674). No timers: the agent's own reply is the completion signal.
        // Consensus claims when every configured agent acked ok.
        // Two direct passes over the events — no intermediate tuple Vec:
        //  1) the set of agents who acked
        //  2) whether any ack is a dissent
        let acked_agents: std::collections::HashSet<&AgentName> = round_events
            .iter()
            .filter_map(|e| match e {
                ConsensusEvent::FinalCallAck { agent, .. } => Some(agent),
                _ => None,
            })
            .collect();
        let has_dissent_ack = round_events.iter().any(|e| match e {
            ConsensusEvent::FinalCallAck { ack, .. } => {
                ack.eq_ignore_ascii_case("needs_discussion")
            }
            _ => false,
        });
        let all_acked = active_agents.iter().all(|a| acked_agents.contains(a));

        if !all_acked && !has_dissent_ack && final_call_ts.is_some() {
            // Still waiting on acks — hold (no timer; the recheck poll
            // re-runs this until acks arrive or a dissent voids).
            // Round 157/159 (Beta 212, Gamma 268): re-assert awaiting_ack
            // after ANY reset (restart/void/disconnect). The ack-wait branch
            // previously returned ZERO effects, so a pending final_call that
            // survived a reset left the machine deriving ACTIVE and every
            // ack was rejected with ACK_NOT_IN_PHASE. The SetTeamState
            // handler is idempotent (skips when prev == to_state), so this
            // appends the transition once and self-heals the state.
            // Round 174-178 (Beta 237, Gamma 306): explicit final_call guard
            // — awaiting_ack is only valid while a final_call is pending for
            // THIS round. Without it, a stale-round check could re-assert
            // awaiting_ack AFTER consensus (the ghost converged →
            // awaiting_ack transitions in the live trail).
            return (
                ConsensusOutcome::NoChange,
                vec![crate::protocol::SideEffect::SetTeamState {
                    new_state: "awaiting_ack".to_string(),
                }],
            );
        }

        // All acked ok → Converged. Any needs_discussion ack → void.
        let round_num = round;
        let voters: Vec<AgentName> = active_agents.iter().cloned().collect();
        if has_dissent_ack {
            // Consensus voided — needs_discussion (RoundVoided-style reopen)
            return (
                ConsensusOutcome::NeedsDiscussion { round: round_num },
                vec![
                    crate::protocol::SideEffect::AppendConsensusEvent(
                        ConsensusEvent::ConsensusReached {
                            round: round_num,
                            outcome: ConsensusOutcomeTag::NeedsDiscussion,
                            voters,
                            ts: now,
                        },
                    ),
                    crate::protocol::SideEffect::NotifyConductor {
                        message: format!(
                            "Round {} voided — an agent dissented on FINAL_CALL. Round restarts.",
                            round_num
                        ),
                    },
                    crate::protocol::SideEffect::UpdateWhiteboardStatus(
                        format!(
                            "Needs discussion (round {}) — resuming discussion",
                            round_num
                        ),
                    ),
                    crate::protocol::SideEffect::WriteInbox {
                        agent: "*all*".to_string(),
                        message: format!(
                            "Round {} voided — dissent on FINAL_CALL. Start round {} for fresh discussion.",
                            round_num,
                            round_num + 1
                        ),
                    },
                    crate::protocol::SideEffect::SetTeamState {
                        new_state: "active".to_string(),
                    },
                ],
            );
        }

        // All acked ok — Converged.
        (
            ConsensusOutcome::Converged { round: round_num },
            vec![
                crate::protocol::SideEffect::AppendConsensusEvent(
                    ConsensusEvent::ConsensusReached {
                        round: round_num,
                        outcome: ConsensusOutcomeTag::Converged,
                        voters,
                        ts: now,
                    },
                ),
                crate::protocol::SideEffect::NotifyConductor {
                    message: format!(
                        "Consensus reached in round {}!",
                        round_num
                    ),
                },
                crate::protocol::SideEffect::UpdateWhiteboardStatus(
                    format!(
                        "Consensus reached (round {}) — waiting for summary...",
                        round_num
                    ),
                ),
                crate::protocol::SideEffect::SetTeamState {
                    new_state: "converged".to_string(),
                },
                crate::protocol::SideEffect::WriteInbox {
                    agent: "*converged*".to_string(),
                    message: format!(
                        "Consensus reached in round {}!",
                        round_num
                    ),
                },
            ],
        )
    } else {
        let round_num = round;
        let voters: Vec<AgentName> = votes.iter().map(|v| v.agent.clone()).collect();
        let dissenters: Vec<String> = votes
            .iter()
            .filter(|v| v.vote == VoteType::NeedsDiscussion)
            .map(|v| v.agent.to_string())
            .collect();
        (
            ConsensusOutcome::NeedsDiscussion { round: round_num },
            vec![
                crate::protocol::SideEffect::AppendConsensusEvent(
                    ConsensusEvent::ConsensusReached {
                        round: round_num,
                        outcome: ConsensusOutcomeTag::NeedsDiscussion,
                        voters,
                        ts: now,
                    },
                ),
                // Round 46/53: notify conductor + write inboxes to all agents.
                crate::protocol::SideEffect::NotifyConductor {
                    message: format!(
                        "Round {} needs discussion — dissenting vote(s): {}",
                        round_num,
                        dissenters.join(", ")
                    ),
                },
                crate::protocol::SideEffect::UpdateWhiteboardStatus(
                    format!(
                        "Needs discussion (round {}) — resuming discussion",
                        round_num
                    ),
                ),
                crate::protocol::SideEffect::WriteInbox {
                    agent: "*all*".to_string(),
                    message: format!(
                        "Round {} needs discussion. Dissenting vote(s): {}. Start round {} for fresh discussion.",
                        round_num,
                        dissenters.join(", "),
                        round_num + 1
                    ),
                },
                // Gap 7: SetTeamState — return to active for fresh discussion
                crate::protocol::SideEffect::SetTeamState {
                    new_state: "active".to_string(),
                },
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SideEffect;

    fn make_agents(names: &[&str]) -> HashSet<AgentName> {
        names.iter().map(|s| AgentName::from(*s)).collect()
    }

    fn vote(round: u32, agent: &str, vote: VoteType, ts: u64) -> ConsensusEvent {
        ConsensusEvent::Vote {
            round,
            agent: AgentName::from(agent),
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
        // Phase 1: all converged, no final_call → issue FINAL_CALL, wait
        let (outcome, effects) = check_consensus(&events, &agents, 4000);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        assert!(effects.iter().any(|e| matches!(
            e,
            crate::protocol::SideEffect::AppendConsensusEvent(
                ConsensusEvent::FinalCall { .. }
            )
        )), "FINAL_CALL must be issued before consensus");

        // Phase 2: final_call exists but NO acks → still waiting (Round 151)
        let mut with_final_call = events.clone();
        with_final_call.push(ConsensusEvent::FinalCall { round: 1, ts: 4000 });
        let (outcome, _) = check_consensus(&with_final_call, &agents, 4000 + 5001);
        assert_eq!(
            outcome,
            ConsensusOutcome::NoChange,
            "Without explicit acks, consensus must NOT claim"
        );

        // Phase 3: all agents ack ok → Converged
        let mut with_acks = with_final_call.clone();
        with_acks.push(ConsensusEvent::FinalCallAck {
            round: 1,
            agent: AgentName::from("Alpha"),
            ack: "ok".to_string(),
            ts: 9001,
        });
        with_acks.push(ConsensusEvent::FinalCallAck {
            round: 1,
            agent: AgentName::from("Beta"),
            ack: "ok".to_string(),
            ts: 9002,
        });
        let (outcome, _) = check_consensus(&with_acks, &agents, 10000);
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
        let (outcome, _) = check_consensus(&events, &agents, 10000);
        assert_eq!(outcome, ConsensusOutcome::NeedsDiscussion { round: 1 });
    }

    #[test]
    fn partial_votes_no_consensus() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::Converged, 2000),
        ];
        let (outcome, _) = check_consensus(&events, &agents, 10000);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn partial_votes_with_dissent_returns_nochange() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(1, 1000),
            vote(1, "Alpha", VoteType::NeedsDiscussion, 2000),
        ];
        let (outcome, _) = check_consensus(&events, &agents, 10000);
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
        let (outcome, _) = check_consensus(&events, &agents, 10000);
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
        // Phase 1: all converged → FINAL_CALL issued
        let (outcome, effects) = check_consensus(&events, &agents, 5000);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        assert!(effects.iter().any(|e| matches!(
            e,
            crate::protocol::SideEffect::AppendConsensusEvent(
                ConsensusEvent::FinalCall { .. }
            )
        )));
        // Phase 2: final_call, no acks → wait (Round 151); then both ack → Converged
        let mut with_final_call = events.clone();
        with_final_call.push(ConsensusEvent::FinalCall { round: 1, ts: 5000 });
        with_final_call.push(ConsensusEvent::FinalCallAck {
            round: 1,
            agent: AgentName::from("Alpha"),
            ack: "ok".to_string(),
            ts: 6000,
        });
        with_final_call.push(ConsensusEvent::FinalCallAck {
            round: 1,
            agent: AgentName::from("Beta"),
            ack: "ok".to_string(),
            ts: 6001,
        });
        let (outcome, _) = check_consensus(&with_final_call, &agents, 10000);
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
        // Phase 1: issue FINAL_CALL
        let (outcome, effects) = check_consensus(&events, &agents, 3000);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        assert!(effects.iter().any(|e| matches!(
            e,
            crate::protocol::SideEffect::AppendConsensusEvent(
                ConsensusEvent::FinalCall { .. }
            )
        )));
        // Phase 2: final_call but NO ack → still waiting (Round 151)
        let mut with_final_call = events.clone();
        with_final_call.push(ConsensusEvent::FinalCall { round: 1, ts: 3000 });
        let (outcome, _) = check_consensus(&with_final_call, &agents, 3000 + 5001);
        assert_eq!(
            outcome,
            ConsensusOutcome::NoChange,
            "The single agent must ack ok before consensus claims"
        );
        // Phase 3: agent acks ok → Converged
        let mut with_ack = with_final_call.clone();
        with_ack.push(ConsensusEvent::FinalCallAck {
            round: 1,
            agent: AgentName::from("Alpha"),
            ack: "ok".to_string(),
            ts: 9001,
        });
        let (outcome, _) = check_consensus(&with_ack, &agents, 10000);
        assert_eq!(outcome, ConsensusOutcome::Converged { round: 1 });
    }

    #[test]
    fn empty_agent_set() {
        let agents = make_agents(&[]);
        let events = vec![round_start(1, 1000)];
        let (outcome, _) = check_consensus(&events, &agents, 10000);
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
        let (outcome, _) = check_consensus(&events, &agents, 10000);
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
            let agent = AgentName::from(agent);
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

        // Phase 1: all converged → FINAL_CALL issued (NoChange)
        let events = store.all_events();
        let agents: HashSet<AgentName> =
            [AgentName::from("Alpha"), AgentName::from("Beta")].into();
        let (outcome, effects) = check_consensus(&events, &agents, 4000);
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        // Apply the FinalCall side effect
        let mut final_call_ts = 0u64;
        for effect in &effects {
            if let SideEffect::AppendConsensusEvent(event) = effect {
                if let ConsensusEvent::FinalCall { ts, .. } = event {
                    final_call_ts = *ts;
                }
                store.push(event.clone());
            }
        }
        store.flush().unwrap();
        assert!(final_call_ts > 0, "FINAL_CALL must be issued");

        // Phase 2: both agents ACK ok (Round 151 — explicit ack required)
        store.push(ConsensusEvent::FinalCallAck {
            round: 1,
            agent: AgentName::from("Alpha"),
            ack: "ok".to_string(),
            ts: final_call_ts + 1,
        });
        store.push(ConsensusEvent::FinalCallAck {
            round: 1,
            agent: AgentName::from("Beta"),
            ack: "ok".to_string(),
            ts: final_call_ts + 2,
        });
        store.flush().unwrap();

        // Phase 3: all acked ok → Converged, write ConsensusReached
        let events = store.all_events();
        let (outcome, effects) = check_consensus(&events, &agents, final_call_ts + 5001);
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
        // round_start + 2 votes + final_call + 2 acks + consensus_reached = 7
        assert_eq!(all.len(), 7);
        assert!(matches!(
            all[6],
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
