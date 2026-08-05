use std::collections::{HashMap, HashSet};

use crate::protocol::{
    AckType, AgentName, ConsensusEvent, ConsensusOutcomeTag, Round, SideEffect, Timestamp, VoteType,
};

/// Result of checking consensus from a sequence of events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsensusOutcome {
    /// No change — insufficient votes or no consensus.
    NoChange,
    /// All agents have voted converged — consensus reached.
    Converged { round: Round },
    /// Dissenting votes detected — needs discussion.
    NeedsDiscussion { round: Round },
    /// This round already has a ConsensusReached event.
    AlreadyResolved,
}

/// A single agent's vote record.
#[derive(Debug, Clone)]
pub struct VoteRecord {
    pub agent: AgentName,
    pub vote: VoteType,
    pub reason: Option<String>,
    pub ts: Timestamp,
}

/// The event's round, for round-scoped filtering. RoundVoided MUST return
/// Some(round) — the voided round number stays visible so the counter holds
/// at the voided round (re-vote in the SAME round).
fn event_round(event: &ConsensusEvent) -> Option<Round> {
    match event {
        ConsensusEvent::RoundStart { round, .. } => Some(*round),
        ConsensusEvent::Vote { round, .. } => Some(*round),
        ConsensusEvent::ConsensusReached { round, .. } => Some(*round),
        ConsensusEvent::FinalCall { round, .. } => Some(*round),
        ConsensusEvent::FinalCallAck { round, .. } => Some(*round),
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
    round: Round,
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
pub fn has_consensus_reached(events: &[ConsensusEvent], round: Round) -> bool {
    events
        .iter()
        .any(|e| matches!(e, ConsensusEvent::ConsensusReached { round: r, .. } if *r == round))
}

/// Main consensus check — pure function over events.
/// The round is a PARAMETER — the machine's working-set field is the single
/// source (the derived-round two-source class is dead).
/// Returns (outcome, side_effects) — side effects are declared, not executed.
pub fn check_consensus(
    round: Round,
    events: &[ConsensusEvent],
    active_agents: &HashSet<AgentName>,
    now: Timestamp,
) -> (ConsensusOutcome, Vec<SideEffect>) {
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
                vec![SideEffect::NotifyConductor {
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
            let mut effects: Vec<SideEffect> = vec![
                SideEffect::AppendConsensusEvent(ConsensusEvent::FinalCall {
                    round: round_num,
                    ts: now,
                }),
                SideEffect::NotifyConductor {
                    message: format!("FINAL_CALL issued for round {}.", round_num),
                },
                // 648 observability: the dissent-wait phase shows in the
                // status bar while acks are pending.
                SideEffect::UpdateWhiteboardStatus(format!(
                    "Final call — round {} — awaiting acknowledgments",
                    round_num
                )),
            ];
            // Nudge ALL configured agents (C3): reply REQUIRED.
            for agent in active_agents {
                effects.push(SideEffect::WriteInbox {
                    agent: agent.clone(),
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
        let acked_agents: HashSet<&AgentName> = round_events
            .iter()
            .filter_map(|e| match e {
                ConsensusEvent::FinalCallAck { agent, .. } => Some(agent),
                _ => None,
            })
            .collect();
        let has_dissent_ack = round_events.iter().any(|e| {
            matches!(
                e,
                ConsensusEvent::FinalCallAck {
                    ack: AckType::NeedsDiscussion,
                    ..
                }
            )
        });
        let all_acked = active_agents.iter().all(|a| acked_agents.contains(a));

        if !all_acked && !has_dissent_ack {
            // Still waiting on acks — hold. The machine is STATEFUL (it is
            // in AwaitingAck by construction — the derived-state re-assert
            // class is dead).
            return (ConsensusOutcome::NoChange, vec![]);
        }

        // All acked ok → Converged. Any needs_discussion ack → void.
        let round_num = round;
        let voters: Vec<AgentName> = active_agents.iter().cloned().collect();
        if has_dissent_ack {
            // Consensus voided — needs_discussion (RoundVoided-style reopen)
            return (
                ConsensusOutcome::NeedsDiscussion { round: round_num },
                vec![
                    SideEffect::AppendConsensusEvent(ConsensusEvent::ConsensusReached {
                        round: round_num,
                        outcome: ConsensusOutcomeTag::NeedsDiscussion,
                        voters,
                        ts: now,
                    }),
                    SideEffect::NotifyConductor {
                        message: format!(
                            "Round {} voided — an agent dissented on FINAL_CALL. Round restarts.",
                            round_num
                        ),
                    },
                    SideEffect::UpdateWhiteboardStatus(format!(
                        "Needs discussion (round {}) — resuming discussion",
                        round_num
                    )),
                ],
            );
        }

        // All acked ok — Converged. The inbox notification fans out to each
        // configured agent (no broadcast sentinel).
        let mut effects: Vec<SideEffect> = vec![
            SideEffect::AppendConsensusEvent(ConsensusEvent::ConsensusReached {
                round: round_num,
                outcome: ConsensusOutcomeTag::Converged,
                voters,
                ts: now,
            }),
            SideEffect::NotifyConductor {
                message: format!("Consensus reached in round {}!", round_num),
            },
            SideEffect::UpdateWhiteboardStatus(format!(
                "Consensus reached (round {}) — waiting for summary...",
                round_num
            )),
        ];
        for agent in active_agents {
            effects.push(SideEffect::WriteInbox {
                agent: agent.clone(),
                message: format!("Consensus reached in round {}!", round_num),
            });
        }
        (ConsensusOutcome::Converged { round: round_num }, effects)
    } else {
        let round_num = round;
        let voters: Vec<AgentName> = votes.iter().map(|v| v.agent.clone()).collect();
        let dissenters: Vec<String> = votes
            .iter()
            .filter(|v| v.vote == VoteType::NeedsDiscussion)
            .map(|v| v.agent.to_string())
            .collect();
        let mut effects: Vec<SideEffect> = vec![
            SideEffect::AppendConsensusEvent(ConsensusEvent::ConsensusReached {
                round: round_num,
                outcome: ConsensusOutcomeTag::NeedsDiscussion,
                voters,
                ts: now,
            }),
            // Round 46/53: notify conductor + write inboxes to all agents.
            SideEffect::NotifyConductor {
                message: format!(
                    "Round {} needs discussion — dissenting vote(s): {}",
                    round_num,
                    dissenters.join(", ")
                ),
            },
            SideEffect::UpdateWhiteboardStatus(format!(
                "Needs discussion (round {}) — resuming discussion",
                round_num
            )),
        ];
        for agent in active_agents {
            effects.push(SideEffect::WriteInbox {
                agent: agent.clone(),
                message: format!(
                    "Round {} needs discussion. Dissenting vote(s): {}. Start round {} for fresh discussion.",
                    round_num,
                    dissenters.join(", "),
                    round_num + 1
                ),
            });
        }
        (
            ConsensusOutcome::NeedsDiscussion { round: round_num },
            effects,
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

    fn vote(round: Round, agent: &str, vote: VoteType, ts: u64) -> ConsensusEvent {
        ConsensusEvent::Vote {
            round,
            agent: AgentName::from(agent),
            vote,
            reason: None,
            ts: Timestamp::from(ts),
        }
    }

    fn round_start(round: Round, ts: u64) -> ConsensusEvent {
        ConsensusEvent::RoundStart {
            round,
            ts: Timestamp::from(ts),
        }
    }

    fn ack(round: Round, agent: &str, ack: AckType, ts: u64) -> ConsensusEvent {
        ConsensusEvent::FinalCallAck {
            round,
            agent: AgentName::from(agent),
            ack,
            ts: Timestamp::from(ts),
        }
    }

    fn reached(round: Round, outcome: ConsensusOutcomeTag, ts: u64) -> ConsensusEvent {
        ConsensusEvent::ConsensusReached {
            round,
            outcome,
            voters: vec![],
            ts: Timestamp::from(ts),
        }
    }

    #[test]
    fn all_converged() {
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::Converged, 2000),
            vote(Round(1), "Beta", VoteType::Converged, 3000),
        ];
        // Phase 1: all converged, no final_call → issue FINAL_CALL, wait
        let (outcome, effects) = check_consensus(Round(1), &events, &agents, Timestamp::from(3000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        assert!(
            effects.iter().any(|e| matches!(
                e,
                SideEffect::AppendConsensusEvent(ConsensusEvent::FinalCall { .. })
            )),
            "FINAL_CALL must be issued before consensus"
        );

        // Phase 2: final_call exists but NO acks → still waiting (Round 151)
        let mut with_final_call = events.clone();
        with_final_call.push(ConsensusEvent::FinalCall {
            round: Round(1),
            ts: Timestamp::from(4000),
        });
        let (outcome, _) = check_consensus(
            Round(1),
            &with_final_call,
            &agents,
            Timestamp::from(4000 + 5001),
        );
        assert_eq!(
            outcome,
            ConsensusOutcome::NoChange,
            "Without explicit acks, consensus must NOT claim"
        );

        // Phase 3: all agents ack ok → Converged
        let mut with_acks = with_final_call.clone();
        with_acks.push(ack(Round(1), "Alpha", AckType::Ok, 9001));
        with_acks.push(ack(Round(1), "Beta", AckType::Ok, 9002));
        let (outcome, _) = check_consensus(Round(1), &with_acks, &agents, Timestamp::from(9002));
        assert_eq!(outcome, ConsensusOutcome::Converged { round: Round(1) });
    }

    #[test]
    fn one_dissent_after_all_vote() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::Converged, 2000),
            vote(Round(1), "Beta", VoteType::NeedsDiscussion, 3000),
            vote(Round(1), "Gamma", VoteType::Converged, 4000),
        ];
        let (outcome, _) = check_consensus(Round(1), &events, &agents, Timestamp::from(4000));
        assert_eq!(
            outcome,
            ConsensusOutcome::NeedsDiscussion { round: Round(1) }
        );
    }

    #[test]
    fn partial_votes_no_consensus() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::Converged, 2000),
        ];
        let (outcome, _) = check_consensus(Round(1), &events, &agents, Timestamp::from(2000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn partial_votes_with_dissent_returns_nochange() {
        let agents = make_agents(&["Alpha", "Beta", "Gamma"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::NeedsDiscussion, 2000),
        ];
        let (outcome, _) = check_consensus(Round(1), &events, &agents, Timestamp::from(2000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn already_resolved() {
        // After consensus, the same round returns AlreadyResolved (the
        // machine's revision-reset clears the round's events before a
        // re-vote — this guard is for genuine duplicates).
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::Converged, 2000),
            vote(Round(1), "Beta", VoteType::Converged, 3000),
            reached(Round(1), ConsensusOutcomeTag::Converged, 4000),
        ];
        let (outcome, _) = check_consensus(Round(1), &events, &agents, Timestamp::from(4000));
        assert_eq!(outcome, ConsensusOutcome::AlreadyResolved);
    }

    #[test]
    fn dedup_votes_keeps_latest() {
        let agents = make_agents(&["Alpha"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::NeedsDiscussion, 2000),
            vote(Round(1), "Alpha", VoteType::Converged, 3000),
        ];
        let votes = round_votes(&events, Round(1), &agents);
        assert_eq!(votes.len(), 1);
        assert_eq!(votes[0].vote, VoteType::Converged);
    }

    #[test]
    fn vote_change_from_dissent_to_converged() {
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::NeedsDiscussion, 2000),
            vote(Round(1), "Beta", VoteType::Converged, 3000),
            vote(Round(1), "Alpha", VoteType::Converged, 4000),
        ];
        // Phase 1: all converged → FINAL_CALL issued
        let (outcome, effects) = check_consensus(Round(1), &events, &agents, Timestamp::from(4000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        assert!(effects.iter().any(|e| matches!(
            e,
            SideEffect::AppendConsensusEvent(ConsensusEvent::FinalCall { .. })
        )));
        // Phase 2: final_call, no acks → wait (Round 151); then both ack → Converged
        let mut with_final_call = events.clone();
        with_final_call.push(ConsensusEvent::FinalCall {
            round: Round(1),
            ts: Timestamp::from(5000),
        });
        with_final_call.push(ack(Round(1), "Alpha", AckType::Ok, 6000));
        with_final_call.push(ack(Round(1), "Beta", AckType::Ok, 6001));
        let (outcome, _) =
            check_consensus(Round(1), &with_final_call, &agents, Timestamp::from(6001));
        assert_eq!(outcome, ConsensusOutcome::Converged { round: Round(1) });
    }

    #[test]
    fn single_agent_immediate_consensus() {
        let agents = make_agents(&["Alpha"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::Converged, 2000),
        ];
        // Phase 1: issue FINAL_CALL
        let (outcome, effects) = check_consensus(Round(1), &events, &agents, Timestamp::from(2000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        assert!(effects.iter().any(|e| matches!(
            e,
            SideEffect::AppendConsensusEvent(ConsensusEvent::FinalCall { .. })
        )));
        // Phase 2: final_call but NO ack → still waiting (Round 151)
        let mut with_final_call = events.clone();
        with_final_call.push(ConsensusEvent::FinalCall {
            round: Round(1),
            ts: Timestamp::from(3000),
        });
        let (outcome, _) = check_consensus(
            Round(1),
            &with_final_call,
            &agents,
            Timestamp::from(3000 + 5001),
        );
        assert_eq!(
            outcome,
            ConsensusOutcome::NoChange,
            "The single agent must ack ok before consensus claims"
        );
        // Phase 3: agent acks ok → Converged
        let mut with_ack = with_final_call.clone();
        with_ack.push(ack(Round(1), "Alpha", AckType::Ok, 9001));
        let (outcome, _) = check_consensus(Round(1), &with_ack, &agents, Timestamp::from(9001));
        assert_eq!(outcome, ConsensusOutcome::Converged { round: Round(1) });
    }

    #[test]
    fn empty_agent_set() {
        let agents = make_agents(&[]);
        let events = vec![round_start(Round(1), 1000)];
        let (outcome, _) = check_consensus(Round(1), &events, &agents, Timestamp::from(1000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn round_scoped_outcome() {
        // Events of a LATER round do not affect the checked round.
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(Round(2), 5000),
            vote(Round(2), "Alpha", VoteType::Converged, 6000),
            reached(Round(1), ConsensusOutcomeTag::Converged, 4000),
        ];
        // Round-1's consensus does not affect round 2's partial votes.
        let (outcome, _) = check_consensus(Round(2), &events, &agents, Timestamp::from(4000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
    }

    #[test]
    fn round_votes_filters_inactive_agents() {
        let agents = make_agents(&["Alpha"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Stranger", VoteType::Converged, 2000),
        ];
        let votes = round_votes(&events, Round(1), &agents);
        assert!(votes.is_empty());
    }

    #[test]
    fn broadcast_effects_fan_out_per_agent() {
        // The WriteInbox sentinels are dead: every broadcast inbox lands as
        // one effect per configured agent (typed AgentName targets).
        let agents = make_agents(&["Alpha", "Beta"]);
        let events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::Converged, 2000),
            vote(Round(1), "Beta", VoteType::Converged, 3000),
        ];
        let (_outcome, effects) =
            check_consensus(Round(1), &events, &agents, Timestamp::from(3000));
        let inboxes: Vec<&AgentName> = effects
            .iter()
            .filter_map(|e| match e {
                SideEffect::WriteInbox { agent, .. } => Some(agent),
                _ => None,
            })
            .collect();
        assert_eq!(inboxes.len(), 2, "FINAL_CALL nudges must fan out per agent");
        assert!(inboxes.contains(&&AgentName::from("Alpha")));
        assert!(inboxes.contains(&&AgentName::from("Beta")));
    }

    #[test]
    fn full_vote_pipeline_phases() {
        // The full phase pipeline as a pure-function sequence (no disk event
        // store — the class is dead; the working set is the machine's).
        let agents = make_agents(&["Alpha", "Beta"]);
        let mut events = vec![
            round_start(Round(1), 1000),
            vote(Round(1), "Alpha", VoteType::Converged, 2000),
            vote(Round(1), "Beta", VoteType::Converged, 3000),
        ];

        // Phase 1: all converged → FINAL_CALL issued (NoChange).
        let (outcome, effects) = check_consensus(Round(1), &events, &agents, Timestamp::from(3000));
        assert_eq!(outcome, ConsensusOutcome::NoChange);
        for effect in &effects {
            if let SideEffect::AppendConsensusEvent(event) = effect {
                events.push(event.clone());
            }
        }

        // Phase 2: both agents ACK ok.
        events.push(ack(Round(1), "Alpha", AckType::Ok, 9001));
        events.push(ack(Round(1), "Beta", AckType::Ok, 9002));

        // Phase 3: all acked ok → Converged.
        let (outcome, effects) = check_consensus(Round(1), &events, &agents, Timestamp::from(9002));
        assert_eq!(outcome, ConsensusOutcome::Converged { round: Round(1) });
        let appended = effects
            .iter()
            .filter_map(|e| match e {
                SideEffect::AppendConsensusEvent(event) => Some(event.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            appended.as_slice(),
            [ConsensusEvent::ConsensusReached {
                outcome: ConsensusOutcomeTag::Converged,
                ..
            }]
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
        let msg: crate::protocol::ClientMessage = serde_json::from_str(good_json).unwrap();
        assert!(
            matches!(msg, crate::protocol::ClientMessage::Vote { .. }),
            "Corrected JSON must parse successfully"
        );
    }
}
