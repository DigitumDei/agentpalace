//! The correction step of ordinary search (issue #156, "Search and duplicates").
//!
//! Ranking does not know about corrections. Callers ask the ranker for
//! [`CORRECTION_FETCH_FACTOR`] × `limit` hits and pass them, best first, to
//! [`apply_corrections`], which reads the committed correction chains of those hits in one
//! read transaction and returns the page:
//!
//! - **Swap:** a hit whose drawer has a head is replaced by its chain's end, the current
//!   account, which lists the hit under `replaces`.
//! - **Similarity:** a current account that stands for replaced hits reports the best score
//!   among them (`similarity_source: "replaced"`), unless it also matched itself at a better
//!   rank than all of them, when it keeps its own score.
//! - **Collapse:** a current account appears once, at the best rank of itself and the hits it
//!   stands for, with every replaced hit listed.
//! - **Retraction:** a hit whose chain ends in a retraction is dropped from the results and
//!   listed, without its body, in `retracted`.
//! - **Changed target:** a correction applies to the body it pinned. A hit whose stored content
//!   hash differs from the hash its head pinned is returned as itself with a `correction`
//!   marker; a chain stops at the first link whose body changed, and that drawer stands.
//! - **Deleted replacement:** a hit whose chain reaches a replacement that no longer exists is
//!   returned unswapped with `replacement_missing`.
//! - **Page:** the result is cut to `limit`; swaps and drops can leave a short page, and no
//!   second fetch is made.
//!
//! The step lives in this crate because every local search path (MCP, CLI, and the HTTP
//! server) already depends on it and calls the ranker through it; the step needs only the
//! drawer store and the correction store, both from `agentpalace-storage`.
//!
//! # Attribution
//!
//! This work is motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing
//! of Long-Horizon Multi-Agent Systems*, arXiv:2609.17320v1 (2026), Section 5.1.2. The
//! behaviour here is this project's design; the authors did not propose it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use agentpalace_core::{
    AgentLabel, DrawerId, DrawerRecord, OwnerSummary, RoomId, SearchResult, WingId,
};
use agentpalace_storage::{
    CorrectionActor, CorrectionChain, CorrectionChainEnd, CorrectionKind, CorrectionRecord,
    CorrectionRejection, DrawerCorrectionStore, DrawerFilter, DrawerStore, StorageError,
};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime};

use crate::{Result, search_result_from_record};

/// How many times `limit` hits the ranker is asked for before the correction step, so swaps
/// and drops rarely leave the page short.
pub const CORRECTION_FETCH_FACTOR: usize = 2;

/// What a committed correction says, as search and duplicate responses report it.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionNote {
    /// The correction's ID.
    pub correction_id: String,
    /// Its kind.
    pub kind: CorrectionKind,
    /// Why.
    pub reason: String,
    /// When a superseded target stopped being true.
    pub valid_to: Option<Date>,
    /// When the correction committed.
    pub recorded_at: Option<OffsetDateTime>,
    /// Who made it.
    pub actor: CorrectionActor,
}

impl CorrectionNote {
    fn from_record(record: &CorrectionRecord) -> Result<Self> {
        let kind = record.kind.ok_or_else(|| {
            StorageError::Invariant(format!(
                "correction `{}` in a chain has no kind",
                record.correction_id
            ))
        })?;
        Ok(Self {
            correction_id: record.correction_id.clone(),
            kind,
            reason: record.reason.clone(),
            valid_to: record.valid_to,
            recorded_at: record.recorded_at,
            actor: record.actor.clone(),
        })
    }

    /// `kind`, `reason`, `recorded_at`, `by` and `correction_id`.
    fn base_json(&self) -> Map<String, Value> {
        let mut object = Map::new();
        object.insert("kind".to_owned(), json!(self.kind.as_str()));
        object.insert("reason".to_owned(), json!(self.reason));
        object.insert("recorded_at".to_owned(), json!(format_time(self.recorded_at)));
        object.insert("by".to_owned(), correction_actor_json(&self.actor));
        object.insert("correction_id".to_owned(), json!(self.correction_id));
        object
    }
}

/// A matched drawer that a current account stands for.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplacedHit {
    /// The matched (corrected) drawer.
    pub drawer_id: DrawerId,
    /// Its score in this search.
    pub similarity: f32,
    /// The correction that replaced it (its head).
    pub note: CorrectionNote,
}

impl ReplacedHit {
    /// One `replaces` entry: `drawer_id`, `similarity`, `kind`, `reason`, `valid_to`,
    /// `recorded_at`, `by`, `correction_id`.
    pub fn to_json(&self) -> Value {
        let mut object = self.note.base_json();
        object.insert("drawer_id".to_owned(), json!(self.drawer_id.as_str()));
        object.insert("similarity".to_owned(), json!(round_similarity(self.similarity)));
        object.insert("valid_to".to_owned(), json!(self.note.valid_to.map(|d| d.to_string())));
        Value::Object(object)
    }
}

/// The correction of a drawer, attached to a result or duplicate match that is returned as
/// itself.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionMarker {
    /// The drawer's head.
    pub note: CorrectionNote,
    /// The current account the chain leads to, if any (none for a retraction or a deleted
    /// replacement).
    pub current_drawer_id: Option<DrawerId>,
    /// Whether the drawer's stored body differs from the body its head pinned.
    pub target_changed: bool,
}

impl CorrectionMarker {
    /// The `correction` member: `kind`, `reason`, `recorded_at`, `by`, `correction_id`,
    /// `current_drawer_id` (null when none) and `target_changed`.
    pub fn to_json(&self) -> Value {
        let mut object = self.note.base_json();
        object.insert(
            "current_drawer_id".to_owned(),
            json!(self.current_drawer_id.as_ref().map(DrawerId::as_str)),
        );
        object.insert("target_changed".to_owned(), json!(self.target_changed));
        Value::Object(object)
    }
}

/// A matched drawer dropped from the results because its chain ends in a retraction.
#[derive(Debug, Clone, PartialEq)]
pub struct RetractedHit {
    /// The matched drawer.
    pub drawer_id: DrawerId,
    /// Its wing.
    pub wing: WingId,
    /// Its room.
    pub room: RoomId,
    /// The retraction.
    pub note: CorrectionNote,
    /// When the chain reached the retraction through replacements: the retracted chain end.
    pub chain_end_id: Option<DrawerId>,
}

impl RetractedHit {
    /// One `retracted` entry: `drawer_id`, `wing`, `room`, `kind`, `reason`, `recorded_at`,
    /// `by`, `correction_id`, and `chain_end_id` when the retraction is not the drawer's own
    /// head.
    pub fn to_json(&self) -> Value {
        let mut object = self.note.base_json();
        object.insert("drawer_id".to_owned(), json!(self.drawer_id.as_str()));
        object.insert("wing".to_owned(), json!(self.wing.as_str()));
        object.insert("room".to_owned(), json!(self.room.as_str()));
        if let Some(end) = &self.chain_end_id {
            object.insert("chain_end_id".to_owned(), json!(end.as_str()));
        }
        Value::Object(object)
    }
}

/// One result of a corrected page.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectedResult {
    /// The drawer shown: the current account, or the hit itself. Its `score` is the
    /// similarity to report.
    pub result: SearchResult,
    /// The matched drawers this result stands for, best rank first. Empty when it stands
    /// for none.
    pub replaces: Vec<ReplacedHit>,
    /// `true` when `result.score` is the best score among `replaces` rather than its own.
    pub similarity_replaced: bool,
    /// Set when the hit is returned as itself because its body changed after its head
    /// pinned it.
    pub correction: Option<CorrectionMarker>,
    /// Set (to the correction ID) when the hit's chain reaches a deleted replacement.
    pub replacement_missing: Option<String>,
}

impl CorrectedResult {
    /// Add the correction members to a result's JSON object: `replaces`,
    /// `similarity_source: "replaced"`, `correction`, and `replacement_missing: true` with
    /// `correction_id`. Each is left out when it does not apply.
    pub fn annotate_json(&self, object: &mut Value) {
        if !self.replaces.is_empty() {
            object["replaces"] =
                Value::Array(self.replaces.iter().map(ReplacedHit::to_json).collect());
        }
        if self.similarity_replaced {
            object["similarity_source"] = json!("replaced");
        }
        if let Some(marker) = &self.correction {
            object["correction"] = marker.to_json();
        }
        if let Some(correction_id) = &self.replacement_missing {
            object["replacement_missing"] = json!(true);
            object["correction_id"] = json!(correction_id);
        }
    }
}

/// A search page after the correction step.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CorrectedSearch {
    /// At most `limit` results, best first.
    pub results: Vec<CorrectedResult>,
    /// Retracted matches ranked above the page cut, best first.
    pub retracted: Vec<RetractedHit>,
}

impl CorrectedSearch {
    /// The response-level `retracted` list, or `None` when it is empty (the member is then
    /// left out).
    pub fn retracted_json(&self) -> Option<Value> {
        (!self.retracted.is_empty())
            .then(|| Value::Array(self.retracted.iter().map(RetractedHit::to_json).collect()))
    }
}

/// `by` for a correction: the owner, credential and asserted agent, in the form provenance
/// format 1 uses for `filed` (see `docs/Provenance.md`).
pub fn correction_actor_json(actor: &CorrectionActor) -> Value {
    let agent = actor.agent.as_ref().map(|agent| AgentLabel {
        name: agent.agent_name.as_str().to_owned(),
        assurance: agent.assurance,
    });
    let credential = actor.credential.as_ref().map(|credential| AgentLabel {
        name: credential.as_str().to_owned(),
        assurance: agentpalace_core::AgentAssurance::CredentialAuthenticated,
    });
    json!({
        "owner": OwnerSummary::from_identity(&actor.owner),
        "credential": credential,
        "agent": agent,
    })
}

/// Where a chain leads after its first link.
enum Tail {
    /// The drawer that stands: the chain's end, or the first later link whose body changed.
    Current(DrawerId),
    /// A retraction; `link` indexes it in the chain.
    Retracted { link: usize },
    /// A replacement that no longer exists; `link` indexes the correction that named it.
    Missing { link: usize },
}

/// Follow `chain` from link `from` (at least 1), using the stored replacement drawers.
fn resolve_tail(
    chain: &CorrectionChain,
    from: usize,
    stored: &HashMap<DrawerId, DrawerRecord>,
) -> Tail {
    for (index, link) in chain.links.iter().enumerate().skip(from) {
        match stored.get(&link.target_id) {
            None => return Tail::Missing { link: index.saturating_sub(1) },
            Some(record) if record.content_hash != link.target_content_hash => {
                return Tail::Current(link.target_id.clone());
            }
            Some(_) => {}
        }
    }
    let last = chain.links.len().saturating_sub(1);
    match &chain.end {
        CorrectionChainEnd::Current(id) | CorrectionChainEnd::Truncated { next: id } => {
            if stored.contains_key(id) {
                Tail::Current(id.clone())
            } else {
                Tail::Missing { link: last }
            }
        }
        CorrectionChainEnd::Retracted => Tail::Retracted { link: last },
    }
}

/// The drawers a set of chains needs read: every later link's target and every end.
fn chain_drawer_ids(chains: &BTreeMap<DrawerId, CorrectionChain>) -> Vec<DrawerId> {
    let mut ids = BTreeSet::new();
    for chain in chains.values() {
        for link in chain.links.iter().skip(1) {
            ids.insert(link.target_id.clone());
        }
        match &chain.end {
            CorrectionChainEnd::Current(id) | CorrectionChainEnd::Truncated { next: id } => {
                ids.insert(id.clone());
            }
            CorrectionChainEnd::Retracted => {}
        }
    }
    ids.into_iter().collect()
}

async fn load_drawers<S: DrawerStore>(
    store: &S,
    ids: Vec<DrawerId>,
) -> Result<HashMap<DrawerId, DrawerRecord>> {
    if ids.is_empty() {
        // An empty ID filter means "no filter" to storage.
        return Ok(HashMap::new());
    }
    Ok(store
        .list_drawers(&DrawerFilter { ids, include_all_views: true, ..DrawerFilter::default() })
        .await?
        .into_iter()
        .map(|record| (record.id.clone(), record))
        .collect())
}

/// One result slot while hits are grouped.
struct Group {
    first_rank: usize,
    /// The drawer this slot shows; `None` only for a hit without an ID.
    target: Option<DrawerId>,
    own: Option<(usize, SearchResult, Option<CorrectionMarker>, Option<String>)>,
    replaces: Vec<(usize, ReplacedHit)>,
}

/// Apply committed corrections to ranked local hits (best first) and cut the page to
/// `limit`. See the module documentation for the rules.
///
/// Reads every hit's chain from `corrections` in one read transaction, then the replacement
/// drawers those chains name from `store` in one query. Hits from another palace must not be
/// passed: their IDs mean nothing to this palace's correction store.
pub async fn apply_corrections<C, S>(
    hits: Vec<SearchResult>,
    corrections: &C,
    store: &S,
    limit: usize,
) -> Result<CorrectedSearch>
where
    C: DrawerCorrectionStore,
    S: DrawerStore,
{
    let ids = hits.iter().filter_map(|hit| hit.drawer_id.clone()).collect::<Vec<_>>();
    let chains = if ids.is_empty() { BTreeMap::new() } else { corrections.correction_chains(&ids)? };
    let stored = load_drawers(store, chain_drawer_ids(&chains)).await?;

    let mut groups: Vec<Group> = Vec::new();
    let mut slot_of: HashMap<DrawerId, usize> = HashMap::new();
    let mut retracted: Vec<(usize, RetractedHit)> = Vec::new();

    // Find or open the slot for `target`, first seen at `rank`.
    fn slot(
        groups: &mut Vec<Group>,
        slot_of: &mut HashMap<DrawerId, usize>,
        target: Option<DrawerId>,
        rank: usize,
    ) -> usize {
        if let Some(id) = &target
            && let Some(index) = slot_of.get(id)
        {
            return *index;
        }
        let index = groups.len();
        if let Some(id) = &target {
            slot_of.insert(id.clone(), index);
        }
        groups.push(Group { first_rank: rank, target, own: None, replaces: Vec::new() });
        index
    }

    for (rank, hit) in hits.into_iter().enumerate() {
        let id = hit.drawer_id.clone();
        let Some(chain) = id.as_ref().and_then(|id| chains.get(id)) else {
            let index = slot(&mut groups, &mut slot_of, id, rank);
            if groups[index].own.is_none() {
                groups[index].own = Some((rank, hit, None, None));
            }
            continue;
        };
        let Some(link0) = chain.links.first() else {
            return Err(StorageError::Invariant("a correction chain has no link".into()).into());
        };
        let note0 = CorrectionNote::from_record(&link0.correction)?;
        let tail = resolve_tail(chain, 1, &stored);

        if hit.content_hash.as_deref() != Some(link0.target_content_hash.as_str()) {
            // Changed target: the correction applies to a body this drawer no longer holds.
            let current = match tail {
                Tail::Current(current) => Some(current),
                Tail::Retracted { .. } | Tail::Missing { .. } => None,
            };
            let marker =
                CorrectionMarker { note: note0, current_drawer_id: current, target_changed: true };
            let index = slot(&mut groups, &mut slot_of, id, rank);
            if groups[index].own.is_none() {
                groups[index].own = Some((rank, hit, Some(marker), None));
            }
            continue;
        }

        match tail {
            Tail::Current(current) => {
                let Some(drawer_id) = id else { continue };
                let index = slot(&mut groups, &mut slot_of, Some(current), rank);
                groups[index]
                    .replaces
                    .push((rank, ReplacedHit { drawer_id, similarity: hit.score, note: note0 }));
            }
            Tail::Missing { link } => {
                let correction_id = chain.links[link].correction.correction_id.clone();
                let index = slot(&mut groups, &mut slot_of, id, rank);
                if groups[index].own.is_none() {
                    groups[index].own = Some((rank, hit, None, Some(correction_id)));
                }
            }
            Tail::Retracted { link } => {
                let Some(drawer_id) = id else { continue };
                let retraction = &chain.links[link];
                retracted.push((
                    rank,
                    RetractedHit {
                        drawer_id,
                        wing: hit.wing,
                        room: hit.room,
                        note: CorrectionNote::from_record(&retraction.correction)?,
                        chain_end_id: (link > 0).then(|| retraction.target_id.clone()),
                    },
                ));
            }
        }
    }

    // Groups were opened in rank order, so they are already ordered by best rank.
    let cut_rank = groups.get(limit).map(|group| group.first_rank);
    let mut results = Vec::with_capacity(limit.min(groups.len()));
    for group in groups.into_iter().take(limit) {
        if group.replaces.is_empty() {
            if let Some((_, result, correction, replacement_missing)) = group.own {
                results.push(CorrectedResult {
                    result,
                    replaces: Vec::new(),
                    similarity_replaced: false,
                    correction,
                    replacement_missing,
                });
            }
            continue;
        }
        let best_replaced_rank =
            group.replaces.iter().map(|(rank, _)| *rank).min().unwrap_or(usize::MAX);
        let best_replaced_score = group
            .replaces
            .iter()
            .map(|(_, replaced)| replaced.similarity)
            .fold(f32::NEG_INFINITY, f32::max);
        let replaces = group.replaces.into_iter().map(|(_, replaced)| replaced).collect();
        let (result, similarity_replaced, correction, replacement_missing) = match group.own {
            Some((own_rank, result, correction, missing)) if own_rank < best_replaced_rank => {
                (result, false, correction, missing)
            }
            Some((_, mut result, correction, missing)) => {
                result.score = best_replaced_score;
                (result, true, correction, missing)
            }
            None => {
                let record = group.target.as_ref().and_then(|id| stored.get(id)).ok_or_else(|| {
                    StorageError::Invariant("a current account was not loaded".into())
                })?;
                // A current account is a replacement or a correction target, and both are
                // authored or diary drawers (mined targets are refused), so its stored body is
                // its text: no locator to resolve, never stale.
                (search_result_from_record(record, best_replaced_score, false), true, None, None)
            }
        };
        results.push(CorrectedResult {
            result,
            replaces,
            similarity_replaced,
            correction,
            replacement_missing,
        });
    }
    let retracted = retracted
        .into_iter()
        .filter(|(rank, _)| cut_rank.is_none_or(|cut| *rank < cut))
        .map(|(_, hit)| hit)
        .collect();
    Ok(CorrectedSearch { results, retracted })
}

/// For each listed `(drawer ID, stored content hash)` that has a head, the `correction` marker
/// a duplicate match on it carries: the head, the current account its chain leads to (if any)
/// and whether its body changed since the head pinned it.
pub async fn correction_markers<C, S>(
    drawers: &[(DrawerId, String)],
    corrections: &C,
    store: &S,
) -> Result<BTreeMap<DrawerId, CorrectionMarker>>
where
    C: DrawerCorrectionStore,
    S: DrawerStore,
{
    if drawers.is_empty() {
        return Ok(BTreeMap::new());
    }
    let ids = drawers.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
    let chains = corrections.correction_chains(&ids)?;
    let stored = load_drawers(store, chain_drawer_ids(&chains)).await?;
    let mut markers = BTreeMap::new();
    for (id, hash) in drawers {
        let Some(chain) = chains.get(id) else { continue };
        let Some(link0) = chain.links.first() else { continue };
        let current = match resolve_tail(chain, 1, &stored) {
            Tail::Current(current) => Some(current),
            Tail::Retracted { .. } | Tail::Missing { .. } => None,
        };
        markers.insert(
            id.clone(),
            CorrectionMarker {
                note: CorrectionNote::from_record(&link0.correction)?,
                current_drawer_id: current,
                target_changed: *hash != link0.target_content_hash,
            },
        );
    }
    Ok(markers)
}

// ─── Response JSON shared by the MCP tools and the HTTP server ────────────────────────────
//
// `agentpalace_correct_drawer` / `agentpalace_get_drawer` and `POST /v1/drawers/corrections` /
// `GET /v1/drawers/{id}` answer with the same members, so both build them here.

/// One correction or withdrawal row as `agentpalace_get_drawer` reports it. With `drawer`, the
/// entry also says whether that drawer's stored body differs from the body the row pinned.
pub fn correction_record_json(
    record: &CorrectionRecord,
    drawer: Option<(&DrawerId, &str)>,
) -> Value {
    let mut value = json!({
        "correction_id": record.correction_id,
        "action": record.action.as_str(),
        "kind": record.kind.map(CorrectionKind::as_str),
        "wing": record.wing.as_str(),
        "room": record.room.as_str(),
        "reason": record.reason,
        "valid_to": record.valid_to.map(|date| date.to_string()),
        "recorded_at": format_time(record.recorded_at),
        "by": correction_actor_json(&record.actor),
        "targets": record.targets.iter().map(|target| json!({
            "drawer_id": target.target_id.as_str(),
            "content_hash": target.content_hash,
        })).collect::<Vec<_>>(),
        "replacement_drawer_id": record.replacement_id.as_ref().map(DrawerId::as_str),
    });
    if record.withdraws_id.is_some() {
        value["withdraws"] = json!(record.withdraws_id);
    } else {
        value["withdrawn"] = record
            .withdrawal
            .as_ref()
            .map_or(Value::Null, |withdrawal| correction_record_json(withdrawal, None));
    }
    if let Some((drawer_id, stored_hash)) = drawer
        && let Some(target) = record.targets.iter().find(|target| target.target_id == *drawer_id)
    {
        value["target_changed"] = json!(target.content_hash != stored_hash);
    }
    value
}

/// The result of a committed (or replayed) correction.
pub fn correction_response_json(record: &CorrectionRecord, replayed: bool) -> Value {
    let mut value = json!({
        "success": true,
        "action": "correct",
        "correction_id": record.correction_id,
        "kind": record.kind.map(CorrectionKind::as_str),
        "wing": record.wing.as_str(),
        "room": record.room.as_str(),
        "targets": record.targets.iter().map(|target| target.target_id.as_str()).collect::<Vec<_>>(),
        "replacement_drawer_id": record.replacement_id.as_ref().map(DrawerId::as_str),
        "reason": record.reason,
        "valid_to": record.valid_to.map(|date| date.to_string()),
        "recorded_at": format_time(record.recorded_at),
        "by": correction_actor_json(&record.actor),
        "operation_id": record.operation_id,
        "replayed": replayed,
    });
    if let Some(withdrawal) = &record.withdrawal {
        value["withdrawn"] = json!({
            "withdrawal_id": withdrawal.correction_id,
            "reason": withdrawal.reason,
            "recorded_at": format_time(withdrawal.recorded_at),
            "by": correction_actor_json(&withdrawal.actor),
        });
        value["message"] = json!(
            "this operation_id already filed this correction, and it has since been withdrawn; nothing was written. Pass a new operation_id to file it again."
        );
    }
    value
}

/// The result of a committed (or replayed) withdrawal.
pub fn withdrawal_response_json(record: &CorrectionRecord, replayed: bool) -> Value {
    json!({
        "success": true,
        "action": "withdraw",
        "withdrawal_id": record.correction_id,
        "correction_id": record.withdraws_id,
        "wing": record.wing.as_str(),
        "room": record.room.as_str(),
        "reason": record.reason,
        "recorded_at": format_time(record.recorded_at),
        "by": correction_actor_json(&record.actor),
        "operation_id": record.operation_id,
        "replayed": replayed,
    })
}

/// Wording that differs between the palace answering a refusal: the local MCP tool (with or
/// without federation) or the HTTP server.
#[derive(Debug, Clone, Copy)]
pub struct RejectionWording<'a> {
    /// `message` of a `targets_missing` refusal.
    pub targets_missing: &'a str,
    /// `message` of a `correction_not_found` refusal.
    pub correction_not_found: &'a str,
}

/// A storage refusal of a correction or withdrawal as response data: `success: false` with a
/// `reason` and the members that explain it. Nothing was stored in any case.
/// [`CorrectionRejection::InvalidInput`] is not data but a parameter error, returned as `Err`
/// with its message.
///
/// `reason: "targets_missing"` is the "target missing" answer federation tells apart from
/// every other refusal (see `docs/Federation.md`).
pub fn correction_rejection_json(
    rejection: CorrectionRejection,
    wording: RejectionWording<'_>,
) -> std::result::Result<Value, String> {
    let mut value = match rejection {
        CorrectionRejection::InvalidInput { message } => return Err(message),
        CorrectionRejection::HeadMismatch { mismatches } => json!({
            "reason": "head_mismatch",
            "message": "expected_heads does not match the targets' current heads; nothing was stored. Pass, for each target that is already corrected, its actual head (`actual_head`), and no entry for a target that is not.",
            "mismatches": mismatches.iter().map(|mismatch| json!({
                "target_id": mismatch.target_id.as_str(),
                "expected_head": mismatch.expected,
                "actual_head": mismatch.actual,
            })).collect::<Vec<_>>(),
        }),
        CorrectionRejection::Cycle { replacement_id, target_id } => json!({
            "reason": "cycle",
            "message": format!("the replacement `{replacement_id}` already leads back to target `{target_id}`; nothing was stored"),
            "replacement_drawer_id": replacement_id.as_str(),
            "target_id": target_id.as_str(),
        }),
        CorrectionRejection::TargetsMissing { target_ids } => json!({
            "reason": "targets_missing",
            "message": wording.targets_missing,
            "target_ids": target_ids.iter().map(DrawerId::as_str).collect::<Vec<_>>(),
        }),
        CorrectionRejection::TargetNotCorrectable { targets } => json!({
            "reason": "target_not_correctable",
            "message": "only authored and diary drawers can be corrected; mined or imported drawers are fixed at their source. Nothing was stored.",
            "targets": targets.iter().map(|target| json!({
                "target_id": target.target_id.as_str(),
                "ingest_mode": target.ingest_mode,
            })).collect::<Vec<_>>(),
        }),
        CorrectionRejection::TargetInAnotherWing { targets } => json!({
            "reason": "target_in_another_wing",
            "message": "all targets of one correction must be in one wing; nothing was stored",
            "targets": targets.iter().map(|target| json!({
                "target_id": target.target_id.as_str(),
                "wing": target.wing.as_str(),
            })).collect::<Vec<_>>(),
        }),
        CorrectionRejection::ReplacementExists { drawer_id } => json!({
            "reason": "replacement_exists",
            "message": "the replacement ID is already in use; retry with a new operation_id",
            "replacement_drawer_id": drawer_id.as_str(),
        }),
        CorrectionRejection::ReplacementIdTaken { drawer_id, content_hash } => json!({
            "reason": "replacement_id_taken",
            "message": "the replacement ID pinned by this operation holds another body; the correction stays pending and was not committed",
            "replacement_drawer_id": drawer_id.as_str(),
            "content_hash": content_hash,
        }),
        CorrectionRejection::OperationReused { operation_id, .. } => json!({
            "reason": "operation_reused",
            "message": "this operation_id was already used with a different request; nothing was stored",
            "operation_id": operation_id,
        }),
        CorrectionRejection::CorrectionIdTaken { correction_id } => json!({
            "reason": "correction_id_taken",
            "message": "the supplied correction ID is already used by another request; nothing was stored",
            "correction_id": correction_id,
        }),
        CorrectionRejection::CorrectionNotFound { correction_id } => json!({
            "reason": "correction_not_found",
            "message": wording.correction_not_found,
            "correction_id": correction_id,
        }),
        CorrectionRejection::CorrectionInAnotherWing { correction_id, wing } => json!({
            "reason": "correction_in_another_wing",
            "message": "the correction is in another wing; nothing was stored",
            "correction_id": correction_id,
            "wing": wing.as_str(),
        }),
        CorrectionRejection::AlreadyWithdrawn { correction_id, withdrawal_id } => json!({
            "reason": "already_withdrawn",
            "message": "the correction was already withdrawn; nothing was stored",
            "correction_id": correction_id,
            "withdrawal_id": withdrawal_id,
        }),
    };
    value["success"] = json!(false);
    Ok(value)
}

/// The correction members of an exact-ID drawer read (`agentpalace_get_drawer`,
/// `GET /v1/drawers/{id}`): `head_correction_id`, `target_changed`, `corrections` (every
/// committed correction naming the drawer, each with its withdrawal), `introduced_by` (the
/// correction whose replacement it is) and `chain` (links with `target_changed` or `missing`,
/// and how the chain ends).
pub async fn drawer_correction_members<C, S>(
    record: &DrawerRecord,
    corrections: &C,
    store: &S,
) -> Result<Map<String, Value>>
where
    C: DrawerCorrectionStore,
    S: DrawerStore,
{
    drawer_correction_members_visible(record, corrections, store, None::<KeepEveryRecord>).await
}

/// The filter type of an unfiltered [`drawer_correction_members_visible`] call.
type KeepEveryRecord = fn(&CorrectionRecord, &HashMap<DrawerId, DrawerRecord>) -> bool;

/// Every drawer a correction record names: its targets, then its replacement.
pub fn correction_named_drawers(record: &CorrectionRecord) -> impl Iterator<Item = &DrawerId> {
    record.targets.iter().map(|target| &target.target_id).chain(record.replacement_id.as_ref())
}

/// [`drawer_correction_members`], keeping only the correction records `visible` accepts.
/// `visible` gets each record and the stored drawers that the reported records name
/// ([`correction_named_drawers`]); a named drawer that no longer exists is absent from the map.
/// `None` keeps every record and reads nothing extra.
///
/// The HTTP server hides a record in a wing the token may not read (a correction's wing is
/// where it was filed, which is not always the drawer's current wing: a drawer may move,
/// issue #88, once its corrections are withdrawn, and its history keeps them) or naming a
/// diary drawer. A hidden record is left out of `corrections` and `introduced_by`, and a
/// chain with any hidden link is left out whole (with its head); what is left then reads as
/// a drawer with less, or no, history.
pub async fn drawer_correction_members_visible<C, S, F>(
    record: &DrawerRecord,
    corrections: &C,
    store: &S,
    visible: Option<F>,
) -> Result<Map<String, Value>>
where
    C: DrawerCorrectionStore,
    S: DrawerStore,
    F: Fn(&CorrectionRecord, &HashMap<DrawerId, DrawerRecord>) -> bool,
{
    let drawer_id = &record.id;
    let mut history = corrections.correction_history(drawer_id)?;
    let mut chain =
        corrections.correction_chains(std::slice::from_ref(drawer_id))?.remove(drawer_id);
    if let Some(visible) = visible {
        let reported = history
            .corrections
            .iter()
            .chain(history.introduced_by.as_ref())
            .chain(chain.iter().flat_map(|chain| chain.links.iter().map(|link| &link.correction)));
        let named = reported
            .flat_map(correction_named_drawers)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let named = load_drawers(store, named).await?;
        history.corrections.retain(|correction| visible(correction, &named));
        if history.introduced_by.as_ref().is_some_and(|correction| !visible(correction, &named)) {
            history.introduced_by = None;
        }
        chain = chain
            .filter(|chain| chain.links.iter().all(|link| visible(&link.correction, &named)));
    }
    // Stored bodies of the chain's later links, to say where a link no longer applies.
    let later = chain
        .as_ref()
        .map(|chain| {
            chain.links.iter().skip(1).map(|link| link.target_id.clone()).collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let stored: HashMap<DrawerId, String> = load_drawers(store, later)
        .await?
        .into_iter()
        .map(|(id, drawer)| (id, drawer.content_hash))
        .collect();
    let head = chain.as_ref().and_then(|chain| chain.links.first());
    let target_changed = head.is_some_and(|link| link.target_content_hash != record.content_hash);
    let chain_json = chain.as_ref().map(|chain| {
        let links = chain
            .links
            .iter()
            .enumerate()
            .map(|(index, link)| {
                let stored_hash = if index == 0 {
                    Some(record.content_hash.as_str())
                } else {
                    stored.get(&link.target_id).map(String::as_str)
                };
                let mut entry = json!({
                    "drawer_id": link.target_id.as_str(),
                    "correction_id": link.correction.correction_id,
                    "kind": link.correction.kind.map(CorrectionKind::as_str),
                });
                match stored_hash {
                    Some(hash) => entry["target_changed"] = json!(hash != link.target_content_hash),
                    None => entry["missing"] = json!(true),
                }
                entry
            })
            .collect::<Vec<_>>();
        let end = match &chain.end {
            CorrectionChainEnd::Current(id) => json!({"kind": "current", "drawer_id": id.as_str()}),
            CorrectionChainEnd::Retracted => json!({"kind": "retracted"}),
            CorrectionChainEnd::Truncated { next } => {
                json!({"kind": "truncated", "drawer_id": next.as_str()})
            }
        };
        json!({"links": links, "end": end})
    });
    let own = Some((drawer_id, record.content_hash.as_str()));
    let mut members = Map::new();
    members.insert(
        "head_correction_id".to_owned(),
        json!(head.map(|link| link.correction.correction_id.as_str())),
    );
    members.insert("target_changed".to_owned(), json!(target_changed));
    members.insert(
        "corrections".to_owned(),
        Value::Array(
            history.corrections.iter().map(|correction| correction_record_json(correction, own)).collect(),
        ),
    );
    members.insert(
        "introduced_by".to_owned(),
        history
            .introduced_by
            .as_ref()
            .map_or(Value::Null, |correction| correction_record_json(correction, None)),
    );
    members.insert("chain".to_owned(), chain_json.unwrap_or(Value::Null));
    Ok(members)
}

fn format_time(value: Option<OffsetDateTime>) -> Option<String> {
    value.and_then(|value| value.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok())
}

/// Three decimals, as every search response reports `similarity`.
fn round_similarity(value: f32) -> f32 {
    (value * 1_000.0).round() / 1_000.0
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;

    use agentpalace_core::{
        AgentAttribution, DrawerId, DrawerRecord, EmbeddingProfile, OwnerIdentity, RoomId,
        SearchResult, WingId, hash_text,
    };
    use agentpalace_storage::{
        BeginCorrection, CompleteCorrection, CorrectionActor, CorrectionKind, CorrectionRecord,
        DrawerStore, DuplicateStrategy, IngestCommitRequest, NewCorrection, NewWithdrawal,
        ProposedReplacement, StorageEngine, WithdrawCorrection,
    };
    use serde_json::json;
    use tempfile::TempDir;
    use time::OffsetDateTime;

    use super::{CorrectedSearch, apply_corrections, correction_markers};
    use crate::search_result_from_record;

    const WING: &str = "wing_alpha";

    async fn open() -> (TempDir, StorageEngine) {
        let dir = tempfile::tempdir().unwrap();
        let engine = StorageEngine::open(dir.path(), EmbeddingProfile::Balanced).await.unwrap();
        (dir, engine)
    }

    fn did(id: &str) -> DrawerId {
        DrawerId::new(id).unwrap()
    }

    fn drawer(id: &str, room: &str) -> DrawerRecord {
        let content = format!("body of {id}");
        DrawerRecord {
            id: did(id),
            wing: WingId::new(WING).unwrap(),
            room: RoomId::new(room).unwrap(),
            hall: None,
            date: None,
            source_file: String::new(),
            chunk_index: 0,
            ingest_mode: "mcp".to_owned(),
            extract_mode: None,
            added_by: "tester".to_owned(),
            filed_at: OffsetDateTime::now_utc(),
            importance: None,
            emotional_weight: None,
            weight: None,
            content_hash: hash_text(&content),
            content,
            embedding: vec![0.5; EmbeddingProfile::Balanced.metadata().dimensions],
            locator: None,
            view_metadata: None,
            provenance: None,
        }
    }

    fn ingest(record: &DrawerRecord) -> IngestCommitRequest {
        IngestCommitRequest {
            ingest_kind: "mcp_write".to_owned(),
            source_key: format!("mcp:{}", record.id),
            source_file: record.source_file.clone(),
            content_hash: record.content_hash.clone(),
            drawers: vec![record.clone()],
            duplicate_strategy: DuplicateStrategy::Error,
        }
    }

    async fn file(engine: &StorageEngine, id: &str) -> DrawerRecord {
        let record = drawer(id, "notes");
        engine.commit_ingest(ingest(&record)).await.unwrap();
        record
    }

    fn actor() -> CorrectionActor {
        CorrectionActor {
            owner: OwnerIdentity::Local,
            agent: Some(AgentAttribution::caller_asserted("fixer").unwrap()),
            credential: None,
        }
    }

    /// Begin and complete a correction of `targets`; `replacement` is filed by it.
    async fn correct(
        engine: &StorageEngine,
        kind: CorrectionKind,
        targets: &[&str],
        expected: &[(&str, &str)],
        replacement: Option<&DrawerRecord>,
        operation_id: &str,
    ) -> CorrectionRecord {
        let request = NewCorrection {
            kind,
            wing: WingId::new(WING).unwrap(),
            targets: targets.iter().map(|id| did(id)).collect(),
            expected_heads: expected
                .iter()
                .map(|(target, head)| (did(target), (*head).to_owned()))
                .collect::<BTreeMap<_, _>>(),
            replacement: replacement.map(|record| ProposedReplacement {
                drawer_id: record.id.clone(),
                room: record.room.clone(),
                content_hash: record.content_hash.clone(),
            }),
            reason: format!("reason {operation_id}"),
            valid_to: None,
            actor: actor(),
            operation_id: operation_id.to_owned(),
            correction_id: None,
        };
        let BeginCorrection::Fresh(record) = engine.begin_correction(&request).await.unwrap()
        else {
            panic!("expected a fresh correction");
        };
        let CompleteCorrection::Committed(record) = engine
            .complete_correction(&record.correction_id, replacement.map(ingest))
            .await
            .unwrap()
        else {
            panic!("expected a committed correction");
        };
        record
    }

    fn hit(record: &DrawerRecord, score: f32) -> SearchResult {
        search_result_from_record(record, score, false)
    }

    async fn page(
        engine: &StorageEngine,
        hits: Vec<SearchResult>,
        limit: usize,
    ) -> CorrectedSearch {
        apply_corrections(hits, engine.operational_store(), engine.drawer_store(), limit)
            .await
            .unwrap()
    }

    fn ids(page: &CorrectedSearch) -> Vec<String> {
        page.results
            .iter()
            .map(|entry| entry.result.drawer_id.as_ref().unwrap().as_str().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn uncorrected_hits_pass_through_unchanged() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let b = file(&engine, "b").await;
        let hits = vec![hit(&a, 0.9), hit(&b, 0.8)];
        let result = page(&engine, hits.clone(), 5).await;
        assert_eq!(result.results.len(), 2);
        assert_eq!(result.results[0].result, hits[0]);
        assert!(result.results.iter().all(|entry| entry.replaces.is_empty()
            && !entry.similarity_replaced
            && entry.correction.is_none()
            && entry.replacement_missing.is_none()));
        assert!(result.retracted.is_empty());
        assert!(result.retracted_json().is_none());
        let mut object = json!({});
        result.results[0].annotate_json(&mut object);
        assert_eq!(object, json!({}), "no correction member applies to an uncorrected hit");
    }

    #[tokio::test]
    async fn a_corrected_hit_is_swapped_for_its_replacement_in_another_room() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let other = file(&engine, "other").await;
        let replacement = drawer("r", "elsewhere");
        let record =
            correct(&engine, CorrectionKind::Corrected, &["a"], &[], Some(&replacement), "1").await;

        let result = page(&engine, vec![hit(&a, 0.9), hit(&other, 0.5)], 5).await;
        assert_eq!(ids(&result), ["r", "other"]);
        let swapped = &result.results[0];
        assert_eq!(swapped.result.room.as_str(), "elsewhere");
        assert_eq!(swapped.result.content, replacement.content);
        assert_eq!(swapped.result.score, 0.9);
        assert!(swapped.similarity_replaced);
        assert_eq!(swapped.replaces.len(), 1);
        assert_eq!(swapped.replaces[0].drawer_id, did("a"));
        assert_eq!(swapped.replaces[0].note.correction_id, record.correction_id);

        let mut object = json!({"drawer_id": "r"});
        swapped.annotate_json(&mut object);
        assert_eq!(object["similarity_source"], "replaced");
        let entry = &object["replaces"][0];
        assert_eq!(entry["drawer_id"], "a");
        assert_eq!(entry["similarity"], json!(0.9_f32));
        assert_eq!(entry["kind"], "corrected");
        assert_eq!(entry["reason"], "reason 1");
        assert_eq!(entry["valid_to"], json!(null));
        assert_eq!(entry["correction_id"], record.correction_id.as_str());
        assert!(entry["recorded_at"].is_string());
        assert_eq!(
            entry["by"],
            json!({
                "owner": {"id": null, "email_at_write": null, "status": "local"},
                "credential": null,
                "agent": {"name": "fixer", "assurance": "caller_asserted"},
            })
        );
        assert!(object.get("correction").is_none());
        assert!(object.get("replacement_missing").is_none());
    }

    #[tokio::test]
    async fn a_replacement_that_also_matched_appears_once_at_its_best_rank() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let x = file(&engine, "x").await;
        let replacement = drawer("r", "notes");
        correct(&engine, CorrectionKind::Superseded, &["a"], &[], Some(&replacement), "1").await;

        // The replacement matched better than the drawer it replaces: its own score stands.
        let result =
            page(&engine, vec![hit(&replacement, 0.95), hit(&x, 0.9), hit(&a, 0.7)], 5).await;
        assert_eq!(ids(&result), ["r", "x"]);
        assert_eq!(result.results[0].result.score, 0.95);
        assert!(!result.results[0].similarity_replaced);
        assert_eq!(result.results[0].replaces.len(), 1);
        let mut object = json!({});
        result.results[0].annotate_json(&mut object);
        assert!(object.get("similarity_source").is_none());

        // The replaced drawer matched better: the result takes its rank and score.
        let result =
            page(&engine, vec![hit(&a, 0.9), hit(&x, 0.85), hit(&replacement, 0.6)], 5).await;
        assert_eq!(ids(&result), ["r", "x"]);
        assert_eq!(result.results[0].result.score, 0.9);
        assert!(result.results[0].similarity_replaced);
    }

    #[tokio::test]
    async fn several_hits_leading_to_one_replacement_collapse_into_one_result() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let b = file(&engine, "b").await;
        let x = file(&engine, "x").await;
        let replacement = drawer("r", "notes");
        correct(&engine, CorrectionKind::Corrected, &["a", "b"], &[], Some(&replacement), "1")
            .await;

        let result = page(&engine, vec![hit(&x, 0.95), hit(&b, 0.9), hit(&a, 0.92)], 5).await;
        assert_eq!(ids(&result), ["x", "r"]);
        let merged = &result.results[1];
        // Best score among the replaced drawers, listed in rank order.
        assert_eq!(merged.result.score, 0.92);
        assert_eq!(
            merged.replaces.iter().map(|r| r.drawer_id.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
    }

    #[tokio::test]
    async fn a_chain_shows_its_end_and_lists_the_matched_drawers() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let b = drawer("b", "notes");
        let c = drawer("c", "notes");
        let first = correct(&engine, CorrectionKind::Corrected, &["a"], &[], Some(&b), "1").await;
        let second =
            correct(&engine, CorrectionKind::Superseded, &["b"], &[], Some(&c), "2").await;

        let result = page(&engine, vec![hit(&a, 0.9), hit(&b, 0.8)], 5).await;
        assert_eq!(ids(&result), ["c"]);
        let replaces = &result.results[0].replaces;
        assert_eq!(replaces[0].drawer_id, did("a"));
        assert_eq!(replaces[0].note.correction_id, first.correction_id);
        assert_eq!(replaces[1].drawer_id, did("b"));
        assert_eq!(replaces[1].note.correction_id, second.correction_id);
    }

    #[tokio::test]
    async fn retractions_are_dropped_and_listed_including_at_a_chain_end() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let x = file(&engine, "x").await;
        let t = file(&engine, "t").await;
        let b = drawer("b", "other-room");
        let retract_a = correct(&engine, CorrectionKind::Retracted, &["a"], &[], None, "1").await;
        correct(&engine, CorrectionKind::Corrected, &["t"], &[], Some(&b), "2").await;
        let retract_b = correct(&engine, CorrectionKind::Retracted, &["b"], &[], None, "3").await;

        let result = page(&engine, vec![hit(&a, 0.9), hit(&x, 0.8), hit(&t, 0.7)], 5).await;
        assert_eq!(ids(&result), ["x"]);
        assert_eq!(result.retracted.len(), 2);
        let own = &result.retracted[0];
        assert_eq!(own.drawer_id, did("a"));
        assert_eq!(own.note.correction_id, retract_a.correction_id);
        assert_eq!(own.chain_end_id, None);
        let chained = &result.retracted[1];
        assert_eq!(chained.drawer_id, did("t"));
        assert_eq!(chained.note.correction_id, retract_b.correction_id);
        assert_eq!(chained.chain_end_id, Some(did("b")));

        let listed = result.retracted_json().unwrap();
        assert_eq!(listed[0]["drawer_id"], "a");
        assert_eq!(listed[0]["wing"], WING);
        assert_eq!(listed[0]["room"], "notes");
        assert_eq!(listed[0]["kind"], "retracted");
        assert_eq!(listed[0]["reason"], "reason 1");
        assert!(listed[0].get("chain_end_id").is_none());
        assert!(listed[0].get("text").is_none(), "retracted entries carry no body");
        assert_eq!(listed[1]["chain_end_id"], "b");
        assert_eq!(listed[1]["reason"], "reason 3");
    }

    #[tokio::test]
    async fn a_changed_target_is_returned_as_itself_with_a_marker() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let replacement = drawer("r", "notes");
        let record = correct(&engine, CorrectionKind::Retracted, &["a"], &[], None, "1").await;
        let mut edited = hit(&a, 0.9);
        edited.content_hash = Some(hash_text("a new body"));
        let result = page(&engine, vec![edited], 5).await;
        assert_eq!(ids(&result), ["a"]);
        assert!(result.retracted.is_empty());
        let marker = result.results[0].correction.as_ref().unwrap();
        assert!(marker.target_changed);
        assert_eq!(marker.note.correction_id, record.correction_id);
        assert_eq!(marker.current_drawer_id, None);
        let mut object = json!({});
        result.results[0].annotate_json(&mut object);
        assert_eq!(object["correction"]["target_changed"], true);
        assert_eq!(object["correction"]["kind"], "retracted");
        assert!(object.get("replaces").is_none());

        // With a replacement, the marker names the current account.
        let b = file(&engine, "b").await;
        correct(&engine, CorrectionKind::Corrected, &["b"], &[], Some(&replacement), "2").await;
        let mut edited = hit(&b, 0.9);
        edited.content_hash = Some(hash_text("b edited"));
        let result = page(&engine, vec![edited], 5).await;
        assert_eq!(ids(&result), ["b"]);
        assert_eq!(
            result.results[0].correction.as_ref().unwrap().current_drawer_id,
            Some(did("r"))
        );
    }

    #[tokio::test]
    async fn a_deleted_replacement_leaves_the_hit_unswapped() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let replacement = drawer("r", "notes");
        let record =
            correct(&engine, CorrectionKind::Corrected, &["a"], &[], Some(&replacement), "1").await;
        engine.drawer_store().delete_drawers(&[did("r")]).await.unwrap();
        let result = page(&engine, vec![hit(&a, 0.9)], 5).await;
        assert_eq!(ids(&result), ["a"]);
        assert_eq!(
            result.results[0].replacement_missing.as_deref(),
            Some(record.correction_id.as_str())
        );
        let mut object = json!({});
        result.results[0].annotate_json(&mut object);
        assert_eq!(object["replacement_missing"], true);
        assert_eq!(object["correction_id"], record.correction_id.as_str());
    }

    #[tokio::test]
    async fn withdrawal_brings_the_target_back() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let replacement = drawer("r", "notes");
        let record =
            correct(&engine, CorrectionKind::Corrected, &["a"], &[], Some(&replacement), "1").await;
        let WithdrawCorrection::Committed(_) = engine
            .withdraw_correction(&NewWithdrawal {
                correction_id: record.correction_id.clone(),
                wing: WingId::new(WING).unwrap(),
                reason: "wrong".to_owned(),
                actor: actor(),
                operation_id: "w".to_owned(),
                withdrawal_id: None,
            })
            .await
            .unwrap()
        else {
            panic!("expected a committed withdrawal");
        };
        let result = page(&engine, vec![hit(&a, 0.9)], 5).await;
        assert_eq!(ids(&result), ["a"]);
        assert!(result.results[0].replaces.is_empty());
    }

    #[tokio::test]
    async fn the_page_is_cut_after_the_swap_and_may_be_short() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let b = file(&engine, "b").await;
        let c = file(&engine, "c").await;
        let d = file(&engine, "d").await;
        let replacement = drawer("r", "notes");
        correct(&engine, CorrectionKind::Corrected, &["a", "b"], &[], Some(&replacement), "1")
            .await;
        correct(&engine, CorrectionKind::Retracted, &["d"], &[], None, "2").await;

        // Four hits for a limit of one: a and b collapse into r, c follows and is cut; d is
        // retracted below the cut, so it is not listed.
        let result =
            page(&engine, vec![hit(&a, 0.9), hit(&b, 0.8), hit(&c, 0.7), hit(&d, 0.6)], 1).await;
        assert_eq!(ids(&result), ["r"]);
        assert!(result.retracted.is_empty(), "a retraction below the cut is not listed");

        // A short page: swaps and drops leave fewer results than the limit.
        let result = page(&engine, vec![hit(&a, 0.9), hit(&b, 0.8), hit(&d, 0.6)], 3).await;
        assert_eq!(ids(&result), ["r"]);
        assert_eq!(result.retracted.len(), 1);
    }

    #[tokio::test]
    async fn duplicate_markers_report_heads_and_changed_bodies() {
        let (_dir, engine) = open().await;
        let a = file(&engine, "a").await;
        let b = file(&engine, "b").await;
        let plain = file(&engine, "plain").await;
        let replacement = drawer("r", "notes");
        let corrected =
            correct(&engine, CorrectionKind::Corrected, &["a"], &[], Some(&replacement), "1").await;
        let retracted = correct(&engine, CorrectionKind::Retracted, &["b"], &[], None, "2").await;
        let markers = correction_markers(
            &[
                (a.id.clone(), a.content_hash.clone()),
                (b.id.clone(), "changed".to_owned()),
                (plain.id.clone(), plain.content_hash.clone()),
            ],
            engine.operational_store(),
            engine.drawer_store(),
        )
        .await
        .unwrap();
        assert_eq!(markers.len(), 2);
        let on_a = &markers[&did("a")];
        assert_eq!(on_a.note.correction_id, corrected.correction_id);
        assert_eq!(on_a.current_drawer_id, Some(did("r")));
        assert!(!on_a.target_changed);
        let on_b = &markers[&did("b")];
        assert_eq!(on_b.note.correction_id, retracted.correction_id);
        assert_eq!(on_b.current_drawer_id, None);
        assert!(on_b.target_changed);
        assert_eq!(on_b.to_json()["current_drawer_id"], json!(null));
    }
}
