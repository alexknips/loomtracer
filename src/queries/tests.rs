// Parent module gates this file with #[cfg(test)]; repeat the marker so UBS can filter test-only assertions.
#[cfg(test)]
use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::json;
use uuid::Uuid;

use crate::events::{Event, EventSource, EventType, RelationKind as EventRelationKind};
use crate::ledger::{EventLedger, InMemoryEventLedger};
use crate::projector::{
    memory::MemoryGraph, rebuild_graph, GraphParams, GraphProperties, GraphRow, GraphValue,
    GraphView, NodeKind, RelationKind,
};
use crate::Result;

use super::attribution::attribute_in_pages;
use super::misfiled::scan_in_pages;
use super::neighborhood::neighborhood_structure;
use super::terms::{
    content_query, outside_negation, resolver_question, resolver_terms, stem,
    topic_key_parts_within, RelatedWord, WordMatch, FIRST_EVERYDAY_GROUP, WORD_GROUPS,
};
use super::test_fixtures::Scenario;
use super::*;

#[derive(Debug, Default)]
struct StatusGraph {
    edges: BTreeSet<(RelationKind, String, String)>,
    mutation_calls: Cell<usize>,
}

impl StatusGraph {
    fn with_edges(edges: &[(RelationKind, &str, &str)]) -> Self {
        Self {
            edges: edges
                .iter()
                .map(|(kind, from, to)| (*kind, (*from).to_owned(), (*to).to_owned()))
                .collect(),
            mutation_calls: Cell::new(0),
        }
    }

    fn mutation_calls(&self) -> usize {
        self.mutation_calls.get()
    }
}

impl GraphView for StatusGraph {
    fn upsert_node(&self, _kind: NodeKind, _id: &str, _properties: &GraphProperties) -> Result<()> {
        self.mutation_calls.set(self.mutation_calls.get() + 1);
        Ok(())
    }

    fn upsert_edge(
        &self,
        _kind: RelationKind,
        _from_id: &str,
        _to_id: &str,
        _properties: &GraphProperties,
    ) -> Result<()> {
        self.mutation_calls.set(self.mutation_calls.get() + 1);
        Ok(())
    }

    fn query(&self, cypher: &str, params: &GraphParams) -> Result<Vec<GraphRow>> {
        let id = match params.get("id") {
            Some(GraphValue::String(id)) => id,
            _ => return Err(query_error("id param missing").into()),
        };
        let relation = relation_from_query(cypher)?;
        let incoming = cypher.contains("<-[rel:");
        let count = self
            .edges
            .iter()
            .filter(|(kind, from, to)| {
                *kind == relation && if incoming { to == id } else { from == id }
            })
            .count();
        let count = i64::try_from(count)
            .map_err(|error| query_error(format!("count overflow: {error}")))?;

        Ok(vec![GraphRow::from([(
            "count".to_owned(),
            GraphValue::Int(count),
        )])])
    }

    fn wipe(&self) -> Result<()> {
        self.mutation_calls.set(self.mutation_calls.get() + 1);
        Ok(())
    }
}

#[test]
fn derives_all_decision_status_cases() -> Result<()> {
    let cases = [
        (
            "proposed",
            StatusGraph::with_edges(&[(RelationKind::ProposedBy, "proposed", "actor:1")]),
            DecisionStatus::Proposed,
        ),
        (
            "accepted",
            StatusGraph::with_edges(&[(RelationKind::AcceptedBy, "accepted", "actor:1")]),
            DecisionStatus::Accepted,
        ),
        (
            "rejected",
            StatusGraph::with_edges(&[(RelationKind::RejectedBy, "rejected", "actor:1")]),
            DecisionStatus::Rejected,
        ),
        (
            "contested",
            StatusGraph::with_edges(&[
                (RelationKind::AcceptedBy, "contested", "actor:1"),
                (RelationKind::RejectedBy, "contested", "actor:2"),
            ]),
            DecisionStatus::Contested,
        ),
        (
            "superseded",
            StatusGraph::with_edges(&[
                (RelationKind::AcceptedBy, "superseded", "actor:1"),
                (RelationKind::RejectedBy, "superseded", "actor:2"),
                (RelationKind::Supersedes, "newer", "superseded"),
            ]),
            DecisionStatus::Superseded,
        ),
    ];

    for (decision_id, graph, expected) in cases {
        assert_eq!(derive_decision_status(&graph, decision_id)?, expected);
        assert_eq!(graph.mutation_calls(), 0);
    }

    Ok(())
}

/// A decision proposed by `proposer` with nothing else on it.
fn proposed_event(sequence: u128, decision_id: &str, proposer: &str) -> Event {
    titled_proposed_event(sequence, decision_id, decision_id, proposer)
}

fn titled_proposed_event(sequence: u128, decision_id: &str, title: &str, proposer: &str) -> Event {
    test_event(
        sequence,
        EventType::DecisionProposed,
        proposer,
        json!({
            "decision_id": decision_id,
            "title": title,
            "rationale": "Standings fixture",
            "topic_keys": ["standings"],
            "option_ids": [],
            "chosen_option_id": null,
            "hypothesis_ids": [],
            "evidence_ids": []
        }),
        "2026-01-01T00:00:00Z",
    )
}

/// `new_id` supersedes `old_id`.
fn superseded_event(sequence: u128, old_id: &str, new_id: &str) -> Event {
    test_event(
        sequence,
        EventType::DecisionSuperseded,
        "agent:scribe",
        json!({ "old_decision_id": old_id, "new_decision_id": new_id }),
        "2026-01-01T02:00:00Z",
    )
}

#[test]
fn decision_standings_give_every_decision_the_status_and_deciders_derive_status_gives() -> Result<()>
{
    let graph = graph_from_events([
        proposed_event(1, "d:proposed", "agent:scribe"),
        proposed_event(2, "d:accepted", "agent:scribe"),
        proposed_event(3, "d:rejected", "agent:scribe"),
        proposed_event(4, "d:contested", "agent:scribe"),
        proposed_event(5, "d:superseded", "agent:scribe"),
        proposed_event(6, "d:successor", "agent:scribe"),
        // Two deciders on one decision, inserted out of id order.
        test_event(
            7,
            EventType::DecisionAccepted,
            "human:alex",
            json!({ "decision_id": "d:accepted" }),
            "2026-01-01T01:00:00Z",
        ),
        test_event(
            8,
            EventType::DecisionAccepted,
            "agent:bot",
            json!({ "decision_id": "d:accepted" }),
            "2026-01-01T01:01:00Z",
        ),
        test_event(
            9,
            EventType::DecisionRejected,
            "human:dana",
            json!({ "decision_id": "d:rejected" }),
            "2026-01-01T01:02:00Z",
        ),
        test_event(
            10,
            EventType::DecisionAccepted,
            "human:alex",
            json!({ "decision_id": "d:contested" }),
            "2026-01-01T01:03:00Z",
        ),
        test_event(
            11,
            EventType::DecisionRejected,
            "human:dana",
            json!({ "decision_id": "d:contested" }),
            "2026-01-01T01:04:00Z",
        ),
        // Accepted and then superseded: superseded wins, but the acceptance stays on record.
        test_event(
            12,
            EventType::DecisionAccepted,
            "human:alex",
            json!({ "decision_id": "d:superseded" }),
            "2026-01-01T01:05:00Z",
        ),
        test_event(
            13,
            EventType::DecisionSuperseded,
            "agent:scribe",
            json!({ "old_decision_id": "d:superseded", "new_decision_id": "d:successor" }),
            "2026-01-01T01:06:00Z",
        ),
    ])?;

    let standings = DecisionStandings::load(&graph)?;
    let decider = |id: &str, kind: &'static str| Decider {
        id: id.to_owned(),
        kind,
    };
    let expected = [
        ("d:proposed", DecisionStatus::Proposed, vec![]),
        (
            "d:accepted",
            DecisionStatus::Accepted,
            vec![
                decider("agent:bot", "agent"),
                decider("human:alex", "human"),
            ],
        ),
        ("d:rejected", DecisionStatus::Rejected, vec![]),
        (
            "d:contested",
            DecisionStatus::Contested,
            vec![decider("human:alex", "human")],
        ),
        (
            "d:superseded",
            DecisionStatus::Superseded,
            vec![decider("human:alex", "human")],
        ),
        ("d:successor", DecisionStatus::Proposed, vec![]),
    ];
    for (decision_id, status, deciders) in expected {
        assert_eq!(standings.status_of(decision_id), status, "{decision_id}");
        assert_eq!(
            standings.deciders_of(decision_id),
            deciders,
            "{decision_id}"
        );
        // The bulk read and the per-decision derivation are one rule.
        assert_eq!(
            standings.status_of(decision_id),
            derive_decision_status(&graph, decision_id)?,
            "{decision_id}"
        );
    }
    // A decision no edge names is proposed with no decider, not an error.
    assert_eq!(
        standings.status_of("d:unheard-of"),
        DecisionStatus::Proposed
    );
    assert!(standings.deciders_of("d:unheard-of").is_empty());
    Ok(())
}

#[test]
fn derives_all_hypothesis_status_cases() -> Result<()> {
    let cases = [
        ("open", StatusGraph::default(), HypothesisStatus::Open),
        (
            "supported",
            StatusGraph::with_edges(&[(RelationKind::Supports, "evidence:1", "supported")]),
            HypothesisStatus::Supported,
        ),
        (
            "refuted",
            StatusGraph::with_edges(&[
                (RelationKind::Supports, "evidence:1", "refuted"),
                (RelationKind::Refutes, "evidence:2", "refuted"),
            ]),
            HypothesisStatus::Refuted,
        ),
    ];

    for (hypothesis_id, graph, expected) in cases {
        assert_eq!(derive_hypothesis_status(&graph, hypothesis_id)?, expected);
        assert_eq!(graph.mutation_calls(), 0);
    }

    Ok(())
}

#[test]
fn active_decision_blockers_include_status_indicators_and_notification_state() -> Result<()> {
    let graph = graph_from_events([
        test_event(
            1,
            EventType::HypothesisRecorded,
            "actor:analyst",
            json!({
                "hypothesis_id": "hypothesis:queue-safe",
                "statement": "Queue handoff is safe"
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::EvidenceRecorded,
            "actor:auditor",
            json!({
                "evidence_id": "evidence:incident",
                "content": "Recent replay found data loss",
                "source": "test"
            }),
            "2026-01-01T00:01:00Z",
        ),
        test_event(
            3,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:queue",
                "title": "Choose queue behavior",
                "rationale": "Workers need a durable handoff",
                "topic_keys": ["infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": ["hypothesis:queue-safe"],
                "evidence_ids": []
            }),
            "2026-01-01T00:02:00Z",
        ),
        test_event(
            4,
            EventType::RelationAdded,
            "actor:auditor",
            json!({
                "relation": EventRelationKind::Refutes,
                "from_id": "evidence:incident",
                "to_id": "hypothesis:queue-safe"
            }),
            "2026-01-01T00:03:00Z",
        ),
        test_event(
            5,
            EventType::BlockerReported,
            "agent:worker",
            json!({
                "blocker_id": "blocker:queue-owner",
                "blocked_actor_id": "agent:worker",
                "decision_id": "decision:queue",
                "topic_keys": ["infra"],
                "blocked_ref": "task:rollout",
                "blocked_ref_type": "task",
                "reason": "Need owner to choose rollback or queue hardening",
                "priority": "p1",
                "last_progress_at": "2026-01-01T00:00:00Z",
                "required_owner_id": "actor:owner"
            }),
            "2026-01-01T00:10:00Z",
        ),
        test_event(
            6,
            EventType::NotificationSent,
            "notification-worker",
            json!({
                "blocker_id": "blocker:queue-owner",
                "recipient_actor_id": "actor:owner",
                "channel": "direct",
                "threshold_rule": "p1_direct_15m",
                "source_event_ids": [5],
                "dedupe_key": "tenant:default|decision:decision:queue|state:active|blocked_actor:agent:worker|required_owner:actor:owner|priority:p1",
                "sent_at": "2026-01-01T00:30:00Z"
            }),
            "2026-01-01T00:30:00Z",
        ),
        test_event(
            7,
            EventType::BlockerReported,
            "agent:other",
            json!({
                "blocker_id": "blocker:resolved",
                "blocked_actor_id": "agent:other",
                "decision_id": null,
                "topic_keys": ["infra"],
                "blocked_ref": "task:old",
                "blocked_ref_type": "task",
                "reason": "Old blocker",
                "priority": "p2",
                "last_progress_at": "2026-01-01T00:00:00Z",
                "required_owner_id": "actor:owner"
            }),
            "2026-01-01T00:05:00Z",
        ),
        test_event(
            8,
            EventType::BlockerResolved,
            "actor:owner",
            json!({
                "blocker_id": "blocker:resolved",
                "resolution_event_id": 7,
                "resolution_reason": null
            }),
            "2026-01-01T00:06:00Z",
        ),
    ])?;

    let response = get_active_decision_blockers(
        &graph,
        &ActiveDecisionBlockersRequest {
            filters: DecisionBlockerFilters {
                now: Some(ts("2026-01-01T02:00:00Z")),
                stale_after_seconds: Some(60 * 60),
                ..DecisionBlockerFilters::default()
            },
            limit: 10,
            cursor: None,
        },
    )?;

    assert_eq!(response.result_count, 1);
    assert!(!response.truncated);
    let blocker = &response.data.items[0];
    assert_eq!(blocker.id, "blocker:queue-owner");
    assert_eq!(blocker.decision_status, Some(DecisionStatus::Proposed));
    assert!(blocker.stale);
    assert_eq!(
        blocker.refuted_assumption_ids,
        vec!["hypothesis:queue-safe".to_owned()]
    );
    assert_eq!(
        blocker.notification_state.state,
        BlockerNotificationStateKind::Sent
    );
    assert_eq!(
        blocker.notification_state.notification_id.as_deref(),
        Some("00000000-0000-0000-0000-000000000006")
    );
    assert_eq!(blocker.source_event_ids, vec![5]);

    Ok(())
}

#[test]
fn active_decision_blockers_paginate_after_filtering() -> Result<()> {
    let graph = graph_from_events([
        test_event(
            1,
            EventType::BlockerReported,
            "agent:first",
            json!({
                "blocker_id": "blocker:first",
                "blocked_actor_id": "agent:first",
                "decision_id": null,
                "topic_keys": ["billing"],
                "blocked_ref": "task:first",
                "blocked_ref_type": "task",
                "reason": "Need billing owner approval",
                "priority": "p0",
                "last_progress_at": "2026-01-01T00:00:00Z",
                "required_owner_id": "actor:billing-owner"
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::BlockerReported,
            "agent:second",
            json!({
                "blocker_id": "blocker:second",
                "blocked_actor_id": "agent:second",
                "decision_id": null,
                "topic_keys": ["billing"],
                "blocked_ref": "task:second",
                "blocked_ref_type": "task",
                "reason": "Need billing owner to choose launch path",
                "priority": "p1",
                "last_progress_at": "2026-01-01T00:01:00Z",
                "required_owner_id": "actor:billing-owner"
            }),
            "2026-01-01T00:01:00Z",
        ),
        test_event(
            3,
            EventType::BlockerReported,
            "agent:other",
            json!({
                "blocker_id": "blocker:other-topic",
                "blocked_actor_id": "agent:other",
                "decision_id": null,
                "topic_keys": ["infra"],
                "blocked_ref": "task:other",
                "blocked_ref_type": "task",
                "reason": "Different owner and topic",
                "priority": "p0",
                "last_progress_at": "2026-01-01T00:02:00Z",
                "required_owner_id": "actor:infra-owner"
            }),
            "2026-01-01T00:02:00Z",
        ),
    ])?;

    let first = get_active_decision_blockers(
        &graph,
        &ActiveDecisionBlockersRequest {
            filters: DecisionBlockerFilters {
                topic_keys: vec!["billing".to_owned()],
                required_owner_ids: vec!["actor:billing-owner".to_owned()],
                ..DecisionBlockerFilters::default()
            },
            limit: 1,
            cursor: None,
        },
    )?;

    assert_eq!(first.result_count, 1);
    assert!(first.truncated);
    assert_eq!(first.data.total_matches, 2);
    assert_eq!(first.data.items[0].id, "blocker:first");
    assert_eq!(first.data.next_cursor.as_deref(), Some("1"));

    let second = get_active_decision_blockers(
        &graph,
        &ActiveDecisionBlockersRequest {
            filters: DecisionBlockerFilters {
                topic_keys: vec!["billing".to_owned()],
                required_owner_ids: vec!["actor:billing-owner".to_owned()],
                ..DecisionBlockerFilters::default()
            },
            limit: 1,
            cursor: first.data.next_cursor,
        },
    )?;

    assert_eq!(second.result_count, 1);
    assert!(!second.truncated);
    assert_eq!(second.data.items[0].id, "blocker:second");
    assert_eq!(second.data.next_cursor, None);

    Ok(())
}

#[test]
fn notification_candidates_use_thresholds_and_dedupe_keys() -> Result<()> {
    let graph = graph_from_events([test_event(
        1,
        EventType::BlockerReported,
        "agent:worker",
        json!({
            "blocker_id": "blocker:topic-only",
            "blocked_actor_id": "agent:worker",
            "decision_id": null,
            "topic_keys": ["billing", "rollout"],
            "blocked_ref": "issue:123",
            "blocked_ref_type": "issue",
            "reason": "Need human approval before continuing rollout",
            "priority": "p1",
            "last_progress_at": "2026-01-01T00:00:00Z",
            "required_owner_id": "actor:owner"
        }),
        "2026-01-01T00:00:00Z",
    )])?;

    let too_early = get_blocker_notification_candidates(
        &graph,
        &BlockerNotificationCandidatesRequest {
            now: ts("2026-01-01T00:14:59Z"),
            policy_version: "default-v1".to_owned(),
            limit: 10,
            cursor: None,
        },
    )?;
    assert_eq!(too_early.result_count, 0);

    let response = get_blocker_notification_candidates(
        &graph,
        &BlockerNotificationCandidatesRequest {
            now: ts("2026-01-01T00:15:00Z"),
            policy_version: "default-v1".to_owned(),
            limit: 10,
            cursor: None,
        },
    )?;

    assert_eq!(response.result_count, 1);
    let candidate = &response.data.items[0];
    assert_eq!(candidate.blocker_id, "blocker:topic-only");
    assert_eq!(candidate.channel, "direct");
    assert_eq!(candidate.threshold_rule, "p1_direct_15m");
    assert_eq!(
        candidate.dedupe_key,
        "tenant:default|topic:billing+rollout|state:active|blocked_actor:agent:worker|required_owner:actor:owner|priority:p1"
    );
    assert_eq!(candidate.source_event_ids, vec![1]);
    assert_eq!(
        candidate.notification_state.state,
        BlockerNotificationStateKind::None
    );

    Ok(())
}

fn graph_from_events(events: impl IntoIterator<Item = Event>) -> Result<MemoryGraph> {
    let ledger = InMemoryEventLedger::new();
    for event in events {
        ledger.append(event)?;
    }
    let graph = MemoryGraph::default();
    rebuild_graph(&ledger, &graph)?;
    Ok(graph)
}

fn test_event(
    sequence: u128,
    event_type: EventType,
    actor_id: &str,
    payload: serde_json::Value,
    timestamp: &str,
) -> Event {
    Event {
        tenant_id: Default::default(),
        event_id: None,
        event_uuid: Uuid::from_u128(sequence),
        correlation_id: Some("blocker-query-test".to_owned()),
        causation_event_id: None,
        event_type,
        actor_id: actor_id.to_owned(),
        source: EventSource::Api,
        source_ref: Some("blocker-query-test".to_owned()),
        payload,
        ts: Some(ts(timestamp)),
    }
}

fn ts(timestamp: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(timestamp)
        .expect("test timestamp parses")
        .with_timezone(&Utc)
}

fn relation_from_query(cypher: &str) -> Result<RelationKind> {
    for relation in RelationKind::ALL {
        if cypher.contains(&format!("`{}`", relation.table_name())) {
            return Ok(relation);
        }
    }
    Err(query_error(format!("unknown relation in query: {cypher}")).into())
}

#[derive(Debug, Default)]
struct FixtureGraph {
    decisions: BTreeMap<String, (String, String, Vec<String>)>,
    actors: BTreeSet<String>,
    evidence: BTreeMap<String, String>,
    options: BTreeMap<String, (String, String)>,
    hypotheses: BTreeMap<String, String>,
    edges: BTreeSet<(RelationKind, String, String)>,
    /// Decision id -> project address; a decision not listed here is filed under a fixture
    /// person's personal project.
    decision_projects: BTreeMap<String, String>,
    /// Registered project handle -> display name.
    project_names: BTreeMap<String, String>,
}

impl FixtureGraph {
    fn project_of(&self, decision_id: &str) -> GraphValue {
        GraphValue::String(
            self.decision_projects
                .get(decision_id)
                .cloned()
                .unwrap_or_else(|| "personal:human:fixture".to_owned()),
        )
    }

    fn sample() -> Self {
        let mut graph = Self::default();
        graph
            .decision_projects
            .insert("d1".to_owned(), "billing".to_owned());
        graph
            .project_names
            .insert("billing".to_owned(), "Billing".to_owned());
        graph.decisions.insert(
            "d1".to_owned(),
            (
                "Pick queue".to_owned(),
                "Need reliability".to_owned(),
                vec!["infra".to_owned(), "latency".to_owned()],
            ),
        );
        graph.decisions.insert(
            "d2".to_owned(),
            (
                "Keep sync path".to_owned(),
                "Prefer simplicity".to_owned(),
                vec!["infra".to_owned()],
            ),
        );
        graph
            .hypotheses
            .insert("h1".to_owned(), "Queue improves p95".to_owned());
        graph
            .evidence
            .insert("e1".to_owned(), "Kuzu supports graph projection".to_owned());
        graph.options.insert(
            "o1".to_owned(),
            (
                "Synchronous path".to_owned(),
                "Keep request processing inline".to_owned(),
            ),
        );
        graph.options.insert(
            "o2".to_owned(),
            (
                "Async queue".to_owned(),
                "Use durable queued handoff".to_owned(),
            ),
        );
        graph.actors.extend(
            ["actor:1", "actor:2", "actor:3", "actor:4"]
                .into_iter()
                .map(str::to_owned),
        );

        graph.edges.insert((
            RelationKind::ProposedBy,
            "d1".to_owned(),
            "actor:1".to_owned(),
        ));
        graph.edges.insert((
            RelationKind::AcceptedBy,
            "d1".to_owned(),
            "actor:2".to_owned(),
        ));
        graph
            .edges
            .insert((RelationKind::HasOption, "d1".to_owned(), "o1".to_owned()));
        graph
            .edges
            .insert((RelationKind::HasOption, "d1".to_owned(), "o2".to_owned()));
        graph
            .edges
            .insert((RelationKind::Chose, "d1".to_owned(), "o2".to_owned()));
        graph
            .edges
            .insert((RelationKind::BasedOn, "d1".to_owned(), "e1".to_owned()));
        graph
            .edges
            .insert((RelationKind::PremisedOn, "o2".to_owned(), "h1".to_owned()));
        graph
            .edges
            .insert((RelationKind::Supports, "e1".to_owned(), "h1".to_owned()));

        graph.edges.insert((
            RelationKind::ProposedBy,
            "d2".to_owned(),
            "actor:3".to_owned(),
        ));
        graph.edges.insert((
            RelationKind::RejectedBy,
            "d2".to_owned(),
            "actor:4".to_owned(),
        ));
        graph
    }
}

impl GraphView for FixtureGraph {
    fn upsert_node(&self, _kind: NodeKind, _id: &str, _properties: &GraphProperties) -> Result<()> {
        Ok(())
    }

    fn upsert_edge(
        &self,
        _kind: RelationKind,
        _from_id: &str,
        _to_id: &str,
        _properties: &GraphProperties,
    ) -> Result<()> {
        Ok(())
    }

    fn query(&self, cypher: &str, params: &GraphParams) -> Result<Vec<GraphRow>> {
        if cypher.contains("RETURN node.id AS id") {
            if cypher.contains("`Decision`") {
                return Ok(self
                    .decisions
                    .iter()
                    .map(|(id, (title, rationale, topics))| {
                        GraphRow::from([
                            ("id".to_owned(), GraphValue::String(id.clone())),
                            ("title".to_owned(), GraphValue::String(title.clone())),
                            (
                                "rationale".to_owned(),
                                GraphValue::String(rationale.clone()),
                            ),
                            (
                                "topic_keys".to_owned(),
                                GraphValue::StringList(topics.clone()),
                            ),
                            ("project".to_owned(), self.project_of(id)),
                            ("source".to_owned(), GraphValue::String("agent".to_owned())),
                        ])
                    })
                    .collect());
            }
            if cypher.contains("`Project`") {
                return Ok(self
                    .project_names
                    .iter()
                    .map(|(handle, display_name)| {
                        GraphRow::from([
                            ("id".to_owned(), GraphValue::String(handle.clone())),
                            (
                                "display_name".to_owned(),
                                GraphValue::String(display_name.clone()),
                            ),
                        ])
                    })
                    .collect());
            }
            if cypher.contains("`Actor`") {
                return Ok(self
                    .actors
                    .iter()
                    .map(|id| {
                        GraphRow::from([
                            ("id".to_owned(), GraphValue::String(id.clone())),
                            ("source".to_owned(), GraphValue::String("agent".to_owned())),
                            ("source_ref".to_owned(), GraphValue::String(id.clone())),
                        ])
                    })
                    .collect());
            }
            if cypher.contains("`Evidence`") {
                return Ok(self
                    .evidence
                    .iter()
                    .map(|(id, content)| {
                        GraphRow::from([
                            ("id".to_owned(), GraphValue::String(id.clone())),
                            ("content".to_owned(), GraphValue::String(content.clone())),
                        ])
                    })
                    .collect());
            }
            if cypher.contains("`Option`") {
                return Ok(self
                    .options
                    .iter()
                    .map(|(id, (label, description))| {
                        GraphRow::from([
                            ("id".to_owned(), GraphValue::String(id.clone())),
                            ("label".to_owned(), GraphValue::String(label.clone())),
                            (
                                "description".to_owned(),
                                GraphValue::String(description.clone()),
                            ),
                        ])
                    })
                    .collect());
            }
            if cypher.contains("`Hypothesis`") {
                return Ok(self
                    .hypotheses
                    .iter()
                    .map(|(id, statement)| {
                        GraphRow::from([
                            ("id".to_owned(), GraphValue::String(id.clone())),
                            (
                                "statement".to_owned(),
                                GraphValue::String(statement.clone()),
                            ),
                        ])
                    })
                    .collect());
            }
            // The fixture records no questions (hivemind-zdsh.16).
            if cypher.contains("`Question`") {
                return Ok(Vec::new());
            }
            // Nor reaffirmations: no one in the fixture said a decision still holds
            // (hivemind-ottw.3, whose markers read them for every page of matches).
            if cypher.contains("`Reaffirmation`") {
                return Ok(Vec::new());
            }
        }

        if cypher.contains("RETURN from.id AS from_id, to.id AS to_id") {
            let relation = relation_from_query(cypher)?;
            return Ok(self
                .edges
                .iter()
                .filter(|(kind, _, _)| *kind == relation)
                .map(|(_, from, to)| {
                    GraphRow::from([
                        ("from_id".to_owned(), GraphValue::String(from.clone())),
                        ("to_id".to_owned(), GraphValue::String(to.clone())),
                    ])
                })
                .collect());
        }

        if cypher.contains("RETURN count(rel) AS count;") {
            let relation = relation_from_query(cypher)?;
            let incoming = cypher.contains("<-[rel:");
            let id = match params.get("id") {
                Some(GraphValue::String(id)) => id,
                _ => return Err(query_error("missing id param").into()),
            };
            let count = self
                .edges
                .iter()
                .filter(|(kind, from, to)| {
                    *kind == relation && if incoming { to == id } else { from == id }
                })
                .count();
            return Ok(vec![GraphRow::from([(
                "count".to_owned(),
                GraphValue::Int(i64::try_from(count).unwrap_or(0)),
            )])]);
        }

        if cypher.contains("MATCH (d:`Decision` {id: $id}) RETURN d.id AS id") {
            let id = match params.get("id") {
                Some(GraphValue::String(id)) => id,
                _ => return Err(query_error("missing id param").into()),
            };
            if let Some((title, rationale, topics)) = self.decisions.get(id) {
                return Ok(vec![GraphRow::from([
                    ("id".to_owned(), GraphValue::String(id.clone())),
                    ("title".to_owned(), GraphValue::String(title.clone())),
                    (
                        "rationale".to_owned(),
                        GraphValue::String(rationale.clone()),
                    ),
                    (
                        "topic_keys".to_owned(),
                        GraphValue::StringList(topics.clone()),
                    ),
                    ("project".to_owned(), self.project_of(id)),
                ])]);
            }
            return Ok(Vec::new());
        }

        // Handle the premised_on_hypothesis_ids UNION Cypher (2-hop + direct).
        if cypher.contains("UNION") && cypher.contains("hypothesis_id") && cypher.contains("$id") {
            let decision_id = match params.get("id") {
                Some(GraphValue::String(id)) => id,
                _ => return Err(query_error("missing id param").into()),
            };
            let mut ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let chosen_options: Vec<String> = self
                .edges
                .iter()
                .filter(|(kind, from, _)| *kind == RelationKind::Chose && from == decision_id)
                .map(|(_, _, to)| to.clone())
                .collect();
            for opt_id in &chosen_options {
                for (kind, from, to) in &self.edges {
                    if *kind == RelationKind::PremisedOn && from == opt_id {
                        ids.insert(to.clone());
                    }
                }
            }
            for (kind, from, to) in &self.edges {
                if *kind == RelationKind::PremisedOnDirect && from == decision_id {
                    ids.insert(to.clone());
                }
            }
            return Ok(ids
                .into_iter()
                .map(|id| GraphRow::from([("hypothesis_id".to_owned(), GraphValue::String(id))]))
                .collect());
        }

        for (relation, alias) in [
            (RelationKind::HasOption, "option_id"),
            (RelationKind::Chose, "option_id"),
            (RelationKind::BasedOn, "evidence_id"),
            (RelationKind::PremisedOn, "hypothesis_id"),
        ] {
            if cypher.contains(&format!("[:`{}`]", relation.table_name())) {
                let decision_id = match params.get("id") {
                    Some(GraphValue::String(id)) => id,
                    _ => return Err(query_error("missing id param").into()),
                };
                let mut ids = self
                    .edges
                    .iter()
                    .filter(|(kind, from, _)| *kind == relation && from == decision_id)
                    .map(|(_, _, to)| to.clone())
                    .collect::<Vec<_>>();
                ids.sort();
                return Ok(ids
                    .into_iter()
                    .map(|value| GraphRow::from([(alias.to_owned(), GraphValue::String(value))]))
                    .collect());
            }
        }

        if cypher.contains("[r:`") && cypher.contains("AS event_origin") {
            let id = match params.get("id") {
                Some(GraphValue::String(id)) => id,
                _ => return Err(query_error("missing id param").into()),
            };
            let relation = relation_from_query(cypher)?;
            let incoming = cypher.contains("<-[r:`");
            let mut neighbors: Vec<String> = self
                .edges
                .iter()
                .filter(|(kind, from, to)| {
                    *kind == relation && if incoming { to == id } else { from == id }
                })
                .map(
                    |(_, from, to)| {
                        if incoming {
                            from.clone()
                        } else {
                            to.clone()
                        }
                    },
                )
                .collect();
            neighbors.sort();
            return Ok(neighbors
                .into_iter()
                .map(|other_id| {
                    GraphRow::from([
                        ("id".to_owned(), GraphValue::String(other_id)),
                        ("event_origin".to_owned(), GraphValue::Null),
                    ])
                })
                .collect());
        }

        if cypher.contains("[:`SUPERSEDES`]->(other:`Decision`)") {
            let decision_id = match params.get("id") {
                Some(GraphValue::String(id)) => id,
                _ => return Err(query_error("missing id param").into()),
            };
            let mut ids = self
                .edges
                .iter()
                .filter(|(kind, from, _)| *kind == RelationKind::Supersedes && from == decision_id)
                .map(|(_, _, to)| to.clone())
                .collect::<Vec<_>>();
            ids.sort();
            return Ok(ids
                .into_iter()
                .map(|id| GraphRow::from([("id".to_owned(), GraphValue::String(id))]))
                .collect());
        }

        if cypher.contains("(other:`Decision`)-[:`SUPERSEDES`]->(d:`Decision`") {
            let decision_id = match params.get("id") {
                Some(GraphValue::String(id)) => id,
                _ => return Err(query_error("missing id param").into()),
            };
            let mut ids = self
                .edges
                .iter()
                .filter(|(kind, _, to)| *kind == RelationKind::Supersedes && to == decision_id)
                .map(|(_, from, _)| from.clone())
                .collect::<Vec<_>>();
            ids.sort();
            return Ok(ids
                .into_iter()
                .map(|id| GraphRow::from([("id".to_owned(), GraphValue::String(id))]))
                .collect());
        }

        Err(query_error(format!("unsupported query in fixture: {cypher}")).into())
    }

    fn wipe(&self) -> Result<()> {
        Ok(())
    }
}

#[test]
fn get_decision_returns_neighbors_and_derived_status() -> Result<()> {
    let graph = FixtureGraph::sample();
    let response = get_decision(&graph, "d1")?;
    assert_eq!(response.result_count, 1);
    assert!(!response.truncated);
    let decision = response
        .data
        .ok_or_else(|| query_error("decision exists"))?;
    assert_eq!(decision.id, "d1");
    assert_eq!(decision.status, DecisionStatus::Accepted);
    assert_eq!(decision.chosen_option_id.as_deref(), Some("o2"));
    assert_eq!(decision.option_ids, vec!["o1".to_owned(), "o2".to_owned()]);
    assert_eq!(decision.evidence_ids, vec!["e1".to_owned()]);
    assert_eq!(decision.hypotheses.len(), 1);
    assert_eq!(decision.hypotheses[0].id, "h1");
    assert_eq!(decision.hypotheses[0].status, HypothesisStatus::Supported);
    Ok(())
}

#[test]
fn get_relevant_decisions_filters_by_status() -> Result<()> {
    let graph = FixtureGraph::sample();
    let response = get_relevant_decisions(&graph, "infra", Some(DecisionStatus::Rejected))?;
    assert_eq!(response.result_count, 1);
    assert_eq!(response.data.len(), 1);
    assert_eq!(response.data[0].decision.id, "d2");
    assert_eq!(response.data[0].decision.status, DecisionStatus::Rejected);
    Ok(())
}

#[test]
fn search_decisions_matches_title_rationale_topic_status_and_actor() -> Result<()> {
    let graph = FixtureGraph::sample();
    let response = search_decisions(
        &graph,
        &SearchDecisionRequest {
            query: Some("queue".to_owned()),
            topic_keys: vec!["infra".to_owned()],
            statuses: vec![DecisionStatus::Accepted],
            actor_ids: vec!["actor:2".to_owned()],
            sources: vec!["agent".to_owned()],
            since: None,
            until: None,
            limit: 10,
            cursor: None,
            project: None,
        },
    )?;

    assert_eq!(response.result_count, 1);
    let result = &response.data.items[0];
    assert_eq!(result.decision.id, "d1");
    assert_eq!(result.decision.status, DecisionStatus::Accepted);
    assert_eq!(result.rank, 1);
    assert!(result.matched_fields.contains(&"decision.title".to_owned()));
    assert_eq!(result.graph_context.actor_ids, vec!["actor:1", "actor:2"]);

    let rationale_response = search_decisions(
        &graph,
        &SearchDecisionRequest {
            query: Some("simplicity".to_owned()),
            statuses: vec![DecisionStatus::Rejected],
            limit: 10,
            ..SearchDecisionRequest::default()
        },
    )?;
    assert_eq!(rationale_response.data.items[0].decision.id, "d2");
    assert!(rationale_response.data.items[0]
        .matched_fields
        .contains(&"decision.rationale".to_owned()));
    Ok(())
}

#[test]
fn search_decisions_matches_graph_context_text() -> Result<()> {
    let graph = FixtureGraph::sample();
    for (query, field, kind) in [
        ("Kuzu", "evidence.content", NodeKind::Evidence),
        ("p95", "hypothesis.statement", NodeKind::Hypothesis),
        ("async", "option.label", NodeKind::Option),
    ] {
        let response = search_decisions(
            &graph,
            &SearchDecisionRequest {
                query: Some(query.to_owned()),
                limit: 10,
                ..SearchDecisionRequest::default()
            },
        )?;

        assert_eq!(response.result_count, 1, "query {query}");
        let result = &response.data.items[0];
        assert_eq!(result.decision.id, "d1");
        assert_eq!(result.rank, 3);
        assert!(result.matched_fields.contains(&field.to_owned()));
        assert!(
            result
                .graph_context
                .matched_nodes
                .iter()
                .any(|node| node.kind == kind && node.field == field),
            "matched node missing for {field}"
        );
    }
    Ok(())
}

#[test]
fn search_decisions_paginates_in_deterministic_order() -> Result<()> {
    let graph = FixtureGraph::sample();
    let first = search_decisions(
        &graph,
        &SearchDecisionRequest {
            topic_keys: vec!["infra".to_owned()],
            limit: 1,
            ..SearchDecisionRequest::default()
        },
    )?;

    assert_eq!(first.result_count, 1);
    assert!(first.truncated);
    assert_eq!(first.data.total_matches, 2);
    assert_eq!(first.data.items[0].decision.id, "d1");
    assert_eq!(first.data.next_cursor.as_deref(), Some("1"));

    let second = search_decisions(
        &graph,
        &SearchDecisionRequest {
            topic_keys: vec!["infra".to_owned()],
            limit: 1,
            cursor: first.data.next_cursor,
            ..SearchDecisionRequest::default()
        },
    )?;

    assert_eq!(second.result_count, 1);
    assert!(!second.truncated);
    assert_eq!(second.data.items[0].decision.id, "d2");
    assert_eq!(second.data.next_cursor, None);
    Ok(())
}

#[test]
fn a_search_reports_every_status_as_the_one_by_one_derivation_does() -> Result<()> {
    // A search reads the statuses of the whole ledger in bulk (hivemind-7jon8). Every decision
    // reads superseded, rejected, contested, accepted or proposed, and every premise refuted,
    // supported or open, exactly as `derive_decision_status` and `derive_hypothesis_status` give.
    let graph = super::test_fixtures::attention_scenario()?.graph()?;
    let response = search_decisions(
        &graph,
        &SearchDecisionRequest {
            limit: 200,
            ..SearchDecisionRequest::default()
        },
    )?;
    assert!(!response.truncated);
    assert_eq!(response.data.items.len(), response.data.total_matches);

    let mut decision_statuses = BTreeSet::new();
    let mut premise_statuses = Vec::new();
    for item in &response.data.items {
        let status = derive_decision_status(&graph, &item.decision.id)?;
        assert_eq!(item.decision.status, status, "{}", item.decision.id);
        decision_statuses.insert(status);
        for hypothesis in &item.graph_context.hypotheses {
            let status = derive_hypothesis_status(&graph, &hypothesis.id)?;
            assert_eq!(hypothesis.status, status, "{}", hypothesis.id);
            premise_statuses.push(status);
        }
    }

    for status in [
        DecisionStatus::Proposed,
        DecisionStatus::Rejected,
        DecisionStatus::Contested,
        DecisionStatus::Superseded,
    ] {
        assert!(
            decision_statuses.contains(&status),
            "no {status:?} decision"
        );
    }
    for status in [
        HypothesisStatus::Open,
        HypothesisStatus::Supported,
        HypothesisStatus::Refuted,
    ] {
        assert!(premise_statuses.contains(&status), "no {status:?} premise");
    }
    Ok(())
}

/// The ids a search over February 2026 finds.
fn february_window_ids(ledger: &impl EventLedger, graph: &MemoryGraph) -> Result<Vec<String>> {
    let response = search_decisions_with_ledger(
        &QueryContext::local(),
        ledger,
        graph,
        &SearchDecisionRequest {
            since: Some("2026-02-01T00:00:00Z".parse().expect("time parses")),
            until: Some("2026-02-28T00:00:00Z".parse().expect("time parses")),
            limit: 10,
            ..SearchDecisionRequest::default()
        },
    )?;
    Ok(response
        .data
        .items
        .into_iter()
        .map(|item| item.decision.id)
        .collect())
}

#[test]
fn a_time_window_dates_decisions_from_the_graph_alone() -> Result<()> {
    // The window needs only when each decision was decided, which the graph holds; reading every
    // event of a cell's ledger to learn it kept a plain `search` with `since`/`until` from
    // answering (hivemind-7jon8).
    let scenario = Scenario::new();
    for (id, at) in [
        ("d:january", "2026-01-10T00:00:00Z"),
        ("d:february", "2026-02-10T00:00:00Z"),
        ("d:march", "2026-03-10T00:00:00Z"),
    ] {
        scenario.decision(id, id, "human:alice", at)?;
    }
    let graph = scenario.graph()?;

    let whole = february_window_ids(scenario.ledger(), &graph)?;
    let typed = february_window_ids(
        &super::test_fixtures::TypedReadsOnly(scenario.ledger()),
        &graph,
    )?;
    assert_eq!(whole, vec!["d:february".to_owned()]);
    assert_eq!(typed, whole);
    Ok(())
}

/// The ids a search from `since` through `until` finds, sorted.
fn window_ids(
    ledger: &impl EventLedger,
    graph: &MemoryGraph,
    since: &str,
    until: &str,
) -> Result<Vec<String>> {
    let response = search_decisions_with_ledger(
        &QueryContext::local(),
        ledger,
        graph,
        &SearchDecisionRequest {
            since: Some(since.parse().expect("time parses")),
            until: Some(until.parse().expect("time parses")),
            limit: 10,
            ..SearchDecisionRequest::default()
        },
    )?;
    let mut ids: Vec<String> = response
        .data
        .items
        .into_iter()
        .map(|item| item.decision.id)
        .collect();
    ids.sort();
    Ok(ids)
}

#[test]
fn a_time_window_finds_a_classifier_draft_by_when_it_was_said() -> Result<()> {
    // A draft has no proposal to date it by; the graph dates it by the turn it was said in, as
    // `GET /v1/graph` does, and a classification that comes later does not move it (hivemind-23xw6).
    let scenario = Scenario::new();
    scenario.decision(
        "d:february",
        "d:february",
        "human:alice",
        "2026-02-10T00:00:00Z",
    )?;
    let draft = scenario.classified_decision_said_at(
        "agent:claude:classifier",
        "2026-03-05T09:00:00Z",
        "Said in February, classified in March",
        None,
        Some("2026-02-12T10:00:00Z"),
    )?;
    let undated = scenario.classified_decision(
        "agent:claude:classifier",
        "2026-02-20T09:00:00Z",
        "Said when it was classified",
        None,
    )?;
    let graph = scenario.graph()?;

    let mut february = vec!["d:february".to_owned(), draft.clone(), undated.clone()];
    february.sort();
    assert_eq!(
        window_ids(
            scenario.ledger(),
            &graph,
            "2026-02-01T00:00:00Z",
            "2026-02-28T00:00:00Z"
        )?,
        february
    );
    assert!(window_ids(
        scenario.ledger(),
        &graph,
        "2026-03-01T00:00:00Z",
        "2026-03-31T00:00:00Z"
    )?
    .is_empty());
    Ok(())
}

/// One decision per `(id, title, rationale)`, filed by a human with no options or evidence.
fn titled_decisions(decisions: &[(&str, &str, &str)]) -> Result<Scenario> {
    let scenario = Scenario::new();
    for (id, title, rationale) in decisions {
        scenario.proposal(
            "human:alice",
            "2026-01-01T00:00:00Z",
            json!({
                "decision_id": id,
                "title": title,
                "rationale": rationale,
                "topic_keys": ["fluent"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
        )?;
    }
    Ok(scenario)
}

/// `(decision id, missing terms)` for each item of a fluent search, in the order returned.
type FluentItems = Vec<(String, Vec<String>)>;

fn fluent_answer(
    scenario: &Scenario,
    query: &str,
    limit: usize,
) -> Result<(FluentItems, DecisionSearchResults)> {
    let graph = scenario.graph()?;
    let response = search_decisions_fluent(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &SearchDecisionRequest {
            query: Some(query.to_owned()),
            limit,
            ..SearchDecisionRequest::default()
        },
        false,
    )?;
    let items = response
        .data
        .items
        .iter()
        .map(|item| (item.decision.id.clone(), item.missing_terms.clone()))
        .collect();
    Ok((items, response.data))
}

fn sign_in_and_pricing() -> Result<Scenario> {
    titled_decisions(&[
        (
            "d:signin",
            "Sign-in keeps WorkOS unless a token is stored",
            "An unreadable login metadata falls back to the token card.",
        ),
        (
            "d:pricing",
            "Pricing is chosen after the trial",
            "Testers answer a real price more honestly than a hypothetical one.",
        ),
        (
            "d:both",
            "Sign-in and pricing share one account page",
            "One account covers the login and the plan.",
        ),
        (
            "d:unrelated",
            "Use Postgres for the hosted cell",
            "The cell needs shared storage.",
        ),
    ])
}

#[test]
fn fluent_search_returns_full_matches_first_then_close_matches_naming_what_they_lack() -> Result<()>
{
    let (items, data) = fluent_answer(&sign_in_and_pricing()?, "sign-in pricing", 10)?;

    assert_eq!(
        items,
        vec![
            ("d:both".to_owned(), vec![]),
            ("d:pricing".to_owned(), vec!["sign-in".to_owned()]),
            ("d:signin".to_owned(), vec!["pricing".to_owned()]),
        ],
        "the decision about both first, then each one about either, saying what it lacks"
    );
    assert_eq!(data.total_matches, 3);
    Ok(())
}

#[test]
fn fluent_search_puts_the_close_match_whose_title_carries_the_words_first() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            // "beta" only in the rationale; the id sorts first.
            "d:aaa-buried",
            "Alpha page layout",
            "Rollout is gated on beta feedback from the first testers.",
        ),
        (
            "d:zzz-titled",
            "Alpha beta rollout",
            "Testers see it first.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, "alpha beta gamma", 10)?;

    // Each lacks "gamma" and both match in the title, so the rank tier and the id alone would put
    // d:aaa-buried first. The decision whose title carries both words is the likelier answer.
    assert_eq!(
        items,
        vec![
            ("d:zzz-titled".to_owned(), vec!["gamma".to_owned()]),
            ("d:aaa-buried".to_owned(), vec!["gamma".to_owned()]),
        ]
    );
    Ok(())
}

#[test]
fn fluent_search_puts_a_close_match_about_the_question_before_a_decision_that_only_holds_its_words(
) -> Result<()> {
    let scenario = titled_decisions(&[
        (
            // Says all three words, in its rationale, and none in its title (hivemind-eral).
            "d:aaa-collector",
            "Triage gate runs on a local model",
            "The service was called Atlas in the first demos, and it is still called that in the pitch.",
        ),
        (
            "d:zzz-name",
            "Name the service Atlas",
            "A short name that says what the record does.",
        ),
        (
            "d:other",
            "Adopt async queue for billing",
            "Billing needs retries.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, "service called atlas", 10)?;

    // The decision that names the product lacks "called" and still comes first: its title carries
    // more of the question than the decision that holds every word in a rationale, which comes
    // next, then nothing else.
    assert_eq!(
        items,
        vec![
            ("d:zzz-name".to_owned(), vec!["called".to_owned()]),
            ("d:aaa-collector".to_owned(), vec![]),
        ]
    );
    Ok(())
}

#[test]
fn fluent_search_puts_the_close_match_whose_title_carries_more_of_the_question_before_one_that_lacks_fewer(
) -> Result<()> {
    let scenario = titled_decisions(&[
        (
            // Lacks only "zebra", and holds three of the other four only in its rationale.
            "d:aaa-collector",
            "Billing notes",
            "We adopt the async queue for it.",
        ),
        (
            // Lacks "billing" and "zebra", and carries the three words it has in its title.
            "d:zzz-titled",
            "Adopt async queue",
            "Testers see it first.",
        ),
        (
            "d:db",
            "Use Postgres for the hosted cell",
            "The cell needs shared storage.",
        ),
        (
            "d:ui",
            "Two columns for the layout",
            "A reader scans left to right.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, "adopt async queue billing zebra", 10)?;

    // The decision whose title says the question comes first, though it lacks one word more
    // (hivemind-tfde): what a decision is about is where its words sit, not how few it lacks.
    assert_eq!(
        items,
        vec![
            (
                "d:zzz-titled".to_owned(),
                vec!["billing".to_owned(), "zebra".to_owned()]
            ),
            ("d:aaa-collector".to_owned(), vec!["zebra".to_owned()]),
        ]
    );
    Ok(())
}

#[test]
fn fluent_search_puts_the_full_match_that_says_the_words_in_its_title_first() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            // The id sorts first, and its title holds one word, so the rank tier ties them.
            "d:aaa-body",
            "Billing notes",
            "We adopt the async queue for it.",
        ),
        (
            "d:zzz-title",
            "Adopt async queue for billing",
            "Testers see it first.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, "adopt async queue billing", 10)?;

    assert_eq!(
        items,
        vec![
            ("d:zzz-title".to_owned(), vec![]),
            ("d:aaa-body".to_owned(), vec![]),
        ]
    );
    Ok(())
}

#[test]
fn fluent_search_matches_inflected_words_the_literal_search_misses() -> Result<()> {
    let scenario = titled_decisions(&[(
        "d:demo",
        "Demo cell storage moves to shared Postgres",
        "One database for every cell.",
    )])?;
    let graph = scenario.graph()?;
    let literal = search_decisions_with_ledger(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &SearchDecisionRequest {
            query: Some("moving storages".to_owned()),
            ..SearchDecisionRequest::default()
        },
    )?;
    assert_eq!(literal.result_count, 0, "search stays literal");

    let (items, _) = fluent_answer(&scenario, "moving storages", 10)?;
    assert_eq!(items, vec![("d:demo".to_owned(), vec![])]);
    Ok(())
}

#[test]
fn fluent_search_matches_the_other_form_of_a_word_the_literal_search_misses() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            "d:history",
            "Status history lists only what the log gives the UI",
            "The server has no time for acceptance, rejection or supersession.",
        ),
        (
            "d:unrelated",
            "Use Postgres for the hosted cell",
            "The cell needs shared storage.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, "status history superseded", 10)?;
    assert_eq!(
        items,
        vec![("d:history".to_owned(), vec![])],
        "superseded finds supersession, in full"
    );

    let graph = scenario.graph()?;
    let literal = search_decisions_with_ledger(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &SearchDecisionRequest {
            query: Some("status history superseded".to_owned()),
            ..SearchDecisionRequest::default()
        },
    )?;
    assert_eq!(literal.result_count, 0, "search stays literal");
    Ok(())
}

#[test]
fn fluent_search_finds_a_decision_through_a_stand_in_word() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            "d:ui",
            "The UI names every agent 'an agent'",
            "A reader needs to know a person from an agent.",
        ),
        (
            "d:unrelated",
            "Use Postgres for the hosted cell",
            "The cell needs shared storage.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, "interface agent", 10)?;

    assert_eq!(items, vec![("d:ui".to_owned(), vec![])]);
    Ok(())
}

#[test]
fn a_decision_with_the_word_asked_for_comes_before_one_with_a_stand_in() -> Result<()> {
    let scenario = titled_decisions(&[
        // Both match every term, in the title. The id of the stand-in one sorts first.
        ("d:aaa-stand-in", "UI layout", "Two columns."),
        ("d:zzz-word", "Interface layout", "Two columns."),
        // Both lack "layout"; the id of the stand-in one sorts first here too.
        ("d:mmm-close-stand-in", "UI colours", "Dark and light."),
        ("d:nnn-close", "Interface colours", "Dark and light."),
    ])?;

    let (items, _) = fluent_answer(&scenario, "interface layout", 10)?;

    assert_eq!(
        items,
        vec![
            ("d:zzz-word".to_owned(), vec![]),
            ("d:aaa-stand-in".to_owned(), vec![]),
            ("d:nnn-close".to_owned(), vec!["layout".to_owned()]),
            ("d:mmm-close-stand-in".to_owned(), vec!["layout".to_owned()]),
        ],
        "full matches before close ones; within each, the word before its stand-in"
    );
    Ok(())
}

#[test]
fn an_everyday_stand_in_alone_in_a_rationale_or_a_title_counts_for_nothing_toward_the_close_bar(
) -> Result<()> {
    // "presentation layout" finds nothing that lacks "layout" while "presentation" is all the
    // decision shares with it. The everyday groups hold words used in their everyday sense: who
    // brings the cake to the retirement presentation is not about the pitch deck, nor is a
    // question about a cafe's rebrand about the website's renaming (hivemind-k25y8,
    // hivemind-4fzjf).
    let scenario = titled_decisions(&[
        // The rationale says "deck"; the title and the topic keys say nothing of a presentation.
        ("d:rationale", "Colours of the page", "The deck stays dark."),
        // The title says "deck", the topic keys do not.
        ("d:title-alone", "Deck colours", "Dark and light."),
    ])?;
    // The title and the topic keys both say "deck": the decision is about the presentation, yet
    // it holds no other word of the question.
    titled_proposal(&scenario, "d:about", "Deck colours", &["deck"])?;

    let (items, _) = fluent_answer(&scenario, "presentation layout", 10)?;

    assert_eq!(
        items,
        Vec::<(String, Vec<String>)>::new(),
        "an everyday stand-in with no company is not a word of the question"
    );
    Ok(())
}

#[test]
fn an_everyday_stand_in_beside_a_word_of_the_title_is_a_whole_word_when_the_decision_is_about_it(
) -> Result<()> {
    // The title holds "layout" and, with the topic keys, says "deck": company, and about it.
    let scenario = titled_decisions(&[(
        "d:rationale",
        "Colours of the page",
        "The deck stays dark, with the layout kept.",
    )])?;
    titled_proposal(&scenario, "d:about", "Deck layout", &["deck"])?;

    let (items, _) = fluent_answer(&scenario, "presentation layout margins", 10)?;

    assert_eq!(
        items,
        vec![("d:about".to_owned(), vec!["margins".to_owned()])],
        "two of three terms: the stand-in is a whole word beside the title's \"layout\"; a rationale that holds one of them is not company"
    );
    Ok(())
}

#[test]
fn an_everyday_stand_in_beside_two_words_of_a_rationale_is_company() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            "d:two",
            "Deck colours",
            "Wide margins and generous spacing.",
        ),
        ("d:one", "Deck shades", "Wide margins."),
    ])?;

    let (items, _) = fluent_answer(&scenario, "presentation margins spacing layout", 10)?;

    assert_eq!(
        items,
        vec![("d:two".to_owned(), vec!["layout".to_owned()])],
        "the rationale holds two more words, one is chance"
    );
    Ok(())
}

#[test]
fn an_everyday_stand_in_in_a_title_that_holds_two_other_words_of_the_question_is_a_whole_word(
) -> Result<()> {
    // Three of six terms: "presentation" through the title's "deck", "names" and "agent" as words.
    let scenario = titled_decisions(&[(
        "d:deck",
        "The deck names every agent 'an agent'",
        "A reader needs to know a person from an agent.",
    )])?;

    let (items, _) = fluent_answer(
        &scenario,
        "presentation names agent colour spacing font",
        10,
    )?;

    assert_eq!(
        items,
        vec![(
            "d:deck".to_owned(),
            vec!["colour".to_owned(), "spacing".to_owned(), "font".to_owned()]
        )]
    );
    Ok(())
}

#[test]
fn a_stand_in_of_the_products_own_vocabulary_is_a_whole_word_wherever_it_sits() -> Result<()> {
    // The older groups (`supersede` and `replace`, `ui` and `interface`) say the same thing in
    // this product's own words, so a rationale that says "UI" answers a question about the
    // interface as it did before the everyday groups (hivemind-k25y8).
    assert!(FIRST_EVERYDAY_GROUP > 0 && FIRST_EVERYDAY_GROUP < WORD_GROUPS.len());
    assert_eq!(WORD_GROUPS[FIRST_EVERYDAY_GROUP][0], "competitor");
    assert_eq!(WORD_GROUPS[FIRST_EVERYDAY_GROUP - 1][0], "browser");
    let scenario =
        titled_decisions(&[("d:rationale", "Colours of the page", "The UI stays dark.")])?;

    let (items, _) = fluent_answer(&scenario, "interface layout", 10)?;

    assert_eq!(
        items,
        vec![("d:rationale".to_owned(), vec!["layout".to_owned()])]
    );
    Ok(())
}

#[test]
fn literal_search_still_requires_every_term_and_never_reports_missing_terms() -> Result<()> {
    let scenario = sign_in_and_pricing()?;
    let graph = scenario.graph()?;
    let literal = search_decisions_with_ledger(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &SearchDecisionRequest {
            query: Some("sign-in pricing".to_owned()),
            ..SearchDecisionRequest::default()
        },
    )?;
    let ids: Vec<&str> = literal
        .data
        .items
        .iter()
        .map(|item| item.decision.id.as_str())
        .collect();
    assert_eq!(ids, vec!["d:both"]);
    assert!(literal.data.items[0].missing_terms.is_empty());
    Ok(())
}

#[test]
fn both_searches_answer_with_a_malformed_assessment_row_in_the_ledger() -> Result<()> {
    let clean = sign_in_and_pricing()?;
    let dirty = sign_in_and_pricing()?;
    dirty.assessment(
        "d:both",
        "model-x",
        "prompt-x",
        json!("not an answer"),
        "2026-01-01T00:00:00Z",
    )?;

    for scenario in [&clean, &dirty] {
        let graph = scenario.graph()?;
        let literal = search_decisions_with_ledger(
            &QueryContext::local(),
            scenario.ledger(),
            &graph,
            &SearchDecisionRequest {
                query: Some("sign-in pricing".to_owned()),
                ..SearchDecisionRequest::default()
            },
        )?;
        let ids: Vec<&str> = literal
            .data
            .items
            .iter()
            .map(|item| item.decision.id.as_str())
            .collect();
        assert_eq!(ids, vec!["d:both"]);
    }
    assert_eq!(
        fluent_answer(&dirty, "sign-in pricing", 10)?.0,
        fluent_answer(&clean, "sign-in pricing", 10)?.0
    );
    // The bad row is not a model assessment of the decision: the record says none was made.
    let facts = get_record_facts(&dirty.graph()?, "d:both")?.expect("the decision is recorded");
    assert!(facts.model_assessment.is_none());
    Ok(())
}

#[test]
fn fluent_search_needs_at_least_half_the_terms() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            "d:upgrades",
            "Kafka cluster upgrades",
            "Rolling, one broker at a time.",
        ),
        ("d:retention", "Kafka retention", "Seven days is enough."),
        ("d:window", "Cluster window", "Saturday night."),
    ])?;

    let (items, _) = fluent_answer(&scenario, "kafka cluster upgrade window", 10)?;

    assert_eq!(
        items,
        vec![
            ("d:upgrades".to_owned(), vec!["window".to_owned()]),
            (
                "d:window".to_owned(),
                vec!["kafka".to_owned(), "upgrade".to_owned()]
            ),
        ],
        "three of four terms, then exactly half; one of four (d:retention) is not close enough"
    );
    Ok(())
}

/// A ledger of `count` decisions about nothing the questions below ask about, built from generic
/// words, plus `named` (id, title, rationale) decisions.
fn generic_ledger(count: usize, named: &[(&str, &str, &str)]) -> Result<Scenario> {
    let generic: Vec<(String, String, String)> = (0..count)
        .map(|index| {
            (
                format!("d:generic-{index:02}"),
                format!("The page lists option {index} for the tool"),
                "Generic wording about the query output and the text shown.".to_owned(),
            )
        })
        .collect();
    let mut decisions: Vec<(&str, &str, &str)> = generic
        .iter()
        .map(|(id, title, rationale)| (id.as_str(), title.as_str(), rationale.as_str()))
        .collect();
    decisions.extend_from_slice(named);
    titled_decisions(&decisions)
}

#[test]
fn fluent_search_answers_a_decision_two_rare_words_name_among_generic_ones() -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[(
            "d:selectors",
            "Selectors come from XPath and CSS",
            "lxml evaluates both.",
        )],
    )?;

    let (items, data) = fluent_answer(
        &scenario,
        "terminal query xpath css text extraction tool format",
        10,
    )?;

    assert_eq!(
        items.first().map(|(id, _)| id.as_str()),
        Some("d:selectors"),
        "xpath and css are held by one decision of twenty-one: that is no chance meeting"
    );
    let missing = &items[0].1;
    for term in ["terminal", "query", "text", "extraction", "tool", "format"] {
        assert!(
            missing.iter().any(|lacking| lacking == term),
            "{term} is labelled as lacking: {missing:?}"
        );
    }
    assert_eq!(data.total_matches, items.len());
    Ok(())
}

#[test]
fn fluent_search_does_not_answer_on_one_rare_word_in_a_ledger_big_enough_to_count() -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[(
            "d:selectors",
            "Selectors come from XPath",
            "lxml evaluates it.",
        )],
    )?;

    let (items, _) = fluent_answer(
        &scenario,
        "kubernetes helm xpath rollout staging cluster",
        10,
    )?;

    assert_eq!(
        items,
        Vec::new(),
        "one word of six that nobody else holds is not enough once there are counts to go by"
    );
    Ok(())
}

#[test]
fn fluent_search_does_not_answer_on_two_rare_words_held_only_in_a_rationale() -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[(
            "d:selectors",
            "Selectors are evaluated by a parser",
            "XPath and CSS selectors, evaluated by lxml.",
        )],
    )?;

    let (two, _) = fluent_answer(&scenario, "kubernetes helm rollout staging xpath css", 10)?;
    assert_eq!(
        two,
        Vec::new(),
        "two words of six in a long rationale, none in the title, is a chance meeting"
    );

    let (three, _) = fluent_answer(
        &scenario,
        "kubernetes helm rollout staging xpath css lxml",
        10,
    )?;
    assert_eq!(
        three.first().map(|(id, _)| id.as_str()),
        Some("d:selectors"),
        "three words nobody else holds are no chance meeting, wherever the decision holds them"
    );
    Ok(())
}

#[test]
fn fluent_search_lists_the_decision_whose_title_holds_the_one_word_the_question_is_about(
) -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[(
            "d:licence",
            "No commercial licence line in the README",
            "AGPL only.",
        )],
    )?;

    // "query" and "output" are held by twenty decisions of twenty-one, so every one of those is at
    // the bar (two of three) while the one decision that says "licence" holds one of three.
    let (items, _) = fluent_answer(&scenario, "licence query output", 10)?;

    assert_eq!(
        items.first().map(|(id, _)| id.as_str()),
        Some("d:licence"),
        "the word one decision of twenty-one holds, in its title, outweighs two that sit in rationales"
    );
    assert_eq!(
        items[0].1,
        vec!["query".to_owned(), "output".to_owned()],
        "it is labelled with what it lacks"
    );
    assert!(
        items.len() > 3,
        "the decisions at the bar are still listed after it"
    );
    Ok(())
}

#[test]
fn fluent_search_does_not_list_the_decision_when_the_question_is_mostly_words_nobody_holds(
) -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[(
            "d:licence",
            "No commercial licence line in the README",
            "AGPL only.",
        )],
    )?;

    // The rare word is one of four; the other three are what the ledger lacks, so they weigh most.
    let (items, _) = fluent_answer(&scenario, "licence kubernetes helm rollout", 10)?;

    assert_eq!(
        items,
        Vec::new(),
        "a rare word among words nobody holds is a chance meeting, not the subject of the question"
    );
    Ok(())
}

#[test]
fn fluent_search_does_not_list_a_decision_that_holds_the_rare_word_only_in_its_rationale(
) -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[(
            "d:readme",
            "README wording",
            "The code is AGPL, with no commercial licence.",
        )],
    )?;

    let (items, _) = fluent_answer(&scenario, "licence query output", 10)?;

    assert!(
        items.iter().all(|(id, _)| id != "d:readme"),
        "a word in a long rationale does not name the decision: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_lists_the_decision_that_holds_two_words_nobody_else_does_one_of_them_in_its_title(
) -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[
            (
                "d:leftover",
                "Leftover mass draws beyond longest completed duration",
                "Tail cut at oldest open item.",
            ),
            ("d:forecast-a", "Forecast shows percentiles", "Wording."),
            ("d:forecast-b", "Forecast per team", "Wording."),
            ("d:forecast-c", "Forecast dates are ranges", "Wording."),
        ],
    )?;

    // Two of five words: the leftover and the tail. "Far" and "reach" are held by nobody and
    // "forecast" by three decisions, so neither the three-word test nor the share test lets it in.
    let (items, _) = fluent_answer(&scenario, "forecast leftover tail reach far", 10)?;

    assert_eq!(
        items.first().map(|(id, _)| id.as_str()),
        Some("d:leftover"),
        "two words one decision holds, one of them in its title, are no chance meeting: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_does_not_list_a_pair_when_one_of_its_words_is_common_or_neither_is_in_the_title(
) -> Result<()> {
    let common = generic_ledger(
        20,
        &[
            (
                "d:leftover",
                "Leftover mass draws beyond longest completed duration",
                "Tail cut at oldest open item.",
            ),
            ("d:tail-a", "Unrelated one", "A tail in a rationale."),
            ("d:tail-b", "Unrelated two", "Another tail in a rationale."),
            ("d:tail-c", "Unrelated three", "Yet another tail."),
            // A second decision that says "leftover": d:leftover does not own the word, so the
            // pair test is all that is left to list it (`lone_below_bar` lists a decision whose
            // title says a word that no other decision holds).
            ("d:tail-d", "Unrelated four", "A leftover in a rationale."),
        ],
    )?;
    let (items, _) = fluent_answer(&common, "forecast leftover tail reach far", 10)?;
    assert!(
        items.iter().all(|(id, _)| id != "d:leftover"),
        "a word four decisions hold is not rare enough to make a pair: {items:?}"
    );

    let rationale = generic_ledger(
        20,
        &[(
            "d:readme",
            "README wording",
            "Leftover and tail, in a long rationale.",
        )],
    )?;
    let (items, _) = fluent_answer(&rationale, "forecast leftover tail reach far", 10)?;
    assert!(
        items.iter().all(|(id, _)| id != "d:readme"),
        "two rare words in a rationale are a chance meeting: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_lists_the_decision_whose_title_spells_two_of_the_words_together() -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[
            (
                "d:store",
                "FileStore retention deletes in one batch",
                "Retention removes old rows under one lock.",
            ),
            ("d:file", "Keep file open", "Wording about file."),
        ],
    )?;

    // "File store" is what a person asks; the title says `FileStore`. The other four words are
    // held by nobody, so the share of the question the title carries is small.
    let (items, _) = fluent_answer(&scenario, "file store throw away expired entries", 10)?;

    assert!(
        items.iter().any(|(id, _)| id == "d:store"),
        "the title says the two words together: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_does_not_read_two_words_into_a_rationale_that_spells_them_together() -> Result<()>
{
    let scenario = generic_ledger(
        20,
        &[(
            "d:retention",
            "Retention policy",
            "FileStore removes old rows under one lock.",
        )],
    )?;

    let (items, _) = fluent_answer(&scenario, "file store throw away expired entries", 10)?;

    assert!(
        items.iter().all(|(id, _)| id != "d:retention"),
        "a word in a long rationale does not name the decision: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_reads_an_adverb_as_the_word_a_title_says() -> Result<()> {
    let scenario = generic_ledger(
        20,
        &[("d:shelf", "The public shelf is agent memory", "Wording.")],
    )?;

    let (items, _) = fluent_answer(&scenario, "shelf query publicly", 10)?;

    assert_eq!(
        items.first(),
        Some(&("d:shelf".to_owned(), vec!["query".to_owned()])),
        "\"publicly\" is the title's \"public\", so two of three words are held: the bar"
    );
    Ok(())
}

/// The decision titled for a word, accepted, and two drafts that title it too and whose ids sort
/// before its own (`capture:` before `d:`), as the classifier's drafts do next to a decision.
fn accepted_beside_drafts() -> Result<Scenario> {
    let scenario = titled_decisions(&[
        (
            "capture:101:0",
            "Treat the pivot search miss as a bug to fix now",
            "A note taken while working on the miss.",
        ),
        (
            "capture:102:0",
            "Pivot question gap recorded on the bead, not reopened",
            "A note taken while working on the gap.",
        ),
        (
            "d:public",
            "The public pivot is agent memory",
            "Wording for the front page.",
        ),
        (
            "d:front",
            "The front page leads with who decided",
            "The pivot is said only in this rationale.",
        ),
    ])?;
    scenario.accept("d:public", "human:alex", "2026-01-02T00:00:00Z")?;
    scenario.accept("d:front", "human:alex", "2026-01-02T00:00:00Z")?;
    Ok(scenario)
}

#[test]
fn fluent_search_lists_an_accepted_decision_before_the_drafts_that_tie_it() -> Result<()> {
    let scenario = accepted_beside_drafts()?;

    let (items, data) = fluent_answer(&scenario, "pivot", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        ["d:public", "capture:101:0", "capture:102:0", "d:front"],
        "the accepted decision titled for the word comes before the drafts that title it as \
         well; the accepted decision that says it only in a rationale stays behind them: {items:?}"
    );
    assert_eq!(data.total_matches, 4, "the order moves rows and drops none");
    Ok(())
}

#[test]
fn fluent_search_keeps_the_drafts_in_id_order_when_nothing_is_accepted() -> Result<()> {
    let scenario = titled_decisions(&[
        ("capture:101:0", "The pivot note", "A note."),
        ("capture:102:0", "The pivot gap", "A gap."),
        ("d:public", "The public pivot", "Wording."),
    ])?;

    let (items, _) = fluent_answer(&scenario, "pivot", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        ["capture:101:0", "capture:102:0", "d:public"],
        "a proposed decision gains nothing over another proposal: {items:?}"
    );
    Ok(())
}

#[test]
fn a_literal_search_keeps_its_plain_rank_and_id_order_whatever_is_accepted() -> Result<()> {
    let scenario = accepted_beside_drafts()?;
    let graph = scenario.graph()?;

    let response = search_decisions_with_ledger(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &SearchDecisionRequest {
            query: Some("pivot".to_owned()),
            limit: 10,
            ..SearchDecisionRequest::default()
        },
    )?;

    let ids: Vec<&str> = response
        .data
        .items
        .iter()
        .map(|item| item.decision.id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["capture:101:0", "capture:102:0", "d:public", "d:front"],
        "`search` orders by (rank, id) on every backend, so an accepted decision gains no place"
    );
    Ok(())
}

/// Sixty generic decisions, the decision titled for the public shelf, and decisions that hold the
/// everyday words of a question about it: "people", "want" and "put" are each held by five or more
/// decisions, "shelf" by three, and only d:shelf says it in its title.
fn shelf_ledger(extra: &[(&str, &str, &str)]) -> Result<Scenario> {
    shelf_ledger_of(60, extra)
}

/// `shelf_ledger` with `generic` decisions about nothing: a ledger big enough that "shelf" is rare
/// when more than three decisions hold it.
fn shelf_ledger_of(generic: usize, extra: &[(&str, &str, &str)]) -> Result<Scenario> {
    let mut named = vec![
        ("d:shelf", "The public shelf is agent memory", "Wording."),
        (
            "d:deck",
            "The pitch deck opens with the value",
            "The shelf we sit on is a page of its own.",
        ),
        (
            "d:graph",
            "The graph draws no people",
            "We want who decided shown and put the relation words at rest.",
        ),
        (
            "d:interview",
            "Interviews open with who decided",
            "People want one answer, so we put it first.",
        ),
        (
            "d:onboarding",
            "Onboarding takes five minutes",
            "People want to start fast and we put one command up front.",
        ),
        (
            "d:digest",
            "The weekly digest lists new decisions",
            "People want a short list and we put the newest at the top.",
        ),
        (
            "d:docs",
            "The docs lead with one example",
            "People want to copy it; put it above the fold.",
        ),
    ];
    named.extend_from_slice(extra);
    generic_ledger(generic, &named)
}

#[test]
fn fluent_search_answers_the_decision_whose_title_holds_the_rarest_word_among_everyday_ones(
) -> Result<()> {
    let scenario = shelf_ledger(&[])?;

    // Asked on its own, the shelf is found. Asked the way a person asks ("which shelf do we want
    // people to put us on?"), "people", "want" and "put" are held by five decisions each, which hold three of the four words and so pass the bar,
    // whereas the decision titled for the shelf holds one: it is below the bar and its share of the
    // question is small.
    let (brief, _) = fluent_answer(&scenario, "shelf", 10)?;
    assert_eq!(brief.first().map(|(id, _)| id.as_str()), Some("d:shelf"));

    let (items, _) = fluent_answer(&scenario, "shelf want people put", 10)?;

    let position = items.iter().position(|(id, _)| id == "d:shelf");
    assert!(
        position.is_some_and(|position| position < 3),
        "the one decision that says the rare word in its title is in the top three: {items:?}"
    );
    let missing = &items[position.unwrap_or_default()].1;
    for term in ["want", "people", "put"] {
        assert!(
            missing.iter().any(|lacking| lacking == term),
            "{term} is labelled as lacking: {missing:?}"
        );
    }
    assert!(
        items.iter().all(|(id, _)| id != "d:deck"),
        "a decision that says the word only in its rationale is not the subject: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_leaves_the_answer_alone_when_a_decision_says_more_of_the_question_in_its_title(
) -> Result<()> {
    let scenario = shelf_ledger(&[("d:both", "People want it put first", "Wording.")])?;

    let (items, _) = fluent_answer(&scenario, "shelf want people put", 10)?;

    assert!(
        items.iter().any(|(id, _)| id == "d:both"),
        "the decision whose title says three of the words is answered: {items:?}"
    );
    assert!(
        items.iter().all(|(id, _)| id != "d:shelf"),
        "it is more about the question than the shelf decision, which stays out: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_adds_no_subject_to_a_question_mostly_about_what_the_ledger_lacks() -> Result<()> {
    let scenario = shelf_ledger(&[])?;

    // Two words nobody holds weigh as much as all the rest: the question is about something the
    // ledger does not say, and the one rare title word is chance.
    let (items, _) = fluent_answer(&scenario, "shelf want people put kubernetes helm", 10)?;

    assert!(
        items.iter().any(|(id, _)| id == "d:graph"),
        "the decisions that hold three of the six words are still answered: {items:?}"
    );
    assert!(
        items.iter().all(|(id, _)| id != "d:shelf"),
        "a question mostly about what nobody holds names no subject: {items:?}"
    );
    Ok(())
}

/// The question a person asks about the leftover of a forecast, in ten words: "jobs" and "anything"
/// are held by nobody, "seen" by one decision, "finish" by two, "longer" by three, "beadline" by
/// eight, "draw" by six, "time" by seventeen, "run" by twenty-two and "need" by nineteen. Three
/// decisions hold four, four and three of them in a rationale, so they pass the pair test; the
/// decision titled for the leftover holds three, two of them ("beadline" and "draw") in its
/// title. `draw_in_rival` puts "draws" in the title of the first of the three too.
const LEFTOVER_QUESTION: &str = "jobs run longer anything seen finish beadline draw time need";

fn leftover_ledger(draw_in_rival: bool) -> Result<Scenario> {
    let rival_title = if draw_in_rival {
        "Beadline forecaster draws one shared schedule per run"
    } else {
        "Beadline forecaster: one shared schedule per run"
    };
    let mut decisions = vec![
        (
            "d:leftover".to_owned(),
            "Beadline leftover mass draws beyond the biggest completed duration".to_owned(),
            "Each run takes the remainder from the observed durations.".to_owned(),
        ),
        (
            "d:schedule".to_owned(),
            rival_title.to_owned(),
            "Items compete for the same agents, so each sampled schedule reads every item's \
             finish in time."
                .to_owned(),
        ),
        (
            "d:repeats".to_owned(),
            "Classifier repeats of a decision are linked as the same decision".to_owned(),
            "A run seen twice at one time asks no need to ask again.".to_owned(),
        ),
        (
            "d:harness".to_owned(),
            "Screenshot harness freezes the render loop".to_owned(),
            "A frame must finish before the time limit, so we need to freeze it.".to_owned(),
        ),
    ];
    // Decisions that say two everyday words each in a rationale, so that "run", "time", "need",
    // "beadline", "draw" and "longer" are held by as many decisions as above and none of them
    // holds enough of the question to be a rival.
    let pairs: Vec<(&str, &str)> = [
        (("run", "longer"), 3),
        (("run", "draw"), 5),
        (("time", "beadline"), 6),
        (("run", "need"), 11),
        (("time", "need"), 6),
    ]
    .into_iter()
    .flat_map(|(pair, count)| std::iter::repeat_n(pair, count))
    .collect();
    for (index, (left, right)) in pairs.iter().enumerate() {
        decisions.push((
            format!("d:pair-{index:02}"),
            format!("The page lists option {index} for the tool"),
            format!("Generic wording about {left} and {right} shown."),
        ));
    }
    for index in 0..2 {
        decisions.push((
            format!("d:time-{index}"),
            format!("The page lists option t{index} for the tool"),
            "Generic wording about time shown.".to_owned(),
        ));
    }
    while decisions.len() < 69 {
        let index = decisions.len();
        decisions.push((
            format!("d:generic-{index:02}"),
            format!("The page lists option g{index} for the tool"),
            "Generic wording about the query output and the text shown.".to_owned(),
        ));
    }
    let borrowed: Vec<(&str, &str, &str)> = decisions
        .iter()
        .map(|(id, title, rationale)| (id.as_str(), title.as_str(), rationale.as_str()))
        .collect();
    titled_decisions(&borrowed)
}

#[test]
fn fluent_search_answers_the_decision_whose_title_holds_two_words_when_everyday_ones_outnumber_them(
) -> Result<()> {
    let scenario = leftover_ledger(false)?;

    // Every decision is below the bar of five of the ten words. The three that hold four, four and
    // three of them in a rationale pass the pair test, whereas the decision titled for the leftover
    // holds three, "beadline" and "draw" in its title, and carries 0.198 of the question's weight,
    // not the 0.2 that the pair test asks, because "jobs" and "anything" weigh in the total. Asked
    // in the shorter words, it is found first.
    let (short, _) = fluent_answer(&scenario, "how does beadline draw the leftover", 10)?;
    assert_eq!(short.first().map(|(id, _)| id.as_str()), Some("d:leftover"));

    let (items, _) = fluent_answer(&scenario, LEFTOVER_QUESTION, 10)?;

    assert_eq!(
        items.first().map(|(id, _)| id.as_str()),
        Some("d:leftover"),
        "the decision whose title says two of the words is more about the question than the \
         three whose rationale says more: {items:?}"
    );
    let missing = &items[0].1;
    for term in [
        "jobs", "longer", "anything", "seen", "finish", "time", "need",
    ] {
        assert!(
            missing.iter().any(|lacking| lacking == term),
            "{term} is labelled as lacking: {missing:?}"
        );
    }
    for rival in ["d:schedule", "d:repeats", "d:harness"] {
        assert!(
            items.iter().any(|(id, _)| id == rival),
            "the decisions the question's everyday words find are still answered: {items:?}"
        );
    }
    Ok(())
}

#[test]
fn fluent_search_leaves_the_answer_alone_when_a_decision_in_it_says_more_of_the_question_in_its_title(
) -> Result<()> {
    let scenario = leftover_ledger(true)?;

    let (items, _) = fluent_answer(&scenario, LEFTOVER_QUESTION, 10)?;

    assert_eq!(
        items.first().map(|(id, _)| id.as_str()),
        Some("d:schedule"),
        "the decision whose title says \"beadline\", \"draws\" and \"run\" is the most about the \
         question: {items:?}"
    );
    assert!(
        items.iter().all(|(id, _)| id != "d:leftover"),
        "a decision that says less of the question in its title than one of the answer is not \
         added: {items:?}"
    );
    Ok(())
}

/// A decision whose title and topic keys are given, filed by a human.
fn titled_proposal(scenario: &Scenario, id: &str, title: &str, topic_keys: &[&str]) -> Result<()> {
    scenario.proposal(
        "human:alice",
        "2026-01-01T00:00:00Z",
        json!({
            "decision_id": id,
            "title": title,
            "rationale": "Wording.",
            "topic_keys": topic_keys,
            "option_ids": [],
            "chosen_option_id": null,
            "hypothesis_ids": [],
            "evidence_ids": []
        }),
    )?;
    Ok(())
}

#[test]
fn fluent_search_names_the_decision_filed_under_the_word_when_titles_say_it_alike() -> Result<()> {
    // Three decisions say "shelf" in their title and nothing else of the question, so they tie on
    // how much of it they carry. A proposal about the search miss has the lowest id, and a decision
    // that says nothing of a shelf in its topic keys comes next; the one filed under
    // `public-shelf` is the one about the shelf.
    let scenario = shelf_ledger_of(200, &[])?;
    titled_proposal(
        &scenario,
        "capture:1:0",
        "Treat shelf misses as a bug to fix now",
        &["search-ranking"],
    )?;
    titled_proposal(
        &scenario,
        "d:shelf-filed",
        "The public shelf is agent memory",
        &["public-shelf"],
    )?;

    let (items, _) = fluent_answer(&scenario, "shelf want people put", 10)?;

    let position = items.iter().position(|(id, _)| id == "d:shelf-filed");
    assert!(
        position.is_some_and(|position| position < 3),
        "the decision filed under the shelf is in the top three: {items:?}"
    );
    for tied in ["capture:1:0", "d:shelf"] {
        assert!(
            items.iter().all(|(id, _)| id != tied),
            "one decision is the subject, not every title that says the word: {items:?}"
        );
    }
    Ok(())
}

/// The question of a person who asks for the new name of the binary: "binary", "get", "new",
/// "name" and "company" are each held by about twenty-five of 143 decisions, "along" by two.
const ALONG_QUESTION: &str = "binary get new name along company";

/// Twenty-four decisions that say each of the common words in a rationale, twenty about nothing,
/// one titled for something that merges "along" the branch, one that says "along" in a rationale,
/// and `rename`: the decision about what the new name is. The common words weigh little each, so
/// the two of them that `rename` holds in its title add up to less than "along" does, and
/// "along" is under two fifths of the question's weight.
fn along_ledger(rename: (&str, &str)) -> Result<Scenario> {
    let mut decisions = vec![
        (
            "d:rename".to_owned(),
            rename.0.to_owned(),
            rename.1.to_owned(),
        ),
        (
            "d:merge".to_owned(),
            "Merge the first branch along with the second".to_owned(),
            "Wording.".to_owned(),
        ),
        (
            "d:aside".to_owned(),
            "The graph draws its edges".to_owned(),
            "Edges run along the page.".to_owned(),
        ),
    ];
    for (word, count) in [
        ("binary", 24),
        ("get", 24),
        ("new", 24),
        ("name", 24),
        ("company", 24),
        ("generic", 20),
    ] {
        for index in 0..count {
            decisions.push((
                format!("d:{word}-{index:02}"),
                format!("The page lists option {word}{index} for the tool"),
                if word == "generic" {
                    "Generic wording about the query output and the text shown.".to_owned()
                } else {
                    format!("Wording about the {word} output.")
                },
            ));
        }
    }
    let borrowed: Vec<(&str, &str, &str)> = decisions
        .iter()
        .map(|(id, title, rationale)| (id.as_str(), title.as_str(), rationale.as_str()))
        .collect();
    titled_decisions(&borrowed)
}

#[test]
fn fluent_search_adds_no_subject_when_a_title_in_the_answer_says_two_of_the_words() -> Result<()> {
    // d:rename says "new" and "name" in its title and "binary" in its rationale: three of the six
    // words, so it is at the bar. "along" is held by two decisions, one of them in a title, and
    // outweighs the two common words together; it still is not what the question is about.
    let scenario = along_ledger(("The new name is Loomtracer", "The binary keeps its look."))?;

    let (items, _) = fluent_answer(&scenario, ALONG_QUESTION, 10)?;

    assert_eq!(
        items.first().map(|(id, _)| id.as_str()),
        Some("d:rename"),
        "the decision whose title says two of the words answers: {items:?}"
    );
    assert!(
        items.iter().all(|(id, _)| id != "d:merge"),
        "a rare word does not outweigh two words in a title: {items:?}"
    );
    Ok(())
}

#[test]
fn fluent_search_adds_the_subject_when_the_title_in_the_answer_says_one_of_the_words() -> Result<()>
{
    // d:rename says "new" in its title and "binary" and "name" in its rationale: at the bar, but
    // one word of its title, so the rare word in d:merge's title is the question's subject.
    let scenario = along_ledger((
        "The new tool is Loomtracer",
        "The binary name changes with it.",
    ))?;

    let (items, _) = fluent_answer(&scenario, ALONG_QUESTION, 10)?;

    assert!(
        items.iter().any(|(id, _)| id == "d:merge"),
        "one word in the answer's title leaves the subject rule as it was: {items:?}"
    );
    Ok(())
}

const DRAW_QUESTION: &str = "graph draw anyone all tell made call";

/// A ledger where "graph" is common, a decision in two holds it. The one decision at the bar of
/// `DRAW_QUESTION` is `made` (title, rationale); two others say "graph" and "draw" in their titles
/// and lack more of the words.
fn draw_ledger(made: (&str, &str)) -> Result<Scenario> {
    let mut decisions: Vec<(String, String, String)> = vec![
        ("d:made".to_owned(), made.0.to_owned(), made.1.to_owned()),
        (
            "d:draws".to_owned(),
            "The graph draws no people; who decided shows under the title".to_owned(),
            "A node shows no person. The decision title carries who decided it.".to_owned(),
        ),
        (
            "d:site".to_owned(),
            "Site graphs label the supersedes edge and draw parts solid".to_owned(),
            "Readers of the site see replaced decisions in a lighter line.".to_owned(),
        ),
    ];
    let fillers: [(&str, &str, usize); 6] = [
        (
            "Graph option {} lists the decision nodes",
            "Generic wording about node layout shown.",
            18,
        ),
        (
            "Chart tool {} reads the saved file",
            "We draw the chart from the saved file.",
            3,
        ),
        (
            "Import step {} reads the export",
            "The importer made a copy of the export.",
            3,
        ),
        (
            "API route {} returns the record",
            "The call returns the saved record to the client.",
            4,
        ),
        (
            "Report page {} lists the totals",
            "All of the totals are listed on the page.",
            5,
        ),
        (
            "Plain note {} on the build",
            "Generic wording about the build output.",
            6,
        ),
    ];
    for (title, rationale, count) in fillers {
        for index in 0..count {
            decisions.push((
                format!("d:filler-{}-{index}", decisions.len()),
                title.replace("{}", &index.to_string()),
                rationale.to_owned(),
            ));
        }
    }
    let borrowed: Vec<(&str, &str, &str)> = decisions
        .iter()
        .map(|(id, title, rationale)| (id.as_str(), title.as_str(), rationale.as_str()))
        .collect();
    titled_decisions(&borrowed)
}

#[test]
fn fluent_search_adds_the_decisions_whose_titles_say_as_many_words_as_the_answer_when_one_is_common(
) -> Result<()> {
    let scenario = draw_ledger((
        "Graph list view kept and made readable, with people on a byline",
        "The list names each decision once. All the call details stay in the side panel.",
    ))?;

    // d:made holds four of the seven words, in its title "graph" and "made". The two decisions
    // that say "graph" and "draw" in theirs are below the bar and weigh a hair less than it ("made"
    // is held by fewer decisions than "draw"), and a word held by a decision in two cannot make
    // the pair rarer than a chance meeting (`titled_below_bar`). They say as much of the question
    // in their titles, so they are answered after it, most about the question first.
    let (items, _) = fluent_answer(&scenario, DRAW_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"d:made"), "{ids:?}");
    assert!(ids[1..].contains(&"d:draws"), "{ids:?}");
    assert!(ids[1..].contains(&"d:site"), "{ids:?}");
    assert_eq!(ids.len(), 3, "nothing else is added: {ids:?}");
    Ok(())
}

#[test]
fn fluent_search_adds_no_peer_to_a_decision_whose_title_says_more_of_the_words() -> Result<()> {
    let scenario = draw_ledger((
        "Graph list view kept and made readable, with who draws on a byline",
        "The list names each decision once. All the call details stay in the side panel.",
    ))?;

    // d:made says "graph", "draw" and "made" in its title now: three words where the others say
    // two, so none of them is a peer of the best-titled decision of the answer.
    let (items, _) = fluent_answer(&scenario, DRAW_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["d:made"], "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_adds_no_peer_whose_title_words_the_question_says_far_apart() -> Result<()> {
    let scenario = draw_ledger((
        "Graph list view kept and made readable, with people on a byline",
        "The list names each decision once. All the call details stay in the side panel.",
    ))?;

    // The same seven words, "graph" and "draw" three words apart: the two titles that hold both
    // hold them as chance does, two common words that sit in one title.
    let (items, _) = fluent_answer(&scenario, "graph anyone all tell draw made call", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["d:made"], "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_adds_no_peer_to_an_answer_that_says_none_of_the_words_in_its_title() -> Result<()>
{
    let scenario = draw_ledger((
        "Readable list kept, with people on a byline",
        "The graph list names who made each call. All the details stay in the side panel.",
    ))?;

    // d:made holds four of the seven words in its rationale and none in its title: no best-titled
    // decision to be a peer of, so the two titles that say "graph draw" are not added.
    let (items, _) = fluent_answer(&scenario, DRAW_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["d:made"], "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_counts_a_word_the_question_says_in_two_forms_once() -> Result<()> {
    // Thirty decisions. "job" and "night" are each held by four of them, "run" by seven. d:schedule
    // says "job" in its title and "jobs" and "run" in its rationale, and the question has eight
    // words, so it holds three of them: below the half that the bar asks. The decisions that wait
    // say "job" and "run" each, two words of the question: more than a passing mention of "job",
    // which no longer counts as a holder of it (`TermWeights::in_passing`).
    let scenario = generic_ledger(
        23,
        &[
            (
                "d:schedule",
                "Schedule a job at night",
                "The jobs run once.",
            ),
            ("d:wait-1", "Queue entry one", "A job will run at night."),
            ("d:wait-2", "Queue entry two", "A job will run at night."),
            ("d:wait-3", "Queue entry three", "A job will run at night."),
            ("d:go-1", "Worker entry one", "Then it will run."),
            ("d:go-2", "Worker entry two", "Then it will run."),
            ("d:go-3", "Worker entry three", "Then it will run."),
        ],
    )?;

    let (twice, _) = fluent_answer(
        &scenario,
        "job jobs run kubernetes helm rollout staging xpath",
        10,
    )?;
    assert_eq!(
        twice,
        Vec::new(),
        "\"job\" and \"jobs\" are one word of the decision, so it shares two words with the question, \
         and two that four decisions each hold are a chance meeting"
    );

    let (three, _) = fluent_answer(
        &scenario,
        "job run night kubernetes helm rollout staging xpath",
        10,
    )?;
    assert_eq!(
        three.first().map(|(id, _)| id.as_str()),
        Some("d:schedule"),
        "three different words of the question are not a chance meeting, wherever the decision holds them"
    );
    Ok(())
}

#[test]
fn fluent_search_adds_no_peer_that_weighs_as_much_only_by_saying_a_word_in_two_forms() -> Result<()>
{
    // d:answer holds four of the seven words, "alpha" and "beta" in its title. d:ops says "run",
    // "job" and "jobs" in its title, side by side in the question: three words of its title where
    // the answer's says two, and, with "job" and "jobs" each counted, about as much of the
    // question. Counted once, "job" and "run" are two words that eight decisions each hold, a
    // good deal less than "alpha" and "beta", so it is no peer of the answer.
    let mut named: Vec<(String, String, String)> = vec![
        (
            "d:answer".to_owned(),
            "Alpha beta forge".to_owned(),
            "Gamma and delta follow.".to_owned(),
        ),
        (
            "d:ops".to_owned(),
            "Run the job queue for jobs".to_owned(),
            "Nothing else is said.".to_owned(),
        ),
    ];
    for (word, count) in [("alpha", 4), ("beta", 4), ("job", 7), ("run", 7)] {
        for index in 0..count {
            named.push((
                format!("d:{word}-{index}"),
                format!("Plain item {}", named.len()),
                format!("A note that says {word} once."),
            ));
        }
    }
    let borrowed: Vec<(&str, &str, &str)> = named
        .iter()
        .map(|(id, title, rationale)| (id.as_str(), title.as_str(), rationale.as_str()))
        .collect();
    let scenario = generic_ledger(20, &borrowed)?;

    let (items, _) = fluent_answer(&scenario, "alpha beta gamma delta job jobs run", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["d:answer"], "{ids:?}");
    Ok(())
}

/// d:answer holds four of the question's seven words, "gamma" and "delta" in its title. The two
/// peers say "alpha" and "beta" in theirs, side by side in the question, and hold only those. Four
/// decisions hold "alpha" and "beta" each, and `answer_holders` hold "gamma" and "delta": the fewer
/// decisions hold a word, the more it weighs, so the answer's two words weigh a little less than the
/// peers' (`answer_holders` 5) or a lot less (8) of the ledger of `padding` plain decisions.
fn peers_ahead_of_the_answer_ledger(padding: usize, answer_holders: usize) -> Result<Scenario> {
    let mut named: Vec<(String, String, String)> = vec![
        (
            "d:answer".to_owned(),
            "Gamma delta forge".to_owned(),
            "Epsilon and zeta follow.".to_owned(),
        ),
        (
            "d:peer-one".to_owned(),
            "Alpha beta drift".to_owned(),
            "Nothing else is said.".to_owned(),
        ),
        (
            "d:peer-two".to_owned(),
            "Beta alpha shift".to_owned(),
            "Nothing else is said.".to_owned(),
        ),
    ];
    for (word, holders) in [
        ("alpha", 4),
        ("beta", 4),
        ("gamma", answer_holders),
        ("delta", answer_holders),
    ] {
        let others = if word == "alpha" || word == "beta" {
            2
        } else {
            1
        };
        for index in 0..holders - others {
            named.push((
                format!("d:{word}-{index}"),
                format!("Plain item {}", named.len()),
                format!("A note that says {word} once."),
            ));
        }
    }
    let borrowed: Vec<(&str, &str, &str)> = named
        .iter()
        .map(|(id, title, rationale)| (id.as_str(), title.as_str(), rationale.as_str()))
        .collect();
    generic_ledger(padding, &borrowed)
}

#[test]
fn fluent_search_ranks_no_peer_above_the_decision_the_answer_was_found_by_when_it_says_as_much(
) -> Result<()> {
    // The peers weigh a little more than the answer (it is 0.91 of them, over `SAYS_AS_MUCH_SHARE`)
    // though they hold fewer of the question's words ("does the command-line binary get a new name
    // along with the new company?": two drafts say "get" and "new" in their titles, the decision
    // titled for the new name holds four of the words). They join the answer
    // (`peers_below_bar`) and come after the decision that holds more of it.
    let scenario = peers_ahead_of_the_answer_ledger(28, 5)?;

    let (items, _) = fluent_answer(&scenario, "alpha beta gamma delta epsilon zeta eta", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"d:answer"), "{ids:?}");
    assert!(ids[1..].contains(&"d:peer-one"), "{ids:?}");
    assert!(ids[1..].contains(&"d:peer-two"), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_leaves_a_peer_that_weighs_clearly_more_before_the_decision_the_answer_was_found_by(
) -> Result<()> {
    // The answer's two words weigh 0.7 of the peers' here, which is not a hair: the peers say
    // the question's two most telling words in their titles and keep their place ahead.
    let scenario = peers_ahead_of_the_answer_ledger(20, 8)?;

    let (items, _) = fluent_answer(&scenario, "alpha beta gamma delta epsilon zeta eta", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert!(
        ids.first().is_some_and(|id| id.starts_with("d:peer")),
        "{ids:?}"
    );
    assert!(ids.contains(&"d:answer"), "{ids:?}");
    Ok(())
}

/// Twenty-three plain decisions, d:paywall, which says "paywalled" in its title and `rationale`
/// below it, four reviews that say "before" in theirs, and `more`. "paywalled" is held by one
/// decision of the ledger, "before" by five.
fn paywall_ledger(rationale: &str, more: &[(&str, &str, &str)]) -> Result<Scenario> {
    let mut named: Vec<(&str, &str, &str)> = vec![
        (
            "d:paywall",
            "Nothing paywalled until after the trial",
            rationale,
        ),
        (
            "d:review-1",
            "Review step one",
            "Check it before the release.",
        ),
        (
            "d:review-2",
            "Review step two",
            "Check it before the release.",
        ),
        (
            "d:review-3",
            "Review step three",
            "Check it before the release.",
        ),
        (
            "d:review-4",
            "Review step four",
            "Check it before the release.",
        ),
    ];
    named.extend_from_slice(more);
    generic_ledger(23, &named)
}

const PAYWALL_QUESTION: &str = "anything paywalled before people try";

#[test]
fn fluent_search_answers_the_decision_that_owns_the_questions_one_rare_word() -> Result<()> {
    // "anything", "people" and "try" are held by none, so the words some decision holds are a
    // third of the question's weight, and "before" is held by five decisions: neither the pair rule
    // nor the subject rule reaches d:paywall. It is the only decision whose title says a word that
    // no other decision says, and it holds a second word of the question.
    let scenario = paywall_ledger(
        "Self-hosting stays free. Support is charged before anyone asks.",
        &[],
    )?;

    let (items, _) = fluent_answer(&scenario, PAYWALL_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["d:paywall"], "{ids:?}");
    let missing = &items[0].1;
    assert_eq!(missing.len(), 3, "{missing:?}");
    Ok(())
}

#[test]
fn fluent_search_answers_the_owner_of_the_rare_word_when_unrelated_decisions_say_it_in_passing(
) -> Result<()> {
    // The same ledger and question as above, and two decisions that say "paywalled" once in a
    // rationale and nothing else of the question. The word is no longer one decision's alone, but
    // the decision that is the only one to title it is still the question's subject: what other
    // decisions happen to mention does not bear on it.
    let scenario = paywall_ledger(
        "Self-hosting stays free. Support is charged before anyone asks.",
        &[
            (
                "d:aside-1",
                "Pricing notes",
                "Nothing is paywalled in the draft.",
            ),
            (
                "d:aside-2",
                "Launch notes",
                "Features stay paywalled for now.",
            ),
        ],
    )?;

    let (items, _) = fluent_answer(&scenario, PAYWALL_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["d:paywall"], "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_adds_no_decision_for_a_rare_word_it_holds_alone() -> Result<()> {
    // The same question, but d:paywall says nothing else the question says: a rare word on its own
    // is what a stray question meets, and the answer stays empty.
    let scenario = paywall_ledger("Self-hosting stays free.", &[])?;

    let (items, _) = fluent_answer(&scenario, PAYWALL_QUESTION, 10)?;

    assert_eq!(items, Vec::new(), "{items:?}");
    Ok(())
}

#[test]
fn fluent_search_adds_no_decision_when_two_decisions_each_own_a_word_of_the_question() -> Result<()>
{
    // "invoices" is a word only d:invoice holds, in its title: the question's rare words are
    // scattered over two decisions, and neither is its subject.
    let scenario = paywall_ledger(
        "Self-hosting stays free. Support is charged before anyone asks.",
        &[(
            "d:invoice",
            "Invoices are sent monthly",
            "Billing runs once.",
        )],
    )?;

    let (items, _) = fluent_answer(
        &scenario,
        "anything paywalled before people try invoices",
        10,
    )?;

    assert_eq!(items, Vec::new(), "{items:?}");
    Ok(())
}

#[test]
fn fluent_search_adds_no_owner_of_a_rare_word_to_an_answer_that_says_more_in_its_title(
) -> Result<()> {
    // d:answer says "people" and "try" in its title (d:friends says them too, so neither is a word
    // only one decision holds) and "before" in its rationale: it is at the bar, and its title
    // carries more of the question than d:paywall's one rare word.
    let scenario = paywall_ledger(
        "Self-hosting stays free. Support is charged before anyone asks.",
        &[
            (
                "d:answer",
                "People try pricing early",
                "Ask about it before launch.",
            ),
            ("d:friends", "Friends try the demo", "People like it."),
        ],
    )?;

    let (items, _) = fluent_answer(&scenario, PAYWALL_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"d:answer"), "{ids:?}");
    assert!(!ids.contains(&"d:paywall"), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_puts_the_owner_of_a_rare_word_before_an_answer_that_says_none_of_it_in_its_title(
) -> Result<()> {
    // d:talk holds "people", "try" and "before" in its rationale and so is at the bar, with nothing
    // of the question in its title. d:paywall owns "paywalled" and is more about the question.
    let scenario = paywall_ledger(
        "Self-hosting stays free. Support is charged before anyone asks.",
        &[(
            "d:talk",
            "Interviews with testers",
            "People try the demo before launch.",
        )],
    )?;

    let (items, _) = fluent_answer(&scenario, PAYWALL_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"d:paywall"), "{ids:?}");
    assert!(ids.contains(&"d:talk"), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_in_a_small_ledger_answers_the_decision_whose_title_holds_the_word() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            "d:parser",
            "Use lxml strict XML parser and XPath for xjq",
            "lxml gives real XPath 1.0 support.",
        ),
        (
            "d:exit",
            "Exit with status 2 when the document cannot be parsed",
            "Callers tell a parse failure from an empty result.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, "terminal query xpath css text extraction", 10)?;

    assert_eq!(
        items,
        vec![(
            "d:parser".to_owned(),
            vec![
                "terminal".to_owned(),
                "query".to_owned(),
                "css".to_owned(),
                "text".to_owned(),
                "extraction".to_owned()
            ]
        )],
        "the one word the ledger holds names the one decision whose title holds it"
    );
    let (unrelated, _) = fluent_answer(&scenario, "kubernetes helm chart rollout strategy", 10)?;
    assert_eq!(unrelated, Vec::new(), "no shared word, no answer");
    Ok(())
}

#[test]
fn fluent_search_puts_first_the_decision_whose_title_and_topic_keys_both_name_the_word(
) -> Result<()> {
    let scenario = Scenario::new();
    for (id, title, topics) in [
        // `d:a` sorts before `d:b`; only `d:b` names "xpath" as a topic too.
        (
            "d:a",
            "Print every query result on its own line",
            ["xjq", "output"],
        ),
        (
            "d:b",
            "Use lxml strict XML parser and XPath for xjq",
            ["xjq", "xpath"],
        ),
    ] {
        scenario.proposal(
            "human:alice",
            "2026-01-01T00:00:00Z",
            json!({
                "decision_id": id,
                "title": title,
                "rationale": "Wording.",
                "topic_keys": topics,
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
        )?;
    }

    let (items, _) = fluent_answer(&scenario, "terminal query xpath css text extraction", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["d:b", "d:a"],
        "both hold one word their title names; the one whose topic keys name it too is about it"
    );
    Ok(())
}

/// Sixty generic decisions, which say "query" and "output" in a rationale, and `named`.
fn timeline_ledger(named: &[(&str, &str, &[&str])]) -> Result<Scenario> {
    let scenario = generic_ledger(60, &[])?;
    for (id, title, topics) in named {
        titled_proposal(&scenario, id, title, topics)?;
    }
    Ok(scenario)
}

#[test]
fn fluent_search_lists_the_decision_filed_under_the_word_when_drafts_with_lower_ids_tie_it(
) -> Result<()> {
    // Three drafts and the decision all say "timeline" in their title and nothing else of the
    // question, so they tie on the weight they hold and on how much of the question they carry, and
    // only three are added below the bar. The drafts' ids come first; the decision filed under the
    // word (its topic keys say it too) comes before them.
    let scenario = timeline_ledger(&[
        ("capture:1:0", "Timeline entries come first", &["drafts"]),
        ("capture:2:0", "Timeline entries stay short", &["drafts"]),
        ("capture:3:0", "Timeline entries show the day", &["drafts"]),
        ("d:filed", "The timeline lists each change", &["timeline"]),
    ])?;

    let (items, _) = fluent_answer(&scenario, "timeline query output", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"d:filed"), "{ids:?}");
    assert!(
        ids.iter().filter(|id| id.starts_with("capture:")).count() == 2,
        "three decisions below the bar are added, not four: {ids:?}"
    );
    Ok(())
}

/// Sixty generic decisions, six plain notes that say "alpha", "bravo" or "charlie" in a rationale
/// (two each), and `named`. "query" is held by the generic decisions, so it is common.
fn pixels_ledger(named: &[(&str, &str, &str)]) -> Result<Scenario> {
    let scenario = generic_ledger(60, &[])?;
    for (index, word) in ["Alpha", "Bravo", "Charlie", "Alpha", "Bravo", "Charlie"]
        .iter()
        .enumerate()
    {
        scenario.proposal(
            "human:alice",
            "2026-01-01T00:00:00Z",
            json!({
                "decision_id": format!("d:note-{index}"),
                "title": format!("Plain note {index}"),
                "rationale": format!("{word} notes."),
                "topic_keys": ["notes"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
        )?;
    }
    for (id, title, rationale) in named {
        scenario.proposal(
            "human:alice",
            "2026-01-01T00:00:00Z",
            json!({
                "decision_id": id,
                "title": title,
                "rationale": rationale,
                "topic_keys": ["labels"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
        )?;
    }
    Ok(scenario)
}

const PIXELS_QUESTION: &str = "pixels query alpha bravo charlie";

#[test]
fn fluent_search_lists_the_few_decisions_that_each_title_the_one_rare_word_when_nothing_answers(
) -> Result<()> {
    // "pixels" is held by three decisions and each of them says it in its title; each holds the
    // everyday "query" too. No decision holds half of the question's words, and the rare word is
    // not one decision's alone.
    let scenario = pixels_ledger(&[
        (
            "d:px-1",
            "Names stop at this many pixels",
            "The query is read.",
        ),
        (
            "d:px-2",
            "Labels hide under some pixels",
            "The query is read.",
        ),
        (
            "d:px-3",
            "Pixels set the smallest title",
            "The query is read.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, PIXELS_QUESTION, 10)?;

    let mut ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["d:px-1", "d:px-2", "d:px-3"], "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_them_beside_an_answer_that_says_none_of_the_words_in_a_title() -> Result<()>
{
    // d:review holds three of the five words in its rationale and passes the bar, with nothing of
    // the question in its title: it does not answer a question about the titles of "pixels".
    let scenario = pixels_ledger(&[
        (
            "d:review",
            "Review of the batch",
            "Alpha bravo and the query, once.",
        ),
        (
            "d:px-1",
            "Names stop at this many pixels",
            "The query is read.",
        ),
        (
            "d:px-2",
            "Labels hide under some pixels",
            "The query is read.",
        ),
        (
            "d:px-3",
            "Pixels set the smallest title",
            "The query is read.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, PIXELS_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    for owner in ["d:px-1", "d:px-2", "d:px-3"] {
        assert!(ids.contains(&owner), "{ids:?}");
    }
    assert!(ids.contains(&"d:review"), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_none_of_them_beside_an_answer_whose_title_says_a_word_of_the_question(
) -> Result<()> {
    // d:titled says "query" in its title and "alpha" and "bravo" in its rationale: it passes the
    // bar and is about the question in its title, so the answer is not left for the owners.
    let scenario = pixels_ledger(&[
        ("d:titled", "The query as asked", "Alpha and bravo, once."),
        (
            "d:px-1",
            "Names stop at this many pixels",
            "The query is read.",
        ),
        (
            "d:px-2",
            "Labels hide under some pixels",
            "The query is read.",
        ),
        (
            "d:px-3",
            "Pixels set the smallest title",
            "The query is read.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, PIXELS_QUESTION, 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert!(ids.contains(&"d:titled"), "{ids:?}");
    for owner in ["d:px-1", "d:px-2", "d:px-3"] {
        assert!(!ids.contains(&owner), "{ids:?}");
    }
    Ok(())
}

#[test]
fn fluent_search_lists_them_all_when_unrelated_decisions_say_the_rare_word_once_in_a_rationale(
) -> Result<()> {
    // The same three, and decisions that say "pixels" and nothing else of the question in a
    // rationale: they are passing mentions, and no number of them takes the three titles out of
    // the answer. The answer was found before they were written, and nothing they say bears on it.
    let scenario = pixels_ledger(&[
        (
            "d:px-1",
            "Names stop at this many pixels",
            "The query is read.",
        ),
        (
            "d:px-2",
            "Labels hide under some pixels",
            "The query is read.",
        ),
        (
            "d:px-3",
            "Pixels set the smallest title",
            "The query is read.",
        ),
        ("d:aside-1", "Screens differ", "Count the pixels."),
        ("d:aside-2", "Phones differ", "Mind the pixels."),
        ("d:aside-3", "Tablets differ", "Pixels vary."),
    ])?;

    let (items, _) = fluent_answer(&scenario, PIXELS_QUESTION, 10)?;

    let mut ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["d:px-1", "d:px-2", "d:px-3"], "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_none_of_them_when_a_rationale_says_the_rare_word_beside_another_of_the_question(
) -> Result<()> {
    // The same three, and a fourth decision that says "pixels" and "query" in its rationale: it is
    // no passing mention, since it holds two words of the question, so the word has a holder that
    // no title explains and the three titles are no sign that it is the subject.
    let scenario = pixels_ledger(&[
        (
            "d:px-1",
            "Names stop at this many pixels",
            "The query is read.",
        ),
        (
            "d:px-2",
            "Labels hide under some pixels",
            "The query is read.",
        ),
        (
            "d:px-3",
            "Pixels set the smallest title",
            "The query is read.",
        ),
        (
            "d:aside",
            "Screens differ",
            "Count the pixels in the query.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, PIXELS_QUESTION, 10)?;

    assert_eq!(items, Vec::new(), "{items:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_none_of_them_when_more_than_three_decisions_title_the_word() -> Result<()> {
    let scenario = pixels_ledger(&[
        (
            "d:px-1",
            "Names stop at this many pixels",
            "The query is read.",
        ),
        (
            "d:px-2",
            "Labels hide under some pixels",
            "The query is read.",
        ),
        (
            "d:px-3",
            "Pixels set the smallest title",
            "The query is read.",
        ),
        (
            "d:px-4",
            "Pixels decide the icon size",
            "The query is read.",
        ),
    ])?;

    let (items, _) = fluent_answer(&scenario, PIXELS_QUESTION, 10)?;

    assert_eq!(items, Vec::new(), "{items:?}");
    Ok(())
}

/// Two hundred generic decisions, a deck that says "shelf" in a rationale, four decisions whose
/// titles say three of the everyday words of a question about the shelf ("people", "ask" and
/// "point" are each held by five), and `d:shelf-filed`, whose title says "shelf" and whose topic
/// keys are `topics`: "shelf" is held by two decisions of two hundred and seven.
fn dominant_shelf_ledger(topics: &[&str]) -> Result<Scenario> {
    let scenario = generic_ledger(
        200,
        &[
            ("d:tail", "Plain tail", "People ask where to point it."),
            (
                "d:deck",
                "The pitch deck opens with the value",
                "The shelf we sit on is a page of its own.",
            ),
        ],
    )?;
    for (id, title) in [
        ("d:r1", "People ask what we point at"),
        ("d:r2", "Ask people where to point"),
        ("d:r3", "People ask us to point"),
        ("d:r4", "Point people to the docs and ask"),
    ] {
        titled_proposal(&scenario, id, title, &["pointing"])?;
    }
    titled_proposal(
        &scenario,
        "d:shelf-filed",
        "The public shelf is agent memory",
        topics,
    )?;
    Ok(scenario)
}

#[test]
fn fluent_search_lists_the_decision_filed_under_the_one_word_no_title_of_the_answer_says(
) -> Result<()> {
    // Four decisions say two of the question's everyday words in their titles and pass the bar; the
    // ledger holds "shelf" in two decisions and one is filed under it.
    let scenario = dominant_shelf_ledger(&["public-shelf"])?;

    let (items, _) = fluent_answer(&scenario, "people ask point shelf", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert!(ids.contains(&"d:shelf-filed"), "{ids:?}");
    for answer in ["d:r1", "d:r2", "d:r3", "d:r4"] {
        assert!(ids.contains(&answer), "{ids:?}");
    }
    Ok(())
}

#[test]
fn fluent_search_lists_the_filed_decision_when_unrelated_decisions_say_its_word_in_passing(
) -> Result<()> {
    // The same ledger and question as above, with three decisions that say "shelf" once in a
    // rationale and nothing else of the question: the word has five holders instead of two, and
    // the decision filed under it is still listed with the answer.
    let scenario = dominant_shelf_ledger(&["public-shelf"])?;
    for (index, rationale) in [
        "Put it on the shelf.",
        "The shelf is dusty.",
        "Shelf space is limited.",
    ]
    .iter()
    .enumerate()
    {
        scenario.proposal(
            "human:alice",
            "2026-01-01T00:00:00Z",
            json!({
                "decision_id": format!("d:shelf-aside-{index}"),
                "title": format!("Office note {index}"),
                "rationale": rationale,
                "topic_keys": ["office"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
        )?;
    }

    let (items, _) = fluent_answer(&scenario, "people ask point shelf", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert!(ids.contains(&"d:shelf-filed"), "{ids:?}");
    for answer in ["d:r1", "d:r2", "d:r3", "d:r4"] {
        assert!(ids.contains(&answer), "{ids:?}");
    }
    Ok(())
}

#[test]
fn fluent_search_lists_no_decision_that_says_the_word_in_its_title_but_is_not_filed_under_it(
) -> Result<()> {
    let scenario = dominant_shelf_ledger(&["notes"])?;

    let (items, _) = fluent_answer(&scenario, "people ask point shelf", 10)?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert!(!ids.contains(&"d:shelf-filed"), "{ids:?}");
    Ok(())
}

const EMBARGO_QUESTION: &str =
    "embargo people try first quarter budget review calendar mailing press";

/// Two hundred generic decisions, six that title "people", a draft that says every word of
/// `EMBARGO_QUESTION` in its rationale and none in its title, and `named`: the draft is answered at
/// the bar and holds "embargo", so the word has one holder more than the decision a test titles for
/// it, and "people" is an everyday word that no pair of title words makes a subject of.
fn embargo_ledger(named: &[(&str, &str, &str)]) -> Result<Scenario> {
    let people: Vec<(String, String)> = (0..6)
        .map(|index| {
            (
                format!("d:people-{index}"),
                format!("People see page {index}"),
            )
        })
        .collect();
    let mut decisions: Vec<(&str, &str, &str)> = people
        .iter()
        .map(|(id, title)| (id.as_str(), title.as_str(), "Wording."))
        .collect();
    decisions.push((
        "d:draft",
        "Notes on the release wording",
        "People try the embargo first, then the quarter budget review, calendar, mailing and press.",
    ));
    decisions.extend_from_slice(named);
    generic_ledger(200, &decisions)
}

fn embargo_ids(scenario: &Scenario) -> Result<Vec<String>> {
    let (items, _) = fluent_answer(scenario, EMBARGO_QUESTION, 10)?;
    Ok(items.into_iter().map(|(id, _)| id).collect())
}

#[test]
fn fluent_search_lists_the_one_decision_titled_for_the_rare_word_beside_a_draft_that_holds_it(
) -> Result<()> {
    // The draft holds every word and is answered. "Embargo" is held by it and by the one decision
    // that titles it, which holds one more word of the question in its rationale: below the bar,
    // and listed.
    let scenario =
        embargo_ledger(&[("d:owner", "Embargo lifts at launch", "People wait for it.")])?;

    let ids = embargo_ids(&scenario)?;

    assert!(ids.contains(&"d:draft".to_owned()), "{ids:?}");
    assert!(ids.contains(&"d:owner".to_owned()), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_no_title_owner_when_a_second_decision_titles_the_word() -> Result<()> {
    // Two titles say "embargo": nothing sets either above the other, so neither is the subject's.
    let scenario = embargo_ledger(&[
        ("d:owner", "Embargo lifts at launch", "People wait for it."),
        ("d:other", "Embargo notes", "Wording."),
    ])?;

    let ids = embargo_ids(&scenario)?;

    assert!(!ids.contains(&"d:owner".to_owned()), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_no_title_owner_that_holds_only_the_rare_word() -> Result<()> {
    let scenario = embargo_ledger(&[("d:owner", "Embargo lifts at noon", "Wording.")])?;

    let ids = embargo_ids(&scenario)?;

    assert!(!ids.contains(&"d:owner".to_owned()), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_no_title_owner_of_a_word_five_decisions_hold() -> Result<()> {
    // Three more decisions say "embargo" and "budget" in a rationale: five hold it as more than a
    // passing mention, and it no longer names one.
    let scenario = embargo_ledger(&[
        ("d:owner", "Embargo lifts at launch", "People wait for it."),
        ("d:aside-1", "Agenda one", "Mind the embargo budget."),
        ("d:aside-2", "Agenda two", "Mind the embargo budget."),
        ("d:aside-3", "Agenda three", "Mind the embargo budget."),
    ])?;

    let ids = embargo_ids(&scenario)?;

    assert!(!ids.contains(&"d:owner".to_owned()), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_lists_the_title_owner_whatever_number_of_decisions_mention_the_word_in_passing(
) -> Result<()> {
    // The owner was listed beside the draft before these were written. Eight decisions that say
    // "embargo" once in a rationale, and nothing else of the question, change nothing about it:
    // each holds one word of ten, so none can be an answer, and the ledger holds one more of the
    // word with every one of them. (In the live ledger it was the seventh holder of "paywalled"
    // that took the decision titled for it out of every answer to "is anything paywalled before
    // people try it?")
    let scenario = embargo_ledger(&[
        ("d:owner", "Embargo lifts at launch", "People wait for it."),
        ("d:aside-1", "Agenda one", "Mind the embargo."),
        ("d:aside-2", "Agenda two", "Mind the embargo."),
        ("d:aside-3", "Agenda three", "Mind the embargo."),
        ("d:aside-4", "Agenda four", "Mind the embargo."),
        ("d:aside-5", "Agenda five", "Mind the embargo."),
        ("d:aside-6", "Agenda six", "Mind the embargo."),
        ("d:aside-7", "Agenda seven", "Mind the embargo."),
        ("d:aside-8", "Agenda eight", "Mind the embargo."),
    ])?;

    let ids = embargo_ids(&scenario)?;

    assert!(ids.contains(&"d:draft".to_owned()), "{ids:?}");
    assert!(ids.contains(&"d:owner".to_owned()), "{ids:?}");
    Ok(())
}

#[test]
fn fluent_search_adds_at_most_three_below_the_bar_and_after_those_at_it() -> Result<()> {
    let scenario = titled_decisions(&[
        ("d:a", "Alpha handling", "Wording."),
        ("d:b", "Bravo handling", "Wording."),
        ("d:c", "Charlie handling", "Wording."),
        ("d:d", "Delta handling", "Wording."),
        ("d:half", "Zulu yankee xray whiskey handling", "Wording."),
    ])?;

    let (items, _) = fluent_answer(
        &scenario,
        "zulu yankee xray whiskey alpha bravo charlie delta",
        10,
    )?;

    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["d:half", "d:a", "d:b", "d:c"],
        "half of the words first; then three of the four that hold one word their title names, \
         in id order on a tie"
    );
    assert_eq!(items[0].1.len(), 4);
    assert_eq!(
        items[1].1.len(),
        7,
        "each below the bar is labelled with all it lacks"
    );
    Ok(())
}

/// The ids of a fluent search for `query`, asked as a negated question or not, in the order
/// returned, with each item's missing terms.
fn fluent_ids(scenario: &Scenario, query: &str, negated: bool) -> Result<FluentItems> {
    let graph = scenario.graph()?;
    let response = search_decisions_fluent(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &SearchDecisionRequest {
            query: Some(query.to_owned()),
            limit: 10,
            ..SearchDecisionRequest::default()
        },
        negated,
    )?;
    Ok(response
        .data
        .items
        .iter()
        .map(|item| (item.decision.id.clone(), item.missing_terms.clone()))
        .collect())
}

#[test]
fn a_negated_question_ranks_as_if_the_negation_were_absent_and_polarity_breaks_ties() -> Result<()>
{
    let scenario = titled_decisions(&[
        (
            "d:a-positive",
            "The decision page shows when a decision was accepted",
            "The status history carries it.",
        ),
        (
            "d:b-negated",
            "The decision page does not show when a decision was accepted",
            "The status history is not the log.",
        ),
        (
            "d:c-unrelated",
            "Pricing is chosen after the trial",
            "Testers answer a real price more honestly.",
        ),
    ])?;

    // Not negated: the tie is broken by id, as before.
    let plain = fluent_ids(&scenario, "page show accepted", false)?;
    assert_eq!(
        plain,
        vec![
            ("d:a-positive".to_owned(), vec![]),
            ("d:b-negated".to_owned(), vec![])
        ]
    );

    // Negated: the same two decisions match in full and neither lacks the negation; the one whose
    // own title is negated comes first because they are otherwise tied.
    let negated = fluent_ids(&scenario, "page show accepted", true)?;
    assert_eq!(
        negated,
        vec![
            ("d:b-negated".to_owned(), vec![]),
            ("d:a-positive".to_owned(), vec![])
        ]
    );
    Ok(())
}

#[test]
fn a_negated_question_never_makes_a_close_match_rank_below_a_full_one() -> Result<()> {
    let scenario = titled_decisions(&[
        (
            "d:a-full",
            "The decision page shows when a decision was accepted",
            "The status history carries it.",
        ),
        (
            "d:b-close",
            "The decision page does not show who accepted a decision",
            "Actors are listed elsewhere.",
        ),
    ])?;

    // Polarity is only a tie-break: the full match leads although the close one is negated.
    let negated = fluent_ids(&scenario, "page show when accepted", true)?;
    assert_eq!(
        negated,
        vec![
            ("d:a-full".to_owned(), vec![]),
            ("d:b-close".to_owned(), vec!["when".to_owned()]),
        ]
    );
    Ok(())
}

#[test]
fn fluent_search_paginates_across_full_and_close_matches() -> Result<()> {
    let scenario = sign_in_and_pricing()?;
    let graph = scenario.graph()?;
    let mut request = SearchDecisionRequest {
        query: Some("sign-in pricing".to_owned()),
        limit: 2,
        ..SearchDecisionRequest::default()
    };
    let first = search_decisions_fluent(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &request,
        false,
    )?;
    assert!(
        first.truncated,
        "a third match is left, so the answer says so"
    );
    assert_eq!(first.data.next_cursor.as_deref(), Some("2"));
    assert_eq!(first.data.items.len(), 2);

    request.cursor = first.data.next_cursor;
    let second = search_decisions_fluent(
        &QueryContext::local(),
        scenario.ledger(),
        &graph,
        &request,
        false,
    )?;
    assert!(!second.truncated);
    assert_eq!(second.data.items.len(), 1);
    assert_eq!(second.data.items[0].decision.id, "d:signin");
    assert_eq!(second.data.items[0].missing_terms, vec!["pricing"]);
    Ok(())
}

#[test]
fn path_terms_splits_and_lowercases_segments() {
    assert_eq!(
        path_terms("src/api/auth.rs"),
        vec!["api".to_owned(), "auth".to_owned()]
    );
}

#[test]
fn path_terms_drops_stopwords_and_short_segments() {
    assert_eq!(path_terms("src/lib.rs"), Vec::<String>::new());
    assert_eq!(path_terms("a/b/c.rs"), Vec::<String>::new());
}

#[test]
fn path_terms_handles_branch_like_strings() {
    assert_eq!(
        path_terms("feature/auth-bearer-postgres"),
        vec![
            "feature".to_owned(),
            "auth".to_owned(),
            "bearer".to_owned(),
            "postgres".to_owned()
        ]
    );
}

#[test]
fn text_terms_tokenizes_prose_and_drops_stopwords() {
    let terms = text_terms("Bearer auth on Postgres requires session tokens.");
    assert!(terms.contains(&"bearer".to_owned()));
    assert!(terms.contains(&"postgres".to_owned()));
    assert!(terms.contains(&"tokens".to_owned()));
    assert!(!terms.contains(&"on".to_owned()));
}

#[test]
fn stem_conflates_inflections_of_one_word() {
    for group in [
        vec!["move", "moves", "moved", "moving"],
        vec!["policy", "policies"],
        vec!["queue", "queues", "queued"],
        vec!["process", "processes"],
        vec!["string", "strings"],
        vec!["need", "needs", "needed"],
        vec!["use", "uses"],
        vec!["add", "adds", "added", "adding"],
    ] {
        let stems: BTreeSet<&str> = group.iter().map(|word| stem(word)).collect();
        assert_eq!(stems.len(), 1, "{group:?} should share one stem: {stems:?}");
    }
}

#[test]
fn stem_keeps_different_words_apart() {
    assert_ne!(stem("string"), stem("strategy"));
    assert_ne!(stem("status"), stem("stat"));
    assert_ne!(stem("storage"), stem("store"));
}

#[test]
fn stem_leaves_ids_and_short_words_alone() {
    for word in ["per-host", "3f2a", "gc-ox429", "red", "bus", "1"] {
        assert_eq!(stem(word), word);
    }
}

/// How `text` holds `word`, asked as `recall` asks it.
fn held(word: &str, text: &str) -> Option<WordMatch> {
    RelatedWord::new(word).find_in(text)
}

#[test]
fn a_word_matches_its_noun_and_its_verb() {
    // (what is asked, what a decision says): each way round, since either can be the asked one.
    for (verb, noun) in [
        ("superseded", "supersession"),
        ("supersedes", "supersession"),
        ("superseding", "supersession"),
        ("superseded", "superseder"),
        ("accepted", "acceptance"),
        ("refuted", "refutation"),
        ("rejecting", "rejection"),
        ("decided", "decision"),
        ("decide", "decisions"),
        ("expanded", "expansion"),
        ("created", "creation"),
        ("moved", "movement"),
        ("implemented", "implementation"),
        ("secure", "security"),
        ("approved", "approval"),
        ("proposed", "proposal"),
        ("tracked", "tracker"),
    ] {
        assert_eq!(
            held(verb, noun),
            Some(WordMatch::Word),
            "{verb:?} asked, {noun:?} said"
        );
        assert_eq!(
            held(noun, verb),
            Some(WordMatch::Word),
            "{noun:?} asked, {verb:?} said"
        );
    }
}

#[test]
fn a_word_matches_its_adverb() {
    for (adjective, adverb) in [
        ("public", "publicly"),
        ("direct", "directly"),
        ("current", "currently"),
    ] {
        assert_eq!(
            held(adjective, adverb),
            Some(WordMatch::Word),
            "{adjective:?} asked, {adverb:?} said"
        );
        assert_eq!(
            held(adverb, adjective),
            Some(WordMatch::Word),
            "{adverb:?} asked, {adjective:?} said"
        );
    }
}

#[test]
fn a_word_does_not_match_a_different_word_it_starts() {
    for (asked, said) in [
        ("only", "on"),
        ("string", "strategy"),
        ("sect", "section"),
        ("form", "former"),
        ("storage", "store"),
        ("status", "stat"),
        ("act", "action"),
        ("rel", "relation"),
        ("interface", "service"),
        ("page", "pager"),
    ] {
        assert_eq!(held(asked, said), None, "{asked:?} asked, {said:?} said");
        assert_eq!(held(said, asked), None, "{said:?} asked, {asked:?} said");
    }
}

#[test]
fn a_word_is_compared_as_written_when_it_is_not_just_letters() {
    assert_eq!(held("3f2a", "decision 3f2a is"), Some(WordMatch::Word));
    assert_eq!(held("3f2", "decision 3f2a is"), None, "never by prefix");
    assert_eq!(held("per-host", "one cert per host"), None);
}

#[test]
fn a_stand_in_word_matches_and_is_not_the_word_itself() {
    assert_eq!(
        held("interface", "the ui names every agent"),
        Some(WordMatch::StandIn)
    );
    assert_eq!(
        held("ui", "a friendlier interface"),
        Some(WordMatch::StandIn)
    );
    assert_eq!(
        held("replacement", "it was superseded"),
        Some(WordMatch::StandIn)
    );
    assert_eq!(
        held("wrong", "refutation marks only direct dependents"),
        Some(WordMatch::StandIn)
    );
    assert_eq!(
        held("laptop", "the same in every browser"),
        Some(WordMatch::StandIn)
    );
    // The site draws what the app calls an edge as an arrow (hivemind-ctok).
    assert_eq!(
        held("arrow", "the supersedes edge"),
        Some(WordMatch::StandIn)
    );
    assert_eq!(held("edges", "an arrow"), Some(WordMatch::StandIn));
    // A person asks about the story; the Flow view draws it in chapters (hivemind-9wk9e).
    assert_eq!(
        held("story", "flow's svg chapters draw pixel-true"),
        Some(WordMatch::StandIn)
    );
    assert_eq!(
        held("chapters", "the search story"),
        Some(WordMatch::StandIn)
    );
    // The word itself wins wherever the text also has a stand-in for it.
    assert_eq!(
        held("interface", "the ui, the interface"),
        Some(WordMatch::Word)
    );
    assert_eq!(held("interface", "the service"), None);
}

#[test]
fn the_words_a_question_says_for_what_a_decision_calls_something_else_are_stand_ins() {
    // Everyday words for what the ledger writes another way (hivemind-y7b6c): a competitor check
    // is asked about as the rivals, the pitch deck as the investor presentation, a time zone as
    // whose clock, Flow as the animation, a Pro plan as what we charge.
    for (asked, said) in [
        ("rivals", "competitor check 2026-09-25"),
        ("presentation", "the pitch deck"),
        ("clock", "decision dates read in the reader's time zone"),
        ("rebrand", "renaming the product is paused"),
        ("group", "community name and count"),
        (
            "charging",
            "nothing paywalled until after the own-use trial",
        ),
        ("repositories", "beadline lists repos"),
        ("bot", "the ui names every agent"),
    ] {
        assert_eq!(
            held(asked, said),
            Some(WordMatch::StandIn),
            "{asked:?} asked, {said:?} said"
        );
    }
    // The word itself still beats its stand-in, and a word beside a group is not in it.
    assert_eq!(
        held("rival", "a rival and a competitor"),
        Some(WordMatch::Word)
    );
    assert_eq!(held("slides", "the pitch deck"), None);
    // Left out on purpose (each lost a question on a cell-sized ledger that master answers): "paid"
    // beside the pricing words pulls the pricing decisions over a licence one, "animated" beside
    // "flow" pulls every decision about Flow over the one about the screenshot tool, and "map" in the
    // graph group makes the right one-call answer about a demo's sample graph a list.
    assert_eq!(held("paid", "the price"), None);
    assert_eq!(held("animated", "flow's svg chapters"), None);
}

#[test]
fn every_word_of_a_group_stands_in_for_every_other_and_no_group_reaches_another() {
    for (group, words) in WORD_GROUPS.iter().enumerate() {
        for asked in *words {
            for said in *words {
                if asked != said {
                    assert!(
                        held(asked, said).is_some(),
                        "{asked:?} asked, {said:?} said"
                    );
                }
            }
            for other in WORD_GROUPS
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != group)
                .flat_map(|(_, words)| words.iter())
            {
                assert_eq!(
                    held(asked, other),
                    None,
                    "{asked:?} asked, {other:?} said: two groups share a word"
                );
            }
        }
    }
}

#[test]
fn every_group_of_synonyms_has_a_stray_question_that_uses_one_of_its_words() {
    // The groups are what made a stray question list decisions (hivemind-k25y8), so a group added
    // later needs a stray row of its own: a build that adds one shows its cost in the frozen set.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/recall_frozen/strays.tsv");
    let text = std::fs::read_to_string(&path).expect("the frozen stray questions");
    let questions: Vec<String> = text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| line.split('\t').nth(3).unwrap_or_default().to_lowercase())
        .collect();
    for group in WORD_GROUPS {
        let used = questions.iter().any(|question| {
            question
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| group.iter().any(|member| word.starts_with(member)))
        });
        assert!(used, "no stray question uses a word of {group:?}");
    }
}

#[test]
fn making_a_decision_is_question_framing_and_making_anything_else_is_a_word() {
    assert_eq!(
        resolver_terms("how does the interface refer to an agent that made a decision?"),
        vec!["interface", "refer", "agent"]
    );
    assert_eq!(
        resolver_terms("why did we make the decision to drop workos"),
        vec!["drop", "workos"]
    );
    assert_eq!(
        resolver_terms("who makes decisions about pricing"),
        vec!["pricing"]
    );
    // Alone, "make" is a word a decision may be about.
    assert_eq!(
        resolver_terms("what makes a link the same on every device"),
        vec!["makes", "link", "same", "every", "device"]
    );
    assert_eq!(
        resolver_terms("graph list view made readable"),
        vec!["graph", "list", "view", "made", "readable"]
    );
}

#[test]
fn a_possessive_is_the_word_it_belongs_to() {
    assert_eq!(
        resolver_terms("how far does the website's picture show an agent's names"),
        vec!["far", "website", "picture", "show", "agent", "names"]
    );
    assert_eq!(resolver_terms("why isn't it ready"), vec!["ready"]);
}

#[test]
fn resolver_terms_drop_question_words_and_negations() {
    assert_eq!(
        resolver_terms("Why did we move the demo cell to shared Postgres?"),
        vec!["move", "demo", "cell", "shared", "postgres"]
    );
    // A negation is polarity, not a word to find: it is not a term, but the question is negated.
    assert_eq!(resolver_terms("do not adopt kafka"), vec!["adopt", "kafka"]);
    assert!(resolver_question("do not adopt kafka").negated);
    assert!(!resolver_question("why did we adopt kafka").negated);
}

#[test]
fn resolver_terms_drop_every_negation_spelling() {
    // "doesn't"/"don't"/"isn't"/"aren't"/"won't"/"didn't" ask about an absence of behavior; a
    // decision's own text essentially never contains the contraction verbatim, so none is a term
    // (hivemind-m974), and the bare "not" is held to the same rule (hivemind-g889). "decision"/
    // "the"/"or" are already dropped question words, unrelated to this fix.
    assert_eq!(
        resolver_terms("why doesn't the decision page show accepted or superseded"),
        vec!["page", "show", "accepted", "superseded"]
    );
    assert_eq!(
        resolver_terms("why don't we drop workos when the login metadata is unreadable"),
        vec!["drop", "workos", "login", "metadata", "unreadable"]
    );
    assert_eq!(
        resolver_terms("why isn't workos dropped when the login metadata is unreadable"),
        vec!["workos", "dropped", "login", "metadata", "unreadable"]
    );
    assert_eq!(
        resolver_terms("why aren't experiments shown here"),
        vec!["experiments", "shown", "here"]
    );
    assert_eq!(
        resolver_terms("why won't the query return this decision"),
        vec!["query", "return"]
    );
    assert_eq!(
        resolver_terms("why didn't the decision page show this"),
        vec!["page", "show"]
    );
    assert_eq!(
        resolver_terms("why does the decision page not show this"),
        vec!["page", "show"]
    );
    // Every other negation spells the same: the bare ones, the other contractions, a cannot, and a
    // typographic apostrophe.
    for question in [
        "why does the page no longer show this",
        "why does the page never show this",
        "why do we show this without a page",
        "why can't the page show this",
        "why cannot the page show this",
        "why wasn't the page shown",
        "why don\u{2019}t we show the page",
    ] {
        let asked = resolver_question(question);
        assert!(asked.negated, "{question:?} is negated");
        for negation in [
            "no",
            "never",
            "without",
            "can't",
            "cannot",
            "wasn't",
            "don\u{2019}t",
            "don't",
        ] {
            assert!(
                !asked.terms.iter().any(|term| term == negation),
                "{question:?} must not search for {negation:?}: {:?}",
                asked.terms
            );
        }
    }
}

#[test]
fn resolver_terms_drop_every_contraction_a_task_question_opens_with() {
    // An agent opens a question with "I'm changing ...", "we're editing ..." or "let's add ...".
    // The contraction is the asker talking, not a word a decision holds: the question has the
    // terms it has without it (hivemind-e9340). "I", "we", "you" and "they" are already dropped.
    let bare = resolver_terms("editing the public demo data");
    assert_eq!(bare, vec!["editing", "public", "demo", "data"]);
    for contraction in [
        "I'm", "I've", "I'd", "I'll", "we're", "we've", "we'd", "we'll", "you're", "you've",
        "you'd", "you'll", "they're", "they've", "they'd", "they'll", "let's",
    ] {
        for opener in [
            contraction.to_owned(),
            contraction.to_uppercase(),
            contraction.replace('\'', "\u{2019}"),
        ] {
            let question = format!("{opener} editing the public demo data");
            assert_eq!(resolver_terms(&question), bare, "{question:?}");
            let asked = resolver_question(&question);
            assert!(!asked.negated, "{question:?}");

            let content = content_query(&question);
            assert_eq!(
                content.query.as_deref(),
                Some("editing public demo data"),
                "{question:?}"
            );
            assert!(
                content
                    .ignored
                    .contains(&opener.to_lowercase().replace('\u{2019}', "'")),
                "{question:?} reports its opener as dropped: {:?}",
                content.ignored
            );
        }
    }
}

#[test]
fn a_contraction_mid_question_is_dropped_and_a_plain_let_is_still_asked_about() {
    // Anywhere in the question, not only first.
    assert_eq!(
        resolver_terms("the frontend turns the graph, and we're changing it; what did we settle?"),
        vec!["frontend", "turns", "graph", "changing", "settle"]
    );
    // "let's" is "let us", never the possessive of "let"; the word "let" is a real word to look
    // for ("why do we let agents write").
    assert_eq!(
        resolver_terms("let's go with workos"),
        vec!["workos"],
        "`let's` does not become the term `let`"
    );
    assert_eq!(
        resolver_terms("why do we let agents write directly"),
        vec!["let", "agents", "write", "directly"]
    );
    // The other possessives still belong to their word.
    assert_eq!(
        resolver_terms("the website's footer"),
        vec!["website", "footer"]
    );
    // A question of nothing but the contraction is searched as written, like any bare framing.
    let bare = resolver_question("I'm");
    assert_eq!(bare.terms, vec!["i'm"]);
    assert!(!bare.negated);
}

#[test]
fn a_question_of_only_framing_and_negations_is_searched_as_written() {
    // Nothing is left to ask about, so the words are searched as written -- as "why did we" is --
    // rather than matching every decision; there is no polarity to apply to nothing.
    let asked = resolver_question("why not");
    assert_eq!(asked.terms, vec!["why", "not"]);
    assert!(!asked.negated);
    let bare = content_query("why didn't we");
    assert_eq!(bare.query, None);
    assert!(!bare.negated);
}

#[test]
fn what_a_negation_reaches_is_the_rest_of_its_clause_in_whole_words() {
    // Every spelling of the negation leaves nothing outright after it, up to the end of its clause.
    for (negated, outright) in [
        ("Do not adopt Kafka", "Do"),
        ("Don't adopt Kafka", ""),
        ("Don\u{2019}t adopt Kafka", ""),
        ("NO Kafka for events", ""),
        ("Never page on-call for this", ""),
        ("Ship without TLS", "Ship"),
        ("The cli cannot read it", "The cli"),
        ("Sign-in isn't blocked by billing", "Sign in"),
    ] {
        assert_eq!(outside_negation(negated), outright, "{negated:?}");
    }
    // A clause break ends the reach: the words of the next clause are said outright again.
    assert_eq!(
        outside_negation("Decision links use title slugs, not slugs remembered per browser"),
        "Decision links use title slugs"
    );
    assert_eq!(
        outside_negation("Graph layer: dashed, no arrowhead; first five (never more) per decision"),
        "Graph layer dashed first five per decision"
    );
    // Whole words only: "Notion" and "note" are not "not".
    for positive in [
        "Adopt Kafka for events",
        "Notion is the commercial layer",
        "Take a note of every export",
        "Another nominal cost",
    ] {
        assert_eq!(outside_negation(positive), positive);
    }
}

#[test]
fn resolver_terms_dedupe_and_fall_back_when_only_stopwords() {
    assert_eq!(resolver_terms("queue Queue queue"), vec!["queue"]);
    assert_eq!(resolver_terms("why did we"), vec!["why", "did", "we"]);
    assert_eq!(
        resolver_terms("per-host sqlite,"),
        vec!["per-host", "sqlite"]
    );
}

#[test]
fn resolver_terms_drop_the_verbs_people_ask_about_a_decision_with() {
    for question in [
        "why did we pick shadcn for the design system",
        "why was shadcn picked for the design system",
        "why did we choose shadcn for the design system",
        "why we chose shadcn for the design system",
        "why was shadcn chosen for the design system",
        "why did we go with shadcn for the design system",
        "why we went with shadcn for the design system",
        "why did we decide on shadcn for the design system",
        "why we decided on shadcn for the design system",
        "why did we settle on shadcn for the design system",
        "why we settled on shadcn for the design system",
        "why did we opt for shadcn for the design system",
        "why we opted for shadcn for the design system",
        "who picks shadcn for the design system",
        "who chooses shadcn for the design system",
        "who decides on shadcn for the design system",
        "who goes with shadcn for the design system",
        "who settles on shadcn for the design system",
        "who opts for shadcn for the design system",
    ] {
        assert_eq!(
            resolver_terms(question),
            vec!["shadcn", "design", "system"],
            "{question:?}"
        );
    }
}

#[test]
fn resolver_terms_drop_framing_adverbs() {
    assert_eq!(
        resolver_terms("why is the courtroom demo still on the site"),
        vec!["courtroom", "demo", "site"]
    );
    for adverb in [
        "still",
        "again",
        "ever",
        "even",
        "really",
        "actually",
        "now",
        "anymore",
        "currently",
    ] {
        assert_eq!(
            resolver_terms(&format!("why do we {adverb} keep the ledger")),
            vec!["keep", "ledger"],
            "{adverb}"
        );
    }
}

#[test]
fn a_verb_partner_is_a_term_outside_its_phrase() {
    // "go" is a language: it is framing only right in front of "with".
    assert_eq!(
        resolver_terms("why did we pick go for the cli"),
        vec!["go", "cli"]
    );
    assert_eq!(resolver_terms("why did we go with go"), vec!["go"]);
    assert_eq!(
        resolver_terms("why did we go with go for the cli"),
        vec!["go", "cli"]
    );
    assert_eq!(
        resolver_terms("why is opt on the path"),
        vec!["opt", "path"]
    );
    assert_eq!(
        resolver_terms("why did we settle the queue question"),
        vec!["settle", "queue", "question"]
    );
    // Only the fixed partners count: "go to" is not "go with".
    assert_eq!(resolver_terms("why go to postgres"), vec!["go", "postgres"]);
}

#[test]
fn a_question_of_only_decision_verbs_falls_back_to_its_words() {
    assert_eq!(resolver_terms("pick"), vec!["pick"]);
    assert_eq!(
        resolver_terms("why did we pick"),
        vec!["why", "did", "we", "pick"]
    );
    assert_eq!(resolver_terms("go with"), vec!["go", "with"]);
}

#[test]
fn content_query_drops_decision_verbs_and_reports_them() {
    let asked = content_query("what did we pick about projects");
    assert_eq!(asked.query.as_deref(), Some("projects"));
    assert_eq!(asked.ignored, vec!["what", "did", "we", "pick", "about"]);

    let bare = content_query("why did we go with");
    assert_eq!(bare.query, None);
    assert_eq!(bare.ignored, vec!["why", "did", "we", "go", "with"]);

    // "go" frames the question once and is asked about once: it is searched for, not dropped.
    let language = content_query("why did we go with go");
    assert_eq!(language.query.as_deref(), Some("go"));
    assert_eq!(language.ignored, vec!["why", "did", "we", "with"]);
}

#[test]
fn content_query_drops_every_negation_and_says_the_question_is_negated() {
    // recall's `content_query` shares `resolver_terms`' question words and negations, so a "why
    // doesn't…" or "why does … not" recall query requires neither of every candidate (hivemind-m974,
    // hivemind-g889); the negation is reported as ignored and as the question's polarity.
    let asked = content_query("why doesn't the decision page show accepted or superseded");
    assert_eq!(
        asked.query.as_deref(),
        Some("page show accepted superseded")
    );
    assert!(asked.ignored.contains(&"doesn't".to_owned()));
    assert!(asked.negated);

    let spelled_out =
        content_query("why does the decision page not show when a decision was accepted");
    assert_eq!(spelled_out.query.as_deref(), Some("page show accepted"));
    assert!(spelled_out.ignored.contains(&"not".to_owned()));
    assert!(spelled_out.negated);

    assert!(!content_query("why does the decision page show accepted").negated);
}

#[test]
fn overlap_score_is_fraction_of_query_terms_matched() {
    let query = vec!["auth".to_owned(), "postgres".to_owned(), "cache".to_owned()];
    let candidate = vec!["auth".to_owned(), "postgres".to_owned()];
    assert_eq!(overlap_score(&query, &candidate), 2.0 / 3.0);
}

#[test]
fn overlap_score_is_zero_for_empty_query_or_no_overlap() {
    assert_eq!(overlap_score(&[], &["auth".to_owned()]), 0.0);
    assert_eq!(
        overlap_score(&["auth".to_owned()], &["unrelated".to_owned()]),
        0.0
    );
}

#[test]
fn overlapping_terms_is_sorted_and_deduped() {
    let query = vec!["postgres".to_owned(), "auth".to_owned(), "auth".to_owned()];
    let candidate = vec!["auth".to_owned(), "unrelated".to_owned()];
    assert_eq!(
        overlapping_terms(&query, &candidate),
        vec!["auth".to_owned()]
    );
}

fn situational_fixture() -> Result<(InMemoryEventLedger, MemoryGraph)> {
    let ledger = InMemoryEventLedger::new();
    for event in [
        test_event(
            1,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": "evidence:auth-note",
                "content": "Bearer auth on Postgres requires session tokens for the API layer",
                "source": "test"
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:auth",
                "title": "Adopt bearer auth",
                "rationale": "Keeps session handling stateless",
                "topic_keys": ["auth"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": ["evidence:auth-note"]
            }),
            "2026-01-01T00:01:00Z",
        ),
        test_event(
            3,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:auth-legacy",
                "title": "Legacy cookie auth still in place",
                "rationale": "Predates the bearer migration",
                "topic_keys": ["auth"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:02:00Z",
        ),
        test_event(
            4,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:cache",
                "title": "Use Redis for read-through cache",
                "rationale": "Cuts database load on hot reads",
                "topic_keys": ["caching"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:03:00Z",
        ),
    ] {
        ledger.append(event)?;
    }
    let graph = MemoryGraph::default();
    rebuild_graph(&ledger, &graph)?;
    Ok((ledger, graph))
}

#[test]
fn situational_decisions_surface_for_a_touched_path_and_rank_by_overlap() -> Result<()> {
    let (ledger, graph) = situational_fixture()?;
    let context = QueryContext::local();

    let response = get_situational_decisions(
        &context,
        &graph,
        &ledger,
        &SituationalRequest {
            paths: vec!["src/api/auth.rs".to_owned()],
            limit: 10,
            ..SituationalRequest::default()
        },
    )?;

    assert_eq!(
        response.data.query_terms,
        vec!["api".to_owned(), "auth".to_owned()]
    );
    assert_eq!(response.data.total_matches, 2);
    let ids: Vec<&str> = response
        .data
        .matches
        .iter()
        .map(|m| m.decision.id.as_str())
        .collect();
    assert_eq!(ids, vec!["decision:auth", "decision:auth-legacy"]);

    let top = &response.data.matches[0];
    assert_eq!(top.score, 1.0);
    assert!(top
        .matched_via
        .iter()
        .any(|reason| matches!(reason, MatchReason::TopicKey { topic } if topic == "auth")));
    assert!(top.matched_via.iter().any(|reason| matches!(
        reason,
        MatchReason::EvidenceOverlap { evidence_id, .. } if evidence_id == "evidence:auth-note"
    )));

    let second = &response.data.matches[1];
    assert_eq!(second.decision.id, "decision:auth-legacy");
    assert!(second.score < top.score);
    Ok(())
}

#[test]
fn situational_decisions_dedup_evidence_overlap_reasons_for_repeated_based_on_edge() -> Result<()> {
    // A decision can end up BASED_ON the same evidence item via two separate events at
    // two different offsets (e.g. evidence_ids at proposal time, then a later manual
    // RelationAdded re-linking the same evidence) — this must not double up matched_via.
    let ledger = InMemoryEventLedger::new();
    for event in [
        test_event(
            1,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": "evidence:auth-note",
                "content": "Bearer auth on Postgres requires session tokens for the API layer",
                "source": "test"
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:auth",
                "title": "Adopt bearer auth",
                "rationale": "Keeps session handling stateless",
                "topic_keys": ["auth"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": ["evidence:auth-note"]
            }),
            "2026-01-01T00:01:00Z",
        ),
        test_event(
            3,
            EventType::RelationAdded,
            "actor:auditor",
            json!({
                "relation": EventRelationKind::BasedOn,
                "from_id": "decision:auth",
                "to_id": "evidence:auth-note"
            }),
            "2026-01-01T00:02:00Z",
        ),
    ] {
        ledger.append(event)?;
    }
    let graph = MemoryGraph::default();
    rebuild_graph(&ledger, &graph)?;
    let context = QueryContext::local();

    let response = get_situational_decisions(
        &context,
        &graph,
        &ledger,
        &SituationalRequest {
            paths: vec!["src/api/auth.rs".to_owned()],
            limit: 10,
            ..SituationalRequest::default()
        },
    )?;

    assert_eq!(response.data.total_matches, 1);
    let matched_via = &response.data.matches[0].matched_via;
    let evidence_overlap_count = matched_via
        .iter()
        .filter(|reason| {
            matches!(reason, MatchReason::EvidenceOverlap { evidence_id, .. } if evidence_id == "evidence:auth-note")
        })
        .count();
    assert_eq!(
        evidence_overlap_count, 1,
        "duplicate BASED_ON edge must not duplicate the EvidenceOverlap reason: {matched_via:?}"
    );
    Ok(())
}

#[test]
fn situational_decisions_do_not_surface_for_an_unrelated_path() -> Result<()> {
    let (ledger, graph) = situational_fixture()?;
    let context = QueryContext::local();

    let response = get_situational_decisions(
        &context,
        &graph,
        &ledger,
        &SituationalRequest {
            paths: vec!["src/billing/invoice.rs".to_owned()],
            limit: 10,
            ..SituationalRequest::default()
        },
    )?;

    assert_eq!(response.data.total_matches, 0);
    assert!(response.data.matches.is_empty());
    Ok(())
}

/// One decision per entry of `topic_keys`, none with evidence, so only the topic-key rule can
/// make a decision surface.
fn situational_topic_fixture(
    decisions: &[(&str, &[&str])],
) -> Result<(InMemoryEventLedger, MemoryGraph)> {
    let ledger = InMemoryEventLedger::new();
    for (index, (decision_id, topic_keys)) in decisions.iter().enumerate() {
        ledger.append(test_event(
            index as u128 + 1,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": decision_id,
                "title": format!("Decision {decision_id}"),
                "rationale": "Topic key matching",
                "topic_keys": topic_keys,
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:00Z",
        ))?;
    }
    let graph = MemoryGraph::default();
    rebuild_graph(&ledger, &graph)?;
    Ok((ledger, graph))
}

fn situational_for(
    ledger: &InMemoryEventLedger,
    graph: &MemoryGraph,
    path: &str,
) -> Result<SituationalResults> {
    Ok(get_situational_decisions(
        &QueryContext::local(),
        graph,
        ledger,
        &SituationalRequest {
            paths: vec![path.to_owned()],
            limit: 10,
            ..SituationalRequest::default()
        },
    )?
    .data)
}

fn situational_ids(results: &SituationalResults) -> Vec<&str> {
    results
        .matches
        .iter()
        .map(|m| m.decision.id.as_str())
        .collect()
}

#[test]
fn situational_multi_word_topic_key_matches_when_every_part_is_a_situation_term() -> Result<()> {
    let (ledger, graph) = situational_topic_fixture(&[
        ("decision:scope", &["project-scope"]),
        ("decision:other", &["billing"]),
    ])?;

    // A file whose name spells the key with an underscore, and a branch that spells it with a hyphen.
    for path in ["src/queries/project_scope.rs", "feature/project-scope"] {
        let results = situational_for(&ledger, &graph, path)?;
        assert_eq!(situational_ids(&results), vec!["decision:scope"], "{path}");
        let found = &results.matches[0];
        assert_eq!(
            found.matched_via,
            vec![MatchReason::TopicKey {
                topic: "project-scope".to_owned()
            }],
            "{path}: the reason names the whole key, not one of its parts"
        );
    }

    // Both parts are in the situation, so both count toward the score: `queries`, `project` and
    // `scope` are the situation's terms and the key covers two of the three.
    let results = situational_for(&ledger, &graph, "src/queries/project_scope.rs")?;
    assert_eq!(
        results.query_terms,
        vec![
            "project".to_owned(),
            "queries".to_owned(),
            "scope".to_owned()
        ]
    );
    assert!((results.matches[0].score - 2.0 / 3.0).abs() < f64::EPSILON);
    Ok(())
}

#[test]
fn situational_multi_word_topic_key_needs_every_part() -> Result<()> {
    let (ledger, graph) = situational_topic_fixture(&[("decision:scope", &["project-scope"])])?;

    for path in [
        "src/queries/project.rs",
        "src/queries/scope.rs",
        "src/projects/scoped.rs",
        "src/billing/invoice.rs",
    ] {
        let results = situational_for(&ledger, &graph, path)?;
        assert!(
            results.matches.is_empty(),
            "{path} holds only part of `project-scope`"
        );
    }

    // The parts need not be next to each other or in the key's order: two touched paths that
    // each hold one part together hold both.
    let results = get_situational_decisions(
        &QueryContext::local(),
        &graph,
        &ledger,
        &SituationalRequest {
            paths: vec![
                "src/queries/scope.rs".to_owned(),
                "src/project.rs".to_owned(),
            ],
            limit: 10,
            ..SituationalRequest::default()
        },
    )?
    .data;
    assert_eq!(situational_ids(&results), vec!["decision:scope"]);
    Ok(())
}

#[test]
fn situational_topic_key_listed_twice_is_one_reason() -> Result<()> {
    let (ledger, graph) = situational_topic_fixture(&[(
        "decision:scope",
        &["project-scope", "project-scope", "auth"],
    )])?;

    let results = situational_for(&ledger, &graph, "src/auth/project_scope.rs")?;
    assert_eq!(
        results.matches[0].matched_via,
        vec![
            MatchReason::TopicKey {
                topic: "auth".to_owned()
            },
            MatchReason::TopicKey {
                topic: "project-scope".to_owned()
            },
        ],
        "one reason per key, in key order"
    );
    Ok(())
}

#[test]
fn topic_key_parts_within_reads_the_key_like_a_path() {
    let query: BTreeSet<&str> = ["api", "project", "scope"].into_iter().collect();
    let parts = |key: &str| topic_key_parts_within(key, &query);

    assert_eq!(parts("auth"), None);
    assert_eq!(parts("api"), Some(vec!["api".to_owned()]));
    assert_eq!(
        parts("project-scope"),
        Some(vec!["project".to_owned(), "scope".to_owned()])
    );
    assert_eq!(
        parts("Project_Scope"),
        Some(vec!["project".to_owned(), "scope".to_owned()]),
        "case and separator do not matter"
    );
    assert!(
        parts("project-scope-api").is_some() && parts("api-project-scope").is_some(),
        "the order of the parts does not matter"
    );
    assert_eq!(parts("project-scope-auth"), None, "one part missing");
    // A part no situation can hold (`path_terms` drops it) is not asked for.
    assert_eq!(parts("test-api"), Some(vec!["api".to_owned()]));
    assert_eq!(parts("test"), None, "a key of nothing but dropped parts");
    assert_eq!(parts(""), None);
}

#[test]
fn situational_decisions_annotate_changed_since_boundary() -> Result<()> {
    let (ledger, graph) = situational_fixture()?;
    let context = QueryContext::local();

    let response = get_situational_decisions(
        &context,
        &graph,
        &ledger,
        &SituationalRequest {
            paths: vec!["src/api/auth.rs".to_owned()],
            since_offset: Some(2),
            limit: 10,
            ..SituationalRequest::default()
        },
    )?;

    assert!(response.data.since_boundary.is_some());
    let by_id: BTreeMap<&str, Option<bool>> = response
        .data
        .matches
        .iter()
        .map(|m| (m.decision.id.as_str(), m.changed_since))
        .collect();
    assert_eq!(by_id.get("decision:auth"), Some(&Some(false)));
    assert_eq!(by_id.get("decision:auth-legacy"), Some(&Some(true)));
    Ok(())
}

#[test]
fn situational_changed_since_sees_a_change_past_the_first_page_of_events() -> Result<()> {
    let (ledger, _) = situational_fixture()?;
    let boundary = ledger.latest_offset()?;
    // More events than one page of the changed-since rows holds, none of them naming a decision.
    for n in 0..=(MAX_QUERY_RESULTS as u128) {
        ledger.append(test_event(
            1_000 + n,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": format!("evidence:filler-{n}"),
                "content": "unrelated note",
                "source": "test"
            }),
            "2026-01-02T00:00:00Z",
        ))?;
    }
    // The only change to a matched decision is the last event in the window.
    ledger.append(test_event(
        9_999,
        EventType::DecisionAccepted,
        "actor:planner",
        json!({ "decision_id": "decision:auth-legacy" }),
        "2026-01-03T00:00:00Z",
    ))?;
    let graph = MemoryGraph::default();
    rebuild_graph(&ledger, &graph)?;

    let response = get_situational_decisions(
        &QueryContext::local(),
        &graph,
        &ledger,
        &SituationalRequest {
            paths: vec!["src/api/auth.rs".to_owned()],
            since_offset: Some(boundary),
            limit: 10,
            ..SituationalRequest::default()
        },
    )?;

    let by_id: BTreeMap<&str, Option<bool>> = response
        .data
        .matches
        .iter()
        .map(|m| (m.decision.id.as_str(), m.changed_since))
        .collect();
    assert_eq!(by_id.get("decision:auth-legacy"), Some(&Some(true)));
    assert_eq!(by_id.get("decision:auth"), Some(&Some(false)));
    Ok(())
}

#[test]
fn situational_decisions_reject_empty_situation() {
    let context = QueryContext::local();
    let graph = MemoryGraph::default();
    let ledger = InMemoryEventLedger::new();
    let err = get_situational_decisions(&context, &graph, &ledger, &SituationalRequest::default())
        .expect_err("empty paths must be rejected");
    assert!(err.to_string().contains("at least one path"));
}

#[test]
fn get_supersession_chain_walks_both_directions() -> Result<()> {
    let mut graph = FixtureGraph::sample();
    graph
        .edges
        .insert((RelationKind::Supersedes, "d2".to_owned(), "d1".to_owned()));
    graph
        .edges
        .insert((RelationKind::Supersedes, "d3".to_owned(), "d2".to_owned()));
    graph.decisions.insert(
        "d3".to_owned(),
        (
            "Newest".to_owned(),
            "latest".to_owned(),
            vec!["infra".to_owned()],
        ),
    );

    let chain = get_supersession_chain(&graph, "d2")?;
    assert_eq!(
        chain.data.chain.decision_ids,
        vec!["d1".to_owned(), "d2".to_owned(), "d3".to_owned()]
    );
    assert_eq!(chain.data.chain.input_index, 1);
    assert!(chain.data.forks.is_empty());
    Ok(())
}

#[test]
fn neighborhood_structure_returns_full_one_hop() -> Result<()> {
    let graph = FixtureGraph::sample();
    let response = neighborhood_structure(&graph, "d1", &NeighborhoodRequest::all())?;

    assert!(response.data.root.present);
    assert_eq!(response.data.root.id, "d1");
    assert_eq!(response.data.root.kind, NodeKind::Decision);

    let edge_relations: Vec<RelationKind> = response
        .data
        .edges
        .iter()
        .map(|edge| edge.relation)
        .collect();
    assert!(edge_relations.contains(&RelationKind::ProposedBy));
    assert!(edge_relations.contains(&RelationKind::AcceptedBy));
    assert!(edge_relations.contains(&RelationKind::HasOption));
    assert!(edge_relations.contains(&RelationKind::Chose));
    assert!(edge_relations.contains(&RelationKind::BasedOn));
    assert!(edge_relations.contains(&RelationKind::PremisedOn));
    // SUPPORTS arrives via 2-hop from the visible hypothesis h1 <- e1
    assert!(edge_relations.contains(&RelationKind::Supports));

    let node_ids: Vec<&str> = response.data.nodes.iter().map(|n| n.id.as_str()).collect();
    for expected in ["d1", "actor:1", "actor:2", "o1", "o2", "e1", "h1"] {
        assert!(node_ids.contains(&expected), "missing node {expected}");
    }

    let root_node = response
        .data
        .nodes
        .iter()
        .find(|n| n.id == "d1")
        .ok_or_else(|| query_error("root node present"))?;
    assert_eq!(root_node.decision_status, Some(DecisionStatus::Accepted));

    let hypothesis_node = response
        .data
        .nodes
        .iter()
        .find(|n| n.id == "h1")
        .ok_or_else(|| query_error("hypothesis node present"))?;
    assert_eq!(
        hypothesis_node.hypothesis_status,
        Some(HypothesisStatus::Supported)
    );

    let mut sorted = response.data.edges.clone();
    sorted.sort_by(|a, b| {
        (a.relation, &a.from, &a.to, a.event_origin).cmp(&(
            b.relation,
            &b.from,
            &b.to,
            b.event_origin,
        ))
    });
    assert_eq!(sorted, response.data.edges, "edges must be deterministic");

    Ok(())
}

#[test]
fn neighborhood_structure_filters_by_relation() -> Result<()> {
    let graph = FixtureGraph::sample();
    let request = NeighborhoodRequest::with_relations([RelationKind::ProposedBy]);
    let response = neighborhood_structure(&graph, "d1", &request)?;

    for edge in &response.data.edges {
        assert_eq!(edge.relation, RelationKind::ProposedBy);
    }
    let node_ids: Vec<&str> = response.data.nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(node_ids.contains(&"actor:1"));
    assert!(!node_ids.contains(&"o1"), "options filtered out");
    assert!(!node_ids.contains(&"e1"), "evidence filtered out");
    Ok(())
}

#[test]
fn neighborhood_structure_handles_missing_decision() -> Result<()> {
    let graph = FixtureGraph::sample();
    let response = neighborhood_structure(&graph, "no-such-decision", &NeighborhoodRequest::all())?;

    assert!(!response.data.root.present);
    assert!(response.data.nodes.is_empty());
    assert!(response.data.edges.is_empty());
    assert_eq!(response.result_count, 0);
    Ok(())
}

#[test]
fn neighborhood_structure_reports_branched_supersession() -> Result<()> {
    let mut graph = FixtureGraph::sample();
    graph.decisions.insert(
        "branch_a".to_owned(),
        ("A".to_owned(), "rationale".to_owned(), Vec::new()),
    );
    graph.decisions.insert(
        "branch_b".to_owned(),
        ("B".to_owned(), "rationale".to_owned(), Vec::new()),
    );
    graph.edges.insert((
        RelationKind::Supersedes,
        "d1".to_owned(),
        "branch_a".to_owned(),
    ));
    graph.edges.insert((
        RelationKind::Supersedes,
        "d1".to_owned(),
        "branch_b".to_owned(),
    ));

    let response = neighborhood_structure(&graph, "d1", &NeighborhoodRequest::all())?;

    let supersedes_targets: Vec<&str> = response
        .data
        .edges
        .iter()
        .filter(|edge| edge.relation == RelationKind::Supersedes && edge.from == "d1")
        .map(|edge| edge.to.as_str())
        .collect();
    assert!(supersedes_targets.contains(&"branch_a"));
    assert!(supersedes_targets.contains(&"branch_b"));
    Ok(())
}

#[test]
fn neighborhood_structure_includes_refuting_evidence_via_hypothesis() -> Result<()> {
    let mut graph = FixtureGraph::sample();
    graph
        .edges
        .insert((RelationKind::Refutes, "e2".to_owned(), "h1".to_owned()));

    let response = neighborhood_structure(&graph, "d1", &NeighborhoodRequest::all())?;

    let refutes_edges: Vec<&NeighborEdge> = response
        .data
        .edges
        .iter()
        .filter(|edge| edge.relation == RelationKind::Refutes)
        .collect();
    assert_eq!(refutes_edges.len(), 1);
    assert_eq!(refutes_edges[0].from, "e2");
    assert_eq!(refutes_edges[0].to, "h1");

    let node_ids: Vec<&str> = response.data.nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(node_ids.contains(&"e2"), "refuting evidence reached via h1");

    let hypothesis_node = response
        .data
        .nodes
        .iter()
        .find(|n| n.id == "h1")
        .ok_or_else(|| query_error("hypothesis node present"))?;
    assert_eq!(
        hypothesis_node.hypothesis_status,
        Some(HypothesisStatus::Refuted)
    );
    Ok(())
}

#[test]
fn neighborhood_structure_rejects_empty_id() {
    let graph = FixtureGraph::sample();
    let error = neighborhood_structure(&graph, "   ", &NeighborhoodRequest::all())
        .expect_err("empty id rejected");
    assert!(format!("{error}").contains("decision_id"));
}

#[test]
fn get_supersession_chain_detects_cycle() {
    let mut graph = FixtureGraph::sample();
    graph
        .edges
        .insert((RelationKind::Supersedes, "d2".to_owned(), "d1".to_owned()));
    graph
        .edges
        .insert((RelationKind::Supersedes, "d1".to_owned(), "d2".to_owned()));

    let error = get_supersession_chain(&graph, "d1").expect_err("cycle should fail");
    assert!(format!("{error}").contains("cycle detected"));
}

// ---------------------------------------------------------------------------
// get_compact_view tests
// ---------------------------------------------------------------------------

#[test]
fn compact_view_empty_id_is_rejected() {
    let graph = graph_from_events([]).expect("empty graph");
    let error = get_compact_view(&graph, "").expect_err("empty id rejected");
    assert!(format!("{error}").contains("decision_id"));
}

#[test]
fn compact_view_returns_none_for_missing_decision() -> Result<()> {
    let graph = graph_from_events([])?;
    let response = get_compact_view(&graph, "does-not-exist")?;
    assert!(response.data.is_none());
    assert_eq!(response.result_count, 0);
    Ok(())
}

#[test]
fn compact_view_simple_proposed_decision() -> Result<()> {
    let graph = graph_from_events([test_event(
        1,
        EventType::DecisionProposed,
        "actor:a",
        json!({
            "decision_id": "d:simple",
            "title": "Simple decision",
            "rationale": "Because",
            "topic_keys": ["test"],
            "option_ids": ["opt:yes", "opt:no"],
            "chosen_option_id": "opt:yes",
            "hypothesis_ids": [],
            "evidence_ids": []
        }),
        "2026-01-01T00:00:00Z",
    )])?;

    let response = get_compact_view(&graph, "d:simple")?;
    let view = response.data.ok_or_else(|| query_error("decision found"))?;

    assert_eq!(view.decision.id, "d:simple");
    assert_eq!(view.decision.status, DecisionStatus::Proposed);
    assert!(view.supersession_chain.is_none());
    assert!(view.contest.is_none());
    assert!(view.hypotheses.is_empty());
    assert!(view.evidence_ids.is_empty());
    assert!(view.active_blockers.is_empty());

    assert_eq!(view.elided.superseded_decision_count, 0);
    assert_eq!(view.elided.unchosen_option_count, 1); // opt:no is unchosen
    Ok(())
}

#[test]
fn compact_view_resolves_to_terminal_in_supersession_chain() -> Result<()> {
    let graph = graph_from_events([
        test_event(
            1,
            EventType::DecisionProposed,
            "actor:a",
            json!({
                "decision_id": "d:old",
                "title": "Old decision",
                "rationale": "Old rationale",
                "topic_keys": ["arch"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::DecisionProposed,
            "actor:a",
            json!({
                "decision_id": "d:new",
                "title": "New decision",
                "rationale": "New rationale",
                "topic_keys": ["arch"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T01:00:00Z",
        ),
        test_event(
            3,
            EventType::DecisionSuperseded,
            "actor:a",
            json!({
                "old_decision_id": "d:old",
                "new_decision_id": "d:new"
            }),
            "2026-01-01T01:01:00Z",
        ),
    ])?;

    // Query via the old (superseded) decision: should resolve to terminal
    let response = get_compact_view(&graph, "d:old")?;
    let view = response
        .data
        .ok_or_else(|| query_error("found via superseded id"))?;

    assert_eq!(view.decision.id, "d:new", "terminal decision is returned");
    assert!(view.supersession_chain.is_some());
    let chain = view
        .supersession_chain
        .ok_or_else(|| query_error("supersession chain present"))?;
    assert_eq!(chain.chain_length, 2);
    assert_eq!(chain.oldest_id, "d:old");
    assert_eq!(view.elided.superseded_decision_count, 1);

    // Query via terminal directly: same result
    let via_terminal = get_compact_view(&graph, "d:new")?;
    let terminal_view = via_terminal
        .data
        .ok_or_else(|| query_error("terminal view found"))?;
    assert_eq!(terminal_view.decision.id, "d:new");
    Ok(())
}

fn fork(at: &str, side: SupersessionSide, candidates: &[&str]) -> SupersessionFork {
    SupersessionFork {
        at: at.to_owned(),
        side,
        candidates: candidates.iter().map(|id| (*id).to_owned()).collect(),
    }
}

/// A fork whose candidates are titled with their own ids, as `proposed_event` titles them.
fn named_fork(at: &str, side: SupersessionSide, candidates: &[&str]) -> NamedSupersessionFork {
    NamedSupersessionFork {
        at: at.to_owned(),
        side,
        candidates: candidates
            .iter()
            .map(|id| ForkCandidate {
                decision_id: (*id).to_owned(),
                title: (*id).to_owned(),
            })
            .collect(),
    }
}

#[test]
fn compact_view_of_a_decision_two_others_superseded_says_no_single_terminal_exists() -> Result<()> {
    // d:w was superseded by d:x, which d:a and d:b then each superseded.
    let graph = graph_from_events([
        proposed_event(1, "d:w", "agent:scribe"),
        proposed_event(2, "d:x", "agent:scribe"),
        proposed_event(3, "d:a", "agent:scribe"),
        proposed_event(4, "d:b", "agent:scribe"),
        superseded_event(5, "d:w", "d:x"),
        superseded_event(6, "d:x", "d:a"),
        superseded_event(7, "d:x", "d:b"),
    ])?;
    let expected = fork("d:x", SupersessionSide::Newer, &["d:a", "d:b"]);

    let line = walk_supersession(&graph, "d:w")?.data;
    assert_eq!(line.chain.decision_ids, vec!["d:w", "d:x"]);
    assert_eq!(line.chain.input_index, 0);
    assert_eq!(line.forks, vec![expected.clone()]);

    // `chain` answers with the line to the fork and names the decisions past it: nothing is
    // picked as current, and it is no failure.
    let answer = get_supersession_chain(&graph, "d:w")?;
    assert_eq!(answer.data.chain, line.chain);
    assert_eq!(
        answer.data.forks,
        vec![named_fork("d:x", SupersessionSide::Newer, &["d:a", "d:b"])]
    );
    assert_eq!(
        answer.data.forks[0].note(),
        "d:x is superseded by 2 decisions, so no single decision is current"
    );

    // From the fork itself and from anything older in its chain, the view ends at the fork:
    // d:x is shown as what it is, superseded, with the two decisions that followed it named.
    for start in ["d:x", "d:w"] {
        let view = get_compact_view(&graph, start)?
            .data
            .ok_or_else(|| query_error("view found"))?;
        assert_eq!(view.decision.id, "d:x", "from {start}");
        assert_eq!(view.decision.status, DecisionStatus::Superseded);
        let summary = view
            .supersession_chain
            .ok_or_else(|| query_error("supersession summary present"))?;
        assert_eq!(summary.chain_length, 2, "from {start}");
        assert_eq!(summary.oldest_id, "d:w");
        assert_eq!(summary.forks, vec![expected.clone()]);
        assert_eq!(view.elided.superseded_decision_count, 1);
    }
    Ok(())
}

#[test]
fn compact_view_of_a_decision_that_superseded_two_lists_both() -> Result<()> {
    let graph = graph_from_events([
        proposed_event(1, "d:y", "agent:scribe"),
        proposed_event(2, "d:z", "agent:scribe"),
        proposed_event(3, "d:x", "agent:scribe"),
        superseded_event(4, "d:y", "d:x"),
        superseded_event(5, "d:z", "d:x"),
    ])?;
    let expected = fork("d:x", SupersessionSide::Older, &["d:y", "d:z"]);

    let line = walk_supersession(&graph, "d:x")?.data;
    assert_eq!(line.chain.decision_ids, vec!["d:x"]);
    assert_eq!(line.forks, vec![expected.clone()]);
    let answer = get_supersession_chain(&graph, "d:x")?;
    assert_eq!(answer.data.chain, line.chain);
    assert_eq!(
        answer.data.forks,
        vec![named_fork("d:x", SupersessionSide::Older, &["d:y", "d:z"])]
    );
    assert_eq!(answer.result_count, 3, "the line and the two it names");

    let view = get_compact_view(&graph, "d:x")?
        .data
        .ok_or_else(|| query_error("view found"))?;
    assert_eq!(view.decision.id, "d:x");
    assert_ne!(view.decision.status, DecisionStatus::Superseded);
    let summary = view
        .supersession_chain
        .ok_or_else(|| query_error("a decision that superseded two has a supersession summary"))?;
    assert_eq!(summary.chain_length, 1);
    assert_eq!(summary.oldest_id, "d:x");
    assert_eq!(summary.forks, vec![expected]);
    assert_eq!(
        view.elided.superseded_decision_count, 2,
        "both decisions it superseded are counted as elided"
    );
    Ok(())
}

/// hivemind-n217f: a decision that replaced several records is where `chain` ends for a question
/// that leads to it, and it answers with the records by title instead of failing.
#[test]
fn chain_of_a_decision_that_replaced_several_names_each_by_title() -> Result<()> {
    // d:merged replaced d:b and d:c; d:a replaced d:b, so d:merged is also the newer end of d:a.
    let graph = graph_from_events([
        titled_proposed_event(1, "d:a", "Draft plan", "agent:scribe"),
        titled_proposed_event(2, "d:b", "Plan v2", "agent:scribe"),
        titled_proposed_event(3, "d:c", "Plan for the demo", "agent:scribe"),
        titled_proposed_event(4, "d:merged", "One plan", "agent:scribe"),
        superseded_event(5, "d:a", "d:b"),
        superseded_event(6, "d:b", "d:merged"),
        superseded_event(7, "d:c", "d:merged"),
    ])?;

    let answer = get_supersession_chain(&graph, "d:merged")?;
    assert_eq!(answer.data.chain.decision_ids, vec!["d:merged"]);
    assert_eq!(answer.data.chain.input_index, 0);
    assert_eq!(
        answer.data.forks,
        vec![NamedSupersessionFork {
            at: "d:merged".to_owned(),
            side: SupersessionSide::Older,
            candidates: vec![
                ForkCandidate {
                    decision_id: "d:b".to_owned(),
                    title: "Plan v2".to_owned(),
                },
                ForkCandidate {
                    decision_id: "d:c".to_owned(),
                    title: "Plan for the demo".to_owned(),
                },
            ],
        }]
    );
    assert_eq!(
        answer.data.forks[0].note(),
        "d:merged supersedes 2 decisions"
    );
    let json = serde_json::to_value(&answer.data).map_err(|e| query_error(e.to_string()))?;
    assert_eq!(json["forks"][0]["side"], "older");
    assert_eq!(
        json["forks"][0]["candidates"][1]["title"],
        "Plan for the demo"
    );
    assert_eq!(json["decision_ids"], json!(["d:merged"]));

    // From a record on one branch the line runs on to the merge: it follows the single
    // replacement on each step, and does not turn back into the merge's other branch.
    let from_a = get_supersession_chain(&graph, "d:a")?;
    assert_eq!(
        from_a.data.chain.decision_ids,
        vec!["d:a", "d:b", "d:merged"]
    );
    assert_eq!(from_a.data.chain.input_index, 0);
    assert!(from_a.data.forks.is_empty());
    Ok(())
}

#[test]
fn a_pair_superseded_twice_is_one_step_not_a_branch() -> Result<()> {
    let graph = graph_from_events([
        proposed_event(1, "d:old", "agent:scribe"),
        proposed_event(2, "d:new", "agent:scribe"),
        superseded_event(3, "d:old", "d:new"),
        // The same pair again, as a client retries after a timeout.
        superseded_event(4, "d:old", "d:new"),
    ])?;
    // The graph holds the pair once, whichever event wrote it first, as Postgres does.
    let rows = graph.query(
        "MATCH (other:`Decision`)-[:`SUPERSEDES`]->(d:`Decision` {id: $id}) RETURN other.id AS id ORDER BY other.id;",
        &GraphParams::from([("id".to_owned(), GraphValue::String("d:old".to_owned()))]),
    )?;
    assert_eq!(
        rows.len(),
        1,
        "one neighbour row for the pair, not one per event"
    );

    let chain = get_supersession_chain(&graph, "d:old")?.data;
    assert_eq!(chain.chain.decision_ids, vec!["d:old", "d:new"]);
    assert_eq!(chain.chain.input_index, 0);
    assert!(chain.forks.is_empty());
    assert!(walk_supersession(&graph, "d:old")?.data.forks.is_empty());
    let json = serde_json::to_value(&chain).map_err(|e| query_error(e.to_string()))?;
    assert_eq!(
        json,
        json!({"decision_ids": ["d:old", "d:new"], "input_index": 0}),
        "a straight line answers as the chain alone"
    );

    let view = get_compact_view(&graph, "d:old")?
        .data
        .ok_or_else(|| query_error("view found"))?;
    assert_eq!(view.decision.id, "d:new");
    let summary = view
        .supersession_chain
        .ok_or_else(|| query_error("supersession summary present"))?;
    assert_eq!(summary.chain_length, 2);
    assert!(summary.forks.is_empty());
    assert_eq!(view.elided.superseded_decision_count, 1);
    let json = serde_json::to_value(&summary).map_err(|e| query_error(e.to_string()))?;
    assert!(
        json.get("forks").is_none(),
        "a straight line serializes as before"
    );
    Ok(())
}

#[test]
fn compact_view_contested_includes_both_actor_lists() -> Result<()> {
    let graph = graph_from_events([
        test_event(
            1,
            EventType::DecisionProposed,
            "actor:proposer",
            json!({
                "decision_id": "d:contested",
                "title": "Contested call",
                "rationale": "Some rationale",
                "topic_keys": ["policy"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::DecisionAccepted,
            "actor:approver",
            json!({ "decision_id": "d:contested" }),
            "2026-01-01T01:00:00Z",
        ),
        test_event(
            3,
            EventType::DecisionRejected,
            "actor:objector",
            json!({ "decision_id": "d:contested" }),
            "2026-01-01T02:00:00Z",
        ),
    ])?;

    let view = get_compact_view(&graph, "d:contested")?
        .data
        .ok_or_else(|| query_error("contested view found"))?;

    assert_eq!(view.decision.status, DecisionStatus::Contested);
    let contest = view
        .contest
        .ok_or_else(|| query_error("contest present for contested decision"))?;
    assert!(contest.accepted_by.contains(&"actor:approver".to_owned()));
    assert!(contest.rejected_by.contains(&"actor:objector".to_owned()));
    Ok(())
}

#[test]
fn compact_view_refuted_hypothesis_exposes_refuting_evidence() -> Result<()> {
    let graph = graph_from_events([
        test_event(
            1,
            EventType::HypothesisRecorded,
            "actor:analyst",
            json!({
                "hypothesis_id": "hyp:assumption",
                "statement": "System is safe under load"
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": "ev:incident",
                "content": "Incident report: data loss under load",
                "source": "test"
            }),
            "2026-01-01T00:01:00Z",
        ),
        test_event(
            3,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "d:with-hyp",
                "title": "Deploy at scale",
                "rationale": "Assuming the system is safe",
                "topic_keys": ["infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": ["hyp:assumption"],
                "evidence_ids": []
            }),
            "2026-01-01T00:02:00Z",
        ),
        test_event(
            4,
            EventType::RelationAdded,
            "actor:analyst",
            json!({
                "relation": EventRelationKind::Refutes,
                "from_id": "ev:incident",
                "to_id": "hyp:assumption"
            }),
            "2026-01-01T00:03:00Z",
        ),
    ])?;

    let view = get_compact_view(&graph, "d:with-hyp")?
        .data
        .ok_or_else(|| query_error("refuted-hyp view found"))?;

    assert_eq!(view.hypotheses.len(), 1);
    let hyp = &view.hypotheses[0];
    assert_eq!(hyp.id, "hyp:assumption");
    assert_eq!(hyp.status, HypothesisStatus::Refuted);
    assert_eq!(hyp.statement, "System is safe under load");
    let refuting = hyp
        .refuting_evidence_ids
        .as_ref()
        .ok_or_else(|| query_error("refuting_evidence_ids present"))?;
    assert!(refuting.contains(&"ev:incident".to_owned()));
    assert!(hyp.supporting_evidence_ids.is_none());
    Ok(())
}

#[test]
fn compact_view_supported_hypothesis_exposes_supporting_evidence_ids() -> Result<()> {
    let graph = graph_from_events([
        test_event(
            1,
            EventType::HypothesisRecorded,
            "actor:analyst",
            json!({
                "hypothesis_id": "hyp:valid",
                "statement": "Cache hit rate is acceptable"
            }),
            "2026-01-01T00:00:00Z",
        ),
        test_event(
            2,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": "ev:metrics",
                "content": "p95 cache hit = 99%",
                "source": "test"
            }),
            "2026-01-01T00:01:00Z",
        ),
        test_event(
            3,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "d:cache",
                "title": "Use cache",
                "rationale": "Cache is valid",
                "topic_keys": ["perf"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": ["hyp:valid"],
                "evidence_ids": []
            }),
            "2026-01-01T00:02:00Z",
        ),
        test_event(
            4,
            EventType::RelationAdded,
            "actor:analyst",
            json!({
                "relation": EventRelationKind::Supports,
                "from_id": "ev:metrics",
                "to_id": "hyp:valid"
            }),
            "2026-01-01T00:03:00Z",
        ),
    ])?;

    let view = get_compact_view(&graph, "d:cache")?
        .data
        .ok_or_else(|| query_error("supported-hyp view found"))?;

    let hyp = &view.hypotheses[0];
    assert_eq!(hyp.status, HypothesisStatus::Supported);
    assert_eq!(hyp.statement, "Cache hit rate is acceptable");
    assert!(hyp.refuting_evidence_ids.is_none());
    let supporting = hyp
        .supporting_evidence_ids
        .as_ref()
        .ok_or_else(|| query_error("supporting_evidence_ids present"))?;
    assert!(supporting.contains(&"ev:metrics".to_owned()));
    Ok(())
}

// ---------------------------------------------------------------------------
// OutcomeGraph — minimal test double for outcome.rs
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OutcomeGraph {
    nodes: BTreeSet<(NodeKind, String)>,
    edges: BTreeSet<(RelationKind, String, String)>,
    node_origins: BTreeMap<String, i64>,
    edge_origins: BTreeMap<(String, String, String), i64>,
    mutation_calls: Cell<usize>,
}

impl OutcomeGraph {
    fn add_decision(mut self, id: &str, event_origin: i64) -> Self {
        self.nodes.insert((NodeKind::Decision, id.to_owned()));
        self.node_origins.insert(id.to_owned(), event_origin);
        self
    }
    fn add_edge(mut self, kind: RelationKind, from: &str, to: &str) -> Self {
        self.edges.insert((kind, from.to_owned(), to.to_owned()));
        self
    }
    fn add_edge_with_origin(
        mut self,
        kind: RelationKind,
        from: &str,
        to: &str,
        origin: i64,
    ) -> Self {
        self.edges.insert((kind, from.to_owned(), to.to_owned()));
        self.edge_origins.insert(
            (kind.table_name().to_owned(), from.to_owned(), to.to_owned()),
            origin,
        );
        self
    }
}

impl GraphView for OutcomeGraph {
    fn upsert_node(&self, _: NodeKind, _: &str, _: &GraphProperties) -> Result<()> {
        self.mutation_calls.set(self.mutation_calls.get() + 1);
        Ok(())
    }
    fn upsert_edge(&self, _: RelationKind, _: &str, _: &str, _: &GraphProperties) -> Result<()> {
        self.mutation_calls.set(self.mutation_calls.get() + 1);
        Ok(())
    }
    fn wipe(&self) -> Result<()> {
        Ok(())
    }

    fn query(&self, cypher: &str, params: &GraphParams) -> Result<Vec<GraphRow>> {
        let id = params
            .get("id")
            .and_then(|v| {
                if let GraphValue::String(s) = v {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .unwrap_or("");

        if cypher.contains(
            "RETURN d.id AS id, d.event_origin AS event_origin, d.project AS project LIMIT 1",
        ) {
            if self.nodes.contains(&(NodeKind::Decision, id.to_owned())) {
                let origin = self.node_origins.get(id).copied().unwrap_or(0);
                return Ok(vec![GraphRow::from([
                    ("id".to_owned(), GraphValue::String(id.to_owned())),
                    ("event_origin".to_owned(), GraphValue::Int(origin)),
                    (
                        "project".to_owned(),
                        GraphValue::String("personal:human:fixture".to_owned()),
                    ),
                ])]);
            }
            return Ok(vec![]);
        }

        if cypher.contains("SUPERSEDES") && cypher.contains("superseder_id") {
            let superseder = self
                .edges
                .iter()
                .find(|(k, _, to)| *k == RelationKind::Supersedes && to == id);
            if let Some((_, from, to)) = superseder {
                let edge_origin = self
                    .edge_origins
                    .get(&(
                        RelationKind::Supersedes.table_name().to_owned(),
                        from.clone(),
                        to.clone(),
                    ))
                    .copied();
                let mut row = GraphRow::from([(
                    "superseder_id".to_owned(),
                    GraphValue::String(from.clone()),
                )]);
                if let Some(eo) = edge_origin {
                    row.insert("edge_origin".to_owned(), GraphValue::Int(eo));
                }
                return Ok(vec![row]);
            }
            return Ok(vec![]);
        }

        if cypher.contains("REFUTES") {
            let mut ids = Vec::new();
            for (kind, from, to) in &self.edges {
                if *kind == RelationKind::PremisedOnDirect && from == id {
                    let is_refuted = self
                        .edges
                        .iter()
                        .any(|(k, _, t)| *k == RelationKind::Refutes && t == to);
                    if is_refuted {
                        ids.push(GraphRow::from([(
                            "hypothesis_id".to_owned(),
                            GraphValue::String(to.clone()),
                        )]));
                    }
                }
            }
            return Ok(ids);
        }

        if cypher.contains("accepted_count") && cypher.contains("rejected_count") {
            let accepted = self
                .edges
                .iter()
                .filter(|(k, from, _)| *k == RelationKind::AcceptedBy && from == id)
                .count() as i64;
            let rejected = self
                .edges
                .iter()
                .filter(|(k, from, _)| *k == RelationKind::RejectedBy && from == id)
                .count() as i64;
            return Ok(vec![GraphRow::from([
                ("accepted_count".to_owned(), GraphValue::Int(accepted)),
                ("rejected_count".to_owned(), GraphValue::Int(rejected)),
            ])]);
        }

        if cypher.contains("MATCH (d:`Decision`)")
            && cypher.contains("d.event_origin")
            && !cypher.contains("{id:")
        {
            let mut rows: Vec<GraphRow> = self
                .nodes
                .iter()
                .filter(|(k, _)| *k == NodeKind::Decision)
                .map(|(_, nid)| {
                    let origin = self.node_origins.get(nid).copied().unwrap_or(0);
                    GraphRow::from([
                        ("id".to_owned(), GraphValue::String(nid.clone())),
                        ("event_origin".to_owned(), GraphValue::Int(origin)),
                        (
                            "project".to_owned(),
                            GraphValue::String("personal:human:fixture".to_owned()),
                        ),
                    ])
                })
                .collect();
            rows.sort_by_key(|r| {
                if let Some(GraphValue::Int(o)) = r.get("event_origin") {
                    *o
                } else {
                    0
                }
            });
            return Ok(rows);
        }

        Ok(vec![])
    }
}

#[test]
fn clean_decision_holds_up() -> Result<()> {
    let graph = OutcomeGraph::default().add_decision("d:1", 10).add_edge(
        RelationKind::AcceptedBy,
        "d:1",
        "actor:alice",
    );

    let result = get_decision_outcome(&graph, "d:1")?;
    let outcome = result.data.unwrap();

    assert!(outcome.held_up);
    assert!(!outcome.superseded);
    assert!(!outcome.stale_premises);
    assert!(!outcome.contested);
    assert!(outcome.reasons.is_empty());
    Ok(())
}

#[test]
fn superseded_decision_does_not_hold_up() -> Result<()> {
    let graph = OutcomeGraph::default()
        .add_decision("d:old", 10)
        .add_decision("d:new", 50)
        .add_edge_with_origin(RelationKind::Supersedes, "d:new", "d:old", 55);

    let result = get_decision_outcome(&graph, "d:old")?;
    let outcome = result.data.unwrap();

    assert!(!outcome.held_up);
    assert!(outcome.superseded);
    assert_eq!(outcome.superseded_by.as_deref(), Some("d:new"));
    assert_eq!(outcome.supersession_gap_events, Some(45)); // 55 - 10
    assert!(!outcome.reasons.is_empty());
    assert!(matches!(
        outcome.reasons[0],
        OutcomeReason::SupersededBy { .. }
    ));
    Ok(())
}

#[test]
fn stale_premise_does_not_hold_up() -> Result<()> {
    let graph = OutcomeGraph::default()
        .add_decision("d:1", 10)
        .add_edge(RelationKind::PremisedOnDirect, "d:1", "hyp:1")
        .add_edge(RelationKind::Refutes, "ev:refutation", "hyp:1");

    let result = get_decision_outcome(&graph, "d:1")?;
    let outcome = result.data.unwrap();

    assert!(!outcome.held_up);
    assert!(outcome.stale_premises);
    assert_eq!(outcome.refuted_hypothesis_ids, vec!["hyp:1"]);
    assert!(outcome
        .reasons
        .iter()
        .any(|r| matches!(r, OutcomeReason::PremisedOnRefuted { .. })));
    Ok(())
}

#[test]
fn contested_decision_does_not_hold_up() -> Result<()> {
    let graph = OutcomeGraph::default()
        .add_decision("d:1", 10)
        .add_edge(RelationKind::AcceptedBy, "d:1", "actor:alice")
        .add_edge(RelationKind::RejectedBy, "d:1", "actor:bob");

    let result = get_decision_outcome(&graph, "d:1")?;
    let outcome = result.data.unwrap();

    assert!(!outcome.held_up);
    assert!(outcome.contested);
    assert!(outcome
        .reasons
        .iter()
        .any(|r| matches!(r, OutcomeReason::Contested)));
    Ok(())
}

#[test]
fn how_a_decision_was_structured_is_not_an_outcome_signal() -> Result<()> {
    // No options, no evidence, nothing declared about what it rests on: that is a question
    // about quality (the profile's), not about whether the decision held up.
    let graph = OutcomeGraph::default().add_decision("d:1", 10).add_edge(
        RelationKind::AcceptedBy,
        "d:1",
        "actor:alice",
    );

    let outcome = get_decision_outcome(&graph, "d:1")?.data.unwrap();

    assert!(outcome.held_up);
    assert!(outcome.reasons.is_empty());
    Ok(())
}

#[test]
fn missing_decision_returns_none() -> Result<()> {
    let graph = OutcomeGraph::default();
    let result = get_decision_outcome(&graph, "d:missing")?;
    assert!(result.data.is_none());
    Ok(())
}

#[test]
fn bulk_query_returns_all_decisions() -> Result<()> {
    let graph = OutcomeGraph::default()
        .add_decision("d:1", 10)
        .add_decision("d:2", 20);

    let req = DecisionQualityCandidatesRequest {
        limit: 10,
        ..Default::default()
    };
    let result = get_decision_quality_candidates(&graph, &req)?;

    assert_eq!(result.result_count, 2);
    assert!(!result.truncated);
    Ok(())
}

#[test]
fn bulk_query_only_with_signals_filters_clean_decisions() -> Result<()> {
    let graph = OutcomeGraph::default()
        .add_decision("d:clean", 10)
        .add_decision("d:bare", 15)
        .add_decision("d:contested", 20)
        .add_edge(RelationKind::AcceptedBy, "d:clean", "actor:alice")
        .add_edge(RelationKind::AcceptedBy, "d:contested", "actor:alice")
        .add_edge(RelationKind::RejectedBy, "d:contested", "actor:bob");

    let req = DecisionQualityCandidatesRequest {
        limit: 10,
        only_with_signals: true,
        ..Default::default()
    };
    let result = get_decision_quality_candidates(&graph, &req)?;

    // `d:bare` records no options and nothing it rests on, and still carries no signal.
    let ids: Vec<&str> = result.data.iter().map(|o| o.decision_id.as_str()).collect();
    assert_eq!(ids, ["d:contested"]);
    Ok(())
}

/// Seven decisions in ledger order; `d:3`, `d:4` and `d:7` are contested, the rest carry no signal.
fn sparse_signal_graph() -> OutcomeGraph {
    let mut graph = OutcomeGraph::default();
    for n in 1..=7 {
        graph = graph.add_decision(&format!("d:{n}"), n * 10);
    }
    for contested in ["d:3", "d:4", "d:7"] {
        graph = graph
            .add_edge(RelationKind::AcceptedBy, contested, "actor:alice")
            .add_edge(RelationKind::RejectedBy, contested, "actor:bob");
    }
    graph
}

/// Walks `only_with_signals` pages of `limit` decisions to the end the way the MCP tool does: each
/// truncated page must hand over a cursor, which moves on from where the page started. Returns the
/// decisions seen, in order, and the pages taken.
fn walk_signalled_candidates(
    graph: &OutcomeGraph,
    limit: usize,
) -> Result<(Vec<String>, Vec<usize>)> {
    let mut seen = Vec::new();
    let mut page_sizes = Vec::new();
    let mut skip = 0;
    let mut cursor = None;
    for _ in 0..=graph.node_origins.len() {
        let request = DecisionQualityCandidatesRequest {
            limit,
            cursor: cursor.take(),
            only_with_signals: true,
            ..Default::default()
        };
        let page = get_decision_quality_candidates(graph, &request)?;
        page_sizes.push(page.result_count);
        seen.extend(page.data.iter().map(|o| o.decision_id.clone()));
        if !page.truncated {
            return Ok((seen, page_sizes));
        }
        let next = outcome_next_cursor(skip, outcome_page_len(&request))
            .expect("a truncated page hands over a cursor");
        skip = next.parse().expect("the cursor is an offset");
        cursor = Some(next);
    }
    panic!("the walk never reached a page that was not truncated: {page_sizes:?}");
}

#[test]
fn bulk_query_only_with_signals_pages_through_sparse_signals_once_each() -> Result<()> {
    let graph = sparse_signal_graph();

    for limit in [1, 2, 3, 4] {
        let (seen, page_sizes) = walk_signalled_candidates(&graph, limit)?;
        assert_eq!(
            seen,
            ["d:3", "d:4", "d:7"],
            "limit {limit}: every decision with a signal, once, in ledger order"
        );
        // A window with no signal is an empty page that still goes on, not the end of the walk.
        if limit == 2 {
            assert_eq!(page_sizes, [0, 2, 0, 1], "limit {limit}");
        }
    }
    Ok(())
}

#[test]
fn bulk_query_only_with_signals_cursor_counts_decisions_examined() -> Result<()> {
    let graph = sparse_signal_graph();

    // The first window (d:1, d:2) holds no signal: the page is empty, truncated, and resumes at 2.
    let first = DecisionQualityCandidatesRequest {
        limit: 2,
        only_with_signals: true,
        ..Default::default()
    };
    let page = get_decision_quality_candidates(&graph, &first)?;
    assert_eq!(page.result_count, 0);
    assert!(page.truncated);
    assert_eq!(
        outcome_next_cursor(0, outcome_page_len(&first)).as_deref(),
        Some("2")
    );

    // The second window (d:3, d:4) returns two, and the cursor moves past the window, not past the
    // two it kept: resuming at 4 reads d:5 and d:6, not d:3 again.
    let second = DecisionQualityCandidatesRequest {
        cursor: Some("2".to_owned()),
        ..first
    };
    let page = get_decision_quality_candidates(&graph, &second)?;
    let ids: Vec<&str> = page.data.iter().map(|o| o.decision_id.as_str()).collect();
    assert_eq!(ids, ["d:3", "d:4"]);
    assert!(page.truncated);
    assert_eq!(
        outcome_next_cursor(2, outcome_page_len(&second)).as_deref(),
        Some("4")
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// get_decision_outcome / get_decision_quality_candidates against a REAL
// MemoryGraph (hivemind-kj0i). Every test above this point exercises
// derive_outcome's logic against OutcomeGraph, a hand-rolled fake — none of
// them would have caught that the CLI's default GraphView (MemoryGraph) and
// the shared-backend Postgres GraphView didn't support several of these
// Cypher query shapes at all (crash) or silently matched the wrong handler
// (silent-wrong). These rebuild a MemoryGraph from ledger events instead, so
// a dispatch-table gap in src/projector/memory.rs fails here directly.
// ---------------------------------------------------------------------------

fn outcome_signals_fixture() -> Result<MemoryGraph> {
    graph_from_events([
        test_event(
            1,
            EventType::HypothesisRecorded,
            "actor:analyst",
            json!({
                "hypothesis_id": "hypothesis:stale-direct",
                "statement": "Direct premise holds"
            }),
            "2026-01-01T00:00:01Z",
        ),
        test_event(
            2,
            EventType::HypothesisRecorded,
            "actor:analyst",
            json!({
                "hypothesis_id": "hypothesis:stale-option",
                "statement": "Option premise holds"
            }),
            "2026-01-01T00:00:02Z",
        ),
        test_event(
            3,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": "evidence:refute-direct",
                "content": "Direct premise was wrong",
                "source": "test"
            }),
            "2026-01-01T00:00:03Z",
        ),
        test_event(
            4,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": "evidence:refute-option",
                "content": "Option premise was wrong",
                "source": "test"
            }),
            "2026-01-01T00:00:04Z",
        ),
        test_event(
            5,
            EventType::EvidenceRecorded,
            "actor:analyst",
            json!({
                "evidence_id": "evidence:clean",
                "content": "Supports the clean decision",
                "source": "test"
            }),
            "2026-01-01T00:00:05Z",
        ),
        test_event(
            6,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:clean",
                "title": "Clean decision",
                "rationale": "Well-supported",
                "topic_keys": ["infra"],
                "option_ids": ["option:clean"],
                "chosen_option_id": "option:clean",
                "hypothesis_ids": [],
                "evidence_ids": ["evidence:clean"]
            }),
            "2026-01-01T00:00:06Z",
        ),
        test_event(
            7,
            EventType::DecisionAccepted,
            "actor:alice",
            json!({"decision_id": "decision:clean"}),
            "2026-01-01T00:00:07Z",
        ),
        test_event(
            8,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:old",
                "title": "Superseded decision",
                "rationale": "Later replaced",
                "topic_keys": ["infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:08Z",
        ),
        test_event(
            9,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:new",
                "title": "Superseding decision",
                "rationale": "Replaces decision:old",
                "topic_keys": ["infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:09Z",
        ),
        test_event(
            10,
            EventType::DecisionSuperseded,
            "actor:planner",
            json!({
                "old_decision_id": "decision:old",
                "new_decision_id": "decision:new"
            }),
            "2026-01-01T00:00:10Z",
        ),
        test_event(
            11,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:stale-direct",
                "title": "Directly premised on a refuted hypothesis",
                "rationale": "No chosen option — PREMISED_ON_DIRECT",
                "topic_keys": ["infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": ["hypothesis:stale-direct"],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:11Z",
        ),
        test_event(
            12,
            EventType::RelationAdded,
            "actor:analyst",
            json!({
                "relation": EventRelationKind::Refutes,
                "from_id": "evidence:refute-direct",
                "to_id": "hypothesis:stale-direct"
            }),
            "2026-01-01T00:00:12Z",
        ),
        test_event(
            13,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:stale-option",
                "title": "Premised via a chosen option on a refuted hypothesis",
                "rationale": "Chosen option — PREMISED_ON",
                "topic_keys": ["infra"],
                "option_ids": ["option:stale"],
                "chosen_option_id": "option:stale",
                "hypothesis_ids": ["hypothesis:stale-option"],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:13Z",
        ),
        test_event(
            14,
            EventType::RelationAdded,
            "actor:analyst",
            json!({
                "relation": EventRelationKind::Refutes,
                "from_id": "evidence:refute-option",
                "to_id": "hypothesis:stale-option"
            }),
            "2026-01-01T00:00:14Z",
        ),
        test_event(
            15,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:contested",
                "title": "Contested decision",
                "rationale": "Alice and bob disagree",
                "topic_keys": ["infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:15Z",
        ),
        test_event(
            16,
            EventType::DecisionAccepted,
            "actor:alice",
            json!({"decision_id": "decision:contested"}),
            "2026-01-01T00:00:16Z",
        ),
        test_event(
            17,
            EventType::DecisionRejected,
            "actor:bob",
            json!({"decision_id": "decision:contested"}),
            "2026-01-01T00:00:17Z",
        ),
        test_event(
            18,
            EventType::DecisionProposed,
            "actor:planner",
            json!({
                "decision_id": "decision:thin",
                "title": "Thin decision",
                "rationale": "No options or evidence attached",
                "topic_keys": ["infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:18Z",
        ),
    ])
}

#[test]
fn memory_graph_clean_decision_holds_up() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let outcome = get_decision_outcome(&graph, "decision:clean")?
        .data
        .expect("decision:clean exists");
    assert!(outcome.held_up);
    assert!(outcome.reasons.is_empty());
    Ok(())
}

#[test]
fn memory_graph_superseded_decision_does_not_hold_up() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let outcome = get_decision_outcome(&graph, "decision:old")?
        .data
        .expect("decision:old exists");
    assert!(!outcome.held_up);
    assert!(outcome.superseded);
    assert_eq!(outcome.superseded_by.as_deref(), Some("decision:new"));
    assert_eq!(outcome.supersession_gap_events, Some(2)); // event_origin 10 - 8
    Ok(())
}

#[test]
fn memory_graph_stale_premise_direct_does_not_hold_up() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let outcome = get_decision_outcome(&graph, "decision:stale-direct")?
        .data
        .expect("decision:stale-direct exists");
    assert!(!outcome.held_up);
    assert!(outcome.stale_premises);
    assert_eq!(
        outcome.refuted_hypothesis_ids,
        vec!["hypothesis:stale-direct".to_owned()]
    );
    Ok(())
}

#[test]
fn memory_graph_stale_premise_via_chosen_option_does_not_hold_up() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let outcome = get_decision_outcome(&graph, "decision:stale-option")?
        .data
        .expect("decision:stale-option exists");
    assert!(!outcome.held_up);
    assert!(outcome.stale_premises);
    assert_eq!(
        outcome.refuted_hypothesis_ids,
        vec!["hypothesis:stale-option".to_owned()]
    );
    Ok(())
}

#[test]
fn memory_graph_contested_decision_does_not_hold_up() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let outcome = get_decision_outcome(&graph, "decision:contested")?
        .data
        .expect("decision:contested exists");
    assert!(!outcome.held_up);
    assert!(outcome.contested);
    assert!(outcome
        .reasons
        .iter()
        .any(|r| matches!(r, OutcomeReason::Contested)));
    Ok(())
}

#[test]
fn memory_graph_a_bare_decision_holds_up_with_no_reasons() -> Result<()> {
    // decision:thin has no options and nothing it rests on; that is not an outcome signal.
    let graph = outcome_signals_fixture()?;
    let outcome = get_decision_outcome(&graph, "decision:thin")?
        .data
        .expect("decision:thin exists");
    assert!(outcome.held_up);
    assert!(outcome.reasons.is_empty());
    Ok(())
}

#[test]
fn memory_graph_missing_decision_returns_none() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    assert!(get_decision_outcome(&graph, "decision:does-not-exist")?
        .data
        .is_none());
    Ok(())
}

#[test]
fn memory_graph_quality_candidates_bulk_and_since_filter() -> Result<()> {
    let graph = outcome_signals_fixture()?;

    // No filter: every proposed decision comes back.
    let all = get_decision_quality_candidates(
        &graph,
        &DecisionQualityCandidatesRequest {
            limit: 100,
            ..Default::default()
        },
    )?;
    assert_eq!(all.result_count, 7);
    assert!(!all.truncated);

    // since_event_origin floors by the decision node's own event_origin
    // (decision:thin was proposed by event 18; decision:contested's decision
    // node is event 15 — both are >= 15, everything proposed earlier is not).
    let since = get_decision_quality_candidates(
        &graph,
        &DecisionQualityCandidatesRequest {
            since_event_origin: Some(15),
            limit: 100,
            ..Default::default()
        },
    )?;
    let ids: BTreeSet<_> = since.data.iter().map(|o| o.decision_id.clone()).collect();
    assert_eq!(
        ids,
        BTreeSet::from(["decision:contested".to_owned(), "decision:thin".to_owned(),])
    );

    // only_with_signals excludes decision:clean and decision:thin (no reasons) from the full set.
    let signals_only = get_decision_quality_candidates(
        &graph,
        &DecisionQualityCandidatesRequest {
            only_with_signals: true,
            limit: 100,
            ..Default::default()
        },
    )?;
    let flagged: BTreeSet<_> = signals_only
        .data
        .iter()
        .map(|o| o.decision_id.as_str())
        .collect();
    assert_eq!(
        flagged,
        BTreeSet::from([
            "decision:contested",
            "decision:old",
            "decision:stale-direct",
            "decision:stale-option",
        ])
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// get_decision_context_candidates / get_failure_attribution against a REAL MemoryGraph
// (hivemind-bbnw.1). The outcome.rs bulk shape already has real-MemoryGraph coverage above
// (hivemind-kj0i), but nothing exercised context.rs's bulk shape or the MCP-facing
// analyze_failure_modes entry point against a real MemoryGraph — a dispatch-table gap in
// either (memory.rs or postgres.rs) would have gone undetected by the hand-rolled
// ContextGraph/OutcomeGraph fixtures below.
// ---------------------------------------------------------------------------

#[test]
fn memory_graph_context_candidates_bulk_and_since_filter() -> Result<()> {
    let graph = outcome_signals_fixture()?;

    let all = get_decision_context_candidates(
        &graph,
        &DecisionContextRequest {
            limit: 100,
            ..Default::default()
        },
    )?;
    assert_eq!(all.result_count, 7);
    assert!(!all.truncated);
    assert!(all.data.iter().any(|c| c.decision_id == "decision:clean"));

    let since = get_decision_context_candidates(
        &graph,
        &DecisionContextRequest {
            since_event_origin: Some(15),
            limit: 100,
            ..Default::default()
        },
    )?;
    let ids: BTreeSet<_> = since.data.iter().map(|c| c.decision_id.clone()).collect();
    assert_eq!(
        ids,
        BTreeSet::from(["decision:contested".to_owned(), "decision:thin".to_owned()])
    );

    Ok(())
}

#[test]
fn memory_graph_failure_attribution_real_graph() -> Result<()> {
    let graph = outcome_signals_fixture()?;

    let report = get_failure_attribution(&graph, &FailureAttributionRequest::default())?.data;
    assert_eq!(report.corpus_stats.total_decisions, 7);
    // decision:old, decision:stale-direct, decision:stale-option, decision:contested.
    assert_eq!(report.corpus_stats.failed_decisions, 4);
    assert!(!report.by_source.is_empty());

    Ok(())
}

/// The four decisions of `outcome_signals_fixture` that did not hold up.
const OUTCOME_FIXTURE_FAILED: [&str; 4] = [
    "decision:contested",
    "decision:old",
    "decision:stale-direct",
    "decision:stale-option",
];

/// Sorts every decision into a condition by its id alone, so the analysis is shown to group by
/// whatever the caller says and to know nothing about why.
fn failed_or_not(decision_id: &str) -> Result<Vec<DecisionCondition>> {
    let label = if OUTCOME_FIXTURE_FAILED.contains(&decision_id) {
        "listed"
    } else {
        "unlisted"
    };
    Ok(vec![DecisionCondition {
        dimension: "shape".to_owned(),
        label: label.to_owned(),
    }])
}

#[test]
fn memory_graph_failure_attribution_has_no_conditions_unless_supplied() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let report = get_failure_attribution(&graph, &FailureAttributionRequest::default())?.data;
    assert!(report.by_condition.is_empty());
    Ok(())
}

#[test]
fn memory_graph_failure_attribution_groups_by_the_conditions_it_is_given() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let request = FailureAttributionRequest::default();
    let plain = get_failure_attribution(&graph, &request)?.data;
    let grouped = get_failure_attribution_with(&graph, &request, failed_or_not)?.data;

    // Sorted by dimension then label; every decision is in exactly one group.
    let groups: Vec<(&str, &str, usize, usize)> = grouped
        .by_condition
        .iter()
        .map(|g| {
            (
                g.dimension.as_str(),
                g.group_label.as_str(),
                g.total,
                g.failed,
            )
        })
        .collect();
    assert_eq!(
        groups,
        [("shape", "listed", 4, 4), ("shape", "unlisted", 3, 0)]
    );
    let listed = &grouped.by_condition[0];
    assert!((listed.failure_rate - 1.0).abs() < f64::EPSILON);
    assert!((listed.effect_vs_baseline - (1.0 - 4.0 / 7.0)).abs() < 1e-9);

    // A condition sorts decisions into groups; it never changes who failed or any other breakdown.
    assert_eq!(grouped.corpus_stats, plain.corpus_stats);
    assert_eq!(grouped.by_authorship, plain.by_authorship);
    assert_eq!(grouped.by_review, plain.by_review);
    assert_eq!(grouped.by_delegation, plain.by_delegation);
    assert_eq!(grouped.by_source, plain.by_source);
    assert_eq!(grouped.by_context_richness, plain.by_context_richness);

    // Its groups take part in the findings like every other group.
    assert!(grouped
        .findings
        .iter()
        .any(|f| f.dimension == "shape" && f.group_label == "listed" && f.sample_size == 4));
    Ok(())
}

#[test]
fn memory_graph_failure_attribution_fails_when_a_condition_cannot_be_read() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let result = get_failure_attribution_with(
        &graph,
        &FailureAttributionRequest::default(),
        |decision_id| {
            if decision_id == "decision:old" {
                Err(query_error("condition lookup failed").into())
            } else {
                failed_or_not(decision_id)
            }
        },
    );
    // Not a report with that decision quietly missing from its groups.
    assert!(result.is_err());
    Ok(())
}

#[test]
fn failure_attribution_no_longer_counts_thin_structure() -> Result<()> {
    let graph = outcome_signals_fixture()?;
    let report = get_failure_attribution(&graph, &FailureAttributionRequest::default())?.data;
    let wire = serde_json::to_value(&report.corpus_stats.signal_breakdown)
        .expect("the breakdown serializes");
    let keys: BTreeSet<&str> = wire
        .as_object()
        .expect("the breakdown is an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "superseded_count",
            "stale_premises_count",
            "contested_count",
            "rejected_count"
        ])
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// scan_misfiled_decisions (hivemind-zdsh.14)
// ---------------------------------------------------------------------------

fn misfiled_topic_fixture() -> Result<MemoryGraph> {
    graph_from_events([
        test_event(
            1,
            EventType::DecisionProposed,
            "agent:gc:polecat:gc-h9n78",
            json!({
                "decision_id": "decision:misfiled-beadline",
                "title": "Beadline decision filed in the wrong ledger",
                "rationale": "Test fixture",
                "topic_keys": ["beadline", "infra"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:01Z",
        ),
        test_event(
            2,
            EventType::DecisionProposed,
            "agent:gc:polecat:gc-h9n78",
            json!({
                "decision_id": "decision:misfiled-gc",
                "title": "GC decision filed in the wrong ledger",
                "rationale": "Test fixture",
                "topic_keys": ["gc"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:02Z",
        ),
        test_event(
            3,
            EventType::DecisionProposed,
            "agent:gc:polecat:gc-h9n78",
            json!({
                "decision_id": "decision:misfiled-multi",
                "title": "Decision naming two foreign ledgers",
                "rationale": "Test fixture",
                "topic_keys": ["gc", "beadline"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:03Z",
        ),
        test_event(
            4,
            EventType::DecisionProposed,
            "human:alex",
            json!({
                "decision_id": "decision:properly-filed",
                "title": "Decision that actually belongs here",
                "rationale": "Test fixture",
                "topic_keys": ["loomtracer-ui-work"],
                "option_ids": [],
                "chosen_option_id": null,
                "hypothesis_ids": [],
                "evidence_ids": []
            }),
            "2026-01-01T00:00:04Z",
        ),
    ])
}

#[test]
fn memory_graph_scan_misfiled_decisions_flags_foreign_topics() -> Result<()> {
    let graph = misfiled_topic_fixture()?;

    // Deliberately un-normalized casing — the scan normalizes its own input
    // the same way capture normalizes topic keys, so this must still match.
    let scan = scan_misfiled_decisions(
        &graph,
        &MisfiledScanRequest {
            foreign_topic_keys: vec!["Beadline".to_owned(), "GC".to_owned()],
            project: None,
            move_to: None,
            limit: 100,
            cursor: None,
        },
    )?;

    assert_eq!(scan.result_count, 3);
    assert!(!scan.truncated);

    let ids: BTreeSet<_> = scan.data.iter().map(|c| c.decision_id.clone()).collect();
    assert_eq!(
        ids,
        BTreeSet::from([
            "decision:misfiled-beadline".to_owned(),
            "decision:misfiled-gc".to_owned(),
            "decision:misfiled-multi".to_owned(),
        ])
    );
    assert!(!ids.contains("decision:properly-filed"));

    let multi = scan
        .data
        .iter()
        .find(|c| c.decision_id == "decision:misfiled-multi")
        .expect("decision:misfiled-multi flagged");
    let matched: BTreeSet<_> = multi.matched_topic_keys.iter().cloned().collect();
    assert_eq!(
        matched,
        BTreeSet::from(["gc".to_owned(), "beadline".to_owned()])
    );
    assert_eq!(
        multi.actor_ids,
        vec!["agent:gc:polecat:gc-h9n78".to_owned()]
    );

    Ok(())
}

#[test]
fn memory_graph_scan_misfiled_decisions_requires_foreign_topic_keys() {
    let graph = misfiled_topic_fixture().expect("fixture builds");

    let error = scan_misfiled_decisions(
        &graph,
        &MisfiledScanRequest {
            foreign_topic_keys: Vec::new(),
            project: None,
            move_to: None,
            limit: 100,
            cursor: None,
        },
    )
    .expect_err("empty foreign_topic_keys must be rejected");
    assert!(error.to_string().contains("foreign_topic_keys"));
}

#[test]
fn memory_graph_scan_misfiled_decisions_paginates() -> Result<()> {
    let graph = misfiled_topic_fixture()?;

    let first_page = scan_misfiled_decisions(
        &graph,
        &MisfiledScanRequest {
            foreign_topic_keys: vec!["beadline".to_owned(), "gc".to_owned()],
            project: None,
            move_to: None,
            limit: 2,
            cursor: None,
        },
    )?;
    assert_eq!(first_page.result_count, 2);
    assert!(first_page.truncated);

    let cursor = misfiled_next_cursor(0, first_page.result_count).expect("cursor present");
    let second_page = scan_misfiled_decisions(
        &graph,
        &MisfiledScanRequest {
            foreign_topic_keys: vec!["beadline".to_owned(), "gc".to_owned()],
            project: None,
            move_to: None,
            limit: 2,
            cursor: Some(cursor),
        },
    )?;
    assert_eq!(second_page.result_count, 1);
    assert!(!second_page.truncated);

    let mut all_ids: Vec<String> = first_page
        .data
        .iter()
        .chain(second_page.data.iter())
        .map(|c| c.decision_id.clone())
        .collect();
    all_ids.sort();
    assert_eq!(
        all_ids,
        vec![
            "decision:misfiled-beadline".to_owned(),
            "decision:misfiled-gc".to_owned(),
            "decision:misfiled-multi".to_owned(),
        ]
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Whole-ledger scans that take more than one page of decisions (hivemind-11adr)
//
// `analyze_failure_modes` and `scan_misfiled_decisions` read the whole ledger. Each used to take
// one bulk read capped at `MAX_QUERY_RESULTS`: the attribution report analysed the first 1,000
// decisions by offset, the misfiled scan the first 1,000 by id, and neither said it had stopped.
// These run the scans with a page of three, so a ledger of a few decisions takes several pages
// the way one of 1,500 takes two.
// ---------------------------------------------------------------------------

/// The page size the scans below read at.
const SMALL_PAGE: usize = 3;

/// `count` decisions proposed one event each, in the order of their ids (`decision:numbered-00`,
/// `decision:numbered-01`, ...), each filed under the topic keys `topic_keys_of` gives its index.
fn numbered_proposals(
    count: usize,
    topic_keys_of: impl Fn(usize) -> Vec<&'static str>,
) -> Vec<Event> {
    (0..count)
        .map(|index| {
            test_event(
                index as u128 + 1,
                EventType::DecisionProposed,
                "agent:gc:polecat:gc-h9n78",
                json!({
                    "decision_id": format!("decision:numbered-{index:02}"),
                    "title": format!("Numbered decision {index}"),
                    "rationale": "Test fixture",
                    "topic_keys": topic_keys_of(index),
                    "option_ids": [],
                    "chosen_option_id": null,
                    "hypothesis_ids": [],
                    "evidence_ids": []
                }),
                "2026-01-01T00:00:01Z",
            )
        })
        .collect()
}

#[test]
fn memory_graph_failure_attribution_analyses_every_decision_when_the_corpus_takes_several_pages(
) -> Result<()> {
    let count = SMALL_PAGE * 2 + 2;
    let mut events = numbered_proposals(count, |_| vec!["infra"]);
    // The newest decision is the only one that did not hold up: it is past the first page of
    // both bulk reads, so a report that stopped at the first page would count no failure.
    events.push(test_event(
        count as u128 + 1,
        EventType::DecisionRejected,
        "actor:alice",
        json!({"decision_id": format!("decision:numbered-{:02}", count - 1)}),
        "2026-01-01T00:00:02Z",
    ));
    let graph = graph_from_events(events)?;
    let request = FailureAttributionRequest::default();

    let asked = Cell::new(0_usize);
    let paged = attribute_in_pages(
        &graph,
        &request,
        |_| {
            asked.set(asked.get() + 1);
            Ok(Vec::new())
        },
        SMALL_PAGE,
    )?;

    assert_eq!(paged.data.corpus_stats.total_decisions, count);
    assert_eq!(paged.result_count, count);
    assert!(!paged.truncated);
    assert_eq!(paged.data.corpus_stats.failed_decisions, 1);
    assert_eq!(paged.data.corpus_stats.signal_breakdown.rejected_count, 1);
    // Every decision was asked for its conditions, not the first page of them.
    assert_eq!(asked.get(), count);
    // The page size changes how the corpus is read and nothing in the answer.
    let whole = get_failure_attribution(&graph, &request)?;
    assert_eq!(paged.data.corpus_stats, whole.data.corpus_stats);
    assert_eq!(paged.data.by_source, whole.data.by_source);
    assert_eq!(paged.data.by_authorship, whole.data.by_authorship);
    Ok(())
}

#[test]
fn memory_graph_scan_misfiled_decisions_flags_a_decision_whose_id_sorts_past_the_first_page(
) -> Result<()> {
    let count = SMALL_PAGE * 2 + 2;
    let mut events = numbered_proposals(count, |_| vec!["loomtracer"]);
    // The only foreign-topic decision sorts after every `decision:numbered-*` id.
    events.push(test_event(
        count as u128 + 1,
        EventType::DecisionProposed,
        "agent:gc:polecat:gc-h9n78",
        json!({
            "decision_id": "decision:zzz-foreign",
            "title": "Beadline decision filed in the wrong ledger",
            "rationale": "Test fixture",
            "topic_keys": ["beadline"],
            "option_ids": [],
            "chosen_option_id": null,
            "hypothesis_ids": [],
            "evidence_ids": []
        }),
        "2026-01-01T00:00:02Z",
    ));
    let graph = graph_from_events(events)?;

    let scan = scan_in_pages(
        &graph,
        &MisfiledScanRequest {
            foreign_topic_keys: vec!["beadline".to_owned()],
            ..MisfiledScanRequest::default()
        },
        SMALL_PAGE,
    )?;

    let ids: Vec<_> = scan.data.iter().map(|c| c.decision_id.as_str()).collect();
    assert_eq!(ids, ["decision:zzz-foreign"]);
    assert!(!scan.truncated);
    Ok(())
}

#[test]
fn memory_graph_scan_misfiled_decisions_cursor_reaches_every_match_past_the_first_page(
) -> Result<()> {
    let count = SMALL_PAGE * 2 + 2;
    // Every decision is foreign, so one foreign key alone matches more than a page of them;
    // every third also carries a second foreign key, so it is found by two searches and must
    // still be one row.
    let graph = graph_from_events(numbered_proposals(count, |index| {
        if index % 3 == 0 {
            vec!["beadline", "gc"]
        } else {
            vec!["beadline"]
        }
    }))?;
    let request = |cursor: Option<String>| MisfiledScanRequest {
        foreign_topic_keys: vec!["beadline".to_owned(), "gc".to_owned()],
        limit: 5,
        cursor,
        ..MisfiledScanRequest::default()
    };

    let first = scan_in_pages(&graph, &request(None), SMALL_PAGE)?;
    assert_eq!(first.result_count, 5);
    assert!(
        first.truncated,
        "more matches than the scan's own page holds"
    );

    let cursor = misfiled_next_cursor(0, first.result_count).expect("a cursor to continue from");
    let second = scan_in_pages(&graph, &request(Some(cursor)), SMALL_PAGE)?;
    assert_eq!(second.result_count, count - 5);
    assert!(!second.truncated);

    let ids: Vec<_> = first
        .data
        .iter()
        .chain(second.data.iter())
        .map(|c| c.decision_id.clone())
        .collect();
    let distinct: BTreeSet<_> = ids.iter().collect();
    assert_eq!(ids.len(), count, "every decision is listed");
    assert_eq!(distinct.len(), count, "and none of them twice");
    Ok(())
}

// ---------------------------------------------------------------------------
// ContextGraph — minimal test double for context.rs
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ContextGraph {
    /// decision_id -> (source, source_ref, rationale, event_origin)
    decisions: BTreeMap<String, (String, Option<String>, String, i64)>,
    /// actor_id -> kind ("human" | "agent" | "unknown")
    actors: BTreeMap<String, String>,
    /// decision_id -> actor_id (at most one proposer per decision)
    proposed_by: BTreeMap<String, String>,
    /// decision_id -> [actor_id]
    accepted_by: BTreeMap<String, Vec<String>>,
    /// decision_id -> [actor_id]
    rejected_by: BTreeMap<String, Vec<String>>,
    evidence_count: BTreeMap<String, i64>,
    hypothesis_ids: BTreeMap<String, Vec<String>>,
    options_count: BTreeMap<String, i64>,
}

impl ContextGraph {
    fn add_decision(
        mut self,
        id: &str,
        source: &str,
        source_ref: Option<&str>,
        rationale: &str,
        event_origin: i64,
    ) -> Self {
        self.decisions.insert(
            id.to_owned(),
            (
                source.to_owned(),
                source_ref.map(str::to_owned),
                rationale.to_owned(),
                event_origin,
            ),
        );
        self
    }
    fn add_actor(mut self, id: &str, kind: &str) -> Self {
        self.actors.insert(id.to_owned(), kind.to_owned());
        self
    }
    fn set_proposer(mut self, decision_id: &str, actor_id: &str) -> Self {
        self.proposed_by
            .insert(decision_id.to_owned(), actor_id.to_owned());
        self
    }
    fn add_acceptor(mut self, decision_id: &str, actor_id: &str) -> Self {
        self.accepted_by
            .entry(decision_id.to_owned())
            .or_default()
            .push(actor_id.to_owned());
        self
    }
    fn add_rejector(mut self, decision_id: &str, actor_id: &str) -> Self {
        self.rejected_by
            .entry(decision_id.to_owned())
            .or_default()
            .push(actor_id.to_owned());
        self
    }
    fn set_evidence(mut self, decision_id: &str, count: i64) -> Self {
        self.evidence_count.insert(decision_id.to_owned(), count);
        self
    }
    fn add_hypothesis(mut self, decision_id: &str, hypothesis_id: &str) -> Self {
        self.hypothesis_ids
            .entry(decision_id.to_owned())
            .or_default()
            .push(hypothesis_id.to_owned());
        self
    }
    fn set_options(mut self, decision_id: &str, count: i64) -> Self {
        self.options_count.insert(decision_id.to_owned(), count);
        self
    }
}

impl GraphView for ContextGraph {
    fn upsert_node(&self, _: NodeKind, _: &str, _: &GraphProperties) -> Result<()> {
        Ok(())
    }
    fn upsert_edge(&self, _: RelationKind, _: &str, _: &str, _: &GraphProperties) -> Result<()> {
        Ok(())
    }
    fn wipe(&self) -> Result<()> {
        Ok(())
    }

    fn query(&self, cypher: &str, params: &GraphParams) -> Result<Vec<GraphRow>> {
        let id = params
            .get("id")
            .and_then(|v| {
                if let GraphValue::String(s) = v {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .unwrap_or("");
        let since = params.get("since").and_then(|v| {
            if let GraphValue::Int(n) = v {
                Some(*n)
            } else {
                None
            }
        });

        // Single decision base info: contains d.rationale and {id: param but no PROPOSED_BY/ACCEPTED_BY
        if cypher.contains("d.rationale") && cypher.contains("{id:") {
            if let Some((source, source_ref, rationale, _)) = self.decisions.get(id) {
                let mut row = GraphRow::from([
                    ("id".to_owned(), GraphValue::String(id.to_owned())),
                    ("source".to_owned(), GraphValue::String(source.clone())),
                    (
                        "rationale".to_owned(),
                        GraphValue::String(rationale.clone()),
                    ),
                ]);
                if let Some(sr) = source_ref {
                    row.insert("source_ref".to_owned(), GraphValue::String(sr.clone()));
                }
                return Ok(vec![row]);
            }
            return Ok(vec![]);
        }

        // Bulk decision list: contains d.rationale but no {id:
        if cypher.contains("d.rationale") && !cypher.contains("{id:") {
            let mut rows: Vec<GraphRow> = self
                .decisions
                .iter()
                .filter(|(_, (_, _, _, origin))| since.is_none_or(|s| *origin >= s))
                .map(|(did, (source, source_ref, rationale, origin))| {
                    let mut row = GraphRow::from([
                        ("id".to_owned(), GraphValue::String(did.clone())),
                        ("source".to_owned(), GraphValue::String(source.clone())),
                        (
                            "rationale".to_owned(),
                            GraphValue::String(rationale.clone()),
                        ),
                        ("event_origin".to_owned(), GraphValue::Int(*origin)),
                    ]);
                    if let Some(sr) = source_ref {
                        row.insert("source_ref".to_owned(), GraphValue::String(sr.clone()));
                    }
                    row
                })
                .collect();
            rows.sort_by_key(|r| {
                let o = if let Some(GraphValue::Int(o)) = r.get("event_origin") {
                    *o
                } else {
                    0
                };
                let d = if let Some(GraphValue::String(d)) = r.get("id") {
                    d.clone()
                } else {
                    String::new()
                };
                (o, d)
            });
            return Ok(rows);
        }

        // Proposer: PROPOSED_BY + actor_id + kind + LIMIT 1
        if cypher.contains("PROPOSED_BY") && cypher.contains("actor_id") {
            if let Some(actor_id) = self.proposed_by.get(id) {
                let kind = self.actors.get(actor_id).cloned().unwrap_or_default();
                return Ok(vec![GraphRow::from([
                    ("actor_id".to_owned(), GraphValue::String(actor_id.clone())),
                    ("kind".to_owned(), GraphValue::String(kind)),
                ])]);
            }
            return Ok(vec![]);
        }

        // Acceptors: ACCEPTED_BY + actor_id + kind
        if cypher.contains("ACCEPTED_BY") && cypher.contains("actor_id") {
            let mut rows = Vec::new();
            if let Some(acceptors) = self.accepted_by.get(id) {
                let mut sorted = acceptors.clone();
                sorted.sort();
                for actor_id in sorted {
                    let kind = self.actors.get(&actor_id).cloned().unwrap_or_default();
                    rows.push(GraphRow::from([
                        ("actor_id".to_owned(), GraphValue::String(actor_id)),
                        ("kind".to_owned(), GraphValue::String(kind)),
                    ]));
                }
            }
            return Ok(rows);
        }

        // Rejected count: REJECTED_BY + cnt
        if cypher.contains("REJECTED_BY") && cypher.contains("cnt") {
            let cnt = self.rejected_by.get(id).map_or(0, |v| v.len() as i64);
            return Ok(vec![GraphRow::from([(
                "cnt".to_owned(),
                GraphValue::Int(cnt),
            )])]);
        }

        // Evidence count: BASED_ON + cnt
        if cypher.contains("BASED_ON") && cypher.contains("cnt") {
            let cnt = self.evidence_count.get(id).copied().unwrap_or(0);
            return Ok(vec![GraphRow::from([(
                "cnt".to_owned(),
                GraphValue::Int(cnt),
            )])]);
        }

        // Hypothesis ids: hid column
        if cypher.contains("hid") {
            let rows: Vec<GraphRow> = self
                .hypothesis_ids
                .get(id)
                .into_iter()
                .flat_map(|ids| ids.iter())
                .map(|hid| GraphRow::from([("hid".to_owned(), GraphValue::String(hid.clone()))]))
                .collect();
            return Ok(rows);
        }

        // Options count: HAS_OPTION + cnt
        if cypher.contains("HAS_OPTION") && cypher.contains("cnt") {
            let cnt = self.options_count.get(id).copied().unwrap_or(0);
            return Ok(vec![GraphRow::from([(
                "cnt".to_owned(),
                GraphValue::Int(cnt),
            )])]);
        }

        Ok(vec![])
    }
}

#[test]
fn human_authored_decision_context() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision("d:1", "human", None, "We chose X because Y", 10)
        .add_actor("human:alice", "human")
        .set_proposer("d:1", "human:alice")
        .set_evidence("d:1", 2)
        .set_options("d:1", 1);

    let result = get_decision_context(&graph, "d:1")?;
    let ctx = result.data.unwrap();

    assert_eq!(ctx.decision_id, "d:1");
    assert_eq!(ctx.authorship, AuthorshipShape::HumanAuthored);
    assert_eq!(ctx.proposer_id.as_deref(), Some("human:alice"));
    assert!(ctx.accepted_by.is_empty());
    assert_eq!(ctx.source, "human");
    assert_eq!(ctx.review, ReviewShape::Unreviewed);
    assert_eq!(ctx.accepted_count, 0);
    assert_eq!(ctx.rejected_count, 0);
    assert_eq!(ctx.evidence_count, 2);
    assert_eq!(ctx.options_count, 1);
    assert_eq!(ctx.rationale_chars, "We chose X because Y".len() as i64);
    Ok(())
}

#[test]
fn agent_proposed_human_accepted_context() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision(
            "d:1",
            "agent",
            Some("claude:opus:sess-abc"),
            "Rationale text",
            5,
        )
        .add_actor("agent:claude:sess-abc", "agent")
        .add_actor("human:bob", "human")
        .set_proposer("d:1", "agent:claude:sess-abc")
        .add_acceptor("d:1", "human:bob")
        .set_evidence("d:1", 1)
        .set_options("d:1", 2);

    let result = get_decision_context(&graph, "d:1")?;
    let ctx = result.data.unwrap();

    assert_eq!(ctx.authorship, AuthorshipShape::AgentProposedHumanAccepted);
    assert_eq!(ctx.source_ref.as_deref(), Some("claude:opus:sess-abc"));
    assert_eq!(ctx.review, ReviewShape::PeerReviewed);
    // The recorder (proposer) and the decider (accepted_by) are distinct actors here --
    // exactly the case hidden by earlier code (hivemind-zdsh.9).
    assert_eq!(ctx.proposer_id.as_deref(), Some("agent:claude:sess-abc"));
    assert_eq!(ctx.accepted_by, vec!["human:bob".to_owned()]);
    assert_eq!(ctx.accepted_count, 1);
    assert_eq!(ctx.evidence_count, 1);
    assert_eq!(ctx.options_count, 2);
    assert_eq!(ctx.hypothesis_count, 0);
    Ok(())
}

#[test]
fn context_hypothesis_count_includes_direct_and_via_option() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision("d:1", "human", None, "Rationale", 10)
        .add_hypothesis("d:1", "hyp:1")
        .add_hypothesis("d:1", "hyp:2");

    let result = get_decision_context(&graph, "d:1")?;
    let ctx = result.data.unwrap();

    assert_eq!(ctx.hypothesis_count, 2);
    Ok(())
}

#[test]
fn agent_only_decision_context() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision(
            "d:1",
            "agent",
            Some("claude:haiku:sess-xyz"),
            "Agent rationale",
            15,
        )
        .add_actor("agent:claude:sess-xyz", "agent")
        .set_proposer("d:1", "agent:claude:sess-xyz")
        .add_acceptor("d:1", "agent:claude:sess-xyz"); // self-acceptance by agent

    let result = get_decision_context(&graph, "d:1")?;
    let ctx = result.data.unwrap();

    assert_eq!(ctx.authorship, AuthorshipShape::AgentOnly);
    assert_eq!(ctx.review, ReviewShape::SelfAccepted);
    Ok(())
}

#[test]
fn disputed_decision_context() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision("d:1", "human", None, "Rationale", 20)
        .add_actor("human:alice", "human")
        .add_actor("human:bob", "human")
        .set_proposer("d:1", "human:alice")
        .add_acceptor("d:1", "human:alice")
        .add_rejector("d:1", "human:bob");

    let result = get_decision_context(&graph, "d:1")?;
    let ctx = result.data.unwrap();

    assert_eq!(ctx.review, ReviewShape::Disputed);
    assert_eq!(ctx.accepted_count, 1);
    assert_eq!(ctx.rejected_count, 1);
    Ok(())
}

/// A rejection is a review: a decision someone turned down and nobody accepted is `Rejected`,
/// not `Unreviewed` (hivemind-6td5).
#[test]
fn rejected_decision_with_no_acceptor_is_rejected_not_unreviewed() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision("d:1", "agent", None, "Rationale", 20)
        .add_actor("agent:claude:crew", "agent")
        .add_actor("human:bob", "human")
        .set_proposer("d:1", "agent:claude:crew")
        .add_rejector("d:1", "human:bob");

    let ctx = get_decision_context(&graph, "d:1")?.data.unwrap();

    assert_eq!(ctx.review, ReviewShape::Rejected);
    assert!(ctx.accepted_by.is_empty());
    assert_eq!(ctx.accepted_count, 0);
    assert_eq!(ctx.rejected_count, 1);
    Ok(())
}

#[test]
fn self_accepted_decision_context() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision("d:1", "human", None, "Rationale", 20)
        .add_actor("human:alice", "human")
        .set_proposer("d:1", "human:alice")
        .add_acceptor("d:1", "human:alice");

    let result = get_decision_context(&graph, "d:1")?;
    let ctx = result.data.unwrap();

    assert_eq!(ctx.review, ReviewShape::SelfAccepted);
    assert_eq!(ctx.authorship, AuthorshipShape::HumanAuthored);
    assert_eq!(ctx.accepted_by, vec!["human:alice".to_owned()]);
    Ok(())
}

#[test]
fn unknown_authorship_when_no_proposer() -> Result<()> {
    let graph = ContextGraph::default().add_decision("d:1", "cli", None, "", 5);

    let result = get_decision_context(&graph, "d:1")?;
    let ctx = result.data.unwrap();

    assert_eq!(ctx.authorship, AuthorshipShape::Unknown);
    assert!(ctx.proposer_id.is_none());
    assert_eq!(ctx.review, ReviewShape::Unreviewed);
    Ok(())
}

#[test]
fn missing_decision_context_returns_none() -> Result<()> {
    let graph = ContextGraph::default();
    let result = get_decision_context(&graph, "d:missing")?;
    assert!(result.data.is_none());
    Ok(())
}

#[test]
fn context_bulk_query_returns_all_decisions() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision("d:1", "human", None, "R1", 10)
        .add_decision("d:2", "agent", Some("claude:opus:s1"), "R2", 20)
        .add_actor("human:alice", "human")
        .add_actor("agent:claude:s1", "agent")
        .set_proposer("d:1", "human:alice")
        .set_proposer("d:2", "agent:claude:s1");

    let req = DecisionContextRequest {
        limit: 10,
        ..Default::default()
    };
    let result = get_decision_context_candidates(&graph, &req)?;

    assert_eq!(result.result_count, 2);
    assert!(!result.truncated);
    let shapes: Vec<_> = result.data.iter().map(|c| c.authorship).collect();
    assert!(shapes.contains(&AuthorshipShape::HumanAuthored));
    assert!(shapes.contains(&AuthorshipShape::AgentOnly));
    Ok(())
}

#[test]
fn context_bulk_query_since_filter() -> Result<()> {
    let graph = ContextGraph::default()
        .add_decision("d:old", "human", None, "Old", 5)
        .add_decision("d:new", "agent", None, "New", 50);

    let req = DecisionContextRequest {
        since_event_origin: Some(20),
        limit: 10,
        ..Default::default()
    };
    let result = get_decision_context_candidates(&graph, &req)?;

    assert_eq!(result.result_count, 1);
    assert_eq!(result.data[0].decision_id, "d:new");
    Ok(())
}

// ---------------------------------------------------------------------------
// Failure-mode attribution: unit tests over pure computation helpers
// ---------------------------------------------------------------------------

use super::attribution::get_failure_attribution;
use super::attribution::{AttributionGroup, ConfidenceLevel, FailureAttributionRequest};

#[test]
fn confidence_level_boundaries() {
    assert_eq!(ConfidenceLevel::from_n(0), ConfidenceLevel::Low);
    assert_eq!(ConfidenceLevel::from_n(9), ConfidenceLevel::Low);
    assert_eq!(ConfidenceLevel::from_n(10), ConfidenceLevel::Medium);
    assert_eq!(ConfidenceLevel::from_n(29), ConfidenceLevel::Medium);
    assert_eq!(ConfidenceLevel::from_n(30), ConfidenceLevel::High);
    assert_eq!(ConfidenceLevel::from_n(1000), ConfidenceLevel::High);
}

#[test]
fn attribution_empty_graph_returns_zero_stats() -> Result<()> {
    // OutcomeGraph with no decisions: clean zero-failure corpus.
    let graph = OutcomeGraph::default();
    let req = FailureAttributionRequest::default();
    let response = get_failure_attribution(&graph, &req)?;
    let report = response.data;

    assert_eq!(report.corpus_stats.total_decisions, 0);
    assert_eq!(report.corpus_stats.failed_decisions, 0);
    assert!((report.corpus_stats.baseline_failure_rate - 0.0).abs() < f64::EPSILON);
    assert_eq!(report.findings.len(), 0);
    Ok(())
}

#[test]
fn attribution_findings_sorted_by_abs_effect() {
    // Build an attribution group list and verify the findings sorting.
    // This directly exercises the sorting and filtering logic.
    let baseline = 0.3;

    let groups = [
        AttributionGroup {
            dimension: "authorship".to_owned(),
            group_label: "agent_only".to_owned(),
            total: 15,
            failed: 9, // 60% failure rate → +30pp above baseline
            failure_rate: 0.6,
            effect_vs_baseline: 0.3,
            confidence: ConfidenceLevel::Medium,
        },
        AttributionGroup {
            dimension: "review".to_owned(),
            group_label: "peer_reviewed".to_owned(),
            total: 20,
            failed: 2, // 10% → -20pp below baseline
            failure_rate: 0.1,
            effect_vs_baseline: -0.2,
            confidence: ConfidenceLevel::Medium,
        },
        AttributionGroup {
            dimension: "authorship".to_owned(),
            group_label: "human_authored".to_owned(),
            total: 5,
            failed: 2, // 40% → +10pp (but n < min_sample=10, excluded)
            failure_rate: 0.4,
            effect_vs_baseline: 0.1,
            confidence: ConfidenceLevel::Low,
        },
    ];

    // Simulate the finding extraction + sorting (min_sample=10 filters out n=5).
    let min_sample = 10_usize;
    let mut findings: Vec<_> = groups
        .iter()
        .filter(|g| g.total >= min_sample)
        .collect::<Vec<_>>();

    // Sort by absolute effect descending.
    findings.sort_by(|a, b| {
        b.effect_vs_baseline
            .abs()
            .partial_cmp(&a.effect_vs_baseline.abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    assert_eq!(findings.len(), 2, "n=5 group filtered out");
    assert_eq!(
        findings[0].group_label, "agent_only",
        "largest |effect| first"
    );
    assert_eq!(findings[1].group_label, "peer_reviewed");

    let _ = baseline; // used for conceptual clarity only
}

#[test]
fn attribution_effect_sign_positive_means_worse_than_baseline() {
    // A group with higher-than-baseline failure rate must have positive effect.
    let group = AttributionGroup {
        dimension: "source".to_owned(),
        group_label: "agent".to_owned(),
        total: 20,
        failed: 10,
        failure_rate: 0.5,
        effect_vs_baseline: 0.5 - 0.25,
        confidence: ConfidenceLevel::Medium,
    };
    assert!(
        group.effect_vs_baseline > 0.0,
        "worse than baseline → positive effect"
    );
}

#[test]
fn attribution_effect_sign_negative_means_better_than_baseline() {
    let group = AttributionGroup {
        dimension: "review".to_owned(),
        group_label: "peer_reviewed".to_owned(),
        total: 30,
        failed: 3,
        failure_rate: 0.1,
        effect_vs_baseline: 0.1 - 0.35,
        confidence: ConfidenceLevel::High,
    };
    assert!(
        group.effect_vs_baseline < 0.0,
        "better than baseline → negative effect"
    );
}

// --- a captured decision says when; its proposer is not its decider (hivemind-s0ra) ---

const CAPTURE_BATCH_TIME: &str = "2026-09-20T10:30:00Z";

/// The decision's brief and context, read the way `why` and `verify` read them.
fn capture_reads(
    scenario: &Scenario,
    capture_id: &str,
) -> Result<(DecisionBrief, DecisionContext, DecisionStatus)> {
    let graph = scenario.graph()?;
    let brief = get_decision_brief(&graph, capture_id)?
        .data
        .expect("the capture is a decision");
    let context = get_decision_context(&graph, capture_id)?
        .data
        .expect("the capture has a context");
    let status = derive_decision_status(&graph, capture_id)?;
    Ok((brief, context, status))
}

#[test]
fn a_capture_credited_to_a_human_stays_proposed_but_says_when() -> Result<()> {
    let scenario = Scenario::new();
    let capture = scenario.classified_decision(
        "agent:claude:classifier",
        CAPTURE_BATCH_TIME,
        "Run every seat on one model",
        Some("human:alex"),
    )?;

    let (brief, context, status) = capture_reads(&scenario, &capture)?;

    assert_eq!(
        status,
        DecisionStatus::Proposed,
        "the classifier credits a human as proposer; who decided is not read from that"
    );
    assert_eq!(brief.status, DecisionStatus::Proposed);
    assert!(brief.decided_by.decider_ids.is_empty());
    assert_eq!(brief.decided_by.proposer_id.as_deref(), Some("human:alex"));
    assert_eq!(
        brief.occurred_at,
        Some(super::test_fixtures::ts(CAPTURE_BATCH_TIME)),
        "a capture is recorded at its batch's time"
    );
    assert_eq!(context.authorship, AuthorshipShape::HumanAuthored);
    assert_eq!(context.review, ReviewShape::Unreviewed);
    Ok(())
}

#[test]
fn a_capture_credited_to_an_agent_stays_proposed_but_still_says_when() -> Result<()> {
    let scenario = Scenario::new();
    let capture = scenario.classified_decision(
        "agent:claude:classifier",
        CAPTURE_BATCH_TIME,
        "Retry the flaky gate once",
        Some("agent:claude:mayor"),
    )?;

    let (brief, context, status) = capture_reads(&scenario, &capture)?;

    assert_eq!(status, DecisionStatus::Proposed);
    assert!(brief.decided_by.decider_ids.is_empty());
    assert_eq!(context.authorship, AuthorshipShape::AgentOnly);
    assert_eq!(context.review, ReviewShape::Unreviewed);
    assert_eq!(
        brief.occurred_at,
        Some(super::test_fixtures::ts(CAPTURE_BATCH_TIME))
    );
    Ok(())
}

#[test]
fn a_capture_naming_nobody_stays_proposed_and_is_not_called_human_authored() -> Result<()> {
    let scenario = Scenario::new();
    let capture = scenario.classified_decision(
        "agent:claude:classifier",
        CAPTURE_BATCH_TIME,
        "Copy the ledger before reading it",
        None,
    )?;

    let (brief, context, status) = capture_reads(&scenario, &capture)?;

    assert_eq!(status, DecisionStatus::Proposed);
    assert!(brief.decided_by.decider_ids.is_empty());
    assert_eq!(brief.decided_by.proposer_id, None);
    assert_eq!(context.authorship, AuthorshipShape::Unknown);
    assert_eq!(context.review, ReviewShape::Unreviewed);
    Ok(())
}

// ── What a read says of the decision floor's answers (hivemind-bbnw.11) ──

/// One decision per way the floor can read, all under the topic `floor-reads`:
/// - `d:rename` binds something and is cheap to undo: cleared.
/// - `d:apple` binds nothing and is cheap to undo: below the floor.
/// - `d:merge` binds nothing and is costly to undo: cleared.
/// - `d:legacy` was recorded with no answers (as before they existed): not asked.
fn floor_reads_scenario() -> Result<Scenario> {
    let scenario = Scenario::new();
    let decisions = [
        (
            "d:rename",
            "Rename beadline check to doctor",
            json!({
                "binds": {"level": "something", "statement": "Users and scripts that call the old name"},
                "undo_cost": {"level": "cheap"}
            }),
        ),
        (
            "d:apple",
            "Write Apple with a capital letter",
            json!({"binds": {"level": "nothing"}, "undo_cost": {"level": "cheap"}}),
        ),
        (
            "d:merge",
            "Merge tonight despite the flaky test",
            json!({
                "binds": {"level": "nothing"},
                "undo_cost": {"level": "costly", "statement": "An audit will ask why we ignored it"}
            }),
        ),
        ("d:legacy", "Keep the previous export format", json!({})),
    ];
    for (index, (id, title, answers)) in decisions.into_iter().enumerate() {
        let mut payload = json!({
            "decision_id": id,
            "title": title,
            "rationale": format!("The reasons for: {title}"),
            "topic_keys": ["floor-reads"],
            "option_ids": [],
            "chosen_option_id": null,
            "hypothesis_ids": [],
            "evidence_ids": []
        });
        if let (Some(base), Some(answers)) = (payload.as_object_mut(), answers.as_object()) {
            base.extend(answers.clone());
        }
        scenario.proposal(
            "human:alice",
            &format!("2026-01-01T00:00:0{index}Z"),
            payload,
        )?;
    }
    Ok(scenario)
}

/// The JSON a read of one decision carries for the floor: `binds`, `undo_cost`, `floor`.
fn floor_json_of(decision: &impl serde::Serialize) -> serde_json::Value {
    let value = serde_json::to_value(decision).expect("decision serializes");
    let pick = |key: &str| value.get(key).cloned().unwrap_or(serde_json::Value::Null);
    json!({
        "binds": pick("binds"),
        "undo_cost": pick("undo_cost"),
        "floor": pick("floor"),
    })
}

/// What each of the four decisions of `floor_reads_scenario` reads as, in the JSON a read carries.
fn expected_floor_reads() -> [(&'static str, serde_json::Value); 4] {
    [
        (
            "d:rename",
            json!({
                "binds": {"level": "something", "statement": "Users and scripts that call the old name"},
                "undo_cost": {"level": "cheap"},
                "floor": "cleared"
            }),
        ),
        (
            "d:apple",
            json!({
                "binds": {"level": "nothing"},
                "undo_cost": {"level": "cheap"},
                "floor": "below"
            }),
        ),
        (
            "d:merge",
            json!({
                "binds": {"level": "nothing"},
                "undo_cost": {"level": "costly", "statement": "An audit will ask why we ignored it"},
                "floor": "cleared"
            }),
        ),
        (
            "d:legacy",
            json!({"binds": null, "undo_cost": null, "floor": "not_asked"}),
        ),
    ]
}

#[test]
fn get_decision_carries_the_recorded_answers_and_the_floor_they_reach() -> Result<()> {
    let graph = floor_reads_scenario()?.graph()?;
    for (id, expected) in expected_floor_reads() {
        let decision = get_decision(&graph, id)?
            .data
            .ok_or_else(|| query_error(format!("{id} exists")))?;
        assert_eq!(floor_json_of(&decision), expected, "{id}");
    }
    let apple = get_decision(&graph, "d:apple")?
        .data
        .ok_or_else(|| query_error("d:apple exists"))?;
    assert!(apple.floor.is_below());
    assert_eq!(
        apple.floor.below_floor_line().as_deref(),
        Some("floor: below the decision floor")
    );
    let legacy = get_decision(&graph, "d:legacy")?
        .data
        .ok_or_else(|| query_error("d:legacy exists"))?;
    assert_eq!(legacy.floor.binds_line(), "binds: not asked");
    assert_eq!(legacy.floor.undo_cost_line(), "undo cost: not asked");
    assert_eq!(legacy.floor.below_floor_line(), None);
    Ok(())
}

#[test]
fn a_decision_below_the_floor_is_still_found_by_search_recall_and_topic_reads() -> Result<()> {
    let scenario = floor_reads_scenario()?;
    let graph = scenario.graph()?;
    let ids = |mut ids: Vec<String>| {
        ids.sort();
        ids
    };
    let everything = ["d:apple", "d:legacy", "d:merge", "d:rename"];

    // The topic read lists all four, the below-floor one included, each with its floor.
    let relevant = get_relevant_decisions(&graph, "floor-reads", None)?;
    assert_eq!(
        ids(relevant
            .data
            .iter()
            .map(|d| d.decision.id.clone())
            .collect()),
        everything
    );
    for decision in &relevant.data {
        let expected = expected_floor_reads()
            .into_iter()
            .find(|(id, _)| *id == decision.decision.id)
            .map(|(_, expected)| expected);
        assert_eq!(
            Some(floor_json_of(decision)),
            expected,
            "{}",
            decision.decision.id
        );
    }

    // Graph search by topic: unfiltered, nothing hidden for being below the floor.
    let searched = search_decisions(
        &graph,
        &SearchDecisionRequest {
            topic_keys: vec!["floor-reads".to_owned()],
            limit: 10,
            ..SearchDecisionRequest::default()
        },
    )?;
    assert!(!searched.truncated);
    assert_eq!(
        ids(searched
            .data
            .items
            .iter()
            .map(|r| r.decision.id.clone())
            .collect()),
        everything
    );
    for item in &searched.data.items {
        let expected = expected_floor_reads()
            .into_iter()
            .find(|(id, _)| *id == item.decision.id)
            .map(|(_, expected)| expected);
        assert_eq!(
            Some(floor_json_of(&item.decision)),
            expected,
            "{}",
            item.decision.id
        );
    }

    // A search that names the below-floor decision finds it, floor and all.
    let by_words = search_decisions(
        &graph,
        &SearchDecisionRequest {
            query: Some("Apple capital".to_owned()),
            limit: 10,
            ..SearchDecisionRequest::default()
        },
    )?;
    assert_eq!(by_words.data.items.len(), 1);
    assert_eq!(by_words.data.items[0].decision.id, "d:apple");
    assert!(by_words.data.items[0].decision.floor.is_below());

    // Recall (the fluent search) answers the same decision from a question in own words.
    let (items, results) = fluent_answer(&scenario, "write Apple with a capital letter", 10)?;
    assert!(
        items.iter().any(|(id, _)| id == "d:apple"),
        "recall finds the below-floor decision: {items:?}"
    );
    let apple = results
        .items
        .iter()
        .find(|item| item.decision.id == "d:apple")
        .ok_or_else(|| query_error("recall lists d:apple"))?;
    assert_eq!(
        apple.decision.floor.verdict,
        crate::floor::FloorVerdict::Below
    );
    Ok(())
}

mod project_naming;
mod question_search;
mod topic_filters;
