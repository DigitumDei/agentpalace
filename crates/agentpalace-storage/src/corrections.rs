//! Correction, supersession and retraction of ordinary drawers (issue #156, storage layer).
//!
//! A **target** is a drawer being corrected, a **replacement** is the drawer holding the current
//! account, and a **correction record** links them. Records live in two SQLite tables,
//! `drawer_corrections` (one row per correction or withdrawal) and `drawer_correction_targets`
//! (one row per target, pinning the target body's content hash). The accepted design is
//! `docs/design/156-correction-supersession.md`; the layout is described in
//! `docs/Mined-Storage.md`.
//!
//! # Write path
//!
//! A correction is written in two calls on [`StorageEngine`]:
//!
//! 1. [`StorageEngine::begin_correction`] validates the request, answers a retry from the
//!    idempotency key, checks the targets in LanceDB, and inserts the record `pending` with the
//!    replacement's drawer ID pinned. The head and cycle checks run in the inserting transaction.
//! 2. [`StorageEngine::complete_correction`] writes the replacement drawer to LanceDB under its
//!    own ingest run, then, in one SQLite transaction, re-runs the head and cycle checks against
//!    committed records only, commits the ingest run, marks the record `committed` with the next
//!    `commit_seq`, and appends the `drawer_corrected` change event. Rejected at that point, the
//!    record and its replacement drawer are removed.
//!
//! [`StorageEngine::withdraw_correction`] appends a committed withdrawal row in one transaction;
//! nothing in LanceDB changes and the withdrawn correction's replacement stays an ordinary drawer.
//!
//! Pending rows are invisible to every read here except the idempotency lookup. A pending row
//! older than the engine's stale cutoff is deleted when the palace is opened; its uncommitted
//! replacement is then pruned by the existing stale-ingest-run rule (see `engine.rs`).
//!
//! # Attribution
//!
//! This work is motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing
//! of Long-Horizon Multi-Agent Systems*, arXiv:2609.17320v1 (2026), Section 5.1.2, which reports
//! continued reliance on a false claim after a public correction. The schema and API in this
//! module are this project's design; the authors did not propose them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter};
use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};

use crate::engine::StorageEngine;
use crate::error::{Result, StorageError};
use crate::sqlite::{
    ChangeEvent, IngestManifestStore, SqliteOperationalStore, append_event_in,
    decode_optional_date, decode_time, encode_date, encode_lease_time, mark_run_committed_in,
};
use crate::types::{
    DrawerFilter, DrawerStore, DuplicateStrategy, IngestCommitRequest, IngestManifestEntry,
    IngestRunStatus,
};
use agentpalace_core::{AgentAttribution, AgentName, DrawerId, OwnerIdentity, RoomId, WingId};

/// Most targets one correction may name.
pub const MAX_CORRECTION_TARGETS: usize = 32;
/// Longest accepted reason, in bytes, after trimming.
pub const MAX_CORRECTION_REASON_BYTES: usize = 1024;
/// Longest accepted `operation_id`, in bytes.
pub const MAX_CORRECTION_OPERATION_ID_BYTES: usize = 256;
/// Most links [`DrawerCorrectionStore::correction_chains`] follows from one drawer.
pub const MAX_CORRECTION_CHAIN_STEPS: usize = 16;
/// `DrawerRecord::ingest_mode` values a correction may target (decision 7b): authored and diary
/// drawers. Anything else is mined or imported and is refused.
pub const CORRECTABLE_INGEST_MODES: &[&str] = &["mcp", "federation_write", "diary"];
/// Change-log event type appended when a correction commits.
pub const EVENT_DRAWER_CORRECTED: &str = "drawer_corrected";
/// Change-log event type appended when a correction is withdrawn.
pub const EVENT_DRAWER_CORRECTION_WITHDRAWN: &str = "drawer_correction_withdrawn";

/// How long a writing transaction waits for the SQLite write lock before failing.
const WRITE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(5_000);
/// IDs per `IN (...)` list, well under SQLite's bound-parameter limit.
const ID_CHUNK: usize = 400;
/// Columns of `drawer_corrections`, in the order [`decode_record`] reads them.
const RECORD_COLUMNS: &str = "correction_id, action, kind, wing, room, replacement_id, \
     replacement_content_hash, withdraws_id, reason, valid_to, actor_json, idempotency_scope, \
     operation_id, request_hash, state, commit_seq, ingest_run_id, created_at, recorded_at";
/// Predicate for a committed, unwithdrawn `correct` row aliased `c`.
const LIVE_CORRECTION: &str = "c.state = 'committed' AND c.action = 'correct' AND NOT EXISTS (
         SELECT 1 FROM drawer_corrections w
         WHERE w.withdraws_id = c.correction_id AND w.state = 'committed')";

/// What a correction says about its targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionKind {
    /// The target was true when filed; the world changed. Takes a replacement and may take
    /// `valid_to`.
    Superseded,
    /// The target was false from the start. Takes a replacement, no `valid_to`.
    Corrected,
    /// The target is withdrawn with no replacement and no `valid_to`.
    Retracted,
}

impl CorrectionKind {
    /// Stable SQLite and wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Superseded => "superseded",
            Self::Corrected => "corrected",
            Self::Retracted => "retracted",
        }
    }

    /// Parse the stable spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "superseded" => Some(Self::Superseded),
            "corrected" => Some(Self::Corrected),
            "retracted" => Some(Self::Retracted),
            _ => None,
        }
    }
}

/// Whether a stored row is a correction or the withdrawal of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionAction {
    /// A correction of one or more targets.
    Correct,
    /// The withdrawal of an earlier correction (`withdraws_id`).
    Withdraw,
}

impl CorrectionAction {
    /// Stable SQLite spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Correct => "correct",
            Self::Withdraw => "withdraw",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "correct" => Some(Self::Correct),
            "withdraw" => Some(Self::Withdraw),
            _ => None,
        }
    }
}

/// Lifecycle state of a stored row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionState {
    /// Inserted by [`StorageEngine::begin_correction`] and not yet committed. Invisible to every
    /// read except the idempotency lookup.
    Pending,
    /// Committed with a `commit_seq`; never updated or deleted again.
    Committed,
}

impl CorrectionState {
    /// Stable SQLite spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Committed => "committed",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "committed" => Some(Self::Committed),
            _ => None,
        }
    }
}

/// Who made a correction or withdrawal: the three attribution parts of a provenance history
/// entry (format 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectionActor {
    /// Authenticated owner, local interface, or explicit unknown.
    pub owner: OwnerIdentity,
    /// Caller-asserted agent or harness, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentAttribution>,
    /// Credential identity authenticated by the transport (for example a token name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<AgentName>,
}

/// The idempotency scope of an actor: the namespace in which its `operation_id`s are unique.
///
/// - an authenticated owner: `owner:<owner id>`, shared by every agent of that owner;
/// - the local interface: `local:agent:<asserted agent name>`, or `local:` without one, so two
///   local agents using the same `operation_id` cannot collide;
/// - an unknown owner: `unknown:credential:<name>` when a credential is present, else
///   `unknown:agent:<asserted agent name>`, else `unknown:`.
pub fn correction_idempotency_scope(actor: &CorrectionActor) -> String {
    let agent = actor.agent.as_ref().map(|agent| agent.agent_name.as_str());
    match &actor.owner {
        OwnerIdentity::Authenticated(owner) => format!("owner:{}", owner.id.as_str()),
        OwnerIdentity::Local => match agent {
            Some(name) => format!("local:agent:{name}"),
            None => "local:".to_owned(),
        },
        OwnerIdentity::Unknown => match (&actor.credential, agent) {
            (Some(credential), _) => format!("unknown:credential:{}", credential.as_str()),
            (None, Some(name)) => format!("unknown:agent:{name}"),
            (None, None) => "unknown:".to_owned(),
        },
    }
}

/// The replacement a caller proposes in [`NewCorrection`]. The drawer itself is written by
/// [`StorageEngine::complete_correction`]; storage pins its ID when the record is inserted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedReplacement {
    /// The ID the caller built for the replacement. On a [`BeginCorrection::Resume`] the caller
    /// must use the record's pinned `replacement_id` instead.
    pub drawer_id: DrawerId,
    /// The replacement's room; it is the record's `room`.
    pub room: RoomId,
    /// The replacement body's content hash.
    pub content_hash: String,
}

/// Input to [`StorageEngine::begin_correction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCorrection {
    /// What the correction says.
    pub kind: CorrectionKind,
    /// The wing of every target and of the replacement.
    pub wing: WingId,
    /// 1 to [`MAX_CORRECTION_TARGETS`] distinct drawer IDs, kept in this order.
    pub targets: Vec<DrawerId>,
    /// For each target the caller believes is already corrected, the correction ID it believes
    /// is the target's head. A headless target takes no entry.
    pub expected_heads: BTreeMap<DrawerId, String>,
    /// Required for `superseded` and `corrected`, refused for `retracted`.
    pub replacement: Option<ProposedReplacement>,
    /// Why; required after trimming, at most [`MAX_CORRECTION_REASON_BYTES`]. Stored trimmed.
    pub reason: String,
    /// When the target stopped being true; `superseded` only.
    pub valid_to: Option<Date>,
    /// Who is correcting.
    pub actor: CorrectionActor,
    /// The caller's idempotency key, unique within the actor's scope.
    pub operation_id: String,
    /// The ID to store the record under, instead of a generated one. Used by federation
    /// replication (`write: both`) so both palaces hold one correction under one ID. Must have
    /// the form storage generates (see [`is_valid_correction_id`]); refused with
    /// [`CorrectionRejection::CorrectionIdTaken`] when another request already uses it. `None`
    /// for every ordinary caller.
    pub correction_id: Option<String>,
}

/// Input to [`StorageEngine::withdraw_correction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWithdrawal {
    /// The committed correction to withdraw.
    pub correction_id: String,
    /// The wing the caller is writing to; must be the correction's wing.
    pub wing: WingId,
    /// Why; same rules as [`NewCorrection::reason`].
    pub reason: String,
    /// Who is withdrawing.
    pub actor: CorrectionActor,
    /// The caller's idempotency key, unique within the actor's scope.
    pub operation_id: String,
    /// The ID to store the withdrawal row under; same rules as
    /// [`NewCorrection::correction_id`].
    pub withdrawal_id: Option<String>,
}

/// Whether `id` has the form storage generates for correction and withdrawal IDs: `corr_`
/// followed by 32 lowercase hexadecimal digits.
pub fn is_valid_correction_id(id: &str) -> bool {
    id.strip_prefix("corr_").is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// One target row of a correction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectionTarget {
    /// The corrected drawer.
    pub target_id: DrawerId,
    /// The target body's content hash when the correction was begun. The correction applies
    /// only to that body.
    pub content_hash: String,
    /// The head the caller named for this target, if any.
    pub expected_head: Option<String>,
    /// Position in the request's target list, from 0.
    pub position: u32,
}

/// A stored correction or withdrawal row.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionRecord {
    /// `corr_<uuid>`.
    pub correction_id: String,
    /// Correction or withdrawal.
    pub action: CorrectionAction,
    /// The kind; `None` on a withdrawal.
    pub kind: Option<CorrectionKind>,
    /// The wing of the targets and replacement.
    pub wing: WingId,
    /// The replacement's room, else the first target's.
    pub room: RoomId,
    /// The pinned replacement drawer ID; `None` for a retraction or withdrawal.
    pub replacement_id: Option<DrawerId>,
    /// The replacement body's content hash, with `replacement_id`.
    pub replacement_content_hash: Option<String>,
    /// On a withdrawal, the correction it withdraws.
    pub withdraws_id: Option<String>,
    /// Why, trimmed.
    pub reason: String,
    /// When a superseded target stopped being true.
    pub valid_to: Option<Date>,
    /// Who wrote the row.
    pub actor: CorrectionActor,
    /// See [`correction_idempotency_scope`].
    pub idempotency_scope: String,
    /// The caller's idempotency key.
    pub operation_id: String,
    /// Hash of the request fields a retry must repeat.
    pub request_hash: String,
    /// Pending or committed.
    pub state: CorrectionState,
    /// Commit order across corrections and withdrawals; `None` while pending.
    pub commit_seq: Option<i64>,
    /// The ingest run that committed the replacement; `None` without one or while pending.
    pub ingest_run_id: Option<i64>,
    /// When the row was inserted.
    pub created_at: OffsetDateTime,
    /// When the row committed (server-set).
    pub recorded_at: Option<OffsetDateTime>,
    /// Target rows in request order; empty on a withdrawal.
    pub targets: Vec<CorrectionTarget>,
    /// The committed withdrawal of this correction, if any. Filled on committed corrections
    /// returned by the reads and by [`StorageEngine::complete_correction`]; always `None` on a
    /// withdrawal row and on a head (a head is unwithdrawn by definition).
    pub withdrawal: Option<Box<CorrectionRecord>>,
}

/// A target whose `expected_heads` entry does not match its committed head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadMismatch {
    /// The target.
    pub target_id: DrawerId,
    /// What the caller named (`None`: no entry, meaning "not corrected").
    pub expected: Option<String>,
    /// The target's actual head (`None`: not corrected).
    pub actual: Option<String>,
}

/// A target whose `ingest_mode` cannot be corrected (decision 7b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotCorrectableTarget {
    /// The target.
    pub target_id: DrawerId,
    /// Its stored ingest mode.
    pub ingest_mode: String,
}

/// A target stored in a different wing from the request's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetWing {
    /// The target.
    pub target_id: DrawerId,
    /// The wing it is stored in.
    pub wing: WingId,
}

/// An expected refusal. Nothing is stored when a write is rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CorrectionRejection {
    /// A missing, extra or wrong `expected_heads` entry. Lists every mismatching target.
    #[error("expected heads do not match: {mismatches:?}")]
    HeadMismatch {
        /// Each mismatching target with what was expected and its actual head.
        mismatches: Vec<HeadMismatch>,
    },
    /// The replacement already leads, through committed corrections, back to a target.
    #[error("correction would create a cycle: `{replacement_id}` leads back to `{target_id}`")]
    Cycle {
        /// The proposed or pinned replacement.
        replacement_id: DrawerId,
        /// The target it leads back to.
        target_id: DrawerId,
    },
    /// Targets that do not exist in this palace. Federation needs this told apart: a replicated
    /// correction can arrive before the add that creates its target.
    #[error("targets missing: {target_ids:?}")]
    TargetsMissing {
        /// The missing IDs.
        target_ids: Vec<DrawerId>,
    },
    /// Targets that are mined or imported, not authored or diary drawers.
    #[error("targets cannot be corrected: {targets:?}")]
    TargetNotCorrectable {
        /// The refused targets.
        targets: Vec<NotCorrectableTarget>,
    },
    /// Targets stored in another wing.
    #[error("targets are in another wing: {targets:?}")]
    TargetInAnotherWing {
        /// The refused targets and their wings.
        targets: Vec<TargetWing>,
    },
    /// The proposed replacement ID is already a drawer or pinned by another correction.
    #[error("replacement drawer `{drawer_id}` already exists")]
    ReplacementExists {
        /// The proposed ID.
        drawer_id: DrawerId,
    },
    /// At completion, the pinned replacement ID already holds a drawer with a different
    /// content hash. Nothing was written or deleted and the correction stays pending.
    #[error("replacement drawer `{drawer_id}` holds another body (content hash `{content_hash}`)")]
    ReplacementIdTaken {
        /// The pinned ID.
        drawer_id: DrawerId,
        /// The stored drawer's content hash.
        content_hash: String,
    },
    /// The idempotency key was used before with a different request.
    #[error("operation `{operation_id}` was already used with a different request")]
    OperationReused {
        /// The actor's scope.
        idempotency_scope: String,
        /// The reused key.
        operation_id: String,
    },
    /// No such correction: never begun, rejected, or (for a pending one) reaped as stale.
    #[error("correction `{correction_id}` not found")]
    CorrectionNotFound {
        /// The requested ID.
        correction_id: String,
    },
    /// A withdrawal named a correction in another wing.
    #[error("correction `{correction_id}` is in wing `{wing}`")]
    CorrectionInAnotherWing {
        /// The correction.
        correction_id: String,
        /// Its wing.
        wing: WingId,
    },
    /// The correction already has a committed withdrawal.
    #[error("correction `{correction_id}` was already withdrawn by `{withdrawal_id}`")]
    AlreadyWithdrawn {
        /// The correction.
        correction_id: String,
        /// The withdrawal that withdrew it.
        withdrawal_id: String,
    },
    /// A caller-supplied record ID ([`NewCorrection::correction_id`] or
    /// [`NewWithdrawal::withdrawal_id`]) already names a row stored for a different request.
    #[error("correction ID `{correction_id}` is already used by another request")]
    CorrectionIdTaken {
        /// The supplied ID.
        correction_id: String,
    },
    /// The request breaks a kind, replacement, `valid_to`, bound or shape rule.
    #[error("invalid correction request: {message}")]
    InvalidInput {
        /// What is wrong.
        message: String,
    },
}

/// Outcome of [`StorageEngine::begin_correction`].
#[derive(Debug, Clone, PartialEq)]
pub enum BeginCorrection {
    /// A pending record was inserted. Build the replacement with the pinned ID and call
    /// [`StorageEngine::complete_correction`].
    Fresh(CorrectionRecord),
    /// The same request is pending from an earlier attempt. Build the replacement with the
    /// record's pinned `replacement_id` (not a new ID) and call
    /// [`StorageEngine::complete_correction`].
    Resume(CorrectionRecord),
    /// The same request already committed; nothing was written.
    Replay(CorrectionRecord),
    /// Refused; nothing was written.
    Rejected(CorrectionRejection),
}

/// Outcome of [`StorageEngine::complete_correction`].
// Returned once per write and never held in bulk, so boxing the record buys nothing; the
// sibling outcome enums carry the same unboxed record.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum CompleteCorrection {
    /// The record is committed (now, or by an earlier or concurrent call).
    Committed(CorrectionRecord),
    /// Refused. When refused by the commit-time checks the pending record and its replacement
    /// drawer were removed; [`CorrectionRejection::CorrectionNotFound`] means there is no such
    /// pending record (for example it was reaped as stale).
    Rejected(CorrectionRejection),
}

/// Outcome of [`StorageEngine::withdraw_correction`].
#[derive(Debug, Clone, PartialEq)]
pub enum WithdrawCorrection {
    /// The withdrawal committed.
    Committed(CorrectionRecord),
    /// The same request already committed; nothing was written.
    Replay(CorrectionRecord),
    /// Refused; nothing was written.
    Rejected(CorrectionRejection),
}

/// A drawer's head and the content hash its target row pinned for that drawer.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionHead {
    /// The head: the committed, unwithdrawn correction naming the drawer with the highest
    /// `commit_seq`.
    pub correction: CorrectionRecord,
    /// The drawer body's content hash pinned by that correction.
    pub target_content_hash: String,
}

/// One step of a chain: a drawer and its head.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionLink {
    /// The head of `target_id`.
    pub correction: CorrectionRecord,
    /// The drawer this step starts from.
    pub target_id: DrawerId,
    /// The body hash `correction` pinned for `target_id`.
    pub target_content_hash: String,
}

/// How a chain ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorrectionChainEnd {
    /// At a drawer with no head: the current account.
    Current(DrawerId),
    /// At a retraction (the last link's correction).
    Retracted,
    /// After [`MAX_CORRECTION_CHAIN_STEPS`] links, at a drawer that still has a head.
    Truncated {
        /// The drawer the walk stopped at.
        next: DrawerId,
    },
}

/// The chain from a corrected drawer through replacements. Storage does not read drawer bodies;
/// the caller compares each link's pinned hash with the stored body.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionChain {
    /// At least one link.
    pub links: Vec<CorrectionLink>,
    /// How the walk ended.
    pub end: CorrectionChainEnd,
}

/// Everything committed about one drawer, for exact-ID reads.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CorrectionHistory {
    /// Every committed correction naming the drawer as a target, in commit order, each with its
    /// withdrawal if any.
    pub corrections: Vec<CorrectionRecord>,
    /// The committed correction whose replacement is this drawer, if any.
    pub introduced_by: Option<CorrectionRecord>,
}

/// Read access to correction records. Every method reads committed rows only, in one read
/// transaction, except [`Self::reap_stale_pending_corrections`].
pub trait DrawerCorrectionStore {
    /// A committed correction or withdrawal by ID.
    fn get_correction(&self, correction_id: &str) -> Result<Option<CorrectionRecord>>;
    /// The head of each listed drawer that has one, batched over one connection.
    fn correction_heads(
        &self,
        drawer_ids: &[DrawerId],
    ) -> Result<BTreeMap<DrawerId, CorrectionHead>>;
    /// For each listed drawer that has a head, the chain through replacements, at most
    /// [`MAX_CORRECTION_CHAIN_STEPS`] links.
    fn correction_chains(
        &self,
        drawer_ids: &[DrawerId],
    ) -> Result<BTreeMap<DrawerId, CorrectionChain>>;
    /// Committed corrections naming `drawer_id`, and the one that introduced it.
    fn correction_history(&self, drawer_id: &DrawerId) -> Result<CorrectionHistory>;
    /// Delete pending rows created before `older_than`. Returns how many were deleted. Their
    /// uncommitted replacement drawers are left to the stale-ingest-run pruning.
    fn reap_stale_pending_corrections(&self, older_than: OffsetDateTime) -> Result<usize>;
}

impl DrawerCorrectionStore for SqliteOperationalStore {
    fn get_correction(&self, correction_id: &str) -> Result<Option<CorrectionRecord>> {
        let mut connection = self.open_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let record = record_by_id(&transaction, correction_id, true)?;
        transaction.commit()?;
        Ok(record)
    }

    fn correction_heads(
        &self,
        drawer_ids: &[DrawerId],
    ) -> Result<BTreeMap<DrawerId, CorrectionHead>> {
        let mut connection = self.open_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let heads = committed_heads(&transaction, drawer_ids)?;
        let ids = heads.values().map(|(id, _)| id.clone()).collect::<Vec<_>>();
        let records = load_records(&transaction, &ids, true)?;
        transaction.commit()?;
        let mut result = BTreeMap::new();
        for (drawer_id, (correction_id, hash)) in heads {
            let correction = records.get(&correction_id).cloned().ok_or_else(|| {
                StorageError::Invariant(format!("head `{correction_id}` vanished"))
            })?;
            result.insert(drawer_id, CorrectionHead { correction, target_content_hash: hash });
        }
        Ok(result)
    }

    fn correction_chains(
        &self,
        drawer_ids: &[DrawerId],
    ) -> Result<BTreeMap<DrawerId, CorrectionChain>> {
        let mut connection = self.open_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let chains = walk_chains(&transaction, drawer_ids)?;
        transaction.commit()?;
        Ok(chains)
    }

    fn correction_history(&self, drawer_id: &DrawerId) -> Result<CorrectionHistory> {
        let mut connection = self.open_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let ids = {
            let mut statement = transaction.prepare(
                "SELECT c.correction_id FROM drawer_correction_targets t
                 JOIN drawer_corrections c ON c.correction_id = t.correction_id
                 WHERE t.target_id = ?1 AND c.state = 'committed' AND c.action = 'correct'
                 ORDER BY c.commit_seq ASC",
            )?;
            statement
                .query_map([drawer_id.as_str()], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let introduced_id: Option<String> = transaction
            .query_row(
                "SELECT correction_id FROM drawer_corrections
                 WHERE replacement_id = ?1 AND state = 'committed'",
                [drawer_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let mut all_ids = ids.clone();
        all_ids.extend(introduced_id.iter().cloned());
        let mut records = load_records(&transaction, &all_ids, true)?;
        transaction.commit()?;
        let corrections =
            ids.iter()
                .map(|id| {
                    records.get(id).cloned().ok_or_else(|| {
                        StorageError::Invariant(format!("correction `{id}` vanished"))
                    })
                })
                .collect::<Result<Vec<_>>>()?;
        let introduced_by = introduced_id.and_then(|id| records.remove(&id));
        Ok(CorrectionHistory { corrections, introduced_by })
    }

    fn reap_stale_pending_corrections(&self, older_than: OffsetDateTime) -> Result<usize> {
        let connection = self.open_connection()?;
        connection.busy_timeout(WRITE_BUSY_TIMEOUT)?;
        // Both sides use the fixed-width encoding, so text order is time order.
        let deleted = connection.execute(
            "DELETE FROM drawer_corrections WHERE state = 'pending' AND created_at < ?1",
            [encode_lease_time(older_than)],
        )?;
        Ok(deleted)
    }
}

impl StorageEngine {
    /// Begin a correction: validate, answer a retry, check the targets, and insert the record
    /// `pending` with the replacement ID pinned.
    ///
    /// Order: input validation; the idempotency lookup (a retry of a pending or committed
    /// request returns [`BeginCorrection::Resume`] or [`BeginCorrection::Replay`] without the
    /// checks below); the targets are read from LanceDB in every view, and each must exist, be
    /// in the request's wing and be correctable, and the proposed replacement ID must not
    /// exist; then one `BEGIN IMMEDIATE` transaction repeats the idempotency lookup, checks
    /// `expected_heads` against committed heads, checks for a cycle, and inserts the record
    /// and its target rows. Every rejection stores nothing.
    pub async fn begin_correction(&self, request: &NewCorrection) -> Result<BeginCorrection> {
        let reason = request.reason.trim().to_owned();
        if let Err(message) = validate_new_correction(request, &reason) {
            return Ok(BeginCorrection::Rejected(CorrectionRejection::InvalidInput { message }));
        }
        let scope = correction_idempotency_scope(&request.actor);
        let request_hash = correction_request_hash(request, &reason)?;
        let store = self.operational_store();
        {
            let connection = store.open_connection()?;
            if let Some(outcome) = idempotent_begin(
                &connection,
                &scope,
                &request.operation_id,
                &request_hash,
                request.correction_id.as_deref(),
            )? {
                return Ok(outcome);
            }
        }

        // Targets, in every repository view.
        let found = self
            .drawer_store()
            .list_drawers(&DrawerFilter {
                ids: request.targets.clone(),
                include_all_views: true,
                ..DrawerFilter::default()
            })
            .await?;
        let by_id =
            found.into_iter().map(|drawer| (drawer.id.clone(), drawer)).collect::<HashMap<_, _>>();
        let missing = request
            .targets
            .iter()
            .filter(|id| !by_id.contains_key(*id))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Ok(BeginCorrection::Rejected(CorrectionRejection::TargetsMissing {
                target_ids: missing,
            }));
        }
        let mut targets = Vec::with_capacity(request.targets.len());
        let mut wrong_wing = Vec::new();
        let mut not_correctable = Vec::new();
        for id in &request.targets {
            let Some(drawer) = by_id.get(id) else {
                return Err(StorageError::Invariant(format!("target `{id}` vanished")));
            };
            if drawer.wing != request.wing {
                wrong_wing.push(TargetWing { target_id: id.clone(), wing: drawer.wing.clone() });
            }
            if !CORRECTABLE_INGEST_MODES.contains(&drawer.ingest_mode.as_str()) {
                not_correctable.push(NotCorrectableTarget {
                    target_id: id.clone(),
                    ingest_mode: drawer.ingest_mode.clone(),
                });
            }
            targets.push((id.clone(), drawer.content_hash.clone(), drawer.room.clone()));
        }
        if !wrong_wing.is_empty() {
            return Ok(BeginCorrection::Rejected(CorrectionRejection::TargetInAnotherWing {
                targets: wrong_wing,
            }));
        }
        if !not_correctable.is_empty() {
            return Ok(BeginCorrection::Rejected(CorrectionRejection::TargetNotCorrectable {
                targets: not_correctable,
            }));
        }
        if let Some(replacement) = &request.replacement {
            let existing = self
                .drawer_store()
                .existing_ids(std::slice::from_ref(&replacement.drawer_id))
                .await?;
            if !existing.is_empty() {
                return Ok(BeginCorrection::Rejected(CorrectionRejection::ReplacementExists {
                    drawer_id: replacement.drawer_id.clone(),
                }));
            }
        }

        let room = match &request.replacement {
            Some(replacement) => replacement.room.clone(),
            None => targets
                .first()
                .map(|(_, _, room)| room.clone())
                .ok_or_else(|| StorageError::Invariant("validated request has no target".into()))?,
        };
        insert_pending_correction(
            store,
            &PendingInsert {
                request,
                reason: &reason,
                scope: &scope,
                request_hash: &request_hash,
                room: &room,
                targets: &targets,
            },
        )
    }

    /// Complete a pending correction: write its replacement drawer, then commit the record, the
    /// replacement's ingest run and the `drawer_corrected` change event in one transaction.
    ///
    /// `replacement` must be present exactly when the record has a `replacement_id`, hold
    /// exactly that one drawer, in the record's wing and room, with the pinned content hash.
    /// A committed record is returned unchanged without writing anything. Otherwise the write
    /// never deletes or rewrites a row: see [`Self::write_replacement`]. A drawer already
    /// stored under the pinned ID with the pinned content hash (an earlier attempt's write) is
    /// reused; one with another hash is refused with
    /// [`CorrectionRejection::ReplacementIdTaken`], untouched, and the record stays pending.
    ///
    /// On a LanceDB write error the record and the replacement's run both stay pending and the
    /// error is returned: a retry creates its own run, and if nobody retries, the stale-run
    /// pruning removes whatever the failed write left. Rejected by the commit-time head or cycle check,
    /// the same transaction deletes the pending record (so "rejected" and "gone" are one step
    /// and no other attempt can commit it); only then is the replacement drawer deleted and the
    /// run marked failed. A crash part-way leaves the drawer under a still-pending run, which
    /// reconcile prunes as an interrupted ingest. If the record is already gone when the
    /// committing transaction runs (reaped as stale, or rejected by another attempt), the
    /// result is [`CorrectionRejection::CorrectionNotFound`] and the drawer is left for
    /// reconcile, never deleted here.
    pub async fn complete_correction(
        &self,
        correction_id: &str,
        replacement: Option<IngestCommitRequest>,
    ) -> Result<CompleteCorrection> {
        let store = self.operational_store();
        let record = {
            let connection = store.open_connection()?;
            record_by_id(&connection, correction_id, false)?
        };
        let Some(record) = record else {
            return Ok(CompleteCorrection::Rejected(CorrectionRejection::CorrectionNotFound {
                correction_id: correction_id.to_owned(),
            }));
        };
        if record.action != CorrectionAction::Correct {
            return Ok(CompleteCorrection::Rejected(CorrectionRejection::InvalidInput {
                message: format!("`{correction_id}` is a withdrawal, not a correction"),
            }));
        }
        if record.state == CorrectionState::Committed {
            return Ok(CompleteCorrection::Committed(record));
        }
        if let Err(message) = check_replacement_request(&record, replacement.as_ref()) {
            return Ok(CompleteCorrection::Rejected(CorrectionRejection::InvalidInput { message }));
        }

        let mut written: Option<(i64, IngestCommitRequest)> = None;
        if let Some(request) = replacement {
            match self.write_replacement(&record, &request).await? {
                ReplacementWrite::Ready { run_id } => written = Some((run_id, request)),
                ReplacementWrite::Taken { drawer_id, content_hash } => {
                    return Ok(CompleteCorrection::Rejected(
                        CorrectionRejection::ReplacementIdTaken { drawer_id, content_hash },
                    ));
                }
            }
        }

        match commit_pending_correction(store, &record, written.as_ref())? {
            CommitAttempt::Committed(committed) => Ok(CompleteCorrection::Committed(committed)),
            CommitAttempt::AlreadyCommitted(committed) => {
                // A concurrent attempt committed this record under its own run; the drawer is
                // committed through that run, so this run is only retired.
                if let Some((run_id, _)) = &written {
                    store.mark_run_failed(
                        *run_id,
                        "drawer correction committed by another attempt",
                        OffsetDateTime::now_utc(),
                    )?;
                }
                Ok(CompleteCorrection::Committed(committed))
            }
            CommitAttempt::Missing => {
                // Reaped, or rejected by another attempt, after this call loaded it. The drawer,
                // if written, is deliberately left under its pending run for reconcile to prune.
                // Do not delete it here: once the row is gone its pin on the replacement ID is
                // released, and a later correction proposing the same ID (replication pins IDs
                // across palaces) may already have written and committed that drawer. Deleting
                // it would remove a committed replacement; the stale-run pruning cannot, since
                // a committed manifest entry protects it.
                Ok(CompleteCorrection::Rejected(CorrectionRejection::CorrectionNotFound {
                    correction_id: correction_id.to_owned(),
                }))
            }
            CommitAttempt::Rejected(rejection) => {
                // The committing transaction deleted the pending row, so no other attempt can
                // commit it and this attempt's drawer belongs to nobody: delete it, then retire
                // the run. A crash before that leaves the drawer under a pending run, which
                // reconcile prunes.
                if let Some((run_id, request)) = &written {
                    let ids =
                        request.drawers.iter().map(|drawer| drawer.id.clone()).collect::<Vec<_>>();
                    self.signal_activity();
                    self.drawer_store().delete_drawers(&ids).await?;
                    store.mark_run_failed(
                        *run_id,
                        "drawer correction rejected at commit",
                        OffsetDateTime::now_utc(),
                    )?;
                }
                Ok(CompleteCorrection::Rejected(rejection))
            }
        }
    }

    /// Write (or find) a pending correction's replacement drawer under a new pending ingest run.
    ///
    /// If a drawer with the pinned ID exists with another content hash it is not this
    /// correction's: nothing is written, deleted or recorded ([`ReplacementWrite::Taken`]).
    /// Otherwise a pending run is created first, so whatever LanceDB holds afterwards is
    /// covered by a run that either commits with the correction or is pruned once stale. A
    /// drawer already stored with the pinned hash is this correction's own earlier write and is
    /// not rewritten; the commit gives it a committed manifest through this run. An absent
    /// drawer is added with [`DuplicateStrategy::Error`]; a duplicate error then means another
    /// attempt added it meanwhile, and the hash check is repeated. Two attempts that both see
    /// the ID absent in the same instant can still both add a row; that check-then-add window
    /// is how `LanceDrawerStore` behaves for every strategy.
    ///
    /// On a LanceDB error the run is left pending, never marked failed: the write may have
    /// added the row before failing (a failed `add`; index maintenance after the add no longer
    /// fails the write), and only a pending run lets reconcile prune it.
    pub(crate) async fn write_replacement(
        &self,
        record: &CorrectionRecord,
        request: &IngestCommitRequest,
    ) -> Result<ReplacementWrite> {
        let store = self.operational_store();
        let [drawer] = request.drawers.as_slice() else {
            return Err(StorageError::Invariant(
                "a correction's replacement request holds exactly one drawer".into(),
            ));
        };
        let pinned_hash = record.replacement_content_hash.as_deref();
        let existing = self.drawer_store().get_drawer(&drawer.id).await?;
        if let Some(existing) = &existing
            && pinned_hash != Some(existing.content_hash.as_str())
        {
            return Ok(ReplacementWrite::Taken {
                drawer_id: existing.id.clone(),
                content_hash: existing.content_hash.clone(),
            });
        }

        let manifests = [IngestManifestEntry {
            run_id: 0,
            drawer_id: drawer.id.clone(),
            source_file: request.source_file.clone(),
            content_hash: drawer.content_hash.clone(),
            status: IngestRunStatus::Pending,
        }];
        let run = store.create_pending_run(
            &request.ingest_kind,
            &request.source_key,
            &manifests,
            OffsetDateTime::now_utc(),
        )?;
        if existing.is_none() {
            self.signal_activity();
            match self
                .drawer_store()
                .put_drawers(std::slice::from_ref(drawer), DuplicateStrategy::Error)
                .await
            {
                Ok(()) => {}
                Err(StorageError::DuplicateDrawers(_)) => {
                    // Another attempt added it after the check above: accept it only if it is
                    // this correction's body. Either way this run stays pending.
                    match self.drawer_store().get_drawer(&drawer.id).await? {
                        Some(found) if pinned_hash == Some(found.content_hash.as_str()) => {}
                        Some(found) => {
                            return Ok(ReplacementWrite::Taken {
                                drawer_id: found.id,
                                content_hash: found.content_hash,
                            });
                        }
                        None => {
                            return Err(StorageError::Invariant(format!(
                                "replacement `{}` was reported duplicate but is absent",
                                drawer.id
                            )));
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(ReplacementWrite::Ready { run_id: run.id })
    }

    /// Withdraw a committed correction: one `BEGIN IMMEDIATE` transaction, no LanceDB write.
    ///
    /// After the idempotency lookup, the named correction must be a committed correction in the
    /// request's wing with no committed withdrawal. The withdrawal row is inserted committed and
    /// the `drawer_correction_withdrawn` event appended in the same transaction. The withdrawn
    /// correction's replacement drawer stays as an ordinary drawer, and each target's head falls
    /// back to its previous unwithdrawn correction, if any.
    pub async fn withdraw_correction(&self, request: &NewWithdrawal) -> Result<WithdrawCorrection> {
        let reason = request.reason.trim().to_owned();
        if let Err(message) = validate_new_withdrawal(request, &reason) {
            return Ok(WithdrawCorrection::Rejected(CorrectionRejection::InvalidInput { message }));
        }
        let scope = correction_idempotency_scope(&request.actor);
        let request_hash = withdrawal_request_hash(request, &reason)?;
        let store = self.operational_store();
        let mut connection = store.open_connection()?;
        connection.busy_timeout(WRITE_BUSY_TIMEOUT)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(existing) = record_by_operation(&transaction, &scope, &request.operation_id)? {
            transaction.commit()?;
            if existing.request_hash != request_hash
                || request.withdrawal_id.as_ref().is_some_and(|id| *id != existing.correction_id)
            {
                return Ok(WithdrawCorrection::Rejected(CorrectionRejection::OperationReused {
                    idempotency_scope: scope,
                    operation_id: request.operation_id.clone(),
                }));
            }
            return Ok(WithdrawCorrection::Replay(existing));
        }
        let Some(target) = record_by_id(&transaction, &request.correction_id, true)? else {
            return Ok(WithdrawCorrection::Rejected(CorrectionRejection::CorrectionNotFound {
                correction_id: request.correction_id.clone(),
            }));
        };
        if target.action != CorrectionAction::Correct {
            return Ok(WithdrawCorrection::Rejected(CorrectionRejection::InvalidInput {
                message: format!(
                    "`{}` is a withdrawal and cannot be withdrawn",
                    target.correction_id
                ),
            }));
        }
        if target.wing != request.wing {
            return Ok(WithdrawCorrection::Rejected(
                CorrectionRejection::CorrectionInAnotherWing {
                    correction_id: target.correction_id.clone(),
                    wing: target.wing.clone(),
                },
            ));
        }
        if let Some(withdrawal) = &target.withdrawal {
            return Ok(WithdrawCorrection::Rejected(CorrectionRejection::AlreadyWithdrawn {
                correction_id: target.correction_id.clone(),
                withdrawal_id: withdrawal.correction_id.clone(),
            }));
        }

        if let Some(supplied) = &request.withdrawal_id
            && correction_id_exists(&transaction, supplied)?
        {
            return Ok(WithdrawCorrection::Rejected(CorrectionRejection::CorrectionIdTaken {
                correction_id: supplied.clone(),
            }));
        }

        let now = OffsetDateTime::now_utc();
        let withdrawal_id = request.withdrawal_id.clone().unwrap_or_else(new_correction_id);
        let commit_seq = next_commit_seq(&transaction)?;
        transaction.execute(
            "INSERT INTO drawer_corrections
                 (correction_id, action, kind, wing, room, replacement_id,
                  replacement_content_hash, withdraws_id, reason, valid_to, actor_json,
                  idempotency_scope, operation_id, request_hash, state, commit_seq,
                  ingest_run_id, created_at, recorded_at)
             VALUES (?1, 'withdraw', NULL, ?2, ?3, NULL, NULL, ?4, ?5, NULL, ?6, ?7, ?8, ?9,
                     'committed', ?10, NULL, ?11, ?11)",
            params![
                withdrawal_id,
                target.wing.as_str(),
                target.room.as_str(),
                target.correction_id,
                reason,
                serde_json::to_string(&request.actor)?,
                scope,
                request.operation_id,
                request_hash,
                commit_seq,
                encode_lease_time(now),
            ],
        )?;
        let details = serde_json::json!({
            "wing": target.wing.as_str(),
            "room": target.room.as_str(),
            "correction_id": withdrawal_id,
            "withdraws": target.correction_id,
            "kind": target.kind.map(CorrectionKind::as_str),
            "targets": target.targets.iter().map(|t| t.target_id.as_str()).collect::<Vec<_>>(),
            "replacement": target.replacement_id.as_ref().map(DrawerId::as_str),
        });
        append_event_in(
            &transaction,
            &ChangeEvent {
                event_type: EVENT_DRAWER_CORRECTION_WITHDRAWN.to_owned(),
                occurred_at: now,
                entity_id: withdrawal_id.clone(),
                actor: actor_label(&request.actor),
                details_json: Some(details.to_string()),
            },
            Some(&event_operation_identity(&scope, &request.operation_id)),
        )?;
        let record = record_by_id(&transaction, &withdrawal_id, true)?
            .ok_or_else(|| StorageError::Invariant("inserted withdrawal disappeared".into()))?;
        transaction.commit()?;
        Ok(WithdrawCorrection::Committed(record))
    }
}

/// The pending insert's inputs, gathered by [`StorageEngine::begin_correction`].
struct PendingInsert<'a> {
    request: &'a NewCorrection,
    reason: &'a str,
    scope: &'a str,
    request_hash: &'a str,
    room: &'a RoomId,
    /// `(target id, content hash, room)` in request order.
    targets: &'a [(DrawerId, String, RoomId)],
}

fn insert_pending_correction(
    store: &SqliteOperationalStore,
    insert: &PendingInsert<'_>,
) -> Result<BeginCorrection> {
    let request = insert.request;
    let mut connection = store.open_connection()?;
    connection.busy_timeout(WRITE_BUSY_TIMEOUT)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(outcome) = idempotent_begin(
        &transaction,
        insert.scope,
        &request.operation_id,
        insert.request_hash,
        request.correction_id.as_deref(),
    )? {
        transaction.commit()?;
        return Ok(outcome);
    }
    if let Some(supplied) = &request.correction_id
        && correction_id_exists(&transaction, supplied)?
    {
        return Ok(BeginCorrection::Rejected(CorrectionRejection::CorrectionIdTaken {
            correction_id: supplied.clone(),
        }));
    }
    if let Some(rejection) = check_heads(&transaction, &request.targets, &request.expected_heads)? {
        return Ok(BeginCorrection::Rejected(rejection));
    }
    if let Some(replacement) = &request.replacement {
        let pinned: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM drawer_corrections WHERE replacement_id = ?1)",
            [replacement.drawer_id.as_str()],
            |row| row.get(0),
        )?;
        if pinned {
            return Ok(BeginCorrection::Rejected(CorrectionRejection::ReplacementExists {
                drawer_id: replacement.drawer_id.clone(),
            }));
        }
        if let Some(rejection) =
            check_cycle(&transaction, &request.targets, &replacement.drawer_id)?
        {
            return Ok(BeginCorrection::Rejected(rejection));
        }
    }

    let correction_id = request.correction_id.clone().unwrap_or_else(new_correction_id);
    transaction.execute(
        "INSERT INTO drawer_corrections
             (correction_id, action, kind, wing, room, replacement_id, replacement_content_hash,
              withdraws_id, reason, valid_to, actor_json, idempotency_scope, operation_id,
              request_hash, state, commit_seq, ingest_run_id, created_at, recorded_at)
         VALUES (?1, 'correct', ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9, ?10, ?11, ?12, 'pending',
                 NULL, NULL, ?13, NULL)",
        params![
            correction_id,
            request.kind.as_str(),
            request.wing.as_str(),
            insert.room.as_str(),
            request.replacement.as_ref().map(|r| r.drawer_id.as_str()),
            request.replacement.as_ref().map(|r| r.content_hash.as_str()),
            insert.reason,
            request.valid_to.map(encode_date),
            serde_json::to_string(&request.actor)?,
            insert.scope,
            request.operation_id,
            insert.request_hash,
            encode_lease_time(OffsetDateTime::now_utc()),
        ],
    )?;
    for (position, (target_id, content_hash, _)) in insert.targets.iter().enumerate() {
        transaction.execute(
            "INSERT INTO drawer_correction_targets
                 (correction_id, target_id, content_hash, expected_head, position)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                correction_id,
                target_id.as_str(),
                content_hash,
                request.expected_heads.get(target_id),
                i64::try_from(position).map_err(|_| StorageError::Invariant("position".into()))?,
            ],
        )?;
    }
    let record = record_by_id(&transaction, &correction_id, false)?
        .ok_or_else(|| StorageError::Invariant("inserted correction disappeared".into()))?;
    transaction.commit()?;
    Ok(BeginCorrection::Fresh(record))
}

/// Result of [`StorageEngine::write_replacement`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplacementWrite {
    /// The drawer is stored with the pinned hash, covered by pending run `run_id`.
    Ready {
        /// The run the commit will mark committed.
        run_id: i64,
    },
    /// The pinned ID holds a drawer with another content hash; nothing was written.
    Taken {
        /// The pinned ID.
        drawer_id: DrawerId,
        /// The stored drawer's content hash.
        content_hash: String,
    },
}

enum CommitAttempt {
    Committed(CorrectionRecord),
    AlreadyCommitted(CorrectionRecord),
    Missing,
    /// Rejected by the re-check; this attempt's transaction deleted the pending row.
    Rejected(CorrectionRejection),
}

/// The committing transaction: re-check against committed rows, commit the run, mark the record
/// committed, append the change event. All or nothing. When the re-check rejects, the same
/// transaction deletes the pending row instead and commits that.
fn commit_pending_correction(
    store: &SqliteOperationalStore,
    loaded: &CorrectionRecord,
    written: Option<&(i64, IngestCommitRequest)>,
) -> Result<CommitAttempt> {
    let mut connection = store.open_connection()?;
    connection.busy_timeout(WRITE_BUSY_TIMEOUT)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(current) = record_by_id(&transaction, &loaded.correction_id, false)? else {
        return Ok(CommitAttempt::Missing);
    };
    if current.state == CorrectionState::Committed {
        transaction.commit()?;
        return Ok(CommitAttempt::AlreadyCommitted(current));
    }
    let targets = current.targets.iter().map(|t| t.target_id.clone()).collect::<Vec<_>>();
    let expected = current
        .targets
        .iter()
        .filter_map(|t| t.expected_head.clone().map(|head| (t.target_id.clone(), head)))
        .collect::<BTreeMap<_, _>>();
    let mut rejection = check_heads(&transaction, &targets, &expected)?;
    if rejection.is_none()
        && let Some(replacement_id) = &current.replacement_id
    {
        rejection = check_cycle(&transaction, &targets, replacement_id)?;
    }
    if let Some(rejection) = rejection {
        // Rejected: delete the pending row in this same transaction, so "rejected" and "row
        // gone" are one atomic step and no other attempt can commit the row afterwards. The
        // write lock is held since the read above, so the row is still pending here.
        let deleted = transaction.execute(
            "DELETE FROM drawer_corrections WHERE correction_id = ?1 AND state = 'pending'",
            [&current.correction_id],
        )?;
        if deleted != 1 {
            return Err(StorageError::Invariant(format!(
                "pending correction `{}` changed inside its rejecting transaction",
                current.correction_id
            )));
        }
        transaction.commit()?;
        return Ok(CommitAttempt::Rejected(rejection));
    }

    let now = OffsetDateTime::now_utc();
    let run_id = match written {
        Some((run_id, request)) => {
            mark_run_committed_in(
                &transaction,
                *run_id,
                &request.source_key,
                &request.source_file,
                &request.content_hash,
                request.drawers.len(),
                now,
            )?;
            Some(*run_id)
        }
        None => None,
    };
    let commit_seq = next_commit_seq(&transaction)?;
    let updated = transaction.execute(
        "UPDATE drawer_corrections
         SET state = 'committed', commit_seq = ?2, recorded_at = ?3, ingest_run_id = ?4
         WHERE correction_id = ?1 AND state = 'pending'",
        params![current.correction_id, commit_seq, encode_lease_time(now), run_id],
    )?;
    if updated != 1 {
        return Err(StorageError::Invariant(format!(
            "pending correction `{}` changed inside its committing transaction",
            current.correction_id
        )));
    }
    let details = serde_json::json!({
        "wing": current.wing.as_str(),
        "room": current.room.as_str(),
        "kind": current.kind.map(CorrectionKind::as_str),
        "correction_id": current.correction_id,
        "targets": targets.iter().map(DrawerId::as_str).collect::<Vec<_>>(),
        "replacement": current.replacement_id.as_ref().map(DrawerId::as_str),
    });
    append_event_in(
        &transaction,
        &ChangeEvent {
            event_type: EVENT_DRAWER_CORRECTED.to_owned(),
            occurred_at: now,
            entity_id: current.correction_id.clone(),
            actor: actor_label(&current.actor),
            details_json: Some(details.to_string()),
        },
        Some(&event_operation_identity(&current.idempotency_scope, &current.operation_id)),
    )?;
    let committed = record_by_id(&transaction, &current.correction_id, false)?
        .ok_or_else(|| StorageError::Invariant("committed correction disappeared".into()))?;
    transaction.commit()?;
    Ok(CommitAttempt::Committed(committed))
}

/// Whether any row, pending or committed, is stored under `correction_id`.
fn correction_id_exists(connection: &Connection, correction_id: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM drawer_corrections WHERE correction_id = ?1)",
        [correction_id],
        |row| row.get(0),
    )?)
}

/// The idempotency lookup of a begin. A retry that names a record ID other than the one its
/// earlier attempt stored is a different request.
fn idempotent_begin(
    connection: &Connection,
    scope: &str,
    operation_id: &str,
    request_hash: &str,
    supplied_id: Option<&str>,
) -> Result<Option<BeginCorrection>> {
    let Some(existing) = record_by_operation(connection, scope, operation_id)? else {
        return Ok(None);
    };
    if existing.request_hash != request_hash
        || supplied_id.is_some_and(|id| id != existing.correction_id)
    {
        return Ok(Some(BeginCorrection::Rejected(CorrectionRejection::OperationReused {
            idempotency_scope: scope.to_owned(),
            operation_id: operation_id.to_owned(),
        })));
    }
    Ok(Some(match existing.state {
        CorrectionState::Committed => BeginCorrection::Replay(existing),
        CorrectionState::Pending => BeginCorrection::Resume(existing),
    }))
}

/// Compare every target's committed head with its `expected_heads` entry.
fn check_heads(
    connection: &Connection,
    targets: &[DrawerId],
    expected: &BTreeMap<DrawerId, String>,
) -> Result<Option<CorrectionRejection>> {
    let heads = committed_heads(connection, targets)?;
    let mismatches = targets
        .iter()
        .filter_map(|target| {
            let actual = heads.get(target).map(|(id, _)| id.clone());
            let wanted = expected.get(target).cloned();
            (actual != wanted).then(|| HeadMismatch {
                target_id: target.clone(),
                expected: wanted,
                actual,
            })
        })
        .collect::<Vec<_>>();
    Ok((!mismatches.is_empty()).then_some(CorrectionRejection::HeadMismatch { mismatches }))
}

/// Would edges `target -> replacement` close a cycle? Walks from `replacement` over every
/// committed, unwithdrawn correction's `target -> replacement` edge (not only heads, so a later
/// withdrawal cannot expose a cycle).
fn check_cycle(
    connection: &Connection,
    targets: &[DrawerId],
    replacement: &DrawerId,
) -> Result<Option<CorrectionRejection>> {
    let target_set = targets.iter().collect::<HashSet<_>>();
    if target_set.contains(replacement) {
        return Ok(Some(CorrectionRejection::Cycle {
            replacement_id: replacement.clone(),
            target_id: replacement.clone(),
        }));
    }
    let mut visited = HashSet::from([replacement.clone()]);
    let mut frontier = vec![replacement.clone()];
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for chunk in frontier.chunks(ID_CHUNK) {
            let sql = format!(
                "SELECT c.replacement_id FROM drawer_correction_targets t
                 JOIN drawer_corrections c ON c.correction_id = t.correction_id
                 WHERE t.target_id IN ({}) AND c.replacement_id IS NOT NULL AND {LIVE_CORRECTION}",
                placeholders(chunk.len())
            );
            let mut statement = connection.prepare(&sql)?;
            let rows = statement
                .query_map(params_from_iter(chunk.iter().map(DrawerId::as_str)), |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for raw in rows {
                let id = DrawerId::new(raw)?;
                if target_set.contains(&id) {
                    return Ok(Some(CorrectionRejection::Cycle {
                        replacement_id: replacement.clone(),
                        target_id: id,
                    }));
                }
                if visited.insert(id.clone()) {
                    next.push(id);
                }
            }
        }
        frontier = next;
    }
    Ok(None)
}

/// Committed heads: for each drawer with one, `(correction id, pinned content hash)`.
fn committed_heads(
    connection: &Connection,
    drawer_ids: &[DrawerId],
) -> Result<HashMap<DrawerId, (String, String)>> {
    let unique = drawer_ids.iter().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
    let mut best: HashMap<DrawerId, (i64, String, String)> = HashMap::new();
    for chunk in unique.chunks(ID_CHUNK) {
        let sql = format!(
            "SELECT t.target_id, c.correction_id, t.content_hash, c.commit_seq
             FROM drawer_correction_targets t
             JOIN drawer_corrections c ON c.correction_id = t.correction_id
             WHERE t.target_id IN ({}) AND {LIVE_CORRECTION}",
            placeholders(chunk.len())
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement
            .query_map(params_from_iter(chunk.iter().map(|id| id.as_str())), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (target, correction_id, hash, seq) in rows {
            let target = DrawerId::new(target)?;
            match best.get(&target) {
                Some((current, _, _)) if *current >= seq => {}
                _ => {
                    best.insert(target, (seq, correction_id, hash));
                }
            }
        }
    }
    Ok(best.into_iter().map(|(id, (_, correction, hash))| (id, (correction, hash))).collect())
}

/// Follow each drawer's head through replacements, batching each step's lookups.
fn walk_chains(
    connection: &Connection,
    drawer_ids: &[DrawerId],
) -> Result<BTreeMap<DrawerId, CorrectionChain>> {
    struct Walk {
        current: DrawerId,
        links: Vec<CorrectionLink>,
        end: Option<CorrectionChainEnd>,
    }
    let mut walks = drawer_ids
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| (id.clone(), Walk { current: id.clone(), links: Vec::new(), end: None }))
        .collect::<BTreeMap<_, _>>();
    let mut head_cache: HashMap<DrawerId, Option<(String, String)>> = HashMap::new();
    let mut record_cache: HashMap<String, CorrectionRecord> = HashMap::new();

    // Each round ends a walk or adds one link, so MAX + 1 rounds finish every walk.
    for _ in 0..=MAX_CORRECTION_CHAIN_STEPS {
        let need = walks
            .values()
            .filter(|walk| walk.end.is_none() && !head_cache.contains_key(&walk.current))
            .map(|walk| walk.current.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if !need.is_empty() {
            let heads = committed_heads(connection, &need)?;
            let new_ids = heads
                .values()
                .map(|(id, _)| id.clone())
                .filter(|id| !record_cache.contains_key(id))
                .collect::<Vec<_>>();
            record_cache.extend(load_records(connection, &new_ids, true)?);
            for id in need {
                let head = heads.get(&id).cloned();
                head_cache.insert(id, head);
            }
        }
        for walk in walks.values_mut().filter(|walk| walk.end.is_none()) {
            let head = head_cache.get(&walk.current).cloned().flatten();
            let Some((correction_id, hash)) = head else {
                walk.end = Some(CorrectionChainEnd::Current(walk.current.clone()));
                continue;
            };
            if walk.links.len() == MAX_CORRECTION_CHAIN_STEPS {
                walk.end = Some(CorrectionChainEnd::Truncated { next: walk.current.clone() });
                continue;
            }
            let correction = record_cache.get(&correction_id).cloned().ok_or_else(|| {
                StorageError::Invariant(format!("head `{correction_id}` vanished"))
            })?;
            let next = correction.replacement_id.clone();
            walk.links.push(CorrectionLink {
                correction,
                target_id: walk.current.clone(),
                target_content_hash: hash,
            });
            match next {
                Some(next) => walk.current = next,
                None => walk.end = Some(CorrectionChainEnd::Retracted),
            }
        }
        if walks.values().all(|walk| walk.end.is_some()) {
            break;
        }
    }

    Ok(walks
        .into_iter()
        .filter(|(_, walk)| !walk.links.is_empty())
        .filter_map(|(id, walk)| {
            walk.end.map(|end| (id, CorrectionChain { links: walk.links, end }))
        })
        .collect())
}

fn record_by_id(
    connection: &Connection,
    correction_id: &str,
    committed_only: bool,
) -> Result<Option<CorrectionRecord>> {
    let mut records = load_records(connection, &[correction_id.to_owned()], committed_only)?;
    Ok(records.remove(correction_id))
}

/// The idempotency lookup: the only read that sees pending rows.
fn record_by_operation(
    connection: &Connection,
    scope: &str,
    operation_id: &str,
) -> Result<Option<CorrectionRecord>> {
    let id: Option<String> = connection
        .query_row(
            "SELECT correction_id FROM drawer_corrections
             WHERE idempotency_scope = ?1 AND operation_id = ?2",
            params![scope, operation_id],
            |row| row.get(0),
        )
        .optional()?;
    match id {
        Some(id) => record_by_id(connection, &id, false),
        None => Ok(None),
    }
}

/// Load rows by ID with their targets and, for corrections, their committed withdrawal.
fn load_records(
    connection: &Connection,
    ids: &[String],
    committed_only: bool,
) -> Result<HashMap<String, CorrectionRecord>> {
    let unique = ids.iter().collect::<BTreeSet<_>>().into_iter().cloned().collect::<Vec<_>>();
    let mut records = HashMap::new();
    for chunk in unique.chunks(ID_CHUNK) {
        let state_clause = if committed_only { " AND state = 'committed'" } else { "" };
        let sql = format!(
            "SELECT {RECORD_COLUMNS} FROM drawer_corrections WHERE correction_id IN ({}){state_clause}",
            placeholders(chunk.len())
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement
            .query_map(params_from_iter(chunk.iter()), decode_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for record in rows {
            records.insert(record.correction_id.clone(), record);
        }
    }
    if records.is_empty() {
        return Ok(records);
    }
    let loaded = records.keys().cloned().collect::<Vec<_>>();
    for chunk in loaded.chunks(ID_CHUNK) {
        let sql = format!(
            "SELECT correction_id, target_id, content_hash, expected_head, position
             FROM drawer_correction_targets WHERE correction_id IN ({})
             ORDER BY correction_id, position ASC",
            placeholders(chunk.len())
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement
            .query_map(params_from_iter(chunk.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (correction_id, target_id, content_hash, expected_head, position) in rows {
            if let Some(record) = records.get_mut(&correction_id) {
                record.targets.push(CorrectionTarget {
                    target_id: DrawerId::new(target_id)?,
                    content_hash,
                    expected_head,
                    position: u32::try_from(position).map_err(|_| {
                        StorageError::Invariant(format!("invalid target position {position}"))
                    })?,
                });
            }
        }
        let sql = format!(
            "SELECT {RECORD_COLUMNS} FROM drawer_corrections
             WHERE withdraws_id IN ({}) AND state = 'committed'",
            placeholders(chunk.len())
        );
        let mut statement = connection.prepare(&sql)?;
        let withdrawals = statement
            .query_map(params_from_iter(chunk.iter()), decode_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for withdrawal in withdrawals {
            if let Some(withdrawn) =
                withdrawal.withdraws_id.as_ref().and_then(|id| records.get_mut(id))
            {
                withdrawn.withdrawal = Some(Box::new(withdrawal));
            }
        }
    }
    Ok(records)
}

fn conversion_error(
    index: usize,
    error: impl std::error::Error + Send + Sync + 'static,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error))
}

fn invalid_column(index: usize, message: String) -> rusqlite::Error {
    conversion_error(index, StorageError::Invariant(message))
}

fn decode_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<CorrectionRecord> {
    let action: String = row.get(1)?;
    let kind: Option<String> = row.get(2)?;
    let state: String = row.get(14)?;
    let actor_json: String = row.get(10)?;
    let recorded_at: Option<String> = row.get(18)?;
    Ok(CorrectionRecord {
        correction_id: row.get(0)?,
        action: CorrectionAction::parse(&action)
            .ok_or_else(|| invalid_column(1, format!("unknown correction action `{action}`")))?,
        kind: kind
            .map(|kind| {
                CorrectionKind::parse(&kind)
                    .ok_or_else(|| invalid_column(2, format!("unknown correction kind `{kind}`")))
            })
            .transpose()?,
        wing: WingId::new(row.get::<_, String>(3)?).map_err(|e| conversion_error(3, e))?,
        room: RoomId::new(row.get::<_, String>(4)?).map_err(|e| conversion_error(4, e))?,
        replacement_id: row
            .get::<_, Option<String>>(5)?
            .map(DrawerId::new)
            .transpose()
            .map_err(|e| conversion_error(5, e))?,
        replacement_content_hash: row.get(6)?,
        withdraws_id: row.get(7)?,
        reason: row.get(8)?,
        valid_to: decode_optional_date(row.get(9)?)?,
        actor: serde_json::from_str(&actor_json).map_err(|e| conversion_error(10, e))?,
        idempotency_scope: row.get(11)?,
        operation_id: row.get(12)?,
        request_hash: row.get(13)?,
        state: CorrectionState::parse(&state)
            .ok_or_else(|| invalid_column(14, format!("unknown correction state `{state}`")))?,
        commit_seq: row.get(15)?,
        ingest_run_id: row.get(16)?,
        created_at: decode_time(row.get(17)?).map_err(|e| conversion_error(17, e))?,
        recorded_at: recorded_at
            .map(decode_time)
            .transpose()
            .map_err(|e| conversion_error(18, e))?,
        targets: Vec::new(),
        withdrawal: None,
    })
}

fn next_commit_seq(connection: &Connection) -> Result<i64> {
    Ok(connection.query_row(
        "SELECT COALESCE(MAX(commit_seq), 0) + 1 FROM drawer_corrections",
        [],
        |row| row.get(0),
    )?)
}

fn new_correction_id() -> String {
    format!("corr_{}", uuid::Uuid::new_v4().simple())
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// The change event's `actor`: the asserted agent name, if any.
fn actor_label(actor: &CorrectionActor) -> Option<String> {
    actor.agent.as_ref().map(|agent| agent.agent_name.as_str().to_owned())
}

/// The change event's operation identity: the idempotency scope and the operation ID.
fn event_operation_identity(scope: &str, operation_id: &str) -> String {
    format!("{scope}:{operation_id}")
}

fn validate_reason(reason: &str) -> std::result::Result<(), String> {
    if reason.is_empty() {
        return Err("reason is required".to_owned());
    }
    if reason.len() > MAX_CORRECTION_REASON_BYTES {
        return Err(format!(
            "reason is {} bytes; at most {MAX_CORRECTION_REASON_BYTES} are allowed",
            reason.len()
        ));
    }
    Ok(())
}

fn validate_operation_id(operation_id: &str) -> std::result::Result<(), String> {
    if operation_id.trim().is_empty() {
        return Err("operation_id is required".to_owned());
    }
    if operation_id.len() > MAX_CORRECTION_OPERATION_ID_BYTES {
        return Err(format!(
            "operation_id is {} bytes; at most {MAX_CORRECTION_OPERATION_ID_BYTES} are allowed",
            operation_id.len()
        ));
    }
    Ok(())
}

fn validate_actor(actor: &CorrectionActor) -> std::result::Result<(), String> {
    actor.owner.validate().map_err(|error| format!("invalid owner: {error}"))?;
    if let Some(agent) = &actor.agent {
        agent.validate().map_err(|error| format!("invalid agent: {error}"))?;
    }
    if let Some(credential) = &actor.credential {
        credential.validate().map_err(|error| format!("invalid credential: {error}"))?;
    }
    Ok(())
}

fn validate_new_correction(
    request: &NewCorrection,
    reason: &str,
) -> std::result::Result<(), String> {
    if request.targets.is_empty() || request.targets.len() > MAX_CORRECTION_TARGETS {
        return Err(format!(
            "a correction names 1 to {MAX_CORRECTION_TARGETS} targets, not {}",
            request.targets.len()
        ));
    }
    let distinct = request.targets.iter().collect::<HashSet<_>>();
    if distinct.len() != request.targets.len() {
        return Err("targets must be distinct".to_owned());
    }
    if let Some(extra) = request.expected_heads.keys().find(|id| !distinct.contains(id)) {
        return Err(format!("expected_heads names `{extra}`, which is not a target"));
    }
    if request.expected_heads.values().any(|head| head.trim().is_empty()) {
        return Err("expected_heads entries must name a correction".to_owned());
    }
    validate_reason(reason)?;
    validate_operation_id(&request.operation_id)?;
    validate_actor(&request.actor)?;
    validate_supplied_id(request.correction_id.as_deref(), "correction_id")?;
    match (request.kind, &request.replacement) {
        (CorrectionKind::Retracted, Some(_)) => {
            return Err("a retraction takes no replacement".to_owned());
        }
        (CorrectionKind::Superseded | CorrectionKind::Corrected, None) => {
            return Err(format!("`{}` requires a replacement", request.kind.as_str()));
        }
        _ => {}
    }
    if request.valid_to.is_some() && request.kind != CorrectionKind::Superseded {
        return Err(format!("`{}` takes no valid_to", request.kind.as_str()));
    }
    if let Some(replacement) = &request.replacement {
        if distinct.contains(&replacement.drawer_id) {
            return Err("the replacement cannot be one of the targets".to_owned());
        }
        if replacement.content_hash.trim().is_empty() {
            return Err("the replacement's content hash is required".to_owned());
        }
    }
    Ok(())
}

fn validate_new_withdrawal(
    request: &NewWithdrawal,
    reason: &str,
) -> std::result::Result<(), String> {
    if request.correction_id.trim().is_empty() {
        return Err("correction_id is required".to_owned());
    }
    validate_reason(reason)?;
    validate_operation_id(&request.operation_id)?;
    validate_actor(&request.actor)?;
    validate_supplied_id(request.withdrawal_id.as_deref(), "withdrawal_id")
}

fn validate_supplied_id(id: Option<&str>, field: &str) -> std::result::Result<(), String> {
    match id {
        Some(id) if !is_valid_correction_id(id) => Err(format!(
            "{field} must be `corr_` followed by 32 lowercase hexadecimal digits, not `{id}`"
        )),
        _ => Ok(()),
    }
}

/// Prefix of an `operation_id` derived by [`derived_correction_operation_id`] or
/// [`derived_withdrawal_operation_id`]. Callers that accept operation IDs from clients refuse
/// ones that start with it, so a derived ID never collides with a caller-supplied one.
pub const DERIVED_OPERATION_ID_PREFIX: &str = "derived:";

/// A deterministic `operation_id` for a correction request whose caller supplied none:
/// [`DERIVED_OPERATION_ID_PREFIX`] followed by the hash storage keeps as the record's
/// `request_hash` (kind, wing, targets, expected heads, trimmed reason, `valid_to`, and the
/// replacement's room and content hash; not the replacement's drawer ID, nor
/// `request.operation_id`). An identical retry therefore derives the same ID and resumes or
/// replays the earlier attempt instead of filing a second replacement.
pub fn derived_correction_operation_id(request: &NewCorrection) -> Result<String> {
    let reason = request.reason.trim();
    Ok(format!("{DERIVED_OPERATION_ID_PREFIX}{}", correction_request_hash(request, reason)?))
}

/// A deterministic `operation_id` for a withdrawal request whose caller supplied none; see
/// [`derived_correction_operation_id`]. Hashes the correction ID, wing and trimmed reason.
pub fn derived_withdrawal_operation_id(request: &NewWithdrawal) -> Result<String> {
    let reason = request.reason.trim();
    Ok(format!("{DERIVED_OPERATION_ID_PREFIX}{}", withdrawal_request_hash(request, reason)?))
}

impl StorageEngine {
    /// The row stored under `(actor's idempotency scope, operation_id)`, pending or committed.
    ///
    /// This is the idempotency lookup [`Self::begin_correction`] runs, exposed so a caller can
    /// learn, before it begins, whether a retry will resume a pending record (and so which
    /// replacement ID that record pinned). Every other read ignores pending rows.
    pub fn correction_by_operation(
        &self,
        actor: &CorrectionActor,
        operation_id: &str,
    ) -> Result<Option<CorrectionRecord>> {
        let connection = self.operational_store().open_connection()?;
        record_by_operation(&connection, &correction_idempotency_scope(actor), operation_id)
    }
}

/// Hash of what a retry must repeat. Not the replacement's drawer ID: a retry builds a new one.
fn correction_request_hash(request: &NewCorrection, reason: &str) -> Result<String> {
    let mut targets = request.targets.iter().map(DrawerId::as_str).collect::<Vec<_>>();
    targets.sort_unstable();
    let expected = request
        .expected_heads
        .iter()
        .map(|(target, head)| (target.as_str(), head.as_str()))
        .collect::<BTreeMap<_, _>>();
    let canonical = serde_json::json!({
        "v": "drawer_correction_v1",
        "action": CorrectionAction::Correct.as_str(),
        "kind": request.kind.as_str(),
        "wing": request.wing.as_str(),
        "targets": targets,
        "expected_heads": expected,
        "reason": reason,
        "valid_to": request.valid_to.map(encode_date),
        "replacement": request.replacement.as_ref().map(|replacement| serde_json::json!({
            "content_hash": replacement.content_hash,
            "room": replacement.room.as_str(),
        })),
    });
    Ok(blake3::hash(&serde_json::to_vec(&canonical)?).to_hex().to_string())
}

fn withdrawal_request_hash(request: &NewWithdrawal, reason: &str) -> Result<String> {
    let canonical = serde_json::json!({
        "v": "drawer_correction_v1",
        "action": CorrectionAction::Withdraw.as_str(),
        "correction_id": request.correction_id,
        "wing": request.wing.as_str(),
        "reason": reason,
    });
    Ok(blake3::hash(&serde_json::to_vec(&canonical)?).to_hex().to_string())
}

fn check_replacement_request(
    record: &CorrectionRecord,
    replacement: Option<&IngestCommitRequest>,
) -> std::result::Result<(), String> {
    match (&record.replacement_id, replacement) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err("this correction takes no replacement".to_owned()),
        (Some(_), None) => Err("this correction requires its replacement drawer".to_owned()),
        (Some(pinned), Some(request)) => {
            let [drawer] = request.drawers.as_slice() else {
                return Err(format!(
                    "the replacement request must hold exactly one drawer, not {}",
                    request.drawers.len()
                ));
            };
            if drawer.id != *pinned {
                return Err(format!(
                    "the replacement must use the pinned ID `{pinned}`, not `{}`",
                    drawer.id
                ));
            }
            if drawer.wing != record.wing {
                return Err(format!("the replacement must be in wing `{}`", record.wing));
            }
            if drawer.room != record.room {
                return Err(format!("the replacement must be in room `{}`", record.room));
            }
            if record.replacement_content_hash.as_deref() != Some(drawer.content_hash.as_str()) {
                return Err("the replacement's content hash differs from the begun one".to_owned());
            }
            Ok(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::{TempDir, tempdir};
    use time::macros::date;
    use time::{Duration, OffsetDateTime};

    use super::*;
    use crate::sqlite::IngestManifestStore;
    use crate::types::{DrawerStore, DuplicateStrategy, IngestCommitRequest};
    use agentpalace_core::{
        AgentAttribution, AuthenticatedOwner, DrawerId, DrawerRecord, EmbeddingProfile,
        OwnerIdentity, RoomId, WingId,
    };

    const WING: &str = "wing_alpha";
    const ROOM: &str = "notes";

    fn did(id: &str) -> DrawerId {
        DrawerId::new(id).unwrap()
    }

    fn drawer(id: &str, wing: &str, ingest_mode: &str) -> DrawerRecord {
        let dimensions = EmbeddingProfile::Balanced.metadata().dimensions;
        DrawerRecord {
            id: did(id),
            wing: WingId::new(wing).unwrap(),
            room: RoomId::new(ROOM).unwrap(),
            hall: None,
            date: Some(date!(2026 - 12 - 01)),
            source_file: "mcp".to_owned(),
            chunk_index: 0,
            ingest_mode: ingest_mode.to_owned(),
            extract_mode: None,
            added_by: "tester".to_owned(),
            filed_at: OffsetDateTime::now_utc(),
            importance: None,
            emotional_weight: None,
            weight: None,
            content: format!("body of {id}"),
            content_hash: format!("hash-{id}"),
            embedding: vec![0.25; dimensions],
            locator: None,
            view_metadata: None,
            provenance: None,
        }
    }

    fn ingest(drawer: &DrawerRecord) -> IngestCommitRequest {
        IngestCommitRequest {
            ingest_kind: "mcp_write".to_owned(),
            source_key: format!("mcp:{}", drawer.id),
            source_file: drawer.source_file.clone(),
            content_hash: drawer.content_hash.clone(),
            drawers: vec![drawer.clone()],
            duplicate_strategy: DuplicateStrategy::Error,
        }
    }

    async fn open() -> (TempDir, StorageEngine) {
        let tempdir = tempdir().unwrap();
        let engine = StorageEngine::open(tempdir.path(), EmbeddingProfile::Balanced).await.unwrap();
        (tempdir, engine)
    }

    /// File an authored drawer in [`WING`].
    async fn file(engine: &StorageEngine, id: &str) -> DrawerRecord {
        file_as(engine, id, WING, "mcp").await
    }

    async fn file_as(engine: &StorageEngine, id: &str, wing: &str, mode: &str) -> DrawerRecord {
        let record = drawer(id, wing, mode);
        engine.commit_ingest(ingest(&record)).await.unwrap();
        record
    }

    fn actor_named(agent: &str) -> CorrectionActor {
        CorrectionActor {
            owner: OwnerIdentity::Local,
            agent: Some(AgentAttribution::caller_asserted(agent).unwrap()),
            credential: None,
        }
    }

    fn request(
        kind: CorrectionKind,
        targets: &[&str],
        replacement: Option<&DrawerRecord>,
        operation_id: &str,
    ) -> NewCorrection {
        NewCorrection {
            kind,
            wing: WingId::new(WING).unwrap(),
            targets: targets.iter().map(|id| did(id)).collect(),
            expected_heads: BTreeMap::new(),
            replacement: replacement.map(|drawer| ProposedReplacement {
                drawer_id: drawer.id.clone(),
                room: drawer.room.clone(),
                content_hash: drawer.content_hash.clone(),
            }),
            reason: "the old account is wrong".to_owned(),
            valid_to: None,
            actor: actor_named("tester"),
            operation_id: operation_id.to_owned(),
            correction_id: None,
        }
    }

    fn expecting(mut request: NewCorrection, heads: &[(&str, &str)]) -> NewCorrection {
        request.expected_heads =
            heads.iter().map(|(target, head)| (did(target), (*head).to_owned())).collect();
        request
    }

    async fn begin_fresh(engine: &StorageEngine, request: &NewCorrection) -> CorrectionRecord {
        match engine.begin_correction(request).await.unwrap() {
            BeginCorrection::Fresh(record) => record,
            other => panic!("expected Fresh, got {other:?}"),
        }
    }

    async fn begin_rejected(
        engine: &StorageEngine,
        request: &NewCorrection,
    ) -> CorrectionRejection {
        match engine.begin_correction(request).await.unwrap() {
            BeginCorrection::Rejected(rejection) => rejection,
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    async fn complete(
        engine: &StorageEngine,
        record: &CorrectionRecord,
        replacement: Option<&DrawerRecord>,
    ) -> CorrectionRecord {
        match engine
            .complete_correction(&record.correction_id, replacement.map(ingest))
            .await
            .unwrap()
        {
            CompleteCorrection::Committed(record) => record,
            other => panic!("expected Committed, got {other:?}"),
        }
    }

    /// Begin and complete a correction whose replacement (if any) is `replacement`.
    async fn correct(
        engine: &StorageEngine,
        request: &NewCorrection,
        replacement: Option<&DrawerRecord>,
    ) -> CorrectionRecord {
        let begun = begin_fresh(engine, request).await;
        complete(engine, &begun, replacement).await
    }

    fn withdrawal(correction_id: &str, operation_id: &str) -> NewWithdrawal {
        NewWithdrawal {
            correction_id: correction_id.to_owned(),
            wing: WingId::new(WING).unwrap(),
            reason: "the correction was itself wrong".to_owned(),
            actor: actor_named("tester"),
            operation_id: operation_id.to_owned(),
            withdrawal_id: None,
        }
    }

    fn store(engine: &StorageEngine) -> &SqliteOperationalStore {
        engine.operational_store()
    }

    fn head_of(engine: &StorageEngine, id: &str) -> Option<String> {
        store(engine)
            .correction_heads(&[did(id)])
            .unwrap()
            .remove(&did(id))
            .map(|head| head.correction.correction_id)
    }

    fn row_count(engine: &StorageEngine) -> i64 {
        store(engine)
            .open_connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM drawer_corrections", [], |row| row.get(0))
            .unwrap()
    }

    fn events(
        engine: &StorageEngine,
        event_type: &str,
    ) -> Vec<(String, Option<String>, String, String)> {
        let connection = store(engine).open_connection().unwrap();
        let mut statement = connection
            .prepare(
                "SELECT entity_id, actor, details_json, operation_id FROM change_log
                 WHERE event_type = ?1 ORDER BY seq",
            )
            .unwrap();
        statement
            .query_map([event_type], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    async fn exists(engine: &StorageEngine, id: &str) -> bool {
        !engine.drawer_store().existing_ids(&[did(id)]).await.unwrap().is_empty()
    }

    fn any_state(engine: &StorageEngine, correction_id: &str) -> Option<CorrectionRecord> {
        let connection = store(engine).open_connection().unwrap();
        record_by_id(&connection, correction_id, false).unwrap()
    }

    fn backdate_correction(engine: &StorageEngine, correction_id: &str, age: Duration) {
        store(engine)
            .open_connection()
            .unwrap()
            .execute(
                "UPDATE drawer_corrections SET created_at = ?1 WHERE correction_id = ?2",
                params![encode_lease_time(OffsetDateTime::now_utc() - age), correction_id],
            )
            .unwrap();
    }

    fn run_status(engine: &StorageEngine, run_id: i64) -> String {
        store(engine)
            .open_connection()
            .unwrap()
            .query_row("SELECT status FROM ingest_runs WHERE id = ?1", [run_id], |row| row.get(0))
            .unwrap()
    }

    /// Simulate an attempt that wrote the replacement under its own run and then crashed before
    /// committing: a pending run created at `created_at` and the drawer in LanceDB.
    async fn interrupted_attempt(
        engine: &StorageEngine,
        replacement: &DrawerRecord,
        created_at: OffsetDateTime,
    ) -> i64 {
        let request = ingest(replacement);
        let run = store(engine)
            .create_pending_run(
                &request.ingest_kind,
                &request.source_key,
                &[IngestManifestEntry {
                    run_id: 0,
                    drawer_id: replacement.id.clone(),
                    source_file: request.source_file.clone(),
                    content_hash: replacement.content_hash.clone(),
                    status: IngestRunStatus::Pending,
                }],
                created_at,
            )
            .unwrap();
        engine
            .drawer_store()
            .put_drawers(std::slice::from_ref(replacement), DuplicateStrategy::Error)
            .await
            .unwrap();
        run.id
    }

    #[test]
    fn idempotency_scope_separates_owners_and_local_agents() {
        let owner =
            AuthenticatedOwner::parse("owner-1", "https://issuer", "subject", "a@b.c").unwrap();
        let authenticated = CorrectionActor {
            owner: OwnerIdentity::Authenticated(owner),
            agent: Some(AgentAttribution::caller_asserted("claude").unwrap()),
            credential: None,
        };
        assert_eq!(correction_idempotency_scope(&authenticated), "owner:owner-1");
        assert_eq!(correction_idempotency_scope(&actor_named("claude")), "local:agent:claude");
        assert_ne!(
            correction_idempotency_scope(&actor_named("claude")),
            correction_idempotency_scope(&actor_named("codex"))
        );
        let local_anonymous =
            CorrectionActor { owner: OwnerIdentity::Local, agent: None, credential: None };
        assert_eq!(correction_idempotency_scope(&local_anonymous), "local:");
        let unknown = CorrectionActor {
            owner: OwnerIdentity::Unknown,
            agent: Some(AgentAttribution::caller_asserted("claude").unwrap()),
            credential: Some(AgentName::new("token-a").unwrap()),
        };
        assert_eq!(correction_idempotency_scope(&unknown), "unknown:credential:token-a");
        let unknown_agent = CorrectionActor { credential: None, ..unknown };
        assert_eq!(correction_idempotency_scope(&unknown_agent), "unknown:agent:claude");
    }

    #[tokio::test]
    async fn kind_and_bound_rules_reject_before_storing() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let replacement = drawer("r", WING, "mcp");
        let invalid = |rejection: CorrectionRejection| {
            assert!(matches!(rejection, CorrectionRejection::InvalidInput { .. }), "{rejection:?}");
        };

        // retracted: no replacement, no valid_to.
        invalid(
            begin_rejected(
                &engine,
                &request(CorrectionKind::Retracted, &["a"], Some(&replacement), "k1"),
            )
            .await,
        );
        let mut retracted = request(CorrectionKind::Retracted, &["a"], None, "k2");
        retracted.valid_to = Some(date!(2026 - 11 - 01));
        invalid(begin_rejected(&engine, &retracted).await);
        // corrected: replacement required, no valid_to.
        invalid(
            begin_rejected(&engine, &request(CorrectionKind::Corrected, &["a"], None, "k3")).await,
        );
        let mut corrected = request(CorrectionKind::Corrected, &["a"], Some(&replacement), "k4");
        corrected.valid_to = Some(date!(2026 - 11 - 01));
        invalid(begin_rejected(&engine, &corrected).await);
        // superseded: replacement required.
        invalid(
            begin_rejected(&engine, &request(CorrectionKind::Superseded, &["a"], None, "k5")).await,
        );

        // Bounds and shape.
        invalid(
            begin_rejected(&engine, &request(CorrectionKind::Retracted, &[], None, "k6")).await,
        );
        let many = (0..33).map(|i| format!("t{i}")).collect::<Vec<_>>();
        let many = many.iter().map(String::as_str).collect::<Vec<_>>();
        invalid(
            begin_rejected(&engine, &request(CorrectionKind::Retracted, &many, None, "k7")).await,
        );
        invalid(
            begin_rejected(&engine, &request(CorrectionKind::Retracted, &["a", "a"], None, "k8"))
                .await,
        );
        let mut blank_reason = request(CorrectionKind::Retracted, &["a"], None, "k9");
        blank_reason.reason = "   ".to_owned();
        invalid(begin_rejected(&engine, &blank_reason).await);
        let mut long_reason = request(CorrectionKind::Retracted, &["a"], None, "k10");
        long_reason.reason = "x".repeat(MAX_CORRECTION_REASON_BYTES + 1);
        invalid(begin_rejected(&engine, &long_reason).await);
        invalid(
            begin_rejected(&engine, &request(CorrectionKind::Retracted, &["a"], None, " ")).await,
        );
        let long_op = "o".repeat(MAX_CORRECTION_OPERATION_ID_BYTES + 1);
        invalid(
            begin_rejected(&engine, &request(CorrectionKind::Retracted, &["a"], None, &long_op))
                .await,
        );
        let self_replacement = drawer("a", WING, "mcp");
        invalid(
            begin_rejected(
                &engine,
                &request(CorrectionKind::Corrected, &["a"], Some(&self_replacement), "k11"),
            )
            .await,
        );
        let not_a_target =
            expecting(request(CorrectionKind::Retracted, &["a"], None, "k12"), &[("zz", "corr_x")]);
        invalid(begin_rejected(&engine, &not_a_target).await);

        // A reason with surrounding whitespace is accepted and stored trimmed; 32 targets is the bound.
        let mut padded = request(CorrectionKind::Retracted, &["a"], None, "k13");
        padded.reason = "  trimmed  ".to_owned();
        assert_eq!(row_count(&engine), 0, "rejections stored nothing");
        let record = begin_fresh(&engine, &padded).await;
        assert_eq!(record.reason, "trimmed");
    }

    #[tokio::test]
    async fn uncorrected_drawer_has_no_head_and_superseded_keeps_valid_to() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        assert!(store(&engine).correction_heads(&[did("a")]).unwrap().is_empty());
        assert!(store(&engine).correction_chains(&[did("a")]).unwrap().is_empty());
        assert_eq!(
            store(&engine).correction_history(&did("a")).unwrap(),
            CorrectionHistory::default()
        );

        let b = drawer("b", WING, "mcp");
        let mut superseded = request(CorrectionKind::Superseded, &["a"], Some(&b), "op-1");
        superseded.valid_to = Some(date!(2026 - 11 - 30));
        let record = correct(&engine, &superseded, Some(&b)).await;
        assert_eq!(record.state, CorrectionState::Committed);
        assert_eq!(record.kind, Some(CorrectionKind::Superseded));
        assert_eq!(record.valid_to, Some(date!(2026 - 11 - 30)));
        assert_eq!(record.commit_seq, Some(1));
        assert!(record.recorded_at.is_some());
        assert!(record.ingest_run_id.is_some());
        assert_eq!(record.replacement_id, Some(did("b")));
        assert_eq!(
            store(&engine).get_correction(&record.correction_id).unwrap(),
            Some(record.clone())
        );

        let heads = store(&engine).correction_heads(&[did("a"), did("b"), did("nope")]).unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[&did("a")].correction.correction_id, record.correction_id);
        assert_eq!(heads[&did("a")].target_content_hash, a.content_hash);
        assert!(exists(&engine, "b").await);
        let history = store(&engine).correction_history(&did("b")).unwrap();
        assert!(history.corrections.is_empty());
        assert_eq!(history.introduced_by.map(|r| r.correction_id), Some(record.correction_id));
    }

    #[tokio::test]
    async fn multi_target_correction_heads_every_target() {
        let (_dir, engine) = open().await;
        let a1 = file(&engine, "a1").await;
        let a2 = file(&engine, "a2").await;
        let b = drawer("b", WING, "mcp");
        let record = correct(
            &engine,
            &request(CorrectionKind::Corrected, &["a2", "a1"], Some(&b), "op"),
            Some(&b),
        )
        .await;
        let targets =
            record.targets.iter().map(|t| (t.target_id.as_str(), t.position)).collect::<Vec<_>>();
        assert_eq!(targets, vec![("a2", 0), ("a1", 1)]);
        let heads = store(&engine).correction_heads(&[did("a1"), did("a2")]).unwrap();
        assert_eq!(heads[&did("a1")].target_content_hash, a1.content_hash);
        assert_eq!(heads[&did("a2")].target_content_hash, a2.content_hash);
        let chains = store(&engine).correction_chains(&[did("a1"), did("a2")]).unwrap();
        for chain in chains.values() {
            assert_eq!(chain.links.len(), 1);
            assert_eq!(chain.end, CorrectionChainEnd::Current(did("b")));
        }
    }

    #[tokio::test]
    async fn expected_heads_missing_extra_and_wrong_list_actual_heads_and_store_nothing() {
        let (_dir, engine) = open().await;
        file(&engine, "fresh").await;
        file(&engine, "old").await;
        let b = drawer("b", WING, "mcp");
        let head = correct(
            &engine,
            &request(CorrectionKind::Corrected, &["old"], Some(&b), "seed"),
            Some(&b),
        )
        .await;
        let rows = row_count(&engine);
        let c = drawer("c", WING, "mcp");

        let mismatch = |rejection: CorrectionRejection| match rejection {
            CorrectionRejection::HeadMismatch { mismatches } => mismatches,
            other => panic!("expected HeadMismatch, got {other:?}"),
        };
        // Missing: "old" has a head and no entry names it.
        let missing = mismatch(
            begin_rejected(&engine, &request(CorrectionKind::Corrected, &["old"], Some(&c), "m1"))
                .await,
        );
        assert_eq!(
            missing,
            vec![HeadMismatch {
                target_id: did("old"),
                expected: None,
                actual: Some(head.correction_id.clone())
            }]
        );
        // Extra: "fresh" is headless but an entry names a head.
        let extra = mismatch(
            begin_rejected(
                &engine,
                &expecting(
                    request(CorrectionKind::Corrected, &["fresh"], Some(&c), "m2"),
                    &[("fresh", "corr_x")],
                ),
            )
            .await,
        );
        assert_eq!(
            extra,
            vec![HeadMismatch {
                target_id: did("fresh"),
                expected: Some("corr_x".into()),
                actual: None
            }]
        );
        // Wrong: the entry names another correction.
        let wrong = mismatch(
            begin_rejected(
                &engine,
                &expecting(
                    request(CorrectionKind::Corrected, &["old"], Some(&c), "m3"),
                    &[("old", "corr_wrong")],
                ),
            )
            .await,
        );
        assert_eq!(
            wrong,
            vec![HeadMismatch {
                target_id: did("old"),
                expected: Some("corr_wrong".into()),
                actual: Some(head.correction_id.clone())
            }]
        );
        // Every mismatching target is listed; a matching one is not.
        let both = mismatch(
            begin_rejected(
                &engine,
                &expecting(
                    request(CorrectionKind::Retracted, &["fresh", "old"], None, "m4"),
                    &[("fresh", "corr_x")],
                ),
            )
            .await,
        );
        assert_eq!(both.len(), 2);

        assert_eq!(row_count(&engine), rows, "rejections stored nothing");
        assert!(!exists(&engine, "c").await);
    }

    #[tokio::test]
    async fn correcting_a_corrected_target_names_its_head() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let b = drawer("b", WING, "mcp");
        let first =
            correct(&engine, &request(CorrectionKind::Superseded, &["a"], Some(&b), "1"), Some(&b))
                .await;
        let c = drawer("c", WING, "mcp");
        let second = correct(
            &engine,
            &expecting(
                request(CorrectionKind::Corrected, &["a"], Some(&c), "2"),
                &[("a", &first.correction_id)],
            ),
            Some(&c),
        )
        .await;
        assert_eq!(second.targets[0].expected_head.as_deref(), Some(first.correction_id.as_str()));
        assert_eq!(head_of(&engine, "a"), Some(second.correction_id.clone()));
        let history = store(&engine).correction_history(&did("a")).unwrap();
        let order = history.corrections.iter().map(|r| r.correction_id.clone()).collect::<Vec<_>>();
        assert_eq!(order, vec![first.correction_id, second.correction_id]);
    }

    #[tokio::test]
    async fn chains_follow_replacements_and_stop_at_the_bound() {
        let (_dir, engine) = open().await;
        // d0 -> d1 -> ... -> d17: 17 corrections.
        file(&engine, "d0").await;
        for step in 1..=17 {
            let next = drawer(&format!("d{step}"), WING, "mcp");
            let target = format!("d{}", step - 1);
            correct(
                &engine,
                &request(CorrectionKind::Corrected, &[&target], Some(&next), &format!("s{step}")),
                Some(&next),
            )
            .await;
        }
        let chains = store(&engine)
            .correction_chains(&[did("d0"), did("d1"), did("d14"), did("d17")])
            .unwrap();
        assert_eq!(chains[&did("d0")].links.len(), MAX_CORRECTION_CHAIN_STEPS);
        assert_eq!(chains[&did("d0")].end, CorrectionChainEnd::Truncated { next: did("d16") });
        assert_eq!(chains[&did("d1")].links.len(), 16);
        assert_eq!(chains[&did("d1")].end, CorrectionChainEnd::Current(did("d17")));
        // A chain of three.
        let three = &chains[&did("d14")];
        let steps = three.links.iter().map(|l| l.target_id.as_str()).collect::<Vec<_>>();
        assert_eq!(steps, vec!["d14", "d15", "d16"]);
        assert_eq!(three.links[0].target_content_hash, "hash-d14");
        assert_eq!(three.end, CorrectionChainEnd::Current(did("d17")));
        assert!(!chains.contains_key(&did("d17")), "the current account has no chain");

        // Ending in a retraction.
        correct(&engine, &request(CorrectionKind::Retracted, &["d17"], None, "retract"), None)
            .await;
        let chains = store(&engine).correction_chains(&[did("d15")]).unwrap();
        assert_eq!(chains[&did("d15")].links.len(), 3);
        assert_eq!(chains[&did("d15")].end, CorrectionChainEnd::Retracted);
    }

    #[tokio::test]
    async fn cycle_through_a_reused_drawer_id_is_rejected() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let b = drawer("b", WING, "mcp");
        correct(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&b), "1"), Some(&b))
            .await;
        let c = drawer("c", WING, "mcp");
        correct(&engine, &request(CorrectionKind::Corrected, &["b"], Some(&c), "2"), Some(&c))
            .await;
        // `a` is deleted, so its ID is free to be reused as a replacement for `c`: a -> b -> c -> a.
        engine.drawer_store().delete_drawers(&[did("a")]).await.unwrap();
        let reused = drawer("a", WING, "mcp");
        let rows = row_count(&engine);
        let rejection = begin_rejected(
            &engine,
            &request(CorrectionKind::Corrected, &["c"], Some(&reused), "3"),
        )
        .await;
        assert_eq!(
            rejection,
            CorrectionRejection::Cycle { replacement_id: did("a"), target_id: did("c") }
        );
        assert_eq!(row_count(&engine), rows);
    }

    #[tokio::test]
    async fn retries_replay_resume_and_refuse_reuse() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let first_id = drawer("r1", WING, "mcp");
        // A retry rebuilds the same body under a new, time-salted ID.
        let mut retry_id = drawer("r2", WING, "mcp");
        retry_id.content_hash = first_id.content_hash.clone();
        let original = request(CorrectionKind::Corrected, &["a"], Some(&first_id), "op");

        // Resume: the pending row is returned with the ID pinned by the first attempt.
        let begun = begin_fresh(&engine, &original).await;
        let retry = request(CorrectionKind::Corrected, &["a"], Some(&retry_id), "op");
        let BeginCorrection::Resume(resumed) = engine.begin_correction(&retry).await.unwrap()
        else {
            panic!("expected Resume");
        };
        assert_eq!(resumed.correction_id, begun.correction_id);
        assert_eq!(resumed.replacement_id, Some(did("r1")));
        let committed = complete(&engine, &resumed, Some(&first_id)).await;

        // Replay after commit, again with a different proposed ID: nothing written.
        let rows = row_count(&engine);
        let BeginCorrection::Replay(replayed) = engine.begin_correction(&retry).await.unwrap()
        else {
            panic!("expected Replay");
        };
        assert_eq!(replayed, committed);
        assert_eq!(row_count(&engine), rows);
        assert!(!exists(&engine, "r2").await);
        // Completing a committed record again returns it and writes nothing.
        assert_eq!(complete(&engine, &committed, None).await, committed);
        assert_eq!(events(&engine, EVENT_DRAWER_CORRECTED).len(), 1);

        // Reuse with a different request.
        let mut different = retry.clone();
        different.reason = "another reason".to_owned();
        assert!(matches!(
            begin_rejected(&engine, &different).await,
            CorrectionRejection::OperationReused { .. }
        ));
        // Another local agent's key does not collide.
        let mut other_agent = expecting(
            request(CorrectionKind::Retracted, &["a"], None, "op"),
            &[("a", &committed.correction_id)],
        );
        other_agent.actor = actor_named("someone-else");
        begin_fresh(&engine, &other_agent).await;
    }

    #[tokio::test]
    async fn resume_after_an_interrupted_write_reuses_its_own_drawer() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let r = drawer("r", WING, "mcp");
        let begun =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&r), "op")).await;
        let first_run = interrupted_attempt(&engine, &r, OffsetDateTime::now_utc()).await;
        let version = engine.drawer_store().table_version().await.unwrap();
        let committed = complete(&engine, &begun, Some(&r)).await;
        assert_eq!(
            engine.drawer_store().table_version().await.unwrap(),
            version,
            "the earlier attempt's drawer is not rewritten"
        );
        assert_ne!(committed.ingest_run_id, Some(first_run));
        assert_eq!(run_status(&engine, first_run), "pending");
        assert!(exists(&engine, "r").await);
        assert!(store(&engine).committed_drawer_ids().unwrap().contains(&did("r")));
    }

    /// A late attempt that loaded the row while it was pending must not touch the replacement
    /// another attempt has since committed.
    #[tokio::test]
    async fn a_late_write_never_rewrites_a_committed_replacement() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let r = drawer("r", WING, "mcp");
        let begun =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&r), "op")).await;
        let committed = complete(&engine, &begun, Some(&r)).await;

        // The late attempt still holds the pending copy of the record.
        let version = engine.drawer_store().table_version().await.unwrap();
        let outcome = engine.write_replacement(&begun, &ingest(&r)).await.unwrap();
        assert!(matches!(outcome, ReplacementWrite::Ready { .. }), "{outcome:?}");
        assert_eq!(engine.drawer_store().table_version().await.unwrap(), version);
        assert!(exists(&engine, "r").await);
        // The public result is still the committed record, and nothing was written.
        assert_eq!(complete(&engine, &begun, Some(&r)).await, committed);
        assert_eq!(engine.drawer_store().table_version().await.unwrap(), version);
    }

    #[tokio::test]
    async fn a_pinned_id_holding_another_body_is_refused_and_left_untouched() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let r = drawer("r", WING, "mcp");
        let begun =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&r), "op")).await;
        // Something else stored a different body under the pinned ID meanwhile.
        let mut foreign = r.clone();
        foreign.content = "someone else's body".to_owned();
        foreign.content_hash = "hash-foreign".to_owned();
        engine.commit_ingest(ingest(&foreign)).await.unwrap();
        let version = engine.drawer_store().table_version().await.unwrap();

        assert_eq!(
            engine.complete_correction(&begun.correction_id, Some(ingest(&r))).await.unwrap(),
            CompleteCorrection::Rejected(CorrectionRejection::ReplacementIdTaken {
                drawer_id: did("r"),
                content_hash: "hash-foreign".to_owned(),
            })
        );
        assert_eq!(engine.drawer_store().table_version().await.unwrap(), version);
        let stored = engine.drawer_store().get_drawer(&did("r")).await.unwrap().unwrap();
        assert_eq!(stored.content_hash, "hash-foreign");
        assert_eq!(
            any_state(&engine, &begun.correction_id).unwrap().state,
            CorrectionState::Pending
        );
        let runs: i64 = store(&engine)
            .open_connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM ingest_runs WHERE source_key = 'mcp:r'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(runs, 1, "only the foreign drawer's own run; the refusal created none");
    }

    /// A failed replacement write leaves both the correction and its run pending, so reconcile
    /// can still prune anything the write left, and a retry commits.
    #[tokio::test]
    async fn a_failed_replacement_write_leaves_the_run_pending() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let r = drawer("r", WING, "mcp");
        let begun =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&r), "op")).await;
        let mut broken = r.clone();
        broken.embedding.truncate(3);
        let error = engine.complete_correction(&begun.correction_id, Some(ingest(&broken))).await;
        assert!(matches!(error, Err(StorageError::InvalidEmbeddingDimensions { .. })), "{error:?}");
        assert_eq!(
            any_state(&engine, &begun.correction_id).unwrap().state,
            CorrectionState::Pending
        );
        let statuses = {
            let connection = store(&engine).open_connection().unwrap();
            let mut statement = connection
                .prepare("SELECT status FROM ingest_runs WHERE source_key = 'mcp:r'")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(statuses, vec!["pending".to_owned()]);
        assert!(!exists(&engine, "r").await);

        let committed = complete(&engine, &begun, Some(&r)).await;
        assert_eq!(committed.state, CorrectionState::Committed);
        assert!(exists(&engine, "r").await);
    }

    #[tokio::test]
    async fn concurrent_heads_second_commit_is_rejected_and_cleaned_up() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let x = drawer("x", WING, "mcp");
        let y = drawer("y", WING, "mcp");
        let first =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&x), "first"))
                .await;
        let second =
            begin_fresh(&engine, &request(CorrectionKind::Superseded, &["a"], Some(&y), "second"))
                .await;

        let committed = complete(&engine, &first, Some(&x)).await;
        let outcome =
            engine.complete_correction(&second.correction_id, Some(ingest(&y))).await.unwrap();
        assert_eq!(
            outcome,
            CompleteCorrection::Rejected(CorrectionRejection::HeadMismatch {
                mismatches: vec![HeadMismatch {
                    target_id: did("a"),
                    expected: None,
                    actual: Some(committed.correction_id.clone()),
                }],
            })
        );
        // The rejected attempt's replacement drawer and pending row are gone; its run failed.
        assert!(!exists(&engine, "y").await);
        assert!(exists(&engine, "x").await);
        assert!(any_state(&engine, &second.correction_id).is_none());
        assert_eq!(row_count(&engine), 1);
        let failed: i64 = store(&engine)
            .open_connection()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM ingest_runs WHERE source_key = 'mcp:y' AND status = 'failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failed, 1);
        assert_eq!(head_of(&engine, "a"), Some(committed.correction_id.clone()));
        // A rejected record cannot be completed later, and the retry deletes and writes
        // nothing: the committed correction and its replacement are untouched.
        assert_eq!(
            engine.complete_correction(&second.correction_id, Some(ingest(&y))).await.unwrap(),
            CompleteCorrection::Rejected(CorrectionRejection::CorrectionNotFound {
                correction_id: second.correction_id.clone()
            })
        );
        assert!(exists(&engine, "x").await);
        assert!(!exists(&engine, "y").await);
        assert_eq!(row_count(&engine), 1);
        assert_eq!(head_of(&engine, "a"), Some(committed.correction_id.clone()));
    }

    /// A row reaped while an attempt is in flight: completing it reports `CorrectionNotFound`
    /// and leaves the written drawer under its pending run for reconcile, never deleting it
    /// (the released ID may since belong to a committed replacement).
    #[tokio::test]
    async fn completing_a_reaped_row_leaves_the_drawer_for_reconcile() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let r = drawer("r", WING, "mcp");
        let begun =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&r), "op")).await;
        // The attempt wrote its replacement under a pending run, then the row was reaped.
        let run_id = interrupted_attempt(&engine, &r, OffsetDateTime::now_utc()).await;
        backdate_correction(&engine, &begun.correction_id, Duration::hours(2));
        let cutoff = OffsetDateTime::now_utc() - Duration::hours(1);
        assert_eq!(store(&engine).reap_stale_pending_corrections(cutoff).unwrap(), 1);

        // The committing transaction finds no row: the `Missing` branch.
        let attempt =
            commit_pending_correction(store(&engine), &begun, Some(&(run_id, ingest(&r)))).unwrap();
        assert!(matches!(attempt, CommitAttempt::Missing));
        // Through the public API the retry is refused the same way.
        assert_eq!(
            engine.complete_correction(&begun.correction_id, Some(ingest(&r))).await.unwrap(),
            CompleteCorrection::Rejected(CorrectionRejection::CorrectionNotFound {
                correction_id: begun.correction_id.clone()
            })
        );
        assert_eq!(row_count(&engine), 0);
        assert!(exists(&engine, "r").await, "the drawer is left for reconcile");
        assert_eq!(run_status(&engine, run_id), "pending");
        assert!(!store(&engine).committed_drawer_ids().unwrap().contains(&did("r")));
    }

    /// Compile-time check: the write futures are `Send`, so no SQLite connection is held
    /// across an await. Never run.
    #[allow(dead_code)]
    fn write_futures_are_send(
        engine: &StorageEngine,
        correction: &NewCorrection,
        withdrawal: &NewWithdrawal,
    ) {
        fn assert_send<T: Send>(_: T) {}
        assert_send(engine.begin_correction(correction));
        assert_send(engine.complete_correction("corr_x", None));
        assert_send(engine.withdraw_correction(withdrawal));
    }

    #[tokio::test]
    async fn complete_checks_the_replacement_against_the_record() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let r = drawer("r", WING, "mcp");
        let begun =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&r), "op")).await;
        let invalid = |outcome: CompleteCorrection| {
            assert!(
                matches!(
                    outcome,
                    CompleteCorrection::Rejected(CorrectionRejection::InvalidInput { .. })
                ),
                "{outcome:?}"
            );
        };
        invalid(engine.complete_correction(&begun.correction_id, None).await.unwrap());
        invalid(
            engine
                .complete_correction(
                    &begun.correction_id,
                    Some(ingest(&drawer("other", WING, "mcp"))),
                )
                .await
                .unwrap(),
        );
        let mut changed = r.clone();
        changed.content_hash = "hash-changed".to_owned();
        invalid(
            engine.complete_correction(&begun.correction_id, Some(ingest(&changed))).await.unwrap(),
        );
        let mut elsewhere = r.clone();
        elsewhere.wing = WingId::new("wing_beta").unwrap();
        invalid(
            engine
                .complete_correction(&begun.correction_id, Some(ingest(&elsewhere)))
                .await
                .unwrap(),
        );
        assert!(!exists(&engine, "r").await);
        assert_eq!(
            any_state(&engine, &begun.correction_id).unwrap().state,
            CorrectionState::Pending
        );

        let retraction =
            begin_fresh(&engine, &request(CorrectionKind::Retracted, &["a"], None, "retract"))
                .await;
        invalid(
            engine.complete_correction(&retraction.correction_id, Some(ingest(&r))).await.unwrap(),
        );
    }

    #[tokio::test]
    async fn withdrawal_restores_the_previous_head_and_is_idempotent() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let b = drawer("b", WING, "mcp");
        let c = drawer("c", WING, "mcp");
        let first =
            correct(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&b), "1"), Some(&b))
                .await;
        let second = correct(
            &engine,
            &expecting(
                request(CorrectionKind::Corrected, &["a"], Some(&c), "2"),
                &[("a", &first.correction_id)],
            ),
            Some(&c),
        )
        .await;

        let WithdrawCorrection::Committed(w2) =
            engine.withdraw_correction(&withdrawal(&second.correction_id, "w2")).await.unwrap()
        else {
            panic!("expected Committed");
        };
        assert_eq!(w2.action, CorrectionAction::Withdraw);
        assert_eq!(w2.withdraws_id.as_deref(), Some(second.correction_id.as_str()));
        assert_eq!(w2.commit_seq, Some(3));
        assert_eq!(head_of(&engine, "a"), Some(first.correction_id.clone()));
        assert!(exists(&engine, "c").await, "the withdrawn replacement stays an ordinary drawer");
        assert!(store(&engine).correction_chains(&[did("c")]).unwrap().is_empty());

        // Replay of the same withdrawal; a second withdrawal is refused.
        assert_eq!(
            engine.withdraw_correction(&withdrawal(&second.correction_id, "w2")).await.unwrap(),
            WithdrawCorrection::Replay(w2.clone())
        );
        assert_eq!(
            engine
                .withdraw_correction(&withdrawal(&second.correction_id, "w2-again"))
                .await
                .unwrap(),
            WithdrawCorrection::Rejected(CorrectionRejection::AlreadyWithdrawn {
                correction_id: second.correction_id.clone(),
                withdrawal_id: w2.correction_id.clone(),
            })
        );
        let mut reused = withdrawal(&first.correction_id, "w2");
        reused.reason = "different".to_owned();
        assert!(matches!(
            engine.withdraw_correction(&reused).await.unwrap(),
            WithdrawCorrection::Rejected(CorrectionRejection::OperationReused { .. })
        ));

        // Withdrawing the first leaves no head.
        let WithdrawCorrection::Committed(_) =
            engine.withdraw_correction(&withdrawal(&first.correction_id, "w1")).await.unwrap()
        else {
            panic!("expected Committed");
        };
        assert_eq!(head_of(&engine, "a"), None);
        let history = store(&engine).correction_history(&did("a")).unwrap();
        assert_eq!(history.corrections.len(), 2);
        assert!(history.corrections.iter().all(|r| r.withdrawal.is_some()));
        // A headless target again takes no expected head.
        let d = drawer("d", WING, "mcp");
        correct(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&d), "3"), Some(&d))
            .await;

        // Refusals.
        let mut elsewhere = withdrawal(&first.correction_id, "w3");
        elsewhere.wing = WingId::new("wing_beta").unwrap();
        assert!(matches!(
            engine.withdraw_correction(&elsewhere).await.unwrap(),
            WithdrawCorrection::Rejected(CorrectionRejection::CorrectionInAnotherWing { .. })
        ));
        assert!(matches!(
            engine.withdraw_correction(&withdrawal("corr_missing", "w4")).await.unwrap(),
            WithdrawCorrection::Rejected(CorrectionRejection::CorrectionNotFound { .. })
        ));
        assert!(matches!(
            engine.withdraw_correction(&withdrawal(&w2.correction_id, "w5")).await.unwrap(),
            WithdrawCorrection::Rejected(CorrectionRejection::InvalidInput { .. })
        ));

        let withdrawn = events(&engine, EVENT_DRAWER_CORRECTION_WITHDRAWN);
        assert_eq!(withdrawn.len(), 2);
        let details: serde_json::Value = serde_json::from_str(&withdrawn[0].2).unwrap();
        assert_eq!(details["wing"], WING);
        assert_eq!(details["room"], ROOM);
        assert_eq!(details["correction_id"], w2.correction_id.as_str());
        assert_eq!(details["withdraws"], second.correction_id.as_str());
        assert_eq!(details["kind"], "corrected");
        assert_eq!(details["targets"], serde_json::json!(["a"]));
        assert_eq!(details["replacement"], "c");
    }

    #[tokio::test]
    async fn missing_mined_and_foreign_targets_have_their_own_rejections() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        file_as(&engine, "mined", WING, "projects").await;
        file_as(&engine, "foreign", "wing_beta", "mcp").await;
        file_as(&engine, "diary", WING, "diary").await;
        file_as(&engine, "remote", WING, "federation_write").await;

        assert_eq!(
            begin_rejected(
                &engine,
                &request(CorrectionKind::Retracted, &["a", "ghost"], None, "1")
            )
            .await,
            CorrectionRejection::TargetsMissing { target_ids: vec![did("ghost")] }
        );
        assert_eq!(
            begin_rejected(&engine, &request(CorrectionKind::Retracted, &["mined"], None, "2"))
                .await,
            CorrectionRejection::TargetNotCorrectable {
                targets: vec![NotCorrectableTarget {
                    target_id: did("mined"),
                    ingest_mode: "projects".into()
                }],
            }
        );
        assert_eq!(
            begin_rejected(&engine, &request(CorrectionKind::Retracted, &["foreign"], None, "3"))
                .await,
            CorrectionRejection::TargetInAnotherWing {
                targets: vec![TargetWing {
                    target_id: did("foreign"),
                    wing: WingId::new("wing_beta").unwrap()
                }],
            }
        );
        let existing = drawer("a", WING, "mcp");
        let mut taken = request(CorrectionKind::Corrected, &["diary"], Some(&existing), "4");
        taken.replacement.as_mut().unwrap().drawer_id = did("remote");
        assert_eq!(
            begin_rejected(&engine, &taken).await,
            CorrectionRejection::ReplacementExists { drawer_id: did("remote") }
        );
        assert_eq!(row_count(&engine), 0);

        // Diary and federation-written drawers are correctable.
        correct(
            &engine,
            &request(CorrectionKind::Retracted, &["diary", "remote"], None, "5"),
            None,
        )
        .await;
    }

    #[tokio::test]
    async fn pending_rows_are_invisible_to_reads() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let b = drawer("b", WING, "mcp");
        let pending =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&b), "op")).await;
        assert_eq!(pending.state, CorrectionState::Pending);
        assert_eq!(pending.commit_seq, None);
        assert_eq!(pending.recorded_at, None);

        assert!(store(&engine).get_correction(&pending.correction_id).unwrap().is_none());
        assert!(store(&engine).correction_heads(&[did("a")]).unwrap().is_empty());
        assert!(store(&engine).correction_chains(&[did("a")]).unwrap().is_empty());
        assert_eq!(
            store(&engine).correction_history(&did("a")).unwrap(),
            CorrectionHistory::default()
        );
        assert_eq!(
            store(&engine).correction_history(&did("b")).unwrap(),
            CorrectionHistory::default()
        );
        // Nor do they count as heads for the next correction's check.
        let c = drawer("c", WING, "mcp");
        begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&c), "op2")).await;
        assert!(events(&engine, EVENT_DRAWER_CORRECTED).is_empty());
    }

    #[tokio::test]
    async fn change_event_commits_once_with_the_record() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let b = drawer("b", WING, "mcp");
        let begun =
            begin_fresh(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&b), "op")).await;

        // Make the event insert fail: the record, run and event must roll back together.
        let connection = store(&engine).open_connection().unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_change_log BEFORE INSERT ON change_log
                 BEGIN SELECT RAISE(ABORT, 'change log unavailable'); END;",
            )
            .unwrap();
        assert!(engine.complete_correction(&begun.correction_id, Some(ingest(&b))).await.is_err());
        let still = any_state(&engine, &begun.correction_id).unwrap();
        assert_eq!(still.state, CorrectionState::Pending);
        assert_eq!(still.commit_seq, None);
        assert!(!store(&engine).committed_drawer_ids().unwrap().contains(&did("b")));
        assert!(events(&engine, EVENT_DRAWER_CORRECTED).is_empty());
        connection.execute_batch("DROP TRIGGER fail_change_log;").unwrap();

        let committed = complete(&engine, &begun, Some(&b)).await;
        assert!(store(&engine).committed_drawer_ids().unwrap().contains(&did("b")));
        complete(&engine, &committed, Some(&b)).await;
        let corrected = events(&engine, EVENT_DRAWER_CORRECTED);
        assert_eq!(corrected.len(), 1);
        let (entity, actor, details, operation) = &corrected[0];
        assert_eq!(entity, &committed.correction_id);
        assert_eq!(actor.as_deref(), Some("tester"));
        assert_eq!(operation, "local:agent:tester:op");
        let details: serde_json::Value = serde_json::from_str(details).unwrap();
        assert_eq!(
            details,
            serde_json::json!({
                "wing": WING,
                "room": ROOM,
                "kind": "corrected",
                "correction_id": committed.correction_id,
                "targets": ["a"],
                "replacement": "b",
            })
        );
    }

    #[tokio::test]
    async fn reopen_keeps_committed_rows_and_reaps_only_stale_pending_ones() {
        let tempdir = tempdir().unwrap();
        let engine = StorageEngine::open(tempdir.path(), EmbeddingProfile::Balanced).await.unwrap();
        file(&engine, "a").await;
        file(&engine, "s").await;
        file(&engine, "f").await;
        file(&engine, "m").await;
        let old = OffsetDateTime::now_utc() - Duration::hours(2);

        // Committed.
        let b = drawer("b", WING, "mcp");
        let committed =
            correct(&engine, &request(CorrectionKind::Corrected, &["a"], Some(&b), "c"), Some(&b))
                .await;

        // Stale pending, interrupted after its replacement was written.
        let stale_replacement = drawer("stale_r", WING, "mcp");
        let stale = begin_fresh(
            &engine,
            &request(CorrectionKind::Corrected, &["s"], Some(&stale_replacement), "stale"),
        )
        .await;
        let stale_run = interrupted_attempt(&engine, &stale_replacement, old).await;
        backdate_correction(&engine, &stale.correction_id, Duration::hours(2));

        // Fresh pending.
        let fresh_replacement = drawer("fresh_r", WING, "mcp");
        let fresh = begin_fresh(
            &engine,
            &request(CorrectionKind::Corrected, &["f"], Some(&fresh_replacement), "fresh"),
        )
        .await;

        // Old pending row whose retry resumed and committed under a second run, while the first,
        // interrupted run is still pending.
        let resumed_replacement = drawer("resumed_r", WING, "mcp");
        let resumed = begin_fresh(
            &engine,
            &request(CorrectionKind::Corrected, &["m"], Some(&resumed_replacement), "resumed"),
        )
        .await;
        let first_run = interrupted_attempt(&engine, &resumed_replacement, old).await;
        backdate_correction(&engine, &resumed.correction_id, Duration::hours(2));
        let resumed = complete(&engine, &resumed, Some(&resumed_replacement)).await;
        drop(engine);

        let engine = StorageEngine::open(tempdir.path(), EmbeddingProfile::Balanced).await.unwrap();
        assert_eq!(
            store(&engine).get_correction(&committed.correction_id).unwrap(),
            Some(committed.clone())
        );
        assert_eq!(head_of(&engine, "a"), Some(committed.correction_id));
        assert!(exists(&engine, "b").await);

        assert!(any_state(&engine, &stale.correction_id).is_none(), "stale pending row reaped");
        assert!(!exists(&engine, "stale_r").await, "its uncommitted replacement pruned");
        assert_eq!(run_status(&engine, stale_run), "failed");
        // A retry of the reaped request starts over.
        let retry_replacement = drawer("stale_r2", WING, "mcp");
        begin_fresh(
            &engine,
            &request(CorrectionKind::Corrected, &["s"], Some(&retry_replacement), "stale"),
        )
        .await;

        assert_eq!(
            any_state(&engine, &fresh.correction_id).unwrap().state,
            CorrectionState::Pending
        );
        assert!(matches!(
            engine
                .begin_correction(&request(
                    CorrectionKind::Corrected,
                    &["f"],
                    Some(&fresh_replacement),
                    "fresh"
                ))
                .await
                .unwrap(),
            BeginCorrection::Resume(_)
        ));

        assert_eq!(store(&engine).get_correction(&resumed.correction_id).unwrap(), Some(resumed));
        assert!(exists(&engine, "resumed_r").await, "a committed replacement survives reconcile");
        assert_eq!(run_status(&engine, first_run), "failed");
        assert!(head_of(&engine, "m").is_some());
    }

    #[tokio::test]
    async fn committed_rows_cannot_be_updated_or_deleted() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let record =
            correct(&engine, &request(CorrectionKind::Retracted, &["a"], None, "op"), None).await;
        let connection = store(&engine).open_connection().unwrap();
        assert!(
            connection
                .execute(
                    "UPDATE drawer_corrections SET reason = 'x' WHERE correction_id = ?1",
                    [&record.correction_id]
                )
                .is_err()
        );
        assert!(
            connection
                .execute(
                    "DELETE FROM drawer_corrections WHERE correction_id = ?1",
                    [&record.correction_id]
                )
                .is_err()
        );
        // The reap never touches committed rows, however old.
        assert_eq!(
            store(&engine)
                .reap_stale_pending_corrections(OffsetDateTime::now_utc() + Duration::days(1))
                .unwrap(),
            0
        );
        assert!(store(&engine).get_correction(&record.correction_id).unwrap().is_some());
    }

    #[test]
    fn derived_operation_ids_ignore_the_proposed_replacement_id_and_the_caller_key() {
        let b = drawer("b", WING, "mcp");
        let mut other = drawer("other-id", WING, "mcp");
        other.content_hash = b.content_hash.clone();
        let first = request(CorrectionKind::Corrected, &["a"], Some(&b), "one");
        let retry = request(CorrectionKind::Corrected, &["a"], Some(&other), "two");
        let derived = derived_correction_operation_id(&first).unwrap();
        assert!(derived.starts_with(DERIVED_OPERATION_ID_PREFIX));
        assert!(derived.len() <= MAX_CORRECTION_OPERATION_ID_BYTES);
        assert_eq!(derived, derived_correction_operation_id(&retry).unwrap());
        let mut changed = first.clone();
        changed.reason = "another reason".to_owned();
        assert_ne!(derived, derived_correction_operation_id(&changed).unwrap());
        // Trimming is applied as storage applies it.
        let mut padded = first.clone();
        padded.reason = format!("  {}  ", first.reason);
        assert_eq!(derived, derived_correction_operation_id(&padded).unwrap());

        let w = derived_withdrawal_operation_id(&withdrawal("corr_x", "a")).unwrap();
        assert_eq!(w, derived_withdrawal_operation_id(&withdrawal("corr_x", "b")).unwrap());
        assert_ne!(w, derived_withdrawal_operation_id(&withdrawal("corr_y", "a")).unwrap());
    }

    #[tokio::test]
    async fn correction_by_operation_sees_pending_and_committed_rows() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        let b = drawer("b", WING, "mcp");
        let request = request(CorrectionKind::Corrected, &["a"], Some(&b), "op");
        assert!(engine.correction_by_operation(&request.actor, "op").unwrap().is_none());
        let pending = begin_fresh(&engine, &request).await;
        let found = engine.correction_by_operation(&request.actor, "op").unwrap().unwrap();
        assert_eq!(found.state, CorrectionState::Pending);
        assert_eq!(found.replacement_id, pending.replacement_id);
        // Another actor's scope does not see it.
        assert!(engine.correction_by_operation(&actor_named("someone"), "op").unwrap().is_none());
        complete(&engine, &pending, Some(&b)).await;
        let found = engine.correction_by_operation(&request.actor, "op").unwrap().unwrap();
        assert_eq!(found.state, CorrectionState::Committed);
    }

    #[test]
    fn correction_id_format_is_checked() {
        assert!(is_valid_correction_id(&new_correction_id()));
        assert!(!is_valid_correction_id("corr_x"));
        assert!(!is_valid_correction_id("corr_0123456789ABCDEF0123456789abcdef"));
        assert!(!is_valid_correction_id("drawer_0123456789abcdef0123456789abcdef"));
    }

    #[tokio::test]
    async fn a_supplied_correction_id_is_stored_validated_and_refused_when_taken() {
        let (_dir, engine) = open().await;
        file(&engine, "a").await;
        file(&engine, "c").await;
        let supplied = new_correction_id();

        let mut bad = request(CorrectionKind::Retracted, &["a"], None, "bad");
        bad.correction_id = Some("corr_nope".to_owned());
        assert!(matches!(
            begin_rejected(&engine, &bad).await,
            CorrectionRejection::InvalidInput { .. }
        ));

        let mut first = request(CorrectionKind::Retracted, &["a"], None, "one");
        first.correction_id = Some(supplied.clone());
        let record = correct(&engine, &first, None).await;
        assert_eq!(record.correction_id, supplied);
        // A retry with the same ID replays; one naming another ID is a different request.
        assert!(matches!(
            engine.begin_correction(&first).await.unwrap(),
            BeginCorrection::Replay(_)
        ));
        let mut renamed = first.clone();
        renamed.correction_id = Some(new_correction_id());
        assert!(matches!(
            begin_rejected(&engine, &renamed).await,
            CorrectionRejection::OperationReused { .. }
        ));
        // Another request may not reuse the ID.
        let mut other = request(CorrectionKind::Retracted, &["c"], None, "two");
        other.correction_id = Some(supplied.clone());
        assert_eq!(
            begin_rejected(&engine, &other).await,
            CorrectionRejection::CorrectionIdTaken { correction_id: supplied.clone() }
        );

        // Withdrawals take a supplied ID by the same rules.
        let withdrawal_id = new_correction_id();
        let mut withdraw = withdrawal(&supplied, "w");
        withdraw.withdrawal_id = Some(withdrawal_id.clone());
        let WithdrawCorrection::Committed(row) = engine.withdraw_correction(&withdraw).await.unwrap()
        else {
            panic!("expected a committed withdrawal");
        };
        assert_eq!(row.correction_id, withdrawal_id);
        let corrected_c = correct(&engine, &request(CorrectionKind::Retracted, &["c"], None, "three"), None).await;
        let mut taken = withdrawal(&corrected_c.correction_id, "w2");
        taken.withdrawal_id = Some(withdrawal_id.clone());
        assert!(matches!(
            engine.withdraw_correction(&taken).await.unwrap(),
            WithdrawCorrection::Rejected(CorrectionRejection::CorrectionIdTaken { .. })
        ));
    }
}
