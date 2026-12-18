/*
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * "License"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 */

use super::{invalid, number};
use maka_agent_facts::{
    durable::{Fact, RecordedFact, RunSpec},
    external_effects::ExternalEffectEvent,
    tool_call::{
        ToolHistoryStage, ToolStageReducer, ToolStageResolution, fact_tool_use_id,
        tool_history_stage,
    },
};
use maka_event_log::StoreError;
use rusqlite::{Connection, OptionalExtension, params};

pub(super) fn visible_at(cut: &str) -> String {
    format!(
        "(d.superseded_from_sequence IS NULL OR d.superseded_from_sequence > {cut} OR d.superseded_until_sequence <= {cut})"
    )
}

pub(super) fn superseded_at(from: Option<i64>, until: Option<i64>, cut: i64) -> bool {
    from.is_some_and(|from| from <= cut && until.is_none_or(|until| cut < until))
}

pub(super) fn index(
    c: &Connection,
    spec: &RunSpec,
    fact: &RecordedFact,
    sequence: u64,
) -> Result<(), StoreError> {
    let sequence = number(sequence)?;
    let external_settlement = if matches!(
        fact.fact,
        Fact::ExternalEffect {
            event: ExternalEffectEvent::Returned { .. }
        }
    ) {
        let value: Option<String> = c
            .prepare_cached(
                "SELECT external_settlement FROM agent_history_tool_metadata WHERE sequence=?",
            )?
            .query_row([sequence], |r| r.get(0))
            .optional()?
            .flatten();
        value
            .map(|value| serde_json::from_value(serde_json::Value::String(value)))
            .transpose()?
    } else {
        None
    };
    let Some(stage) = tool_history_stage(&fact.fact, external_settlement) else {
        return Ok(());
    };
    if matches!(stage, ToolHistoryStage::Start { reusable: false }) {
        return Ok(());
    }
    let namespace = crate::namespace::find_owner_id(c, &spec.owner, &spec.session_id)?
        .ok_or_else(|| invalid("indexed tool stage has no session namespace"))?;
    let (key, _) =
        fact_tool_use_id(fact.run, &fact.fact).expect("tool stage has canonical identity");
    let mut reducer = ToolStageReducer::default();
    if matches!(fact.fact, Fact::ExternalTaskObserved { .. }) {
        let mut starts = c.prepare_cached(
            "SELECT sequence FROM agent_session_history INDEXED BY agent_session_history_tool
             WHERE namespace_id=?1 AND tool_use_id=?2 AND sequence<=?3
               AND kind='external_task_observed' AND tool_start=1
             ORDER BY sequence LIMIT 2",
        )?;
        let mut starts = starts.query(params![namespace, key, sequence])?;
        while let Some(row) = starts.next()? {
            reducer.observe(
                row.get::<_, i64>(0)?,
                Some(ToolHistoryStage::Start { reusable: true }),
            );
        }
        if reducer.is_collision() {
            if matches!(stage, ToolHistoryStage::Start { .. }) {
                c.prepare_cached(
                    "UPDATE agent_recall_messages SET superseded_until_sequence=?3
                     WHERE namespace_id=?1 AND result_stage_key=?2
                       AND superseded_from_sequence IS NOT NULL AND superseded_until_sequence IS NULL",
                )?.execute(params![namespace, key, sequence])?;
            }
            return Ok(());
        }
    }
    let ToolHistoryStage::Result(rank) = stage else {
        return Ok(());
    };

    let previous = c
        .prepare_cached(
            "SELECT sequence, result_stage_rank FROM agent_recall_messages
         WHERE namespace_id=?1 AND result_stage_key=?2 AND sequence<?3
           AND superseded_from_sequence IS NULL AND superseded_until_sequence IS NULL",
        )?
        .query_row(params![namespace, key, sequence], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?;
    if let Some((previous, rank)) = &previous {
        reducer.observe(
            *previous,
            Some(ToolHistoryStage::Result(serde_json::from_str(rank)?)),
        );
    }
    reducer.observe(sequence, Some(stage));
    let ToolStageResolution::Resolved {
        winner: Some(winner),
        ..
    } = reducer.finish()
    else {
        unreachable!("result stage without collision has a winner");
    };
    if winner == sequence
        && let Some((previous, _)) = previous
    {
        c.prepare_cached(
            "UPDATE agent_recall_messages SET superseded_from_sequence=?3
             WHERE namespace_id=?1 AND sequence=?2 AND ordinal=0",
        )?
        .execute(params![namespace, previous, sequence])?;
    }
    c.prepare_cached(
        "UPDATE agent_recall_messages
         SET result_stage_key=?3, result_stage_rank=?4, superseded_from_sequence=?5
         WHERE namespace_id=?1 AND sequence=?2 AND ordinal=0",
    )?
    .execute(params![
        namespace,
        sequence,
        key,
        serde_json::to_string(&rank)?,
        (winner != sequence).then_some(sequence)
    ])?;
    Ok(())
}

#[cfg(test)]
#[test]
fn indexed_intervals_match_prefix_winners() {
    use maka_agent_facts::durable::{
        BlockerId, ExternalTaskId, FactId, ModelAttemptId, RunId, UnixMillis,
    };
    use maka_plugin_core::operation::*;
    use serde_json::json;
    use uuid::Uuid;

    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE agent_namespaces(id INTEGER PRIMARY KEY, owner, session);
         CREATE TABLE agent_history_tool_metadata(sequence INTEGER PRIMARY KEY, external_settlement);
         CREATE TABLE agent_session_history(namespace_id, tool_use_id, sequence, kind, tool_start);
         CREATE INDEX agent_session_history_tool ON agent_session_history(namespace_id,tool_use_id,sequence);
         CREATE TABLE agent_recall_messages(namespace_id, sequence INTEGER PRIMARY KEY, ordinal,
           result_stage_key, result_stage_rank, superseded_from_sequence, superseded_until_sequence);",
    ).unwrap();
    let blob = json!({"digest":format!("sha256-{}", "a".repeat(64)), "bytes":2});
    let id = Uuid::from_u128(1);
    let spec: RunSpec = serde_json::from_value(json!({
        "schemaVersion": 1, "sessionId": "session", "turnId": "turn", "origin": {"kind":"local"},
        "owner": {"deployment":id,"namespace":[id]}, "trigger":{"kind":"message","message_id":"message"},
        "workspace": "/tmp", "permissionBasis":{"boundaryRevision":1,"binding":{"id":id,"permissionEpoch":1}},
        "permissionCeiling":{"sandbox":{"kind":"disabled"},"approval":{"kind":"never"}}, "hostCapabilities":{},
        "backend":{"kind":"historical"}, "collaboration":"agent", "language":"en",
        "toolDiscovery":false, "systemPrompt":blob, "toolSelection":blob, "input":blob, "budget":{"retries":0}
    })).unwrap();
    let namespace = crate::namespace::ensure_id(
        &c,
        &serde_json::to_string(&spec.owner).unwrap(),
        &spec.session_id,
    )
    .unwrap();
    let reference: RecoveryRef = serde_json::from_value(json!({
        "source":{"stateDomain":"a".repeat(64),"deployment":id,"revision":1},
        "namespace":[id],"export":"tools","method":"run","operation":id,"fingerprint":blob["digest"],
        "recovery":"journal_v1","contract":{"name":"fixture","version":1,"transport":"local","digest":blob["digest"]}
    })).unwrap();
    let run = RunId::new();
    let task = ExternalTaskId::new();
    let attempt = ModelAttemptId::new();
    let mut rows = Vec::new();
    let mut seed = 104_u64;
    for (offset, lane) in (0..96).map(|i| (i, (i / 6 + i % 6) % 6)) {
        let seq = offset + 1;
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let known = seed >> 63 != 0;
        let tool = json!({"attempt":attempt,"call":lane.to_string()});
        let settlement = if known { "returned" } else { "unknown" };
        let (wire, rank) = match lane {
            0 | 1 => match (seed >> 32) % 3 {
                0 => {
                    let outcome = if known {
                        OperationOutcome::Returned {
                            result: OperationResult::Success { value: json!(1) },
                        }
                    } else {
                        OperationOutcome::Unknown {
                            diagnostic: "unknown".into(),
                        }
                    };
                    let reply = maka_agent_facts::operation::inline_reply(OperationReply {
                        reference: reference.clone(),
                        receipt: Receipt::Recorded {
                            outcome,
                            cleanup: OperationCleanup::Unconfirmed,
                        },
                    });
                    (
                        json!({"kind":"operation_observed","tool":tool,"reply":reply}),
                        Some((known, 1)),
                    )
                }
                1 => (
                    json!({"kind":"local_tool_returned","tool":tool,"result":blob,"is_error":false,
                    "settlement":settlement}),
                    Some((known, 2)),
                ),
                _ => {
                    let outcome = if known {
                        json!({"kind":"succeeded"})
                    } else {
                        json!({"kind":"risk_adjudicated","blocker":BlockerId::new()})
                    };
                    (
                        json!({"kind":"tool_result_accepted","tool":tool,"result":blob,"outcome":outcome}),
                        Some((known, 3)),
                    )
                }
            },
            2..=4 => {
                if lane != 4 {
                    c.execute(
                        "INSERT INTO agent_history_tool_metadata VALUES (?,?)",
                        params![seq, (lane == 2).then_some(settlement)],
                    )
                    .unwrap();
                }
                (
                    json!({"kind":"external_effect","event":{"kind":"returned","key":{
                    "task":task,"operation":Uuid::from_u128(lane as u128)},"output":blob}}),
                    Some((lane != 2 || known, 2)),
                )
            }
            _ => {
                let start = matches!(offset / 6, 0 | 8);
                let output = if start {
                    json!({"type":"tool_start","toolCallId":"reused","name":"fixture","input":{}})
                } else {
                    json!({"type":"tool_result","toolCallId":"reused","text":seq.to_string()})
                };
                (
                    json!({"kind":"external_task_observed","task":task,"index":offset / 6,"output":output}),
                    (!start).then_some((true, 2)),
                )
            }
        };
        let fact = serde_json::from_value(wire).unwrap();
        if lane == 5 {
            let (key, _) = fact_tool_use_id(run, &fact).unwrap();
            c.execute(
                "INSERT INTO agent_session_history VALUES (?,?,?,'external_task_observed',?)",
                params![namespace, key, seq, rank.is_none()],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO agent_recall_messages(namespace_id,sequence,ordinal) VALUES (?,?,0)",
            params![namespace, seq],
        )
        .unwrap();
        let recorded = RecordedFact {
            schema_version: 1,
            id: FactId::new(),
            run,
            revision: seq as u64,
            at: UnixMillis(seq),
            fact,
        };
        index(&c, &spec, &recorded, seq as u64).unwrap();
        rows.push((lane, rank, seq));
    }
    let mut sql = c.prepare(&format!("SELECT superseded_from_sequence, superseded_until_sequence, {} IS TRUE FROM agent_recall_messages d WHERE sequence<=?1 ORDER BY sequence", visible_at("?1"))).unwrap();
    for cut in 0..=rows.len() {
        let prefix = &rows[..cut];
        let actual = sql
            .query_map([cut], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, bool>(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(actual.len(), cut);
        for (&(lane, rank, seq), row) in prefix.iter().zip(actual) {
            let winner = prefix
                .iter()
                .filter(|r| r.0 == lane)
                .filter_map(|&(_, rank, seq)| rank.map(|rank| (rank, seq)))
                .max();
            let collided = lane == 5
                && prefix
                    .iter()
                    .filter(|r| r.0 == lane && r.1.is_none())
                    .count()
                    >= 2;
            let expected = rank.is_none() || collided || winner.is_some_and(|r| r.1 == seq);
            let (from, until, visible) = row;
            assert_eq!(
                (visible, !superseded_at(from, until, cut as i64)),
                (expected, expected),
                "cut={cut} seq={seq}"
            );
        }
    }
}
