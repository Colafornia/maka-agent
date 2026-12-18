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

//! Differential oracle for session Recall search: `RecallStore::search` is compared
//! against a full scan of `agent_recall_messages`. The projection only exposes unsealed
//! rows, so packed blocks are covered by pre/post-packing comparisons, and the scan's
//! `to_lowercase` oracle assumes an NFC-stable fixture corpus.

use maka_agent_facts::{
    accounting::Outcome,
    composition::CompositionSurface,
    durable::{
        ExternalTaskId, Fact, FactId, ModelAttemptId, RunId, SCHEMA_VERSION, StepId, Terminal,
        UnixMillis,
    },
    executor::Output,
    history::HistoryRowAddress,
    history_snapshot::{HistoryCut, SnapshotId},
    model::{ModelPart, ModelUsage, TextKind},
    session::ForkPosition,
};
use maka_agent_state::{
    Change, ContentBlob, DriverClaim, Head,
    cold_archive::{FreezeOutcome, freeze_session, is_archived_sync},
    recall::{Batch, ContextWindow, ExcludedTail, Find, RecallStore, SearchQuery},
    session_history::{
        SessionHistory, navigation::SourceFind, snapshot::CaptureRequest, source_tree::SourceTree,
    },
};
use maka_event_log::{
    StoreError,
    connection::Query,
    writeback::{Notification, Prepared, Statement},
};
use maka_plugin_core::operation::OperationCleanup;
use rusqlite::Connection;
use serde_json::json;
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[path = "support/recall_corpus.rs"]
mod recall_corpus;
use recall_corpus::{
    Corpus, Fixture, PendingProbe, ProbeSpec, ToolIdentity, Turn, blob, model_turn, step_spec, wire,
};

const PREFIX: &str = "ma_";

impl Fixture {
    async fn finish(self) {
        self.root.shutdown().await.unwrap();
    }

    async fn create_session(&self, id: &str, at_ms: u64) {
        self.root
            .create_session(
                id,
                &format!("fp-{id}"),
                &json!({ "title": id, "labels": [], "pinned": false }),
                at_ms,
            )
            .await
            .unwrap();
    }

    fn recall(&self, prefix: &str) -> RecallStore {
        RecallStore::new(
            self.root.data_writer().unwrap(),
            self.owner.clone(),
            prefix.into(),
        )
        .unwrap()
    }

    async fn admit_user_turn(
        &self,
        session: &str,
        turn_id: &str,
        prompt: &str,
        at_ms: u64,
    ) -> (RunId, Head, DriverClaim) {
        self.admit_turn(session, turn_id, prompt, at_ms, None).await
    }

    async fn terminate(&self, claim: &DriverClaim, head: Head, at_ms: u64) -> Head {
        self.store
            .append(
                claim,
                head,
                vec![Change::new(
                    Fact::RunTerminated {
                        terminal: Terminal::Completed,
                        diagnostic: None,
                    },
                    UnixMillis(at_ms as i64),
                )],
                Vec::new(),
            )
            .await
            .unwrap()
            .head
    }

    async fn append_assistant_text(
        &self,
        claim: &DriverClaim,
        head: Head,
        text: &str,
        at_ms: u64,
    ) -> Head {
        let surface = ContentBlob::json(&CompositionSurface {
            system_prompt: None,
            tools: Vec::new(),
            sources: Vec::new(),
        })
        .unwrap();
        let step = StepId::new();
        let req = ContentBlob::json(&step_spec(
            step,
            surface.reference().clone(),
            self.empty.reference().clone(),
        ))
        .unwrap();
        let attempt = ModelAttemptId::new();
        self.store
            .append(
                claim,
                head,
                vec![
                    Change::new(
                        Fact::StepPrepared {
                            step,
                            request: req.reference().clone(),
                            adjudications: Vec::new(),
                        },
                        UnixMillis((at_ms + 1) as i64),
                    ),
                    Change::new(
                        Fact::ModelAttemptPrepared { attempt, step },
                        UnixMillis((at_ms + 2) as i64),
                    ),
                    Change::new(
                        Fact::ModelAttemptAdmitted {
                            attempt,
                            upstream: json!({}),
                        },
                        UnixMillis((at_ms + 3) as i64),
                    ),
                    Change::new(
                        Fact::ModelObserved {
                            attempt,
                            index: 0,
                            continuation: None,
                            part: ModelPart::Text {
                                text_kind: TextKind::Text,
                                text: text.into(),
                                provider_options: None,
                            },
                        },
                        UnixMillis((at_ms + 4) as i64),
                    ),
                    Change::new(
                        Fact::ModelClosed {
                            attempt,
                            outcome: Outcome::Success,
                            diagnostic: None,
                            usage: ModelUsage::default(),
                            protocol: json!({}),
                        },
                        UnixMillis((at_ms + 5) as i64),
                    ),
                    Change::new(
                        Fact::ModelCleanupObserved {
                            attempt,
                            cleanup: OperationCleanup::Confirmed,
                        },
                        UnixMillis((at_ms + 6) as i64),
                    ),
                ],
                vec![surface, req],
            )
            .await
            .unwrap()
            .head
    }

    async fn projected(&self, prefix: &str) -> Vec<ProjectedRow> {
        let data = self.root.data_writer().unwrap();
        data.query(ScanProjection {
            owner: serde_json::to_string(&self.owner).unwrap(),
            prefix: prefix.into(),
        })
        .await
        .unwrap()
    }

    async fn representation(&self, prefix: &str) -> Representation {
        let data = self.root.data_writer().unwrap();
        data.query(ReadRepresentation {
            owner: serde_json::to_string(&self.owner).unwrap(),
            prefix: prefix.into(),
        })
        .await
        .unwrap()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectedRow {
    session: String,
    turn: String,
    sequence: u64,
    role: String,
    body: String,
}

struct ScanProjection {
    owner: String,
    prefix: String,
}

impl Query for ScanProjection {
    type Output = Vec<ProjectedRow>;
    fn execute(self, c: &Connection) -> Result<Self::Output, StoreError> {
        let upper = format!("{}\u{10ffff}", self.prefix);
        let mut stmt = c.prepare(
            r#"SELECT ns.session, d.turn, d.sequence, d.role,
                      maka_content_text(d.body, d.body_encoding)
               FROM agent_recall_messages d
               JOIN agent_namespaces ns ON ns.id = d.namespace_id
               JOIN session_control s ON s.id = ns.session
               JOIN session_creations route
                 ON route.session_id = s.id AND route.ready = 1 AND route.visible = 1
               WHERE ns.owner = ?1
                 AND ns.session >= ?2 AND ns.session < ?3
                 AND substr(ns.session, 1, length(?4)) = ?5
                 AND d.role <> '"compaction"'
                 AND d.internal = 0
                 AND d.block_id IS NULL
                 AND d.body_ref_sequence IS NULL
                 AND NOT EXISTS (
                   SELECT 1 FROM session_retirements r
                   WHERE r.session_id = s.id AND r.remove_session = 1
                 )
               ORDER BY ns.session, d.turn, d.sequence, d.ordinal"#,
        )?;
        let rows = stmt
            .query_map(
                rusqlite::params![
                    &self.owner,
                    &self.prefix,
                    &upper,
                    &self.prefix,
                    &self.prefix
                ],
                |r| {
                    let sequence: i64 = r.get(2)?;
                    Ok(ProjectedRow {
                        session: r.get(0)?,
                        turn: r.get(1)?,
                        sequence: u64::try_from(sequence)
                            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(2, sequence))?,
                        role: r.get(3)?,
                        body: r.get(4)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

struct Representation {
    total_rows: u64,
    block_rows: u64,
    blocks: u64,
}

struct ReadRepresentation {
    owner: String,
    prefix: String,
}

impl Query for ReadRepresentation {
    type Output = Representation;
    fn execute(self, c: &Connection) -> Result<Self::Output, StoreError> {
        let row = c.query_row(
            r#"SELECT
                 (SELECT COUNT(*) FROM agent_recall_messages d
                    JOIN agent_namespaces ns ON ns.id = d.namespace_id
                   WHERE ns.owner = ?1 AND substr(ns.session, 1, length(?2)) = ?2),
                 (SELECT COUNT(*) FROM agent_recall_messages d
                    JOIN agent_namespaces ns ON ns.id = d.namespace_id
                   WHERE ns.owner = ?1 AND substr(ns.session, 1, length(?2)) = ?2
                     AND d.block_id IS NOT NULL),
                 (SELECT COUNT(*) FROM agent_recall_blocks b
                    JOIN agent_namespaces ns ON ns.id = b.namespace_id
                   WHERE ns.owner = ?1 AND substr(ns.session, 1, length(?2)) = ?2)"#,
            rusqlite::params![self.owner, self.prefix],
            |r| {
                Ok(Representation {
                    total_rows: u64::try_from(r.get::<_, i64>(0)?).unwrap(),
                    block_rows: u64::try_from(r.get::<_, i64>(1)?).unwrap(),
                    blocks: u64::try_from(r.get::<_, i64>(2)?).unwrap(),
                })
            },
        )?;
        Ok(row)
    }
}

fn query_for(term: &str) -> SearchQuery {
    SearchQuery {
        terms: vec![term.to_string()],
        session_id: None,
        since: None,
        until: None,
        exclude: None,
        limit: None,
        transcript_only: false,
        include_internal: false,
    }
}

async fn run_search(recall: &RecallStore, query: SearchQuery) -> Batch {
    recall
        .search(query, 0, 0, CancellationToken::new())
        .await
        .unwrap()
}

async fn run_excluded(
    recall: &RecallStore,
    term: &str,
    session: &str,
    turn: &str,
    covered_through: u64,
) -> Batch {
    let mut query = query_for(term);
    query.exclude = Some(ExcludedTail {
        session_id: session.into(),
        turn_id: turn.into(),
        covered_through,
    });
    let batch = recall
        .search(query, 0, 0, CancellationToken::new())
        .await
        .unwrap();
    assert_no_gaps(&batch);
    batch
}

fn assert_no_gaps(batch: &Batch) {
    assert!(
        batch.gaps.is_empty(),
        "unexpected Recall gaps: {:?}",
        batch.gaps
    );
}

fn hit_keys(batch: &Batch) -> BTreeSet<(String, String)> {
    batch
        .hits
        .iter()
        .map(|hit| (hit.session.metadata.id.clone(), hit.anchor.turn_id.clone()))
        .collect()
}

#[derive(Debug, PartialEq)]
struct HitPrint {
    session: String,
    turn: String,
    message: String,
    source_sequence: u64,
    item_index: u64,
    body: String,
    matched_terms: Vec<String>,
    score_bits: u64,
}

fn hit_fingerprint(batch: &Batch) -> Vec<HitPrint> {
    batch
        .hits
        .iter()
        .map(|hit| HitPrint {
            session: hit.session.metadata.id.clone(),
            turn: hit.anchor.turn_id.clone(),
            message: hit.anchor.message_id.clone(),
            source_sequence: hit.anchor.position.source_sequence,
            item_index: hit.anchor.position.item_index,
            body: hit.anchor.body.clone(),
            matched_terms: hit.matched_terms.clone(),
            score_bits: hit.score.to_bits(),
        })
        .collect()
}

fn expected_turns(
    rows: &[ProjectedRow],
    term: &str,
    session: Option<&str>,
) -> BTreeSet<(String, String)> {
    let folded = term.trim().to_lowercase();
    rows.iter()
        .filter(|row| session.is_none_or(|session| row.session == session))
        .filter(|row| row.body.to_lowercase().contains(&folded))
        .map(|row| (row.session.clone(), row.turn.clone()))
        .collect()
}

async fn assert_oracle(
    fx: &Fixture,
    recall: &RecallStore,
    prefix: &str,
    term: &str,
) -> (Batch, Vec<ProjectedRow>) {
    let batch = run_search(recall, query_for(term)).await;
    assert_no_gaps(&batch);
    assert!(batch.titles.is_empty(), "titles must not fake hits");
    let rows = fx.projected(prefix).await;
    assert!(
        !rows.is_empty(),
        "projection must contain rows for {term:?}"
    );
    let expected = expected_turns(&rows, term, None);
    assert!(
        !expected.is_empty(),
        "oracle expected set must not be empty for {term:?}"
    );
    assert_eq!(
        hit_keys(&batch),
        expected,
        "differential mismatch for {term:?}"
    );
    assert_eq!(
        batch.hits.len(),
        expected.len(),
        "duplicate hit rows for {term:?}"
    );
    (batch, rows)
}

struct DropFtsPostings {
    owner: String,
    session: String,
}

impl Statement for DropFtsPostings {
    type Value = ();
    type Output = ();
    fn execute(&self, c: &Connection) -> Result<Prepared<()>, StoreError> {
        c.execute(
            r#"DELETE FROM agent_recall_terms WHERE rowid IN (
                 SELECT -d.id FROM agent_recall_messages d
                   JOIN agent_namespaces ns ON ns.id = d.namespace_id
                  WHERE ns.owner = ?1 AND ns.session = ?2
                 UNION ALL
                 SELECT b.id FROM agent_recall_blocks b
                   JOIN agent_namespaces ns ON ns.id = b.namespace_id
                  WHERE ns.owner = ?1 AND ns.session = ?2
               )"#,
            rusqlite::params![self.owner, self.session],
        )?;
        Ok(Prepared {
            value: (),
            changed: true,
            notification: Notification::NONE,
        })
    }
    fn committed(_: ()) {}
    fn isolated_rejection(_: &StoreError) -> bool {
        false
    }
}

#[tokio::test]
async fn oracle_matches_full_table_scan_for_simple_corpus() {
    let fx = Fixture::open().await;
    fx.create_session("ma_alpha", 1_000).await;
    fx.create_session("ma_beta", 1_100).await;
    fx.create_session("ma_gamma", 1_200).await;

    let turns = [
        ("ma_alpha", "t-1", "orchestra j note"),
        ("ma_alpha", "t-2", "silver q7 badge"),
        ("ma_alpha", "t-3", "plain meeting notes"),
        ("ma_alpha", "t-4", "morning walk report"),
        ("ma_beta", "t-1", "xylophone rehearsal morning"),
        ("ma_beta", "t-2", "plain text only"),
        ("ma_beta", "t-3", "shared_marker alpha"),
        ("ma_beta", "t-4", "final summary"),
        ("ma_gamma", "t-1", "garden bench story"),
        ("ma_gamma", "t-2", "evening reading list"),
        ("ma_gamma", "t-3", "breeze lake sketch"),
        ("ma_gamma", "t-4", "shared_marker beta"),
    ];
    for (index, (session, turn, prompt)) in turns.into_iter().enumerate() {
        fx.admit_user_turn(session, turn, prompt, 2_000 + index as u64 * 10)
            .await;
    }

    let recall = fx.recall(PREFIX);
    let (_, rows) = assert_oracle(&fx, &recall, PREFIX, "j").await;
    assert_eq!(rows.len(), turns.len());
    assert!(rows.iter().all(|row| {
        let role: String = serde_json::from_str(&row.role).unwrap();
        role == "user"
    }));

    for (term, expected_len) in [("j", 1), ("q7", 1), ("xylophone", 1), ("shared_marker", 2)] {
        let batch = run_search(&recall, query_for(term)).await;
        assert_no_gaps(&batch);
        assert!(batch.titles.is_empty(), "titles must not fake hits");
        let expected = expected_turns(&rows, term, None);
        assert_eq!(
            expected.len(),
            expected_len,
            "fixture expectation for {term:?}"
        );
        assert_eq!(
            hit_keys(&batch),
            expected,
            "differential mismatch for {term:?}"
        );
    }
    drop(recall);
    fx.finish().await;
}

#[tokio::test]
async fn packing_preserves_search_results() {
    let fx = Fixture::open().await;
    fx.create_session("ma_pack", 1_000).await;
    let (_, head, claim) = fx
        .admit_user_turn("ma_pack", "t-pack", "user_slot_needle alpha", 2_000)
        .await;
    let head = fx
        .append_assistant_text(&claim, head, "assistant_slot_needle beta", 2_100)
        .await;

    let recall = fx.recall(PREFIX);
    let mut before = Vec::new();
    for term in ["user_slot_needle", "assistant_slot_needle"] {
        let batch = run_search(&recall, query_for(term)).await;
        assert_no_gaps(&batch);
        assert_eq!(
            hit_keys(&batch),
            BTreeSet::from([("ma_pack".to_string(), "t-pack".to_string())])
        );
        assert!(
            batch.hits[0].anchor.body.contains(term),
            "pre-packing hit must expose the matching body"
        );
        before.push(hit_fingerprint(&batch));
    }
    let before_rep = fx.representation(PREFIX).await;
    assert_eq!(
        (
            before_rep.total_rows,
            before_rep.block_rows,
            before_rep.blocks
        ),
        (2, 0, 0)
    );

    fx.terminate(&claim, head, 3_000).await;
    for (term, expected) in ["user_slot_needle", "assistant_slot_needle"]
        .into_iter()
        .zip(before)
    {
        let batch = run_search(&recall, query_for(term)).await;
        assert_no_gaps(&batch);
        assert_eq!(
            hit_fingerprint(&batch),
            expected,
            "packing changed Recall search results for {term:?}"
        );
        assert!(
            batch.hits[0].anchor.body.contains(term),
            "packed hit must hydrate the matching body"
        );
    }
    let after_rep = fx.representation(PREFIX).await;
    assert_eq!(after_rep.total_rows, 2);
    assert_eq!(
        after_rep.block_rows, 2,
        "both rows must be packed into a block"
    );
    assert_eq!(after_rep.blocks, 1, "one terminated run packs one block");
    drop(recall);
    fx.finish().await;
}

#[tokio::test]
async fn rebuild_matches_incremental_index() {
    let fx = Fixture::open().await;
    fx.create_session("ma_rebuild", 1_000).await;
    let prompts = [
        ("t-1", "rebuild_needle first"),
        ("t-2", "rebuild_needle second"),
        ("t-3", "unrelated text"),
    ];
    for (index, (turn, prompt)) in prompts.into_iter().enumerate() {
        let (_, head, claim) = fx
            .admit_user_turn("ma_rebuild", turn, prompt, 2_000 + index as u64 * 10)
            .await;
        fx.terminate(&claim, head, 2_005 + index as u64 * 10).await;
    }

    let recall = fx.recall(PREFIX);
    let incremental = run_search(&recall, query_for("rebuild_needle")).await;
    assert_no_gaps(&incremental);
    assert_eq!(
        hit_keys(&incremental),
        BTreeSet::from([
            ("ma_rebuild".to_string(), "t-1".to_string()),
            ("ma_rebuild".to_string(), "t-2".to_string()),
        ])
    );
    let expected = hit_fingerprint(&incremental);
    let packed = fx.representation(PREFIX).await;
    assert_eq!((packed.total_rows, packed.block_rows), (3, 3));
    assert!(packed.blocks > 0);

    let data = fx.root.data_writer().unwrap();
    data.write(DropFtsPostings {
        owner: serde_json::to_string(&fx.owner).unwrap(),
        session: "ma_rebuild".into(),
    })
    .await
    .unwrap();
    drop(data);
    let corrupted = run_search(&recall, query_for("rebuild_needle")).await;
    assert_no_gaps(&corrupted);
    assert!(
        corrupted.hits.is_empty(),
        "corrupted FTS must be observable before rebuild"
    );

    recall.rebuild("ma_rebuild".into()).await.unwrap();
    let rebuilt = run_search(&recall, query_for("rebuild_needle")).await;
    assert_no_gaps(&rebuilt);
    assert_eq!(
        hit_fingerprint(&rebuilt),
        expected,
        "rebuild changed Recall search results"
    );
    let rebuilt_rep = fx.representation(PREFIX).await;
    assert_eq!(rebuilt_rep.total_rows, 3);
    drop(recall);
    fx.finish().await;
}

#[tokio::test]
async fn fixed_point_case_fold_and_unicode() {
    let fx = Fixture::open().await;
    fx.create_session("ma_fold", 1_000).await;
    fx.admit_user_turn("ma_fold", "t-upper", "UPPER NEEDLE", 2_000)
        .await;
    fx.admit_user_turn("ma_fold", "t-unicode", "CAFÉ_RECALL sample", 2_010)
        .await;

    let recall = fx.recall(PREFIX);
    for (term, turn) in [("upper needle", "t-upper"), ("CAFÉ_RECALL", "t-unicode")] {
        let batch = run_search(&recall, query_for(term)).await;
        assert_no_gaps(&batch);
        assert_eq!(
            hit_keys(&batch),
            BTreeSet::from([("ma_fold".to_string(), turn.to_string())])
        );
        assert_eq!(batch.hits[0].matched_terms, vec![term.to_lowercase()]);
    }
    drop(recall);
    fx.finish().await;
}

#[tokio::test]
async fn fixed_point_same_turn_deduplicates_rows() {
    let fx = Fixture::open().await;
    fx.create_session("ma_dedup", 1_000).await;
    let (_, head, claim) = fx
        .admit_user_turn("ma_dedup", "t-dedup", "dedup_needle user line", 2_000)
        .await;
    fx.append_assistant_text(
        &claim,
        head,
        "dedup_needle assistant_only_needle line",
        2_100,
    )
    .await;

    let recall = fx.recall(PREFIX);
    let (_batch, rows) = assert_oracle(&fx, &recall, PREFIX, "dedup_needle").await;
    assert_eq!(
        rows.iter()
            .filter(|row| row.body.contains("dedup_needle"))
            .count(),
        2
    );
    let batch = run_search(&recall, query_for("dedup_needle")).await;
    assert_no_gaps(&batch);
    assert_eq!(batch.hits.len(), 1);
    assert_eq!(batch.hits[0].anchor.turn_id, "t-dedup");
    assert_eq!(
        batch.hits[0].anchor.body, "dedup_needle user line",
        "same-turn dedup must keep the higher-ranked row"
    );

    let (assistant_only, _) = assert_oracle(&fx, &recall, PREFIX, "assistant_only_needle").await;
    assert_eq!(assistant_only.hits.len(), 1);
    assert_eq!(assistant_only.hits[0].anchor.turn_id, "t-dedup");
    assert!(
        assistant_only.hits[0]
            .anchor
            .body
            .contains("assistant_only_needle"),
        "assistant message bodies must be indexed and searchable"
    );

    let mut query = query_for("dedup_needle");
    query.transcript_only = true;
    let transcript = run_search(&recall, query).await;
    assert_no_gaps(&transcript);
    assert_eq!(
        hit_keys(&transcript),
        BTreeSet::from([("ma_dedup".to_string(), "t-dedup".to_string())])
    );

    let mut query = query_for("assistant_only_needle");
    query.transcript_only = true;
    let transcript_assistant = run_search(&recall, query).await;
    assert_no_gaps(&transcript_assistant);
    assert_eq!(
        hit_keys(&transcript_assistant),
        BTreeSet::from([("ma_dedup".to_string(), "t-dedup".to_string())])
    );
    assert_eq!(transcript_assistant.hits.len(), 1);
    assert!(
        transcript_assistant.hits[0]
            .anchor
            .body
            .contains("assistant_only_needle"),
        "transcript_only must not hide assistant rows"
    );
    drop(recall);
    fx.finish().await;
}

#[tokio::test]
async fn fixed_point_limit_returns_ranked_prefix() {
    let fx = Fixture::open().await;
    fx.create_session("ma_l1", 1_000).await;
    fx.create_session("ma_l2", 1_100).await;
    fx.admit_user_turn("ma_l1", "t-1", "limit_marker a", 2_000)
        .await;
    fx.admit_user_turn("ma_l1", "t-2", "limit_marker longer text aaa", 2_010)
        .await;
    fx.admit_user_turn("ma_l2", "t-1", "limit_marker b", 2_020)
        .await;

    let recall = fx.recall(PREFIX);
    let (full, _) = assert_oracle(&fx, &recall, PREFIX, "limit_marker").await;
    assert_eq!(full.hits.len(), 3);
    let keys: Vec<(String, String, String)> = full
        .hits
        .iter()
        .map(|hit| {
            (
                hit.session.metadata.id.clone(),
                hit.anchor.turn_id.clone(),
                hit.anchor.message_id.clone(),
            )
        })
        .collect();
    for limit in [1usize, 2] {
        let mut query = query_for("limit_marker");
        query.limit = Some(limit);
        let batch = run_search(&recall, query).await;
        assert_no_gaps(&batch);
        assert_eq!(batch.hits.len(), limit);
        let truncated: Vec<(String, String, String)> = batch
            .hits
            .iter()
            .map(|hit| {
                (
                    hit.session.metadata.id.clone(),
                    hit.anchor.turn_id.clone(),
                    hit.anchor.message_id.clone(),
                )
            })
            .collect();
        assert_eq!(truncated, keys[..limit], "limit must truncate ranked hits");
    }
    drop(recall);
    fx.finish().await;
}

#[tokio::test]
async fn fixed_point_session_scope_and_prefix_isolation() {
    let fx = Fixture::open().await;
    fx.create_session("ma_scope", 1_000).await;
    fx.create_session("ma_other", 1_100).await;
    fx.create_session("mb_foreign", 1_200).await;
    fx.admit_user_turn("ma_scope", "t-1", "scope_marker one", 2_000)
        .await;
    fx.admit_user_turn("ma_scope", "t-2", "scope_marker two", 2_010)
        .await;
    fx.admit_user_turn("ma_other", "t-1", "scope_marker three", 2_020)
        .await;
    fx.admit_user_turn("mb_foreign", "t-1", "scope_marker foreign", 2_030)
        .await;

    let mb_recall = fx.recall("mb_");
    let foreign = run_search(&mb_recall, query_for("scope_marker")).await;
    assert_no_gaps(&foreign);
    assert_eq!(
        hit_keys(&foreign),
        BTreeSet::from([("mb_foreign".to_string(), "t-1".to_string())]),
        "foreign prefix session must be indexed and searchable through its own store"
    );

    let recall = fx.recall(PREFIX);
    let (unscoped, rows) = assert_oracle(&fx, &recall, PREFIX, "scope_marker").await;
    let all_expected = BTreeSet::from([
        ("ma_scope".to_string(), "t-1".to_string()),
        ("ma_scope".to_string(), "t-2".to_string()),
        ("ma_other".to_string(), "t-1".to_string()),
    ]);
    assert_eq!(hit_keys(&unscoped), all_expected);
    assert!(
        unscoped
            .hits
            .iter()
            .all(|hit| hit.session.metadata.id.starts_with(PREFIX))
    );

    let mut scoped_query = query_for("scope_marker");
    scoped_query.session_id = Some("ma_scope".into());
    let scoped = run_search(&recall, scoped_query).await;
    assert_no_gaps(&scoped);
    assert_eq!(
        hit_keys(&scoped),
        expected_turns(&rows, "scope_marker", Some("ma_scope"))
    );
    assert_eq!(
        hit_keys(&scoped),
        BTreeSet::from([
            ("ma_scope".to_string(), "t-1".to_string()),
            ("ma_scope".to_string(), "t-2".to_string()),
        ])
    );

    let mut foreign_query = query_for("scope_marker");
    foreign_query.session_id = Some("mb_foreign".into());
    let error = match recall
        .search(foreign_query, 0, 0, CancellationToken::new())
        .await
    {
        Ok(_) => panic!("foreign session query must fail"),
        Err(error) => error,
    };
    assert!(
        matches!(error, StoreError::SessionNotFound),
        "unexpected error: {error:?}"
    );
    drop(mb_recall);
    drop(recall);
    fx.finish().await;
}

#[tokio::test]
async fn fixed_point_exclude_tail_hides_only_uncovered_turn_rows() {
    let fx = Fixture::open().await;
    fx.create_session("ma_excl", 1_000).await;
    fx.create_session("ma_othercut", 1_100).await;
    fx.admit_user_turn("ma_excl", "t-keep", "exclude_needle keep me", 2_000)
        .await;
    let (_, head, claim) = fx
        .admit_user_turn("ma_excl", "t-cut", "exclude_cut_first user line", 2_010)
        .await;
    fx.append_assistant_text(&claim, head, "exclude_cut_second assistant line", 2_100)
        .await;
    fx.admit_user_turn("ma_excl", "t-later", "exclude_later_third later", 2_200)
        .await;
    fx.admit_user_turn(
        "ma_othercut",
        "t-cut",
        "exclude_cut_second other line",
        2_210,
    )
    .await;

    let recall = fx.recall(PREFIX);
    let (base_first, rows) = assert_oracle(&fx, &recall, PREFIX, "exclude_cut_first").await;
    assert_eq!(
        hit_keys(&base_first),
        BTreeSet::from([("ma_excl".to_string(), "t-cut".to_string())])
    );
    let base_second = run_search(&recall, query_for("exclude_cut_second")).await;
    assert_no_gaps(&base_second);
    assert_eq!(
        hit_keys(&base_second),
        BTreeSet::from([
            ("ma_excl".to_string(), "t-cut".to_string()),
            ("ma_othercut".to_string(), "t-cut".to_string()),
        ])
    );
    let base_later = run_search(&recall, query_for("exclude_later_third")).await;
    assert_no_gaps(&base_later);
    assert_eq!(
        hit_keys(&base_later),
        BTreeSet::from([("ma_excl".to_string(), "t-later".to_string())])
    );

    let first_sequence = rows
        .iter()
        .find(|row| {
            row.session == "ma_excl"
                && row.turn == "t-cut"
                && row.body.contains("exclude_cut_first")
        })
        .expect("cut user row is projected")
        .sequence;
    let second_sequence = rows
        .iter()
        .find(|row| {
            row.session == "ma_excl"
                && row.turn == "t-cut"
                && row.body.contains("exclude_cut_second")
        })
        .expect("cut assistant row is projected")
        .sequence;
    let later_sequence = rows
        .iter()
        .find(|row| row.turn == "t-later" && row.body.contains("exclude_later_third"))
        .expect("later turn row is projected")
        .sequence;
    assert!(first_sequence < second_sequence);
    assert!(second_sequence < later_sequence);

    let boundary = first_sequence.saturating_sub(1);
    let hidden = run_excluded(&recall, "exclude_cut_first", "ma_excl", "t-cut", boundary).await;
    assert!(
        hidden.hits.is_empty(),
        "rows after the coverage boundary must be hidden"
    );
    let scoped = run_excluded(&recall, "exclude_cut_second", "ma_excl", "t-cut", boundary).await;
    assert_eq!(
        hit_keys(&scoped),
        BTreeSet::from([("ma_othercut".to_string(), "t-cut".to_string())]),
        "exclude must not affect another session with the same turn id"
    );
    let later = run_excluded(&recall, "exclude_later_third", "ma_excl", "t-cut", boundary).await;
    assert_eq!(
        hit_keys(&later),
        BTreeSet::from([("ma_excl".to_string(), "t-later".to_string())]),
        "exclude must not hide later turns"
    );

    let covered_first = run_excluded(
        &recall,
        "exclude_cut_first",
        "ma_excl",
        "t-cut",
        first_sequence,
    )
    .await;
    assert_eq!(
        hit_keys(&covered_first),
        BTreeSet::from([("ma_excl".to_string(), "t-cut".to_string())]),
        "row at the coverage boundary must stay visible"
    );
    let partial = run_excluded(
        &recall,
        "exclude_cut_second",
        "ma_excl",
        "t-cut",
        first_sequence,
    )
    .await;
    assert_eq!(
        hit_keys(&partial),
        BTreeSet::from([("ma_othercut".to_string(), "t-cut".to_string())]),
        "uncovered row in the same turn must still be hidden"
    );
    let covered_second = run_excluded(
        &recall,
        "exclude_cut_second",
        "ma_excl",
        "t-cut",
        second_sequence,
    )
    .await;
    assert_eq!(
        hit_keys(&covered_second),
        BTreeSet::from([
            ("ma_excl".to_string(), "t-cut".to_string()),
            ("ma_othercut".to_string(), "t-cut".to_string()),
        ])
    );
    drop(recall);
    fx.finish().await;
}

async fn executor_turn(
    fx: &Fixture,
    session: &str,
    turn: &str,
    at: u64,
    seed: u64,
) -> (RunId, DriverClaim, Head, ExternalTaskId, Vec<PendingProbe>) {
    use maka_agent_facts::{external_effects::*, tool_call::ToolSettlement, tools::ToolDefinition};

    let activation = Uuid::new_v4().to_string();
    let descriptor = blob(&json!({
        "protocol":"maka.native-executor-task",
        "source":{"executor_id":"external","package_id":"maka.agent.agent","entry_id":"external","activation":activation},
        "payload":{}
    }));
    let backend = serde_json::from_value(json!({
        "kind":"executor", "selection":{"executor":"external","settings":{}}, "descriptor":fx.empty.reference()
    })).unwrap();
    let (run, head, claim) = fx
        .admit_turn(session, turn, "executor-user-probe", at, Some(backend))
        .await;
    let task = ExternalTaskId::new();
    let operation = Uuid::new_v4();
    let key = ExternalEffectKey { task, operation };
    let definition: ToolDefinition = wire(json!({
        "name": "external-probe", "description": "fixture", "inputSchema": {"type": "object"}
    }));
    let def = blob(&definition);
    let effect: StoredExternalEffectDescriptor = wire(json!({
        "schemaVersion": SCHEMA_VERSION, "protocol": "maka.external-host-effect",
        "execution": {"sessionId": session, "turnId": turn, "runId": run},
        "key": key, "origin": {"kind": "external", "task": task, "operation": operation,
            "package_id": "maka.agent.agent", "entry_id": "external", "activation": activation},
        "operationId": format!("external:{task}:{operation}"), "name": definition.name,
        "input": {}, "definitionRef": def.reference(), "catalogDigest": fx.empty.reference().digest,
        "resources": []
    }));
    let effect = blob(&effect);
    let returned = blob(&StoredExternalReturn::Failure {
        settlement: ToolSettlement::Failed,
        diagnostic: "external-return-probe".into(),
    });
    let mut corpus = Turn::new(at);
    corpus.push(Fact::ExternalTaskPrepared {
        task,
        descriptor: descriptor.reference().clone(),
        live_workspace: true,
    });
    corpus.push(Fact::ExternalTaskAdmitted { task });
    for event in [
        ExternalEffectEvent::Prepared {
            key,
            descriptor: effect.reference().clone(),
        },
        ExternalEffectEvent::Admitted {
            key,
            approval: None,
        },
        ExternalEffectEvent::CleanupObserved {
            key,
            cleanup: OperationCleanup::Confirmed,
        },
    ] {
        corpus.push(Fact::ExternalEffect { event });
    }
    corpus.observe(
        Fact::ExternalEffect {
            event: ExternalEffectEvent::Returned {
                key,
                output: returned.reference().clone(),
                finish_turn: false,
            },
        },
        ProbeSpec::new("external-return-probe"),
    );

    let mut index = 0;
    let mut observed = |output| {
        let fact = Fact::ExternalTaskObserved {
            task,
            index,
            output,
            model_time_ms: None,
        };
        index += 1;
        fact
    };
    let start = |tool: &str| Output::ToolStart {
        tool_call_id: tool.into(),
        name: "fixture".into(),
        input: json!({}),
    };
    for tool in ["reused", "stable"] {
        corpus.push(observed(start(tool)));
    }
    let reused = ToolIdentity::Executor(run, task, "reused".into());
    let mut collision = None;
    for i in 0..6 {
        if i == 2 + seed % 3 {
            collision = Some(corpus.push(observed(start("reused"))));
        }
        for tool in ["reused", "stable"] {
            let text = format!("executor-{tool}-result-{i}");
            let probe = ProbeSpec::stage(
                text.clone(),
                ToolIdentity::Executor(run, task, tool.into()),
                2,
            );
            corpus.observe(
                observed(Output::ToolResult {
                    tool_call_id: tool.into(),
                    text,
                    is_error: false,
                    details: None,
                }),
                probe,
            );
        }
    }
    for probe in &mut corpus.probes {
        if probe
            .spec
            .stage
            .as_ref()
            .is_some_and(|(tool, _)| *tool == reused)
        {
            probe.spec.collision_at = Some(collision.unwrap());
        }
    }
    for internal in [true, false] {
        for i in 0..2 {
            let message_id = format!("stream-{internal}");
            let term = format!("stream-{internal}-{i}-probe");
            let text = format!("{term} ");
            let output = if internal {
                Output::ThinkingDelta { message_id, text }
            } else {
                Output::OutputDelta { message_id, text }
            };
            corpus.observe(
                observed(output),
                ProbeSpec {
                    internal,
                    ..ProbeSpec::new(term)
                },
            );
        }
    }
    let mut changes = corpus.changes;
    let effect_changes = changes.split_off(2);
    let head = fx
        .store
        .append(&claim, head, changes, vec![descriptor])
        .await
        .unwrap()
        .head;
    let head = fx
        .store
        .append(&claim, head, effect_changes, vec![def, effect, returned])
        .await
        .unwrap()
        .head;
    (run, claim, head, task, corpus.probes)
}

#[derive(Debug)]
struct Probe {
    id: FactId,
    seq: u64,
    at: u64,
    turn: String,
    spec: ProbeSpec,
    covered_by: Option<u64>,
    collision_at: Option<u64>,
}

impl Probe {
    fn matches(&self, term: &str, include_internal: bool) -> bool {
        self.spec.term == term
            || include_internal && self.spec.receipt_term.as_deref() == Some(term)
    }

    fn has_unique_stage_marker(&self) -> bool {
        self.spec.term.starts_with("executor-reused-result-")
            || self.spec.term.starts_with("executor-stable-result-")
            || matches!(
                self.spec.term.as_str(),
                "host-view-0" | "operation-view-2" | "business-view-2"
            )
    }

    fn matches_snapshot(&self, term: &str, cut: u64, include_internal: bool) -> bool {
        self.seq <= cut && (!self.spec.internal || include_internal) && self.spec.term == term
    }

    fn visible(&self, probes: &[Self], cut: u64, query: &SearchQuery) -> bool {
        let cut = query
            .exclude
            .as_ref()
            .filter(|tail| tail.turn_id == self.turn)
            .map_or(cut, |tail| cut.min(tail.covered_through));
        self.seq <= cut
            && self.covered_by.is_none_or(|seq| cut < seq)
            && query.since.is_none_or(|since| self.at >= since)
            && query.until.is_none_or(|until| self.at <= until)
            && (!self.spec.internal || query.include_internal)
            && (!query.transcript_only || self.spec.transcript)
            && (self.collision_at.is_some_and(|seq| seq <= cut)
                || self.spec.stage.as_ref().is_none_or(|(tool, rank)| {
                    !probes.iter().any(|other| {
                        other.seq <= cut
                            && other
                                .spec
                                .stage
                                .as_ref()
                                .is_some_and(|(other_tool, other_rank)| {
                                    other_tool == tool && (other_rank, other.seq) > (rank, self.seq)
                                })
                    })
                }))
    }
}

async fn locate_probes(
    history: &SessionHistory,
    cut: &HistoryCut,
    run: RunId,
    turn: &str,
    pending: Vec<PendingProbe>,
) -> Vec<Probe> {
    let sequence = |id| async move { history.fact_sequence(cut, run, id).await.unwrap().unwrap() };
    let mut probes = Vec::with_capacity(pending.len());
    for PendingProbe { id, at, spec } in pending {
        let covered_by = match spec.covered_by {
            Some(id) => Some(sequence(id).await),
            None => None,
        };
        let collision_at = match spec.collision_at {
            Some(id) => Some(sequence(id).await),
            None => None,
        };
        probes.push(Probe {
            id,
            seq: sequence(id).await,
            at,
            turn: turn.into(),
            spec,
            covered_by,
            collision_at,
        });
    }
    probes
}

fn expected_probes<'a>(
    probes: &'a [Probe],
    cut: &HistoryCut,
    query: &SearchQuery,
) -> Vec<&'a Probe> {
    probes
        .iter()
        .filter(|p| {
            p.matches(&query.terms[0], query.include_internal)
                && p.visible(probes, cut.through_sequence, query)
        })
        .collect()
}

async fn assert_corpus_search(recall: &RecallStore, head: &HistoryCut, probes: &[Probe]) {
    for term in ["stateDomain", "vm_bound"] {
        let batch = run_search(recall, query_for(term)).await;
        assert_no_gaps(&batch);
        assert!(batch.hits.is_empty(), "{term}");
    }
    for probe in probes {
        let tail = ExcludedTail {
            session_id: head.session.clone(),
            turn_id: probe.turn.clone(),
            covered_through: probe.seq,
        };
        for exclude in [None, Some(tail)] {
            for (include_internal, transcript_only) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let timed = probe.spec.term.starts_with("stream-")
                    || probe.spec.internal && !probe.spec.transcript;
                let since = timed.then_some(probe.at);
                let until = since;
                let query = SearchQuery {
                    session_id: Some(head.session.clone()),
                    since,
                    until,
                    exclude: exclude.clone(),
                    include_internal,
                    transcript_only,
                    ..query_for(&probe.spec.term)
                };
                let matching = expected_probes(probes, head, &query);
                let batch = recall
                    .search(query, 1, 1, CancellationToken::new())
                    .await
                    .unwrap();
                assert_no_gaps(&batch);
                let turns: BTreeSet<_> = batch
                    .hits
                    .iter()
                    .map(|hit| hit.anchor.turn_id.as_str())
                    .collect();
                assert_eq!(
                    turns,
                    matching.iter().map(|p| p.turn.as_str()).collect(),
                    "{probe:?}, exclude={}, internal={include_internal}, transcript={transcript_only}",
                    exclude.is_some()
                );
                if probe.has_unique_stage_marker() {
                    let actual: BTreeSet<_> =
                        batch.hits.iter().map(|hit| hit.anchor.fact).collect();
                    assert_eq!(actual, matching.iter().map(|p| p.id).collect(), "{probe:?}");
                }
                if !include_internal {
                    for message in batch
                        .hits
                        .iter()
                        .flat_map(|hit| std::iter::once(&hit.anchor).chain(&hit.messages))
                    {
                        assert!(
                            !message.body.contains("stateDomain")
                                && !message.body.contains("vm_bound"),
                            "{message:?}"
                        );
                    }
                }
            }
        }
    }
}

fn source_find(term: &str, case_sensitive: bool, include_internal: bool) -> SourceFind {
    SourceFind {
        after: None,
        query: term.into(),
        case_sensitive,
        whole_word: false,
        include_internal,
    }
}

async fn assert_corpus_navigation(
    recall: &RecallStore,
    cut: &HistoryCut,
    probe: &Probe,
    probes: &[Probe],
    snapshot: Option<&SourceTree>,
) {
    let stop = CancellationToken::new();
    for internal in [false, true] {
        let query = SearchQuery {
            include_internal: internal,
            ..query_for(&probe.spec.term)
        };
        let matching = expected_probes(probes, cut, &query);
        let page = recall
            .find_page(
                cut.clone(),
                Find {
                    after: None,
                    query: probe.spec.term.clone(),
                    case_sensitive: true,
                    whole_word: false,
                    include_internal: internal,
                },
                stop.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            !page.matches.is_empty(),
            !matching.is_empty(),
            "find {probe:?}, cut={}, internal={internal}",
            cut.through_sequence
        );
        if probe.has_unique_stage_marker() {
            let actual: BTreeSet<_> = page
                .matches
                .iter()
                .map(|found| {
                    let sequence = found.position.source_sequence;
                    probes
                        .iter()
                        .find(|p| p.seq == sequence)
                        .unwrap_or_else(|| panic!("unexpected find position {sequence}"))
                        .id
                })
                .collect();
            assert_eq!(actual, matching.iter().map(|p| p.id).collect(), "{probe:?}");
        }
        if let Some(tree) = snapshot {
            let page = tree
                .find_page(source_find(&probe.spec.term, true, internal), stop.clone())
                .await
                .unwrap();
            let raw: BTreeSet<_> = probes
                .iter()
                .filter(|p| p.matches_snapshot(&probe.spec.term, cut.through_sequence, internal))
                .map(|p| p.id)
                .collect();
            if probe.spec.term.starts_with("stream-") {
                assert_eq!(
                    !page.matches.is_empty(),
                    !raw.is_empty(),
                    "snapshot {probe:?}"
                );
            } else {
                let actual: BTreeSet<_> = page
                    .matches
                    .iter()
                    .map(|found| {
                        let HistoryRowAddress::Snapshot { fact, .. } = &found.position else {
                            panic!("expected canonical snapshot position: {:?}", found.position);
                        };
                        *fact
                    })
                    .collect();
                assert_eq!(actual, raw, "snapshot {probe:?}, internal={internal}");
            }
            if !internal {
                assert!(page.matches.iter().all(|found| found.field
                    != maka_agent_state::recall::Field::Receipt
                    && !found.preview.contains("stateDomain")
                    && !found.preview.contains("vm_bound")));
            }
        }
    }
    if !probe.spec.term.starts_with("stream-") && !probe.spec.term.starts_with("user-prose-") {
        let context = recall
            .context(
                cut.session.clone(),
                probe.id.to_string(),
                ContextWindow {
                    before: 1,
                    after: 1,
                },
                Some(cut.clone()),
                None,
                stop,
            )
            .await;
        if probe.visible(probes, cut.through_sequence, &query_for(&probe.spec.term)) {
            let context = context.unwrap_or_else(|e| panic!("context {probe:?}: {e}"));
            assert_eq!(context.anchor.fact, probe.id);
            assert!(context.anchor.body.contains(&probe.spec.term), "{probe:?}");
            assert!(context.messages.iter().all(|m| !m.body.is_empty()
                && !m.body.contains("stateDomain")
                && !m.body.contains("vm_bound")));
            if probe.spec.term.starts_with("model-prose-") && cut.through_sequence > probe.seq + 2 {
                assert_eq!(
                    context.messages.len(),
                    3,
                    "public neighbors around {probe:?}"
                );
                assert_eq!(
                    context.messages[2].role,
                    maka_agent_state::recall::Role::ToolCall
                );
            }
        } else {
            assert!(
                context
                    .err()
                    .is_some_and(|e| e.to_string().contains("Recall anchor not visible")),
                "{probe:?}"
            );
        }
    }
}

async fn assert_search_cut(
    recall: &RecallStore,
    cut: &HistoryCut,
    turn: &str,
    term: &str,
    expected: Option<FactId>,
) {
    let query = SearchQuery {
        session_id: Some(cut.session.clone()),
        exclude: Some(ExcludedTail {
            session_id: cut.session.clone(),
            turn_id: turn.into(),
            covered_through: cut.through_sequence,
        }),
        ..query_for(term)
    };
    let batch = run_search(recall, query).await;
    assert_no_gaps(&batch);
    let actual: Vec<_> = batch.hits.iter().map(|hit| hit.anchor.fact).collect();
    assert_eq!(
        actual.as_slice(),
        expected.as_slice(),
        "{term} at {}",
        cut.through_sequence
    );
}

#[tokio::test]
async fn generated_facts_define_recall_visibility_at_each_storage_boundary() {
    let fx = Fixture::open().await;
    let session = "ma_generated";
    let at = 1_700_000_000_000;
    let data = fx.root.data_writer().unwrap();
    let owner = serde_json::to_string(&fx.owner).unwrap();
    let db_path = fx
        ._temp
        .path()
        .join("root")
        .join(maka_event_log::root::ROOT_DATABASE);
    let recall = fx.recall(PREFIX);
    let history = SessionHistory::new(data.clone(), fx.owner.clone(), session.into());
    let stop = CancellationToken::new();
    let mut probes = Vec::new();
    let mut legacy_vm = None;
    let mut completed_probe = None;
    fx.create_session(session, at).await;
    for (i, seed) in [0, 2, 1].into_iter().enumerate() {
        let at = at + i as u64 * 100;
        let turn = format!("model-{seed}");
        let user = format!("user-prose-{seed}");
        let (run, head, claim) = fx.admit_user_turn(session, &turn, &user, at).await;
        let admission = history.capture().await.unwrap();
        let seq = admission.through_sequence;
        let id = history
            .item(&admission, seq)
            .await
            .unwrap()
            .unwrap()
            .recorded
            .id;
        probes.push(Probe {
            id,
            spec: ProbeSpec::new(user),
            seq,
            at,
            turn: turn.clone(),
            covered_by: None,
            collision_at: None,
        });
        let Corpus {
            turn: fixture,
            contents,
            receipt,
            evidenced,
            host_return,
            completed,
        } = model_turn(run, at, seed, fx.empty.reference());
        completed_probe = completed.or(completed_probe);
        assert!(receipt.to_string().contains("stateDomain"));
        let c = Connection::open(&db_path).unwrap();
        for id in evidenced {
            c.execute(
                "INSERT INTO agent_recall_legacy_evidenced(fact_id) VALUES(?)",
                [id.to_string()],
            )
            .unwrap();
        }
        drop(c);
        let head = fx
            .store
            .append(&claim, head, fixture.changes, contents)
            .await
            .unwrap()
            .head;
        let live = history.capture().await.unwrap();
        let mut turn_probes = locate_probes(&history, &live, run, &turn, fixture.probes).await;
        if let Some(index) = turn_probes.iter().position(|p| p.spec.term == "vm_bound") {
            legacy_vm = Some(turn_probes.remove(index));
        }
        let observed = turn_probes
            .iter()
            .find(|p| p.spec.stage.as_ref().is_some_and(|(_, rank)| *rank == 1))
            .unwrap();
        let historical = history.capture_at(observed.seq).await.unwrap();
        assert_corpus_navigation(&recall, &historical, observed, &turn_probes, None).await;
        assert_corpus_navigation(&recall, &live, observed, &turn_probes, None).await;
        if seed == 2 {
            let host = turn_probes.iter().find(|p| p.id == host_return).unwrap();
            let intermediate = history.capture_at(host.seq).await.unwrap();
            for (probe, expected) in [(observed, None), (host, Some(host.id))] {
                assert_search_cut(&recall, &intermediate, &turn, &probe.spec.term, expected).await;
                assert_corpus_navigation(&recall, &intermediate, probe, &turn_probes, None).await;
            }
        }
        probes.extend(turn_probes);
        fx.store
            .append(
                &claim,
                head,
                vec![Change::new(
                    Fact::RunTerminated {
                        terminal: Terminal::Failed,
                        diagnostic: None,
                    },
                    UnixMillis((at + 90) as i64),
                )],
                vec![],
            )
            .await
            .unwrap();
    }

    let (run, claim, head, task, pending) =
        executor_turn(&fx, session, "executor", at + 300, 104).await;
    let live = history.capture().await.unwrap();
    probes.extend(locate_probes(&history, &live, run, "executor", pending).await);
    let at_marker = |term| probes.iter().find(|p| p.spec.term == term).unwrap();
    let stable = at_marker("executor-stable-result-1");
    let intermediate = history.capture_at(stable.seq).await.unwrap();
    for (term, expected) in [
        ("executor-reused-result-0", None),
        (
            "executor-reused-result-1",
            Some(at_marker("executor-reused-result-1").id),
        ),
        ("executor-stable-result-1", Some(stable.id)),
    ] {
        assert_search_cut(&recall, &intermediate, "executor", term, expected).await;
        assert_corpus_navigation(&recall, &intermediate, at_marker(term), &probes, None).await;
    }
    assert_corpus_search(&recall, &live, &probes).await;
    fx.store
        .append(
            &claim,
            head,
            [
                Fact::ExternalTaskCleanupObserved {
                    task,
                    cleanup: OperationCleanup::Confirmed,
                },
                Fact::ExternalTaskClosed {
                    task,
                    outcome: Terminal::Failed,
                    diagnostic: None,
                    final_message: None,
                },
                Fact::RunTerminated {
                    terminal: Terminal::Failed,
                    diagnostic: None,
                },
            ]
            .into_iter()
            .zip(387..)
            .map(|(fact, offset)| Change::new(fact, UnixMillis((at + offset) as i64)))
            .collect(),
            vec![],
        )
        .await
        .unwrap();
    let head = history.capture().await.unwrap();
    assert!(fx.representation(PREFIX).await.block_rows > 0);
    for rebuild in [false, true] {
        if rebuild {
            recall.rebuild(session.into()).await.unwrap();
            probes.push(legacy_vm.take().unwrap());
        }
        assert_corpus_search(&recall, &head, &probes).await;
        for probe in &probes {
            let cut = history.capture_at(probe.seq).await.unwrap();
            for cut in [&cut, &head] {
                assert_corpus_navigation(&recall, cut, probe, &probes, None).await;
            }
        }
    }
    assert!(matches!(
        freeze_session(&data, owner.clone(), session.into(), at + 40 * 86_400_000)
            .await
            .unwrap(),
        FreezeOutcome::Frozen { .. }
    ));
    assert_corpus_search(&recall, &head, &probes).await;
    {
        let c = Connection::open(&db_path).unwrap();
        assert!(is_archived_sync(&c, &owner, session).unwrap());
        assert!(
            !c.query_row(
                "SELECT recall_slimmed FROM agent_session_archives WHERE session=?",
                [session],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
    }
    let guard = fx
        .root
        .session(session)
        .await
        .unwrap()
        .revision_guard(&data, 1)
        .unwrap();
    let fork = history
        .capture_fork_snapshot(SnapshotId::new(), ForkPosition::End, guard, stop.clone())
        .await
        .unwrap();
    let tree = SourceTree::snapshot(fork.snapshot()).await.unwrap();
    for probe in &probes {
        assert_corpus_navigation(&recall, &head, probe, &probes, Some(&tree)).await;
    }
    for query in ["stateDomain", "vm_bound"] {
        let page = tree
            .find_page(source_find(query, false, false), stop.clone())
            .await
            .unwrap();
        assert!(page.matches.is_empty(), "{query}");
    }
    let completed = probes
        .iter()
        .find(|p| Some(p.id) == completed_probe)
        .unwrap();
    let cut = history.capture_at(completed.seq).await.unwrap();
    let historical = history
        .capture_snapshot(
            CaptureRequest {
                id: SnapshotId::new(),
                cut: cut.clone(),
            },
            stop,
        )
        .await
        .unwrap();
    let tree = SourceTree::snapshot(&historical).await.unwrap();
    assert_corpus_navigation(&recall, &cut, completed, &probes, Some(&tree)).await;
    fx.finish().await;
}
