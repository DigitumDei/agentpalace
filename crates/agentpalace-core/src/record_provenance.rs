//! Read-side provenance for drawer results (issue #157 phase A, format 1).
//!
//! [`RecordProvenance`] is the one object every drawer-returning retrieval path
//! emits as `provenance`: local MCP, the CLI, the HTTP server, and combined
//! results merged by the MCP client. It is assembled at read time from the
//! stored row plus the reader's point of view, so the same record has the same
//! field meanings on every path. The contract is documented in
//! `docs/Provenance.md`; the design is `docs/design/157-provenance-phase-a.md`.
//!
//! The format separates who *holds* a copy (reader-relative, never stored) from
//! where the content was *first filed*, keeps credential-authenticated
//! identities apart from caller-asserted labels, and states unknown values as
//! explicit nulls. It describes where material came from; it grants nothing.
//! No field here is authorization, and the format is not a prompt-injection
//! defence.
//!
//! Motivation (not the format itself) credited to Deepak Akkil et al.,
//! *Emergence World: Adversarial Stress-Testing of Long-Horizon Multi-Agent
//! Systems*, arXiv:2609.17320v1 (2026). The format is an AgentPalace adaptation
//! that the authors did not propose or evaluate.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::provenance::{
    AgentAssurance, AgentName, OwnerIdentity, OwnerSummary, PersistedProvenance,
    ProvenanceResponse, ProvenanceResponseEvent, SourceAuthor, SourceReference, StorageOrigin,
};
use crate::search::DrawerRecord;

/// Format number written in every [`RecordProvenance`].
pub const RECORD_PROVENANCE_FORMAT: u32 = 1;

/// Maximum number of nested `upstream` objects kept on one result. Deeper
/// chains are cut at this depth and the cut level reports `truncated: true`.
pub const MAX_UPSTREAM_DEPTH: usize = 4;

/// The `held_by.origin` value for a copy held by the answering palace itself.
pub const LOCAL_ORIGIN: &str = "local";

/// Sentinel `origin_id` that rows written before 0.3 store for "this palace".
pub const LEGACY_LOCAL_ORIGIN_ID: &str = "local";

/// Prefix of every reader-relative remote label, `remote:<name>`.
pub const REMOTE_ORIGIN_PREFIX: &str = "remote:";

/// Format a remote's configured name as a reader-relative origin, `remote:<name>`.
pub fn remote_origin(name: &str) -> String {
    if name.starts_with(REMOTE_ORIGIN_PREFIX) {
        name.to_owned()
    } else {
        format!("{REMOTE_ORIGIN_PREFIX}{name}")
    }
}

/// Which palace holds the copy that answered, from the reader's point of view.
///
/// Computed at read time; never stored and never taken from a remote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldBy {
    /// `"local"` or `"remote:<name>"`, using the reader's own name for the remote.
    pub origin: String,
    /// Palace ID of the holding palace, or `null` when it is not known (for
    /// example an older remote that does not report one).
    pub palace_id: Option<String>,
}

/// Whether the content was first filed here, elsewhere, or somewhere unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentOriginKind {
    /// First filed on the palace that holds this copy.
    Local,
    /// First filed on another palace and reached this one through federation.
    Federated,
    /// Not recorded. Rows written before 0.3 without stored provenance report this.
    Unknown,
}

/// Where the content was first filed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentOrigin {
    /// Local, federated or unknown.
    pub kind: ContentOriginKind,
    /// Palace ID of the palace where the content was first filed, or `null`.
    pub palace_id: Option<String>,
    /// The record's ID on that palace, or `null`. `null` for content first filed on
    /// the holding palace. A replica (issue #212) shares the filing palace's ID.
    pub record_id: Option<String>,
    /// For content read through a remote: the reader-relative `remote:<name>` it came
    /// through. `null` for content first filed on the holding palace, and for a
    /// replica held by the answering palace (its first-filing palace is `palace_id`).
    pub via: Option<String>,
    /// For a replica (issue #212): when the content was first filed on `palace_id` (RFC
    /// 3339, UTC), as the palace that replicated it stated. Asserted, not authenticated.
    /// `null` when the sender stated none, and for everything that is not a replica: there
    /// `filed.at` already is the first filing. On a replica `filed.at` is the delivery.
    #[serde(default)]
    pub filed_at: Option<String>,
}

impl ContentOrigin {
    fn unknown() -> Self {
        Self {
            kind: ContentOriginKind::Unknown,
            palace_id: None,
            record_id: None,
            via: None,
            filed_at: None,
        }
    }
}

/// An agent or credential label with its assurance level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLabel {
    /// The label, verbatim.
    pub name: String,
    /// `caller_asserted` or `credential_authenticated`.
    pub assurance: AgentAssurance,
}

impl AgentLabel {
    fn asserted(name: impl Into<String>) -> Self {
        Self { name: name.into(), assurance: AgentAssurance::CallerAsserted }
    }

    fn credential(name: &AgentName) -> Self {
        Self { name: name.to_string(), assurance: AgentAssurance::CredentialAuthenticated }
    }
}

/// Who filed the record and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiledProvenance {
    /// Filing time (RFC 3339, UTC). For mined rows this is the mining time.
    pub at: Option<String>,
    /// How the row was written (`mcp`, `diary`, `projects`, `federation_write`, ...).
    pub mode: Option<String>,
    /// Owner status: authenticated, local or unknown. Never inferred from an agent.
    pub owner: OwnerSummary,
    /// Credential identity the transport authenticated, or `null`.
    pub credential: Option<AgentLabel>,
    /// Caller-asserted agent label, or `null`.
    pub agent: Option<AgentLabel>,
}

/// What the content cites as its source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceProvenance {
    /// Source file path as stored, or `null`.
    pub file: Option<String>,
    /// Author of the original source, or `null`.
    pub author: Option<SourceAuthor>,
    /// References recorded for the source. Empty means none were recorded, which
    /// is not evidence that the content has no source.
    pub refs: Vec<SourceReference>,
    /// Authored or event date (`YYYY-MM-DD`), or `null`.
    pub date: Option<String>,
    /// `true` when a mined source file changed since mining.
    pub stale: bool,
}

/// Provenance format 1 for one drawer result. See the module documentation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordProvenance {
    /// Always [`RECORD_PROVENANCE_FORMAT`].
    pub format: u32,
    /// Which palace holds the copy that answered.
    pub held_by: HeldBy,
    /// Where the content was first filed.
    pub content_origin: ContentOrigin,
    /// Who filed it and when.
    pub filed: FiledProvenance,
    /// What it cites as its source.
    pub source: SourceProvenance,
    /// Later redacted attribution events.
    #[serde(default)]
    pub history: Vec<ProvenanceResponseEvent>,
    /// Attributed deletion, if any.
    #[serde(default)]
    pub deleted_by: Option<ProvenanceResponseEvent>,
    /// Attributed invalidation, if any.
    #[serde(default)]
    pub invalidated_by: Option<ProvenanceResponseEvent>,
    /// The provenance object exactly as the holding palace reported it, when the
    /// record crossed a hop and that object says something this one does not;
    /// otherwise `null`. A remote's format-1 object that was translated without
    /// loss (one hop, see [`RecordProvenance::from_remote`]) is not repeated here.
    #[serde(default)]
    pub upstream: Option<Value>,
    /// `true` when `upstream` nesting was cut at [`MAX_UPSTREAM_DEPTH`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Row columns used when a remote result carries no format-1 provenance.
#[derive(Debug, Clone, Default)]
pub struct RemoteRowFacts {
    /// `filed_at` as the remote reported it.
    pub filed_at: Option<String>,
    /// `ingest_mode` as the remote reported it.
    pub ingest_mode: Option<String>,
    /// `source_file` as the remote reported it.
    pub source_file: Option<String>,
    /// `date` as the remote reported it.
    pub date: Option<String>,
    /// Whether the remote reported the row stale.
    pub stale: bool,
    /// `added_by` as the remote reported it (older servers send none).
    pub added_by: Option<String>,
}

fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() { None } else { Some(value.to_owned()) }
}

fn format_utc(value: OffsetDateTime) -> Option<String> {
    value.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok()
}

/// The legacy `added_by` label, reported verbatim as one caller-asserted agent
/// whatever its shape (local label, joined `token:claimed`, or bare token name).
fn legacy_agent(added_by: &str) -> Option<AgentLabel> {
    non_empty(added_by).map(AgentLabel::asserted)
}

/// The content origin of a stored federated origin (issue #212).
///
/// Reader-relative remote labels are always written `remote:<name>` (see
/// [`remote_origin`]). So a stored `origin_id` that starts with `remote:` is the label the
/// content came through and is reported as `via`, with no palace ID. Any other value is the
/// palace ID of the palace that first filed the content (a replica, recorded from the
/// sender's `origin_palace_id`) and is reported as `palace_id`, with `via: null`. `filed_at`
/// is the first filing time the sender stated (`origin_filed_at`), when it stated one.
fn stored_federated_origin(
    origin_id: &str,
    record_id: Option<&str>,
    filed_at: Option<OffsetDateTime>,
) -> ContentOrigin {
    let (palace_id, via) = if origin_id.starts_with(REMOTE_ORIGIN_PREFIX) {
        (None, Some(origin_id.to_owned()))
    } else {
        (Some(origin_id.to_owned()), None)
    };
    ContentOrigin {
        kind: ContentOriginKind::Federated,
        palace_id,
        record_id: record_id.map(str::to_owned),
        via,
        filed_at: filed_at.and_then(format_utc),
    }
}

fn content_origin_from_stored(stored: &PersistedProvenance) -> ContentOrigin {
    if let Some(original) = &stored.federated_original {
        return stored_federated_origin(
            original.origin.origin_id(),
            original.record_id.as_deref(),
            original.filed_at.map(|filed_at| filed_at.as_offset_date_time()),
        );
    }
    match &stored.storage_origin {
        StorageOrigin::Local(local) => ContentOrigin {
            kind: ContentOriginKind::Local,
            // The pre-0.3 sentinel is resolved later by `apply_local_palace_id`.
            palace_id: if local.origin_id() == LEGACY_LOCAL_ORIGIN_ID {
                None
            } else {
                Some(local.origin_id().to_owned())
            },
            record_id: None,
            via: None,
            filed_at: None,
        },
        StorageOrigin::Federated(federated) => {
            stored_federated_origin(federated.origin_id(), federated.original_record_id(), None)
        }
    }
}

impl RecordProvenance {
    /// Build the provenance of a row held by the answering palace.
    ///
    /// `held_by.palace_id` and a pre-0.3 `"local"` content-origin sentinel stay
    /// `null` until [`RecordProvenance::apply_local_palace_id`] supplies the
    /// answering palace's ID.
    pub fn for_local_record(record: &DrawerRecord, stale: bool) -> Self {
        let source_file = non_empty(&record.source_file);
        let date = record.date.map(|date| {
            format!("{:04}-{:02}-{:02}", date.year(), u8::from(date.month()), date.day())
        });
        let filed_at = format_utc(record.filed_at);
        let mode = non_empty(&record.ingest_mode);
        match &record.provenance {
            Some(stored) => {
                let response = stored.response();
                let creator = &stored.creator;
                let credential = creator.credential.as_ref().map(AgentLabel::credential);
                let agent = match (&creator.agent, &creator.credential) {
                    (Some(agent), _) => Some(AgentLabel {
                        name: agent.agent_name.to_string(),
                        assurance: agent.assurance,
                    }),
                    // A structured credential with no structured claim. Nothing was
                    // asserted when `added_by` is just the token name; otherwise the
                    // claim did not fit an `AgentName`, so report the verbatim label.
                    (None, Some(credential)) => {
                        if record.added_by == credential.as_str() {
                            None
                        } else {
                            legacy_agent(&record.added_by)
                        }
                    }
                    // Pre-0.3 rows carry neither: fall back to the verbatim label.
                    (None, None) => legacy_agent(&record.added_by),
                };
                Self {
                    format: RECORD_PROVENANCE_FORMAT,
                    held_by: HeldBy { origin: LOCAL_ORIGIN.to_owned(), palace_id: None },
                    content_origin: content_origin_from_stored(stored),
                    filed: FiledProvenance {
                        at: filed_at,
                        mode,
                        owner: OwnerSummary::from_identity(&creator.owner),
                        credential,
                        agent,
                    },
                    source: SourceProvenance {
                        file: source_file,
                        author: stored.source_author.clone(),
                        refs: stored.source_refs.clone(),
                        date,
                        stale,
                    },
                    history: response.history,
                    deleted_by: response.deleted_by,
                    invalidated_by: response.invalidated_by,
                    upstream: None,
                    truncated: false,
                }
            }
            None => Self {
                format: RECORD_PROVENANCE_FORMAT,
                held_by: HeldBy { origin: LOCAL_ORIGIN.to_owned(), palace_id: None },
                content_origin: ContentOrigin::unknown(),
                filed: FiledProvenance {
                    at: filed_at,
                    mode,
                    owner: OwnerSummary::from_identity(&OwnerIdentity::Unknown),
                    credential: None,
                    agent: legacy_agent(&record.added_by),
                },
                source: SourceProvenance {
                    file: source_file,
                    author: None,
                    refs: Vec::new(),
                    date,
                    stale,
                },
                history: Vec::new(),
                deleted_by: None,
                invalidated_by: None,
                upstream: None,
                truncated: false,
            },
        }
    }

    /// Fill in the answering palace's ID for a locally held row: `held_by` and a
    /// local content origin whose ID is not recorded (the pre-0.3 `"local"`
    /// sentinel, which meant "the palace that stored this row").
    pub fn apply_local_palace_id(&mut self, palace_id: &str) {
        if self.held_by.origin == LOCAL_ORIGIN && self.held_by.palace_id.is_none() {
            self.held_by.palace_id = Some(palace_id.to_owned());
        }
        if self.content_origin.kind == ContentOriginKind::Local
            && self.content_origin.palace_id.is_none()
            && self.content_origin.via.is_none()
        {
            self.content_origin.palace_id = Some(palace_id.to_owned());
        }
    }

    /// Translate a result that a remote returned into the reader's point of view.
    ///
    /// `reported` is the remote's `provenance` value, kept verbatim as `upstream`
    /// (cut at [`MAX_UPSTREAM_DEPTH`]). A format-1 object supplies `filed`,
    /// `source` and history, and its content origin is translated: the remote's
    /// `local` becomes `federated` with the remote's palace ID; `federated` keeps
    /// the first-filing palace ID; `unknown` stays unknown. Anything else (an
    /// older server's response, or nothing) yields `federated` with unknown
    /// palace and record IDs, plus whatever attribution the old shape carries.
    ///
    /// `upstream` is left `null` when the remote's format-1 object was translated
    /// without loss (issue #213): it parsed and re-serializes to the same value,
    /// it has no `upstream` of its own and is not truncated, the remote holds it
    /// locally under the palace ID this reader reports, and its content origin is
    /// `local` on that palace, `unknown`, or `federated` with a palace ID, a record ID
    /// and `via: null` (a replica the remote holds, issue #212). Everything the remote
    /// said is then in the translated object. A remote `federated` origin with a `via`,
    /// a multi-hop chain, an unrecognised member and an older server's shape all keep
    /// `upstream`.
    pub fn from_remote(
        remote_name: &str,
        remote_palace_id: Option<&str>,
        remote_drawer_id: &str,
        reported: Option<&Value>,
        facts: &RemoteRowFacts,
    ) -> Self {
        let via = remote_origin(remote_name);
        let held_by =
            HeldBy { origin: via.clone(), palace_id: remote_palace_id.map(str::to_owned) };
        let (upstream, truncated) = match reported {
            Some(value) if !value.is_null() => {
                let (cut, truncated) = cut_upstream(value);
                (Some(cut), truncated)
            }
            _ => (None, false),
        };

        let parsed = reported
            .filter(|value| value.get("format").and_then(Value::as_u64) == Some(1))
            .and_then(|value| serde_json::from_value::<RecordProvenance>(value.clone()).ok());
        if let Some(remote) = parsed {
            let lossless = reported.is_some_and(|value| {
                translated_without_loss(value, &remote, remote_palace_id, remote_drawer_id)
            });
            let (upstream, truncated) =
                if lossless { (None, false) } else { (upstream, truncated) };
            let content_origin = match remote.content_origin.kind {
                ContentOriginKind::Local => ContentOrigin {
                    kind: ContentOriginKind::Federated,
                    palace_id: remote
                        .content_origin
                        .palace_id
                        .clone()
                        .or_else(|| remote.held_by.palace_id.clone())
                        .or_else(|| remote_palace_id.map(str::to_owned)),
                    record_id: non_empty(remote_drawer_id),
                    via: Some(via),
                    // The remote's `filed` is the first filing and is copied below.
                    filed_at: None,
                },
                ContentOriginKind::Federated => ContentOrigin {
                    kind: ContentOriginKind::Federated,
                    palace_id: remote.content_origin.palace_id.clone(),
                    record_id: remote.content_origin.record_id.clone(),
                    via: Some(via),
                    filed_at: remote.content_origin.filed_at.clone(),
                },
                ContentOriginKind::Unknown => ContentOrigin {
                    kind: ContentOriginKind::Unknown,
                    palace_id: None,
                    record_id: None,
                    via: Some(via),
                    filed_at: None,
                },
            };
            return Self {
                format: RECORD_PROVENANCE_FORMAT,
                held_by,
                content_origin,
                filed: remote.filed,
                source: remote.source,
                history: remote.history,
                deleted_by: remote.deleted_by,
                invalidated_by: remote.invalidated_by,
                upstream,
                truncated,
            };
        }

        // An older server: its redacted `ProvenanceResponse`, or nothing at all.
        let legacy = reported
            .and_then(|value| serde_json::from_value::<ProvenanceResponse>(value.clone()).ok());
        let unknown_owner = OwnerSummary::from_identity(&OwnerIdentity::Unknown);
        let (owner, credential, agent, author, refs, history, deleted_by, invalidated_by) =
            match legacy {
                Some(response) => {
                    let credential =
                        response.creator_credential.as_ref().map(AgentLabel::credential);
                    let agent = match (&response.creator_agent, &credential) {
                        (Some(agent), _) => Some(AgentLabel {
                            name: agent.agent_name.to_string(),
                            assurance: agent.assurance,
                        }),
                        (None, Some(_)) => None,
                        (None, None) => facts.added_by.as_deref().and_then(legacy_agent),
                    };
                    (
                        response.creator,
                        credential,
                        agent,
                        response.source_author,
                        response.source_refs,
                        response.history,
                        response.deleted_by,
                        response.invalidated_by,
                    )
                }
                None => (
                    unknown_owner,
                    None,
                    facts.added_by.as_deref().and_then(legacy_agent),
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                ),
            };
        Self {
            format: RECORD_PROVENANCE_FORMAT,
            held_by,
            content_origin: ContentOrigin {
                kind: ContentOriginKind::Federated,
                palace_id: None,
                record_id: None,
                via: Some(via),
                filed_at: None,
            },
            filed: FiledProvenance {
                at: facts.filed_at.clone(),
                mode: facts.ingest_mode.clone(),
                owner,
                credential,
                agent,
            },
            source: SourceProvenance {
                file: facts.source_file.clone(),
                author,
                refs,
                date: facts.date.clone(),
                stale: facts.stale,
            },
            history,
            deleted_by,
            invalidated_by,
            upstream,
            truncated,
        }
    }

    /// Serialize to JSON. Infallible in practice: every field is plain data.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// `value` without the top-level members that a format-1 object may leave out
/// (`#[serde(default)]` on [`RecordProvenance`]) when they hold their default.
/// For the lossless check, an absent member and its default compare equal; so do an absent
/// and a `null` `content_origin.filed_at`, which a remote built before that member existed
/// leaves out. Any other difference, other nested nulls included, counts as loss.
fn without_defaulted_members(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(origin) = value.get_mut("content_origin").and_then(Value::as_object_mut)
        && origin.get("filed_at").is_some_and(Value::is_null)
    {
        origin.remove("filed_at");
    }
    if let Some(object) = value.as_object_mut() {
        object.retain(|key, member| {
            let defaulted = match key.as_str() {
                "history" => member.as_array().is_some_and(Vec::is_empty),
                "truncated" => *member == Value::Bool(false),
                "deleted_by" | "invalidated_by" | "upstream" => member.is_null(),
                _ => false,
            };
            !defaulted
        });
    }
    value
}

/// Whether translating the remote's format-1 object `reported` (parsed as
/// `remote`) into the reader's view keeps everything it said, so repeating it
/// as `upstream` adds nothing. See [`RecordProvenance::from_remote`].
fn translated_without_loss(
    reported: &Value,
    remote: &RecordProvenance,
    remote_palace_id: Option<&str>,
    remote_drawer_id: &str,
) -> bool {
    // One hop only: a chain, or a cut one, is the only copy of the earlier hops.
    if remote.upstream.is_some() || remote.truncated {
        return false;
    }
    // The remote must hold it itself, under the palace ID this reader reports.
    let held = &remote.held_by;
    if held.origin != LOCAL_ORIGIN
        || held.palace_id.as_deref().is_some_and(|id| Some(id) != remote_palace_id)
    {
        return false;
    }
    let origin = &remote.content_origin;
    let origin_kept = match origin.kind {
        // The translation writes the remote's drawer ID as `record_id`; without
        // one the result would read like an older remote's.
        // A first filing time on a `local` or `unknown` origin is not copied (the remote's
        // `filed` is the first filing), so one keeps `upstream`.
        ContentOriginKind::Local => {
            origin.record_id.is_none()
                && origin.via.is_none()
                && origin.filed_at.is_none()
                && !remote_drawer_id.is_empty()
                && origin.palace_id.as_deref().is_none_or(|id| Some(id) == remote_palace_id)
        }
        ContentOriginKind::Unknown => {
            origin.palace_id.is_none()
                && origin.record_id.is_none()
                && origin.via.is_none()
                && origin.filed_at.is_none()
        }
        // A remote `via` exists only in the remote's object, so it keeps `upstream`. A
        // replica (#212) reports `via: null` with the first-filing palace and its record ID,
        // which the translation copies unchanged; without both IDs the result would read like
        // an older remote's.
        ContentOriginKind::Federated => {
            origin.via.is_none() && origin.palace_id.is_some() && origin.record_id.is_some()
        }
    };
    // Parsing dropped nothing: a member this build does not know keeps `upstream`.
    origin_kept
        && without_defaulted_members(&remote.to_value()) == without_defaulted_members(reported)
}

/// Depth of the `upstream` chain under `value` (0 when it has none).
fn upstream_depth(value: &Value) -> usize {
    let mut depth = 0;
    let mut current = value;
    while let Some(next) = current.get("upstream").filter(|next| !next.is_null()) {
        depth += 1;
        current = next;
    }
    depth
}

/// Keep `value` verbatim unless nesting it would exceed [`MAX_UPSTREAM_DEPTH`];
/// then cut the chain at that depth and mark the cut level `truncated: true`.
fn cut_upstream(value: &Value) -> (Value, bool) {
    // `value` becomes this result's upstream (depth 1), so its own chain may
    // add at most MAX_UPSTREAM_DEPTH - 1 more levels.
    let allowed = MAX_UPSTREAM_DEPTH.saturating_sub(1);
    if upstream_depth(value) <= allowed {
        return (value.clone(), false);
    }
    let mut cut = value.clone();
    truncate_at(&mut cut, allowed);
    (cut, true)
}

/// Walk `levels` steps down the `upstream` chain and cut it there.
fn truncate_at(value: &mut Value, levels: usize) {
    if levels > 0 {
        if let Some(next) = value.get_mut("upstream").filter(|next| !next.is_null()) {
            truncate_at(next, levels - 1);
            return;
        }
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("upstream".to_owned(), Value::Null);
        object.insert("truncated".to_owned(), Value::Bool(true));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;
    use crate::provenance::{
        AgentAttribution, AuthenticatedOwner, OwnerSummaryStatus, ProvenanceAction,
        ProvenanceHistoryEntry, RecordingTime,
    };
    use crate::{DrawerId, RoomId, WingId};

    fn record(
        added_by: &str,
        ingest_mode: &str,
        provenance: Option<PersistedProvenance>,
    ) -> DrawerRecord {
        DrawerRecord {
            id: DrawerId::new("drawer_test").expect("valid id"),
            wing: WingId::new("wing_test").expect("valid wing"),
            room: RoomId::new("room").expect("valid room"),
            hall: None,
            date: None,
            source_file: "/src/notes.md".to_owned(),
            chunk_index: 0,
            ingest_mode: ingest_mode.to_owned(),
            extract_mode: None,
            added_by: added_by.to_owned(),
            filed_at: datetime!(2026-11-27 09:15 UTC),
            importance: None,
            emotional_weight: None,
            weight: None,
            content: "text".to_owned(),
            content_hash: "hash".to_owned(),
            embedding: Vec::new(),
            locator: None,
            view_metadata: None,
            provenance,
        }
    }

    fn stored(
        owner: OwnerIdentity,
        origin: StorageOrigin,
        entry: impl FnOnce(ProvenanceHistoryEntry) -> ProvenanceHistoryEntry,
    ) -> PersistedProvenance {
        let at = RecordingTime::try_from(datetime!(2026-11-27 09:15 UTC)).expect("valid time");
        let creator =
            entry(ProvenanceHistoryEntry::new(ProvenanceAction::Created, owner.clone(), at));
        PersistedProvenance::new(
            creator,
            owner,
            None,
            Vec::new(),
            origin,
            None,
            Vec::new(),
            None,
            None,
        )
        .expect("valid provenance")
    }

    fn alice() -> OwnerIdentity {
        OwnerIdentity::Authenticated(
            AuthenticatedOwner::parse(
                "usr_alice",
                "https://issuer.example",
                "sub-1",
                "alice@example.com",
            )
            .expect("valid owner"),
        )
    }

    #[test]
    fn legacy_row_reports_explicit_unknowns_and_verbatim_label() {
        for label in ["claude", "alice:claude", "alice:a:b", "alice"] {
            let provenance = RecordProvenance::for_local_record(&record(label, "mcp", None), false);
            let value = provenance.to_value();
            assert_eq!(value["format"], 1);
            assert_eq!(value["filed"]["owner"]["status"], "unknown");
            assert_eq!(value["content_origin"]["kind"], "unknown");
            assert_eq!(value["filed"]["credential"], Value::Null);
            assert_eq!(value["filed"]["agent"]["name"], label);
            assert_eq!(value["filed"]["agent"]["assurance"], "caller_asserted");
            // Nulls are serialized, not omitted.
            assert!(
                value["source"].as_object().is_some_and(|source| source.contains_key("author"))
            );
            assert!(value.as_object().is_some_and(|object| object.contains_key("upstream")));
        }
    }

    #[test]
    fn local_write_reports_local_owner_and_own_palace() {
        let provenance = stored(
            OwnerIdentity::Local,
            StorageOrigin::local("palace-a").expect("origin"),
            |entry| entry.with_agent(AgentAttribution::caller_asserted("claude").expect("agent")),
        );
        let mut result =
            RecordProvenance::for_local_record(&record("claude", "mcp", Some(provenance)), false);
        result.apply_local_palace_id("palace-a");
        assert_eq!(result.filed.owner.status, OwnerSummaryStatus::Local);
        assert_eq!(result.content_origin.kind, ContentOriginKind::Local);
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("palace-a"));
        assert_eq!(result.held_by.palace_id.as_deref(), Some("palace-a"));
        assert_eq!(result.filed.agent, Some(AgentLabel::asserted("claude")));
        assert_eq!(result.filed.credential, None);
    }

    #[test]
    fn legacy_local_sentinel_resolves_to_the_answering_palace() {
        let provenance = stored(alice(), StorageOrigin::local_default(), |entry| entry);
        let mut result = RecordProvenance::for_local_record(
            &record("alice:claude", "federation_write", Some(provenance)),
            false,
        );
        assert_eq!(result.content_origin.palace_id, None);
        result.apply_local_palace_id("hub-palace");
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("hub-palace"));
        // A pre-0.3 hub row: no structured credential, so the joined label stays asserted.
        assert_eq!(result.filed.credential, None);
        assert_eq!(result.filed.agent, Some(AgentLabel::asserted("alice:claude")));
        assert_eq!(result.filed.owner.status, OwnerSummaryStatus::Authenticated);
    }

    #[test]
    fn hub_write_keeps_credential_and_agent_apart() {
        let token = AgentName::new("alice").expect("name");
        let with_claim = stored(alice(), StorageOrigin::local("hub").expect("origin"), |entry| {
            entry
                .with_credential(token.clone())
                .with_agent(AgentAttribution::caller_asserted("claude").expect("agent"))
        });
        let result = RecordProvenance::for_local_record(
            &record("alice:claude", "federation_write", Some(with_claim)),
            false,
        );
        assert_eq!(
            result.filed.credential.as_ref().map(|c| c.assurance),
            Some(AgentAssurance::CredentialAuthenticated)
        );
        assert_eq!(result.filed.credential.as_ref().map(|c| c.name.as_str()), Some("alice"));
        assert_eq!(result.filed.agent, Some(AgentLabel::asserted("claude")));

        let no_claim = stored(alice(), StorageOrigin::local("hub").expect("origin"), |entry| {
            entry.with_credential(token)
        });
        let result = RecordProvenance::for_local_record(
            &record("alice", "federation_write", Some(no_claim)),
            false,
        );
        assert!(result.filed.credential.is_some());
        assert_eq!(result.filed.agent, None);
    }

    fn hub_result(source_refs: Vec<&str>) -> Value {
        let provenance = PersistedProvenance::new(
            ProvenanceHistoryEntry::new(
                ProvenanceAction::Created,
                OwnerIdentity::Local,
                RecordingTime::try_from(datetime!(2026-11-27 09:15 UTC)).expect("time"),
            ),
            OwnerIdentity::Local,
            Some(SourceAuthor::new("Ada Author").expect("author")),
            source_refs.into_iter().map(|r| SourceReference::new(r).expect("ref")).collect(),
            StorageOrigin::local("palace-c").expect("origin"),
            None,
            Vec::new(),
            None,
            None,
        )
        .expect("provenance");
        let mut at_c =
            RecordProvenance::for_local_record(&record("claude", "mcp", Some(provenance)), false);
        at_c.apply_local_palace_id("palace-c");
        at_c.to_value()
    }

    #[test]
    fn remote_local_becomes_federated_and_sources_survive_verbatim() {
        let reported = hub_result(vec!["https://example.com/doc"]);
        let result = RecordProvenance::from_remote(
            "beta",
            Some("palace-c"),
            "drawer_c",
            Some(&reported),
            &RemoteRowFacts::default(),
        );
        assert_eq!(result.held_by.origin, "remote:beta");
        assert_eq!(result.content_origin.kind, ContentOriginKind::Federated);
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("palace-c"));
        assert_eq!(result.content_origin.record_id.as_deref(), Some("drawer_c"));
        assert_eq!(result.content_origin.via.as_deref(), Some("remote:beta"));
        // One hop, translated without loss (#213): the remote's object is not repeated.
        assert_eq!(result.upstream, None);
        assert_eq!(result.source.refs.len(), 1);
        assert_eq!(
            result.source.author.as_ref().map(ToString::to_string),
            Some("Ada Author".to_owned())
        );
    }

    fn translate(remote_palace_id: Option<&str>, reported: &Value) -> RecordProvenance {
        RecordProvenance::from_remote(
            "beta",
            remote_palace_id,
            "drawer_c",
            Some(reported),
            &RemoteRowFacts::default(),
        )
    }

    #[test]
    fn lossless_one_hop_drops_only_upstream() {
        let reported = hub_result(vec!["https://example.com/doc"]);
        let result = translate(Some("palace-c"), &reported).to_value();
        // Before #213 the result was exactly this with `upstream` = `reported`.
        let mut expected = reported.clone();
        expected["held_by"] = json!({"origin": "remote:beta", "palace_id": "palace-c"});
        expected["content_origin"] = json!({
            "kind": "federated", "palace_id": "palace-c",
            "record_id": "drawer_c", "via": "remote:beta", "filed_at": null
        });
        expected["upstream"] = Value::Null;
        assert_eq!(result, expected);
        assert!(result.as_object().is_some_and(|object| object.contains_key("upstream")));
        assert!(!result.as_object().is_some_and(|object| object.contains_key("truncated")));
    }

    #[test]
    fn lossless_one_hop_with_the_remote_palace_id_unknown() {
        let mut reported = hub_result(vec![]);
        reported["held_by"]["palace_id"] = Value::Null;
        reported["content_origin"]["palace_id"] = Value::Null;
        // Neither side knows the remote's palace ID.
        let result = translate(None, &reported);
        assert_eq!(result.upstream, None);
        assert_eq!(result.held_by.palace_id, None);
        assert_eq!(result.content_origin.palace_id, None);
        assert_eq!(result.content_origin.record_id.as_deref(), Some("drawer_c"));
        // The remote left its own ID out, but the reader knows it from /v1/info.
        let result = translate(Some("palace-c"), &reported);
        assert_eq!(result.upstream, None);
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("palace-c"));
    }

    #[test]
    fn lossless_one_hop_with_an_unknown_remote_origin() {
        let mut at_c = RecordProvenance::for_local_record(&record("claude", "mcp", None), false);
        at_c.apply_local_palace_id("palace-c");
        let reported = at_c.to_value();
        let result = translate(Some("palace-c"), &reported);
        assert_eq!(result.upstream, None);
        assert_eq!(
            result.content_origin,
            ContentOrigin {
                kind: ContentOriginKind::Unknown,
                palace_id: None,
                record_id: None,
                via: Some("remote:beta".to_owned()),
                filed_at: None,
            }
        );
        assert_eq!(result.filed, at_c.filed);
    }

    #[test]
    fn absent_defaulted_members_still_compare_lossless() {
        // An object this code produced, with every `#[serde(default)]` member
        // left out or written as its default, and an attributed history event.
        let mut reported = hub_result(vec![]);
        let event = serde_json::to_value(ProvenanceResponseEvent::from(
            &ProvenanceHistoryEntry::new(
                ProvenanceAction::Modified,
                OwnerIdentity::Local,
                RecordingTime::try_from(datetime!(2026-11-28 10:00 UTC)).expect("time"),
            )
            .with_agent(AgentAttribution::caller_asserted("claude").expect("agent")),
        ))
        .expect("event");
        reported["history"] = json!([event]);
        let produced = translate(Some("palace-c"), &reported);
        assert_eq!(produced.upstream, None, "a round-tripped event is not loss");
        assert_eq!(produced.history.len(), 1);

        let mut sparse = hub_result(vec![]);
        if let Some(object) = sparse.as_object_mut() {
            for key in ["history", "deleted_by", "invalidated_by", "upstream"] {
                object.remove(key);
            }
            object.insert("truncated".to_owned(), Value::Bool(false));
        }
        assert_eq!(translate(Some("palace-c"), &sparse).upstream, None);

        // A nested null left out is a difference the check does not paper over.
        let mut nested = hub_result(vec![]);
        if let Some(source) = nested["source"].as_object_mut() {
            source.remove("date");
        }
        assert_eq!(translate(Some("palace-c"), &nested).upstream.as_ref(), Some(&nested));
    }

    #[test]
    fn remote_federated_origin_keeps_upstream() {
        let mut reported = hub_result(vec![]);
        reported["content_origin"] = json!({
            "kind": "federated", "palace_id": "palace-z",
            "record_id": "drawer_z", "via": "remote:z-at-c"
        });
        let result = translate(Some("palace-c"), &reported);
        assert_eq!(result.upstream.as_ref(), Some(&reported));
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("palace-z"));
        assert_eq!(result.content_origin.record_id.as_deref(), Some("drawer_z"));
    }

    #[test]
    fn unrecognised_member_keeps_upstream() {
        let mut top = hub_result(vec![]);
        top["evidence"] = json!({"status": "checked"});
        assert_eq!(translate(Some("palace-c"), &top).upstream.as_ref(), Some(&top));

        let mut nested = hub_result(vec![]);
        nested["filed"]["signature"] = json!("abc");
        assert_eq!(translate(Some("palace-c"), &nested).upstream.as_ref(), Some(&nested));
    }

    #[test]
    fn differing_holding_palace_id_keeps_upstream() {
        let reported = hub_result(vec![]);
        // The remote names itself palace-c; this reader was told another ID.
        assert_eq!(translate(Some("palace-x"), &reported).upstream.as_ref(), Some(&reported));
        // ...or none at all.
        assert_eq!(translate(None, &reported).upstream.as_ref(), Some(&reported));

        // A local content origin on a palace other than the holding one.
        let mut moved = hub_result(vec![]);
        moved["content_origin"]["palace_id"] = json!("palace-old");
        assert_eq!(translate(Some("palace-c"), &moved).upstream.as_ref(), Some(&moved));

        // A remote that does not hold the copy itself.
        let mut relayed = hub_result(vec![]);
        relayed["held_by"]["origin"] = json!("remote:other");
        assert_eq!(translate(Some("palace-c"), &relayed).upstream.as_ref(), Some(&relayed));
    }

    #[test]
    fn missing_remote_drawer_id_keeps_upstream() {
        // Without a record ID the result would read like an older remote's.
        let reported = hub_result(vec![]);
        let result = RecordProvenance::from_remote(
            "beta",
            Some("palace-c"),
            "",
            Some(&reported),
            &RemoteRowFacts::default(),
        );
        assert_eq!(result.content_origin.record_id, None);
        assert_eq!(result.upstream.as_ref(), Some(&reported));
    }

    #[test]
    fn multi_hop_keeps_the_first_filing_palace() {
        // C files it; B reads it from C; A reads it from B.
        let at_c = hub_result(vec![]);
        let at_b = RecordProvenance::from_remote(
            "c-at-b",
            Some("palace-c"),
            "drawer_c",
            Some(&at_c),
            &RemoteRowFacts::default(),
        )
        .to_value();
        // B's hop from C was lossless, so B reports no upstream of its own...
        assert_eq!(at_b["upstream"], Value::Null);
        assert_eq!(at_b["held_by"], json!({"origin": "remote:c-at-b", "palace_id": "palace-c"}));
        let at_a = RecordProvenance::from_remote(
            "b-at-a",
            Some("palace-b"),
            "drawer_b",
            Some(&at_b),
            &RemoteRowFacts::default(),
        );
        assert_eq!(at_a.content_origin.palace_id.as_deref(), Some("palace-c"));
        assert_eq!(at_a.content_origin.record_id.as_deref(), Some("drawer_c"));
        assert_eq!(at_a.content_origin.via.as_deref(), Some("remote:b-at-a"));
        // ...but A keeps B's object: B's `via` exists only there, and it says
        // everything C reported.
        assert_eq!(at_a.upstream.as_ref(), Some(&at_b));
        assert_eq!(at_a.upstream.as_ref().and_then(|u| u.get("upstream")), Some(&Value::Null));
    }

    #[test]
    fn three_hops_keep_the_chain() {
        // C files it; B reads from C; A from B; D from A.
        let at_c = hub_result(vec![]);
        let at_b = translate(Some("palace-c"), &at_c).to_value();
        let at_a = RecordProvenance::from_remote(
            "b-at-a",
            Some("palace-b"),
            "drawer_b",
            Some(&at_b),
            &RemoteRowFacts::default(),
        )
        .to_value();
        let at_d = RecordProvenance::from_remote(
            "a-at-d",
            Some("palace-a"),
            "drawer_a",
            Some(&at_a),
            &RemoteRowFacts::default(),
        );
        assert_eq!(at_d.held_by.palace_id.as_deref(), Some("palace-a"));
        assert_eq!(at_d.content_origin.palace_id.as_deref(), Some("palace-c"));
        assert_eq!(at_d.content_origin.record_id.as_deref(), Some("drawer_c"));
        assert_eq!(at_d.content_origin.via.as_deref(), Some("remote:a-at-d"));
        assert_eq!(at_d.upstream.as_ref(), Some(&at_a));
        let from_a = at_d.upstream.as_ref().and_then(|u| u.get("upstream"));
        assert_eq!(from_a, Some(&at_b));
        assert_eq!(from_a.and_then(|u| u.get("upstream")), Some(&Value::Null));
        assert!(!at_d.truncated);
    }

    #[test]
    fn truncated_remote_object_keeps_upstream() {
        let mut reported = hub_result(vec![]);
        reported["truncated"] = Value::Bool(true);
        let result = translate(Some("palace-c"), &reported);
        assert_eq!(result.upstream.as_ref(), Some(&reported));
    }

    #[test]
    fn remote_without_palace_id_reports_null() {
        let mut reported = hub_result(vec![]);
        reported["held_by"]["palace_id"] = Value::Null;
        reported["content_origin"]["palace_id"] = Value::Null;
        let result = RecordProvenance::from_remote(
            "old",
            None,
            "d1",
            Some(&reported),
            &RemoteRowFacts::default(),
        );
        assert_eq!(result.held_by.palace_id, None);
        assert_eq!(result.content_origin.palace_id, None);
    }

    #[test]
    fn older_server_shape_is_federated_with_unknown_ids() {
        let legacy_response = json!({
            "creator": { "id": "usr_alice", "email_at_write": "alice@example.com", "status": "authenticated" },
            "authenticated_submitter": { "id": "usr_alice", "email_at_write": "alice@example.com", "status": "authenticated" },
            "storage_origin": { "kind": "local", "origin_id": "local" }
        });
        let facts = RemoteRowFacts {
            filed_at: Some("2026-11-20T10:00:00Z".to_owned()),
            ..RemoteRowFacts::default()
        };
        let result =
            RecordProvenance::from_remote("hub", None, "d1", Some(&legacy_response), &facts);
        assert_eq!(result.content_origin.kind, ContentOriginKind::Federated);
        assert_eq!(result.content_origin.palace_id, None);
        assert_eq!(result.content_origin.record_id, None);
        assert_eq!(result.filed.owner.status, OwnerSummaryStatus::Authenticated);
        assert_eq!(result.filed.at.as_deref(), Some("2026-11-20T10:00:00Z"));
        assert_eq!(result.upstream.as_ref(), Some(&legacy_response));

        let bare = RecordProvenance::from_remote("hub", None, "d1", None, &facts);
        assert_eq!(bare.upstream, None);
        assert_eq!(bare.filed.owner.status, OwnerSummaryStatus::Unknown);
    }

    #[test]
    fn deep_upstream_chains_are_cut_and_marked() {
        let mut value = hub_result(vec![]);
        for hop in 0..6 {
            value = RecordProvenance::from_remote(
                &format!("hop{hop}"),
                None,
                "d",
                Some(&value),
                &RemoteRowFacts::default(),
            )
            .to_value();
        }
        assert!(upstream_depth(&value) <= MAX_UPSTREAM_DEPTH);
        let mut current = &value;
        let mut found_truncated = false;
        while let Some(next) = current.get("upstream").filter(|next| !next.is_null()) {
            if next.get("truncated") == Some(&Value::Bool(true)) {
                found_truncated = true;
            }
            current = next;
        }
        assert!(found_truncated || value.get("truncated") == Some(&Value::Bool(true)));
    }

    // ─── Replicas (issue #212) ───────────────────────────────────────────────

    /// What a hub stores for a replica: its own authenticated delivery facts, its own
    /// palace ID as `storage_origin`, and the first-filing palace in `federated_original`.
    fn replica_stored(origin_id: &str, record_id: &str) -> PersistedProvenance {
        let mut provenance = stored(alice(), StorageOrigin::local("palace-hub").expect("origin"), |entry| {
            entry.with_credential(AgentName::new("alice").expect("name"))
        });
        provenance.federated_original = Some(crate::provenance::FederatedOriginalProvenance {
            origin: StorageOrigin::federated(origin_id, Some(record_id.to_owned())).expect("origin"),
            record_id: Some(record_id.to_owned()),
            creator: OwnerIdentity::Unknown,
            source_author: None,
            source_refs: Vec::new(),
            filed_at: None,
        });
        provenance.validate().expect("valid replica provenance");
        provenance
    }

    #[test]
    fn stored_replica_reports_the_first_filing_palace() {
        let mut result = RecordProvenance::for_local_record(
            &record("alice", "federation_write", Some(replica_stored("palace-a", "drawer_test"))),
            false,
        );
        result.apply_local_palace_id("palace-hub");
        assert_eq!(result.held_by.palace_id.as_deref(), Some("palace-hub"));
        assert_eq!(
            result.content_origin,
            ContentOrigin {
                kind: ContentOriginKind::Federated,
                palace_id: Some("palace-a".to_owned()),
                record_id: Some("drawer_test".to_owned()),
                via: None,
                filed_at: None,
            }
        );
        // The delivery facts stay the hub's authenticated ones.
        assert_eq!(result.filed.owner.status, OwnerSummaryStatus::Authenticated);
        assert_eq!(result.filed.credential.as_ref().map(|c| c.name.as_str()), Some("alice"));
    }

    #[test]
    fn stored_remote_label_is_still_reported_as_via() {
        // Both stored shapes: `federated_original`, and a `Federated` storage origin.
        let original = replica_stored("remote:beta", "drawer_b");
        let federated = stored(
            OwnerIdentity::Unknown,
            StorageOrigin::federated("remote:beta", Some("drawer_b".to_owned())).expect("origin"),
            |entry| entry,
        );
        for provenance in [original, federated] {
            let mut result = RecordProvenance::for_local_record(
                &record("alice", "federation_write", Some(provenance)),
                false,
            );
            result.apply_local_palace_id("palace-hub");
            assert_eq!(
                result.content_origin,
                ContentOrigin {
                    kind: ContentOriginKind::Federated,
                    palace_id: None,
                    record_id: Some("drawer_b".to_owned()),
                    via: Some("remote:beta".to_owned()),
                    filed_at: None,
                }
            );
        }
        // A `Federated` storage origin naming a palace follows the same rule.
        let by_palace = stored(
            OwnerIdentity::Unknown,
            StorageOrigin::federated("palace-a", Some("drawer_a".to_owned())).expect("origin"),
            |entry| entry,
        );
        let result = RecordProvenance::for_local_record(&record("x", "mcp", Some(by_palace)), false);
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("palace-a"));
        assert_eq!(result.content_origin.via, None);
    }

    #[test]
    fn replica_stored_form_round_trips_and_older_rows_read_the_same() {
        let replica = replica_stored("palace-a", "drawer_test");
        let json = serde_json::to_value(&replica).expect("serialize");
        assert_eq!(
            json["federated_original"],
            json!({
                "origin": {"kind": "federated", "origin_id": "palace-a", "original_record_id": "drawer_test"},
                "record_id": "drawer_test",
                "creator": {"status": "unknown"}
            })
        );
        assert_eq!(json["storage_origin"], json!({"kind": "local", "origin_id": "palace-hub"}));
        let restored: PersistedProvenance = serde_json::from_value(json).expect("deserialize");
        assert_eq!(restored, replica);

        // A hub row written before #212 has no `federated_original` and still reads as
        // first filed on the hub.
        let mut older = serde_json::to_value(&replica).expect("serialize");
        older.as_object_mut().expect("object").remove("federated_original");
        let older: PersistedProvenance = serde_json::from_value(older).expect("deserialize");
        assert_eq!(older.federated_original, None);
        let mut result =
            RecordProvenance::for_local_record(&record("alice", "federation_write", Some(older)), false);
        result.apply_local_palace_id("palace-hub");
        assert_eq!(result.content_origin.kind, ContentOriginKind::Local);
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("palace-hub"));
        assert_eq!(result.content_origin.via, None);
    }

    /// A replica whose sender stated when the content was first filed (`origin_filed_at`).
    fn replica_stored_with_time(origin_id: &str, record_id: &str) -> PersistedProvenance {
        let mut provenance = replica_stored(origin_id, record_id);
        if let Some(original) = provenance.federated_original.as_mut() {
            original.filed_at = Some(
                crate::provenance::RecordingTime::from_rfc3339("2026-11-20T08:00:00+02:00")
                    .expect("time"),
            );
        }
        provenance.validate().expect("valid replica provenance");
        provenance
    }

    /// The first filing time is stored beside the first-filing palace and reported as
    /// `content_origin.filed_at` in UTC. `filed.at` stays the delivery to the holding palace.
    /// A replica without it, and every row that is not a replica, reports `null`.
    #[test]
    fn stored_replica_reports_the_first_filing_time_apart_from_the_delivery() {
        let stored_form = replica_stored_with_time("palace-a", "drawer_test");
        let json = serde_json::to_value(&stored_form).expect("serialize");
        assert_eq!(json["federated_original"]["filed_at"], "2026-11-20T06:00:00Z");
        let restored: PersistedProvenance = serde_json::from_value(json).expect("deserialize");
        assert_eq!(restored, stored_form);

        let delivered = record("alice", "federation_write", Some(stored_form));
        let delivery = format_utc(delivered.filed_at);
        let result = RecordProvenance::for_local_record(&delivered, false).to_value();
        assert_eq!(result["content_origin"]["filed_at"], "2026-11-20T06:00:00Z");
        assert_eq!(result["filed"]["at"], json!(delivery), "the delivery, not the first filing");

        let without = RecordProvenance::for_local_record(
            &record("alice", "federation_write", Some(replica_stored("palace-a", "drawer_test"))),
            false,
        )
        .to_value();
        assert_eq!(without["content_origin"]["filed_at"], Value::Null);
        let local = RecordProvenance::for_local_record(
            &record("claude", "mcp", Some(stored(OwnerIdentity::Local, StorageOrigin::local("palace-a").expect("origin"), |entry| entry))),
            false,
        )
        .to_value();
        assert_eq!(local["content_origin"]["filed_at"], Value::Null);
        assert!(local["content_origin"].as_object().is_some_and(|origin| origin.contains_key("filed_at")));
    }

    /// Read through the remote that holds the replica, the first filing time is carried
    /// over unchanged and nothing is lost, so `upstream` stays `null`. A remote built before
    /// the member existed leaves it out; that still compares lossless and reads as `null`.
    #[test]
    fn remote_replica_keeps_the_first_filing_time_without_loss() {
        let mut at_hub = RecordProvenance::for_local_record(
            &record("alice", "federation_write", Some(replica_stored_with_time("palace-a", "drawer_test"))),
            false,
        );
        at_hub.apply_local_palace_id("palace-hub");
        let reported = at_hub.to_value();
        let result = RecordProvenance::from_remote(
            "hub",
            Some("palace-hub"),
            "drawer_test",
            Some(&reported),
            &RemoteRowFacts::default(),
        );
        assert_eq!(result.upstream, None);
        assert_eq!(result.content_origin.filed_at.as_deref(), Some("2026-11-20T06:00:00Z"));
        assert_eq!(result.filed, at_hub.filed, "`filed` is still the hub's delivery");

        let mut older = hub_replica_result();
        older["content_origin"].as_object_mut().expect("object").remove("filed_at");
        let result = RecordProvenance::from_remote(
            "hub",
            Some("palace-hub"),
            "drawer_test",
            Some(&older),
            &RemoteRowFacts::default(),
        );
        assert_eq!(result.upstream, None, "an absent `filed_at` is a null one");
        assert_eq!(result.content_origin.filed_at, None);

        // A first filing time on a `local` origin is not copied, so the remote's object stays.
        let mut local = RecordProvenance::for_local_record(&record("alice", "mcp", None), false);
        local.apply_local_palace_id("palace-hub");
        local.content_origin.filed_at = Some("2026-11-20T06:00:00Z".to_owned());
        let reported = local.to_value();
        let result = RecordProvenance::from_remote(
            "hub",
            Some("palace-hub"),
            "drawer_test",
            Some(&reported),
            &RemoteRowFacts::default(),
        );
        assert_eq!(result.content_origin.filed_at, None);
        assert_eq!(result.upstream, Some(reported));
    }

    fn hub_replica_result() -> Value {
        let mut at_hub = RecordProvenance::for_local_record(
            &record("alice", "federation_write", Some(replica_stored("palace-a", "drawer_test"))),
            false,
        );
        at_hub.apply_local_palace_id("palace-hub");
        at_hub.to_value()
    }

    #[test]
    fn remote_replica_is_translated_without_loss() {
        let reported = hub_replica_result();
        let result = RecordProvenance::from_remote(
            "hub",
            Some("palace-hub"),
            "drawer_test",
            Some(&reported),
            &RemoteRowFacts::default(),
        );
        assert_eq!(result.upstream, None, "a replica's `via: null` loses nothing");
        assert_eq!(result.held_by.origin, "remote:hub");
        assert_eq!(result.held_by.palace_id.as_deref(), Some("palace-hub"));
        assert_eq!(result.content_origin.palace_id.as_deref(), Some("palace-a"));
        assert_eq!(result.content_origin.record_id.as_deref(), Some("drawer_test"));
        assert_eq!(result.content_origin.via.as_deref(), Some("remote:hub"));
    }

    #[test]
    fn remote_federated_origin_with_via_or_missing_ids_keeps_upstream() {
        let mut with_via = hub_replica_result();
        with_via["content_origin"]["via"] = json!("remote:a-at-hub");
        assert_eq!(translate(Some("palace-hub"), &with_via).upstream.as_ref(), Some(&with_via));

        let mut no_record = hub_replica_result();
        no_record["content_origin"]["record_id"] = Value::Null;
        assert_eq!(translate(Some("palace-hub"), &no_record).upstream.as_ref(), Some(&no_record));

        let mut no_palace = hub_replica_result();
        no_palace["content_origin"]["palace_id"] = Value::Null;
        assert_eq!(translate(Some("palace-hub"), &no_palace).upstream.as_ref(), Some(&no_palace));

        // The other conditions still apply: a holding palace ID this reader was not told.
        let replica = hub_replica_result();
        assert_eq!(translate(Some("palace-x"), &replica).upstream.as_ref(), Some(&replica));
    }

    const PALACE_C: &str = "6f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f";

    /// A representative locally held result: local owner, caller-asserted
    /// agent, a full source path and a real-length palace ID.
    fn representative_local() -> Value {
        let provenance = stored(
            OwnerIdentity::Local,
            StorageOrigin::local(PALACE_C).expect("origin"),
            |entry| entry.with_agent(AgentAttribution::caller_asserted("claude").expect("agent")),
        );
        let mut row = record("claude", "mcp", Some(provenance));
        row.source_file = "/home/user/projects/notes/meeting-2026-11-27.md".to_owned();
        let mut result = RecordProvenance::for_local_record(&row, false);
        result.apply_local_palace_id(PALACE_C);
        result.to_value()
    }

    fn compact_len(value: &Value) -> usize {
        serde_json::to_string(value).expect("serialize").len()
    }

    #[test]
    fn one_hop_remote_object_is_not_much_larger_than_a_local_one() {
        let local = representative_local();
        let remote = RecordProvenance::from_remote(
            "beta",
            Some(PALACE_C),
            "drawer_0123456789abcdef",
            Some(&local),
            &RemoteRowFacts::default(),
        )
        .to_value();
        let (local_len, remote_len) = (compact_len(&local), compact_len(&remote));
        eprintln!("provenance bytes: local {local_len}, one-hop remote {remote_len}");
        // The translated content origin adds a record ID and `via`; nothing is repeated.
        assert!(remote_len <= local_len + 64, "local {local_len}, remote {remote_len}");
    }

    #[test]
    fn local_owner_round_trips_and_rejects_auth_fields() {
        let local: OwnerIdentity = serde_json::from_str(r#"{"status":"local"}"#).expect("local");
        assert_eq!(local, OwnerIdentity::Local);
        assert_eq!(serde_json::to_value(&local).expect("serialize"), json!({"status": "local"}));
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#""local""#).expect("string form"),
            OwnerIdentity::Local
        );
        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"status":"local","id":"usr_x","issuer":"i","subject":"s","email_at_write":"a@b.c"}"#
        )
        .is_err());
    }
}
