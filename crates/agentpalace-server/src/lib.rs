//! Federation HTTP server for AgentPalace.
//!
//! Exposes a AgentPalace palace over a REST API with bearer-token authentication.
//! All wire types are defined in `agentpalace-federation`; this crate provides
//! the axum router, authentication middleware, and route handlers.
//!
//! # Quick start
//!
//! ```rust,no_run
//! use agentpalace_config::AgentPalaceConfig;
//! use agentpalace_server::{TokenRegistry, build_router};
//! use agentpalace_embeddings::DeterministicStubProvider;
//! use agentpalace_core::EmbeddingProfile;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config: AgentPalaceConfig = todo!("load from disk");
//! let tokens = TokenRegistry::load(std::path::PathBuf::from("server_tokens.json"))?;
//! let provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
//! let (router, _state) = build_router(config, provider, tokens).await?;
//! // Bind and serve with axum::serve(listener, router).await?
//! # Ok(())
//! # }
//! ```

#![deny(private_interfaces)]

use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use blake3::Hasher;
use agentpalace_config::AgentPalaceConfig;
use agentpalace_core::{
    AgentAttribution, AgentName, FederatedOriginalProvenance, SourceAuthor, SourceReference,
    BUILD_VERSION, DIARY_ROOM, DIARY_TOPIC_PREFIX, DrawerId, DrawerRecord, PersistedProvenance,
    ProvenanceAction, ProvenanceHistoryEntry, RoomId, RecordingTime, SHARED_AGENT_DIARY_WING,
    Freshness, SearchQuery, SourceLocator, StorageOrigin,
    WING_PREFIX, WingId, hash_bytes, mined_drawer_id, resolve_records,
};
use agentpalace_core::near_duplicate::{
    DuplicateCandidate, IncomingDrawer, classify_duplicate, relation_blocks,
};
pub use agentpalace_core::{
    reject_payload_owner_claim, AuthenticatedOwner, EmailAtWrite, Issuer, LegacyUnknownOwner,
    OwnerId, OwnerIdentity, OwnerMetadata, OwnerScopedKey, ProvenanceEnvelope, ProvenanceError,
    Subject, SubjectBinding,
};
use agentpalace_embeddings::{EmbeddingProvider, EmbeddingRequest};
use agentpalace_federation::{
    AckMessageRequest, AddDrawerRequest, AddDrawerResponse, ChangeEventDto, ChangesQuery,
    ChangesResponse, CheckDuplicateRequest, CheckDuplicateResponse, CoordinationArtifactDto,
    CoordinationEventDto, CoordinationEventsQuery, CoordinationEventsResponse,
    CoordinationMessageDto, CoordinationTaskDto, CoordinationTaskResultDto, CoordinationTaskState,
    DeleteDrawerQuery, DrawerCorrectionRequest, DrawerMoveRequest, DrawerSearchRequest,
    DrawerSearchResponse,
    ErrorBody,
    FEDERATION_API_VERSION, InboxPageResponse, InboxQuery, InfoResponse, IngestBatchRequest,
    IngestBatchResponse, IngestFileResult, KgAddFactRequest, KgInvalidateRequest, KgQueryRequest,
    ListDrawersQuery, ListDrawersResponse, MaintenanceAbortReason as FedMaintenanceAbortReason,
    MaintenanceRunStatus as FedMaintenanceRunStatus,
    MaintenanceSkipReason as FedMaintenanceSkipReason, MaintenanceStatus, NewArtifactRequest,
    NewMessageRequest, NewTaskRequest, NewTaskResultRequest, RemoteDrawerResult, TaskLeaseRequest,
    TransitionTaskRequest,
};
use agentpalace_graph::{AddFactRequest, EntityKind, KnowledgeGraphRuntime, QueryDirection};
use agentpalace_search::{SearchRuntime, SearchRuntimePolicy};
use agentpalace_storage::{
    Artifact as CoordinationArtifact, ChangeCursor, ChangeEvent, ChangeLogStore,
    CoordinationCursor, CoordinationEvent, CoordinationStore, CoordinationVisibility, DrawerFilter,
    DrawerStore, DuplicateStrategy, EntityRegistryStore, IngestCommitRequest, IngestManifestStore,
    KnowledgeGraphStore, MaintenanceAbortReason, MaintenanceOutcome, MaintenanceRunSummary,
    MaintenanceSettings, MaintenanceSkipReason, Message as CoordinationMessage, NewArtifact,
    NewMessage, NewReceipt, NewTask, NewTaskResult, RECEIPT_KIND_DRAWER_ADD,
    RECEIPT_KIND_DRAWER_DELETE, RECEIPT_KIND_DRAWER_MOVE, RECEIPT_KIND_KG_ADD, RECEIPT_KIND_KG_INVALIDATE, ReceiptOutcome,
    ReceiptState, RevisionedWrite, StorageEngine, Task as CoordinationTask,
    TaskResult as CoordinationTaskResult, TaskState, UNSCOPED_WING,
};
use agentpalace_storage::{
    BeginCorrection, CompleteCorrection, CorrectionActor, CorrectionKind, CorrectionRejection,
    CorrectionState, DERIVED_OPERATION_ID_PREFIX, DrawerCorrectionStore, DrawerMove,
    MAX_CORRECTION_TARGETS, MoveDrawerOutcome, MoveRejection, NewCorrection, NewWithdrawal,
    NotMovableReason, ProposedReplacement, WithdrawCorrection,
    correction_idempotency_scope, derived_correction_operation_id,
    derived_withdrawal_operation_id, is_valid_correction_id,
};
use std::collections::{BTreeMap, HashMap};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use thiserror::Error;
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::Mutex;
use tracing::{info, warn};

// ─── Constants ───────────────────────────────────────────────────────────────

const DEFAULT_DUPLICATE_THRESHOLD: f32 = 0.9;
const DUPLICATE_SEARCH_LIMIT: usize = 5;
/// Default page size for list/changes endpoints.
const DEFAULT_PAGE_LIMIT: usize = 50;
/// Maximum page size clients may request.
const MAX_PAGE_LIMIT: usize = 200;
/// Maximum bytes accepted for single-drawer writes and duplicate checks.
const MAX_DRAWER_CONTENT_BYTES: usize = 256 * 1024;
/// Maximum bytes accepted for a semantic search query.
const MAX_SEARCH_QUERY_BYTES: usize = 16 * 1024;
/// Maximum number of files in one remote ingest request.
const MAX_INGEST_FILES: usize = 128;
/// Maximum chunks accepted for any single file in one remote ingest request.
const MAX_INGEST_CHUNKS_PER_FILE: usize = 512;
/// Maximum total chunk text bytes accepted in one remote ingest request.
const MAX_INGEST_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum bytes accepted in free-form KG string fields.
const MAX_KG_FIELD_BYTES: usize = 4096;
/// Default timeline rows returned when no limit is requested.
const DEFAULT_KG_TIMELINE_LIMIT: usize = 100;
/// Maximum timeline rows clients may request.
const MAX_KG_TIMELINE_LIMIT: usize = 200;
/// Maximum `lease_seconds` accepted by a coordination claim/renew request — a generous 100
/// years. `agentpalace-storage`'s `claim_task`/`renew_lease` reject a TTL that would overflow
/// `OffsetDateTime` arithmetic (see `LEASE_DURATION_OUT_OF_RANGE`) regardless of this bound, but
/// this route-level check turns an obviously-nonsensical value into a clean 400 before a request
/// ever reaches storage, rather than relying on that lower-level guard alone.
const MAX_LEASE_SECONDS: i64 = 100 * 365 * 24 * 60 * 60;

/// Derive the optional operation identifier and its owner-scoped key once.
///
/// Keeping the identifier and key in one optional value makes the keyed and
/// legacy paths explicit at every receipt/event boundary without recomputing
/// the authenticated owner scope.
fn validated_operation(
    operation_id: Option<String>,
    auth: &AuthIdentity,
) -> Result<Option<(String, OwnerScopedKey)>, ServerError> {
    operation_id
        .map(|operation_id| {
            let operation_key = auth.owner_scoped_key(operation_id.clone())?;
            Ok((operation_id, operation_key))
        })
        .transpose()
}

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Top-level error type for the federation server.
#[derive(Debug, Error)]
pub enum ServerError {
    /// The configured checkout cannot resolve the requested locator bytes.
    #[error("checkout unavailable: {0}")]
    CheckoutUnavailable(String),
    /// Invalid or missing request parameters.
    #[error("invalid params: {0}")]
    InvalidParams(String),
    /// Bearer token was missing, unrecognised, or disabled.
    #[error("unauthorized")]
    Unauthorized,
    /// Bearer token is valid but its scopes do not permit the requested
    /// operation or wing. Distinct from `Unauthorized`: this means "I know who
    /// you are, and you may not do this," not "I don't know who you are."
    #[error("forbidden")]
    Forbidden,
    /// The requested resource was not found.
    #[error("not found: {0}")]
    NotFound(String),
    /// Attempt to write a diary drawer via the federation API.
    #[error("diary drawers are not federated")]
    DiaryNotFederated,
    /// Attempt to write, claim, or replay a coordination record still parked
    /// on the reserved `wing_unscoped` backfill wing (issue #102 Stage 8).
    /// Mirrors `DiaryNotFederated`'s shape: a hard refusal, not a wing-scope
    /// check, because there is no real wing to authorize federation against
    /// until the record is re-homed.
    #[error("coordination records on wing_unscoped are not federated")]
    UnscopedNotFederated,
    /// Attempted to add a drawer that is a near-duplicate of an existing one.
    #[error("duplicate detected")]
    Duplicate(Value),
    /// A mutation replayed with the same `operation_id` but a different request body.
    ///
    /// The `operation_id` is a stable identity for the whole mutation: two different requests
    /// must not silently share one response. The idempotency layer rejects the second consuming
    /// request with this error so the caller's durable replication knows the operation id was
    /// already used.
    #[error("idempotency conflict: {0}")]
    IdempotencyConflict(String),
    /// A coordination write was rejected because of the record's current
    /// revision or state — a concurrent writer moved it, another worker holds
    /// a live lease, the task is terminal, or the caller does not own the
    /// task/lease/message it is trying to act on. `code` distinguishes the
    /// two shapes on the wire: `"revision_conflict"` carries both revisions
    /// (reload and retry with the current one) and is built directly from the
    /// typed `RevisionedWrite::Conflict` `claim_task`/`renew_lease`/
    /// `transition_task` return (see `coordination_revision_conflict`);
    /// `"coordination_conflict"` carries neither and means the write is not
    /// permitted regardless of revision (e.g. another worker's lease has not
    /// expired) — that shape is still classified from the `pub const` message
    /// fragments `coordination.rs` exports for exactly this purpose (see
    /// `coordination_storage_error`), because those rejections have no
    /// revision pair to carry and stay text-classified.
    #[error("{message}")]
    CoordinationConflict {
        /// `"revision_conflict"` or `"coordination_conflict"`.
        code: &'static str,
        /// Human-readable detail, taken from the underlying storage error.
        message: String,
        /// The revision the caller expected, present only for `code ==
        /// "revision_conflict"`.
        expected_revision: Option<i64>,
        /// The record's actual current revision, present only for `code ==
        /// "revision_conflict"`.
        actual_revision: Option<i64>,
    },
    /// Propagated storage error.
    #[error(transparent)]
    Storage(#[from] agentpalace_storage::StorageError),
    /// Propagated search error.
    #[error(transparent)]
    Search(#[from] agentpalace_search::SearchError),
    /// Propagated graph error.
    #[error(transparent)]
    Graph(#[from] agentpalace_graph::GraphError),
    /// Propagated core error.
    #[error(transparent)]
    Core(#[from] agentpalace_core::AgentPalaceError),
    /// Propagated embedding error.
    #[error(transparent)]
    Embeddings(#[from] agentpalace_embeddings::EmbeddingError),
    /// Malformed identifier (wing id, room id, drawer id).
    #[error(transparent)]
    Id(#[from] agentpalace_core::IdError),
    /// Propagated provenance error.
    #[error(transparent)]
    Provenance(#[from] agentpalace_core::ProvenanceError),
    /// JSON serialisation error.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// I/O error (e.g. reading token file).
    #[error("io error at {path}: {source}")]
    Io {
        /// Path that caused the error.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Token file format error.
    #[error("token file error: {0}")]
    TokenFile(String),
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        if matches!(
            &self,
            Self::Storage(_)
                | Self::Search(_)
                | Self::Graph(_)
                | Self::Core(_)
                | Self::Embeddings(_)
                | Self::Json(_)
                | Self::Io { .. }
                | Self::TokenFile(_)
        ) {
            warn!(error = %self, "federation request failed with internal error");
        }
        let (status, code, message) = match &self {
            Self::CheckoutUnavailable(msg) => {
                (StatusCode::CONFLICT, "checkout_unavailable", msg.clone())
            }
            Self::InvalidParams(msg) => {
                (StatusCode::BAD_REQUEST, "invalid_params", msg.as_str().to_owned())
            }
            Self::Id(err) => (StatusCode::BAD_REQUEST, "invalid_params", err.to_string()),
            Self::Provenance(err) => (
                StatusCode::BAD_REQUEST,
                "invalid_provenance",
                err.to_string(),
            ),
            Self::Unauthorized => {
                (StatusCode::UNAUTHORIZED, "unauthorized", "missing or invalid token".to_owned())
            }
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                "forbidden",
                "token does not have the required scope for this operation".to_owned(),
            ),
            Self::NotFound(msg) => (StatusCode::NOT_FOUND, "not_found", msg.clone()),
            Self::DiaryNotFederated => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "diary_not_federated",
                "diary drawers cannot be read or written via the federation API".to_owned(),
            ),
            Self::UnscopedNotFederated => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "unscoped_not_federated",
                "this coordination record is still on wing_unscoped; re-home it to a real wing \
                 before federating it"
                    .to_owned(),
            ),
            Self::Duplicate(_) => (
                StatusCode::CONFLICT,
                "duplicate",
                "near-duplicate content detected; set allow_near_duplicate=true to file it anyway"
                    .to_owned(),
            ),
            Self::IdempotencyConflict(error) => {
                (StatusCode::CONFLICT, "operation_id_conflict", error.clone())
            }
            Self::CoordinationConflict { code, message, .. } => {
                (StatusCode::CONFLICT, *code, message.clone())
            }
            Self::Storage(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                "storage operation failed".to_owned(),
            ),
            Self::Search(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "search_error",
                "search operation failed".to_owned(),
            ),
            Self::Graph(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "graph_error",
                "knowledge graph operation failed".to_owned(),
            ),
            Self::Core(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "core_error",
                "core operation failed".to_owned(),
            ),
            Self::Embeddings(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "embedding_error",
                "embedding operation failed".to_owned(),
            ),
            Self::Json(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "json_error",
                "serialization operation failed".to_owned(),
            ),
            Self::Io { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "io_error", "I/O operation failed".to_owned())
            }
            Self::TokenFile(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "token_file_error",
                "token registry unavailable".to_owned(),
            ),
        };
        let body = if let Self::Duplicate(matches) = &self {
            // 409 body includes the matches list so clients can inspect duplicates
            json!({
                "code": code,
                "message": message,
                "matches": matches,
            })
        } else if let Self::CoordinationConflict { expected_revision, actual_revision, .. } = &self
        {
            // 409 body includes the revisions (when known) so a client can decide whether to
            // reload and retry, instead of parsing `message`.
            json!({
                "code": code,
                "message": message,
                "expected_revision": expected_revision,
                "actual_revision": actual_revision,
            })
        } else {
            json!(ErrorBody { code: code.to_owned(), message })
        };
        (status, Json(body)).into_response()
    }
}

// ─── Token auth ──────────────────────────────────────────────────────────────

/// A single scoped-access operation a bearer token may be granted.
///
/// Closed set: deserialization fails (and so does the whole token-file load —
/// see [`TokenRegistry::read_file`]) on any string that is not one of these
/// variants. That is deliberate — the registry already fails closed on
/// malformed reloads, and a silently-ignored typo in a token file (e.g.
/// `"reed"` instead of `"read"`) would otherwise grant less access than the
/// operator intended without any signal.
///
/// `CoordinationRead`, `CoordinationWrite` and `CoordinationClaim` have no
/// routes yet — they exist so the token file format is stable ahead of the
/// coordination REST routes (issue #102 Stage 3), which will require them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Read,
    Write,
    Delete,
    Ingest,
    CoordinationRead,
    CoordinationWrite,
    CoordinationClaim,
}

/// Raw (pre-normalisation) form of a token-file scope entry, as deserialized
/// from JSON. See [`TokenScopeEntry`] for the normalised form used at
/// authorization time.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTokenScope {
    wings: Vec<String>,
    operations: Vec<Operation>,
}

/// A single scoped-access grant: a set of operations permitted on a set of
/// wings. One token may carry several of these; a request is authorized if
/// any one of them covers it.
#[derive(Debug, Clone)]
struct TokenScopeEntry {
    /// Wings this grant covers, expanded at load time by
    /// `normalize_scope_wing` into every spelling that should authorize a
    /// request. Exactly one dimension is aliased: the `WING_PREFIX` prefix.
    /// REST handlers (e.g. `route_drawers_add`) build a wing with
    /// `WingId::new` (validates, does not transform) while MCP paths use
    /// `WingId::normalized` (which, among other things, adds the prefix if
    /// absent) — so `myproject` and `wing_myproject` genuinely name the same
    /// wing by convention, and a raw entry missing the prefix expands to
    /// both spellings, prefix added verbatim (case preserved).
    ///
    /// Case is a different, **not** aliased, dimension: `WingId::new`'s
    /// `validate_id` accepts uppercase ASCII, so `wing_MyProject` and
    /// `wing_myproject` can be two distinct, independently-stored wings in
    /// the same palace, not two spellings of one. Folding case in an
    /// authorization grant would silently widen it to a wing the operator
    /// never named — a privilege escalation, not a convenience — so a raw
    /// entry that is already a valid `WingId` (prefixed or not) keeps its
    /// case exactly as written, in every alias it expands to. See
    /// `normalize_scope_wing` for the full precedence. The literal `"*"` is
    /// kept as-is and matches every wing.
    wings: Vec<String>,
    /// Operations this grant permits.
    operations: Vec<Operation>,
}

/// Expands one `wings` entry from a token file into the set of spellings
/// that should authorize a request. `"*"` expands to itself only.
///
/// Two dimensions, handled differently — aliasing one and never the other is
/// the whole point of this function:
///
/// - **Prefix is aliased.** `myproject` and `wing_myproject` name the same
///   wing by convention elsewhere in this codebase (`WingId::normalized`
///   adds `WING_PREFIX` when absent). So when the raw entry is a valid
///   [`WingId`] (passes [`WingId::new`], which validates but does not
///   transform) and lacks the prefix, it expands to two aliases: the entry
///   verbatim, and the entry with `WING_PREFIX` prepended — case untouched
///   in both. An entry that already has the prefix needs no second alias.
/// - **Case is never folded.** `validate_id` accepts uppercase ASCII, so
///   `wing_MyProject` and `wing_myproject` can be two distinct wings holding
///   different data, not two spellings of one — lowercasing here would let
///   a scope silently authorize a wing the operator never named. So the
///   verbatim alias (and its prefixed sibling, if produced) always keep the
///   exact case of the raw entry; there is no case-insensitive alias.
///
/// Only when the raw entry is **not** a valid `WingId` at all — malformed
/// input, e.g. embedded whitespace — does this fall back to
/// [`WingId::normalized`], which sanitizes and lowercases, as a single
/// alias. That lowercasing is acceptable there because sanitization is the
/// whole point of that path and there is no verbatim form to preserve.
fn normalize_scope_wing(raw: &str) -> Result<Vec<String>, ServerError> {
    let trimmed = raw.trim();
    if trimmed == "*" {
        return Ok(vec!["*".to_owned()]);
    }
    if let Ok(wing) = WingId::new(trimmed) {
        let verbatim = wing.as_str().to_owned();
        if verbatim.starts_with(WING_PREFIX) {
            return Ok(vec![verbatim]);
        }
        // Prefix dimension only: prepend `WING_PREFIX` verbatim, case
        // untouched. This is string concatenation, not `WingId::normalized`
        // — it must not sanitize or lowercase, or it would silently fold
        // the case dimension this function is required to leave alone.
        let prefixed = format!("{WING_PREFIX}{verbatim}");
        return Ok(vec![verbatim, prefixed]);
    }
    WingId::normalized(trimmed).map(|wing| vec![wing.as_str().to_owned()]).map_err(|err| {
        ServerError::TokenFile(format!("invalid wing `{raw}` in token scope: {err}"))
    })
}

/// Wings visible to a token for a given operation. Returned by
/// [`AuthIdentity::visible_wings`] and used by the aggregate routes (Group C:
/// taxonomy, wings, rooms, changes) to *filter* their response to what the
/// caller can see, rather than rejecting the request outright.
enum WingVisibility {
    /// Every wing is visible (unrestricted token, or a scope entry granting
    /// the operation on `"*"`).
    All,
    /// Only these wings are visible.
    Only(std::collections::BTreeSet<String>),
}

impl WingVisibility {
    fn contains(&self, wing: &str) -> bool {
        match self {
            WingVisibility::All => true,
            WingVisibility::Only(wings) => wings.contains(wing),
        }
    }
}

/// A caller's wing restriction for `coordination_read`, resolved once from its
/// [`AuthIdentity`] and owned here so the borrowed [`CoordinationVisibility`] it produces
/// (via [`Self::visibility`]) never needs to outlive a separate `Option<Vec<String>>` the
/// call site would otherwise have to keep alive alongside it.
///
/// `route_coordination_inbox`'s cross-wing branch and `route_coordination_events` both need
/// exactly this conversion; it used to be hand-copied at both sites, which is the same trap
/// that has already produced three previous coordination fixes landing on one of these two
/// routes and not the other (see the module-level "Wing authorization" note).
struct CoordinationReadScope {
    restrict_wings: Option<Vec<String>>,
}

impl CoordinationReadScope {
    fn resolve(auth: &AuthIdentity) -> Self {
        let restrict_wings = match auth.visible_wings(Operation::CoordinationRead) {
            WingVisibility::All => None,
            WingVisibility::Only(wings) => Some(wings.into_iter().collect()),
        };
        Self { restrict_wings }
    }

    /// The `CoordinationVisibility` this scope implies. Borrows `self`, so the
    /// `CoordinationReadScope` must stay alive as long as the returned value is used.
    fn visibility(&self) -> CoordinationVisibility<'_> {
        match &self.restrict_wings {
            None => CoordinationVisibility::Federated(None),
            Some(wings) => CoordinationVisibility::Federated(Some(wings.as_slice())),
        }
    }
}

/// A single entry in the bearer-token file as stored on disk.
///
/// `deny_unknown_fields` is deliberate: an absent `scopes` field means
/// unrestricted access (see below), so a typo'd key — `"scope"`,
/// `"scopees"`, a trailing space — would otherwise silently produce an
/// unrestricted token instead of the operator's intended scoped one. That
/// fails open on exactly the kind of mistake this format needs to fail
/// closed on, so an unrecognised key is a load error instead.
///
/// For issue #160, `owner` carries optional provider-neutral [`OwnerMetadata`]
/// (containing immutable internal owner ID, issuer, subject, and email-at-write).
/// Misspelled or unrecognized ownership keys fail closed via `deny_unknown_fields`
/// both on `TokenEntry` and inside `OwnerMetadata`. Omitting `owner` or setting it
/// to explicit `null` retains unchanged behavior for ordinary static-token entries.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenEntry {
    /// The raw bearer token string.
    token: String,
    /// Human-readable identity name (returned as the auth principal).
    name: String,
    /// If `false`, the token is treated as non-existent during auth.
    enabled: bool,
    /// Scoped-access grants. `None` (the field absent, or explicit JSON
    /// `null`) means the token predates scoping and keeps unrestricted
    /// access — this grandfathering rule is what keeps existing
    /// `server_tokens.json` files working unchanged. `Some(vec![])` — an
    /// explicit empty array — is a deliberate lockout with no access at all,
    /// and is NOT a synonym for absent.
    #[serde(default)]
    scopes: Option<Vec<RawTokenScope>>,
    /// Optional provider-neutral owner metadata. `None` (the field absent or
    /// explicit JSON `null`) retains unchanged behavior for ordinary static-token
    /// entries that omit owner metadata.
    #[serde(default)]
    owner: Option<OwnerMetadata>,
}

/// An in-memory token entry with its bearer token pre-hashed.
///
/// Hashing once at load time keeps the raw secret out of memory and avoids
/// rehashing every stored token on each incoming request.
#[derive(Debug, Clone)]
struct TokenRegistryEntry {
    /// Human-readable identity name (returned as the auth principal).
    name: String,
    /// If `false`, the token is treated as non-existent during auth.
    enabled: bool,
    /// BLAKE3 hash of the bearer token.
    token_hash: blake3::Hash,
    /// Resolved scopes; see [`TokenEntry::scopes`] for the `None` vs
    /// `Some(vec![])` distinction.
    scopes: Option<Vec<TokenScopeEntry>>,
    /// Optional validated owner metadata for authenticated tokens.
    owner: Option<OwnerMetadata>,
}

/// In-memory registry of bearer tokens loaded from a JSON file.
///
/// The file is reloaded automatically when its mtime changes.
#[derive(Debug)]
pub struct TokenRegistry {
    path: PathBuf,
    inner: RwLock<TokenRegistryInner>,
}

#[derive(Debug)]
struct TokenRegistryInner {
    entries: Vec<TokenRegistryEntry>,
    mtime: Option<SystemTime>,
}

impl TokenRegistry {
    /// Loads the token registry from `path`.
    ///
    /// The file must be a JSON array of token objects. Each object may include
    /// optional `scopes` and validated `owner` metadata; absent or null owner
    /// metadata preserves legacy static-token behavior. Returns `Err` if the
    /// file exists but cannot be parsed or validated.
    pub fn load(path: PathBuf) -> Result<Self, ServerError> {
        let inner = Self::read_file(&path)?;
        Ok(Self { path, inner: RwLock::new(inner) })
    }

    fn read_file(path: &PathBuf) -> Result<TokenRegistryInner, ServerError> {
        Self::check_token_file_permissions(path)?;
        let raw = std::fs::read_to_string(path)
            .map_err(|source| ServerError::Io { path: path.clone(), source })?;
        let file_entries: Vec<TokenEntry> =
            serde_json::from_str(&raw).map_err(|err| ServerError::TokenFile(err.to_string()))?;
        let mut entries = Vec::with_capacity(file_entries.len());
        let mut owner_ids = std::collections::BTreeMap::new();
        for entry in file_entries {
            if entry.name.trim().is_empty() {
                return Err(ServerError::TokenFile(
                    "token entry name must not be empty".to_owned(),
                ));
            }
            // A colon in a token's configured `name` is ambiguous with the
            // `{identity}:{claimed}` encoding `resolve_coordination_actor`
            // builds for a claimed actor that disagrees with the
            // authenticated identity (see `route_drawers_add`'s identical
            // rule). A token named `ci` claiming actor `worker` would
            // otherwise produce the same principal string, `ci:worker`, as a
            // distinct token whose configured name literally is
            // `ci:worker` — and coordination uses that exact string as a
            // lease-ownership and transition-authorization identity, not
            // just provenance. Reject at load time, matching how the
            // registry already fails closed on other malformed entries.
            if entry.name.contains(':') {
                return Err(ServerError::TokenFile(format!(
                    "token entry name `{}` must not contain `:`",
                    entry.name
                )));
            }
            if entry.enabled && entry.token.trim().is_empty() {
                return Err(ServerError::TokenFile(format!(
                    "enabled token `{}` must not be empty",
                    entry.name
                )));
            }
            if let Some(ref owner) = entry.owner {
                owner.validate().map_err(|err| {
                    ServerError::TokenFile(format!(
                        "invalid owner metadata for token `{}`: {err}",
                        entry.name
                    ))
                })?;
                // Keep the provider account's namespace stable across credentials,
                // including disabled entries that may be enabled during rotation.
                let binding = (owner.issuer.clone(), owner.subject.clone());
                if let Some(previous_id) = owner_ids.insert(binding, owner.id.clone()) {
                    if previous_id != owner.id {
                        return Err(ServerError::TokenFile(format!(
                            "conflicting owner IDs for the subject binding on token {}",
                            entry.name
                        )));
                    }
                }
            }
            let scopes = entry
                .scopes
                .map(|raw_scopes| {
                    raw_scopes
                        .into_iter()
                        .map(|raw| {
                            let wings = raw
                                .wings
                                .iter()
                                .map(|w| normalize_scope_wing(w))
                                .collect::<Result<Vec<Vec<_>>, _>>()?
                                .into_iter()
                                .flatten()
                                .collect();
                            Ok(TokenScopeEntry { wings, operations: raw.operations })
                        })
                        .collect::<Result<Vec<_>, ServerError>>()
                })
                .transpose()?;
            entries.push(TokenRegistryEntry {
                name: entry.name,
                enabled: entry.enabled,
                token_hash: blake3::hash(entry.token.as_bytes()),
                scopes,
                owner: entry.owner,
            });
        }
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        Ok(TokenRegistryInner { entries, mtime })
    }

    /// Verify the token file is not group- or world-readable.
    ///
    /// On Unix this checks `mode & 0o077 == 0`.  On Windows the check is
    /// skipped because the platform permission model is fundamentally
    /// different and the file lives in the user's home directory by default.
    #[cfg(unix)]
    fn check_token_file_permissions(path: &PathBuf) -> Result<(), ServerError> {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)
            .map_err(|source| ServerError::Io { path: path.clone(), source })?;
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(ServerError::TokenFile(format!(
                "token file `{}` has permissions {:#o}; expected 0600 or more restrictive",
                path.display(),
                mode & 0o777,
            )));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn check_token_file_permissions(_path: &PathBuf) -> Result<(), ServerError> {
        Ok(())
    }

    /// Re-reads the token file if its mtime has changed since last load.
    fn check_reload(&self) {
        let current_mtime = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        {
            // Fast path: read-lock to compare mtime
            let guard = match self.inner.read() {
                Ok(g) => g,
                Err(_) => return,
            };
            if guard.mtime == current_mtime {
                return;
            }
        }
        // Reload needed: acquire write lock
        let Ok(mut guard) = self.inner.write() else { return };
        // Double-check after acquiring the write lock
        if guard.mtime == current_mtime {
            return;
        }
        match Self::read_file(&self.path) {
            Ok(new_inner) => *guard = new_inner,
            Err(err) => {
                // Fail closed on malformed reloads so emergency revocation edits
                // cannot leave the previous token set active indefinitely.
                warn!(
                    "failed to reload token file; disabled all tokens until reload succeeds: {err}"
                );
                guard.entries.clear();
                if matches!(err, ServerError::TokenFile(_)) {
                    guard.mtime = current_mtime;
                } else {
                    guard.mtime = None;
                }
            }
        }
    }

    /// Authenticates `presented` token using constant-time comparison on BLAKE3
    /// hashes. Returns the resolved [`AuthIdentity`] (name plus scopes and optional owner metadata)
    /// for an enabled, matching token; `None` otherwise.
    pub fn authenticate(&self, presented: &str) -> Option<AuthIdentity> {
        if presented.trim().is_empty() {
            return None;
        }
        self.check_reload();
        let presented_hash = blake3::hash(presented.as_bytes());
        let guard = self.inner.read().ok()?;
        for entry in &guard.entries {
            if !entry.enabled {
                continue;
            }
            let eq: bool = presented_hash.as_bytes().ct_eq(entry.token_hash.as_bytes()).into();
            if eq {
                return Some(AuthIdentity(
                    entry.name.clone(),
                    entry.scopes.clone(),
                    entry.owner.clone(),
                ));
            }
        }
        None
    }
}

/// Extension type inserted into axum request extensions by the auth middleware.
///
/// Widened for scoped tokens (issue #102 Stage 2) to carry the token's
/// resolved scopes alongside its identity name, and extended for owner
/// provenance (issue #160) to carry optional validated [`OwnerMetadata`].
/// The identity string stays the first tuple field so existing call sites
/// (`auth.0.0`, used for `added_by` and `ChangeEvent.actor` provenance)
/// keep compiling unchanged.
#[derive(Debug, Clone)]
pub struct AuthIdentity(
    /// The authenticated identity name.
    pub String,
    /// Resolved scopes. `None` means unrestricted (grandfathered); see
    /// [`TokenEntry::scopes`] for the full `None` vs `Some(vec![])` rule.
    Option<Vec<TokenScopeEntry>>,
    /// Optional validated owner metadata for authenticated tokens.
    Option<OwnerMetadata>,
);

impl AuthIdentity {
    /// Create a new `AuthIdentity` with optional scopes and optional owner metadata.
    pub(crate) fn new(
        name: impl Into<String>,
        scopes: Option<Vec<TokenScopeEntry>>,
        owner: Option<OwnerMetadata>,
    ) -> Self {
        Self(name.into(), scopes, owner)
    }

    /// Create an unrestricted `AuthIdentity` with no scopes and no owner metadata (legacy static token).
    pub fn unrestricted(name: impl Into<String>) -> Self {
        Self(name.into(), None, None)
    }

    /// Create an unrestricted `AuthIdentity` with authenticated owner metadata.
    pub fn with_owner(name: impl Into<String>, owner: impl Into<OwnerMetadata>) -> Self {
        Self(name.into(), None, Some(owner.into()))
    }

    /// Whether this token grants the full local MCP surface.
    pub fn is_unrestricted(&self) -> bool {
        self.1.is_none()
    }

    /// The authenticated identity name.
    pub fn name(&self) -> &str {
        &self.0
    }

    /// View resolved token scope entries, or `None` if unrestricted.
    pub(crate) fn scopes(&self) -> Option<&[TokenScopeEntry]> {
        self.1.as_deref()
    }

    /// Optional validated owner metadata for authenticated tokens.
    pub fn owner(&self) -> Option<&OwnerMetadata> {
        self.2.as_ref()
    }

    /// Resolved owner identity, returning `OwnerIdentity::Authenticated` if
    /// owner metadata is configured on the token entry, or `OwnerIdentity::Unknown`
    /// if owner metadata is omitted (e.g. legacy static tokens).
    pub fn owner_identity(&self) -> OwnerIdentity {
        match &self.2 {
            Some(owner) => OwnerIdentity::Authenticated(owner.clone()),
            None => OwnerIdentity::Unknown,
        }
    }

    /// View the immutable owner ID, if authenticated.
    pub fn owner_id(&self) -> Option<&OwnerId> {
        self.2.as_ref().map(|o| &o.id)
    }

    /// True when this token carries authenticated owner metadata.
    pub fn has_owner(&self) -> bool {
        self.2.is_some()
    }

    /// View provider issuer, if authenticated.
    pub fn issuer(&self) -> Option<&Issuer> {
        self.2.as_ref().map(|o| &o.issuer)
    }

    /// View provider subject, if authenticated.
    pub fn subject(&self) -> Option<&Subject> {
        self.2.as_ref().map(|o| &o.subject)
    }

    /// View human-readable email captured at write time, if authenticated.
    pub fn email_at_write(&self) -> Option<&EmailAtWrite> {
        self.2.as_ref().map(|o| &o.email_at_write)
    }

    /// View provider subject binding (`(issuer, subject)`), if authenticated.
    pub fn subject_binding(&self) -> Option<SubjectBinding> {
        self.2.as_ref().map(|o| o.subject_binding())
    }

    /// Construct an owner-scoped key using the server-established owner identity.
    ///
    /// If the identity is authenticated, the resulting key is scoped to the owner ID.
    /// If the identity is unauthenticated/legacy, the resulting key is scoped to the
    /// reserved legacy sentinel.
    pub fn owner_scoped_key(
        &self,
        raw_key: impl Into<String>,
    ) -> std::result::Result<OwnerScopedKey, ProvenanceError> {
        OwnerScopedKey::new(self.owner_id().cloned(), raw_key)
    }

    /// True when this identity may perform `op` at all, independent of wing.
    ///
    /// This is the check used for operations with no wing concept (Group D:
    /// the KG routes — KG facts are entity-scoped, not wing-scoped, matching
    /// `resolve_kg_route` in `agentpalace-config`, which deliberately skips the
    /// wing lookup entirely) and as the coarse per-route gate applied by
    /// `operation_gate` before any wing-specific check runs: a scope entry
    /// grants the operation if it appears in its `operations` list, no matter
    /// which wings that entry covers.
    fn allows_operation(&self, op: Operation) -> bool {
        match &self.1 {
            None => true,
            Some(scopes) => scopes.iter().any(|s| scope_grants(s, op)),
        }
    }

    /// True when this identity may perform `op` specifically on `wing`.
    fn allows_wing(&self, op: Operation, wing: &str) -> bool {
        match &self.1 {
            None => true,
            Some(scopes) => scopes
                .iter()
                .any(|s| scope_grants(s, op) && s.wings.iter().any(|w| w == "*" || w == wing)),
        }
    }

    /// The set of wings visible to this identity for `op`. Used by aggregate
    /// (Group C) routes to filter their response rather than reject it.
    fn visible_wings(&self, op: Operation) -> WingVisibility {
        match &self.1 {
            None => WingVisibility::All,
            Some(scopes) => {
                let mut wings = std::collections::BTreeSet::new();
                for scope in scopes {
                    if !scope_grants(scope, op) {
                        continue;
                    }
                    if scope.wings.iter().any(|w| w == "*") {
                        return WingVisibility::All;
                    }
                    wings.extend(scope.wings.iter().cloned());
                }
                WingVisibility::Only(wings)
            }
        }
    }
}

impl<S> axum::extract::FromRequestParts<S> for AuthIdentity
where
    S: Send + Sync,
{
    type Rejection = ServerError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<AuthIdentity>()
            .cloned()
            .ok_or(ServerError::Unauthorized)
    }
}

/// Axum extractor for server-established authenticated ownership context.
///
/// Handlers can extract this parameter directly:
/// ```ignore
/// async fn route_handler(
///     owner_ctx: AuthenticatedOwnerContext,
///     // ...
/// )
/// ```
///
/// Provides convenient, direct access to the authenticated owner identity,
/// provider-neutral metadata, and underlying [`AuthIdentity`] without relying
/// on untrusted request body fields.
#[derive(Debug, Clone)]
pub struct AuthenticatedOwnerContext {
    identity: AuthIdentity,
    owner_identity: OwnerIdentity,
    owner_metadata: Option<OwnerMetadata>,
}

impl AuthenticatedOwnerContext {
    /// Create a new `AuthenticatedOwnerContext` from an [`AuthIdentity`].
    pub fn from_identity(identity: AuthIdentity) -> Self {
        let owner_identity = identity.owner_identity();
        let owner_metadata = identity.owner().cloned();
        Self {
            identity,
            owner_identity,
            owner_metadata,
        }
    }

    /// The authenticated identity name (display name / token identity).
    pub fn name(&self) -> &str {
        self.identity.name()
    }

    /// Resolved [`OwnerIdentity`] (server-established).
    pub fn owner_identity(&self) -> &OwnerIdentity {
        &self.owner_identity
    }

    /// Validated [`OwnerMetadata`], if authenticated.
    pub fn owner(&self) -> Option<&OwnerMetadata> {
        self.owner_metadata.as_ref()
    }

    /// Immutable owner ID, if authenticated.
    pub fn owner_id(&self) -> Option<&OwnerId> {
        self.identity.owner_id()
    }

    /// True when this request carries authenticated owner metadata.
    pub fn has_owner(&self) -> bool {
        self.identity.has_owner()
    }

    /// Provider issuer, if authenticated.
    pub fn issuer(&self) -> Option<&Issuer> {
        self.identity.issuer()
    }

    /// Provider subject, if authenticated.
    pub fn subject(&self) -> Option<&Subject> {
        self.identity.subject()
    }

    /// Email-at-write, if authenticated.
    pub fn email_at_write(&self) -> Option<&EmailAtWrite> {
        self.identity.email_at_write()
    }

    /// Subject binding, if authenticated.
    pub fn subject_binding(&self) -> Option<SubjectBinding> {
        self.identity.subject_binding()
    }

    /// Construct an owner-scoped key using the server-established owner identity.
    pub fn owner_scoped_key(
        &self,
        raw_key: impl Into<String>,
    ) -> std::result::Result<OwnerScopedKey, ProvenanceError> {
        self.identity.owner_scoped_key(raw_key)
    }

    /// Access the underlying [`AuthIdentity`].
    pub fn auth_identity(&self) -> &AuthIdentity {
        &self.identity
    }

    /// Consume into the underlying [`AuthIdentity`].
    pub fn into_auth_identity(self) -> AuthIdentity {
        self.identity
    }
}

impl std::ops::Deref for AuthenticatedOwnerContext {
    type Target = AuthIdentity;

    fn deref(&self) -> &Self::Target {
        &self.identity
    }
}

impl<S> axum::extract::FromRequestParts<S> for AuthenticatedOwnerContext
where
    S: Send + Sync,
{
    type Rejection = ServerError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        if let Some(ctx) = parts.extensions.get::<AuthenticatedOwnerContext>() {
            return Ok(ctx.clone());
        }

        let identity = parts
            .extensions
            .get::<AuthIdentity>()
            .cloned()
            .ok_or(ServerError::Unauthorized)?;

        Ok(Self::from_identity(identity))
    }
}

/// True when `entry` grants `op`, either directly or via the one-way
/// implication that a `coordination_claim` grant also authorizes
/// `coordination_write`. Claiming a coordination task inherently requires
/// creating/mutating it, so a token scoped to claim tasks would otherwise be
/// unable to perform the writes claiming itself entails. The implication
/// runs claim → write only: a `coordination_write` grant does NOT imply
/// `coordination_claim`, and `coordination_read` is unaffected.
///
/// This is an authorization-time rule, deliberately not expanded when the
/// token file is parsed (`RawTokenScope`/`normalize_scope_wing`) — the
/// closed set of operations an operator wrote in their token file stays
/// exactly as written; only the check applied to it is widened.
fn scope_grants(entry: &TokenScopeEntry, op: Operation) -> bool {
    entry.operations.contains(&op)
        || (op == Operation::CoordinationWrite
            && entry.operations.contains(&Operation::CoordinationClaim))
}

// ─── Server state ─────────────────────────────────────────────────────────────

/// Shared state for the federation server.
///
/// Wrapped in `Arc` and used as axum state.
pub struct ServerState<P> {
    /// AgentPalace configuration.
    pub config: AgentPalaceConfig,
    /// Storage engine (drawer store + operational store).
    pub storage: StorageEngine,
    /// Coordination store (tasks, messages, artifacts, results, audit events).
    /// Opens the same `storage.sqlite3` file as `storage`'s operational store,
    /// via its own connection — the same construction `McpRuntime::new` uses
    /// in `agentpalace-mcp`. Coordination routes are server-only as of issue
    /// #102 Stage 3; see docs/Coordination.md.
    pub coordination: CoordinationStore,
    /// Search runtime. Wrapped in a `Mutex` because `SearchRuntime::search`
    /// takes `&mut self`.
    pub search: Mutex<SearchRuntime<P>>,
    /// Bearer-token registry for auth.
    pub tokens: Arc<TokenRegistry>,
    /// The most recent maintenance run summary, if any.
    pub last_maintenance_status: std::sync::Mutex<Option<MaintenanceRunSummary>>,
    /// Typed status of the maintenance subsystem.
    pub maintenance_status: std::sync::Mutex<MaintenanceStatus>,
    /// Serializes operation-aware KG invalidations in this process. The graph effect and its
    /// receipt marker are separate durable writes; keeping overlapping recoveries out of the
    /// effect-to-marker window prevents a no-op recovery from completing the receipt before the
    /// effecting handler can append its event.
    operation_aware_kg_invalidation_lock: Arc<Mutex<()>>,
}

// ─── Router builder ──────────────────────────────────────────────────────────

/// Builds the axum `Router` for the federation server.
///
/// The returned router is ready to be passed to `axum::serve`. No TCP listener
/// is created here; Stage 3 (CLI integration) wires the listener.
///
/// # Example
///
/// ```rust,no_run
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use agentpalace_config::AgentPalaceConfig;
/// use agentpalace_server::{TokenRegistry, build_router};
/// use agentpalace_embeddings::DeterministicStubProvider;
/// use agentpalace_core::EmbeddingProfile;
///
/// let config: AgentPalaceConfig = todo!();
/// let tokens = TokenRegistry::load(std::path::PathBuf::from("server_tokens.json"))?;
/// let provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
/// let (router, _state) = build_router(config, provider, tokens).await?;
/// // let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
/// // axum::serve(listener, router).await?;
/// # Ok(())
/// # }
/// ```
pub async fn build_router<P>(
    config: AgentPalaceConfig,
    provider: P,
    tokens: TokenRegistry,
) -> Result<(Router, Arc<ServerState<P>>), ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let storage = StorageEngine::open(&config.palace_path, config.embedding_profile).await?;
    let coordination = CoordinationStore::new(config.palace_path.join("storage.sqlite3"));
    coordination.ensure_schema()?;
    let search = SearchRuntime::with_policy(
        provider,
        SearchRuntimePolicy {
            rerank_enabled: config.low_cpu.effective_rerank_enabled(),
            freshness: agentpalace_search::FreshnessPolicy {
                default: config.search.freshness_default,
                half_life_hours: config.search.half_life_hours,
                no_lift_rooms: config.search.no_lift_rooms.clone(),
            },
        },
    );

    // Extract maintenance config before moving `config` into state.
    let maintenance_settings = MaintenanceSettings {
        enabled: config.maintenance.enabled,
        idle_secs: config.maintenance.idle_secs as u64,
        version_retention_hours: config.maintenance.version_retention_hours as u64,
        tail_threshold_rows: config.maintenance.tail_threshold_rows as u64,
        small_fragment_threshold: config.maintenance.small_fragment_threshold as u64,
    };
    let background_maintenance_enabled = config.maintenance.background_enabled;

    let initial_status = if maintenance_settings.enabled {
        MaintenanceStatus::Idle
    } else {
        MaintenanceStatus::Disabled
    };

    let state = Arc::new(ServerState {
        config,
        storage,
        coordination,
        search: Mutex::new(search),
        tokens: Arc::new(tokens),
        last_maintenance_status: std::sync::Mutex::new(None),
        maintenance_status: std::sync::Mutex::new(initial_status),
        operation_aware_kg_invalidation_lock: Arc::new(Mutex::new(())),
    });

    // ── Background maintenance task ──────────────────────────────────────────
    //
    // Runs only in the long-lived HTTP hub.  Starts with an immediate startup
    // check, then loops with a jittered sleep so concurrent hubs do not
    // synchronise their runs. Storage write paths reset the idle timer, so
    // maintenance only fires when writes have been idle for the configured duration.
    if maintenance_settings.enabled && background_maintenance_enabled {
        let task_state = Arc::clone(&state);
        let settings = maintenance_settings;
        tokio::spawn(async move {
            // Startup maintenance check
            info!("performing startup maintenance check");
            // Both mutexes below guard a plain status value with no invariant a panic
            // could corrupt, so recovering from poison is strictly better than
            // panicking a second time on every subsequent read/write of this state.
            *task_state.maintenance_status.lock().unwrap_or_else(PoisonError::into_inner) =
                MaintenanceStatus::Running;
            match task_state.storage.run_maintenance(&settings).await {
                Ok(summary) => {
                    *task_state
                        .last_maintenance_status
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(summary.clone());
                    *task_state.maintenance_status.lock().unwrap_or_else(PoisonError::into_inner) =
                        summary_to_status(&summary);
                }
                Err(e) => {
                    warn!(error = %e, "startup maintenance run failed");
                    *task_state.maintenance_status.lock().unwrap_or_else(PoisonError::into_inner) =
                        MaintenanceStatus::Failed { message: e.to_string() };
                }
            }

            loop {
                task_state.storage.wait_for_maintenance_window(settings.idle_secs).await;
                info!("background maintenance check");
                *task_state.maintenance_status.lock().unwrap_or_else(PoisonError::into_inner) =
                    MaintenanceStatus::Running;
                match task_state.storage.run_maintenance(&settings).await {
                    Ok(summary) => {
                        *task_state
                            .last_maintenance_status
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = Some(summary.clone());
                        *task_state
                            .maintenance_status
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = summary_to_status(&summary);
                    }
                    Err(e) => {
                        warn!(error = %e, "background maintenance run failed");
                        *task_state
                            .maintenance_status
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) =
                            MaintenanceStatus::Failed { message: e.to_string() };
                    }
                }
            }
        });
    }

    // Unauthenticated routes
    let public = Router::new().route("/v1/health", get(route_health));

    // Authenticated routes — wrapped with the auth middleware, and each with a
    // per-route operation gate (see "Route authorization" below) declaring the
    // operation that route requires. `/v1/info` carries no gate: any
    // authenticated token may call it.
    //
    // This is the closed remote REST allowlist. Keep new remote operations
    // explicit here and add them to docs/Demo-Hub-REST-Inventory.md; paths
    // handled elsewhere (including `/mcp` and test-only routes) are not
    // implicitly demo-enabled and therefore fail closed at the router.
    //
    // Ingest batch/preflight get a 16 MiB body limit (vs axum's 2 MiB default)
    // through this separate sub-router; other routes keep the default.
    let ingest_route = Router::new()
        .route(
            "/v1/ingest/preflight",
            post(route_ingest_preflight::<P>).layer(middleware::from_fn(require_ingest)),
        )
        .route(
            "/v1/ingest/batch",
            post(route_ingest_batch::<P>).layer(middleware::from_fn(require_ingest)),
        )
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(Arc::clone(&state), auth_middleware::<P>));

    let protected = Router::new()
        .route("/v1/info", get(route_info::<P>))
        // `/v1/drawers/{search,check_duplicate,corrections,moves}` are static siblings of
        // `/v1/drawers/{id}`, so a drawer whose ID is one of those names would be shadowed.
        // GET and DELETE on them reach the ordinary drawer handlers with that ID.
        .route(
            "/v1/drawers/search",
            post(route_drawers_search::<P>)
                .layer(middleware::from_fn(require_read))
                .merge(shadowed_drawer_id_routes::<P>()),
        )
        .route(
            "/v1/drawers/check_duplicate",
            post(route_drawers_check_duplicate::<P>)
                .layer(middleware::from_fn(require_read))
                .merge(shadowed_drawer_id_routes::<P>()),
        )
        .route(
            "/v1/drawers",
            post(route_drawers_add::<P>).layer(middleware::from_fn(require_write)),
        )
        .route("/v1/drawers", get(route_drawers_list::<P>).layer(middleware::from_fn(require_read)))
        .route(
            "/v1/drawers/corrections",
            post(route_drawers_corrections::<P>)
                .layer(middleware::from_fn(require_write))
                .merge(shadowed_drawer_id_routes::<P>()),
        )
        .route(
            "/v1/drawers/moves",
            post(route_drawers_moves::<P>)
                .layer(middleware::from_fn(require_write))
                .merge(shadowed_drawer_id_routes::<P>()),
        )
        .route(
            "/v1/drawers/{id}",
            get(route_drawers_get::<P>).layer(middleware::from_fn(require_read)),
        )
        .route(
            "/v1/drawers/{id}",
            delete(route_drawers_delete::<P>).layer(middleware::from_fn(require_delete)),
        )
        .route("/v1/kg/query", post(route_kg_query::<P>).layer(middleware::from_fn(require_read)))
        .route("/v1/kg/facts", post(route_kg_add::<P>).layer(middleware::from_fn(require_write)))
        .route(
            "/v1/kg/facts/invalidate",
            post(route_kg_invalidate::<P>).layer(middleware::from_fn(require_write)),
        )
        .route(
            "/v1/kg/timeline",
            get(route_kg_timeline::<P>).layer(middleware::from_fn(require_read)),
        )
        .route("/v1/kg/stats", get(route_kg_stats::<P>).layer(middleware::from_fn(require_read)))
        .route("/v1/taxonomy", get(route_taxonomy::<P>).layer(middleware::from_fn(require_read)))
        .route("/v1/wings", get(route_wings::<P>).layer(middleware::from_fn(require_read)))
        .route("/v1/rooms", get(route_rooms::<P>).layer(middleware::from_fn(require_read)))
        .route("/v1/changes", get(route_changes::<P>).layer(middleware::from_fn(require_read)))
        .route(
            "/v1/coordination/tasks",
            post(route_coordination_task_create::<P>)
                .layer(middleware::from_fn(require_coordination_write))
                .merge(
                    get(route_coordination_tasks::<P>)
                        .layer(middleware::from_fn(require_coordination_read)),
                ),
        )
        .route(
            "/v1/coordination/tasks/{id}",
            get(route_coordination_task_get::<P>)
                .layer(middleware::from_fn(require_coordination_read)),
        )
        .route(
            "/v1/coordination/tasks/{id}/claim",
            post(route_coordination_task_claim::<P>)
                .layer(middleware::from_fn(require_coordination_claim)),
        )
        .route(
            "/v1/coordination/tasks/{id}/renew",
            post(route_coordination_task_renew::<P>)
                .layer(middleware::from_fn(require_coordination_claim)),
        )
        .route(
            "/v1/coordination/tasks/{id}/transition",
            post(route_coordination_task_transition::<P>)
                .layer(middleware::from_fn(require_coordination_claim)),
        )
        .route(
            "/v1/coordination/messages",
            post(route_coordination_message_send::<P>)
                .layer(middleware::from_fn(require_coordination_write)),
        )
        .route(
            "/v1/coordination/messages/{id}",
            get(route_coordination_message_get::<P>)
                .layer(middleware::from_fn(require_coordination_read)),
        )
        .route(
            "/v1/coordination/messages/{id}/ack",
            post(route_coordination_message_ack::<P>)
                .layer(middleware::from_fn(require_coordination_write)),
        )
        .route(
            "/v1/coordination/inbox",
            get(route_coordination_inbox::<P>)
                .layer(middleware::from_fn(require_coordination_read)),
        )
        .route(
            "/v1/coordination/artifacts",
            post(route_coordination_artifact_put::<P>)
                .layer(middleware::from_fn(require_coordination_write)),
        )
        .route(
            "/v1/coordination/artifacts/{id}",
            get(route_coordination_artifact_get::<P>)
                .layer(middleware::from_fn(require_coordination_read)),
        )
        .route(
            "/v1/coordination/results",
            post(route_coordination_result_put::<P>)
                .layer(middleware::from_fn(require_coordination_write)),
        )
        .route(
            "/v1/coordination/results/{id}",
            get(route_coordination_result_get::<P>)
                .layer(middleware::from_fn(require_coordination_read)),
        )
        .route(
            "/v1/coordination/events",
            get(route_coordination_events::<P>)
                .layer(middleware::from_fn(require_coordination_read)),
        )
        .layer(middleware::from_fn_with_state(Arc::clone(&state), auth_middleware::<P>));

    let router = public.merge(protected).merge(ingest_route).with_state(Arc::clone(&state));
    Ok((router, state))
}

// ─── Auth middleware ──────────────────────────────────────────────────────────

async fn auth_middleware<P>(
    State(state): State<Arc<ServerState<P>>>,
    mut request: Request<Body>,
    next: Next,
) -> Response
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));

    match token.and_then(|t| state.tokens.authenticate(t)) {
        Some(identity) => {
            request.extensions_mut().insert(identity.owner_identity());
            if let Some(owner) = identity.owner() {
                request.extensions_mut().insert(owner.clone());
            }
            request
                .extensions_mut()
                .insert(AuthenticatedOwnerContext::from_identity(identity.clone()));
            request.extensions_mut().insert(identity);
            next.run(request).await
        }
        None => ServerError::Unauthorized.into_response(),
    }
}

// ─── Route authorization ───────────────────────────────────────────────────────
//
// Two layers do the work, matching the route groups in
// docs/Coordination-Phase-3-Design.md (Stage 2):
//
// 1. Operation gate (this section) — attached per-route via
//    `MethodRouter::layer` above, so the required operation is declared right
//    next to the route registration rather than threaded through every
//    handler signature. It runs after `auth_middleware` (which has already
//    inserted `AuthIdentity` into the request extensions) and rejects with
//    403 before the handler runs at all if the identity is not granted the
//    operation by any scope entry. This alone is sufficient for routes with
//    no wing concept at all (Group D: the KG routes).
// 2. Wing check inside the handler — for routes where the wing is only known
//    once the body is parsed or a resource is looked up (Group A-body:
//    `POST /v1/drawers`, `POST /v1/ingest/batch`; Group B: get/delete by id),
//    or where the route aggregates across wings and must filter its response
//    rather than reject the request (Group C: taxonomy/wings/rooms/changes,
//    and — despite having no wing in its own request — `check_duplicate`,
//    because its response can still reveal which wing a match lives in).
//    These call `AuthIdentity::allows_wing` or `AuthIdentity::visible_wings`
//    directly inside the handler; see each one.

async fn require_read(request: Request<Body>, next: Next) -> Response {
    operation_gate(Operation::Read, request, next).await
}

async fn require_write(request: Request<Body>, next: Next) -> Response {
    operation_gate(Operation::Write, request, next).await
}

async fn require_delete(request: Request<Body>, next: Next) -> Response {
    operation_gate(Operation::Delete, request, next).await
}

async fn require_ingest(request: Request<Body>, next: Next) -> Response {
    operation_gate(Operation::Ingest, request, next).await
}

async fn require_coordination_read(request: Request<Body>, next: Next) -> Response {
    operation_gate(Operation::CoordinationRead, request, next).await
}

async fn require_coordination_write(request: Request<Body>, next: Next) -> Response {
    operation_gate(Operation::CoordinationWrite, request, next).await
}

async fn require_coordination_claim(request: Request<Body>, next: Next) -> Response {
    operation_gate(Operation::CoordinationClaim, request, next).await
}

/// Shared implementation for the per-route operation gates above. A missing
/// `AuthIdentity` extension falls back to 401 defensively; it should be
/// unreachable in practice because every route these gates are attached to
/// also runs behind `auth_middleware`, which always runs first (see
/// `build_router`) and rejects unauthenticated requests before routing.
async fn operation_gate(op: Operation, request: Request<Body>, next: Next) -> Response {
    match request.extensions().get::<AuthIdentity>() {
        Some(identity) if identity.allows_operation(op) => next.run(request).await,
        Some(_) => ServerError::Forbidden.into_response(),
        None => ServerError::Unauthorized.into_response(),
    }
}

// ─── Health ──────────────────────────────────────────────────────────────────

async fn route_health() -> impl IntoResponse {
    Json(json!({"status": "ok"}))
}

// ─── Info ─────────────────────────────────────────────────────────────────────

/// Converts a [`MaintenanceRunSummary`] (from the storage engine) into a
/// [`MaintenanceStatus`] (the federation DTO) by examining the tier outcomes.
fn summary_to_status(summary: &MaintenanceRunSummary) -> MaintenanceStatus {
    if summary.tier_results.is_empty() {
        return MaintenanceStatus::Disabled;
    }

    let all_skipped = summary
        .tier_results
        .iter()
        .all(|r| matches!(r.outcome, MaintenanceOutcome::Skipped { .. }));
    let any_aborted = summary
        .tier_results
        .iter()
        .any(|r| matches!(r.outcome, MaintenanceOutcome::Aborted { .. }));
    let any_failed =
        summary.tier_results.iter().any(|r| matches!(r.outcome, MaintenanceOutcome::Failed { .. }));
    let any_completed = summary
        .tier_results
        .iter()
        .any(|r| matches!(r.outcome, MaintenanceOutcome::Completed { .. }));

    if all_skipped {
        let reason = summary.tier_results.first().and_then(|r| match &r.outcome {
            MaintenanceOutcome::Skipped { reason } => Some(reason),
            _ => None,
        });
        let fed_reason = match reason {
            Some(MaintenanceSkipReason::NotIdle) => FedMaintenanceSkipReason::NotIdle,
            Some(MaintenanceSkipReason::NothingToDo) => FedMaintenanceSkipReason::NothingToDo,
            _ => FedMaintenanceSkipReason::NotIdle,
        };
        return MaintenanceStatus::Skipped { reason: fed_reason };
    }

    if any_aborted && !any_completed {
        let reason = summary.tier_results.iter().find_map(|r| match &r.outcome {
            MaintenanceOutcome::Aborted { reason, .. } => Some(reason),
            _ => None,
        });
        let fed_reason = match reason {
            Some(MaintenanceAbortReason::ConcurrentRun) => FedMaintenanceAbortReason::ConcurrentRun,
            Some(MaintenanceAbortReason::Shutdown) => FedMaintenanceAbortReason::Shutdown,
            Some(MaintenanceAbortReason::Timeout) => FedMaintenanceAbortReason::Timeout,
            _ => FedMaintenanceAbortReason::ConcurrentRun,
        };
        return MaintenanceStatus::Aborted { reason: fed_reason };
    }

    if any_failed && !any_completed {
        let msg = summary
            .tier_results
            .iter()
            .find_map(|r| match &r.outcome {
                MaintenanceOutcome::Failed { message } => Some(message.clone()),
                _ => None,
            })
            .unwrap_or_default();
        return MaintenanceStatus::Failed { message: msg };
    }

    let fed_status = match summary.status {
        agentpalace_storage::MaintenanceRunStatus::Success => FedMaintenanceRunStatus::Success,
        agentpalace_storage::MaintenanceRunStatus::Partial => FedMaintenanceRunStatus::Partial,
        agentpalace_storage::MaintenanceRunStatus::Failure => FedMaintenanceRunStatus::Failure,
    };
    MaintenanceStatus::Completed { status: fed_status }
}

async fn route_info<P>(
    State(state): State<Arc<ServerState<P>>>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let last_run = state
        .last_maintenance_status
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|s| serde_json::to_value(s).ok());

    let status = state.maintenance_status.lock().unwrap_or_else(PoisonError::into_inner).clone();

    Ok(Json(InfoResponse {
        palace_id: Some(state.storage.palace_id().to_owned()),
        server_version: BUILD_VERSION.to_owned(),
        federation_api_version: FEDERATION_API_VERSION,
        embedding_profile: state.config.embedding_profile.as_str().to_owned(),
        capabilities: vec![
            "drawers".to_owned(),
            "kg".to_owned(),
            "changes".to_owned(),
            "taxonomy".to_owned(),
            "ingest".to_owned(),
            "coordination".to_owned(),
            "coordination_task_list".to_owned(),
            "idempotent_mutations".to_owned(),
            "resumable_ingest".to_owned(),
            "ingest_preflight".to_owned(),
            agentpalace_federation::SEARCH_FRESHNESS_CAPABILITY.to_owned(),
            agentpalace_federation::DUPLICATE_SERIES_CAPABILITY.to_owned(),
            agentpalace_federation::PROVENANCE_V1_CAPABILITY.to_owned(),
            agentpalace_federation::REPLICA_ORIGIN_V1_CAPABILITY.to_owned(),
            agentpalace_federation::CHANGES_COMMIT_ORDER_CAPABILITY.to_owned(),
            agentpalace_federation::DRAWER_CORRECTIONS_V1_CAPABILITY.to_owned(),
            agentpalace_federation::DRAWER_MOVES_V1_CAPABILITY.to_owned(),
        ],
        maintenance_enabled: state.config.maintenance.enabled,
        maintenance_background_enabled: state.config.maintenance.background_enabled,
        maintenance_idle_secs: state.config.maintenance.idle_secs as u64,
        maintenance_last_run: last_run,
        maintenance_status: status,
    }))
}

// ─── Drawers: search ─────────────────────────────────────────────────────────

async fn route_drawers_search<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<DrawerSearchRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    if body.query.len() > MAX_SEARCH_QUERY_BYTES {
        return Err(ServerError::InvalidParams(format!(
            "query must be at most {MAX_SEARCH_QUERY_BYTES} bytes"
        )));
    }

    let limit =
        body.limit.unwrap_or(5).max(1).min(state.config.low_cpu.effective_search_results_limit());

    let wing = body.wing.as_deref().map(WingId::new).transpose()?;
    let room = body.room.as_deref().map(RoomId::new).transpose()?;
    let view = body.view.clone();

    // Group A: wing is optional here. When given, it must be authorized
    // outright (403 on mismatch). When absent this is a cross-wing read, so
    // instead of rejecting we filter the results below to what the token can
    // see (Group C-style filtering), matching Group A's documented rule.
    if let Some(w) = &wing {
        if !auth.0.allows_wing(Operation::Read, w.as_str()) {
            return Err(ServerError::Forbidden);
        }
    }
    let visibility = wing.is_none().then(|| auth.0.visible_wings(Operation::Read));
    let freshness = body
        .prefer
        .as_deref()
        .map(|value| {
            Freshness::parse(value).ok_or_else(|| {
                ServerError::InvalidParams(format!(
                    "prefer must be one of relevant, balanced, recent; got `{value}`"
                ))
            })
        })
        .transpose()?;

    // Diary rows and scope-invisible rows are excluded inside the search
    // runtime, before ranking: they neither take result slots (the runtime
    // widens its candidate window instead) nor set a freshness reference time,
    // so what another scope filed cannot change the order this caller sees.
    //
    // Committed drawer corrections (issue #156) are then applied to the ranked hits, exactly
    // as the local `agentpalace_search` does: a corrected hit is shown as its current account
    // with a `replaces` entry, a retracted hit moves to the response-level `retracted` list.
    // The correction step reads `2 × limit` hits so a page of collapsed duplicates still fills.
    let keep = |record: &DrawerRecord| {
        !is_diary_wing_or_room(record.wing.as_str(), record.room.as_str())
            && visibility.as_ref().is_none_or(|v| v.contains(record.wing.as_str()))
    };
    let page = {
        let mut search = state.search.lock().await;
        search
            .search_corrected_filtered(
                state.storage.drawer_store(),
                state.storage.operational_store(),
                &SearchQuery {
                    text: body.query,
                    wing: wing.clone(),
                    room,
                    limit,
                    profile: state.config.embedding_profile,
                    view,
                    freshness,
                },
                keep,
            )
            .await?
    };
    // A correction filed in this palace's own local path may name a diary entry together
    // with ordinary drawers (targets share a wing, not a room), so a chain can pass through a
    // diary replacement. The pointers into a chain that a hit returned as itself carries
    // (`correction.current_drawer_id`, a retraction's `chain_end_id`) are left out when they
    // name a drawer this token may not be served.
    let mut page = page;
    let pointers = page
        .results
        .iter()
        .filter_map(|corrected| corrected.correction.as_ref()?.current_drawer_id.clone())
        .chain(page.retracted.iter().filter_map(|hit| hit.chain_end_id.clone()))
        .collect::<Vec<_>>();
    let unservable = unservable_drawer_ids(&state, &auth.0, pointers).await?;
    for corrected in &mut page.results {
        if let Some(marker) = &mut corrected.correction
            && marker.current_drawer_id.as_ref().is_some_and(|id| unservable.contains(id))
        {
            marker.current_drawer_id = None;
        }
    }
    for hit in &mut page.retracted {
        if hit.chain_end_id.as_ref().is_some_and(|id| unservable.contains(id)) {
            hit.chain_end_id = None;
        }
    }

    // A correction and its replacement share one wing, and the hits were filtered above, so a
    // swap cannot reach a drawer this token may not read. Check the shown drawer anyway: the
    // invariant is storage's, and a result is the one place a leak would surface.
    let shown_visible = |result: &agentpalace_core::SearchResult| {
        !is_diary_wing_or_room(result.wing.as_str(), result.room.as_str())
            && wing.as_ref().is_none_or(|w| w.as_str() == result.wing.as_str())
            && auth.0.allows_wing(Operation::Read, result.wing.as_str())
    };
    let retracted = page
        .retracted
        .iter()
        .filter(|hit| auth.0.allows_wing(Operation::Read, hit.wing.as_str()))
        .map(agentpalace_search::RetractedHit::to_json)
        .collect::<Vec<_>>();
    let results: Vec<RemoteDrawerResult> = page
        .results
        .into_iter()
        .filter(|corrected| shown_visible(&corrected.result))
        .take(limit)
        .enumerate()
        .map(|(index, corrected)| {
            let mut members = json!({});
            corrected.annotate_json(&mut members);
            let result = corrected.result;
            RemoteDrawerResult {
                drawer_id: result
                    .drawer_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned())
                    .unwrap_or_default(),
                wing: result.wing.as_str().to_owned(),
                room: result.room.as_str().to_owned(),
                rank: index + 1,
                score: result.score,
                content: result.content,
                source_file: Some(result.source_file).filter(|s| !s.is_empty()),
                content_hash: result.content_hash,
                filed_at: result
                    .filed_at
                    .and_then(|value| value.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok()),
                added_by: None,
                provenance: result.provenance.map(|mut provenance| {
                    provenance.apply_local_palace_id(state.storage.palace_id());
                    provenance.to_value()
                }),
                stale: result.stale,
                date: result.date.map(|value| value.to_string()),
                ingest_mode: result.ingest_mode,
                replaces: members["replaces"].as_array().cloned().unwrap_or_default(),
                similarity_source: members["similarity_source"].as_str().map(str::to_owned),
                correction: members.get("correction").cloned(),
                replacement_missing: members["replacement_missing"].as_bool().unwrap_or(false),
                correction_id: members["correction_id"].as_str().map(str::to_owned),
            }
        })
        .collect();

    Ok(Json(DrawerSearchResponse { results, retracted }))
}

// ─── Drawers: add ────────────────────────────────────────────────────────────

async fn route_drawers_add<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<AddDrawerRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    if body.content.len() > MAX_DRAWER_CONTENT_BYTES {
        return Err(ServerError::InvalidParams(format!(
            "content must be at most {MAX_DRAWER_CONTENT_BYTES} bytes"
        )));
    }

    // Reject diary-shaped writes. A content rule, not an identity rule: it
    // runs before and independent of the scope check below, and applies
    // regardless of what the token is scoped to.
    if is_diary_wing_or_room(&body.wing, &body.room) {
        return Err(ServerError::DiaryNotFederated);
    }
    if let Some(sf) = &body.source_file {
        if sf.starts_with(DIARY_TOPIC_PREFIX) {
            return Err(ServerError::DiaryNotFederated);
        }
    }

    let wing = WingId::new(&body.wing)?;
    let room = RoomId::new(&body.room)?;

    // Group A: wing is required and body-derived, so it can only be checked
    // here, not in the per-route operation gate.
    if !auth.0.allows_wing(Operation::Write, wing.as_str()) {
        return Err(ServerError::Forbidden);
    }

    // Reject out-of-bound source attribution before any receipt or duplicate work, then
    // normalize it exactly as storage does (`SourceAuthor`/`SourceReference` trim), so the
    // receipt hash, recovery comparison and stored row all see the same values.
    validate_source_fields(body.source_author.as_deref(), &body.source_refs)?;
    // A replica's first-filing palace (#212). Not part of the receipt hash: it is filled at
    // delivery time, so a retry of the same queued add may carry it when the first attempt
    // did not. A replay returns the stored response and never changes a stored origin.
    let replica_palace = replica_origin(state.storage.palace_id(), body.origin_palace_id.as_deref())?;
    // When the replica was first filed there. Not part of the receipt hash either: it
    // travels only with the origin.
    let replica_filed_at = replica_filed_at(
        body.origin_palace_id.as_deref(),
        replica_palace.as_deref(),
        body.origin_filed_at.as_deref(),
    )?;
    let mut body = body;
    body.source_author = body.source_author.map(|author| author.trim().to_owned());
    body.source_refs = body.source_refs.iter().map(|reference| reference.trim().to_owned()).collect();

    let identity = auth.0.0.clone();
    // Normalize metadata exactly as the apply path below does. Recovery must verify every
    // mutation-affecting field before treating a pre-applied drawer as this operation's effect.
    let effective_source_file = body.source_file.as_deref().unwrap_or("");
    let effective_added_by = match body.added_by.as_deref() {
        Some(claimed) if claimed != identity.as_str() => format!("{identity}:{claimed}"),
        _ => identity.clone(),
    };

    let operation = validated_operation(body.operation_id.clone(), &auth.0)?;
    // Resolve the drawer identity. A caller-supplied `drawer_id` is preserved
    // verbatim so replicated adds converge on a stable identity instead of the
    // receiver minting a fresh one; when absent, the first attempt derives one
    // and the receipt pins it so crash recovery re-applies to the same id.
    let resolved_target_id = match &body.drawer_id {
        Some(supplied) => DrawerId::new(supplied)?,
        None => generated_drawer_id(
            "drawer",
            wing.as_str(),
            room.as_str(),
            &body.content,
            OffsetDateTime::now_utc(),
        )?,
    };
    check_replica_record_id(replica_palace.as_deref(), resolved_target_id.as_str())?;
    // The drawer id to actually store. Set once a receipt pins the target on the
    // first attempt and then consulted (unchanged) on recovery, so a re-applied
    // mutation lands on the same id instead of a freshly derived one.
    let mut pinned_drawer_id: Option<String> = None;
    let receipts = state.storage.receipt_store();

    if let Some((op, operation_key)) = operation.as_ref() {
        let mut hashed = vec![
            ("wing", json!(body.wing)),
            ("room", json!(body.room)),
            ("content", json!(&body.content)),
            ("source_file", json!(&body.source_file)),
            // The stored author is derived from the authenticated identity and the optional
            // claimed provenance. Hash that effective value so two bearer identities cannot
            // replay or race the same receipt and receive credit for one another's drawer.
            ("effective_added_by", json!(&effective_added_by)),
            ("drawer_id", json!(&body.drawer_id)),
        ];
        // The override decides whether the duplicate check refuses or applies the add, so
        // it is part of the mutation's identity. Hashed only when set, so receipts written
        // before the flag existed keep their hashes.
        if body.allow_near_duplicate {
            hashed.push(("allow_near_duplicate", json!(true)));
        }
        // Source attribution is persisted with the drawer (#157), so a retry that names a
        // different source is a different mutation. Hashed only when set, so receipts
        // written before these fields existed keep their hashes.
        if let Some(author) = &body.source_author {
            hashed.push(("source_author", json!(author)));
        }
        if !body.source_refs.is_empty() {
            hashed.push(("source_refs", json!(&body.source_refs)));
        }
        let request_hash = mutation_request_hash(&hashed);
        let outcome = receipts.begin_receipt(&NewReceipt {
            operation_key: (*operation_key).clone(),
            operation_kind: RECEIPT_KIND_DRAWER_ADD.to_owned(),
            request_hash,
            target_id: resolved_target_id.as_str().to_owned(),
            provenance: Some(receipt_provenance(
                &auth.0,
                operation_key,
            )?),
        })?;

        match outcome {
            ReceiptOutcome::Conflict { .. } => {
                return Err(ServerError::IdempotencyConflict(format!(
                    "operation `{op}` was already used by a different add request"
                )));
            }
            ReceiptOutcome::Replay(receipt) => {
                // Identical request already completed: replay the durable response,
                // performing no side effects.
                let response = receipt.response.unwrap_or_else(|| json!({"success": true}));
                return Ok(Json(response));
            }
            ReceiptOutcome::Recover(receipt) => {
                pinned_drawer_id = Some(receipt.target_id.clone());
                // A prior attempt started but never completed (crash). Inspect the stable target
                // state: if the drawer already exists the add already applied, so converge on the
                // pinned target id and complete the receipt instead of re-running the mutation.
                let target = DrawerId::new(&receipt.target_id)?;
                if let Some(existing) = state.storage.drawer_store().get_drawer(&target).await? {
                    if existing.content != body.content
                        || existing.wing.as_str() != wing.as_str()
                        || existing.room.as_str() != room.as_str()
                        || existing.source_file != effective_source_file
                        || existing.added_by != effective_added_by
                        || !stored_source_matches(&existing, body.source_author.as_deref(), &body.source_refs)
                    {
                        return Err(ServerError::IdempotencyConflict(format!(
                            "operation `{op}` recovered drawer `{}` with mismatched content/wing/room/source_file/added_by/source attribution",
                            receipt.target_id
                        )));
                    }
                    // The original response listed the series this drawer joined. Recompute it,
                    // excluding the recovered drawer itself, so a recovered add answers like
                    // the live path did.
                    let (_, similar) = classified_add_matches(
                        &state,
                        &auth.0,
                        &body.content,
                        wing.as_str(),
                        body.source_file.as_deref(),
                        body.allow_near_duplicate,
                        Some(receipt.target_id.as_str()),
                    )
                    .await?;
                    let response = serde_json::to_value(AddDrawerResponse {
                        similar,
                        ..add_drawer_response(&receipt.target_id, wing.as_str(), room.as_str())
                    })?;
                    // Recover the finding-6-class crash window: the add committed but the
                    // `drawer_added` change event never landed. Restore exactly one event —
                    // atomically, so a crash between the restore and `complete_receipt`, or two
                    // concurrent retries, cannot double-append — before completing the receipt.
                    // Wing/room come from the request, verified above to match the drawer.
                    restore_added_event(
                        &state,
                        &receipt.target_id,
                        &operation_key.to_string(),
                        identity.as_str(),
                        wing.as_str(),
                        room.as_str(),
                    )?;
                    receipts.complete_receipt(operation_key, &response)?;
                    return Ok(Json(response));
                }
            }
            ReceiptOutcome::Fresh(receipt) => {
                pinned_drawer_id = Some(receipt.target_id.clone());
            }
        }
    }

    // Duplicate check. `find_duplicates` scans every wing, but this handler
    // has only established that the caller may WRITE `wing` — not that it may
    // READ whatever wing a near-duplicate happens to live in. Filtering only
    // the returned `matches` is not enough: the 409 status itself is the
    // oracle. So, mirroring `route_drawers_check_duplicate` (identical
    // shape), filter to `visible_wings(Operation::Read)` plus the diary rule
    // BEFORE deciding whether to return 409 at all. For an unrestricted token
    // every wing is visible, so behaviour is unchanged.
    //
    // Trade-off, deliberate — see docs/Federation.md §1.5: a scoped writer
    // can now create a drawer that duplicates content in a wing it cannot
    // read, because that duplicate is invisible to this check. The
    // alternative — reporting it — would disclose that wing's content to a
    // caller not authorized to read it, which is worse.
    let (duplicates, similar) = classified_add_matches(
        &state,
        &auth.0,
        &body.content,
        wing.as_str(),
        body.source_file.as_deref(),
        body.allow_near_duplicate,
        None,
    )
    .await?;
    if !duplicates.is_empty() {
        let mut duplicates = duplicates;
        annotate_duplicate_corrections(&state, &auth.0, &mut duplicates).await?;
        return Err(ServerError::Duplicate(Value::Array(duplicates)));
    }
    let now = OffsetDateTime::now_utc();
    // When an operation_id is present the identity was pinned by the receipt's `target_id` on the
    // first attempt — either the caller-supplied id (preserved verbatim) or the derived one — so a
    // recovered re-apply lands on the exact same drawer rather than generating a fresh id.
    let drawer_id = match pinned_drawer_id {
        Some(pinned) => DrawerId::new(&pinned)?,
        None => resolved_target_id,
    };
    let source_file = body.source_file.unwrap_or_default();
    let added_by = effective_added_by;
    let mut record = build_drawer_record(
        &state,
        drawer_id.clone(),
        wing.clone(),
        room.clone(),
        source_file.clone(),
        added_by.clone(),
        "federation_write".to_owned(),
        body.content,
        now,
    )
    .await?;
    let mut provenance = drawer_provenance(
        state.storage.palace_id(),
        &auth.0,
        body.added_by.as_deref(),
        body.source_author.as_deref(),
        &body.source_refs,
    )?;
    if let Some(origin) = &replica_palace {
        record_replica_origin(&mut provenance, origin, &drawer_id, replica_filed_at)?;
    }
    record.provenance = Some(provenance);

    state
        .storage
        .commit_ingest(IngestCommitRequest {
            ingest_kind: "federation_write".to_owned(),
            source_key: format!("federation:{}", drawer_id.as_str()),
            source_file,
            content_hash: record.content_hash.clone(),
            drawers: vec![record],
            duplicate_strategy: DuplicateStrategy::Error,
        })
        .await?;

    let event = ChangeEvent {
        event_type: "drawer_added".to_owned(),
        occurred_at: now,
        entity_id: drawer_id.as_str().to_owned(),
        actor: Some(identity),
        details_json: Some(json!({"wing": wing.as_str(), "room": room.as_str()}).to_string()),
    };
    if let Some((_, operation_key)) = operation.as_ref() {
        state.storage.operational_store().append_event_if_absent_with_operation(&event, &operation_key.to_string())?;
    } else {
        state.storage.operational_store().append_event(&event)?;
    }

    let response = serde_json::to_value(AddDrawerResponse {
        similar,
        ..add_drawer_response(drawer_id.as_str(), wing.as_str(), room.as_str())
    })?;
    if let Some((_, operation_key)) = operation.as_ref() {
        receipts.complete_receipt(operation_key, &response)?;
    }
    Ok(Json(response))
}

// ─── Drawers: check duplicate ─────────────────────────────────────────────────

async fn route_drawers_check_duplicate<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<CheckDuplicateRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    if body.content.len() > MAX_DRAWER_CONTENT_BYTES {
        return Err(ServerError::InvalidParams(format!(
            "content must be at most {MAX_DRAWER_CONTENT_BYTES} bytes"
        )));
    }

    // Group C, not operation-only: there is no wing in the request (the
    // whole point is to search across all of them), so this is authorized
    // like the aggregate routes — require `read` (enforced by the per-route
    // gate before this handler runs), then filter matches to visible wings
    // rather than reject. Without this a scoped token could post arbitrary
    // content and learn, from the returned `matches` (which carry `wing` and
    // `room`) or even just the `is_duplicate` boolean, whether near-identical
    // content exists in a wing it cannot read — so `is_duplicate` below is
    // computed strictly AFTER filtering, not before.
    let visibility = auth.0.visible_wings(Operation::Read);

    let threshold = body.threshold.unwrap_or(DEFAULT_DUPLICATE_THRESHOLD);
    // No wing or source here, so only the content-based classifier rules apply.
    let matches = find_duplicates(&state, &body.content, threshold, None, None).await?;
    // Filter diary matches and matches outside the token's visible wings.
    let mut matches: Vec<Value> = matches
        .into_iter()
        .filter(|m| {
            let wing = m.get("wing").and_then(Value::as_str).unwrap_or("");
            let room = m.get("room").and_then(Value::as_str).unwrap_or("");
            !is_diary_wing_or_room(wing, room) && visibility.contains(wing)
        })
        .collect();
    annotate_duplicate_corrections(&state, &auth.0, &mut matches).await?;
    // A series update is not a duplicate.
    let is_duplicate = matches.iter().any(|m| duplicate_relation_blocks(m, false));
    Ok(Json(CheckDuplicateResponse { is_duplicate, matches: Value::Array(matches) }))
}

// ─── Drawers: get by id ───────────────────────────────────────────────────────

/// GET and DELETE for a static `/v1/drawers/<name>` route, answering for the drawer whose ID
/// is `<name>` exactly as `/v1/drawers/{id}` does, with the same operation layers.
fn shadowed_drawer_id_routes<P>() -> axum::routing::MethodRouter<Arc<ServerState<P>>>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    get(route_shadowed_drawer_get::<P>)
        .layer(middleware::from_fn(require_read))
        .merge(delete(route_shadowed_drawer_delete::<P>).layer(middleware::from_fn(require_delete)))
}

/// The drawer ID a static `/v1/drawers/<name>` route stands for: its last path segment.
fn shadowed_drawer_id(uri: &axum::http::Uri) -> String {
    uri.path().rsplit('/').next().unwrap_or_default().to_owned()
}

async fn route_shadowed_drawer_get<P>(
    state: State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    uri: axum::http::Uri,
) -> Result<axum::response::Response, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    route_drawers_get(state, auth, Path(shadowed_drawer_id(&uri))).await.map(IntoResponse::into_response)
}

async fn route_shadowed_drawer_delete<P>(
    state: State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    uri: axum::http::Uri,
    query: Query<DeleteDrawerQuery>,
) -> Result<axum::response::Response, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    route_drawers_delete(state, auth, Path(shadowed_drawer_id(&uri)), query)
        .await
        .map(IntoResponse::into_response)
}

async fn route_drawers_get<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let drawer_id = DrawerId::new(&id)?;
    let mut drawer = state
        .storage
        .drawer_store()
        .get_drawer(&drawer_id)
        .await?
        .ok_or_else(|| ServerError::NotFound(format!("drawer {id} not found")))?;

    if is_diary_wing_or_room(drawer.wing.as_str(), drawer.room.as_str()) {
        return Err(ServerError::NotFound(format!("drawer {id} not found")));
    }

    // Group B: the wing is only known after this lookup. A caller without
    // read access to it gets the same 404 as a genuinely missing drawer
    // (matching the diary masking immediately above), so the response is
    // never an existence oracle for wings the caller cannot see.
    if !auth.0.allows_wing(Operation::Read, drawer.wing.as_str()) {
        return Err(ServerError::NotFound(format!("drawer {id} not found")));
    }

    // Resolve locator-backed rows before building the response.
    let stale_flags = resolve_records(std::slice::from_mut(&mut drawer));
    let stale = stale_flags.first().copied().unwrap_or(false);

    let mut response = drawer_record_to_json_with_stale(&drawer, stale);
    // The correction members of `agentpalace_get_drawer` (issue #156), added only when the
    // drawer has a correction history, is a replacement, or heads a chain, so an uncorrected
    // drawer reads exactly as it did before. A correction lives in the wing it was filed in,
    // which is not always the drawer's current wing: a drawer can move (issue #88) once its
    // corrections are withdrawn, and its history keeps them. So each correction record is
    // shown only if this caller may read that record's own wing. A record filed in this
    // palace's own local path may also name a diary entry (targets share a wing, not a room),
    // and diary drawers are never served: a record naming one, or naming a drawer that no
    // longer exists (whose room cannot be checked), is hidden whole rather than shown with a
    // target list that would misstate it. With none left the drawer reads as one with no
    // history.
    let members = agentpalace_search::drawer_correction_members_visible(
        &drawer,
        state.storage.operational_store(),
        state.storage.drawer_store(),
        Some(|record: &agentpalace_storage::CorrectionRecord, named: &HashMap<DrawerId, DrawerRecord>| {
            auth.0.allows_wing(Operation::Read, record.wing.as_str())
                && agentpalace_search::correction_named_drawers(record).all(|id| {
                    named.get(id).is_some_and(|drawer| {
                        !is_diary_wing_or_room(drawer.wing.as_str(), drawer.room.as_str())
                    })
                })
        }),
    )
    .await?;
    let has_history = members.get("corrections").and_then(Value::as_array).is_some_and(|c| !c.is_empty())
        || members.get("introduced_by").is_some_and(|v| !v.is_null())
        || members.get("chain").is_some_and(|v| !v.is_null());
    if has_history && let Value::Object(object) = &mut response {
        object.extend(members);
    }
    Ok(Json(response))
}

// ─── Drawers: corrections ─────────────────────────────────────────────────────

/// Refusal wording of `POST /v1/drawers/corrections`. A target the token may not write (or a
/// diary drawer) is reported exactly like a target this palace does not hold.
const SERVER_REJECTION_WORDING: agentpalace_search::RejectionWording<'static> =
    agentpalace_search::RejectionWording {
        targets_missing: "these targets are not in this palace; nothing was stored",
        correction_not_found: "no correction with this ID is in this palace; nothing was stored",
    };

/// The IDs among `ids` that must not be named to `auth`: diary drawers, drawers in a wing it
/// may not read, and IDs that name no stored drawer (whose place cannot be checked).
async fn unservable_drawer_ids<P>(
    state: &ServerState<P>,
    auth: &AuthIdentity,
    ids: Vec<DrawerId>,
) -> Result<std::collections::HashSet<DrawerId>, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    if ids.is_empty() {
        // An empty ID filter means "no filter" to storage.
        return Ok(std::collections::HashSet::new());
    }
    let servable = state
        .storage
        .drawer_store()
        .list_drawers(&DrawerFilter { ids: ids.clone(), include_all_views: true, ..DrawerFilter::default() })
        .await?
        .into_iter()
        .filter(|drawer| {
            !is_diary_wing_or_room(drawer.wing.as_str(), drawer.room.as_str())
                && auth.allows_wing(Operation::Read, drawer.wing.as_str())
        })
        .map(|drawer| drawer.id)
        .collect::<std::collections::HashSet<_>>();
    Ok(ids.into_iter().filter(|id| !servable.contains(id)).collect())
}

/// Attach a `correction` member to every duplicate match on a drawer that has a head (issue
/// #156). The match stays a match. Callers filter matches to visible wings first; a marker's
/// `current_drawer_id` is left out when it names a drawer `auth` may not be served.
async fn annotate_duplicate_corrections<P>(
    state: &ServerState<P>,
    auth: &AuthIdentity,
    matches: &mut [Value],
) -> Result<(), ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let drawers = matches
        .iter()
        .filter_map(|entry| {
            let id = DrawerId::new(entry.get("id")?.as_str()?).ok()?;
            Some((id, entry.get("content_hash")?.as_str()?.to_owned()))
        })
        .collect::<Vec<_>>();
    let mut markers = agentpalace_search::correction_markers(
        &drawers,
        state.storage.operational_store(),
        state.storage.drawer_store(),
    )
    .await?;
    // As on search: a chain can pass through a diary replacement, which is never named.
    let pointers =
        markers.values().filter_map(|marker| marker.current_drawer_id.clone()).collect::<Vec<_>>();
    let unservable = unservable_drawer_ids(state, auth, pointers).await?;
    for marker in markers.values_mut() {
        if marker.current_drawer_id.as_ref().is_some_and(|id| unservable.contains(id)) {
            marker.current_drawer_id = None;
        }
    }
    for entry in matches.iter_mut() {
        let marker = entry
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| DrawerId::new(id).ok())
            .and_then(|id| markers.get(&id));
        if let Some(marker) = marker {
            entry["correction"] = marker.to_json();
        }
    }
    Ok(())
}

/// The actor of a correction filed through the server: the authenticated owner, the token
/// name as the authenticated credential, and the caller-asserted agent when it differs from
/// the token name (the rule `added_by` provenance follows).
fn server_correction_actor(auth: &AuthIdentity, claimed_agent: Option<&str>) -> CorrectionActor {
    CorrectionActor {
        owner: auth.owner_identity(),
        agent: claimed_agent
            .filter(|claimed| *claimed != auth.name())
            .and_then(|claimed| AgentAttribution::caller_asserted(claimed).ok()),
        credential: AgentName::new(auth.name()).ok(),
    }
}

fn correction_rejection_value(rejection: CorrectionRejection) -> Result<Value, ServerError> {
    agentpalace_search::correction_rejection_json(rejection, SERVER_REJECTION_WORDING)
        .map_err(ServerError::InvalidParams)
}

/// True when this token may correct a drawer in `wing`/`room`: it may write the wing, and
/// the drawer is not a diary drawer (diary content is never federated).
fn may_correct_in(auth: &AuthIdentity, wing: &str, room: &str) -> bool {
    !is_diary_wing_or_room(wing, room) && auth.allows_wing(Operation::Write, wing)
}

/// `POST /v1/drawers/corrections` (issue #156): file a correction of drawers in one wing, or
/// withdraw one. The same rules, refusals and response members as the local
/// `agentpalace_correct_drawer` tool; a refusal is `200` with `success: false` and a `reason`.
/// Authorization is "may write the targets' wing": a target in a wing the token cannot write
/// (or a diary drawer) is reported as missing, and a correction there as not found.
async fn route_drawers_corrections<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<DrawerCorrectionRequest>,
) -> Result<Json<Value>, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    if body
        .operation_id
        .as_deref()
        .is_some_and(|operation_id| operation_id.starts_with(DERIVED_OPERATION_ID_PREFIX))
    {
        return Err(ServerError::InvalidParams(format!(
            "operation_id must not start with `{DERIVED_OPERATION_ID_PREFIX}`; that prefix is reserved for derived IDs"
        )));
    }
    if body.record_id.as_deref().is_some_and(|id| !is_valid_correction_id(id)) {
        return Err(ServerError::InvalidParams(
            "record_id must be `corr_` followed by 32 lowercase hexadecimal digits".to_owned(),
        ));
    }
    let wing = body.wing.as_deref().map(WingId::new).transpose()?;
    if let Some(wing) = &wing {
        if wing.as_str() == SHARED_AGENT_DIARY_WING {
            return Err(ServerError::DiaryNotFederated);
        }
        if !auth.0.allows_wing(Operation::Write, wing.as_str()) {
            return Err(ServerError::Forbidden);
        }
    }
    let actor = server_correction_actor(&auth.0, body.added_by.as_deref());
    match body.action.as_deref().unwrap_or("correct") {
        "correct" => server_correct_drawers(&state, &auth.0, body, wing, actor).await.map(Json),
        "withdraw" => server_withdraw_correction(&state, &auth.0, body, wing, actor).await.map(Json),
        other => Err(ServerError::InvalidParams(format!(
            "action must be `correct` or `withdraw`, not `{other}`"
        ))),
    }
}

async fn server_correct_drawers<P>(
    state: &ServerState<P>,
    auth: &AuthIdentity,
    body: DrawerCorrectionRequest,
    wing: Option<WingId>,
    actor: CorrectionActor,
) -> Result<Value, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    if body.correction_id.is_some() {
        return Err(ServerError::InvalidParams(
            "`correction_id` applies to action `withdraw` only".to_owned(),
        ));
    }
    let kind_name = body
        .kind
        .as_deref()
        .ok_or_else(|| ServerError::InvalidParams("`kind` is required".to_owned()))?;
    let kind = CorrectionKind::parse(kind_name).ok_or_else(|| {
        ServerError::InvalidParams(format!(
            "kind must be one of superseded, corrected, retracted; got `{kind_name}`"
        ))
    })?;
    if body.targets.is_empty() || body.targets.len() > MAX_CORRECTION_TARGETS {
        return Err(ServerError::InvalidParams(format!(
            "a correction names 1 to {MAX_CORRECTION_TARGETS} targets, not {}",
            body.targets.len()
        )));
    }
    let targets = body.targets.iter().map(DrawerId::new).collect::<Result<Vec<_>, _>>()?;
    match (kind, &body.content) {
        (CorrectionKind::Retracted, Some(_)) => {
            return Err(ServerError::InvalidParams(
                "a retraction takes no `content`: it withdraws its targets with no replacement"
                    .to_owned(),
            ));
        }
        (CorrectionKind::Superseded | CorrectionKind::Corrected, None) => {
            return Err(ServerError::InvalidParams(format!(
                "kind `{}` requires `content`, the current account",
                kind.as_str()
            )));
        }
        (_, Some(content)) if content.trim().is_empty() => {
            return Err(ServerError::InvalidParams("`content` cannot be blank".to_owned()));
        }
        (_, Some(content)) if content.len() > MAX_DRAWER_CONTENT_BYTES => {
            return Err(ServerError::InvalidParams(format!(
                "content must be at most {MAX_DRAWER_CONTENT_BYTES} bytes"
            )));
        }
        _ => {}
    }
    if body.replacement_drawer_id.is_some() && body.content.is_none() {
        return Err(ServerError::InvalidParams(
            "`replacement_drawer_id` applies only to a correction with `content`".to_owned(),
        ));
    }
    if body.origin_palace_id.is_some() && body.content.is_none() {
        return Err(ServerError::InvalidParams(
            "`origin_palace_id` applies only to a correction with `content`".to_owned(),
        ));
    }
    // The replacement's first-filing palace (#212). Not part of the operation's identity, so
    // a retry that gained it replays the stored correction unchanged.
    let replica_palace = replica_origin(state.storage.palace_id(), body.origin_palace_id.as_deref())?;
    let replica_filed_at = replica_filed_at(
        body.origin_palace_id.as_deref(),
        replica_palace.as_deref(),
        body.origin_filed_at.as_deref(),
    )?;
    let valid_to = body.valid_to.as_deref().map(parse_date).transpose()?;
    let expected_heads = body
        .expected_heads
        .iter()
        .map(|(target, head)| Ok((DrawerId::new(target)?, head.clone())))
        .collect::<Result<BTreeMap<_, _>, ServerError>>()?;

    // Load the targets, then hide every one this token may not correct: it is reported as
    // missing, exactly as an absent drawer is, so the answer says nothing about other wings.
    let found = state
        .storage
        .drawer_store()
        .list_drawers(&DrawerFilter {
            ids: targets.clone(),
            include_all_views: true,
            ..DrawerFilter::default()
        })
        .await?;
    let by_id = found
        .iter()
        .filter(|drawer| may_correct_in(auth, drawer.wing.as_str(), drawer.room.as_str()))
        .map(|drawer| (drawer.id.clone(), drawer))
        .collect::<HashMap<_, _>>();
    let missing = targets.iter().filter(|id| !by_id.contains_key(*id)).cloned().collect::<Vec<_>>();
    let (target_wing, room) = match targets.first().and_then(|id| by_id.get(id)) {
        Some(first) if missing.is_empty() => (first.wing.clone(), first.room.clone()),
        _ => {
            // As the local tool does: a retry under an explicit operation_id that already filed
            // a correction (a target was deleted since) takes the wing and room from that
            // record, so begin_correction replays it or reports the key reused. The record is
            // this actor's own, and only a wing the token may still write is used.
            let earlier = match &body.operation_id {
                Some(operation_id) => state
                    .storage
                    .correction_by_operation(&actor, operation_id)?
                    .filter(|record| may_correct_in(auth, record.wing.as_str(), record.room.as_str())),
                None => None,
            };
            match earlier {
                Some(record) => (record.wing, record.room),
                None => {
                    return correction_rejection_value(CorrectionRejection::TargetsMissing {
                        target_ids: missing,
                    });
                }
            }
        }
    };
    let wing = wing.unwrap_or(target_wing);

    let now = OffsetDateTime::now_utc();
    let replacement = match &body.content {
        Some(content) => Some(ProposedReplacement {
            drawer_id: match &body.replacement_drawer_id {
                Some(id) => DrawerId::new(id)?,
                None => generated_drawer_id("drawer", wing.as_str(), room.as_str(), content, now)?,
            },
            room: room.clone(),
            content_hash: hash_text(content),
        }),
        None => None,
    };
    if let Some(proposed) = &replacement {
        check_replica_record_id(replica_palace.as_deref(), proposed.drawer_id.as_str())?;
    }
    let mut request = NewCorrection {
        kind,
        wing: wing.clone(),
        targets,
        expected_heads,
        replacement,
        reason: body.reason.clone(),
        valid_to,
        actor: actor.clone(),
        operation_id: String::new(),
        correction_id: body.record_id.clone(),
    };
    request.operation_id = match &body.operation_id {
        Some(operation_id) => operation_id.clone(),
        None => derived_correction_operation_id(&request)?,
    };

    let earlier = state.storage.correction_by_operation(&actor, &request.operation_id)?;
    // A replicated retry names the replacement ID both palaces share. If this operation
    // already pinned a different one, the retry is not the same request.
    if let (Some(earlier), Some(supplied)) = (&earlier, &body.replacement_drawer_id)
        && earlier.replacement_id.as_ref().is_some_and(|pinned| pinned.as_str() != supplied)
    {
        return correction_rejection_value(CorrectionRejection::OperationReused {
            idempotency_scope: correction_idempotency_scope(&actor),
            operation_id: request.operation_id.clone(),
        });
    }

    // Refuse an exact copy of any drawer this token can read, except this operation's own
    // replacement left by an earlier, uncommitted attempt. A committed retry replays.
    if let Some(content) = &body.content
        && earlier.as_ref().is_none_or(|record| record.state == CorrectionState::Pending)
    {
        let own = earlier.as_ref().and_then(|record| record.replacement_id.clone());
        let visibility = auth.visible_wings(Operation::Read);
        let mut exact = find_duplicates(state, content, DEFAULT_DUPLICATE_THRESHOLD, Some(wing.as_str()), None)
            .await?
            .into_iter()
            .filter(|entry| entry["relation"] == "exact")
            .filter(|entry| own.as_ref().is_none_or(|own| entry["id"].as_str() != Some(own.as_str())))
            .filter(|entry| {
                let dup_wing = entry["wing"].as_str().unwrap_or("");
                let dup_room = entry["room"].as_str().unwrap_or("");
                !is_diary_wing_or_room(dup_wing, dup_room) && visibility.contains(dup_wing)
            })
            .collect::<Vec<_>>();
        if !exact.is_empty() {
            annotate_duplicate_corrections(state, auth, &mut exact).await?;
            return Ok(json!({
                "success": false,
                "reason": "duplicate",
                "message": "the replacement content is an exact copy of an existing drawer; nothing was stored",
                "matches": exact,
            }));
        }
    }

    let record = match state.storage.begin_correction(&request).await? {
        // With a hidden or absent target only an earlier record of this operation can answer;
        // any refusal that would describe the targets is reported as the targets missing.
        BeginCorrection::Rejected(
            CorrectionRejection::TargetsMissing { .. }
            | CorrectionRejection::TargetInAnotherWing { .. }
            | CorrectionRejection::TargetNotCorrectable { .. },
        ) if !missing.is_empty() => {
            return correction_rejection_value(CorrectionRejection::TargetsMissing {
                target_ids: missing,
            });
        }
        BeginCorrection::Rejected(rejection) => return correction_rejection_value(rejection),
        BeginCorrection::Replay(record) => {
            // The earlier record is this actor's own, but it lives in the wing it was filed
            // in, which its targets may since have left (issue #88). It is only described to
            // a token that may still write that wing, the access filing it needed.
            if !auth.allows_wing(Operation::Write, record.wing.as_str()) {
                return correction_rejection_value(CorrectionRejection::OperationReused {
                    idempotency_scope: correction_idempotency_scope(&actor),
                    operation_id: request.operation_id.clone(),
                });
            }
            return Ok(agentpalace_search::correction_response_json(&record, true));
        }
        BeginCorrection::Fresh(record) | BeginCorrection::Resume(record) => record,
    };
    let replacement = match (&record.replacement_id, body.content) {
        (Some(drawer_id), Some(content)) => {
            // Filed exactly as `POST /v1/drawers` files a drawer, under the pinned ID.
            let effective_added_by = match body.added_by.as_deref() {
                Some(claimed) if claimed != auth.name() => format!("{}:{claimed}", auth.name()),
                _ => auth.name().to_owned(),
            };
            let mut drawer = build_drawer_record(
                state,
                drawer_id.clone(),
                record.wing.clone(),
                record.room.clone(),
                String::new(),
                effective_added_by,
                "federation_write".to_owned(),
                content,
                now,
            )
            .await?;
            let mut provenance =
                drawer_provenance(state.storage.palace_id(), auth, body.added_by.as_deref(), None, &[])?;
            if let Some(origin) = &replica_palace {
                record_replica_origin(&mut provenance, origin, drawer_id, replica_filed_at)?;
            }
            drawer.provenance = Some(provenance);
            Some(IngestCommitRequest {
                ingest_kind: "federation_write".to_owned(),
                source_key: format!("federation:{}", drawer_id.as_str()),
                source_file: String::new(),
                content_hash: drawer.content_hash.clone(),
                drawers: vec![drawer],
                duplicate_strategy: DuplicateStrategy::Error,
            })
        }
        _ => None,
    };
    match state.storage.complete_correction(&record.correction_id, replacement).await? {
        CompleteCorrection::Committed(record) => {
            Ok(agentpalace_search::correction_response_json(&record, false))
        }
        CompleteCorrection::Rejected(rejection) => correction_rejection_value(rejection),
    }
}

async fn server_withdraw_correction<P>(
    state: &ServerState<P>,
    auth: &AuthIdentity,
    body: DrawerCorrectionRequest,
    wing: Option<WingId>,
    actor: CorrectionActor,
) -> Result<Value, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let misplaced = [
        ("targets", !body.targets.is_empty()),
        ("kind", body.kind.is_some()),
        ("content", body.content.is_some()),
        ("valid_to", body.valid_to.is_some()),
        ("expected_heads", !body.expected_heads.is_empty()),
        ("replacement_drawer_id", body.replacement_drawer_id.is_some()),
        ("origin_palace_id", body.origin_palace_id.is_some()),
        ("origin_filed_at", body.origin_filed_at.is_some()),
    ];
    if let Some((field, _)) = misplaced.iter().find(|(_, present)| *present) {
        return Err(ServerError::InvalidParams(format!(
            "`{field}` does not apply to action `withdraw`"
        )));
    }
    let correction_id = body
        .correction_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| ServerError::InvalidParams("`correction_id` is required".to_owned()))?;
    // A correction in a wing this token may not write is reported as not found.
    let withdrawn = state
        .storage
        .operational_store()
        .get_correction(&correction_id)?
        .filter(|record| may_correct_in(auth, record.wing.as_str(), record.room.as_str()));
    let Some(withdrawn) = withdrawn else {
        return correction_rejection_value(CorrectionRejection::CorrectionNotFound { correction_id });
    };
    let mut request = NewWithdrawal {
        correction_id,
        wing: wing.unwrap_or_else(|| withdrawn.wing.clone()),
        reason: body.reason,
        actor,
        operation_id: String::new(),
        withdrawal_id: body.record_id,
    };
    request.operation_id = match body.operation_id {
        Some(operation_id) => operation_id,
        None => derived_withdrawal_operation_id(&request)?,
    };
    match state.storage.withdraw_correction(&request).await? {
        WithdrawCorrection::Committed(record) => {
            Ok(agentpalace_search::withdrawal_response_json(&record, false))
        }
        WithdrawCorrection::Replay(record) => {
            // As for a replayed correction: described only to a token that may write its wing.
            if !auth.allows_wing(Operation::Write, record.wing.as_str()) {
                return correction_rejection_value(CorrectionRejection::OperationReused {
                    idempotency_scope: correction_idempotency_scope(&request.actor),
                    operation_id: request.operation_id.clone(),
                });
            }
            Ok(agentpalace_search::withdrawal_response_json(&record, true))
        }
        WithdrawCorrection::Rejected(rejection) => correction_rejection_value(rejection),
    }
}

// ─── Drawers: moves ───────────────────────────────────────────────────────────

/// `POST /v1/drawers/moves` (issue #88): move one drawer to another wing and/or room, keeping
/// its ID, with the storage rules and result object of the local `agentpalace_move_drawer`
/// tool. A refusal is `200` with `success: false` and a `reason`; invalid input is `400`.
///
/// Authorization is "may write both wings". The destination is named by the caller, so a
/// destination this token cannot write is `403` (as on `POST /v1/drawers`), and a diary
/// destination is `422 diary_not_federated`, both checked before the drawer is read. A drawer
/// in a wing this token cannot write, and a diary drawer, are reported as `not_found`, exactly
/// like a drawer this palace does not hold, so the answer says nothing about other wings.
///
/// The wing check and the move are one decision: the move carries the authorized wing as
/// `expected_wing`, so a drawer moved into another wing between the read and the write is
/// left there and answered `not_found`.
///
/// With an `operation_id`, a durable receipt (`drawer_move`, in the existing receipt store)
/// makes a retry safe: once that operation has moved the drawer (or found it already in place),
/// the same request replays the original answer and changes nothing, even if the drawer was
/// moved elsewhere since; the same operation ID with a different request is `409`, as on the
/// add route. A refusal completes no receipt, so a retry is evaluated again (the outbox retries
/// `not_found` while the drawer's add is on its way). Without an `operation_id` nothing is
/// recorded.
async fn route_drawers_moves<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<DrawerMoveRequest>,
) -> Result<Json<Value>, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let drawer_id = DrawerId::new(&body.drawer_id)?;
    let wing = WingId::new(&body.wing)?;
    let room = body.room.as_deref().map(RoomId::new).transpose()?;
    let operation = validated_operation(body.operation_id.clone(), &auth.0)?;

    // The destination first: it is the caller's own input, so refusing it reveals nothing.
    if is_diary_wing_or_room(wing.as_str(), room.as_ref().map_or("", RoomId::as_str)) {
        return Err(ServerError::DiaryNotFederated);
    }
    if !auth.0.allows_wing(Operation::Write, wing.as_str()) {
        return Err(ServerError::Forbidden);
    }

    let not_found = || {
        json!({
            "success": false,
            "reason": "not_found",
            "drawer_id": drawer_id.as_str(),
            "message": "no such drawer in this palace; nothing was stored",
        })
    };
    let actor = server_correction_actor(&auth.0, body.moved_by.as_deref());
    // The change events' `actor`: the asserted agent when one is given, else the token.
    let moved_by = actor
        .agent
        .as_ref()
        .map_or_else(|| auth.0.name().to_owned(), |agent| agent.agent_name.as_str().to_owned());

    // Idempotency gate. Without an `operation_id` the behaviour below is unchanged.
    let receipts = state.storage.receipt_store();
    if let Some((op, operation_key)) = operation.as_ref() {
        let request_hash = mutation_request_hash(&[
            ("drawer_id", json!(drawer_id.as_str())),
            ("wing", json!(wing.as_str())),
            ("room", json!(room.as_ref().map(RoomId::as_str))),
            // The recorded actor, as the add route hashes its effective author, so two
            // identities cannot share one receipt.
            ("effective_moved_by", json!(&moved_by)),
        ]);
        let outcome = receipts.begin_receipt(&NewReceipt {
            operation_key: operation_key.clone(),
            operation_kind: RECEIPT_KIND_DRAWER_MOVE.to_owned(),
            request_hash,
            target_id: drawer_id.as_str().to_owned(),
            provenance: Some(receipt_provenance(&auth.0, operation_key)?),
        })?;
        match outcome {
            ReceiptOutcome::Conflict { .. } => {
                return Err(ServerError::IdempotencyConflict(format!(
                    "operation `{op}` was already used by a different move request"
                )));
            }
            ReceiptOutcome::Replay(receipt) => {
                // The stored answer is not an authorization proof: it names the wing the drawer
                // came from, so it is replayed only to a token that may still write that wing
                // (the destination was checked above and is part of the request hash).
                let response = receipt.response.unwrap_or_else(|| json!({"success": true}));
                let from_wing = response["from_wing"].as_str().unwrap_or_default();
                let from_room = response["from_room"].as_str().unwrap_or_default();
                if !may_correct_in(&auth.0, from_wing, from_room) {
                    return Ok(Json(not_found()));
                }
                return Ok(Json(response));
            }
            // A pending receipt is a refused attempt, or one that crashed: evaluate it again.
            ReceiptOutcome::Recover(_) | ReceiptOutcome::Fresh(_) => {}
        }
    }

    let Some(current) = state.storage.drawer_store().get_drawer(&drawer_id).await? else {
        return Ok(Json(not_found()));
    };
    if !may_correct_in(&auth.0, current.wing.as_str(), current.room.as_str()) {
        return Ok(Json(not_found()));
    }

    let request = DrawerMove {
        drawer_id: drawer_id.clone(),
        wing,
        room,
        moved_by,
        by: Some(agentpalace_search::correction_actor_json(&actor)),
        // The wing authorized above. If another request moved the drawer since, storage moves
        // nothing and answers NotFound, so this token never moves a drawer out of, or learns
        // the room of, a wing it cannot write.
        expected_wing: Some(current.wing.clone()),
        // Not the room: authorization is per wing, and on the hub its own move lock orders
        // concurrent room changes, so a later move simply moves the drawer again.
        expected_room: None,
    };
    let outcome = state.storage.move_drawer(&request).await?;
    let committed = matches!(outcome, MoveDrawerOutcome::Moved { .. } | MoveDrawerOutcome::Unchanged { .. });
    let response = match outcome {
        MoveDrawerOutcome::Moved { from_wing, from_room, wing, room, event_error } => {
            let mut result = json!({
                "success": true,
                "moved": true,
                "drawer_id": drawer_id.as_str(),
                "wing": wing.as_str(),
                "room": room.as_str(),
                "from_wing": from_wing.as_str(),
                "from_room": from_room.as_str(),
            });
            if let Some(error) = event_error {
                warn!(%drawer_id, %error, "drawer moved but its change events were not recorded");
                result["warning"] = json!(format!(
                    "the drawer moved, but its drawer_moved change events could not be recorded: {error}"
                ));
            }
            result
        }
        MoveDrawerOutcome::Unchanged { wing, room } => json!({
            "success": true,
            "moved": false,
            "drawer_id": drawer_id.as_str(),
            "wing": wing.as_str(),
            "room": room.as_str(),
            "from_wing": wing.as_str(),
            "from_room": room.as_str(),
        }),
        // A diary entry is never served: it reads as absent, like a hidden wing.
        MoveDrawerOutcome::Rejected(
            MoveRejection::NotFound
            | MoveRejection::NotMovable { reason: NotMovableReason::Diary, .. },
        ) => not_found(),
        MoveDrawerOutcome::Rejected(MoveRejection::NotMovable { reason, ingest_mode }) => json!({
            "success": false,
            "reason": "target_not_movable",
            "drawer_id": drawer_id.as_str(),
            "kind": reason.as_str(),
            "ingest_mode": ingest_mode,
            "message": "mined or source-backed drawers cannot be moved: the next mining run would \
                        recreate them in their old place; nothing was stored",
        }),
        MoveDrawerOutcome::Rejected(MoveRejection::InCorrection { correction_id }) => {
            let mut refusal = json!({
                "success": false,
                "reason": "drawer_in_correction",
                "drawer_id": drawer_id.as_str(),
                "message": "the drawer is a target or the replacement of a pending or live \
                            correction, whose record names its wing and room; withdraw the \
                            correction first. Nothing was stored",
            });
            // The correction is named only when `GET /v1/drawers/{id}` would show it to this
            // token: a committed record in a wing the token may write (the access withdrawing
            // it needs) whose every named drawer may be served (none a diary entry, in a wing
            // the token cannot read, or gone). A record filed through this palace's own local
            // path can name a diary entry. A pending record is not readable, so it is not
            // named either; the refusal still says the drawer is held.
            let record = state.storage.operational_store().get_correction(&correction_id)?;
            let visible = match record {
                Some(record) if may_correct_in(&auth.0, record.wing.as_str(), record.room.as_str()) => {
                    let named =
                        agentpalace_search::correction_named_drawers(&record).cloned().collect();
                    unservable_drawer_ids(&state, &auth.0, named).await?.is_empty()
                }
                _ => false,
            };
            if visible {
                refusal["correction_id"] = json!(correction_id);
            }
            refusal
        }
        MoveDrawerOutcome::Rejected(MoveRejection::DiaryDestination) => {
            return Err(ServerError::DiaryNotFederated);
        }
    };
    if committed && let Some((_, operation_key)) = operation.as_ref() {
        receipts.complete_receipt(operation_key, &response)?;
    }
    Ok(Json(response))
}

// ─── Drawers: delete ──────────────────────────────────────────────────────────

async fn route_drawers_delete<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Query(params): Query<DeleteDrawerQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let drawer_id = DrawerId::new(&id)?;

    let operation = validated_operation(params.operation_id.clone(), &auth.0)?;
    let receipts = state.storage.receipt_store();

    // Durable wing/room captured on a pending receipt by a prior attempt (see
    // `set_receipt_details` below). Survives the crash window where the delete committed but the
    // `drawer_deleted` change event never landed, so an absent target can still be recovered
    // with scoped metadata.
    let mut recovered_details: Option<Value> = None;

    // Idempotency gate. Without an `operation_id` the behaviour below is exactly the legacy one.
    if let Some((op, operation_key)) = operation.as_ref() {
        let request_hash = mutation_request_hash(&[("drawer_id", json!(id))]);
        let outcome = receipts.begin_receipt(&NewReceipt {
            operation_key: (*operation_key).clone(),
            operation_kind: RECEIPT_KIND_DRAWER_DELETE.to_owned(),
            request_hash,
            target_id: id.clone(),
            provenance: Some(receipt_provenance(
                &auth.0,
                operation_key,
            )?),
        })?;
        match outcome {
            ReceiptOutcome::Conflict { .. } => {
                return Err(ServerError::IdempotencyConflict(format!(
                    "operation `{op}` was already used by a different delete request"
                )));
            }
            ReceiptOutcome::Replay(receipt) => {
                // Identical request already completed: replay the durable response, performing no
                // side effects. The response itself is not an authorization proof: enforce the
                // wing captured before the original delete so a scoped token cannot replay a
                // completed delete from another wing.
                authorize_delete_receipt_scope(&auth.0, receipt.details.as_ref())?;
                let response = receipt.response.unwrap_or_else(|| json!({"success": true}));
                return Ok(Json(response));
            }
            ReceiptOutcome::Recover(receipt) => {
                // A receipt with durable scope must be authorized before any recovery work. A
                // metadata-less pending receipt is allowed through to the normal drawer lookup
                // (it may be a fresh absent delete that later finds a drawer), but cannot recover
                // an absent target into success below.
                if receipt.details.is_some() {
                    authorize_delete_receipt_scope(&auth.0, receipt.details.as_ref())?;
                }
                recovered_details = receipt.details;
            }
            ReceiptOutcome::Fresh(_) => {}
        }
    }

    // Check the drawer exists and is not a diary drawer.
    let drawer = state.storage.drawer_store().get_drawer(&drawer_id).await?;

    let Some(drawer) = drawer else {
        // Target absent. Success is reserved for receipts that durably prove a prior attempt of
        // this operation found the drawer: `set_receipt_details` commits wing/room *before* the
        // delete runs, so pending metadata is evidence the delete was genuinely in flight — the
        // finding-6 crash window (delete committed, `drawer_deleted` event lost). Everything else
        // — a fresh operation, or a recovery whose receipt carries no metadata — means no attempt
        // of this operation ever observed the drawer, so this stays a 404: it leaks no scoped
        // existence and lets a federated fallback continue past a remote that lacks the drawer
        // instead of stopping at the first false success. Legacy requests (no `operation_id`)
        // keep the 404.
        // The receipt snapshot taken by `begin_receipt` can race the winner's
        // durable metadata write. Refresh it once the row is absent so the
        // losing request still converges instead of returning a transient 404.
        if recovered_details.is_none() {
            if let Some((_, operation_key)) = operation.as_ref() {
                recovered_details = receipts.get_receipt(operation_key)?.and_then(|receipt| receipt.details);
            }
        }
        if let (Some((_, operation_key)), Some(details)) = (operation.as_ref(), recovered_details.as_ref()) {
            authorize_delete_receipt_scope(&auth.0, Some(details))?;
            // Recover the finding-6 crash window: the delete committed but the `drawer_deleted`
            // change event was never appended. Restore exactly one event, with the wing/room
            // captured on the receipt *before* the delete ran, so scoped change reads can see
            // the deletion.
            restore_deleted_event(&state, &id, &operation_key.to_string(), auth.0.0.as_str(), Some(details))?;
            let response = json!({"success": true});
            receipts.complete_receipt(operation_key, &response)?;
            return Ok(Json(response));
        }
        // Fresh (or metadata-less) not-found: the receipt begun above is deliberately left
        // pending **without** details. A retry against a still-absent target classifies as
        // `Recover` with no metadata and returns this same 404, so a retry can never fabricate
        // the success response; the pending receipt also pins the operation id against a
        // different request hash. Should the drawer exist again by the time of a retry, the
        // retry proceeds through the normal delete flow and succeeds genuinely.
        return Err(ServerError::NotFound(format!("drawer {id} not found")));
    };

    if is_diary_wing_or_room(drawer.wing.as_str(), drawer.room.as_str()) {
        return Err(ServerError::NotFound(format!("drawer {id} not found")));
    }

    // Group B: the wing is only known after the lookup above. Masked as 404,
    // not 403 — see the identical rule and rationale in `route_drawers_get`.
    if !auth.0.allows_wing(Operation::Delete, drawer.wing.as_str()) {
        return Err(ServerError::NotFound(format!("drawer {id} not found")));
    }
    let identity = auth.0.0.clone();

    // A pending keyed delete may be recovering after the target id was re-used. The
    // receipt's incarnation marker distinguishes the original row from its replacement;
    // in that case restore the original event and leave the replacement untouched.
    if let Some(details) = recovered_details.as_ref() {
        if !drawer_matches_delete_incarnation(&drawer, details)? {
            let Some((_, operation_key)) = operation.as_ref() else {
                return Err(ServerError::NotFound(format!("drawer {id} not found")));
            };
            restore_deleted_event(&state, &id, &operation_key.to_string(), identity.as_str(), Some(details))?;
            let response = json!({"success": true});
            receipts.complete_receipt(operation_key, &response)?;
            return Ok(Json(response));
        }
    }

    // Durably record the drawer's wing/room on the receipt *before* the delete runs. If the
    // process crashes after the delete commits but before the `drawer_deleted` event is
    // appended, a retry can no longer read the scope from the drawer (it is gone) — only this
    // record survives. `set_receipt_details` commits in its own transaction, so it is durable
    // the moment it returns.
    let delete_details = json!({
        "wing": drawer.wing.as_str(),
        "room": drawer.room.as_str(),
        "incarnation": {
            "filed_at": format_rfc3339(drawer.filed_at)?,
            "content_hash": drawer.content_hash.clone(),
        },
    });
    if let Some((_, operation_key)) = operation.as_ref() {
        // Fresh attempts capture the row before deleting it. Recoveries retain the
        // original details so a replacement row can never overwrite the marker.
        if recovered_details.is_none() {
            receipts.set_receipt_details(operation_key, &delete_details)?;
            recovered_details = Some(delete_details.clone());
        }
    }

    let deleted =
        state.storage.drawer_store().delete_drawers(std::slice::from_ref(&drawer_id)).await?;
    let response = json!({"success": true});

    // A keyed delete that raced a concurrent delete (`deleted == 0` after the drawer was
    // witnessed at lookup, its scope already recorded above) is converged success: the operation
    // durably observed the drawer, and the pending receipt's metadata keeps a later crash
    // recovery on the same path. Legacy requests (no `operation_id`) keep the exact historical
    // edge behaviour: a zero-row delete is a 404.
    if deleted == 0 && operation.is_none() {
        return Err(ServerError::NotFound(format!("drawer {id} not found")));
    }
    if deleted > 0 {
        let event = ChangeEvent {
            event_type: "drawer_deleted".to_owned(),
            occurred_at: OffsetDateTime::now_utc(),
            entity_id: id,
            actor: Some(identity),
            // wing/room recorded so `/v1/changes` (Group C) can filter deletion
            // events by scope the same way it already filters `drawer_added`.
            details_json: Some(recovered_details.as_ref().unwrap_or(&delete_details).to_string()),
        };
        if let Some((_, operation_key)) = operation.as_ref() {
            state.storage.operational_store().append_event_if_absent_with_operation(&event, &operation_key.to_string())?;
        } else {
            state.storage.operational_store().append_event(&event)?;
        }
    } else if let Some((_, operation_key)) = operation.as_ref() {
        // Another identical delete may have won between lookup and delete. The
        // losing request still owns the same operation and must restore the event
        // before completing its receipt, otherwise a failed winner/event append can
        // leave the operation permanently without an audit record.
        restore_deleted_event(
            &state,
            &id,
            &operation_key.to_string(),
            identity.as_str(),
            recovered_details.as_ref().or(Some(&delete_details)),
        )?;
    }
    if let Some((_, operation_key)) = operation.as_ref() {
        receipts.complete_receipt(operation_key, &response)?;
    }
    Ok(Json(response))
}

/// Restore exactly one `drawer_deleted` change event for a drawer whose delete committed but
/// whose change-event append never landed — the crash window recovered by `route_drawers_delete`.
///
/// Idempotent and concurrency-safe: the check-then-insert is atomic
/// ([`ChangeLogStore::append_event_if_absent`] runs inside a single immediate SQLite
/// transaction), so a retry that crashes between the restore and `complete_receipt` cannot
/// double-append, and two concurrent retries of the same pending operation cannot both observe
/// absence and append duplicate events — exactly one wins. It uses only the wing/room durably
/// captured on the pending receipt *before* the delete ran — never data re-read from the drawer
/// (it is already gone). The caller invokes this only for a recovery whose receipt carries that
/// durable delete metadata: a fresh operation on an absent drawer is a 404 before any recovery
/// runs.
fn restore_deleted_event<P>(
    state: &Arc<ServerState<P>>,
    entity_id: &str,
    operation_id: &str,
    actor: &str,
    details: Option<&Value>,
) -> Result<(), ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let operational = state.storage.operational_store();
    let Some(details) = details else {
        return Ok(());
    };
    operational.append_event_if_absent_with_operation(
        &ChangeEvent {
            event_type: "drawer_deleted".to_owned(),
            occurred_at: OffsetDateTime::now_utc(),
            entity_id: entity_id.to_owned(),
            actor: Some(actor.to_owned()),
            details_json: Some(details.to_string()),
        },
        operation_id,
    )?;
    Ok(())
}

/// Authorize a delete replay/recovery from the wing and room captured on its receipt before the
/// drawer was removed. Missing or malformed scope fails closed as not-found: the receipt must not
/// become an existence oracle for a wing the caller cannot delete.
fn authorize_delete_receipt_scope(
    auth: &AuthIdentity,
    details: Option<&Value>,
) -> Result<(), ServerError> {
    let not_found = || ServerError::NotFound("drawer not found".to_owned());
    let Some(details) = details else { return Err(not_found()) };
    let wing = details.get("wing").and_then(Value::as_str).ok_or_else(not_found)?;
    let room = details.get("room").and_then(Value::as_str).ok_or_else(not_found)?;
    if is_diary_wing_or_room(wing, room) || !auth.allows_wing(Operation::Delete, wing) {
        return Err(not_found());
    }
    Ok(())
}

/// Build the immutable provenance captured with a mutation receipt.
///
/// The owner and operation scope come only from authentication and the validated
/// server-derived key. Legacy static-token requests remain explicitly unknown,
/// while authenticated requests retain the stable owner identity across retries
/// and credential rotation.
fn receipt_provenance(
    auth: &AuthIdentity,
    operation_key: &OwnerScopedKey,
) -> Result<ProvenanceEnvelope, ServerError> {
    Ok(ProvenanceEnvelope::new(
        auth.owner_identity(),
        RecordingTime::now_utc()?,
        StorageOrigin::local_default(),
    )
    .with_operation_key(operation_key.clone())?)
}

/// Build the durable domain attribution for a newly created remote record.
/// Caller-asserted agent/source fields remain separate and are intentionally not
/// inferred from the authenticated owner.
fn domain_provenance(
    palace_id: &str,
    auth: &AuthIdentity,
) -> Result<PersistedProvenance, ServerError> {
    // The credential is the token name the transport authenticated. It is kept
    // apart from any caller-asserted agent (see `drawer_provenance`) and is never
    // folded into the authenticated owner. The content origin is this palace's ID.
    let owner = auth.owner_identity();
    let now = RecordingTime::now_utc()?;
    let mut creator =
        ProvenanceHistoryEntry::new(ProvenanceAction::Created, owner.clone(), now.clone());
    if let Ok(credential) = AgentName::new(auth.0.as_str()) {
        creator = creator.with_credential(credential);
    }
    let origin = StorageOrigin::local(palace_id)
        .map_err(|error| ServerError::InvalidParams(format!("invalid palace id: {error}")))?;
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
    .map_err(|error| ServerError::InvalidParams(format!("invalid provenance: {error}")))
}

/// Whether a stored drawer carries exactly the requested source attribution
/// (a row without stored provenance carries none).
fn stored_source_matches(record: &DrawerRecord, author: Option<&str>, refs: &[String]) -> bool {
    let (stored_author, stored_refs): (Option<String>, Vec<String>) = match &record.provenance {
        Some(provenance) => (
            provenance.source_author.as_ref().map(ToString::to_string),
            provenance.source_refs.iter().map(ToString::to_string).collect(),
        ),
        None => (None, Vec::new()),
    };
    stored_author.as_deref() == author && stored_refs.as_slice() == refs
}

/// Validate caller-supplied source attribution with the shared provenance bounds.
fn validate_source_fields(author: Option<&str>, refs: &[String]) -> Result<(), ServerError> {
    let invalid = |field: &str, error: ProvenanceError| {
        ServerError::InvalidParams(format!("{field}: {error}"))
    };
    if let Some(author) = author {
        SourceAuthor::new(author).map_err(|error| invalid("source_author", error))?;
    }
    if refs.len() > agentpalace_core::provenance::MAX_SOURCE_REFS {
        return Err(ServerError::InvalidParams(format!(
            "source_refs: at most {} references are allowed, got {}",
            agentpalace_core::provenance::MAX_SOURCE_REFS,
            refs.len()
        )));
    }
    for reference in refs {
        SourceReference::new(reference.as_str()).map_err(|error| invalid("source_refs", error))?;
    }
    Ok(())
}

/// Durable attribution for a drawer filed through `POST /drawers`.
///
/// Adds, on top of [`domain_provenance`], the caller-asserted agent (only when the
/// claimed name differs from the token name, matching the legacy `added_by` rule)
/// and the caller's source attribution, validated with the shared provenance bounds.
fn drawer_provenance(
    palace_id: &str,
    auth: &AuthIdentity,
    claimed_agent: Option<&str>,
    source_author: Option<&str>,
    source_refs: &[String],
) -> Result<PersistedProvenance, ServerError> {
    let invalid =
        |error: ProvenanceError| ServerError::InvalidParams(format!("invalid provenance: {error}"));
    let mut provenance = domain_provenance(palace_id, auth)?;
    // `added_by` has never been length-bounded; a claim that does not fit an
    // `AgentName` is left out of the structured field (readers then fall back to
    // the verbatim `added_by` column) rather than rejecting a previously valid write.
    if let Some(claimed) = claimed_agent.filter(|claimed| *claimed != auth.0.as_str()) {
        if let Ok(agent) = AgentAttribution::caller_asserted(claimed) {
            provenance.creator = provenance.creator.clone().with_agent(agent);
        }
    }
    provenance.source_author = source_author.map(SourceAuthor::new).transpose().map_err(invalid)?;
    provenance.source_refs = source_refs
        .iter()
        .map(|reference| SourceReference::new(reference.as_str()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    provenance.validate().map_err(invalid)?;
    Ok(provenance)
}

/// Validate a replica's `origin_palace_id` (issue #212) and decide whether to record it.
///
/// The value must pass the palace ID rule this server applies to its own ID when it stores
/// a content origin ([`StorageOrigin::local`]: non-empty, bounded, printable ASCII). It may
/// not be the pre-0.3 `"local"` sentinel or start with `remote:`, because a reader would
/// take either for something other than a palace ID. Returns `None` when the member is
/// absent or names this palace itself, in which case the drawer is stored as today.
fn replica_origin(own_palace_id: &str, origin: Option<&str>) -> Result<Option<String>, ServerError> {
    let Some(origin) = origin else {
        return Ok(None);
    };
    let invalid = |reason: String| ServerError::InvalidParams(format!("origin_palace_id: {reason}"));
    if origin.starts_with(agentpalace_core::record_provenance::REMOTE_ORIGIN_PREFIX) {
        return Err(invalid(format!(
            "must be a palace ID, not a `{}` label",
            agentpalace_core::record_provenance::REMOTE_ORIGIN_PREFIX
        )));
    }
    if origin == agentpalace_core::record_provenance::LEGACY_LOCAL_ORIGIN_ID {
        return Err(invalid("`local` is reserved and is not a palace ID".to_owned()));
    }
    StorageOrigin::local(origin).map_err(|error| invalid(format!("invalid palace id: {error}")))?;
    Ok((origin != own_palace_id).then(|| origin.to_owned()))
}

/// Validate a replica's `origin_filed_at` (issue #212): when the content was first filed on
/// the palace `origin_palace_id` names. It is asserted by the sender, like the origin.
///
/// The member is refused without `origin_palace_id`, because there is then no first-filing
/// palace for it to describe, and when it is not an RFC 3339 time. `recorded` is what
/// [`replica_origin`] decided: when it is `None` (the origin names this palace itself) no
/// origin is recorded, and so no time is either.
fn replica_filed_at(
    origin: Option<&str>,
    recorded: Option<&str>,
    filed_at: Option<&str>,
) -> Result<Option<RecordingTime>, ServerError> {
    let Some(filed_at) = filed_at else {
        return Ok(None);
    };
    if origin.is_none() {
        return Err(ServerError::InvalidParams(
            "`origin_filed_at` applies only with `origin_palace_id`".to_owned(),
        ));
    }
    let parsed = RecordingTime::from_rfc3339(filed_at).map_err(|error| {
        ServerError::InvalidParams(format!("origin_filed_at: must be an RFC 3339 time: {error}"))
    })?;
    Ok(recorded.map(|_| parsed))
}

/// Refuse, before any receipt or correction row is written, a replica whose drawer ID could
/// not be stored as the first-filing palace's record ID (it is longer than a record ID may be).
fn check_replica_record_id(origin: Option<&str>, drawer_id: &str) -> Result<(), ServerError> {
    match origin {
        Some(origin) => StorageOrigin::federated(origin, Some(drawer_id.to_owned()))
            .map(|_| ())
            .map_err(|error| {
                ServerError::InvalidParams(format!("drawer ID cannot be recorded for a replica: {error}"))
            }),
        None => Ok(()),
    }
}

/// Record that the drawer `drawer_id` was first filed on the palace `origin` (issue #212).
///
/// The creator entry, owner and credential are left as they are: they describe the
/// authenticated delivery to this palace. The original filer's owner is unknown here.
/// `filed_at` is when the sender says the drawer was first filed there, when it said.
fn record_replica_origin(
    provenance: &mut PersistedProvenance,
    origin: &str,
    drawer_id: &DrawerId,
    filed_at: Option<RecordingTime>,
) -> Result<(), ServerError> {
    let invalid =
        |error: ProvenanceError| ServerError::InvalidParams(format!("invalid provenance: {error}"));
    let record_id = drawer_id.as_str().to_owned();
    provenance.federated_original = Some(FederatedOriginalProvenance {
        origin: StorageOrigin::federated(origin, Some(record_id.clone())).map_err(invalid)?,
        record_id: Some(record_id),
        creator: OwnerIdentity::Unknown,
        source_author: None,
        source_refs: Vec::new(),
        filed_at,
    });
    provenance.validate().map_err(invalid)
}

/// Build durable provenance for a KG invalidation while retaining the original
/// creator fields separately from the authenticated actor performing the change.
fn invalidation_provenance(
    palace_id: &str,
    auth: &AuthIdentity,
) -> Result<PersistedProvenance, ServerError> {
    let mut provenance = domain_provenance(palace_id, auth)?;
    let owner = auth.owner_identity();
    let occurred_at = RecordingTime::now_utc()?;
    provenance.invalidated_by = Some(ProvenanceHistoryEntry::new(
        ProvenanceAction::Invalidated,
        owner,
        occurred_at,
    ));
    provenance
        .validate()
        .map_err(|error| ServerError::InvalidParams(format!("invalid provenance: {error}")))?;
    Ok(provenance)
}

/// Compare the durable incarnation marker captured before a keyed delete with the
/// currently visible row. Receipts written before incarnation markers existed only
/// contain wing/room and remain compatible; new receipts carry both fields below.
fn drawer_matches_delete_incarnation(
    drawer: &DrawerRecord,
    details: &Value,
) -> Result<bool, ServerError> {
    let Some(marker) = details.get("incarnation") else {
        return Ok(true);
    };
    let Some(expected_filed_at) = marker.get("filed_at").and_then(Value::as_str) else {
        return Ok(false);
    };
    let Some(expected_content_hash) = marker.get("content_hash").and_then(Value::as_str) else {
        return Ok(false);
    };
    Ok(expected_filed_at == format_rfc3339(drawer.filed_at)?
        && expected_content_hash == drawer.content_hash)
}

/// Restore exactly one `drawer_added` change event for a drawer whose add committed but whose
/// change-event append never landed — the crash window recovered by `route_drawers_add`.
///
/// Idempotent and concurrency-safe for the same reason as [`restore_deleted_event`]:
/// [`ChangeLogStore::append_event_if_absent`] runs its check-then-insert inside a single
/// immediate SQLite transaction, so a retry that crashes between the restore and
/// `complete_receipt` cannot double-append, and two concurrent retries of the same pending
/// operation cannot both observe absence and append duplicate events — exactly one wins. Unlike
/// delete recovery the drawer still exists at recovery time (its presence and its
/// content/wing/room match are verified by the caller before this runs), so the wing/room
/// metadata comes from the validated request rather than receipt details.
fn restore_added_event<P>(
    state: &Arc<ServerState<P>>,
    entity_id: &str,
    operation_id: &str,
    actor: &str,
    wing: &str,
    room: &str,
) -> Result<(), ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    state.storage.operational_store().append_event_if_absent_with_operation(
        &ChangeEvent {
            event_type: "drawer_added".to_owned(),
            occurred_at: OffsetDateTime::now_utc(),
            entity_id: entity_id.to_owned(),
            actor: Some(actor.to_owned()),
            details_json: Some(json!({"wing": wing, "room": room}).to_string()),
        },
        operation_id,
    )?;
    Ok(())
}

// ─── Drawers: list ───────────────────────────────────────────────────────────

async fn route_drawers_list<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Query(params): Query<ListDrawersQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let limit = params.limit.unwrap_or(DEFAULT_PAGE_LIMIT).max(1).min(MAX_PAGE_LIMIT);
    let wing = params.wing.as_deref().map(WingId::new).transpose()?;
    let room = params.room.as_deref().map(RoomId::new).transpose()?;

    // Group A: wing is optional here, from the query string (same rule as
    // search's body-derived wing). Enforce outright when given; when absent,
    // filter below instead of rejecting.
    if let Some(w) = &wing {
        if !auth.0.allows_wing(Operation::Read, w.as_str()) {
            return Err(ServerError::Forbidden);
        }
    }
    // Unlike search (a ranked top-K with no continuation promise), this route
    // has a `limit`/`next_cursor` shape that implies a caller can page
    // through everything they can see. The storage layer has no
    // cursor-based pagination (see the `next_cursor` note below), so
    // visibility MUST be enforced by the storage query itself, not by
    // filtering an already-`limit`-bounded result after the fact: filtering
    // post-fetch can leave authorized rows sitting below the fetch window
    // with `next_cursor: None` and no way to ever reach them — the same
    // failure class as an inbox that silently drops mail. Pushing
    // `wing IN (...)` into `DrawerFilter` (see `DrawerFilter::wings`)
    // eliminates that: storage never returns an invisible-wing row in the
    // first place, so no invisible-wing volume can crowd a visible page out.
    let restrict_wings: Option<Vec<WingId>> = if wing.is_none() {
        match auth.0.visible_wings(Operation::Read) {
            WingVisibility::All => None,
            WingVisibility::Only(wings) => {
                Some(wings.iter().filter_map(|w| WingId::new(w.as_str()).ok()).collect())
            }
        }
    } else {
        None
    };

    // An empty `Only` set means zero wings are visible — short-circuit
    // rather than pass an empty `wings` to `DrawerFilter`, which means
    // "unconstrained" there (see its doc comment), not "match nothing".
    if restrict_wings.as_ref().is_some_and(Vec::is_empty) {
        return Ok(Json(ListDrawersResponse { drawers: Value::Array(vec![]), next_cursor: None }));
    }

    // Over-fetch from storage to compensate for diary rows filtered out
    // below — visibility is now enforced by the storage query itself (see
    // above), so this margin only needs to cover the diary-room exclusion,
    // not scope-invisible wings. The 2x factor is a heuristic; if diary rows
    // ever exceed it the result will be shorter than `limit`, but that is
    // rare and strictly better than the unbounded-load-all-then-take
    // approach.
    let storage_limit = limit.saturating_mul(2);
    let drawers = state
        .storage
        .drawer_store()
        .list_drawers(&DrawerFilter {
            wing,
            wings: restrict_wings.unwrap_or_default(),
            room,
            limit: Some(storage_limit),
            ..DrawerFilter::default()
        })
        .await?;

    let mut drawers_filtered: Vec<DrawerRecord> = drawers
        .into_iter()
        .filter(|d| !is_diary_wing_or_room(d.wing.as_str(), d.room.as_str()))
        .take(limit)
        .collect();

    // Resolve locator-backed rows before building the response.
    let stale_flags = resolve_records(&mut drawers_filtered);

    let items: Vec<Value> = drawers_filtered
        .iter()
        .zip(stale_flags)
        .map(|(d, stale)| drawer_record_to_json_with_stale(d, stale))
        .collect();

    // Note: the underlying store lacks cursor-based list pagination.
    // next_cursor is always None in v1 — document this limitation.
    Ok(Json(ListDrawersResponse { drawers: Value::Array(items), next_cursor: None }))
}

// ─── KG: query ───────────────────────────────────────────────────────────────

async fn route_kg_query<P>(
    State(state): State<Arc<ServerState<P>>>,
    Json(body): Json<KgQueryRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    validate_kg_field("entity", &body.entity)?;
    let as_of = body.as_of.as_deref().map(parse_date).transpose()?;
    let direction = parse_direction(body.direction.as_deref().unwrap_or("both"))?;
    let runtime = KnowledgeGraphRuntime::new(state.storage.operational_store());
    // A federation peer can legitimately have no record of an entity that is
    // present elsewhere in the federation. Represent that as an empty read.
    let facts = match runtime.query_entity(&body.entity, as_of, direction) {
        Ok(facts) => facts,
        Err(agentpalace_graph::GraphError::UnknownEntity { .. }) => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let count = facts.len();
    Ok(Json(json!({
        "entity": body.entity,
        "as_of": body.as_of,
        "facts": facts,
        "count": count,
    })))
}

// ─── KG: add ─────────────────────────────────────────────────────────────────

async fn route_kg_add<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<KgAddFactRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let identity = auth.0.0.clone();
    validate_kg_field("subject", &body.subject)?;
    validate_kg_field("predicate", &body.predicate)?;
    validate_kg_field("object", &body.object)?;
    let valid_from = body.valid_from.as_deref().map(parse_date).transpose()?;
    let runtime = KnowledgeGraphRuntime::new(state.storage.operational_store());
    let now = OffsetDateTime::now_utc();
    let provenance = domain_provenance(state.storage.palace_id(), &auth.0)?;

    let operation = validated_operation(body.operation_id.clone(), &auth.0)?;
    let receipts = state.storage.receipt_store();

    // Idempotency gate. `add_fact` is itself idempotent over the triple (it returns the existing
    // active fact id instead of creating a duplicate), so the real risks on a replay are the
    // duplicate change event and the duplicate work. A completed receipt short-circuits both.
    if let Some((op, operation_key)) = operation.as_ref() {
        let request_hash = mutation_request_hash(&[
            ("subject", json!(&body.subject)),
            ("predicate", json!(&body.predicate)),
            ("object", json!(&body.object)),
            ("valid_from", json!(&body.valid_from)),
        ]);
        let outcome = receipts.begin_receipt(&NewReceipt {
            operation_key: (*operation_key).clone(),
            operation_kind: RECEIPT_KIND_KG_ADD.to_owned(),
            request_hash,
            target_id: canonical_kg_triple(&body.subject, &body.predicate, &body.object),
            provenance: Some(receipt_provenance(
                &auth.0,
                operation_key,
            )?),
        })?;
        match outcome {
            ReceiptOutcome::Conflict { .. } => {
                return Err(ServerError::IdempotencyConflict(format!(
                    "operation `{op}` was already used by a different kg add request"
                )));
            }
            ReceiptOutcome::Replay(receipt) => {
                let response = receipt.response.unwrap_or_else(|| json!({"success": true}));
                return Ok(Json(response));
            }
            ReceiptOutcome::Recover(_receipt) => {
                // A prior attempt started but never completed (crash). Re-applying the add is
                // idempotent over the triple; the event below is restored for this operation even
                // when the graph effect was already present.
                let triple_id = runtime.add_fact_with_provenance(
                    AddFactRequest {
                        subject: body.subject.clone(),
                        subject_type: infer_entity_kind(&body.subject),
                        predicate: body.predicate.clone(),
                        object: body.object.clone(),
                        object_type: infer_entity_kind(&body.object),
                        valid_from,
                        valid_to: None,
                        confidence: 1.0,
                        source_drawer_id: None,
                        source_file: None,
                    },
                    now,
                    Some(provenance.clone()),
                )?;
                // Whether or not the graph effect was already present, the event is part of the
                // same operation's durable outcome. Restore it atomically before completing the
                // receipt; operation-scoped deduplication also handles a crash after this call.
                let event = ChangeEvent {
                    event_type: "kg_fact_added".to_owned(),
                    occurred_at: now,
                    entity_id: triple_id.clone(),
                    actor: Some(identity.clone()),
                    details_json: Some(
                        json!({"subject": body.subject, "predicate": body.predicate,
                               "object": body.object})
                        .to_string(),
                    ),
                };
                state
                    .storage
                    .operational_store()
                    .append_event_if_absent_with_operation(&event, &operation_key.to_string())?;
                let response = json!({
                    "success": true,
                    "triple_id": triple_id,
                    "fact": format!("{} → {} → {}", body.subject, body.predicate, body.object),
                });
                receipts.complete_receipt(operation_key, &response)?;
                return Ok(Json(response));
            }
            ReceiptOutcome::Fresh(_) => {}
        }
    }

    // Apply path: fresh intent, or a recovered intent whose effect was not yet present.
    let triple_id = runtime.add_fact_with_provenance(
        AddFactRequest {
            subject: body.subject.clone(),
            subject_type: infer_entity_kind(&body.subject),
            predicate: body.predicate.clone(),
            object: body.object.clone(),
            object_type: infer_entity_kind(&body.object),
            valid_from,
            valid_to: None,
            confidence: 1.0,
            source_drawer_id: None,
            source_file: None,
        },
        now,
        Some(provenance),
    )?;

    let event = ChangeEvent {
        event_type: "kg_fact_added".to_owned(),
        occurred_at: now,
        entity_id: triple_id.clone(),
        actor: Some(identity),
        details_json: Some(
            json!({"subject": body.subject, "predicate": body.predicate, "object": body.object})
                .to_string(),
        ),
    };
    if let Some((_, operation_key)) = operation.as_ref() {
        state.storage.operational_store().append_event_if_absent_with_operation(&event, &operation_key.to_string())?;
    } else {
        state.storage.operational_store().append_event(&event)?;
    }

    let response = json!({
        "success": true,
        "triple_id": triple_id,
        "fact": format!("{} → {} → {}", body.subject, body.predicate, body.object),
    });
    if let Some((_, operation_key)) = operation.as_ref() {
        receipts.complete_receipt(operation_key, &response)?;
    }
    Ok(Json(response))
}

// ─── KG: invalidate ──────────────────────────────────────────────────────────

async fn route_kg_invalidate<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<KgInvalidateRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let identity = auth.0.0.clone();
    validate_kg_field("subject", &body.subject)?;
    validate_kg_field("predicate", &body.predicate)?;
    validate_kg_field("object", &body.object)?;
    let ended_text = body.ended.clone();
    let mut ended = ended_text
        .as_deref()
        .map(parse_date)
        .transpose()?
        .unwrap_or_else(|| OffsetDateTime::now_utc().date());
    let now = OffsetDateTime::now_utc();
    let runtime = KnowledgeGraphRuntime::new(state.storage.operational_store());
    let provenance = invalidation_provenance(state.storage.palace_id(), &auth.0)?;

    let operation = validated_operation(body.operation_id.clone(), &auth.0)?;
    // A graph invalidation and its post-effect receipt marker cannot share one SQLite
    // transaction today. Serialize operation-aware handlers in this server so a concurrent
    // recovery waits for the first handler to record its marker and event, then replays the
    // completed receipt instead of completing a no-op in the window between those writes.
    let _operation_lock = if operation.is_some() {
        Some(state.operation_aware_kg_invalidation_lock.lock().await)
    } else {
        None
    };
    let mut recovery_effect_applied = false;
    let receipts = state.storage.receipt_store();

    // Idempotency gate for the invalidate replay path.
    if let Some((op, operation_key)) = operation.as_ref() {
        let request_hash = mutation_request_hash(&[
            ("subject", json!(&body.subject)),
            ("predicate", json!(&body.predicate)),
            ("object", json!(&body.object)),
            ("ended", json!(&body.ended)),
        ]);
        let outcome = receipts.begin_receipt(&NewReceipt {
            operation_key: (*operation_key).clone(),
            operation_kind: RECEIPT_KIND_KG_INVALIDATE.to_owned(),
            request_hash,
            target_id: canonical_kg_triple(&body.subject, &body.predicate, &body.object),
            provenance: Some(receipt_provenance(
                &auth.0,
                operation_key,
            )?),
        })?;
        match outcome {
            ReceiptOutcome::Conflict { .. } => {
                return Err(ServerError::IdempotencyConflict(format!(
                    "operation `{op}` was already used by a different kg invalidate request"
                )));
            }
            ReceiptOutcome::Replay(receipt) => {
                let response = receipt.response.unwrap_or_else(|| json!({"success": true}));
                return Ok(Json(response));
            }
            ReceiptOutcome::Recover(receipt) => {
                // A missing `ended` means "today" on the first attempt. Pin that
                // resolved date in the pending receipt so a retry after midnight
                // applies the same graph transition and emits the same event.
                if let Some(details) = receipt.details.as_ref() {
                    if let Some(pinned) = details.get("ended").and_then(Value::as_str) {
                        ended = parse_date(pinned)?;
                    }
                    recovery_effect_applied =
                        details.get("effect_applied").and_then(Value::as_bool).unwrap_or(false);
                }
            }
            ReceiptOutcome::Fresh(_) => {
                receipts.set_receipt_details(operation_key, &json!({"ended": format_date(ended)}))?;
            }
        }
    }

    // Apply path. `invalidate_active_fact` is idempotent over the triple: invalidating an already
    // invalidated (or absent) fact returns 0, which is a converged end state for an operation-aware
    // replay. An unknown entity is likewise a converged absence rather than a hard error.
    let invalidated =
        match runtime.invalidate_with_provenance(
            &body.subject,
            &body.predicate,
            &body.object,
            ended,
            now,
            Some(&provenance),
        ) {
            Ok(count) => count,
            Err(agentpalace_graph::GraphError::UnknownEntity { .. }) if operation.is_some() => 0,
            Err(error) => return Err(error.into()),
        };

    // Record the post-effect marker before restoring the event. Recovery can then distinguish a
    // pre-effect crash (pending receipt with no marker and `invalidated == 0`) from the crash
    // window after the graph mutation, where the durable marker proves this operation performed
    // the transition.
    if invalidated > 0 {
        recovery_effect_applied = true;
        if let Some((_, operation_key)) = operation.as_ref() {
            if let Err(error) = receipts.set_receipt_details(
                operation_key,
                &json!({"ended": format_date(ended), "effect_applied": true}),
            ) {
                // A concurrent recovery request may have completed the receipt during the
                // graph-effect-to-marker window. The mutation in this handler still proves the
                // effect occurred, so keep going and append the operation-scoped event; a late
                // marker write must not turn that repair into a lost event.
                let completed = receipts
                    .get_receipt(operation_key)?
                    .is_some_and(|receipt| receipt.status == ReceiptState::Completed);
                if !completed {
                    return Err(error.into());
                }
            }
        }
    }

    if invalidated > 0 || recovery_effect_applied {
        let event = ChangeEvent {
            event_type: "kg_fact_invalidated".to_owned(),
            occurred_at: now,
            entity_id: format!("{} → {} → {}", body.subject, body.predicate, body.object),
            actor: Some(identity),
            details_json: Some(
                json!({"subject": body.subject, "predicate": body.predicate, "object": body.object,
                       "ended": format_date(ended)})
                .to_string(),
            ),
        };
        if let Some((_, operation_key)) = operation.as_ref() {
            state.storage.operational_store().append_event_if_absent_with_operation(&event, &operation_key.to_string())?;
        } else {
            state.storage.operational_store().append_event(&event)?;
        }
    }

    // Legacy shape: `success` mirrors whether a row was invalidated. Operation-aware requests treat
    // a converged state (already invalidated, or absent) as success, so replayed invalidates do not
    // surface an error.
    let success = match &operation {
        Some(_) => true,
        None => invalidated > 0,
    };
    let response = json!({
        "success": success,
        "invalidated": invalidated,
        "fact": format!("{} → {} → {}", body.subject, body.predicate, body.object),
        "ended": format_date(ended),
    });
    if let Some((_, operation_key)) = operation.as_ref() {
        receipts.complete_receipt(operation_key, &response)?;
    }
    Ok(Json(response))
}

// ─── KG: timeline ─────────────────────────────────────────────────────────────

/// Query parameters for `GET /v1/kg/timeline`.
#[derive(Debug, serde::Deserialize)]
pub struct KgTimelineQuery {
    /// Optional entity filter.
    pub entity: Option<String>,
    /// Maximum number of timeline rows to return.
    pub limit: Option<usize>,
}

async fn route_kg_timeline<P>(
    State(state): State<Arc<ServerState<P>>>,
    Query(params): Query<KgTimelineQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    if let Some(entity) = &params.entity {
        validate_kg_field("entity", entity)?;
    }
    let limit = params.limit.unwrap_or(DEFAULT_KG_TIMELINE_LIMIT).max(1).min(MAX_KG_TIMELINE_LIMIT);
    let entity = params.entity;
    let runtime = KnowledgeGraphRuntime::new(state.storage.operational_store());
    let mut timeline = match runtime.timeline(entity.as_deref()) {
        Ok(timeline) => timeline,
        Err(agentpalace_graph::GraphError::UnknownEntity { .. }) => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let total_count = timeline.len();
    timeline.truncate(limit);
    let count = timeline.len();
    Ok(Json(json!({
        "entity": entity.clone().unwrap_or_else(|| "all".to_owned()),
        "timeline": timeline,
        "count": count,
        "total_count": total_count,
    })))
}

async fn route_kg_stats<P>(
    State(state): State<Arc<ServerState<P>>>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let runtime = KnowledgeGraphRuntime::new(state.storage.operational_store());
    let stats = serde_json::to_value(runtime.stats()?)?;
    Ok(Json(stats))
}

/// Aggregate only authorized, non-diary metadata; an empty scope never queries all wings.
async fn visible_drawer_counts<P>(
    state: &ServerState<P>,
    auth: &AuthIdentity,
    wing: Option<WingId>,
) -> Result<
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>>,
    ServerError,
>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let wings = match auth.visible_wings(Operation::Read) {
        WingVisibility::All => Vec::new(),
        WingVisibility::Only(wings) => {
            if wings.is_empty() {
                return Ok(Default::default());
            }
            wings.into_iter().map(WingId::new).collect::<Result<Vec<_>, _>>()?
        }
    };
    Ok(state
        .storage
        .drawer_store()
        .count_by_wing_room(&DrawerFilter { wing, wings, ..DrawerFilter::default() }, true)
        .await?)
}

// ─── Taxonomy ────────────────────────────────────────────────────────────────

async fn route_taxonomy<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    // Group C: require read (enforced by the per-route gate before this
    // handler runs), then filter to the wings the token can see rather than
    // rejecting outright — a token scoped to one wing must get that wing's
    // taxonomy, not a 403.
    let taxonomy = visible_drawer_counts(&state, &auth.0, None).await?;
    Ok(Json(json!({"taxonomy": taxonomy})))
}

// ─── Wings ───────────────────────────────────────────────────────────────────

async fn route_wings<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    // Group C filtering — see the identical comment in `route_taxonomy`.
    let counts = visible_drawer_counts(&state, &auth.0, None).await?;
    let wings = counts
        .into_iter()
        .map(|(wing, rooms)| (wing, rooms.values().sum::<usize>()))
        .collect::<std::collections::BTreeMap<_, _>>();
    Ok(Json(json!({"wings": wings})))
}

// ─── Rooms ───────────────────────────────────────────────────────────────────

/// Query parameters for `GET /v1/rooms`.
#[derive(Debug, serde::Deserialize)]
pub struct RoomsQuery {
    /// Optional wing filter.
    pub wing: Option<String>,
}

async fn route_rooms<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Query(params): Query<RoomsQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    // Group C filtering — see the identical comment in `route_taxonomy`. This
    // applies even when the caller passes an explicit `?wing=`: a mismatched
    // scope filters the result to empty rather than rejecting the request.
    let wing = params.wing.as_deref().map(WingId::new).transpose()?;
    let counts = visible_drawer_counts(&state, &auth.0, wing).await?;
    let mut rooms = std::collections::BTreeMap::<String, usize>::new();
    for wing_rooms in counts.into_values() {
        for (room, count) in wing_rooms {
            *rooms.entry(room).or_default() += count;
        }
    }
    Ok(Json(json!({
        "wing": params.wing.as_deref().unwrap_or("all"),
        "rooms": rooms,
    })))
}

// ─── Changes ─────────────────────────────────────────────────────────────────

async fn route_changes<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Query(params): Query<ChangesQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    // Group C filtering — see the comment in `route_taxonomy`. This is the
    // federated change feed, so it matters most here: a token scoped to one
    // wing must not see other wings' events go by.
    let visibility = auth.0.visible_wings(Operation::Read);

    let limit = params.limit.unwrap_or(DEFAULT_PAGE_LIMIT).max(1).min(MAX_PAGE_LIMIT);

    let since = params
        .since
        .as_deref()
        .map(|s| {
            OffsetDateTime::parse(s, &Rfc3339).map_err(|_| {
                ServerError::InvalidParams(format!(
                    "invalid `since` timestamp `{s}`; expected RFC 3339 e.g. 2026-01-01T00:00:00Z"
                ))
            })
        })
        .transpose()?;

    // A legacy `<rfc3339>|<rowid>` cursor from an older server carries no
    // commit sequence, so it becomes a `since` bound (combined with any
    // explicit `since`). That can re-deliver events at the boundary. It does
    // not skip events.
    let (cursor, since) = match params.cursor.as_deref().map(decode_cursor).transpose()? {
        Some(DecodedChangeCursor::Seq(cursor)) => (Some(cursor), since),
        Some(DecodedChangeCursor::Legacy(at)) => (None, Some(since.map_or(at, |s| s.max(at)))),
        None => (None, since),
    };

    let page = state.storage.operational_store().get_changes_page(since, cursor, limit)?;

    if let Some(cursor) = cursor
        && cursor.seq > page.head_seq
    {
        return Err(ServerError::InvalidParams(format!(
            "cursor is ahead of this palace's change log (cursor position {}, latest {}); the \
             log was reset or restored from an older copy. Discard the cursor and start again \
             from a full read",
            cursor.seq, page.head_seq
        )));
    }

    // Both positions come from the unfiltered scan: events dropped below are
    // still covered by them, as `next_cursor` always has been.
    let next_cursor = page.next_cursor.map(encode_cursor);
    let resume_cursor = Some(encode_cursor(page.resume_cursor));

    let events: Vec<ChangeEventDto> = page
        .events
        .into_iter()
        .filter(|ev| !is_diary_change_event(ev))
        .filter(|ev| change_event_visible(ev, &visibility))
        .map(change_event_to_dto)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Json(ChangesResponse { events, next_cursor, resume_cursor }))
}

// ─── Ingest: batch ───────────────────────────────────────────────────────────

async fn validate_ingest_checkout(
    root: Option<&std::path::Path>,
    request: &agentpalace_federation::IngestPreflightRequest,
) -> Result<agentpalace_federation::IngestPreflightResponse, ServerError> {
    use agentpalace_federation::IngestPreflightResponse;
    if request.files.len() > MAX_INGEST_FILES {
        return Err(ServerError::InvalidParams(format!(
            "files must contain at most {MAX_INGEST_FILES} entries"
        )));
    }
    if request.files.is_empty() {
        return Ok(IngestPreflightResponse { checkout_commit: None });
    }
    let mut paths = std::collections::BTreeSet::new();
    for file in &request.files {
        if let Some(error) = invalid_ingest_relative_path(&file.relative_path) {
            return Err(ServerError::InvalidParams(error));
        }
        if !paths.insert(&file.relative_path) {
            return Err(ServerError::InvalidParams(format!(
                "duplicate relative_path '{}' in checkout preflight",
                file.relative_path
            )));
        }
    }
    let remedy = format!(
        "update server.checkouts for wing '{}' to the mined source bytes and retry; \
         push any unpushed commit first, and keep uncommitted branch mines local",
        request.wing
    );
    let root = root.ok_or_else(|| {
        ServerError::CheckoutUnavailable(format!(
            "no checkout configured for wing '{}'; {remedy}",
            request.wing
        ))
    })?;
    if !root.is_dir() {
        return Err(ServerError::CheckoutUnavailable(format!(
            "configured checkout is not an accessible directory; {remedy}"
        )));
    }
    // Git is diagnostic only for exported source directories. Always validate the
    // actual bytes as well: matching HEAD does not imply a clean working tree.
    let mut command = tokio::process::Command::new("git");
    command.args(["rev-parse", "--verify", "HEAD"]).current_dir(root).kill_on_drop(true);
    let checkout_commit =
        match tokio::time::timeout(std::time::Duration::from_secs(5), command.output()).await {
            Ok(Ok(output)) if output.status.success() => {
                String::from_utf8(output.stdout).ok().map(|s| s.trim().to_owned())
            }
            _ => None,
        };
    if let (Some(expected), Some(actual)) = (&request.commit_hash, &checkout_commit)
        && !expected.eq_ignore_ascii_case(actual)
    {
        return Err(ServerError::CheckoutUnavailable(format!(
            "remote checkout commit {actual} differs from client commit {expected}; {remedy}"
        )));
    }
    let mut failures = 0usize;
    let mut first = None;
    for file in &request.files {
        let error = match read_checkout_file_for_locator(root, &file.relative_path) {
            Ok(bytes) if hash_bytes(&bytes) == file.file_hash => None,
            Ok(_) => Some("file_hash does not match server checkout file".to_owned()),
            Err(error) => Some(error),
        };
        if let Some(error) = error {
            failures += 1;
            first.get_or_insert_with(|| format!("{}: {error}", file.relative_path));
        }
    }
    if let Some(first) = first {
        return Err(ServerError::CheckoutUnavailable(format!(
            "{failures} file(s) do not match the remote checkout (first: {first}); \
             remote commit {}, client commit {}; {remedy}",
            checkout_commit.as_deref().unwrap_or("unknown"),
            request.commit_hash.as_deref().unwrap_or("unknown")
        )));
    }
    Ok(IngestPreflightResponse { checkout_commit })
}

async fn route_ingest_preflight<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(mut body): Json<agentpalace_federation::IngestPreflightRequest>,
) -> Result<Json<agentpalace_federation::IngestPreflightResponse>, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let wing = WingId::new(&body.wing)?;
    if is_diary_wing_or_room(wing.as_str(), "") {
        return Err(ServerError::DiaryNotFederated);
    }
    if !auth.0.allows_wing(Operation::Ingest, wing.as_str()) {
        return Err(ServerError::Forbidden);
    }
    body.wing = wing.as_str().to_owned();
    let root = state.config.server.checkouts.get(wing.as_str()).map(PathBuf::as_path);
    Ok(Json(validate_ingest_checkout(root, &body).await?))
}

async fn route_ingest_batch<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<IngestBatchRequest>,
) -> Result<Json<IngestBatchResponse>, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    // ── Validate wing ──────────────────────────────────────────────────────────
    let wing = WingId::new(&body.wing)?;

    // ── Diary guard: wing-level ───────────────────────────────────────────────
    // A content rule, not an identity rule — runs before and independent of
    // the scope check below, regardless of what the token is scoped to.
    if is_diary_wing_or_room(wing.as_str(), "") {
        return Err(ServerError::DiaryNotFederated);
    }

    // ── Scope check ────────────────────────────────────────────────────────────
    // Group A: wing is required and body-derived, so — like `POST /v1/drawers`
    // — it can only be checked here, not in the per-route operation gate.
    if !auth.0.allows_wing(Operation::Ingest, wing.as_str()) {
        return Err(ServerError::Forbidden);
    }
    let identity = auth.0.0.clone();
    let replication_operation = body
        .replication
        .as_ref()
        .map(|replication| validated_operation(Some(replication.record_id.clone()), &auth.0))
        .transpose()?
        .flatten();

    // ── Request-level validation ──────────────────────────────────────────────
    if body.files.is_empty() {
        return Err(ServerError::InvalidParams("files must not be empty".to_owned()));
    }
    if body.repo_id.is_empty() {
        return Err(ServerError::InvalidParams("repo_id must not be empty".to_owned()));
    }
    if body.files.len() > MAX_INGEST_FILES {
        return Err(ServerError::InvalidParams(format!(
            "files must contain at most {MAX_INGEST_FILES} entries"
        )));
    }
    let mut total_ingest_text_bytes = 0usize;
    for file in &body.files {
        for chunk in &file.chunks {
            total_ingest_text_bytes = total_ingest_text_bytes
                .checked_add(chunk.text.len())
                .ok_or_else(|| ServerError::InvalidParams("ingest text is too large".to_owned()))?;
        }
    }
    if total_ingest_text_bytes > MAX_INGEST_TEXT_BYTES {
        return Err(ServerError::InvalidParams(format!(
            "ingest chunk text must total at most {MAX_INGEST_TEXT_BYTES} bytes"
        )));
    }

    // ── Diary guard: any chunk's room ─────────────────────────────────────────
    for file in &body.files {
        for chunk in &file.chunks {
            if is_diary_wing_or_room("", &chunk.room) {
                return Err(ServerError::DiaryNotFederated);
            }
        }
    }

    // ── Determine added_by ────────────────────────────────────────────────────
    let added_by = match &body.agent {
        Some(agent) if agent != &identity => format!("{identity}:{agent}"),
        _ => identity.clone(),
    };

    let wing_str = wing.as_str().to_owned();
    let repo_id_hash = hash_text(&body.repo_id);
    // Hold a resumable file's lock through receipt completion. Unrelated sources can
    // progress independently; legacy batches lock one file at a time.
    let _ingest_guard;
    let mut recovering_committed_ingest = false;
    if let Some(replication) = &body.replication {
        if body.files.len() != 1
            || replication.batch_id.trim().is_empty()
            || replication.batch_id.len() > 256
            || replication.record_id.trim().is_empty()
            || replication.record_id.len() > 256
            || (replication.remove && !body.files[0].chunks.is_empty())
        {
            return Err(ServerError::InvalidParams(
                "replicated ingest requires one file, bounded nonempty identities, and empty removal chunks".to_owned()));
        }
        _ingest_guard = state
            .storage
            .lock_ingest_source(&format!(
                "projects:{wing_str}:{repo_id_hash}:{}",
                body.files[0].relative_path
            ))
            .await?;
        let request_hash =
            mutation_request_hash(&[("request", json!(&body)), ("identity", json!(&identity))]);
        let Some((_, replication_operation_key)) = replication_operation.as_ref() else {
            return Err(ServerError::InvalidParams("replication operation key is missing".to_owned()));
        };
        match state.storage.receipt_store().begin_receipt(&NewReceipt {
            operation_key: (*replication_operation_key).clone(),
            operation_kind: "ingest_file".to_owned(),
            request_hash,
            target_id: hash_text(&format!(
                "{}:{}:{}",
                wing, body.repo_id, body.files[0].relative_path
            )),
            provenance: Some(receipt_provenance(
                &auth.0,
                replication_operation_key,
            )?),
        })? {
            ReceiptOutcome::Replay(receipt) => {
                let response = serde_json::from_value(receipt.response.unwrap_or(Value::Null))
                    .map_err(agentpalace_storage::StorageError::from)?;
                return Ok(Json(response));
            }
            ReceiptOutcome::Conflict { .. } => {
                return Err(ServerError::IdempotencyConflict(
                    "ingest record identity was reused with a different request".to_owned(),
                ));
            }
            ReceiptOutcome::Recover(receipt) => {
                // Resolve the crash-after-commit window while holding the source
                // lock, before touching checkout bytes. Details establish that a
                // prior attempt reached application; matching metadata identifies
                // its committed effect. Fresh/unapplied records still validate.
                recovering_committed_ingest = receipt.details.is_some()
                    && !replication.remove
                    && state
                        .storage
                        .operational_store()
                        .get_ingested_file(&format!(
                            "projects:{wing_str}:{repo_id_hash}:{}",
                            body.files[0].relative_path
                        ))?
                        .is_some_and(|record| record.content_hash == body.files[0].content_hash);
            }
            ReceiptOutcome::Fresh(_) => {}
        }
    }

    // ── resolve_root for this wing (may be empty) ─────────────────────────────
    let resolve_root_path = state.config.server.checkouts.get(wing.as_str()).cloned();
    // Receipt replay above intentionally wins over checkout drift: an already
    // acknowledged record must remain replayable after the checkout moves.
    let preflight = agentpalace_federation::IngestPreflightRequest {
        wing: wing.as_str().to_owned(),
        commit_hash: body.commit_hash.clone(),
        files: body
            .files
            .iter()
            .filter(|file| !file.chunks.is_empty())
            .filter_map(|file| {
                file.file_hash.as_ref().map(|file_hash| agentpalace_federation::IngestPreflightFile {
                    relative_path: file.relative_path.clone(),
                    file_hash: file_hash.clone(),
                })
            })
            .collect(),
    };
    if !recovering_committed_ingest {
        validate_ingest_checkout(resolve_root_path.as_deref(), &preflight).await?;
    }
    let resolve_root =
        resolve_root_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();

    let now = OffsetDateTime::now_utc();
    let provenance = domain_provenance(state.storage.palace_id(), &auth.0)?;

    // Build repository-view metadata for federated batch.
    let view_metadata = agentpalace_core::RepositoryViewMetadata {
        repo_id: body.repo_id.clone(),
        view_name: None, // federated batches are always canonical
        source_path: resolve_root.clone(),
        head_commit: body.commit_hash.clone(),
        base_ref: None,
        merge_base: None,
        worktree_id: hash_text(&resolve_root),
        path_state: "present".to_owned(),
    };

    let mut file_results: Vec<IngestFileResult> = Vec::with_capacity(body.files.len());
    let mut files_ingested: usize = 0;
    let mut files_skipped: usize = 0;
    let mut files_failed: usize = 0;
    let mut total_drawers_written: usize = 0;

    for file in &body.files {
        let source_key = format!("projects:{wing_str}:{repo_id_hash}:{}", file.relative_path);
        let _legacy_guard = if body.replication.is_none() {
            Some(state.storage.lock_ingest_source(&source_key).await?)
        } else {
            None
        };

        if file.chunks.is_empty() && body.replication.is_none() {
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "failed".to_owned(),
                drawers_written: 0,
                error: Some("chunks must not be empty".to_owned()),
            });
            files_failed += 1;
            continue;
        }
        if file.chunks.len() > MAX_INGEST_CHUNKS_PER_FILE {
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "failed".to_owned(),
                drawers_written: 0,
                error: Some(format!(
                    "chunks must contain at most {MAX_INGEST_CHUNKS_PER_FILE} entries"
                )),
            });
            files_failed += 1;
            continue;
        }

        // ── Per-file validation ────────────────────────────────────────────────
        // relative_path safety: locator resolution joins it onto the server's
        // checkout root, so traversal or absolute paths would let a token
        // holder read files outside the checkout.
        if let Some(err) = invalid_ingest_relative_path(&file.relative_path) {
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "failed".to_owned(),
                drawers_written: 0,
                error: Some(err),
            });
            files_failed += 1;
            continue;
        }

        if let Some((_, replication_operation_key)) = replication_operation.as_ref() {
            let receipt = state
                .storage
                .receipt_store()
                .get_receipt(replication_operation_key)?
                .expect("receipt was begun under the ingestion lock");
            if receipt.details.is_none() {
                let previous = state
                    .storage
                    .operational_store()
                    .committed_drawer_ids_for_source_key(&source_key)?;
                state.storage.receipt_store().set_receipt_details(
                    replication_operation_key,
                    &json!({"previous_ids": previous, "source_key": source_key}),
                )?;
            } else if recovering_committed_ingest {
                // A prior attempt committed before its receipt. Finish cleanup without
                // revalidating a checkout that may have changed since that successful write.
                file_results.push(IngestFileResult {
                    relative_path: file.relative_path.clone(),
                    status: "skipped_unchanged".to_owned(),
                    drawers_written: 0,
                    error: None,
                });
                files_skipped += 1;
                continue;
            }
        }

        if body.replication.as_ref().is_some_and(|identity| identity.remove) {
            state.storage.remove_source_key(&source_key).await?;
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "removed".to_owned(),
                drawers_written: 0,
                error: None,
            });
            files_ingested += 1;
            continue;
        }

        // Duplicate chunk_index values would collide on the same drawer id and
        // silently overwrite each other.
        {
            let mut seen = std::collections::BTreeSet::new();
            if let Some(chunk) = file.chunks.iter().find(|c| !seen.insert(c.chunk_index)) {
                file_results.push(IngestFileResult {
                    relative_path: file.relative_path.clone(),
                    status: "failed".to_owned(),
                    drawers_written: 0,
                    error: Some(format!("duplicate chunk_index {}", chunk.chunk_index)),
                });
                files_failed += 1;
                continue;
            }
        }

        // Validate byte ranges when file_hash is Some
        if file.file_hash.is_some() {
            let mut range_error: Option<String> = None;
            for chunk in &file.chunks {
                match (chunk.byte_start, chunk.byte_end, chunk.line_start, chunk.line_end) {
                    (Some(bs), Some(be), Some(ls), Some(le)) => {
                        if be < bs {
                            range_error = Some(format!(
                                "chunk {}: byte_end ({}) < byte_start ({})",
                                chunk.chunk_index, be, bs
                            ));
                            break;
                        }
                        if le < ls {
                            range_error = Some(format!(
                                "chunk {}: line_end ({}) < line_start ({})",
                                chunk.chunk_index, le, ls
                            ));
                            break;
                        }
                    }
                    _ => {
                        range_error = Some(format!(
                            "chunk {}: file_hash is set but byte/line ranges are missing",
                            chunk.chunk_index
                        ));
                        break;
                    }
                }
            }
            if let Some(err) = range_error {
                file_results.push(IngestFileResult {
                    relative_path: file.relative_path.clone(),
                    status: "failed".to_owned(),
                    drawers_written: 0,
                    error: Some(err),
                });
                files_failed += 1;
                continue;
            }
        }

        // If a checkout is configured, locator-backed rows must match the actual
        // server-side file bytes before any locator is stored.
        if let Some(file_hash) = &file.file_hash {
            if let Some(root) = &resolve_root_path {
                match read_checkout_file_for_locator(root.as_path(), &file.relative_path) {
                    Ok(bytes) => {
                        let actual_hash = hash_bytes(&bytes);
                        if actual_hash != *file_hash {
                            file_results.push(IngestFileResult {
                                relative_path: file.relative_path.clone(),
                                status: "failed".to_owned(),
                                drawers_written: 0,
                                error: Some(
                                    "file_hash does not match server checkout file".to_owned(),
                                ),
                            });
                            files_failed += 1;
                            continue;
                        }
                    }
                    Err(err) => {
                        file_results.push(IngestFileResult {
                            relative_path: file.relative_path.clone(),
                            status: "failed".to_owned(),
                            drawers_written: 0,
                            error: Some(err),
                        });
                        files_failed += 1;
                        continue;
                    }
                }
            }
        }

        // Validate empty chunk text
        if let Some(chunk) = file.chunks.iter().find(|c| c.text.is_empty()) {
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "failed".to_owned(),
                drawers_written: 0,
                error: Some(format!("chunk {}: text must not be empty", chunk.chunk_index)),
            });
            files_failed += 1;
            continue;
        }

        // ── Skip-unchanged check ───────────────────────────────────────────────
        let existing = state.storage.operational_store().get_ingested_file(&source_key);
        match existing {
            Ok(Some(record)) if record.content_hash == file.content_hash => {
                file_results.push(IngestFileResult {
                    relative_path: file.relative_path.clone(),
                    status: "skipped_unchanged".to_owned(),
                    drawers_written: 0,
                    error: None,
                });
                files_skipped += 1;
                continue;
            }
            Err(_) => {
                file_results.push(IngestFileResult {
                    relative_path: file.relative_path.clone(),
                    status: "failed".to_owned(),
                    drawers_written: 0,
                    error: Some("ingest metadata lookup failed".to_owned()),
                });
                files_failed += 1;
                continue;
            }
            _ => {} // not found or hash mismatch — proceed to ingest
        }

        // ── Validate room ids and build text list for embedding ────────────────
        let mut chunk_rooms: Vec<RoomId> = Vec::with_capacity(file.chunks.len());
        let mut room_error: Option<String> = None;
        for chunk in &file.chunks {
            match RoomId::new(&chunk.room) {
                Ok(room) => chunk_rooms.push(room),
                Err(err) => {
                    room_error = Some(err.to_string());
                    break;
                }
            }
        }
        if let Some(err) = room_error {
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "failed".to_owned(),
                drawers_written: 0,
                error: Some(err),
            });
            files_failed += 1;
            continue;
        }

        // ── Embed chunks ──────────────────────────────────────────────────────
        let texts: Vec<String> = file.chunks.iter().map(|c| c.text.clone()).collect();

        // Determine batch size
        let batch_size = if state.config.low_cpu.enabled {
            state.config.low_cpu.effective_ingest_batch_size()
        } else {
            texts.len().max(1) // all at once
        };

        let mut all_vectors: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        let mut embed_error: Option<String> = None;

        for batch in texts.chunks(batch_size.max(1)) {
            let request = match EmbeddingRequest::new(batch.to_vec()) {
                Ok(r) => r,
                Err(_) => {
                    embed_error = Some("embedding request is invalid".to_owned());
                    break;
                }
            };
            let response = {
                let mut search = state.search.lock().await;
                search.provider_mut().embed(&request)
            };
            match response {
                Ok(resp) => {
                    all_vectors.extend_from_slice(resp.vectors());
                }
                Err(_) => {
                    embed_error = Some("embedding operation failed".to_owned());
                    break;
                }
            }
        }

        if let Some(err) = embed_error {
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "failed".to_owned(),
                drawers_written: 0,
                error: Some(err),
            });
            files_failed += 1;
            continue;
        }

        // ── Build DrawerRecords ───────────────────────────────────────────────
        let mut drawers: Vec<DrawerRecord> = Vec::with_capacity(file.chunks.len());
        let mut build_error: Option<String> = None;

        for (i, chunk) in file.chunks.iter().enumerate() {
            let room = chunk_rooms[i].clone();
            let drawer_id = match mined_drawer_id(&wing, &room, &source_key, chunk.chunk_index) {
                Ok(id) => id,
                Err(err) => {
                    build_error = Some(err.to_string());
                    break;
                }
            };

            let embedding = match all_vectors.get(i) {
                Some(v) => v.clone(),
                None => {
                    build_error =
                        Some(format!("chunk {}: no embedding vector returned", chunk.chunk_index));
                    break;
                }
            };

            let (locator, content) = if let Some(file_hash) = &file.file_hash {
                // Locator path — ranges were validated above to all be Some
                let bs = chunk.byte_start.unwrap_or(0);
                let be = chunk.byte_end.unwrap_or(0);
                let ls = chunk.line_start.unwrap_or(1);
                let le = chunk.line_end.unwrap_or(1);
                (
                    Some(SourceLocator {
                        byte_start: bs,
                        byte_end: be,
                        line_start: ls,
                        line_end: le,
                        file_hash: file_hash.clone(),
                        resolve_root: resolve_root.clone(),
                        commit_hash: body.commit_hash.clone(),
                    }),
                    String::new(),
                )
            } else {
                // Content path — store text verbatim (non-UTF-8 / no-ranges fallback)
                (None, chunk.text.clone())
            };

            drawers.push(DrawerRecord {
                id: drawer_id,
                wing: wing.clone(),
                room,
                hall: None,
                date: None,
                source_file: file.relative_path.clone(),
                chunk_index: chunk.chunk_index,
                ingest_mode: "projects".to_owned(),
                extract_mode: None,
                added_by: added_by.clone(),
                filed_at: now,
                importance: None,
                emotional_weight: None,
                weight: None,
                content,
                content_hash: hash_text(&chunk.text),
                embedding,
                locator,
                view_metadata: Some(view_metadata.clone()),
                provenance: Some(provenance.clone()),
            });
        }

        if let Some(err) = build_error {
            file_results.push(IngestFileResult {
                relative_path: file.relative_path.clone(),
                status: "failed".to_owned(),
                drawers_written: 0,
                error: Some(err),
            });
            files_failed += 1;
            continue;
        }

        // ── Commit ────────────────────────────────────────────────────────────
        let n = drawers.len();
        match state
            .storage
            .replace_source_drawers(
                "projects",
                &source_key,
                &file.relative_path,
                file.content_hash.clone(),
                drawers,
            )
            .await
        {
            Ok(()) => {
                file_results.push(IngestFileResult {
                    relative_path: file.relative_path.clone(),
                    status: "ingested".to_owned(),
                    drawers_written: n,
                    error: None,
                });
                files_ingested += 1;
                total_drawers_written += n;
            }
            Err(_) => {
                file_results.push(IngestFileResult {
                    relative_path: file.relative_path.clone(),
                    status: "failed".to_owned(),
                    drawers_written: 0,
                    error: Some("ingest storage operation failed".to_owned()),
                });
                files_failed += 1;
            }
        }
    }

    // ── Warnings ──────────────────────────────────────────────────────────────
    let warnings: Vec<String> = Vec::new();

    // ── Change event (only when at least one file was ingested) ───────────────
    if files_ingested > 0 || (body.replication.is_some() && files_skipped > 0) {
        let event = ChangeEvent {
            event_type: "mine_batch".to_owned(),
            occurred_at: now,
            entity_id: format!("mine_batch:{wing_str}"),
            actor: Some(identity),
            details_json: Some(
                json!({
                    "repo_id": body.repo_id,
                    "files_ingested": files_ingested,
                    "files_skipped": files_skipped,
                    "files_failed": files_failed,
                    "drawers_written": total_drawers_written,
                    "commit_hash": body.commit_hash,
                })
                .to_string(),
            ),
        };
        if let Some((_, replication_operation_key)) = replication_operation.as_ref() {
            state
                .storage
                .operational_store()
                    .append_event_if_absent_with_operation(
                        &event,
                        &replication_operation_key.to_string(),
                    )?;
        } else {
            state.storage.operational_store().append_event(&event)?;
        }
    }

    // Infrastructure failures remain retryable; validation failures are terminal per file.
    if body.replication.is_some() {
        for file in &mut file_results {
            if file.error.as_deref().is_some_and(|error| {
                matches!(
                    error,
                    "ingest metadata lookup failed"
                        | "embedding operation failed"
                        | "ingest storage operation failed"
                ) || error.contains("no embedding vector returned")
            }) {
                file.status = "retryable".to_owned();
            }
        }
    }
    let response = IngestBatchResponse { files: file_results, warnings };
    if let Some((_, replication_operation_key)) = replication_operation.as_ref() {
        if response.files.iter().all(|file| file.status != "retryable") {
            if response.files.iter().all(|file| file.status != "failed") {
                let receipt = state
                    .storage
                    .receipt_store()
                    .get_receipt(replication_operation_key)?
                    .expect("ingest receipt exists");
                if let Some(details) = receipt.details {
                    let previous: Vec<DrawerId> =
                        serde_json::from_value(details["previous_ids"].clone())
                            .map_err(agentpalace_storage::StorageError::from)?;
                    let source_key = details["source_key"].as_str().expect("stored source key");
                    let current = state
                        .storage
                        .operational_store()
                        .committed_drawer_ids_for_source_key(source_key)?;
                    let stale: Vec<_> =
                        previous.into_iter().filter(|id| !current.contains(id)).collect();
                    if !stale.is_empty() {
                        state.storage.drawer_store().delete_drawers(&stale).await?;
                    }
                }
            }
            state
                .storage
                .receipt_store()
                .complete_receipt(
                    replication_operation_key,
                    &json!(&response),
                )?;
        }
    }
    Ok(Json(response))
}

// ─── Coordination (issue #102 Stage 3) ─────────────────────────────────────────
//
// Server-side only: exposes the local `CoordinationStore` (tasks, messages,
// artifacts, results, audit events) over the existing federation HTTP surface
// and its scoped-token authorization layer. The client side (`RemoteApi`,
// `FederationRouter`, MCP routing) is Stage 4 — see
// docs/Coordination-Phase-3-Design.md.
//
// Wing authorization. A task's wing is the authorization key for every
// coordination route. Task creation gets its wing from the request body
// (Group A: enforced outright, 403 on mismatch — mirrors `route_drawers_add`).
// Every other route resolves the wing from the target record before
// authorizing: a message, artifact, or result reaches its wing through its
// `task_id`; claim/renew/transition act on the task directly. A caller who
// lacks access to that wing gets 404, not 403 (Group B — mirrors
// `route_drawers_get`), so the response can never be used as an existence
// oracle for a wing the caller cannot see; see `resolve_owning_task`. The
// event feed is an aggregate (Group C): it filters to visible wings rather
// than rejecting, exactly like `route_changes`/`route_rooms`, and — because
// `coordination_events.wing` is a mandatory column, always populated even for
// pre-Phase-3 rows (`UNSCOPED_WING`) — every event has a determinable wing, so
// "fail closed" here reduces to the ordinary `WingVisibility::contains` check
// with no separate wingless-event allowlist needed (contrast
// `change_event_visible`, which does need one for the generic changes feed).
// The inbox feed is treated the same way by extension, since it is equally
// cross-task/cross-wing in shape, even though the design note calls out only
// the event feed by name.
//
// Actor identity. Storage accepts a caller-supplied actor string, which is
// fine locally where the host runtime asserts it. Over HTTP the authenticated
// token identity is authoritative: every actor-shaped field on a coordination
// write DTO (`created_by`, `sender`, `worker`) is the caller's *claimed*
// name, and `resolve_coordination_actor` applies the same
// `{identity}:{claimed}` prefixing rule `route_drawers_add` uses for
// `added_by`. `recipient` on a message is not an actor field — it addresses a
// message to someone and does not itself assert who the caller is — so it is
// taken verbatim, matching local behaviour.
//
// The acknowledging `actor` on `POST /v1/coordination/messages/{id}/ack` is a
// special case of the same rule, not an exception to it: storage requires it
// to equal the message's `recipient` **exactly** (`ONLY_RECIPIENT_MAY_ACKNOWLEDGE`),
// and `recipient` is itself stored verbatim/unauthenticated (see above). Running
// the claimed ack actor through the identity-prefixing rule therefore made every
// federated acknowledgement fail unless the remote token's identity happened to
// equal the message's recipient, since `{identity}:{claimed}` can never equal a
// recipient stored without that prefix. `resolve_ack_actor` fixes this by using
// the claim verbatim only when it exactly matches the message's own recipient —
// proving you know the (unauthenticated) address a message was already sent to,
// which is no stronger a claim than the sender who chose that recipient string
// in the first place. Any other claimed value — one that is neither the caller's
// own identity nor the message's recipient — still goes through
// `resolve_coordination_actor`'s prefixing, so a caller can never cause an
// unrelated identity's bare name to be recorded or matched: it either gets
// prefixed (and then correctly fails the recipient-equality check), or it was
// already the recipient to begin with.
//
// Lease clocks. Expiry is evaluated entirely inside `CoordinationStore` using
// `OffsetDateTime::now_utc()` — this palace's own clock. No route here
// accepts or forwards a caller-supplied timestamp for a lease or expiry
// decision.

/// Resolves the task owning a coordination sub-resource and authorizes `op`
/// against its wing. On either a missing task or an invisible wing, returns
/// 404 built from `resource_label` (e.g. `"message {id}"`, not `"task
/// {task_id}"`), so the response can never distinguish "truly missing" from
/// "wing not visible" — see the module-level "Wing authorization" note. Used
/// both when `task_id` names the resource being requested directly (task
/// routes) and when it names the *owning* task of a message/artifact/result.
fn resolve_owning_task(
    coordination: &CoordinationStore,
    auth: &AuthIdentity,
    task_id: &str,
    op: Operation,
    resource_label: &str,
) -> Result<CoordinationTask, ServerError> {
    let mask = || ServerError::NotFound(format!("{resource_label} not found"));
    let task = coordination.get_task(task_id)?.ok_or_else(mask)?;
    // The diary hard-override applies unconditionally, exactly as it does for
    // drawer routes: `wing_agents` coordination stays local no matter what
    // the token is scoped to. A read is masked as 404 — indistinguishable
    // from "does not exist", matching every other invisible-wing case this
    // function handles. A write gets the explicit `DiaryNotFederated` 422
    // `route_drawers_add` already uses for the same content rule; a write is
    // not an existence-oracle risk the way a differently-coded read would be,
    // so there is no reason to mask it instead.
    if is_diary_wing_or_room(&task.wing, "") {
        return Err(if op == Operation::CoordinationRead {
            mask()
        } else {
            ServerError::DiaryNotFederated
        });
    }
    // Diary stays first; it is the stricter rule (no federation at all, ever).
    // `wing_unscoped` is the SQL backfill default for coordination rows that
    // predate wings — it has no real wing to authorize federation against
    // until the record is re-homed. Same read/write asymmetry as the diary
    // check above: a read is masked as 404 so it can't be used as an
    // existence oracle, a write or claim gets the explicit 422.
    if task.wing == UNSCOPED_WING {
        return Err(if op == Operation::CoordinationRead {
            mask()
        } else {
            ServerError::UnscopedNotFederated
        });
    }
    if !auth.allows_wing(op, &task.wing) {
        return Err(mask());
    }
    Ok(task)
}

/// Fixed, generic conflict body for an idempotent coordination write whose
/// *replayed* record fails re-authorization — see [`authorize_replay_wing`].
/// Deliberately names neither the wing nor any record content: the message
/// text is the entire disclosure surface here, so it must stay identical
/// regardless of what actually went wrong.
fn coordination_replay_conflict() -> ServerError {
    ServerError::CoordinationConflict {
        code: "idempotency_key_conflict",
        message: "idempotency key is already associated with a record this token cannot access"
            .to_owned(),
        expected_revision: None,
        actual_revision: None,
    }
}

/// Re-authorizes the *returned* record of an idempotent coordination write
/// (task create, message send, artifact put, result put) against its actual
/// owning `wing`.
///
/// Storage's `find_*_by_key` replay lookup is keyed on `(actor,
/// idempotency_key)` alone — it ignores whatever task/wing the replay
/// request named. So the record handed back can belong to a wing the caller
/// cannot access even though the pre-write check on the *requested* task
/// passed. This call closes that gap by checking the wing storage actually
/// used, after the fact.
///
/// An unauthorized wing here is reported as a 409 conflict via
/// [`coordination_replay_conflict`], never a 404: the idempotency key is
/// scoped to the caller's own identity, so acknowledging that the key
/// already exists discloses nothing about another tenant — but the record's
/// wing and content must not be disclosed, so the message stays fixed and
/// generic. This is not a 404 because, unlike a masked read, a create
/// request that reaches this point genuinely conflicts with prior state; see
/// the module-level "Wing authorization" note for why reads and writes are
/// coded differently.
fn authorize_replay_wing(auth: &AuthIdentity, wing: &str) -> Result<(), ServerError> {
    // `wing_unscoped` gets its own check here (rather than relying on
    // `resolve_owning_task`) because this function takes a bare wing string,
    // not a task: a replayed idempotent write whose stored record turns out
    // to be `wing_unscoped` never goes through `resolve_owning_task` at all.
    // Unlike an unauthorized wing which returns 409 conflict to avoid disclosing
    // the stored record's wing, `wing_unscoped` returns the typed 422
    // `UnscopedNotFederated` refusal so callers know the legacy task must be
    // re-homed.
    if wing == UNSCOPED_WING {
        return Err(ServerError::UnscopedNotFederated);
    }
    if is_diary_wing_or_room(wing, "") || !auth.allows_wing(Operation::CoordinationWrite, wing) {
        return Err(coordination_replay_conflict());
    }
    Ok(())
}

/// Looks up the wing of the task owning a just-written message, artifact, or
/// result, for [`authorize_replay_wing`]. Messages, artifacts, and results
/// carry no `wing` column of their own — see docs/Coordination.md — so this
/// re-resolves it from their mandatory `task_id`. The owning task is
/// guaranteed to exist by the foreign key `coordination.rs`'s schema
/// declares; a missing task here would mean that invariant broke, which
/// surfaces as an ordinary 500 rather than being silently swallowed.
fn owning_task_wing(
    coordination: &CoordinationStore,
    task_id: &str,
) -> Result<String, ServerError> {
    Ok(coordination
        .get_task(task_id)?
        .ok_or_else(|| {
            ServerError::Storage(agentpalace_storage::StorageError::Invariant(format!(
                "task `{task_id}` not found"
            )))
        })?
        .wing)
}

/// Resolves the actor to record for a coordination write. `claimed` is the
/// value the caller supplied for `created_by`/`sender`/`worker`/`actor` on the
/// wire; `identity` is the authenticated token name. See the module-level
/// "Actor identity" note and `route_drawers_add`'s identical `added_by` rule.
///
/// Rejects a `claimed` value containing `:` with 400: the `{identity}:{claim}`
/// encoding below is unambiguous only when neither half can itself contain
/// the delimiter. `identity` never needs the same check — `TokenRegistry`
/// already rejects a `:` in a token's configured `name` at load time, so it
/// cannot arrive here.
fn resolve_coordination_actor(
    identity: &str,
    claimed: &Option<String>,
) -> Result<String, ServerError> {
    match claimed {
        Some(claim) if claim != identity => {
            if claim.contains(':') {
                return Err(ServerError::InvalidParams(
                    "claimed actor must not contain `:`".to_owned(),
                ));
            }
            Ok(format!("{identity}:{claim}"))
        }
        _ => Ok(identity.to_owned()),
    }
}

/// Whether a fully qualified handoff target is reachable under this token.
/// Reuse actor resolution so changes to its encoding also apply to handoffs.
fn in_identity_namespace(identity: &str, candidate: &str) -> bool {
    if candidate == identity {
        return true;
    }
    let Some(claim) = candidate.strip_prefix(identity).and_then(|suffix| suffix.strip_prefix(':'))
    else {
        return false;
    };
    !claim.trim().is_empty()
        && resolve_coordination_actor(identity, &Some(claim.to_owned()))
            .is_ok_and(|resolved| resolved == candidate)
}

/// Resolves the acknowledging actor for `POST /v1/coordination/messages/{id}/ack`.
/// See the module-level "Actor identity" note for why this cannot reuse
/// [`resolve_coordination_actor`] unconditionally: storage requires the final
/// actor to equal `recipient` exactly, and `recipient` is stored verbatim, so
/// a claim that already *is* the recipient is used as-is. Any other claim —
/// including one that is simply the caller's own token identity — still goes
/// through the ordinary prefixing rule, so a claim naming an unrelated
/// identity can never be recorded bare.
fn resolve_ack_actor(
    identity: &str,
    claimed: &Option<String>,
    recipient: &str,
) -> Result<String, ServerError> {
    match claimed {
        Some(claim) if claim == recipient => Ok(claim.clone()),
        _ => resolve_coordination_actor(identity, claimed),
    }
}

/// Rejects an obviously out-of-range `lease_seconds` with a clean 400 before
/// the request ever reaches storage. `agentpalace-storage`'s `claim_task` and
/// `renew_lease` already reject a TTL that would overflow `OffsetDateTime`
/// arithmetic (`LEASE_DURATION_OUT_OF_RANGE`), but that guard alone still
/// requires storage to compute the failing addition; this route-level bound
/// rejects the request outright instead of depending on that lower layer.
fn validate_lease_seconds(seconds: i64) -> Result<(), ServerError> {
    if seconds <= 0 || seconds > MAX_LEASE_SECONDS {
        return Err(ServerError::InvalidParams(format!(
            "lease_seconds must be in 1..={MAX_LEASE_SECONDS}"
        )));
    }
    Ok(())
}

/// Classifies a `StorageError` from a coordination-store write into the right
/// HTTP shape. As of Phase 3 Stage 4 a stale revision is no longer part of
/// this function's job — `claim_task`/`renew_lease`/`transition_task` report
/// it as a typed `RevisionedWrite::Conflict`, handled directly by their route
/// handlers via `coordination_revision_conflict`. Everything this function
/// still sees is a genuine `StorageError`: either a lease/state/ownership
/// conflict `coordination.rs` raises as `StorageError::Invariant(String)`
/// built from one of its `pub const` message fragments, or some other error
/// entirely. The `pub const` coupling is compile-enforced, not textual: every
/// fragment matched below is re-exported from `agentpalace_storage::coordination`,
/// which builds its own error text from the same constant (see that module's
/// doc comment on them, and `error_messages_start_with_their_constants` in
/// its test module). Renaming or removing one of those constants is a
/// compile error here; rewording the text it holds moves both sides
/// together, because the text exists in exactly one place. Every branch
/// below corresponds to one specific message shape coordination.rs actually
/// emits; an `Invariant` this function does not recognise, or any
/// non-`Invariant` error, falls through to the ordinary `ServerError::Storage`
/// 500 mapping.
fn coordination_storage_error(err: agentpalace_storage::StorageError) -> ServerError {
    use agentpalace_storage::{
        EXECUTOR_AFFINITY_CONFLICT, INVALID_TRANSITION_PREFIX, LEASE_HAS_EXPIRED,
        LEASE_HELD_BY_ANOTHER_WORKER, NOT_FOUND_SUFFIX, ONLY_LEASE_OWNER_MAY_RENEW,
        ONLY_OWNER_MAY_TRANSITION, ONLY_RECIPIENT_MAY_ACKNOWLEDGE, TASK_HAS_EXPIRED,
        TERMINAL_TASK_CANNOT_BE_CLAIMED,
    };

    let agentpalace_storage::StorageError::Invariant(msg) = &err else {
        return ServerError::Storage(err);
    };
    // State/ownership/lease rules `coordination.rs` enforces once the
    // requested revision itself matched — a real conflict with the record's
    // current state, distinct from a stale revision, so it carries no
    // revision pair on the wire.
    const CONFLICT_PREFIXES: &[&str] = &[
        LEASE_HELD_BY_ANOTHER_WORKER,
        EXECUTOR_AFFINITY_CONFLICT,
        TERMINAL_TASK_CANNOT_BE_CLAIMED,
        TASK_HAS_EXPIRED,
        INVALID_TRANSITION_PREFIX,
        ONLY_OWNER_MAY_TRANSITION,
        ONLY_LEASE_OWNER_MAY_RENEW,
        LEASE_HAS_EXPIRED,
        ONLY_RECIPIENT_MAY_ACKNOWLEDGE,
    ];
    if CONFLICT_PREFIXES.iter().any(|prefix| msg.starts_with(prefix)) {
        return ServerError::CoordinationConflict {
            code: "coordination_conflict",
            message: msg.clone(),
            expected_revision: None,
            actual_revision: None,
        };
    }
    // Defensive: every route resolves its target task (and, for a
    // message/artifact/result write, the owning task) before calling into
    // storage, so `require_task`'s "not found" should never actually surface
    // here — this only guards the residual race where the row disappears
    // between that check and the write's own transaction. Matched against the
    // pinned `NOT_FOUND_SUFFIX` constant, not a bare `"not found"` literal, for the same reason
    // the conflict prefixes above are pinned: a rewording of the underlying message must be a
    // compile error here, not a silent reclassification of a 404 into a 400.
    if msg.contains(NOT_FOUND_SUFFIX) {
        return ServerError::NotFound(msg.clone());
    }
    // Everything else `coordination.rs` raises as `Invariant` is caller input
    // validation: empty actor, out-of-range idempotency key, oversized
    // title/description/payload/artifact content, or a non-positive lease
    // ttl.
    ServerError::InvalidParams(msg.clone())
}

/// Builds the `409 revision_conflict` response for a typed
/// `RevisionedWrite::Conflict` returned by `claim_task`/`renew_lease`/
/// `transition_task`. `actual_revision` is `None` only for the residual
/// lost-CAS-race case those methods guard defensively (the row changed
/// between the revision check and the write, inside the same transaction —
/// should not happen in practice); the response still carries
/// `expected_revision` so the caller knows what it asked for.
fn coordination_revision_conflict(
    expected_revision: i64,
    actual_revision: Option<i64>,
) -> ServerError {
    let message = match actual_revision {
        Some(actual) => format!("stale revision: expected {expected_revision}, current {actual}"),
        None => format!(
            "stale revision: expected {expected_revision}, but the record changed during the write"
        ),
    };
    ServerError::CoordinationConflict {
        code: "revision_conflict",
        message,
        expected_revision: Some(expected_revision),
        actual_revision,
    }
}

/// Encodes a `CoordinationCursor` as an opaque wire string: the bare event
/// sequence, which depends on no clock at all (see the coordination-DTO docs
/// in `agentpalace-federation`). `/v1/changes` uses its own `"cs1:{seq}"`
/// format via `encode_cursor`.
/// Clients must treat this as opaque and pass it back verbatim.
fn encode_coordination_cursor(cursor: CoordinationCursor) -> String {
    cursor.0.to_string()
}

/// Decodes a cursor encoded by [`encode_coordination_cursor`].
fn decode_coordination_cursor(s: &str) -> Result<CoordinationCursor, ServerError> {
    s.trim()
        .parse::<i64>()
        .map(CoordinationCursor)
        .map_err(|_| ServerError::InvalidParams(format!("invalid cursor `{s}`")))
}

/// Parses a full RFC 3339 timestamp (unlike `parse_date`, which only handles
/// the date part).
fn parse_rfc3339_datetime(s: &str) -> Result<OffsetDateTime, ServerError> {
    OffsetDateTime::parse(s, &Rfc3339)
        .map_err(|_| ServerError::InvalidParams(format!("invalid RFC 3339 timestamp `{s}`")))
}

fn wire_task_state(state: TaskState) -> CoordinationTaskState {
    match state {
        TaskState::Pending => CoordinationTaskState::Pending,
        TaskState::Running => CoordinationTaskState::Running,
        TaskState::InputRequired => CoordinationTaskState::InputRequired,
        TaskState::Completed => CoordinationTaskState::Completed,
        TaskState::Cancelled => CoordinationTaskState::Cancelled,
        TaskState::Failed => CoordinationTaskState::Failed,
        TaskState::Expired => CoordinationTaskState::Expired,
    }
}

fn storage_task_state(state: CoordinationTaskState) -> TaskState {
    match state {
        CoordinationTaskState::Pending => TaskState::Pending,
        CoordinationTaskState::Running => TaskState::Running,
        CoordinationTaskState::InputRequired => TaskState::InputRequired,
        CoordinationTaskState::Completed => TaskState::Completed,
        CoordinationTaskState::Cancelled => TaskState::Cancelled,
        CoordinationTaskState::Failed => TaskState::Failed,
        CoordinationTaskState::Expired => TaskState::Expired,
    }
}

fn task_to_dto(task: CoordinationTask) -> Result<CoordinationTaskDto, ServerError> {
    Ok(CoordinationTaskDto {
        task_id: task.task_id,
        title: task.title,
        description: task.description,
        state: wire_task_state(task.state),
        revision: task.revision,
        created_by: task.created_by,
        wing: task.wing,
        owner: task.owner,
        executor_affinity: task.executor_affinity,
        parent_id: task.parent_id,
        dependencies: task.dependencies,
        budget: task.budget,
        lease_expires_at: task.lease_expires_at.map(format_rfc3339).transpose()?,
        expires_at: task.expires_at.map(format_rfc3339).transpose()?,
        created_at: format_rfc3339(task.created_at)?,
        updated_at: format_rfc3339(task.updated_at)?,
        provenance: task.provenance.map(|value| serde_json::to_value(value.response())).transpose()?,
    })
}

fn message_to_dto(message: CoordinationMessage) -> Result<CoordinationMessageDto, ServerError> {
    Ok(CoordinationMessageDto {
        message_id: message.message_id,
        sequence: message.sequence,
        task_id: message.task_id,
        sender: message.sender,
        recipient: message.recipient,
        kind: message.kind,
        payload: message.payload,
        envelope_version: message.envelope_version,
        acknowledged_at: message.acknowledged_at.map(format_rfc3339).transpose()?,
        acknowledged_by: message.acknowledged_by,
        created_at: format_rfc3339(message.created_at)?,
        provenance: message.provenance.map(|value| serde_json::to_value(value.response())).transpose()?,
    })
}

fn artifact_to_dto(artifact: CoordinationArtifact) -> Result<CoordinationArtifactDto, ServerError> {
    Ok(CoordinationArtifactDto {
        artifact_id: artifact.artifact_id,
        task_id: artifact.task_id,
        created_by: artifact.created_by,
        role: artifact.role,
        media_type: artifact.media_type,
        content: artifact.content,
        content_hash: artifact.content_hash,
        created_at: format_rfc3339(artifact.created_at)?,
        provenance: artifact.provenance.map(|value| serde_json::to_value(value.response())).transpose()?,
    })
}

fn result_to_dto(result: CoordinationTaskResult) -> Result<CoordinationTaskResultDto, ServerError> {
    Ok(CoordinationTaskResultDto {
        result_id: result.result_id,
        task_id: result.task_id,
        created_by: result.created_by,
        payload: result.payload,
        created_at: format_rfc3339(result.created_at)?,
        provenance: result.provenance.map(|value| serde_json::to_value(value.response())).transpose()?,
    })
}

fn event_to_dto(event: CoordinationEvent) -> Result<CoordinationEventDto, ServerError> {
    Ok(CoordinationEventDto {
        sequence: event.sequence,
        event_id: event.event_id,
        entity_type: event.entity_type,
        entity_id: event.entity_id,
        task_id: event.task_id,
        wing: event.wing,
        event_type: event.event_type,
        actor: event.actor,
        from_state: event.from_state.map(wire_task_state),
        to_state: event.to_state.map(wire_task_state),
        revision: event.revision,
        details: event.details,
        occurred_at: format_rfc3339(event.occurred_at)?,
    })
}

// ─── Coordination: tasks ────────────────────────────────────────────────────

async fn route_coordination_task_create<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<NewTaskRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    // Group A: wing is required and body-derived, exactly like
    // `route_drawers_add` — but normalised via `WingId::normalized` (not the
    // strict `WingId::new` drawers use), because coordination wings support
    // short forms by design (Stage 1: `myproject` and `wing_myproject` are
    // the same wing) and `CoordinationStore::create_task` normalises the same
    // way internally. Authorizing against the normalised form is what keeps
    // this check and the actually-stored wing in agreement.
    let wing = WingId::normalized(&body.wing)?;
    // Reject diary-shaped writes before anything else, exactly like
    // `route_drawers_add`'s content rule: `wing_agents` coordination stays
    // local unconditionally, regardless of what the token is scoped to.
    if is_diary_wing_or_room(wing.as_str(), "") {
        return Err(ServerError::DiaryNotFederated);
    }
    // Same content rule as the diary check above, for the other reserved
    // wing: `wing_unscoped` is the SQL backfill default for coordination rows
    // that predate wings, and `CoordinationStore::create_task` already
    // refuses to create new tasks there (`StorageError::Invariant`). Catching
    // it here, before the call reaches storage, gives callers the typed 422
    // instead of letting storage's untyped invariant surface as a 500.
    if wing.as_str() == UNSCOPED_WING {
        return Err(ServerError::UnscopedNotFederated);
    }
    if !auth.0.allows_wing(Operation::CoordinationWrite, wing.as_str()) {
        return Err(ServerError::Forbidden);
    }
    // Authorize every referenced task *before* creation. Storage's own
    // `require_task` on each dependency/parent would otherwise let a token
    // that may only write `wing` probe for hidden ids in another wing: a
    // real id succeeds, a nonexistent one 404s, and that difference is an
    // existence oracle for wings this token cannot read. Masking an
    // unauthorized reference exactly as a missing one closes it.
    for dependency in &body.dependencies {
        resolve_owning_task(
            &state.coordination,
            &auth.0,
            dependency,
            Operation::CoordinationRead,
            &format!("task {dependency}"),
        )?;
    }
    if let Some(parent) = &body.parent_id {
        resolve_owning_task(
            &state.coordination,
            &auth.0,
            parent,
            Operation::CoordinationRead,
            &format!("task {parent}"),
        )?;
    }
    let created_by = resolve_coordination_actor(&auth.0.0, &body.created_by)?;
    let expires_at = body.expires_at.as_deref().map(parse_rfc3339_datetime).transpose()?;
    let input = NewTask {
        title: body.title,
        description: body.description,
        created_by,
        wing: wing.as_str().to_owned(),
        idempotency_key: body.idempotency_key,
        parent_id: body.parent_id,
        dependencies: body.dependencies,
        budget: body.budget,
        expires_at,
    };
    let provenance = domain_provenance(state.storage.palace_id(), &auth.0)?;
    let task = state
        .coordination
        .create_task_with_provenance(&input, Some(&provenance))
        .map_err(coordination_storage_error)?;
    // An idempotency-key replay returns whatever task storage originally
    // created for `(created_by, idempotency_key)`, regardless of the wing
    // this request named — re-authorize the wing storage actually used.
    authorize_replay_wing(&auth.0, &task.wing)?;
    Ok(Json(task_to_dto(task)?))
}

async fn route_coordination_task_get<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let task = resolve_owning_task(
        &state.coordination,
        &auth.0,
        &id,
        Operation::CoordinationRead,
        &format!("task {id}"),
    )?;
    Ok(Json(task_to_dto(task)?))
}

async fn route_coordination_task_claim<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Json(body): Json<TaskLeaseRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &id,
        Operation::CoordinationClaim,
        &format!("task {id}"),
    )?;
    validate_lease_seconds(body.lease_seconds)?;
    let worker = resolve_coordination_actor(&auth.0.0, &body.worker)?;
    let expected_revision = body.expected_revision;
    let write = state
        .coordination
        .claim_task(&id, &worker, expected_revision, time::Duration::seconds(body.lease_seconds))
        .map_err(coordination_storage_error)?;
    match write {
        RevisionedWrite::Applied(task) => Ok(Json(task_to_dto(task)?)),
        RevisionedWrite::Conflict { actual_revision } => {
            Err(coordination_revision_conflict(expected_revision, actual_revision))
        }
    }
}

async fn route_coordination_task_renew<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Json(body): Json<TaskLeaseRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &id,
        Operation::CoordinationClaim,
        &format!("task {id}"),
    )?;
    validate_lease_seconds(body.lease_seconds)?;
    let worker = resolve_coordination_actor(&auth.0.0, &body.worker)?;
    let expected_revision = body.expected_revision;
    let write = state
        .coordination
        .renew_lease(&id, &worker, expected_revision, time::Duration::seconds(body.lease_seconds))
        .map_err(coordination_storage_error)?;
    match write {
        RevisionedWrite::Applied(task) => Ok(Json(task_to_dto(task)?)),
        RevisionedWrite::Conflict { actual_revision } => {
            Err(coordination_revision_conflict(expected_revision, actual_revision))
        }
    }
}

async fn route_coordination_task_transition<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Json(body): Json<TransitionTaskRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &id,
        Operation::CoordinationClaim,
        &format!("task {id}"),
    )?;
    let actor = resolve_coordination_actor(&auth.0.0, &body.actor)?;
    // A remote token may assign only identities in its own namespace. Cross-token
    // and local-worker handoffs require a separately authorized receiving workflow.
    if let Some(executor) = body
        .details
        .as_ref()
        .and_then(|details| details.get("checkpoint_handoff"))
        .and_then(|handoff| handoff.get("executor"))
        .and_then(Value::as_str)
    {
        let identity = auth.0.0.as_str();
        if !in_identity_namespace(identity, executor) {
            return Err(ServerError::InvalidParams(format!(
                "checkpoint_handoff.executor must be {identity} or {identity}:<worker> in the authenticated namespace",
            )));
        }
    }
    let expected_revision = body.expected_revision;
    let write = state
        .coordination
        .transition_task(
            &id,
            &actor,
            expected_revision,
            storage_task_state(body.state),
            body.details,
        )
        .map_err(coordination_storage_error)?;
    match write {
        RevisionedWrite::Applied(task) => Ok(Json(task_to_dto(task)?)),
        RevisionedWrite::Conflict { actual_revision } => {
            Err(coordination_revision_conflict(expected_revision, actual_revision))
        }
    }
}

// ─── Coordination: messages ─────────────────────────────────────────────────

async fn route_coordination_message_send<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<NewMessageRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &body.task_id,
        Operation::CoordinationWrite,
        &format!("task {}", body.task_id),
    )?;
    let sender = resolve_coordination_actor(&auth.0.0, &body.sender)?;
    let input = NewMessage {
        task_id: body.task_id,
        sender,
        recipient: body.recipient,
        kind: body.kind,
        payload: body.payload,
        idempotency_key: body.idempotency_key,
        envelope_version: body.envelope_version,
    };
    let provenance = domain_provenance(state.storage.palace_id(), &auth.0)?;
    let message = state
        .coordination
        .send_message_with_provenance(&input, Some(&provenance))
        .map_err(coordination_storage_error)?;
    // An idempotency-key replay returns whatever message storage originally
    // created for `(sender, idempotency_key)`, on whatever task that was —
    // possibly not `body.task_id`. Re-authorize the wing storage actually
    // used.
    authorize_replay_wing(&auth.0, &owning_task_wing(&state.coordination, &message.task_id)?)?;
    Ok(Json(message_to_dto(message)?))
}

async fn route_coordination_message_get<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let message = state
        .coordination
        .get_message(&id)?
        .ok_or_else(|| ServerError::NotFound(format!("message {id} not found")))?;
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &message.task_id,
        Operation::CoordinationRead,
        &format!("message {id}"),
    )?;
    Ok(Json(message_to_dto(message)?))
}

async fn route_coordination_message_ack<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Json(body): Json<AckMessageRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let message = state
        .coordination
        .get_message(&id)?
        .ok_or_else(|| ServerError::NotFound(format!("message {id} not found")))?;
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &message.task_id,
        Operation::CoordinationWrite,
        &format!("message {id}"),
    )?;
    let actor = resolve_ack_actor(&auth.0.0, &body.actor, &message.recipient)?;
    let acknowledged =
        state.coordination.acknowledge_message(&id, &actor).map_err(coordination_storage_error)?;
    Ok(Json(message_to_dto(acknowledged)?))
}

async fn route_coordination_inbox<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Query(params): Query<InboxQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let limit = params.limit.unwrap_or(DEFAULT_PAGE_LIMIT).max(1).min(MAX_PAGE_LIMIT);
    let cursor = params.cursor.as_deref().map(decode_coordination_cursor).transpose()?;

    if let Some(wing_raw) = &params.wing {
        let wing = WingId::normalized(wing_raw)?;
        // Group C, not Group A: the inbox is an aggregate feed spanning many
        // tasks/wings even with an explicit wing filter — mirrors
        // `route_rooms`'s handling of its optional `?wing=`, not
        // `route_drawers_list`/`route_drawers_search`'s. A mismatched wing
        // filters to an empty page rather than 403. All rows returned by a
        // wing-filtered storage query share that one wing, so a single
        // visibility check covers the whole page. The diary hard-override
        // (`wing_agents` never federates) is folded into the same check:
        // an explicit filter of `wing_agents` is indistinguishable from one
        // the token simply cannot see.
        if is_diary_wing_or_room(wing.as_str(), "")
            || !auth.0.allows_wing(Operation::CoordinationRead, wing.as_str())
        {
            return Ok(Json(InboxPageResponse { messages: Vec::new(), next_cursor: None }));
        }
        let page = state
            .coordination
            .inbox(
                &params.recipient,
                cursor,
                Some(wing.as_str()),
                limit,
                params.unacknowledged_only,
                // The wing above is already confirmed visible and non-diary by the check just
                // above, so no further restriction is needed here; `Federated(None)` still
                // carries the diary exclusion, which is redundant in this branch but keeps every
                // federation call site going through the same "always excludes diary" path.
                CoordinationVisibility::Federated(None),
            )
            .map_err(coordination_storage_error)?;
        let messages =
            page.messages.into_iter().map(message_to_dto).collect::<Result<Vec<_>, _>>()?;
        return Ok(Json(InboxPageResponse {
            messages,
            next_cursor: page.next_cursor.map(encode_coordination_cursor),
        }));
    }

    // No wing filter: cross-wing. Visibility (including the diary
    // hard-override) is now enforced inside the storage query itself via
    // `CoordinationVisibility`, so `next_cursor` is computed only over rows
    // this caller may see — an invisible row can no longer influence it,
    // which was the vulnerability this replaced. That also means the
    // over-fetch/post-filter loop that used to live here (tracking
    // `last_examined_sequence` to avoid resuming past an unexamined
    // visible message — see `coordination_inbox_cursor_does_not_skip_the_second_visible_message`)
    // is no longer needed: storage's own `has_more`/cursor boundary is
    // already computed over the filtered set, so "examined everything" and
    // "storage's page boundary" always agree now.
    let scope = CoordinationReadScope::resolve(&auth.0);
    let page = state
        .coordination
        .inbox(
            &params.recipient,
            cursor,
            None,
            limit,
            params.unacknowledged_only,
            scope.visibility(),
        )
        .map_err(coordination_storage_error)?;
    let messages = page.messages.into_iter().map(message_to_dto).collect::<Result<Vec<_>, _>>()?;
    let next_cursor = page.next_cursor.map(encode_coordination_cursor);
    Ok(Json(InboxPageResponse { messages, next_cursor }))
}

// ─── Coordination: artifacts ────────────────────────────────────────────────

async fn route_coordination_artifact_put<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<NewArtifactRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &body.task_id,
        Operation::CoordinationWrite,
        &format!("task {}", body.task_id),
    )?;
    let created_by = resolve_coordination_actor(&auth.0.0, &body.created_by)?;
    let input = NewArtifact {
        task_id: body.task_id,
        created_by,
        role: body.role,
        media_type: body.media_type,
        content: body.content,
        idempotency_key: body.idempotency_key,
    };
    let provenance = domain_provenance(state.storage.palace_id(), &auth.0)?;
    let artifact = state
        .coordination
        .put_artifact_with_provenance(&input, Some(&provenance))
        .map_err(coordination_storage_error)?;
    // See the identical note in `route_coordination_message_send`: a replay
    // can return an artifact belonging to a different, unauthorized wing.
    authorize_replay_wing(&auth.0, &owning_task_wing(&state.coordination, &artifact.task_id)?)?;
    Ok(Json(artifact_to_dto(artifact)?))
}

async fn route_coordination_artifact_get<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let artifact = state
        .coordination
        .get_artifact(&id)?
        .ok_or_else(|| ServerError::NotFound(format!("artifact {id} not found")))?;
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &artifact.task_id,
        Operation::CoordinationRead,
        &format!("artifact {id}"),
    )?;
    Ok(Json(artifact_to_dto(artifact)?))
}

// ─── Coordination: results ──────────────────────────────────────────────────

async fn route_coordination_result_put<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Json(body): Json<NewTaskResultRequest>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &body.task_id,
        Operation::CoordinationWrite,
        &format!("task {}", body.task_id),
    )?;
    let created_by = resolve_coordination_actor(&auth.0.0, &body.created_by)?;
    let input = NewTaskResult {
        task_id: body.task_id,
        created_by,
        payload: body.payload,
        idempotency_key: body.idempotency_key,
    };
    let provenance = domain_provenance(state.storage.palace_id(), &auth.0)?;
    let result = state
        .coordination
        .put_result_with_provenance(&input, Some(&provenance))
        .map_err(coordination_storage_error)?;
    // See the identical note in `route_coordination_message_send`: a replay
    // can return a result belonging to a different, unauthorized wing.
    authorize_replay_wing(&auth.0, &owning_task_wing(&state.coordination, &result.task_id)?)?;
    Ok(Json(result_to_dto(result)?))
}

async fn route_coordination_result_get<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let result = state
        .coordination
        .get_result(&id)?
        .ok_or_else(|| ServerError::NotFound(format!("result {id} not found")))?;
    resolve_owning_task(
        &state.coordination,
        &auth.0,
        &result.task_id,
        Operation::CoordinationRead,
        &format!("result {id}"),
    )?;
    Ok(Json(result_to_dto(result)?))
}

// ─── Coordination: events ───────────────────────────────────────────────────

async fn route_coordination_tasks<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Query(params): Query<agentpalace_federation::CoordinationTasksQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    // Unfiltered reads are allowed, exactly as for events; SQL scopes the visible rows.
    let scope = CoordinationReadScope::resolve(&auth.0);
    let cursor = params.cursor.as_deref().map(decode_coordination_cursor).transpose()?;
    if cursor.is_some_and(|c| c.0 < 0) {
        return Err(ServerError::InvalidParams("negative task cursor".into()));
    }
    let filter = agentpalace_storage::TaskListFilter {
        wing: params.wing,
        state: params
            .state
            .as_deref()
            .map(agentpalace_storage::TaskState::parse)
            .transpose()
            .map_err(coordination_storage_error)?,
        owner: params.owner,
        created_by: params.created_by,
        parent_id: params.parent_id,
    };
    let page = state
        .coordination
        .tasks(
            cursor,
            &filter,
            params.limit.unwrap_or(50),
            params.byte_budget.unwrap_or(agentpalace_storage::TASK_LIST_PAGE_BYTES),
            scope.visibility(),
        )
        .map_err(coordination_storage_error)?;
    Ok(Json(page))
}

async fn route_coordination_events<P>(
    State(state): State<Arc<ServerState<P>>>,
    auth: axum::extract::Extension<AuthIdentity>,
    Query(params): Query<CoordinationEventsQuery>,
) -> Result<impl IntoResponse, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let limit = params.limit.unwrap_or(DEFAULT_PAGE_LIMIT).max(1).min(MAX_PAGE_LIMIT);
    let cursor = params.cursor.as_deref().map(decode_coordination_cursor).transpose()?;
    let wing = params.wing.as_deref().map(WingId::normalized).transpose()?;

    // Group C, matching `route_changes`/`route_rooms`: require read (enforced
    // by the per-route gate before this handler runs), then filter to the
    // wings the token can see rather than reject — including when an
    // explicit `wing` filter is given but not visible, which yields an empty
    // page, not 403. See the module-level "Wing authorization" note for why
    // this never needs a wingless-event allowlist the way `/v1/changes` does.
    //
    // The filter (including the diary hard-override) is enforced inside the
    // storage query itself via `CoordinationVisibility`, not by filtering the
    // already-`LIMIT`-bounded result afterwards: a post-fetch filter still
    // lets `next_cursor` — derived from unfiltered rows — leak the existence
    // and volume of records in wings this caller cannot see. Pushing `wing IN
    // (...)` (and the diary exclusion) into the query, mirroring
    // `route_drawers_list`'s `DrawerFilter::wings`, means an invisible row
    // never reaches the LIMIT/cursor computation in the first place. An
    // explicit `?wing=` naming an invisible or diary wing still yields an
    // empty page here, not a 403 or an error: it intersects with an empty (or
    // excluded) set and the query simply returns nothing.
    let scope = CoordinationReadScope::resolve(&auth.0);

    let page = state.coordination.events(
        cursor,
        params.task_id.as_deref(),
        wing.as_ref().map(WingId::as_str),
        limit,
        scope.visibility(),
    )?;
    let next_cursor = page.next_cursor.map(encode_coordination_cursor);
    let events = page.events.into_iter().map(event_to_dto).collect::<Result<Vec<_>, _>>()?;
    Ok(Json(CoordinationEventsResponse { events, next_cursor }))
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Returns `true` when the wing or room identifies diary content that must not
/// be exposed via the federation API.
fn is_diary_wing_or_room(wing: &str, room: &str) -> bool {
    wing == SHARED_AGENT_DIARY_WING || room == DIARY_ROOM
}

/// Reads a mapped checkout file only when the resolved path remains under the
/// mapped checkout root.
fn read_checkout_file_for_locator(root: &FsPath, relative_path: &str) -> Result<Vec<u8>, String> {
    let root = root.canonicalize().map_err(|_| "checkout root is not readable".to_owned())?;
    let path = root
        .join(relative_path)
        .canonicalize()
        .map_err(|_| "checkout file is not readable".to_owned())?;
    if !path.starts_with(&root) {
        return Err("checkout file escapes configured root".to_owned());
    }
    std::fs::read(path).map_err(|_| "checkout file is not readable".to_owned())
}

/// Returns `Some(error)` when `relative_path` is not a safe repo-relative path
/// for batch ingest. The path is later joined onto the server's checkout root
/// during locator resolution, so absolute paths, drive letters, backslashes,
/// traversal, VCS metadata, and secret env files must all be rejected.
fn invalid_ingest_relative_path(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some("relative_path must not be empty".to_owned());
    }
    if path.starts_with('/') || path.contains('\\') || path.contains(':') {
        return Some(format!("relative_path `{path}` must be a forward-slash repo-relative path"));
    }
    if path.split('/').any(|segment| {
        let lower = segment.to_ascii_lowercase();
        segment.is_empty()
            || segment == "."
            || segment == ".."
            || lower == ".git"
            || lower == ".hg"
            || lower == ".svn"
            || lower == ".env"
            || lower.starts_with(".env.")
    }) {
        return Some(format!(
            "relative_path `{path}` must not contain empty, traversal, VCS, or .env segments"
        ));
    }
    None
}

/// Returns `true` when the change event is diary-related and should be
/// filtered from the changes feed.
fn is_diary_change_event(event: &ChangeEvent) -> bool {
    if event.event_type == "diary_written" {
        return true;
    }
    // Check details_json for diary wing/room mentions
    if let Some(details) = &event.details_json {
        if let Ok(value) = serde_json::from_str::<Value>(details) {
            let wing = value.get("wing").and_then(Value::as_str).unwrap_or("");
            let room = value.get("room").and_then(Value::as_str).unwrap_or("");
            if is_diary_wing_or_room(wing, room) {
                return true;
            }
        }
    }
    false
}

/// Best-effort wing extraction for `route_changes`'s Group C scope filtering.
///
/// Only a subset of change-log event types carry wing information: drawer
/// writes/deletes record it in `details_json.wing`, and mined-batch events
/// record it as the `mine_batch:{wing}` prefix of `entity_id` (parseable
/// safely because a `WingId` never contains `:`). Event types with no wing
/// concept at all return `None` here — see [`WINGLESS_EVENT_TYPES`] and
/// [`change_event_visible`] for how `None` is handled; this function only
/// extracts, it does not decide visibility.
fn change_event_wing(event: &ChangeEvent) -> Option<String> {
    if let Some(wing) = event.entity_id.strip_prefix("mine_batch:") {
        return Some(wing.to_owned());
    }
    let details = event.details_json.as_deref()?;
    let value: Value = serde_json::from_str(details).ok()?;
    value.get("wing").and_then(Value::as_str).map(str::to_owned)
}

/// Change-log event types with no wing concept at all — palace-level or
/// agent-level, never wing-scoped anywhere else in the system. These are the
/// only event types allowed to stay visible to a scoped token when
/// [`change_event_wing`] cannot determine a wing, matching the same
/// entity-scoped-not-wing-scoped rationale the Group D KG routes use (see
/// `route_kg_query` and friends).
///
/// This list must stay in sync with every event type actually written via
/// `append_event`/`log_change` across the workspace that does not carry a
/// wing. Adding a new wingless event type elsewhere means adding it here too;
/// forgetting to would make it wrongly disappear from a scoped token's feed,
/// which is the safe direction to fail in — see `change_event_visible`.
const WINGLESS_EVENT_TYPES: &[&str] = &[
    "kg_fact_added",
    "kg_fact_invalidated",
    "identity_updated",
    "lineage_set",
    "lineage_migration_recorded",
    "self_observation_proposed",
    "self_observation_reviewed",
];

/// Whether `event` is visible to a token with the given `visibility`, for
/// `route_changes`'s Group C filtering.
///
/// Fails **closed**: when [`change_event_wing`] cannot determine a wing, the
/// event is hidden from a scoped token unless its `event_type` is on
/// [`WINGLESS_EVENT_TYPES`]. An unrestricted token (`WingVisibility::All` —
/// absent `scopes`, or a scope entry granting `read` on `"*"`) still sees
/// everything regardless, so grandfathering is unaffected.
///
/// This matters because not every writer of `drawer_deleted` events records a
/// wing (older events, and some remote-fallback paths in `agentpalace-mcp`,
/// have no local record of it to record), and because `entity_id` alone can
/// leak a wing in plaintext — drawer ids built by `mined_drawer_id`
/// (`crates/agentpalace-core/src/hash.rs`) embed `{wing}/{room}/...` directly.
/// Defaulting an unrecognised shape to "visible" would hand a scoped token
/// exactly the cross-wing leak scoping exists to prevent, so the default here
/// is the opposite of `change_event_wing`'s old (and wrong) fail-open
/// behaviour.
fn change_event_visible(event: &ChangeEvent, visibility: &WingVisibility) -> bool {
    match change_event_wing(event) {
        Some(wing) => visibility.contains(&wing),
        None => {
            matches!(visibility, WingVisibility::All)
                || WINGLESS_EVENT_TYPES.contains(&event.event_type.as_str())
        }
    }
}

/// Converts a storage `ChangeEvent` to the federation wire DTO.
fn change_event_to_dto(event: ChangeEvent) -> Result<ChangeEventDto, ServerError> {
    let details = event.details_json.as_deref().map(serde_json::from_str::<Value>).transpose()?;
    Ok(ChangeEventDto {
        event_type: event.event_type,
        occurred_at: format_rfc3339(event.occurred_at)?,
        entity_id: event.entity_id,
        actor: event.actor,
        details,
    })
}

/// Prefix of the commit-sequence change cursor, `"cs1:{seq}"`. It cannot be
/// mistaken for the legacy `"{rfc3339}|{rowid}"` form: an RFC 3339 timestamp
/// starts with a digit and the legacy form always contains `|`.
const CHANGE_CURSOR_PREFIX: &str = "cs1:";

/// A `/v1/changes` cursor as decoded from the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodedChangeCursor {
    /// Current format: a commit-sequence position.
    Seq(ChangeCursor),
    /// Legacy `"{rfc3339}|{rowid}"` cursor from a server that paged by
    /// `occurred_at`. Only its timestamp is used, as a `since` bound; its rowid
    /// is not trusted as a sequence position.
    Legacy(OffsetDateTime),
}

/// Encodes a `ChangeCursor` as `"cs1:{seq}"`.
fn encode_cursor(cursor: ChangeCursor) -> String {
    format!("{CHANGE_CURSOR_PREFIX}{}", cursor.seq)
}

/// Decodes a cursor encoded by [`encode_cursor`], or a legacy
/// `"{rfc3339}|{rowid}"` cursor.
fn decode_cursor(s: &str) -> Result<DecodedChangeCursor, ServerError> {
    if let Some(seq_part) = s.strip_prefix(CHANGE_CURSOR_PREFIX) {
        let seq = seq_part
            .parse::<i64>()
            .ok()
            .filter(|seq| *seq >= 0)
            .ok_or_else(|| ServerError::InvalidParams(format!("invalid cursor `{s}`")))?;
        return Ok(DecodedChangeCursor::Seq(ChangeCursor { seq }));
    }
    // Legacy form. Split on the LAST '|' so RFC3339 strings (which never
    // contain '|') are safe.
    let pos = s.rfind('|').ok_or_else(|| {
        ServerError::InvalidParams(format!(
            "invalid cursor `{s}`; pass back a `next_cursor` or `resume_cursor` unchanged"
        ))
    })?;
    let ts_part = &s[..pos];
    let rowid_part = &s[pos + 1..];
    let occurred_at = OffsetDateTime::parse(ts_part, &Rfc3339).map_err(|_| {
        ServerError::InvalidParams(format!(
            "invalid cursor timestamp `{ts_part}`; expected RFC 3339"
        ))
    })?;
    rowid_part
        .parse::<i64>()
        .map_err(|_| ServerError::InvalidParams(format!("invalid cursor rowid `{rowid_part}`")))?;
    Ok(DecodedChangeCursor::Legacy(occurred_at))
}

/// Serialises `DrawerRecord` to JSON, stripping the embedding vector.
fn drawer_record_to_json_no_embedding(drawer: &DrawerRecord) -> Value {
    drawer_record_to_json_with_stale(drawer, false)
}

fn drawer_record_to_json_with_stale(drawer: &DrawerRecord, stale: bool) -> Value {
    let mut v = json!({
        "id": drawer.id.as_str(),
        "wing": drawer.wing.as_str(),
        "room": drawer.room.as_str(),
        "hall": drawer.hall,
        "date": drawer.date.map(format_date),
        "source_file": drawer.source_file,
        "chunk_index": drawer.chunk_index,
        "ingest_mode": drawer.ingest_mode,
        "added_by": drawer.added_by,
        "filed_at": format_rfc3339(drawer.filed_at).ok(),
        "content": drawer.content,
        "content_hash": drawer.content_hash,
        "provenance": drawer.provenance.as_ref().map(|value| value.response()),
    });
    if stale {
        v["stale"] = json!(true);
    }
    v
}

/// Performs a semantic duplicate search and returns a JSON array of matches.
async fn find_duplicates<P>(
    state: &ServerState<P>,
    content: &str,
    threshold: f32,
    wing: Option<&str>,
    source_file: Option<&str>,
) -> Result<Vec<Value>, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let query = SearchQuery {
        text: content.to_owned(),
        wing: None,
        room: None,
        limit: DUPLICATE_SEARCH_LIMIT,
        profile: state.config.embedding_profile,
        view: None,
        freshness: None,
    };
    let results = {
        let mut search = state.search.lock().await;
        search.search_semantic(state.storage.drawer_store(), &query).await?
    };
    // Same classifier as the MCP path, so local and remote verdicts agree.
    let incoming_hash = hash_text(content);
    let incoming = IncomingDrawer {
        content,
        content_hash: &incoming_hash,
        wing,
        source_file,
        now: OffsetDateTime::now_utc(),
    };
    let mut matches = Vec::new();
    for r in results.into_iter().filter(|r| r.score >= threshold) {
        // Series identity needs the full stored source path, not the base name.
        let full_source = match &r.drawer_id {
            Some(id) => state.storage.drawer_store().get_drawer(id).await?.map(|d| d.source_file),
            None => None,
        };
        let relation = classify_duplicate(
            &incoming,
            &DuplicateCandidate {
                content: &r.content,
                content_hash: r.content_hash.as_deref().unwrap_or_default(),
                wing: r.wing.as_str(),
                source_file: full_source.as_deref().unwrap_or_default(),
                filed_at: r.filed_at,
            },
        );
        let snippet = if r.content.chars().count() > 200 {
            format!("{}...", r.content.chars().take(200).collect::<String>())
        } else {
            r.content.clone()
        };
        let mut entry = json!({
            "id": r.drawer_id,
            "wing": r.wing,
            "room": r.room,
            "similarity": r.score,
            "content": snippet,
            "content_hash": r.content_hash,
            "relation": relation.as_str(),
        });
        if let Some(reason) = relation.reason() {
            entry["reason"] = json!(reason);
        }
        if let Some(filed_at) =
            r.filed_at.and_then(|value| value.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok())
        {
            entry["filed_at"] = json!(filed_at);
        }
        if let Some(mut provenance) = r.provenance.clone() {
            provenance.apply_local_palace_id(state.storage.palace_id());
            entry["provenance"] = provenance.to_value();
        }
        matches.push(entry);
    }
    Ok(matches)
}

/// Classified duplicate matches for an add, split into `(blocking, series)`.
///
/// Matches in diary rooms or in wings the caller cannot read are dropped first,
/// because the 409 itself would disclose them. A forced near-duplicate is in
/// neither list. `exclude_id` leaves out one drawer (the add being recovered).
async fn classified_add_matches<P>(
    state: &ServerState<P>,
    identity: &AuthIdentity,
    content: &str,
    wing: &str,
    source_file: Option<&str>,
    allow_near_duplicate: bool,
    exclude_id: Option<&str>,
) -> Result<(Vec<Value>, Vec<Value>), ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let visibility = identity.visible_wings(Operation::Read);
    let matches = find_duplicates(
        state,
        content,
        DEFAULT_DUPLICATE_THRESHOLD,
        Some(wing),
        source_file.filter(|source| !source.is_empty()),
    )
    .await?;
    Ok(matches
        .into_iter()
        .filter(|m| exclude_id.is_none_or(|id| m.get("id").and_then(Value::as_str) != Some(id)))
        .filter(|m| {
            let dup_wing = m.get("wing").and_then(Value::as_str).unwrap_or("");
            let dup_room = m.get("room").and_then(Value::as_str).unwrap_or("");
            !is_diary_wing_or_room(dup_wing, dup_room) && visibility.contains(dup_wing)
        })
        .filter(|m| {
            duplicate_relation_blocks(m, allow_near_duplicate)
                || m.get("relation").and_then(Value::as_str) == Some("series_update")
        })
        .partition(|m| duplicate_relation_blocks(m, allow_near_duplicate)))
}

fn duplicate_relation_blocks(entry: &Value, allow_near_duplicate: bool) -> bool {
    relation_blocks(entry.get("relation").and_then(Value::as_str), allow_near_duplicate)
}

/// Builds a `DrawerRecord` by computing an embedding for `content`.
async fn build_drawer_record<P>(
    state: &ServerState<P>,
    id: DrawerId,
    wing: WingId,
    room: RoomId,
    source_file: String,
    added_by: String,
    ingest_mode: String,
    content: String,
    filed_at: OffsetDateTime,
) -> Result<DrawerRecord, ServerError>
where
    P: EmbeddingProvider + Send + Sync + 'static,
{
    let request = EmbeddingRequest::new(vec![content.clone()])?;
    let response = {
        let mut search = state.search.lock().await;
        search.provider_mut().embed(&request)?
    };
    let embedding = response.vectors().first().cloned().ok_or_else(|| {
        ServerError::Embeddings(agentpalace_embeddings::EmbeddingError::ProviderContract(
            "provider returned no vector for single-drawer ingest".to_owned(),
        ))
    })?;
    Ok(DrawerRecord {
        id,
        wing,
        room,
        hall: None,
        date: None,
        source_file,
        chunk_index: 0,
        ingest_mode,
        extract_mode: None,
        added_by,
        filed_at,
        importance: None,
        emotional_weight: None,
        weight: None,
        content: content.clone(),
        content_hash: hash_text(&content),
        embedding,
        locator: None,
        view_metadata: None,
        provenance: None,
    })
}

/// Generates a deterministic drawer identifier from its components.
fn generated_drawer_id(
    prefix: &str,
    wing: &str,
    room: &str,
    content: &str,
    now: OffsetDateTime,
) -> Result<DrawerId, ServerError> {
    let mut hasher = Hasher::new();
    hasher.update(content.as_bytes());
    hasher.update(now.unix_timestamp_nanos().to_string().as_bytes());
    let suffix = hasher.finalize().to_hex().chars().take(16).collect::<String>();
    DrawerId::new(format!("{prefix}_{wing}_{room}_{suffix}")).map_err(ServerError::Id)
}

/// Builds the add-drawer success response shared by the live apply path and the idempotent replay
/// path, so both wire the identical shape.
fn add_drawer_response(drawer_id: &str, wing: &str, room: &str) -> AddDrawerResponse {
    AddDrawerResponse {
        success: true,
        drawer_id: Some(drawer_id.to_owned()),
        wing: Some(wing.to_owned()),
        room: Some(room.to_owned()),
        similar: Vec::new(),
    }
}

/// Computes the BLAKE3 hex hash of a text string.
fn hash_text(content: &str) -> String {
    agentpalace_core::hash_text(content)
}

/// Canonical request hash for an idempotent mutation receipt.
///
/// Hashes exactly the fields that determine a mutation's effect, so two requests that would
/// produce different effects can never collide on the same `operation_id`. `serde_json::Map`
/// (without the `preserve_order` feature) sorts keys lexicographically, keeping the serialised
/// form — and therefore the hash — deterministic for identical requests.
fn mutation_request_hash(fields: &[(&str, serde_json::Value)]) -> String {
    let mut object = serde_json::Map::new();
    for (key, value) in fields {
        object.insert((*key).to_owned(), value.clone());
    }
    let canonical = serde_json::to_string(&serde_json::Value::Object(object)).unwrap_or_default();
    agentpalace_core::hash_text(&canonical)
}

/// Canonical KG label used as the stable target identity for a triple.
///
/// Mirrors `agentpalace-graph`'s private `canonicalize_label` so effect-inspection can compare
/// against stored predicates without reaching into graph internals. See the identical mirror in
/// `infer_entity_kind`.
fn canonical_kg_label(value: &str) -> String {
    let mut normalized = String::new();
    let mut last_was_sep = false;
    for ch in value.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
            last_was_sep = false;
        } else if !last_was_sep {
            normalized.push('_');
            last_was_sep = true;
        }
    }
    normalized.trim_matches('_').to_owned()
}

/// Stable target identity for a KG mutation receipt: a fixed-length namespaced hash of the
/// canonicalised triple (`kg:<blake3-hex>`).
///
/// Using a fixed-length hash guarantees `target_id` stays within storage length bounds even when
/// the subject, predicate, or object are arbitrarily long strings.
fn canonical_kg_triple(subject: &str, predicate: &str, object: &str) -> String {
    let canonical = format!(
        "{} → {} → {}",
        canonical_kg_label(subject),
        canonical_kg_label(predicate),
        canonical_kg_label(object)
    );
    format!("kg:{}", hash_text(&canonical))
}

/// Formats an `OffsetDateTime` as RFC 3339.
fn format_rfc3339(dt: OffsetDateTime) -> Result<String, ServerError> {
    dt.format(&Rfc3339).map_err(|err| ServerError::InvalidParams(err.to_string()))
}

/// Formats a `Date` as `YYYY-MM-DD`.
fn format_date(date: Date) -> String {
    date.format(&time::macros::format_description!("[year]-[month]-[day]"))
        .unwrap_or_else(|_| date.to_string())
}

/// Validates a free-form KG field before it is passed to the graph store.
fn validate_kg_field(name: &str, value: &str) -> Result<(), ServerError> {
    if value.len() > MAX_KG_FIELD_BYTES {
        return Err(ServerError::InvalidParams(format!(
            "{name} must be at most {MAX_KG_FIELD_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Parses a `YYYY-MM-DD` date string.
fn parse_date(s: &str) -> Result<Date, ServerError> {
    // Try RFC3339 first (take date part)
    if let Ok(dt) = OffsetDateTime::parse(s, &Rfc3339) {
        return Ok(dt.date());
    }
    Date::parse(s, &time::macros::format_description!("[year]-[month]-[day]"))
        .map_err(|_| ServerError::InvalidParams(format!("invalid date `{s}`; expected YYYY-MM-DD")))
}

/// Parses the KG traversal direction string.
fn parse_direction(s: &str) -> Result<QueryDirection, ServerError> {
    match s {
        "outgoing" => Ok(QueryDirection::Outgoing),
        "incoming" => Ok(QueryDirection::Incoming),
        "both" => Ok(QueryDirection::Both),
        other => Err(ServerError::InvalidParams(format!(
            "invalid direction `{other}`; expected outgoing, incoming, or both"
        ))),
    }
}

/// Infers the KG entity kind heuristically from a name string.
///
/// Mirrors the logic in `agentpalace-mcp`.
fn infer_entity_kind(name: &str) -> EntityKind {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return EntityKind::Unknown;
    }
    if name.chars().any(|ch| ch.is_ascii_digit()) {
        return EntityKind::Concept;
    }
    let tokens = trimmed
        .split(|ch: char| ch.is_whitespace() || ch == '-')
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    if tokens.len() >= 2
        && tokens.iter().all(|token| {
            let mut chars = token.chars();
            let Some(first) = chars.next() else { return false };
            first.is_ascii_uppercase() && chars.all(|ch| ch.is_ascii_lowercase() || ch == '\'')
        })
    {
        return EntityKind::Person;
    }
    if tokens.len() == 1 && trimmed.chars().all(|ch| ch.is_ascii_uppercase()) {
        return EntityKind::Concept;
    }
    EntityKind::Unknown
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt;
    use agentpalace_config::{
        FederationRuntimeConfig, LowCpuRuntimeConfig, MaintenanceRuntimeConfig, ServerRuntimeConfig,
    };
    use agentpalace_core::EmbeddingProfile;
    use agentpalace_embeddings::DeterministicStubProvider;
    use serde_json::Value;
    use tempfile::TempDir;
    use tower::ServiceExt;

    // ─── Test harness ─────────────────────────────────────────────────────────

    const ALICE_TOKEN: &str = "alice-secret-token";
    const BOB_TOKEN: &str = "bob-secret-token";
    const OWNER_ALICE_TOKEN: &str = "owner-alice-secret-token";
    const OWNER_BOB_TOKEN: &str = "owner-bob-secret-token";
    const BAD_TOKEN: &str = "bad-token-xyz";
    // Scoped-token fixtures (issue #102 Stage 2). `alice` above stays
    // unrestricted (no `scopes` field) and is the grandfathering baseline;
    // these add the scope shapes the authorization tests below need.
    /// Scoped to `wing_alpha` only, with every operation used by the routes
    /// that exist in Stage 2 (`coordination_*` excluded — no routes yet).
    const SCOPED_ALPHA_TOKEN: &str = "scoped-alpha-secret-token";
    /// Scoped to `wing_alpha` only, `read` alone — for wrong-operation checks.
    const READONLY_ALPHA_TOKEN: &str = "readonly-alpha-secret-token";
    /// Explicit `"scopes": []` — a deliberate lockout, distinct from a token
    /// with no `scopes` field at all.
    const LOCKED_TOKEN: &str = "locked-secret-token";
    /// Scoped to `"*"` (every wing), `read` only.
    const WILDCARD_TOKEN: &str = "wildcard-secret-token";
    /// Scoped to the short-form wing name `"myproject"`, which normalizes to
    /// `wing_myproject` at load time.
    const SHORT_WING_TOKEN: &str = "short-wing-secret-token";
    /// Scoped to the already-prefixed, mixed-case wing id `"wing_MyProject"`
    /// verbatim — proves `normalize_scope_wing` keeps a valid fully-qualified
    /// wing id as-is instead of lowercasing it via `WingId::normalized`.
    const UPPERCASE_WING_TOKEN: &str = "uppercase-wing-secret-token";
    /// Scoped to the unprefixed wing id `"project_gamma"` verbatim — proves
    /// `normalize_scope_wing` keeps an unprefixed-but-valid entry as a
    /// matchable alias instead of only its `wing_`-prefixed normalized form.
    const UNPREFIXED_WING_TOKEN: &str = "unprefixed-wing-secret-token";
    // Coordination-token fixtures (issue #102 Stage 3).
    /// Scoped to `wing_alpha` only, with all three coordination operations —
    /// the full-access worker token used by the lifecycle tests and as the
    /// "cannot see wing_beta" side of the 404-masking tests.
    const COORD_ALPHA_TOKEN: &str = "coord-alpha-secret-token";
    /// Scoped to `wing_alpha` only, `coordination_write` alone (no
    /// `coordination_claim`) — proves a writer can create a task but not
    /// claim it.
    const COORD_WRITE_ONLY_TOKEN: &str = "coord-write-only-secret-token";
    /// Scoped to `wing_alpha` only, `coordination_claim` alone (no
    /// `coordination_write`) — proves the one-way implication (issue #102
    /// Stage 7): a claim grant reaches every write route, but a token with
    /// only `coordination_read` alongside it still gets nowhere near a write.
    const COORD_CLAIM_ONLY_TOKEN: &str = "coord-claim-only-secret-token";
    /// Scoped to `"*"` (every wing) with all three coordination operations —
    /// used only by the idempotency-replay-narrowing test, which rewrites
    /// this token's scope on disk mid-test (mirroring
    /// `hot_reload_picks_up_scope_change`) to narrow it to `wing_alpha`
    /// after it has already created a task elsewhere.
    const COORD_WIDE_TOKEN: &str = "coord-wide-secret-token";

    fn restrict_token_file(path: &std::path::Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let metadata = std::fs::metadata(path).unwrap();
            let mut permissions = metadata.permissions();
            permissions.set_mode(if metadata.is_dir() { 0o700 } else { 0o600 });
            std::fs::set_permissions(path, permissions).unwrap();
        }

        #[cfg(not(unix))]
        {
            let _ = path;
        }
    }

    struct Harness {
        router: Router,
        state: Arc<ServerState<DeterministicStubProvider>>,
        _tempdir: TempDir,
    }

    async fn make_harness() -> Harness {
        make_harness_with_maintenance(true).await
    }

    async fn make_harness_with_maintenance(maintenance_enabled: bool) -> Harness {
        make_harness_with_maintenance_config(maintenance_enabled, true).await
    }

    async fn make_harness_with_maintenance_config(
        maintenance_enabled: bool,
        background_maintenance_enabled: bool,
    ) -> Harness {
        let tempdir = TempDir::new().unwrap();
        let palace_path = tempdir.path().join("palace");

        // Write token file
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(&token_file, serde_json::to_string(&default_tokens_json()).unwrap())
            .unwrap();
        restrict_token_file(&token_file);

        let config = AgentPalaceConfig {
            schema_version: 1,
            collection_name: "agentpalace_drawers".to_owned(),
            palace_path,
            embedding_profile: EmbeddingProfile::Balanced,
            low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
            server: ServerRuntimeConfig {
                bind: "127.0.0.1:8765".parse().unwrap(),
                token_file: tempdir.path().join("tokens.json"),
                checkouts: std::collections::BTreeMap::new(),
            },
            federation: FederationRuntimeConfig::default(),
            maintenance: MaintenanceRuntimeConfig {
                enabled: maintenance_enabled,
                background_enabled: background_maintenance_enabled,
                ..MaintenanceRuntimeConfig::defaults()
            },
            search: agentpalace_config::SearchRuntimeConfig::defaults(),
        };
        let tokens = TokenRegistry::load(token_file).unwrap();
        let provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
        let (router, state) = build_router(config, provider, tokens).await.unwrap();
        Harness { router, state, _tempdir: tempdir }
    }

    /// The token-file fixture shared by every test in this module (extended
    /// in Stage 2 with scoped entries — see the constants above). Factored
    /// out so the hot-reload test can rewrite just one token's scopes on disk
    /// without hand-duplicating the rest of the fixture.
    fn default_tokens_json() -> Value {
        serde_json::json!([
            {"token": ALICE_TOKEN, "name": "alice", "enabled": true},
            {"token": BOB_TOKEN, "name": "bob", "enabled": false},
            {
                "token": OWNER_ALICE_TOKEN, "name": "shared-agent", "enabled": true,
                "owner": {
                    "id": "usr_01J8Y_OWNER_ALICE00000000001",
                    "issuer": "https://accounts.google.com",
                    "subject": "subject_owner_alice",
                    "email_at_write": "owner-alice@example.com"
                }
            },
            {
                "token": OWNER_BOB_TOKEN, "name": "shared-agent", "enabled": true,
                "owner": {
                    "id": "usr_01J8Y_OWNER_BOB00000000002",
                    "issuer": "https://accounts.google.com",
                    "subject": "subject_owner_bob",
                    "email_at_write": "owner-bob@example.com"
                }
            },
            {
                "token": SCOPED_ALPHA_TOKEN, "name": "scoped_alpha", "enabled": true,
                "scopes": [{
                    "wings": ["wing_alpha"],
                    "operations": ["read", "write", "delete", "ingest"],
                }],
            },
            {
                "token": READONLY_ALPHA_TOKEN, "name": "readonly_alpha", "enabled": true,
                "scopes": [{"wings": ["wing_alpha"], "operations": ["read"]}],
            },
            {"token": LOCKED_TOKEN, "name": "locked", "enabled": true, "scopes": []},
            {
                "token": WILDCARD_TOKEN, "name": "wildcard", "enabled": true,
                "scopes": [{"wings": ["*"], "operations": ["read"]}],
            },
            {
                "token": SHORT_WING_TOKEN, "name": "short_wing", "enabled": true,
                "scopes": [{"wings": ["myproject"], "operations": ["read", "write"]}],
            },
            {
                "token": UPPERCASE_WING_TOKEN, "name": "uppercase_wing", "enabled": true,
                "scopes": [{"wings": ["wing_MyProject"], "operations": ["read", "write"]}],
            },
            {
                "token": UNPREFIXED_WING_TOKEN, "name": "unprefixed_wing", "enabled": true,
                "scopes": [{"wings": ["project_gamma"], "operations": ["read", "write"]}],
            },
            {
                "token": COORD_ALPHA_TOKEN, "name": "coord_alpha", "enabled": true,
                "scopes": [{
                    "wings": ["wing_alpha"],
                    "operations": ["coordination_read", "coordination_write", "coordination_claim"],
                }],
            },
            {
                "token": COORD_WRITE_ONLY_TOKEN, "name": "coord_write_only", "enabled": true,
                "scopes": [{"wings": ["wing_alpha"], "operations": ["coordination_write"]}],
            },
            {
                "token": COORD_CLAIM_ONLY_TOKEN, "name": "coord_claim_only", "enabled": true,
                "scopes": [{"wings": ["wing_alpha"], "operations": ["coordination_claim"]}],
            },
            {
                "token": COORD_WIDE_TOKEN, "name": "coord_wide", "enabled": true,
                "scopes": [{
                    "wings": ["*"],
                    "operations": ["coordination_read", "coordination_write", "coordination_claim"],
                }],
            },
        ])
    }

    /// Helper: build a JSON request with bearer auth.
    fn authed_json_request(method: Method, uri: &str, token: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    /// Helper: build a GET request with bearer auth.
    fn authed_get(uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    /// Collect response body as JSON.
    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    // ─── 1. Health ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn health_no_token_returns_200() {
        let harness = make_harness().await;
        let request =
            Request::builder().method(Method::GET).uri("/v1/health").body(Body::empty()).unwrap();
        let response = harness.router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["status"], "ok");
    }

    // ─── 2. Info auth ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn head_routes_preserve_get_auth_and_strip_response_bodies() {
        let harness = make_harness().await;
        for (path, token, expected) in [
            ("/v1/health", None, StatusCode::OK),
            ("/v1/info", None, StatusCode::UNAUTHORIZED),
            ("/v1/info", Some(ALICE_TOKEN), StatusCode::OK),
            ("/v1/kg/stats", Some(ALICE_TOKEN), StatusCode::OK),
            ("/v1/kg/stats", Some(LOCKED_TOKEN), StatusCode::FORBIDDEN),
        ] {
            for method in [Method::GET, Method::HEAD] {
                let mut request = Request::builder().method(method.clone()).uri(path);
                if let Some(token) = token {
                    request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
                }
                let response = harness
                    .router
                    .clone()
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), expected, "{method} {path}");
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                if method == Method::HEAD {
                    assert!(bytes.is_empty(), "HEAD {path} must have no response body");
                } else {
                    assert!(!bytes.is_empty(), "GET {path} must retain its response body");
                }
            }
        }
    }

    #[tokio::test]
    async fn info_without_token_returns_401() {
        let harness = make_harness().await;
        let request =
            Request::builder().method(Method::GET).uri("/v1/info").body(Body::empty()).unwrap();
        let response = harness.router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn info_with_bad_token_returns_401() {
        let harness = make_harness().await;
        let response = harness.router.oneshot(authed_get("/v1/info", BAD_TOKEN)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn info_with_disabled_bob_token_returns_401() {
        let harness = make_harness().await;
        let response = harness.router.oneshot(authed_get("/v1/info", BOB_TOKEN)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn info_with_alice_token_returns_federation_api_version_1() {
        let harness = make_harness().await;
        let response = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["federation_api_version"], 1u32);
    }

    #[test]
    fn token_registry_rejects_enabled_empty_token() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": "", "name": "empty", "enabled": true},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let err = TokenRegistry::load(token_file).unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    // Finding #3 regression: a misspelled `scopes` key must not silently
    // grant an unrestricted token. Absent `scopes` means unrestricted (see
    // `TokenEntry::scopes`), so without `deny_unknown_fields` a typo like
    // `"scope"` would be dropped by serde as an unrecognised field, leaving
    // `scopes` absent and the token unrestricted — the opposite of what an
    // operator writing a scoped-token entry intended. The error must also
    // name the offending field so an operator can actually find the typo.

    #[test]
    fn token_file_rejects_misspelled_scopes_key() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "typo-secret-token", "name": "typo", "enabled": true,
                    // Misspelled: should be "scopes". Absent-`scopes` means
                    // unrestricted, so this must be a load error, not a
                    // silently-unrestricted token.
                    "scope": [{"wings": ["wing_alpha"], "operations": ["read"]}],
                },
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let err = TokenRegistry::load(token_file).expect_err(
            "a misspelled `scopes` key must fail the token file load, not silently grant an \
             unrestricted token",
        );
        assert!(
            err.to_string().contains("scope"),
            "the load error must name the offending unrecognised field: {err}"
        );
    }

    #[test]
    fn token_file_accepts_correctly_spelled_scopes_key() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "spelled-right-secret-token", "name": "spelled_right", "enabled": true,
                    "scopes": [{"wings": ["wing_alpha"], "operations": ["read"]}],
                },
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let registry = TokenRegistry::load(token_file)
            .expect("a correctly-spelled `scopes` key must still load");
        let identity = registry
            .authenticate("spelled-right-secret-token")
            .expect("the token from a successfully-loaded file must authenticate");
        assert_eq!(identity.name(), "spelled_right");
        assert!(identity.allows_wing(Operation::Read, "wing_alpha"));
        assert!(!identity.allows_wing(Operation::Read, "wing_beta"), "scope must stay restrictive");
    }

    // ─── Owner metadata on token entries (Issue #160) ─────────────────────────

    fn owner_rotation_entries() -> Value {
        json!([
            {
                "token": "old-secret", "name": "old_name", "enabled": true,
                "owner": {"id": "usr_alice", "issuer": "issuer_a", "subject": "subject_a",
                          "email_at_write": "old@example.com"}
            },
            {
                "token": "new-secret", "name": "new_name", "enabled": true,
                "owner": {"id": "usr_alice", "issuer": "issuer_a", "subject": "subject_a",
                          "email_at_write": "new@example.com"}
            }
        ])
    }

    #[test]
    fn owner_rotation_preserves_scoped_keys_and_allows_distinct_bindings() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        let mut entries = owner_rotation_entries();
        // Subjects are namespaced by issuer; different subjects are independent.
        for (issuer, subject, id) in [
            ("issuer_b", "subject_a", "usr_bob"),
            ("issuer_a", "subject_b", "usr_carol"),
        ] {
            let mut other = entries[0].clone();
            other["token"] = json!(id);
            other["owner"]["issuer"] = json!(issuer);
            other["owner"]["subject"] = json!(subject);
            other["owner"]["id"] = json!(id);
            entries.as_array_mut().unwrap().push(other);
        }
        std::fs::write(&token_file, serde_json::to_vec(&entries).unwrap()).unwrap();
        restrict_token_file(&token_file);
        let registry = TokenRegistry::load(token_file).unwrap();
        let old = registry.authenticate("old-secret").unwrap();
        let new = registry.authenticate("new-secret").unwrap();
        assert_eq!(old.owner_id(), new.owner_id());
        assert_eq!(old.owner_scoped_key("retry").unwrap(), new.owner_scoped_key("retry").unwrap());
        assert_ne!(old.email_at_write(), new.email_at_write());
        assert_eq!(
            registry.authenticate("usr_bob").unwrap().owner_id().unwrap().as_str(),
            "usr_bob"
        );
        assert_eq!(
            registry.authenticate("usr_carol").unwrap().owner_id().unwrap().as_str(),
            "usr_carol"
        );
    }

    #[test]
    fn owner_rotation_rejects_conflicting_ids_in_either_order() {
        for enabled in [true, false] {
            for reversed in [true, false] {
                let tempdir = TempDir::new().unwrap();
                let token_file = tempdir.path().join("tokens.json");
                let mut entries = owner_rotation_entries();
                entries[1]["owner"]["id"] = json!("usr_other");
                entries[1]["enabled"] = json!(enabled);
                if reversed {
                    entries.as_array_mut().unwrap().reverse();
                }
                std::fs::write(&token_file, serde_json::to_vec(&entries).unwrap()).unwrap();
                restrict_token_file(&token_file);
                let err = TokenRegistry::load(token_file).unwrap_err();
                assert!(err.to_string().contains("conflicting owner IDs"), "{err}");
            }
        }
    }

    #[test]
    fn owner_rotation_conflicting_reload_fails_closed_and_recovers() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        let mut entries = owner_rotation_entries();
        std::fs::write(&token_file, serde_json::to_vec(&entries).unwrap()).unwrap();
        restrict_token_file(&token_file);
        let registry = TokenRegistry::load(token_file.clone()).unwrap();
        assert!(registry.authenticate("old-secret").is_some());
        assert!(registry.authenticate("new-secret").is_some());
        std::thread::sleep(std::time::Duration::from_millis(1100));
        entries[1]["owner"]["id"] = json!("usr_other");
        std::fs::write(&token_file, serde_json::to_vec(&entries).unwrap()).unwrap();
        assert!(registry.authenticate("old-secret").is_none());
        assert!(registry.authenticate("new-secret").is_none());
        std::thread::sleep(std::time::Duration::from_millis(1100));
        entries[1]["owner"]["id"] = json!("usr_alice");
        std::fs::write(&token_file, serde_json::to_vec(&entries).unwrap()).unwrap();
        let old = registry.authenticate("old-secret").unwrap();
        let new = registry.authenticate("new-secret").unwrap();
        assert_eq!(old.owner_scoped_key("retry").unwrap(), new.owner_scoped_key("retry").unwrap());
    }

    #[test]
    fn token_file_accepts_valid_owner_metadata() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "owner-secret-token",
                    "name": "tester",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "104928190283019283019",
                        "email_at_write": "tester@example.com"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let registry = TokenRegistry::load(token_file).expect("valid owner metadata must load");
        let identity = registry
            .authenticate("owner-secret-token")
            .expect("token with owner metadata must authenticate");

        assert_eq!(identity.name(), "tester");
        assert!(identity.has_owner());
        assert!(identity.owner().is_some());
        let owner = identity.owner().unwrap();
        assert_eq!(owner.id.as_str(), "usr_01J8Y000000000000000000000");
        assert_eq!(owner.issuer.as_str(), "https://accounts.google.com");
        assert_eq!(owner.subject.as_str(), "104928190283019283019");
        assert_eq!(owner.email_at_write.as_str(), "tester@example.com");

        assert_eq!(
            identity.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y000000000000000000000")
        );

        let owner_identity = identity.owner_identity();
        assert!(owner_identity.is_authenticated());
        assert!(!owner_identity.is_unknown());
        assert_eq!(
            owner_identity.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y000000000000000000000")
        );
    }

    #[test]
    fn token_file_accepts_valid_owner_metadata_with_explicit_status() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "owner-status-token",
                    "name": "tester_status",
                    "enabled": true,
                    "owner": {
                        "status": "authenticated",
                        "id": "usr_01J8Y000000000000000000001",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub-12345",
                        "email_at_write": "status@example.com"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let registry = TokenRegistry::load(token_file).expect("valid explicit-status owner must load");
        let identity = registry
            .authenticate("owner-status-token")
            .expect("token with explicit status must authenticate");
        assert_eq!(identity.name(), "tester_status");
        assert!(identity.has_owner());
        assert_eq!(
            identity.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y000000000000000000001")
        );
    }

    #[test]
    fn token_file_omitted_or_null_owner_retains_legacy_behavior() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "omitted-owner-token",
                    "name": "omitted_user",
                    "enabled": true
                },
                {
                    "token": "null-owner-token",
                    "name": "null_user",
                    "enabled": true,
                    "owner": null
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let registry = TokenRegistry::load(token_file).expect("omitted/null owner tokens must load");

        // Omitted owner
        let omitted = registry
            .authenticate("omitted-owner-token")
            .expect("omitted owner token must authenticate");
        assert_eq!(omitted.name(), "omitted_user");
        assert!(!omitted.has_owner());
        assert!(omitted.owner().is_none());
        assert_eq!(omitted.owner_id(), None);
        assert_eq!(omitted.owner_identity(), OwnerIdentity::Unknown);

        // Explicit null owner
        let nulled = registry
            .authenticate("null-owner-token")
            .expect("null owner token must authenticate");
        assert_eq!(nulled.name(), "null_user");
        assert!(!nulled.has_owner());
        assert!(nulled.owner().is_none());
        assert_eq!(nulled.owner_id(), None);
        assert_eq!(nulled.owner_identity(), OwnerIdentity::Unknown);
    }

    #[test]
    fn token_file_rejects_misspelled_owner_key_at_entry_level() {
        let bad_keys = ["ownr", "owners", "owner_metadata", "owner_id"];
        for bad_key in bad_keys {
            let tempdir = TempDir::new().unwrap();
            let token_file = tempdir.path().join("tokens.json");
            let mut obj = serde_json::Map::new();
            obj.insert("token".to_string(), serde_json::json!("tok"));
            obj.insert("name".to_string(), serde_json::json!("tester"));
            obj.insert("enabled".to_string(), serde_json::json!(true));
            obj.insert(
                bad_key.to_string(),
                serde_json::json!({
                    "id": "usr_01J8Y000000000000000000000",
                    "issuer": "https://accounts.google.com",
                    "subject": "104928190283019283019",
                    "email_at_write": "tester@example.com"
                }),
            );
            std::fs::write(
                &token_file,
                serde_json::to_string(&vec![serde_json::Value::Object(obj)]).unwrap(),
            )
            .unwrap();
            restrict_token_file(&token_file);

            let err = TokenRegistry::load(token_file).expect_err(&format!(
                "misspelled key `{bad_key}` at entry level must fail to load"
            ));
            assert!(
                err.to_string().contains(bad_key),
                "error should name unknown field `{bad_key}`: {err}"
            );
        }
    }

    #[test]
    fn token_file_rejects_unknown_fields_inside_owner_metadata() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok",
                    "name": "tester",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "104928190283019283019",
                        "email_at_write": "tester@example.com",
                        "unexpected_role": "admin"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let err = TokenRegistry::load(token_file)
            .expect_err("unknown field inside owner metadata must fail load");
        assert!(
            err.to_string().contains("unexpected_role"),
            "error should name unknown field `unexpected_role`: {err}"
        );
    }

    #[test]
    fn token_file_rejects_misspelled_fields_inside_owner_metadata() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok",
                    "name": "tester",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "104928190283019283019",
                        "email": "tester@example.com"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let err = TokenRegistry::load(token_file)
            .expect_err("misspelled field `email` inside owner metadata must fail load");
        assert!(
            err.to_string().contains("email"),
            "error should name offending field: {err}"
        );
    }

    #[test]
    fn token_file_rejects_malformed_owner_fields() {
        let malformed_owners = [
            // Empty ID
            serde_json::json!({
                "id": "",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Reserved sentinel ID 'unknown'
            serde_json::json!({
                "id": "unknown",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Reserved sentinel ID 'legacy'
            serde_json::json!({
                "id": "legacy",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Reserved sentinel ID 'none'
            serde_json::json!({
                "id": "none",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Reserved sentinel ID 'null'
            serde_json::json!({
                "id": "null",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Empty issuer
            serde_json::json!({
                "id": "usr_01J8Y000000000000000000000",
                "issuer": "",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Empty subject
            serde_json::json!({
                "id": "usr_01J8Y000000000000000000000",
                "issuer": "https://accounts.google.com",
                "subject": "",
                "email_at_write": "test@example.com"
            }),
            // Invalid email
            serde_json::json!({
                "id": "usr_01J8Y000000000000000000000",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "notanemail"
            }),
            // Explicit null status
            serde_json::json!({
                "status": null,
                "id": "usr_01J8Y000000000000000000000",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Invalid status
            serde_json::json!({
                "status": "google",
                "id": "usr_01J8Y000000000000000000000",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
            // Contradictory ownership status: an authenticated owner object
            // cannot declare itself unknown while carrying authenticated
            // fields. This must not be interpreted as legacy ownership.
            serde_json::json!({
                "status": "unknown",
                "id": "usr_01J8Y000000000000000000000",
                "issuer": "https://accounts.google.com",
                "subject": "sub1",
                "email_at_write": "test@example.com"
            }),
        ];

        for (idx, malformed) in malformed_owners.iter().enumerate() {
            let tempdir = TempDir::new().unwrap();
            let token_file = tempdir.path().join("tokens.json");
            std::fs::write(
                &token_file,
                serde_json::to_string(&serde_json::json!([
                    {
                        "token": "tok",
                        "name": "tester",
                        "enabled": true,
                        "owner": malformed
                    }
                ]))
                .unwrap(),
            )
            .unwrap();
            restrict_token_file(&token_file);

            let res = TokenRegistry::load(token_file);
            assert!(
                res.is_err(),
                "case {idx} with malformed owner {malformed:?} must fail load, got: {res:?}"
            );
        }
    }

    #[test]
    fn token_file_rejects_non_object_owner_values() {
        // `owner: null` is the one intentional non-object representation. Any
        // other scalar/array value is malformed and must not downgrade a
        // configured token to an unauthenticated legacy token.
        for malformed in [
            serde_json::json!("unknown"),
            serde_json::json!(42),
            serde_json::json!([]),
        ] {
            let tempdir = TempDir::new().unwrap();
            let token_file = tempdir.path().join("tokens.json");
            std::fs::write(
                &token_file,
                serde_json::to_string(&serde_json::json!([{
                    "token": "tok",
                    "name": "tester",
                    "enabled": true,
                    "owner": malformed
                }]))
                .unwrap(),
            )
            .unwrap();
            restrict_token_file(&token_file);

            assert!(
                TokenRegistry::load(token_file).is_err(),
                "non-null owner value {malformed:?} must fail closed"
            );
        }
    }

    #[test]
    fn token_reload_with_malformed_or_unknown_owner_fails_closed() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");

        // 1. Initial valid file with owner metadata
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok_reload",
                    "name": "reloader",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub_initial",
                        "email_at_write": "initial@example.com"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let registry = TokenRegistry::load(token_file.clone()).unwrap();
        let id1 = registry.authenticate("tok_reload").expect("initial auth must succeed");
        assert_eq!(
            id1.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y000000000000000000000")
        );

        // 2. Modify file with unknown field inside owner -> must fail closed on reload
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok_reload",
                    "name": "reloader",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub_initial",
                        "email_at_write": "initial@example.com",
                        "unknown_attr": 42
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();

        assert!(
            registry.authenticate("tok_reload").is_none(),
            "hot reload with unknown owner field must disable all tokens (fail closed)"
        );

        // 3. Fix file with valid updated owner
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok_reload",
                    "name": "reloader",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub_fixed",
                        "email_at_write": "fixed@example.com"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();

        let id3 = registry.authenticate("tok_reload").expect("auth after fix must succeed");
        assert_eq!(
            id3.owner().unwrap().email_at_write.as_str(),
            "fixed@example.com"
        );
    }

    #[test]
    fn token_reload_with_misspelled_owner_key_fails_closed() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");

        // 1. Initial valid file
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok_reload_key",
                    "name": "reloader_key",
                    "enabled": true
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let registry = TokenRegistry::load(token_file.clone()).unwrap();
        assert!(registry.authenticate("tok_reload_key").is_some());

        // 2. Modify with typo "ownr"
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok_reload_key",
                    "name": "reloader_key",
                    "enabled": true,
                    "ownr": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub",
                        "email_at_write": "test@example.com"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();

        assert!(
            registry.authenticate("tok_reload_key").is_none(),
            "hot reload with misspelled `ownr` must disable all tokens (fail closed)"
        );

        // 3. Fix with correctly spelled "owner"
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok_reload_key",
                    "name": "reloader_key",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub",
                        "email_at_write": "test@example.com"
                    }
                }
            ]))
            .unwrap(),
        )
        .unwrap();

        let id = registry.authenticate("tok_reload_key").expect("auth after fix must succeed");
        assert!(id.has_owner());
    }

    #[tokio::test]
    async fn auth_middleware_propagates_owner_identity_to_extensions() {
        let tempdir = TempDir::new().unwrap();
        let palace_path = tempdir.path().join("palace");
        let token_file = tempdir.path().join("tokens.json");

        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "authed-owner-token",
                    "name": "alice_with_owner",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y000000000000000000000",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub_middleware",
                        "email_at_write": "alice@example.com"
                    }
                },
                {
                    "token": "static-no-owner-token",
                    "name": "static_user",
                    "enabled": true
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let config = AgentPalaceConfig {
            schema_version: 1,
            collection_name: "agentpalace_drawers".to_owned(),
            palace_path,
            embedding_profile: EmbeddingProfile::Balanced,
            low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
            server: ServerRuntimeConfig {
                bind: "127.0.0.1:8765".parse().unwrap(),
                token_file: token_file.clone(),
                checkouts: std::collections::BTreeMap::new(),
            },
            federation: FederationRuntimeConfig::default(),
            maintenance: MaintenanceRuntimeConfig::defaults(),
            search: agentpalace_config::SearchRuntimeConfig::defaults(),
        };

        let tokens = TokenRegistry::load(token_file).unwrap();
        let provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
        let (router, state) = build_router(config, provider, tokens).await.unwrap();

        async fn test_inspect_extensions_handler(
            axum::extract::Extension(direct_owner_identity): axum::extract::Extension<OwnerIdentity>,
            direct_owner_metadata: Option<axum::extract::Extension<OwnerMetadata>>,
            extracted: AuthenticatedOwnerContext,
            auth: AuthIdentity,
        ) -> Json<serde_json::Value> {
            // Assert that axum's built-in Extension extractor matches the first-class extractors
            assert_eq!(direct_owner_identity, *extracted.owner_identity());
            assert_eq!(
                direct_owner_metadata.as_ref().map(|m| &m.0),
                extracted.owner()
            );
            assert_eq!(extracted.auth_identity().name(), auth.name());
            assert_eq!(extracted.name(), auth.name());
            // The middleware must insert one coherent ownership snapshot: every
            // owner/provenance accessor and every derived scoped key must agree
            // with the AuthIdentity extension from the same authenticated token.
            assert_eq!(extracted.owner_identity(), &auth.owner_identity());
            assert_eq!(extracted.owner(), auth.owner());
            assert_eq!(extracted.owner_id(), auth.owner_id());
            assert_eq!(extracted.issuer(), auth.issuer());
            assert_eq!(extracted.subject(), auth.subject());
            assert_eq!(extracted.email_at_write(), auth.email_at_write());
            assert_eq!(
                extracted.owner_scoped_key("middleware_coherence").unwrap(),
                auth.owner_scoped_key("middleware_coherence").unwrap()
            );

            // Handler assertions for token-specific expectations and focused accessors
            if extracted.name() == "alice_with_owner" {
                assert!(extracted.has_owner());
                assert!(extracted.owner().is_some());
                assert_eq!(
                    extracted.issuer().map(|i| i.as_str()),
                    Some("https://accounts.google.com")
                );
                assert_eq!(
                    extracted.subject().map(|s| s.as_str()),
                    Some("sub_middleware")
                );
                assert_eq!(
                    extracted.email_at_write().map(|e| e.as_str()),
                    Some("alice@example.com")
                );
                assert_eq!(
                    extracted.owner_id().map(|id| id.as_str()),
                    Some("usr_01J8Y000000000000000000000")
                );
                let key = extracted.owner_scoped_key("inspect_op").unwrap();
                assert_eq!(
                    key.composite_key(),
                    "usr_01J8Y000000000000000000000:inspect_op"
                );
                assert!(key.is_authenticated());

                match extracted.owner_identity() {
                    OwnerIdentity::Authenticated(owner) => {
                        assert_eq!(owner.email_at_write.as_str(), "alice@example.com");
                        assert_eq!(owner.issuer.as_str(), "https://accounts.google.com");
                        assert_eq!(owner.subject.as_str(), "sub_middleware");
                        assert_eq!(owner.id.as_str(), "usr_01J8Y000000000000000000000");
                    }
                    _ => panic!("expected OwnerIdentity::Authenticated"),
                }
            } else if extracted.name() == "static_user" {
                assert_eq!(*extracted.owner_identity(), OwnerIdentity::Unknown);
                assert!(!extracted.has_owner());
                assert!(extracted.owner().is_none());
                assert!(extracted.issuer().is_none());
                assert!(extracted.subject().is_none());
                assert!(extracted.email_at_write().is_none());
                let key = extracted.owner_scoped_key("inspect_op").unwrap();
                assert_eq!(key.composite_key(), "legacy:inspect_op");
                assert!(key.is_legacy());
            }

            Json(serde_json::json!({
                "principal": extracted.name(),
                "owner_identity": serde_json::to_value(extracted.owner_identity()).unwrap(),
                "owner_metadata": serde_json::to_value(extracted.owner()).unwrap(),
            }))
        }

        let test_router = Router::<Arc<ServerState<DeterministicStubProvider>>>::new()
            .route("/test/owner_extensions", get(test_inspect_extensions_handler))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                auth_middleware::<DeterministicStubProvider>,
            ))
            .with_state(Arc::clone(&state));

        let router = router.merge(test_router);

        // 1. Authenticated owner request through inspect endpoint asserting extensions
        let resp = router
            .clone()
            .oneshot(authed_get("/test/owner_extensions", "authed-owner-token"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["principal"], "alice_with_owner");

        let expected_owner = OwnerMetadata::parse(
            "usr_01J8Y000000000000000000000",
            "https://accounts.google.com",
            "sub_middleware",
            "alice@example.com",
        )
        .unwrap();

        let actual_owner_identity: OwnerIdentity =
            serde_json::from_value(body["owner_identity"].clone()).unwrap();
        assert_eq!(
            actual_owner_identity,
            OwnerIdentity::Authenticated(expected_owner.clone())
        );

        let actual_owner_metadata: Option<OwnerMetadata> =
            serde_json::from_value(body["owner_metadata"].clone()).unwrap();
        assert_eq!(actual_owner_metadata, Some(expected_owner));

        // 2. Static token request without owner asserting OwnerIdentity::Unknown and absent OwnerMetadata
        let resp2 = router
            .clone()
            .oneshot(authed_get("/test/owner_extensions", "static-no-owner-token"))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = body_json(resp2).await;
        assert_eq!(body2["principal"], "static_user");

        let actual_static_identity: OwnerIdentity =
            serde_json::from_value(body2["owner_identity"].clone()).unwrap();
        assert_eq!(actual_static_identity, OwnerIdentity::Unknown);

        let actual_static_metadata: Option<OwnerMetadata> =
            serde_json::from_value(body2["owner_metadata"].clone()).unwrap();
        assert_eq!(actual_static_metadata, None);

        // 3. Unauthenticated request rejected by auth_middleware
        let unauth_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/test/owner_extensions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

        // 4. Standard protected route /v1/info still succeeds for both tokens
        let info_resp1 = router
            .clone()
            .oneshot(authed_get("/v1/info", "authed-owner-token"))
            .await
            .unwrap();
        assert_eq!(info_resp1.status(), StatusCode::OK);

        let info_resp2 = router
            .clone()
            .oneshot(authed_get("/v1/info", "static-no-owner-token"))
            .await
            .unwrap();
        assert_eq!(info_resp2.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn mismatched_extensions_cannot_cross_contaminate_owner_context() {
        use axum::extract::FromRequestParts;

        // Construct two distinct owners
        let owner_alice = OwnerMetadata::parse(
            "usr_01J8Y_ALICE_LEGIT",
            "https://accounts.google.com",
            "sub_alice",
            "alice@example.com",
        )
        .unwrap();

        let owner_mallory = OwnerMetadata::parse(
            "usr_01J8Y_MALLORY_ATTACKER",
            "https://accounts.google.com",
            "sub_mallory",
            "mallory@example.com",
        )
        .unwrap();

        let owner_charlie = OwnerMetadata::parse(
            "usr_01J8Y_CHARLIE_THIRD",
            "https://accounts.google.com",
            "sub_charlie",
            "charlie@example.com",
        )
        .unwrap();

        // 1. When a coherent AuthenticatedOwnerContext is present in extensions,
        // it cannot be subverted even if conflicting AuthIdentity, OwnerIdentity,
        // or OwnerMetadata extensions are present.
        let coherent_ctx =
            AuthenticatedOwnerContext::from_identity(AuthIdentity::with_owner("alice", owner_alice.clone()));

        let mut req_coherent = Request::builder()
            .uri("/dummy")
            .body(Body::empty())
            .unwrap();
        // Insert legitimate context
        req_coherent.extensions_mut().insert(coherent_ctx);
        // Attacker attempts to pollute extensions with Mallory's and Charlie's credentials
        req_coherent.extensions_mut().insert(AuthIdentity::with_owner("mallory", owner_mallory.clone()));
        req_coherent.extensions_mut().insert(OwnerIdentity::Authenticated(owner_mallory.clone()));
        req_coherent.extensions_mut().insert(owner_charlie.clone());

        let (mut parts_coherent, _) = req_coherent.into_parts();
        let extracted_coherent = AuthenticatedOwnerContext::from_request_parts(&mut parts_coherent, &())
            .await
            .unwrap();

        // Assert that owner_identity(), owner(), owner_id(), and owner_scoped_key() remain mutually consistent
        assert_eq!(extracted_coherent.name(), "alice");
        assert_eq!(
            *extracted_coherent.owner_identity(),
            OwnerIdentity::Authenticated(owner_alice.clone())
        );
        assert_eq!(extracted_coherent.owner(), Some(&owner_alice));
        assert_eq!(
            extracted_coherent.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y_ALICE_LEGIT")
        );
        assert_eq!(
            extracted_coherent.owner().unwrap().id.as_str(),
            extracted_coherent.owner_id().unwrap().as_str()
        );
        assert_eq!(
            extracted_coherent.owner_identity().owner_id().unwrap().as_str(),
            extracted_coherent.owner_id().unwrap().as_str()
        );
        let key_coherent = extracted_coherent.owner_scoped_key("op_1").unwrap();
        assert_eq!(key_coherent.composite_key(), "usr_01J8Y_ALICE_LEGIT:op_1");
        assert_eq!(key_coherent.owner_id().unwrap().as_str(), extracted_coherent.owner_id().unwrap().as_str());
        assert!(key_coherent.is_authenticated());
        assert!(!key_coherent.is_legacy());

        // 2. When AuthenticatedOwnerContext extension is absent, the extractor derives
        // the context exclusively from the single AuthIdentity extension, completely ignoring
        // conflicting standalone OwnerIdentity and OwnerMetadata extensions.
        let mut req_derived = Request::builder()
            .uri("/dummy")
            .body(Body::empty())
            .unwrap();
        // Authenticated token identity is Alice
        req_derived.extensions_mut().insert(AuthIdentity::with_owner("alice", owner_alice.clone()));
        // Standalone extensions are maliciously set or mismatched to Mallory and Charlie
        req_derived.extensions_mut().insert(OwnerIdentity::Authenticated(owner_mallory.clone()));
        req_derived.extensions_mut().insert(owner_charlie.clone());

        let (mut parts_derived, _) = req_derived.into_parts();
        let extracted_derived = AuthenticatedOwnerContext::from_request_parts(&mut parts_derived, &())
            .await
            .unwrap();

        // Extracted context remains Alice across all accessors and scoped keys
        assert_eq!(extracted_derived.name(), "alice");
        assert_eq!(
            *extracted_derived.owner_identity(),
            OwnerIdentity::Authenticated(owner_alice.clone())
        );
        assert_eq!(extracted_derived.owner(), Some(&owner_alice));
        assert_eq!(
            extracted_derived.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y_ALICE_LEGIT")
        );
        assert_eq!(
            extracted_derived.owner().unwrap().id.as_str(),
            extracted_derived.owner_id().unwrap().as_str()
        );
        assert_eq!(
            extracted_derived.owner_identity().owner_id().unwrap().as_str(),
            extracted_derived.owner_id().unwrap().as_str()
        );
        assert_eq!(
            extracted_derived.issuer().map(|i| i.as_str()),
            Some("https://accounts.google.com")
        );
        assert_eq!(
            extracted_derived.subject().map(|s| s.as_str()),
            Some("sub_alice")
        );
        assert_eq!(
            extracted_derived.email_at_write().map(|e| e.as_str()),
            Some("alice@example.com")
        );

        let key_derived = extracted_derived.owner_scoped_key("op_2").unwrap();
        assert_eq!(key_derived.composite_key(), "usr_01J8Y_ALICE_LEGIT:op_2");
        assert_ne!(key_derived.composite_key(), "usr_01J8Y_MALLORY_ATTACKER:op_2");
        assert_ne!(key_derived.composite_key(), "usr_01J8Y_CHARLIE_THIRD:op_2");
        assert_eq!(key_derived.owner_id().unwrap().as_str(), extracted_derived.owner_id().unwrap().as_str());
        assert!(key_derived.is_authenticated());

        // 3. Static legacy token: conflicting OwnerIdentity or OwnerMetadata extensions
        // cannot cause a static token to claim authenticated ownership.
        let mut req_static = Request::builder()
            .uri("/dummy")
            .body(Body::empty())
            .unwrap();
        req_static.extensions_mut().insert(AuthIdentity::unrestricted("static_service"));
        req_static.extensions_mut().insert(OwnerIdentity::Authenticated(owner_mallory.clone()));
        req_static.extensions_mut().insert(owner_mallory.clone());

        let (mut parts_static, _) = req_static.into_parts();
        let extracted_static = AuthenticatedOwnerContext::from_request_parts(&mut parts_static, &())
            .await
            .unwrap();

        assert_eq!(extracted_static.name(), "static_service");
        assert_eq!(*extracted_static.owner_identity(), OwnerIdentity::Unknown);
        assert!(!extracted_static.has_owner());
        assert_eq!(extracted_static.owner_id(), None);
        assert_eq!(extracted_static.owner(), None);
        assert_eq!(extracted_static.issuer(), None);
        assert_eq!(extracted_static.subject(), None);
        assert_eq!(extracted_static.email_at_write(), None);
        let key_static = extracted_static.owner_scoped_key("op_3").unwrap();
        assert_eq!(key_static.composite_key(), "legacy:op_3");
        assert_eq!(key_static.owner_id(), None);
        assert!(key_static.is_legacy());
        assert!(!key_static.is_authenticated());
        assert_eq!(extracted_static.owner_identity().owner_id(), key_static.owner_id());

        // 4. Mismatched combination: AuthIdentity with Mallory's identity, but standalone extensions
        // carrying Alice's OwnerIdentity and Charlie's OwnerMetadata.
        // Must derive strictly from AuthIdentity (Mallory), refusing Alice/Charlie extensions.
        let mut req_mallory_auth = Request::builder()
            .uri("/dummy")
            .body(Body::empty())
            .unwrap();
        req_mallory_auth.extensions_mut().insert(AuthIdentity::with_owner("mallory", owner_mallory.clone()));
        req_mallory_auth.extensions_mut().insert(OwnerIdentity::Authenticated(owner_alice.clone()));
        req_mallory_auth.extensions_mut().insert(owner_charlie.clone());

        let (mut parts_mallory, _) = req_mallory_auth.into_parts();
        let extracted_mallory = AuthenticatedOwnerContext::from_request_parts(&mut parts_mallory, &())
            .await
            .unwrap();

        assert_eq!(extracted_mallory.name(), "mallory");
        assert_eq!(
            *extracted_mallory.owner_identity(),
            OwnerIdentity::Authenticated(owner_mallory.clone())
        );
        assert_eq!(extracted_mallory.owner(), Some(&owner_mallory));
        assert_eq!(
            extracted_mallory.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y_MALLORY_ATTACKER")
        );
        let key_mallory = extracted_mallory.owner_scoped_key("op_4").unwrap();
        assert_eq!(key_mallory.composite_key(), "usr_01J8Y_MALLORY_ATTACKER:op_4");
        assert_ne!(key_mallory.composite_key(), "usr_01J8Y_ALICE_LEGIT:op_4");
        assert_ne!(key_mallory.composite_key(), "usr_01J8Y_CHARLIE_THIRD:op_4");
        assert_eq!(key_mallory.owner_id().unwrap().as_str(), extracted_mallory.owner_id().unwrap().as_str());
    }

    #[tokio::test]
    async fn authenticated_ownership_context_propagation_and_tamper_resistance() {
        // 1. AuthIdentity focused accessors and constructors
        let owner_meta = OwnerMetadata::parse(
            "usr_01J8Y000000000000000000001",
            "https://accounts.google.com",
            "subject_alice_42",
            "alice@domain.org",
        )
        .unwrap();

        let auth_owned = AuthIdentity::with_owner("alice_display", owner_meta.clone());
        assert_eq!(auth_owned.name(), "alice_display");
        assert!(auth_owned.is_unrestricted());
        assert!(auth_owned.scopes().is_none());
        assert!(auth_owned.has_owner());
        assert_eq!(
            auth_owned.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y000000000000000000001")
        );
        assert_eq!(
            auth_owned.issuer().map(|i| i.as_str()),
            Some("https://accounts.google.com")
        );
        assert_eq!(
            auth_owned.subject().map(|s| s.as_str()),
            Some("subject_alice_42")
        );
        assert_eq!(
            auth_owned.email_at_write().map(|e| e.as_str()),
            Some("alice@domain.org")
        );
        assert_eq!(
            auth_owned.subject_binding().map(|sb| sb.issuer.to_string()),
            Some("https://accounts.google.com".to_string())
        );

        let owned_key = auth_owned.owner_scoped_key("op_add_drawer").unwrap();
        assert_eq!(
            owned_key.composite_key(),
            "usr_01J8Y000000000000000000001:op_add_drawer"
        );
        assert!(owned_key.is_authenticated());
        assert!(!owned_key.is_legacy());

        // Legacy / unrestricted static token
        let auth_static = AuthIdentity::unrestricted("legacy_service");
        assert_eq!(auth_static.name(), "legacy_service");
        assert!(auth_static.is_unrestricted());
        assert!(auth_static.scopes().is_none());
        assert!(!auth_static.has_owner());
        assert!(auth_static.owner().is_none());
        assert!(auth_static.owner_id().is_none());
        assert!(auth_static.issuer().is_none());
        assert!(auth_static.subject().is_none());
        assert!(auth_static.email_at_write().is_none());
        assert_eq!(auth_static.owner_identity(), OwnerIdentity::Unknown);

        let legacy_key = auth_static.owner_scoped_key("op_add_drawer").unwrap();
        assert_eq!(legacy_key.composite_key(), "legacy:op_add_drawer");
        assert!(!legacy_key.is_authenticated());
        assert!(legacy_key.is_legacy());

        // 2. AuthenticatedOwnerContext methods and Deref to AuthIdentity
        let ctx = AuthenticatedOwnerContext::from_identity(auth_owned.clone());
        assert_eq!(ctx.name(), "alice_display");
        assert!(ctx.has_owner());
        assert_eq!(
            ctx.owner_id().map(|id| id.as_str()),
            Some("usr_01J8Y000000000000000000001")
        );
        assert_eq!(
            ctx.owner_scoped_key("op_ctx").unwrap().composite_key(),
            "usr_01J8Y000000000000000000001:op_ctx"
        );
        // Deref to AuthIdentity methods
        assert!(ctx.is_unrestricted());
        assert_eq!(ctx.auth_identity().name(), "alice_display");

        // 3. Server-side tamper resistance: reject_payload_owner_claim and error mapping
        assert!(reject_payload_owner_claim::<String>(None).is_ok());
        let claim_err = reject_payload_owner_claim(Some("spoofed_owner_id")).unwrap_err();
        assert!(matches!(claim_err, ProvenanceError::UnauthenticatedOwnerClaim(_)));

        // Verify ServerError mapping: converts ProvenanceError into HTTP 400 Bad Request
        let server_err = ServerError::from(claim_err);
        let resp = server_err.into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 4. Token identity collision-resistance: two tokens with the same display name
        // but different owners produce distinct OwnerScopedKey composite keys.
        let owner_a = OwnerMetadata::parse(
            "usr_01J8Y_ALICE_ID",
            "https://accounts.google.com",
            "sub_alice",
            "alice@example.com",
        )
        .unwrap();
        let owner_b = OwnerMetadata::parse(
            "usr_01J8Y_BOB_ID",
            "https://accounts.google.com",
            "sub_bob",
            "bob@example.com",
        )
        .unwrap();

        let token_entry_a = AuthIdentity::with_owner("shared_agent_name", owner_a);
        let token_entry_b = AuthIdentity::with_owner("shared_agent_name", owner_b);
        assert_eq!(token_entry_a.name(), token_entry_b.name());

        let key_a = token_entry_a.owner_scoped_key("tx_100").unwrap();
        let key_b = token_entry_b.owner_scoped_key("tx_100").unwrap();
        assert_ne!(key_a.composite_key(), key_b.composite_key());
        assert_eq!(key_a.composite_key(), "usr_01J8Y_ALICE_ID:tx_100");
        assert_eq!(key_b.composite_key(), "usr_01J8Y_BOB_ID:tx_100");

        // 5. Integration: router with auth_middleware verifying that caller-asserted
        // agent fields cannot override owner, demonstrating the reject_payload_owner_claim
        // helper contract on untyped payloads, and confirming production request boundaries
        // never accept or derive owner identity from payload fields.
        let tempdir = TempDir::new().unwrap();
        let palace_path = tempdir.path().join("palace");
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "tok-alice-owner",
                    "name": "alice_identity",
                    "enabled": true,
                    "owner": {
                        "id": "usr_01J8Y_ALICE_TEST",
                        "issuer": "https://accounts.google.com",
                        "subject": "sub_alice_test",
                        "email_at_write": "alice@test.org"
                    }
                },
                {
                    "token": "tok-static-admin",
                    "name": "admin_identity",
                    "enabled": true
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let config = AgentPalaceConfig {
            schema_version: 1,
            collection_name: "agentpalace_drawers".to_owned(),
            palace_path,
            embedding_profile: EmbeddingProfile::Balanced,
            low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
            server: ServerRuntimeConfig {
                bind: "127.0.0.1:8765".parse().unwrap(),
                token_file: token_file.clone(),
                checkouts: std::collections::BTreeMap::new(),
            },
            federation: FederationRuntimeConfig::default(),
            maintenance: MaintenanceRuntimeConfig::defaults(),
            search: agentpalace_config::SearchRuntimeConfig::defaults(),
        };

        let tokens = TokenRegistry::load(token_file).unwrap();
        let provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
        let (router, state) = build_router(config, provider, tokens).await.unwrap();

        // Handler demonstrating the helper contract: verifying caller-asserted agent cannot override
        // server-established owner, and using reject_payload_owner_claim to reject payload-supplied owner claims.
        async fn test_write_tamper_handler(
            ctx: AuthenticatedOwnerContext,
            Json(body): Json<serde_json::Value>,
        ) -> Result<Json<serde_json::Value>, ServerError> {
            // Helper contract: check if caller attempted to supply an unauthenticated owner field
            if let Some(claimed_owner) = body.get("owner") {
                reject_payload_owner_claim(Some(claimed_owner))?;
            }

            let caller_claimed_agent = body.get("added_by").and_then(|v| v.as_str());
            let effective_actor = match caller_claimed_agent {
                Some(claimed) if claimed != ctx.name() => format!("{}:{claimed}", ctx.name()),
                _ => ctx.name().to_string(),
            };

            let op_key = ctx.owner_scoped_key(
                body.get("operation_id").and_then(|v| v.as_str()).unwrap_or("op_default")
            )?;

            Ok(Json(serde_json::json!({
                "effective_actor": effective_actor,
                "owner_identity": ctx.owner_identity(),
                "owner_id": ctx.owner_id().map(|id| id.as_str()),
                "composite_op_key": op_key.composite_key(),
                "is_authenticated": op_key.is_authenticated(),
            })))
        }

        let write_test_router = Router::<Arc<ServerState<DeterministicStubProvider>>>::new()
            .route("/test/write_tamper", post(test_write_tamper_handler))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                auth_middleware::<DeterministicStubProvider>,
            ))
            .with_state(Arc::clone(&state));

        let app = router.merge(write_test_router);

        // A. Owned token write with caller-asserted agent:
        // Caller claims added_by: "rogue_bot", operation_id: "op_42"
        let req_a = authed_json_request(
            Method::POST,
            "/test/write_tamper",
            "tok-alice-owner",
            serde_json::json!({
                "added_by": "rogue_bot",
                "operation_id": "op_42"
            }),
        );
        let resp_a = app.clone().oneshot(req_a).await.unwrap();
        assert_eq!(resp_a.status(), StatusCode::OK);
        let data_a = body_json(resp_a).await;
        // The actor was namespaced with the authenticated display name
        assert_eq!(data_a["effective_actor"], "alice_identity:rogue_bot");
        // BUT the server-established owner ID and scoped key remain completely uncompromised
        assert_eq!(data_a["owner_id"], "usr_01J8Y_ALICE_TEST");
        assert_eq!(data_a["composite_op_key"], "usr_01J8Y_ALICE_TEST:op_42");
        assert_eq!(data_a["is_authenticated"], true);

        // B. Helper contract demonstration: caller attempts to supply an unauthenticated owner field in payload -> rejected 400 invalid_provenance
        let req_b = authed_json_request(
            Method::POST,
            "/test/write_tamper",
            "tok-alice-owner",
            serde_json::json!({
                "owner": "usr_hacker_forged",
                "operation_id": "op_43"
            }),
        );
        let resp_b = app.clone().oneshot(req_b).await.unwrap();
        assert_eq!(resp_b.status(), StatusCode::BAD_REQUEST);
        let data_b = body_json(resp_b).await;
        assert_eq!(data_b["code"], "invalid_provenance");

        // C. Static token write: owner is Unknown, operation key is legacy-scoped
        let req_c = authed_json_request(
            Method::POST,
            "/test/write_tamper",
            "tok-static-admin",
            serde_json::json!({
                "added_by": "daemon",
                "operation_id": "op_static_99"
            }),
        );
        let resp_c = app.clone().oneshot(req_c).await.unwrap();
        assert_eq!(resp_c.status(), StatusCode::OK);
        let data_c = body_json(resp_c).await;
        assert_eq!(data_c["effective_actor"], "admin_identity:daemon");
        assert_eq!(data_c["owner_id"], serde_json::Value::Null);
        assert_eq!(data_c["composite_op_key"], "legacy:op_static_99");
        assert_eq!(data_c["is_authenticated"], false);

        // D. Production route verification: POST /v1/drawers ignores caller-supplied owner field in payload,
        // namespacing added_by as {identity}:{claimed} and preserving server-established identity.
        let req_d = authed_json_request(
            Method::POST,
            "/v1/drawers",
            "tok-alice-owner",
            serde_json::json!({
                "wing": "wing_provenance",
                "room": "room_test",
                "content": "drawer content proving unforgeable provenance",
                "added_by": "rogue_bot",
                "owner": "usr_hacker_forged"
            }),
        );
        let resp_d = app.clone().oneshot(req_d).await.unwrap();
        assert_eq!(resp_d.status(), StatusCode::OK);
        let data_d = body_json(resp_d).await;
        assert_eq!(data_d["success"], true);
        let drawer_id = data_d["drawer_id"].as_str().unwrap();

        // Fetch back drawer and verify effective added_by is namespaced against server-established identity
        let req_fetch = authed_get(&format!("/v1/drawers/{drawer_id}"), "tok-alice-owner");
        let resp_fetch = app.clone().oneshot(req_fetch).await.unwrap();
        assert_eq!(resp_fetch.status(), StatusCode::OK);
        let data_fetch = body_json(resp_fetch).await;
        assert_eq!(data_fetch["added_by"], "alice_identity:rogue_bot");
    }

    #[test]
    fn token_reload_parse_error_fails_closed() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": ALICE_TOKEN, "name": "alice", "enabled": true},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);
        let registry = TokenRegistry::load(token_file.clone()).unwrap();
        assert_eq!(
            registry.authenticate(ALICE_TOKEN).as_ref().map(AuthIdentity::name),
            Some("alice")
        );
        assert!(registry.authenticate("").is_none());

        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&token_file, "not valid json").unwrap();
        assert!(registry.authenticate(ALICE_TOKEN).is_none());
    }

    #[test]
    fn token_reload_io_error_fails_closed_but_retries() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": ALICE_TOKEN, "name": "alice", "enabled": true},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);
        let registry = TokenRegistry::load(token_file.clone()).unwrap();
        assert_eq!(
            registry.authenticate(ALICE_TOKEN).as_ref().map(AuthIdentity::name),
            Some("alice")
        );

        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::remove_file(&token_file).unwrap();
        std::fs::create_dir(&token_file).unwrap();
        restrict_token_file(&token_file);
        assert!(registry.authenticate(ALICE_TOKEN).is_none());
        {
            let guard = registry.inner.read().unwrap();
            assert!(guard.entries.is_empty());
            assert!(guard.mtime.is_none());
        }

        std::fs::remove_dir(&token_file).unwrap();
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": ALICE_TOKEN, "name": "alice", "enabled": true},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);
        assert_eq!(
            registry.authenticate(ALICE_TOKEN).as_ref().map(AuthIdentity::name),
            Some("alice")
        );
    }

    // ─── 3. Add + search + get ────────────────────────────────────────────────

    #[tokio::test]
    async fn add_drawer_and_search_finds_it() {
        let harness = make_harness().await;

        // Add a drawer
        let add_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code",
                    "room": "auth-migration",
                    "content": "auth migration parity test content",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::OK);
        let add_body = body_json(add_resp).await;
        assert_eq!(add_body["success"], true);
        let drawer_id = add_body["drawer_id"].as_str().unwrap().to_owned();

        // Search should find it at rank 1
        let search_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                ALICE_TOKEN,
                json!({"query": "auth migration parity", "limit": 5}),
            ))
            .await
            .unwrap();
        assert_eq!(search_resp.status(), StatusCode::OK);
        let search_body = body_json(search_resp).await;
        let results = search_body["results"].as_array().unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0]["rank"], 1);
        assert!(results[0]["content"].as_str().unwrap().contains("auth migration"));

        // GET by id should return the drawer with added_by = "alice"
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{drawer_id}"), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_body = body_json(get_resp).await;
        assert_eq!(get_body["added_by"], "alice");
    }

    // ─── 4. Duplicate detection ───────────────────────────────────────────────

    #[tokio::test]
    async fn add_duplicate_returns_409() {
        let harness = make_harness().await;

        let payload = json!({
            "wing": "wing_code",
            "room": "auth-test",
            "content": "auth migration parity unique content here",
        });

        // First add succeeds
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, payload.clone()))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);

        // Second add with same content returns 409
        let second = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, payload))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let body = body_json(second).await;
        assert_eq!(body["code"], "duplicate");
    }

    #[tokio::test]
    async fn add_route_files_series_members_and_honours_allow_near_duplicate() {
        let harness = make_harness().await;
        let add = |content: &str, force: bool| {
            let mut body = json!({"wing": "wing_code", "room": "ops", "content": content});
            if force {
                body["allow_near_duplicate"] = json!(true);
            }
            authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, body)
        };
        let first = harness.router.clone().oneshot(add("ops snapshot cpu 40% disk 71%", false)).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);

        // A new run of the series is accepted and reported under `similar`.
        let series = harness.router.clone().oneshot(add("ops snapshot cpu 55% disk 72%", false)).await.unwrap();
        assert_eq!(series.status(), StatusCode::OK);
        let body = body_json(series).await;
        assert_eq!(body["similar"][0]["relation"], "series_update", "{body}");

        // A paraphrase is refused with the new guidance ...
        let near = harness.router.clone().oneshot(add("ops: snapshot of cpu 40% and disk 71%", false)).await.unwrap();
        assert_eq!(near.status(), StatusCode::CONFLICT);
        let body = body_json(near).await;
        assert!(
            body["message"].as_str().unwrap_or_default().contains("allow_near_duplicate"),
            "{body}"
        );
        // ... and filed when forced, while an exact copy never is.
        let forced = harness.router.clone().oneshot(add("ops: snapshot of cpu 40% and disk 71%", true)).await.unwrap();
        assert_eq!(forced.status(), StatusCode::OK);
        let exact = harness.router.clone().oneshot(add("ops snapshot cpu 40% disk 71%", true)).await.unwrap();
        assert_eq!(exact.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn allow_near_duplicate_is_part_of_the_operation_identity() {
        let harness = make_harness().await;
        let add = |content: &str, force: bool, operation_id: Option<&str>| {
            let mut body = json!({"wing": "wing_code", "room": "ops", "content": content});
            if force {
                body["allow_near_duplicate"] = json!(true);
            }
            if let Some(operation_id) = operation_id {
                body["operation_id"] = json!(operation_id);
            }
            authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, body)
        };
        let original = harness.router.clone().oneshot(add("ops snapshot cpu 40% disk 71%", false, None)).await.unwrap();
        assert_eq!(original.status(), StatusCode::OK);

        let paraphrase = "ops: snapshot of cpu 40% and disk 71%";
        let refused = harness.router.clone().oneshot(add(paraphrase, false, Some("op-near-1"))).await.unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(refused).await["code"], "duplicate");

        // Same operation id, but now forcing the add: a different mutation, so it must
        // not recover the first attempt's receipt and apply.
        let forced = harness.router.clone().oneshot(add(paraphrase, true, Some("op-near-1"))).await.unwrap();
        assert_eq!(forced.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(forced).await["code"], "operation_id_conflict");
    }

    #[tokio::test]
    async fn search_route_reports_temporal_fields_and_validates_prefer() {
        let harness = make_harness().await;
        let added = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_code", "room": "auth-migration", "content": "auth migration parity notes"}),
            ))
            .await
            .unwrap();
        assert_eq!(added.status(), StatusCode::OK);
        let search = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                ALICE_TOKEN,
                json!({"query": "auth migration parity", "limit": 5, "prefer": "recent"}),
            ))
            .await
            .unwrap();
        assert_eq!(search.status(), StatusCode::OK);
        let body = body_json(search).await;
        let hit = body["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["content"] == "auth migration parity notes")
            .expect("filed drawer is found");
        let filed_at = hit["filed_at"].as_str().expect("filed_at");
        assert!(filed_at.ends_with('Z') && OffsetDateTime::parse(filed_at, &Rfc3339).is_ok(), "{hit}");
        assert_eq!(hit["ingest_mode"], "federation_write", "{hit}");
        assert!(hit["content_hash"].is_string(), "{hit}");

        let invalid = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                ALICE_TOKEN,
                json!({"query": "auth", "prefer": "latest"}),
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn drawer_provenance_keeps_credential_agent_and_sources_apart() {
        let harness = make_harness().await;
        let add = |content: &str, extra: Value| {
            let mut body = json!({"wing": "wing_code", "room": "prov", "content": content});
            if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
                body.extend(extra.clone());
            }
            authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, body)
        };
        let claimed = harness
            .router
            .clone()
            .oneshot(add(
                "quoted passage from an external paper about provenance",
                json!({
                    "added_by": "claude",
                    "source_author": "Ada Author",
                    "source_refs": ["https://example.org/paper"]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(claimed.status(), StatusCode::OK);
        let unclaimed = harness
            .router
            .clone()
            .oneshot(add(
                "token-only note about release cadence",
                json!({"allow_near_duplicate": true}),
            ))
            .await
            .unwrap();
        assert_eq!(unclaimed.status(), StatusCode::OK);

        let search = |query: &str| {
            authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                ALICE_TOKEN,
                json!({"query": query, "limit": 5}),
            )
        };
        let info = body_json(
            harness.router.clone().oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap(),
        )
        .await;
        let palace_id = info["palace_id"].as_str().expect("palace_id").to_owned();
        assert_eq!(palace_id, harness.state.storage.palace_id());

        let body = body_json(
            harness.router.clone().oneshot(search("external paper provenance")).await.unwrap(),
        )
        .await;
        let hit = body["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["content"].as_str().is_some_and(|c| c.starts_with("quoted passage")))
            .expect("claimed drawer found");
        let provenance = &hit["provenance"];
        assert_eq!(provenance["format"], 1, "{provenance}");
        assert_eq!(provenance["held_by"]["origin"], "local");
        assert_eq!(provenance["held_by"]["palace_id"], palace_id.as_str());
        assert_eq!(provenance["content_origin"]["kind"], "local");
        assert_eq!(provenance["content_origin"]["palace_id"], palace_id.as_str());
        assert_eq!(provenance["filed"]["credential"]["name"], "alice");
        assert_eq!(provenance["filed"]["credential"]["assurance"], "credential_authenticated");
        assert_eq!(provenance["filed"]["agent"]["name"], "claude");
        assert_eq!(provenance["filed"]["agent"]["assurance"], "caller_asserted");
        assert_eq!(provenance["source"]["author"], "Ada Author");
        assert_eq!(provenance["source"]["refs"], json!(["https://example.org/paper"]));

        let body =
            body_json(harness.router.clone().oneshot(search("release cadence")).await.unwrap())
                .await;
        let hit = body["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["content"] == "token-only note about release cadence")
            .expect("unclaimed drawer found");
        assert_eq!(hit["provenance"]["filed"]["credential"]["name"], "alice");
        assert_eq!(hit["provenance"]["filed"]["agent"], Value::Null, "{hit}");
    }

    // ─── Replica origin (issue #212) ─────────────────────────────────────────

    const REPLICA_FILER: &str = "0b7e1f6a-2c3d-4e5f-8a9b-0c1d2e3f4a5b";

    async fn post_add(harness: &Harness, body: Value) -> (StatusCode, Value) {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, body))
            .await
            .unwrap();
        let status = resp.status();
        (status, body_json(resp).await)
    }

    /// The format-1 provenance search reports for the drawer whose content is `content`.
    async fn searched_provenance(harness: &Harness, query: &str, content: &str) -> Value {
        let body = body_json(
            harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/drawers/search",
                    ALICE_TOKEN,
                    json!({"query": query, "limit": 10}),
                ))
                .await
                .unwrap(),
        )
        .await;
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["content"] == content)
            .unwrap_or_else(|| panic!("`{content}` not found: {body}"))["provenance"]
            .clone()
    }

    async fn stored_provenance(harness: &Harness, id: &str) -> Option<PersistedProvenance> {
        harness
            .state
            .storage
            .drawer_store()
            .get_drawer(&DrawerId::new(id).unwrap())
            .await
            .unwrap()
            .expect("drawer stored")
            .provenance
    }

    #[tokio::test]
    async fn info_advertises_replica_origin_v1() {
        let harness = make_harness().await;
        let body = body_json(
            harness.router.clone().oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap(),
        )
        .await;
        let capabilities = body["capabilities"].as_array().unwrap();
        assert!(capabilities.iter().any(|c| c == "replica_origin_v1"), "{body}");
    }

    #[tokio::test]
    async fn replica_add_records_the_first_filing_palace_and_replays_keep_it() {
        let harness = make_harness().await;
        let hub = harness.state.storage.palace_id().to_owned();
        let drawer_id = "drawer_wing_code_prov_00000000000000000000000000000a01";
        let content = "replicated note about the quarterly rotation";
        let request = json!({
            "wing": "wing_code", "room": "prov", "content": content, "added_by": "claude",
            "drawer_id": drawer_id, "operation_id": "op-replica-1",
            "origin_palace_id": REPLICA_FILER,
        });
        let (status, added) = post_add(&harness, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{added}");
        assert_eq!(added["drawer_id"], drawer_id);

        let provenance = searched_provenance(&harness, "quarterly rotation", content).await;
        assert_eq!(provenance["held_by"], json!({"origin": "local", "palace_id": hub}));
        assert_eq!(
            provenance["content_origin"],
            json!({"kind": "federated", "palace_id": REPLICA_FILER, "record_id": drawer_id, "via": null,
                   "filed_at": null}),
            "{provenance}"
        );
        // `filed` describes the authenticated delivery to this palace.
        assert_eq!(provenance["filed"]["credential"]["name"], "alice");
        assert_eq!(provenance["filed"]["agent"]["name"], "claude");
        assert_eq!(provenance["filed"]["mode"], "federation_write");

        let (status, got) = get_drawer_as(&harness, ALICE_TOKEN, drawer_id).await;
        assert_eq!(status, StatusCode::OK, "{got}");
        assert_eq!(
            got["provenance"]["federated_original"]["origin"],
            json!({"kind": "federated", "origin_id": REPLICA_FILER, "original_record_id": drawer_id}),
            "{got}"
        );
        assert_eq!(got["provenance"]["federated_original"]["creator"]["status"], "unknown");
        assert_eq!(got["provenance"]["storage_origin"], json!({"kind": "local", "origin_id": hub}));

        // A replay with another or no origin answers from the receipt and changes nothing.
        let mut other = request.clone();
        other["origin_palace_id"] = json!("1c2d3e4f-5a6b-4c7d-8e9f-a0b1c2d3e4f5");
        let mut without = request.clone();
        without.as_object_mut().unwrap().remove("origin_palace_id");
        for retry in [request, other, without] {
            let (status, replay) = post_add(&harness, retry).await;
            assert_eq!(status, StatusCode::OK, "{replay}");
            assert_eq!(replay, added);
        }
        let stored = stored_provenance(&harness, drawer_id).await.unwrap();
        assert_eq!(
            stored.federated_original.as_ref().map(|original| original.origin.origin_id()),
            Some(REPLICA_FILER)
        );
    }

    #[tokio::test]
    async fn replica_origin_naming_this_palace_is_ignored_and_absence_changes_nothing() {
        let harness = make_harness().await;
        let hub = harness.state.storage.palace_id().to_owned();
        let own = "drawer_wing_code_prov_00000000000000000000000000000a02";
        let plain = "drawer_wing_code_prov_00000000000000000000000000000a03";
        let (status, body) = post_add(
            &harness,
            json!({"wing": "wing_code", "room": "prov", "content": "note filed with the hub's own id",
                   "drawer_id": own, "origin_palace_id": hub}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = post_add(
            &harness,
            json!({"wing": "wing_code", "room": "prov", "content": "note filed with no origin member",
                   "drawer_id": plain, "allow_near_duplicate": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for id in [own, plain] {
            let stored = stored_provenance(&harness, id).await.unwrap();
            assert_eq!(stored.federated_original, None);
            let json = serde_json::to_value(&stored).unwrap();
            assert!(json.get("federated_original").is_none(), "{json}");
            assert_eq!(json["storage_origin"], json!({"kind": "local", "origin_id": hub}));
        }
        for content in ["note filed with the hub's own id", "note filed with no origin member"] {
            let provenance = searched_provenance(&harness, content, content).await;
            assert_eq!(
                provenance["content_origin"],
                json!({"kind": "local", "palace_id": hub, "record_id": null, "via": null, "filed_at": null}),
                "{provenance}"
            );
        }
    }

    /// `origin_filed_at` is stored beside the first-filing palace and reported as
    /// `content_origin.filed_at`, normalised to UTC, while `filed.at` stays the delivery to
    /// this palace. A replay that names another time changes nothing.
    #[tokio::test]
    async fn replica_add_records_the_first_filing_time_apart_from_the_delivery() {
        let harness = make_harness().await;
        let drawer_id = "drawer_wing_code_prov_00000000000000000000000000000a11";
        let content = "replicated note about the yearly inventory count";
        let request = json!({
            "wing": "wing_code", "room": "prov", "content": content, "added_by": "claude",
            "drawer_id": drawer_id, "operation_id": "op-replica-time",
            "origin_palace_id": REPLICA_FILER, "origin_filed_at": "2026-11-20T08:00:00+02:00",
        });
        let (status, added) = post_add(&harness, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{added}");

        let provenance = searched_provenance(&harness, "yearly inventory count", content).await;
        assert_eq!(provenance["content_origin"]["palace_id"], REPLICA_FILER, "{provenance}");
        assert_eq!(provenance["content_origin"]["filed_at"], "2026-11-20T06:00:00Z", "{provenance}");
        let delivered = provenance["filed"]["at"].as_str().expect("delivery time");
        assert_ne!(delivered, "2026-11-20T06:00:00Z", "`filed.at` is the delivery: {provenance}");
        let stored = stored_provenance(&harness, drawer_id).await.unwrap();
        let recorded = stored.federated_original.as_ref().and_then(|original| original.filed_at);
        assert_eq!(recorded, Some(RecordingTime::from_rfc3339("2026-11-20T06:00:00Z").unwrap()));

        let mut other = request.clone();
        other["origin_filed_at"] = json!("2026-01-01T00:00:00Z");
        let (status, replay) = post_add(&harness, other).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, added);
        let stored = stored_provenance(&harness, drawer_id).await.unwrap();
        assert_eq!(stored.federated_original.and_then(|original| original.filed_at), recorded);
    }

    /// `origin_filed_at` is refused when it is not an RFC 3339 time and when no
    /// `origin_palace_id` comes with it, before anything is stored. With an origin that names
    /// this palace itself it is ignored together with the origin.
    #[tokio::test]
    async fn replica_filing_time_is_refused_when_invalid_or_alone_and_ignored_for_this_palace() {
        let harness = make_harness().await;
        let hub = harness.state.storage.palace_id().to_owned();
        let drawer_id = "drawer_wing_code_prov_00000000000000000000000000000a12";
        let base = json!({"wing": "wing_code", "room": "prov", "content": "replica note with a filing time",
                          "drawer_id": drawer_id, "operation_id": "op-bad-time"});
        for (origin, filed_at) in [
            (Some(REPLICA_FILER), json!("yesterday")),
            (Some(REPLICA_FILER), json!("2026-11-20")),
            (Some(REPLICA_FILER), json!("")),
            (None, json!("2026-11-20T06:00:00Z")),
        ] {
            let mut request = base.clone();
            request["origin_filed_at"] = filed_at.clone();
            if let Some(origin) = origin {
                request["origin_palace_id"] = json!(origin);
            }
            let (status, body) = post_add(&harness, request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{origin:?} {filed_at}: {body}");
            assert_eq!(body["code"], "invalid_params", "{origin:?} {filed_at}: {body}");
        }
        let (status, _) = get_drawer_as(&harness, ALICE_TOKEN, drawer_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let mut own = base.clone();
        own["origin_palace_id"] = json!(hub);
        own["origin_filed_at"] = json!("2026-11-20T06:00:00Z");
        let (status, body) = post_add(&harness, own).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stored = stored_provenance(&harness, drawer_id).await.unwrap();
        assert_eq!(stored.federated_original, None);
    }

    #[tokio::test]
    async fn invalid_replica_origin_is_refused_and_stores_nothing() {
        let harness = make_harness().await;
        let drawer_id = "drawer_wing_code_prov_00000000000000000000000000000a04";
        for bad in [
            json!("remote:beta"),
            json!("local"),
            json!(""),
            json!("has space"),
            json!("x".repeat(1024)),
        ] {
            let (status, body) = post_add(
                &harness,
                json!({"wing": "wing_code", "room": "prov", "content": "refused replica note",
                       "drawer_id": drawer_id, "operation_id": "op-bad-origin", "origin_palace_id": bad}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
            assert_eq!(body["code"], "invalid_params", "{bad}: {body}");
        }
        let (status, _) = get_drawer_as(&harness, ALICE_TOKEN, drawer_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The refused attempts left no receipt: the same operation now files normally.
        let (status, body) = post_add(
            &harness,
            json!({"wing": "wing_code", "room": "prov", "content": "refused replica note",
                   "drawer_id": drawer_id, "operation_id": "op-bad-origin"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn replica_correction_records_the_replacement_origin() {
        let harness = make_harness().await;
        let target =
            add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "the standup is at nine").await;
        let replacement = "drawer_wing_alpha_facts_00000000000000000000000000000b01";
        let content = "the standup moved to half past nine";
        let (status, filed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "corrected", "targets": [target], "content": content, "reason": "moved",
                   "record_id": "corr_00000000000000000000000000000b01",
                   "replacement_drawer_id": replacement, "origin_palace_id": REPLICA_FILER,
                   "origin_filed_at": "2026-11-21T10:30:00Z"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{filed}");
        assert_eq!(filed["success"], true, "{filed}");
        assert_eq!(filed["replacement_drawer_id"], replacement);
        let stored = stored_provenance(&harness, replacement).await.unwrap();
        let original = stored.federated_original.expect("replica origin recorded");
        assert_eq!(original.filed_at, Some(RecordingTime::from_rfc3339("2026-11-21T10:30:00Z").unwrap()));
        assert_eq!(original.origin.origin_id(), REPLICA_FILER);
        assert_eq!(original.record_id.as_deref(), Some(replacement));
        assert_eq!(original.creator, OwnerIdentity::Unknown);
        let provenance = searched_provenance(&harness, "standup half past nine", content).await;
        assert_eq!(provenance["content_origin"]["kind"], "federated", "{provenance}");
        assert_eq!(provenance["content_origin"]["palace_id"], REPLICA_FILER, "{provenance}");
        assert_eq!(provenance["content_origin"]["via"], Value::Null, "{provenance}");

        // Where the member does not apply, or is not a palace ID, it is refused.
        let other = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "the office opens at eight").await;
        for body in [
            json!({"kind": "retracted", "targets": [other], "reason": "r", "origin_palace_id": REPLICA_FILER}),
            json!({"kind": "corrected", "targets": [other], "content": "the office opens at seven",
                   "reason": "r", "origin_palace_id": "remote:beta"}),
            json!({"action": "withdraw", "correction_id": filed["correction_id"], "reason": "r",
                   "origin_palace_id": REPLICA_FILER}),
            json!({"action": "withdraw", "correction_id": filed["correction_id"], "reason": "r",
                   "origin_filed_at": "2026-11-21T10:30:00Z"}),
            json!({"kind": "corrected", "targets": [other], "content": "the office opens at seven",
                   "reason": "r", "origin_filed_at": "2026-11-21T10:30:00Z"}),
            json!({"kind": "corrected", "targets": [other], "content": "the office opens at seven",
                   "reason": "r", "origin_palace_id": REPLICA_FILER, "origin_filed_at": "not a time"}),
        ] {
            let (status, answer) = post_correction(&harness, ALICE_TOKEN, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        }
    }

    #[tokio::test]
    async fn keyed_add_retry_with_different_source_conflicts() {
        // Codex review on #211: source attribution is part of the mutation identity.
        let harness = make_harness().await;
        let add = |author: &str| {
            authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code", "room": "prov", "content": "keyed quoted passage",
                    "operation_id": "op-source-1",
                    "source_author": author, "source_refs": ["https://example.org/a"]
                }),
            )
        };
        let first = harness.router.clone().oneshot(add("Ada Author")).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let replay = harness.router.clone().oneshot(add("Ada Author")).await.unwrap();
        assert_eq!(replay.status(), StatusCode::OK, "an identical retry replays");
        let different = harness.router.clone().oneshot(add("Someone Else")).await.unwrap();
        assert_eq!(different.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(different).await["code"], "operation_id_conflict");
    }

    #[tokio::test]
    async fn keyed_add_source_fields_are_normalized_like_storage() {
        // Claude review on #211: storage trims source fields, so the mutation identity and
        // recovery comparison must use the same normalized form, not the raw request.
        let harness = make_harness().await;
        let add = |author: &str, reference: &str| {
            authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code", "room": "prov", "content": "normalized keyed passage",
                    "operation_id": "op-source-trim",
                    "source_author": author, "source_refs": [reference]
                }),
            )
        };
        let first = harness
            .router
            .clone()
            .oneshot(add("  Ada Author  ", " https://example.org/a "))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let drawer_id = body_json(first).await["drawer_id"].as_str().unwrap().to_owned();
        let stored = harness
            .state
            .storage
            .drawer_store()
            .get_drawer(&DrawerId::new(&drawer_id).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(stored_source_matches(&stored, Some("Ada Author"), &["https://example.org/a".to_owned()]));

        // The same request without the surrounding whitespace is the same mutation.
        let retry =
            harness.router.clone().oneshot(add("Ada Author", "https://example.org/a")).await.unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(body_json(retry).await["drawer_id"], drawer_id.as_str());
    }

    #[tokio::test]
    async fn add_rejects_out_of_bound_source_fields_with_400() {
        let harness = make_harness().await;
        let too_many: Vec<String> = (0..129).map(|i| format!("ref-{i}")).collect();
        for extra in [
            json!({"source_refs": too_many}),
            json!({"source_author": "a".repeat(257)}),
            json!({"source_refs": ["x".repeat(2049)]}),
        ] {
            let mut body = json!({"wing": "wing_code", "room": "prov", "content": "bounded"});
            if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
                body.extend(extra.clone());
            }
            let response = harness
                .router
                .clone()
                .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{extra}");
        }
    }

    #[tokio::test]
    async fn info_advertises_search_freshness_and_duplicate_series() {
        let harness = make_harness().await;
        let response = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        let body = body_json(response).await;
        let capabilities: Vec<&str> =
            body["capabilities"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(capabilities.contains(&"search_freshness"), "{capabilities:?}");
        assert!(capabilities.contains(&"duplicate_series"), "{capabilities:?}");
        assert!(capabilities.contains(&"provenance_v1"), "{capabilities:?}");
    }

    // ─── 5. Diary rejection ───────────────────────────────────────────────────

    #[tokio::test]
    async fn diary_room_rejected_with_422() {
        let harness = make_harness().await;
        let response = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_code", "room": "diary", "content": "diary content"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_json(response).await;
        assert_eq!(body["code"], "diary_not_federated");
    }

    #[tokio::test]
    async fn diary_wing_agents_rejected_with_422() {
        let harness = make_harness().await;
        let response = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_agents", "room": "general", "content": "diary wing content"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn diary_source_file_prefix_rejected_with_422() {
        let harness = make_harness().await;
        let response = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code",
                    "room": "general",
                    "content": "some content",
                    "source_file": "diary:my-topic",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // ─── 6. KG round-trip ────────────────────────────────────────────────────

    #[tokio::test]
    async fn kg_add_query_invalidate_round_trip() {
        let harness = make_harness().await;

        // Add a fact
        let add_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                json!({
                    "subject": "Alice",
                    "predicate": "works_on",
                    "object": "AgentPalace",
                    "valid_from": "2026-01-01",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::OK);
        let add_body = body_json(add_resp).await;
        assert_eq!(add_body["success"], true);

        // Query the entity — should find the fact
        let query_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/query",
                ALICE_TOKEN,
                json!({"entity": "Alice", "direction": "outgoing"}),
            ))
            .await
            .unwrap();
        assert_eq!(query_resp.status(), StatusCode::OK);
        let query_body = body_json(query_resp).await;
        assert!(query_body["count"].as_u64().unwrap() > 0);

        // Invalidate the fact
        let inv_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                json!({
                    "subject": "Alice",
                    "predicate": "works_on",
                    "object": "AgentPalace",
                    "ended": "2026-06-01",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(inv_resp.status(), StatusCode::OK);
        let inv_body = body_json(inv_resp).await;
        assert!(inv_body["invalidated"].as_u64().unwrap() > 0);

        // Query with as_of AFTER invalidation date — fact should be gone
        let after_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/query",
                ALICE_TOKEN,
                json!({"entity": "Alice", "as_of": "2026-07-01", "direction": "outgoing"}),
            ))
            .await
            .unwrap();
        assert_eq!(after_resp.status(), StatusCode::OK);
        let after_body = body_json(after_resp).await;
        assert_eq!(after_body["count"], 0u64);
    }

    // ─── 7. Changes pagination ────────────────────────────────────────────────

    #[tokio::test]
    async fn changes_pagination_works_and_filters_diary() {
        let harness = make_harness().await;

        // Add 3 drawers with semantically distinct content (different embedding clusters)
        // so the stub provider returns different vectors and no duplicates are detected.
        let contents = [
            "auth migration parity is important for correctness",
            "session diary ops need attention every morning",
            "rust cli tooling makes development faster",
        ];
        for (i, content) in contents.iter().enumerate() {
            let resp = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/drawers",
                    ALICE_TOKEN,
                    json!({
                        "wing": "wing_code",
                        "room": "pagination-test",
                        "content": content,
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "add drawer {i} failed");
        }

        // First page: limit=2
        let page1_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=2", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(page1_resp.status(), StatusCode::OK);
        let page1 = body_json(page1_resp).await;
        let page1_events = page1["events"].as_array().unwrap();
        assert_eq!(page1_events.len(), 2, "expected 2 events on page 1");
        let cursor = page1["next_cursor"].as_str().expect("expected next_cursor on page 1");

        // Second page: follow cursor
        let page2_resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/changes?limit=2&cursor={}", urlencoded(cursor)),
                ALICE_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(page2_resp.status(), StatusCode::OK);
        let page2 = body_json(page2_resp).await;
        let page2_events = page2["events"].as_array().unwrap();
        assert_eq!(page2_events.len(), 1, "expected 1 event on page 2");
        assert!(page2["next_cursor"].is_null(), "expected no cursor on last page");

        // Diary events must not appear
        let all_events: Vec<Value> =
            page1_events.iter().chain(page2_events.iter()).cloned().collect();
        for event in &all_events {
            assert_ne!(
                event["event_type"].as_str().unwrap(),
                "diary_written",
                "diary event leaked into feed"
            );
        }
    }

    fn append_raw_change(harness: &Harness, entity_id: &str, wing: Option<&str>) {
        harness
            .state
            .storage
            .operational_store()
            .append_event(&ChangeEvent {
                event_type: "drawer_added".to_owned(),
                occurred_at: OffsetDateTime::now_utc(),
                entity_id: entity_id.to_owned(),
                actor: None,
                details_json: wing.map(|w| json!({"wing": w, "room": "r"}).to_string()),
            })
            .unwrap();
    }

    async fn get_changes(harness: &Harness, query: &str, token: &str) -> (StatusCode, Value) {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/changes{query}"), token))
            .await
            .unwrap();
        let status = resp.status();
        (status, body_json(resp).await)
    }

    #[tokio::test]
    async fn changes_resume_cursor_is_always_present_and_resumes_after_caught_up() {
        let harness = make_harness().await;

        // Empty log: no events, no next page, but a resume position.
        let (status, empty) = get_changes(&harness, "?limit=2", ALICE_TOKEN).await;
        assert_eq!(status, StatusCode::OK);
        assert!(empty["events"].as_array().unwrap().is_empty());
        assert!(empty["next_cursor"].is_null());
        let empty_resume = empty["resume_cursor"].as_str().expect("resume_cursor on empty log");

        for id in ["evt-1", "evt-2", "evt-3"] {
            append_raw_change(&harness, id, Some("wing_alpha"));
        }

        // Resuming from the empty-log position sees everything appended since.
        let (_, from_empty) = get_changes(
            &harness,
            &format!("?limit=50&cursor={}", urlencoded(empty_resume)),
            ALICE_TOKEN,
        )
        .await;
        assert_eq!(from_empty["events"].as_array().unwrap().len(), 3);

        // Page 1 of 2: next_cursor and resume_cursor both set and equal.
        let (_, page1) = get_changes(&harness, "?limit=2", ALICE_TOKEN).await;
        let next = page1["next_cursor"].as_str().expect("next_cursor while more remain");
        assert_eq!(page1["resume_cursor"].as_str(), Some(next));

        // Last page: next_cursor stays null (old meaning), resume_cursor set.
        let (_, page2) =
            get_changes(&harness, &format!("?limit=2&cursor={}", urlencoded(next)), ALICE_TOKEN)
                .await;
        assert_eq!(page2["events"].as_array().unwrap().len(), 1);
        assert!(page2["next_cursor"].is_null(), "next_cursor must stay null on the last page");
        let resume = page2["resume_cursor"].as_str().expect("resume_cursor on last page");

        // Caught up: empty page, same resume position.
        let (_, idle) =
            get_changes(&harness, &format!("?limit=2&cursor={}", urlencoded(resume)), ALICE_TOKEN)
                .await;
        assert!(idle["events"].as_array().unwrap().is_empty());
        assert!(idle["next_cursor"].is_null());
        assert_eq!(idle["resume_cursor"].as_str(), Some(resume));

        // A later event is delivered exactly once from the resume position.
        append_raw_change(&harness, "evt-4", Some("wing_alpha"));
        let (_, later) =
            get_changes(&harness, &format!("?limit=2&cursor={}", urlencoded(resume)), ALICE_TOKEN)
                .await;
        let ids: Vec<&str> = later["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["entity_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["evt-4"]);
    }

    #[tokio::test]
    async fn changes_resume_cursor_advances_past_events_filtered_for_the_token() {
        let harness = make_harness().await;
        append_raw_change(&harness, "visible-1", Some("wing_alpha"));
        let (_, start) = get_changes(&harness, "?limit=50", SCOPED_ALPHA_TOKEN).await;
        let start_resume = start["resume_cursor"].as_str().unwrap().to_owned();

        // Two events the scoped token cannot see.
        append_raw_change(&harness, "hidden-1", Some("wing_beta"));
        append_raw_change(&harness, "hidden-2", None);

        let (status, page) = get_changes(
            &harness,
            &format!("?limit=50&cursor={}", urlencoded(&start_resume)),
            SCOPED_ALPHA_TOKEN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(page["events"].as_array().unwrap().is_empty(), "all events filtered: {page}");
        assert!(page["next_cursor"].is_null());
        let resume = page["resume_cursor"].as_str().expect("resume_cursor on a filtered page");
        assert_ne!(resume, start_resume, "resume position must cover the filtered events");

        append_raw_change(&harness, "visible-2", Some("wing_alpha"));
        let (_, after) = get_changes(
            &harness,
            &format!("?limit=50&cursor={}", urlencoded(resume)),
            SCOPED_ALPHA_TOKEN,
        )
        .await;
        let ids: Vec<&str> = after["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["entity_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["visible-2"]);
    }

    #[tokio::test]
    async fn changes_accepts_legacy_cursor_as_since_bound() {
        let harness = make_harness().await;
        let store = harness.state.storage.operational_store();
        for (id, at) in [
            ("old", "2026-06-01T08:00:00Z"),
            ("boundary", "2026-06-01T09:00:00Z"),
            ("new", "2026-06-01T10:00:00Z"),
        ] {
            store
                .append_event(&ChangeEvent {
                    event_type: "drawer_added".to_owned(),
                    occurred_at: OffsetDateTime::parse(at, &Rfc3339).unwrap(),
                    entity_id: id.to_owned(),
                    actor: None,
                    details_json: Some(json!({"wing": "wing_alpha"}).to_string()),
                })
                .unwrap();
        }

        // A cursor an older server issued for the `boundary` event: the
        // boundary is re-delivered, older events are not.
        let legacy = "2026-06-01T09:00:00Z|2";
        let (status, page) =
            get_changes(&harness, &format!("?limit=50&cursor={}", urlencoded(legacy)), ALICE_TOKEN)
                .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let ids: Vec<&str> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["entity_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["boundary", "new"]);
        assert!(page["resume_cursor"].as_str().unwrap().starts_with("cs1:"));
    }

    fn append_change_at(harness: &Harness, entity_id: &str, at: &str) {
        harness
            .state
            .storage
            .operational_store()
            .append_event(&ChangeEvent {
                event_type: "drawer_added".to_owned(),
                occurred_at: OffsetDateTime::parse(at, &Rfc3339).unwrap(),
                entity_id: entity_id.to_owned(),
                actor: None,
                details_json: Some(json!({"wing": "wing_alpha"}).to_string()),
            })
            .unwrap();
    }

    fn event_ids(page: &Value) -> Vec<&str> {
        page["events"].as_array().unwrap().iter().filter_map(|e| e["entity_id"].as_str()).collect()
    }

    /// Issue #215: a whole-second `since` (and a legacy cursor, which becomes a `since` bound)
    /// must include an event stamped later in that same second with a fractional part.
    #[tokio::test]
    async fn changes_since_and_legacy_cursor_include_fractional_events_in_the_same_second() {
        let harness = make_harness().await;
        append_change_at(&harness, "before", "2026-06-01T08:59:59.9Z");
        append_change_at(&harness, "exact", "2026-06-01T09:00:00Z");
        append_change_at(&harness, "half", "2026-06-01T09:00:00.5Z");
        append_change_at(&harness, "micro", "2026-06-01T09:00:00.000001Z");

        let since = "2026-06-01T09:00:00Z";
        let (status, page) =
            get_changes(&harness, &format!("?limit=50&since={}", urlencoded(since)), ALICE_TOKEN)
                .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(event_ids(&page), vec!["exact", "half", "micro"]);

        // The same instant with another offset is the same bound.
        let offset_since = "2026-06-01T11:00:00+02:00";
        let (status, page) = get_changes(
            &harness,
            &format!("?limit=50&since={}", urlencoded(offset_since)),
            ALICE_TOKEN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(event_ids(&page), vec!["exact", "half", "micro"]);

        let legacy = "2026-06-01T09:00:00Z|2";
        let (status, page) =
            get_changes(&harness, &format!("?limit=50&cursor={}", urlencoded(legacy)), ALICE_TOKEN)
                .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(event_ids(&page), vec!["exact", "half", "micro"]);
    }

    #[tokio::test]
    async fn changes_rejects_cursor_ahead_of_log_and_malformed_cursors() {
        let harness = make_harness().await;
        append_raw_change(&harness, "only", Some("wing_alpha"));

        let (status, body) =
            get_changes(&harness, &format!("?cursor={}", urlencoded("cs1:999")), ALICE_TOKEN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "invalid_params");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("ahead"), "{message}");
        assert!(message.contains("full read"), "{message}");

        for bad in ["cs1:", "cs1:-1", "cs1:abc", "garbage", "not-a-time|3"] {
            let (status, body) =
                get_changes(&harness, &format!("?cursor={}", urlencoded(bad)), ALICE_TOKEN).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "cursor {bad}: {body}");
        }
    }

    #[tokio::test]
    async fn info_advertises_changes_commit_order() {
        let harness = make_harness().await;
        let response = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        let body = body_json(response).await;
        let capabilities: Vec<&str> =
            body["capabilities"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(capabilities.contains(&"changes_commit_order"), "{capabilities:?}");
    }

    // ─── 8. Delete ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn delete_drawer_success_then_404() {
        let harness = make_harness().await;

        // Add
        let add_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code",
                    "room": "delete-test",
                    "content": "drawer to be deleted",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::OK);
        let body = body_json(add_resp).await;
        let drawer_id = body["drawer_id"].as_str().unwrap().to_owned();

        // Delete
        let del_req = Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/drawers/{drawer_id}"))
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let del_resp = harness.router.clone().oneshot(del_req).await.unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);
        let del_body = body_json(del_resp).await;
        assert_eq!(del_body["success"], true);

        // Delete again → 404
        let del2_req = Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/drawers/{drawer_id}"))
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let del2_resp = harness.router.clone().oneshot(del2_req).await.unwrap();
        assert_eq!(del2_resp.status(), StatusCode::NOT_FOUND);
    }

    // ─── 8b. Idempotent mutation receipts (issue #127, receiving side) ────────

    #[tokio::test]
    async fn info_advertises_idempotent_mutations_capability() {
        let harness = make_harness().await;
        let response = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let capabilities = body["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.as_str())
            .collect::<Vec<_>>();
        assert!(
            capabilities.contains(&"idempotent_mutations"),
            "capabilities must advertise idempotent_mutations: {capabilities:?}"
        );
    }

    #[tokio::test]
    async fn add_with_operation_id_replays_success_and_conflicts_on_different_request() {
        let harness = make_harness().await;

        let op = "op-add-replay-1";
        let first_payload = json!({
            "wing": "wing_code",
            "room": "idem-test",
            "content": "idempotent add content alpha",
            "operation_id": op,
        });
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                first_payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_body = body_json(first).await;
        assert_eq!(first_body["success"], true);
        let drawer_id = first_body["drawer_id"].as_str().unwrap().to_owned();

        // Identical request replays success with the identical drawer id, no second drawer.
        let replay = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, first_payload))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay_body = body_json(replay).await;
        assert_eq!(replay_body["drawer_id"], drawer_id);

        // The receipt is durably completed.
        let receipt =
            harness.state.storage.receipt_store().get_receipt(op).unwrap().expect("receipt exists");
        assert_eq!(receipt.status, agentpalace_storage::ReceiptState::Completed);

        // Same operation id, different request → conflict.
        let conflict_payload = json!({
            "wing": "wing_code",
            "room": "idem-test",
            "content": "idempotent add content BETA different",
            "operation_id": op,
        });
        let conflict = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                conflict_payload,
            ))
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT, "different request under same op id");
        let conflict_body = body_json(conflict).await;
        assert_eq!(conflict_body["code"], "operation_id_conflict");

        // Exactly one drawer exists under that id.
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{drawer_id}"), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn add_route_scopes_same_operation_id_to_authenticated_owner() {
        let harness = make_harness().await;
        let operation_id = "op-two-owner-route-isolation";
        let shared_agent = "same-client-agent";

        // Both callers deliberately use the same raw operation_id, agent label, and wing. The
        // only identity that distinguishes their receipts is the owner established by auth.
        let alice_payload = json!({
            "wing": "wing_route_isolation",
            "room": "receipt-boundary",
            "content": "owner alice's independently committed drawer",
            "added_by": shared_agent,
            "drawer_id": "route-isolation-owner-alice",
            "operation_id": operation_id,
        });
        let bob_payload = json!({
            "wing": "wing_route_isolation",
            "room": "receipt-boundary",
            // Keep the two mutations deliberately unrelated so the real duplicate-content
            // guard does not reject Bob before the owner-scoped receipt boundary is exercised.
            // The deterministic test embedder uses keyword buckets; keep Bob in a
            // different bucket so this request reaches the owner-scoped receipt path
            // instead of the unrelated duplicate-content guard.
            "content": "session-only route isolation fixture: q7m-violet-orbit-4319",
            "added_by": shared_agent,
            "drawer_id": "route-isolation-owner-bob",
            "operation_id": operation_id,
        });

        let alice_first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                OWNER_ALICE_TOKEN,
                alice_payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(alice_first.status(), StatusCode::OK);
        let alice_response = body_json(alice_first).await;
        assert_eq!(alice_response["drawer_id"], "route-isolation-owner-alice");

        let bob_first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                OWNER_BOB_TOKEN,
                bob_payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(bob_first.status(), StatusCode::OK);
        let bob_response = body_json(bob_first).await;
        assert_eq!(bob_response["drawer_id"], "route-isolation-owner-bob");
        assert_ne!(alice_response["drawer_id"], bob_response["drawer_id"]);

        // A same-owner retry replays the original response and does not append another drawer.
        let alice_retry = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                OWNER_ALICE_TOKEN,
                alice_payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(alice_retry.status(), StatusCode::OK);
        assert_eq!(body_json(alice_retry).await, alice_response);

        // Reusing the raw operation_id at the other owner's route boundary with Alice's request
        // is a conflict against Bob's own receipt; it cannot replay Alice's response or target.
        let bob_attempted_alice = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                OWNER_BOB_TOKEN,
                alice_payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(bob_attempted_alice.status(), StatusCode::CONFLICT);
        let bob_conflict = body_json(bob_attempted_alice).await;
        assert_eq!(bob_conflict["code"], "operation_id_conflict");
        assert!(bob_conflict.get("drawer_id").is_none());

        // The inverse attempt is independently rejected by Alice's owner-scoped receipt.
        let alice_attempted_bob = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                OWNER_ALICE_TOKEN,
                bob_payload,
            ))
            .await
            .unwrap();
        assert_eq!(alice_attempted_bob.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(alice_attempted_bob).await["code"], "operation_id_conflict");

        let alice_identity = harness.state.tokens.authenticate(OWNER_ALICE_TOKEN).unwrap();
        let bob_identity = harness.state.tokens.authenticate(OWNER_BOB_TOKEN).unwrap();
        let alice_key = alice_identity.owner_scoped_key(operation_id).unwrap();
        let bob_key = bob_identity.owner_scoped_key(operation_id).unwrap();
        let alice_receipt = harness
            .state
            .storage
            .receipt_store()
            .get_receipt(&alice_key)
            .unwrap()
            .expect("Alice receipt exists");
        let bob_receipt = harness
            .state
            .storage
            .receipt_store()
            .get_receipt(&bob_key)
            .unwrap()
            .expect("Bob receipt exists");
        assert_eq!(alice_receipt.status, agentpalace_storage::ReceiptState::Completed);
        assert_eq!(bob_receipt.status, agentpalace_storage::ReceiptState::Completed);
        assert_eq!(alice_receipt.operation_key.owner_id(), alice_identity.owner_id());
        assert_eq!(bob_receipt.operation_key.owner_id(), bob_identity.owner_id());
        assert_ne!(alice_receipt.operation_key, bob_receipt.operation_key);
        assert_eq!(alice_receipt.target_id, "route-isolation-owner-alice");
        assert_eq!(bob_receipt.target_id, "route-isolation-owner-bob");
        assert_eq!(alice_receipt.response, Some(alice_response.clone()));
        assert_eq!(bob_receipt.response, Some(bob_response.clone()));

        // The authenticated read route returns each committed target with its authenticated
        // owner attribution. Shared read visibility is separate from receipt/write ownership.
        for (token, drawer_id, owner_id) in [
            (
                OWNER_ALICE_TOKEN,
                "route-isolation-owner-alice",
                "usr_01J8Y_OWNER_ALICE00000000001",
            ),
            (
                OWNER_BOB_TOKEN,
                "route-isolation-owner-bob",
                "usr_01J8Y_OWNER_BOB00000000002",
            ),
        ] {
            let response = harness
                .router
                .clone()
                .oneshot(authed_get(&format!("/v1/drawers/{drawer_id}"), token))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response).await;
            assert_eq!(body["id"], drawer_id);
            assert_eq!(body["provenance"]["creator"]["id"], owner_id);
            assert_eq!(body["provenance"]["authenticated_submitter"]["id"], owner_id);
        }

        let drawers = harness
            .state
            .storage
            .drawer_store()
            .list_drawers(&agentpalace_storage::DrawerFilter::default())
            .await
            .unwrap();
        assert_eq!(
            drawers
                .iter()
                .filter(|drawer| {
                    matches!(
                        drawer.id.as_str(),
                        "route-isolation-owner-alice" | "route-isolation-owner-bob"
                    )
                })
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn add_with_supplied_drawer_id_preserves_it() {
        let harness = make_harness().await;

        // DrawerId has no 256-byte ceiling; the receipt must preserve the full
        // caller-supplied identity so recovery/replay can address it verbatim.
        let supplied_id = format!("custom-replicated-drawer-{}", "x".repeat(300));
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code",
                    "room": "idem-test",
                    "content": "replicated add with a stable drawer id",
                    "drawer_id": supplied_id,
                    "operation_id": "op-add-supplied-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["drawer_id"], supplied_id);

        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{supplied_id}"), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_body = body_json(get_resp).await;
        assert_eq!(get_body["id"], supplied_id);
    }

    // PR #130 review comment 3917112262: a fresh keyed delete of an absent target must stay a
    // 404 — success is reserved for a completed-receipt replay or a recovery whose pending
    // receipt carries the durable wing/room metadata recorded before the delete ran. A false 200
    // would leak scoped existence and stop federated remote fallback at the first remote that
    // lacks the drawer. The fresh not-found receipt is deliberately left pending without
    // metadata, so no retry can fabricate the success response.
    #[tokio::test]
    async fn delete_fresh_keyed_absent_target_404s_and_retry_cannot_fabricate_success() {
        let harness = make_harness().await;

        let absent_id = "drawer_that_never_existed_42";
        let op = "op-del-absent-1";
        let delete_uri = format!("/v1/drawers/{absent_id}?operation_id={op}");
        let receipts = harness.state.storage.receipt_store();

        // Fresh keyed delete of a never-existing drawer: 404, not a fabricated success.
        let first_req = Request::builder()
            .method(Method::DELETE)
            .uri(&delete_uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let first_resp = harness.router.clone().oneshot(first_req).await.unwrap();
        assert_eq!(
            first_resp.status(),
            StatusCode::NOT_FOUND,
            "fresh keyed delete of absent target"
        );

        // The receipt begun by the fresh attempt is left pending, without details or response —
        // there is nothing to replay into a success.
        let receipt = receipts.get_receipt(op).unwrap().expect("fresh attempt begins a receipt");
        assert_eq!(receipt.status, agentpalace_storage::ReceiptState::Pending);
        assert!(
            receipt.details.is_none(),
            "no durable delete metadata may exist without a witnessed drawer: {receipt:?}"
        );
        assert!(receipt.response.is_none(), "a 404 must not leave a replayable success response");

        // Retry of the same operation against the still-absent target: Recover without metadata
        // → the same 404, never the success response.
        let retry_req = Request::builder()
            .method(Method::DELETE)
            .uri(&delete_uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let retry_resp = harness.router.clone().oneshot(retry_req).await.unwrap();
        assert_eq!(retry_resp.status(), StatusCode::NOT_FOUND, "metadata-less retry stays a 404");
        let receipt = receipts.get_receipt(op).unwrap().expect("receipt exists");
        assert_eq!(receipt.status, agentpalace_storage::ReceiptState::Pending);
        assert!(receipt.details.is_none() && receipt.response.is_none());

        // Legacy delete of the same absent drawer still 404s.
        let legacy_req = Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/drawers/{absent_id}"))
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let legacy_resp = harness.router.clone().oneshot(legacy_req).await.unwrap();
        assert_eq!(legacy_resp.status(), StatusCode::NOT_FOUND);

        // The drawer comes into existence under the same id (e.g. a replica arrives): the retry
        // now performs a genuine delete and succeeds, completing the receipt.
        let add_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code",
                    "room": "idem-test",
                    "content": "drawer that appears before the keyed retry",
                    "drawer_id": absent_id,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::OK);
        assert_eq!(body_json(add_resp).await["drawer_id"], absent_id);

        let retry2_req = Request::builder()
            .method(Method::DELETE)
            .uri(&delete_uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let retry2_resp = harness.router.clone().oneshot(retry2_req).await.unwrap();
        assert_eq!(retry2_resp.status(), StatusCode::OK, "genuine delete after the drawer appears");
        assert_eq!(body_json(retry2_resp).await["success"], true);

        let receipt = receipts.get_receipt(op).unwrap().expect("receipt exists");
        assert_eq!(receipt.status, agentpalace_storage::ReceiptState::Completed);
        assert_eq!(receipt.details.as_ref().and_then(|v| v.get("wing")), Some(&json!("wing_code")));
        assert_eq!(receipt.details.as_ref().and_then(|v| v.get("room")), Some(&json!("idem-test")));
        assert!(receipt.details.as_ref().and_then(|v| v.get("incarnation")).is_some());
        assert_eq!(receipt.response, Some(json!({"success": true})));

        // Completed replay is idempotent: the same operation replays the stored response, and
        // the change feed still holds exactly one `drawer_deleted` event.
        let replay_req = Request::builder()
            .method(Method::DELETE)
            .uri(&delete_uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let replay_resp = harness.router.clone().oneshot(replay_req).await.unwrap();
        assert_eq!(replay_resp.status(), StatusCode::OK, "replay of a completed delete");
        assert_eq!(body_json(replay_resp).await["success"], true);

        let feed = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", ALICE_TOKEN))
            .await
            .unwrap();
        let events = body_json(feed).await["events"].as_array().unwrap().clone();
        let deleted_events: Vec<&Value> = events
            .iter()
            .filter(|e| e["event_type"] == "drawer_deleted" && e["entity_id"] == absent_id)
            .collect();
        assert_eq!(deleted_events.len(), 1, "exactly one deletion event: {events:?}");

        // The drawer is gone.
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{absent_id}"), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::NOT_FOUND);
    }

    // Finding 6: operation-aware delete must survive the crash window where the drawer delete
    // committed but the `drawer_deleted` change event never landed. On retry with the same
    // operation_id, exactly one event is restored with scoped wing/room metadata so scoped
    // change reads can see the deletion.
    #[tokio::test]
    async fn delete_recovers_missing_change_event_with_scoped_wing_room() {
        let harness = make_harness().await;

        // The drawer lives in wing_alpha so SCOPED_ALPHA_TOKEN (wing_alpha only) is the
        // "scoped change read" the restored event must be visible to.
        let add_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_alpha",
                    "room": "delete-recover",
                    "content": "drawer that survives its own deletion crash",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::OK);
        let drawer_id = body_json(add_resp).await["drawer_id"].as_str().unwrap().to_owned();

        let op = "op-del-crash-window-1";
        let receipts = harness.state.storage.receipt_store();

        // Simulate the crash window directly: a pending delete receipt whose delete already
        // committed but whose change event was never appended. Recreate the exact durable state
        // the handler leaves behind — begin the receipt, capture wing/room via
        // `set_receipt_details` (the durable pre-delete record), then remove the drawer without
        // producing any change event.
        let request_hash = mutation_request_hash(&[("drawer_id", json!(drawer_id))]);
        match receipts
            .begin_receipt(&NewReceipt {
                operation_key: OwnerScopedKey::new(None, op).unwrap(),
                operation_kind: RECEIPT_KIND_DRAWER_DELETE.to_owned(),
                request_hash,
                target_id: drawer_id.clone(),
                provenance: None,
            })
            .unwrap()
        {
            ReceiptOutcome::Fresh(_) => {}
            other => panic!("expected Fresh, got {other:?}"),
        }
        receipts
            .set_receipt_details(op, &json!({"wing": "wing_alpha", "room": "delete-recover"}))
            .unwrap();
        let deleted = harness
            .state
            .storage
            .drawer_store()
            .delete_drawers(std::slice::from_ref(&DrawerId::new(&drawer_id).unwrap()))
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        let delete_uri = format!("/v1/drawers/{drawer_id}?operation_id={op}");

        // Prove the precondition: no `drawer_deleted` event exists for the drawer yet.
        let before = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", ALICE_TOKEN))
            .await
            .unwrap();
        let before_events = body_json(before).await["events"].as_array().unwrap().clone();
        assert!(
            !before_events
                .iter()
                .any(|e| e["event_type"] == "drawer_deleted" && e["entity_id"] == drawer_id),
            "precondition: no deletion event must exist: {before_events:?}"
        );

        // Retry the same operation_id: recovery must complete the receipt and restore the event.
        let retry_req = Request::builder()
            .method(Method::DELETE)
            .uri(&delete_uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let retry_resp = harness.router.clone().oneshot(retry_req).await.unwrap();
        assert_eq!(retry_resp.status(), StatusCode::OK);
        assert_eq!(body_json(retry_resp).await["success"], true);

        let receipt = receipts.get_receipt(op).unwrap().expect("receipt exists");
        assert_eq!(receipt.status, agentpalace_storage::ReceiptState::Completed);
        assert_eq!(
            receipt.details.as_ref().and_then(|v| v.get("wing")),
            Some(&json!("wing_alpha"))
        );
        assert_eq!(
            receipt.details.as_ref().and_then(|v| v.get("room")),
            Some(&json!("delete-recover"))
        );

        // Exactly one restored event, carrying wing and room in its details.
        let after = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", ALICE_TOKEN))
            .await
            .unwrap();
        let after_events = body_json(after).await["events"].as_array().unwrap().clone();
        let deleted_events: Vec<&Value> = after_events
            .iter()
            .filter(|e| e["event_type"] == "drawer_deleted" && e["entity_id"] == drawer_id)
            .collect();
        assert_eq!(deleted_events.len(), 1, "exactly one deletion event: {after_events:?}");
        assert_eq!(deleted_events[0]["details"]["wing"], "wing_alpha");
        assert_eq!(deleted_events[0]["details"]["room"], "delete-recover");

        // A scoped change read of wing_alpha must see it. Group C filtering fails closed, so a
        // wing-less event would be hidden here — visibility is itself proof the wing was
        // restored, not just the event.
        let scoped = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        let scoped_events = body_json(scoped).await["events"].as_array().unwrap().clone();
        assert!(
            scoped_events.iter().any(|e| e["event_type"] == "drawer_deleted"
                && e["entity_id"] == drawer_id
                && e["details"]["wing"] == "wing_alpha"),
            "scoped reader must see the restored wing-scoped event: {scoped_events:?}"
        );

        // Replay is idempotent and never double-restores the event.
        let replay_req = Request::builder()
            .method(Method::DELETE)
            .uri(&delete_uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let replay_resp = harness.router.clone().oneshot(replay_req).await.unwrap();
        assert_eq!(replay_resp.status(), StatusCode::OK);
        let final_feed = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", ALICE_TOKEN))
            .await
            .unwrap();
        let final_events = body_json(final_feed).await["events"].as_array().unwrap().clone();
        let final_deleted: Vec<&Value> = final_events
            .iter()
            .filter(|e| e["event_type"] == "drawer_deleted" && e["entity_id"] == drawer_id)
            .collect();
        assert_eq!(final_deleted.len(), 1, "replay must not double-restore: {final_events:?}");
    }

    #[tokio::test]
    async fn delete_recovery_does_not_remove_a_recreated_drawer() {
        let harness = make_harness().await;
        let drawer_id = "reused-delete-target-0001";
        let original = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_alpha",
                    "room": "delete-recreated",
                    "content": "original content before the delete",
                    "drawer_id": drawer_id,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(original.status(), StatusCode::OK);
        let original_record = harness
            .state
            .storage
            .drawer_store()
            .get_drawer(&DrawerId::new(drawer_id).unwrap())
            .await
            .unwrap()
            .expect("original drawer exists");

        let op = "op-delete-recreated-1";
        let receipts = harness.state.storage.receipt_store();
        let request_hash = mutation_request_hash(&[("drawer_id", json!(drawer_id))]);
        assert!(matches!(
            receipts
                .begin_receipt(&NewReceipt {
                    operation_key: OwnerScopedKey::new(None, op).unwrap(),
                    operation_kind: RECEIPT_KIND_DRAWER_DELETE.to_owned(),
                    request_hash,
                    target_id: drawer_id.to_owned(),
                    provenance: None,
                })
                .unwrap(),
            ReceiptOutcome::Fresh(_)
        ));
        receipts
            .set_receipt_details(
                op,
                &json!({
                    "wing": original_record.wing.as_str(),
                    "room": original_record.room.as_str(),
                    "incarnation": {
                        "filed_at": format_rfc3339(original_record.filed_at).unwrap(),
                        "content_hash": original_record.content_hash,
                    },
                }),
            )
            .unwrap();
        let deleted = harness
            .state
            .storage
            .drawer_store()
            .delete_drawers(std::slice::from_ref(&DrawerId::new(drawer_id).unwrap()))
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        // The caller reuses the id for a new incarnation before the pending delete is retried.
        let replacement = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_alpha",
                    "room": "delete-recreated",
                    "content": "replacement content after the delete",
                    "drawer_id": drawer_id,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(replacement.status(), StatusCode::OK);

        let retry = harness
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/v1/drawers/{drawer_id}?operation_id={op}"))
                    .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(body_json(retry).await["success"], true);

        let remaining = harness
            .state
            .storage
            .drawer_store()
            .get_drawer(&DrawerId::new(drawer_id).unwrap())
            .await
            .unwrap()
            .expect("replacement drawer must survive old delete recovery");
        assert_eq!(remaining.content, "replacement content after the delete");
        assert_eq!(
            receipts.get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Completed
        );
    }

    #[tokio::test]
    async fn delete_receipt_replay_is_masked_when_token_cannot_delete_receipt_wing() {
        let harness = make_harness().await;
        let add = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_beta",
                    "room": "receipt-auth",
                    "content": "receipt authorization replay content",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(add.status(), StatusCode::OK);
        let drawer_id = body_json(add).await["drawer_id"].as_str().unwrap().to_owned();
        let op = "op-delete-replay-auth-1";
        let uri = format!("/v1/drawers/{drawer_id}?operation_id={op}");

        let deleted = harness
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(&uri)
                    .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);

        // The receipt proves a delete in wing_beta, but the scoped token can only delete
        // wing_alpha. Replaying the stored success must be masked as not-found.
        let replay = harness
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(&uri)
                    .header(header::AUTHORIZATION, format!("Bearer {SCOPED_ALPHA_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            harness.state.storage.receipt_store().get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Completed,
            "an unauthorized replay must not mutate the completed receipt"
        );
    }

    #[tokio::test]
    async fn kg_add_with_operation_id_replays_without_duplicating_fact() {
        let harness = make_harness().await;

        let op = "op-kg-add-1";
        let payload = json!({
            "subject": "Riley",
            "predicate": "practices",
            "object": "Chess",
            "valid_from": "2026-02-01",
            "operation_id": op,
        });
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_body = body_json(first).await;
        assert_eq!(first_body["success"], true);
        let triple_id = first_body["triple_id"].as_str().unwrap().to_owned();

        // Identical replay returns the same triple id and does not duplicate the fact.
        let replay = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/kg/facts", ALICE_TOKEN, payload))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay_body = body_json(replay).await;
        assert_eq!(replay_body["triple_id"], triple_id);

        // Exactly one fact row for the triple.
        let query_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/query",
                ALICE_TOKEN,
                json!({"entity": "Riley", "direction": "outgoing"}),
            ))
            .await
            .unwrap();
        let query_body = body_json(query_resp).await;
        assert_eq!(query_body["count"], 1, "replayed kg add must not duplicate the fact");

        // Same operation id, different request → conflict.
        let bad = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                json!({
                    "subject": "Riley",
                    "predicate": "practices",
                    "object": "Tennis",
                    "operation_id": op,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(bad).await["code"], "operation_id_conflict");
    }

    #[tokio::test]
    async fn kg_add_recovers_pending_receipt_with_preapplied_effect() {
        let harness = make_harness().await;

        let op = "op-kg-add-recover-1";
        let payload = json!({
            "subject": "Robin",
            "predicate": "runs",
            "object": "Marathon",
            "operation_id": op,
        });
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let triple_id = body_json(first).await["triple_id"].as_str().unwrap().to_owned();

        // Rewind the completed receipt to pending and remove its event — the crash signature of
        // "fact applied and event/receipt completion were never durable". Recovery must detect
        // the effect and restore the event without duplicating the fact.
        let sqlite_path = harness.state.storage.layout().sqlite_path.clone();
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
            conn.execute(
                "DELETE FROM change_log WHERE entity_id=?1 AND event_type='kg_fact_added'",
                [triple_id.as_str()],
            )
            .unwrap();
        }
        assert_eq!(
            harness.state.storage.receipt_store().get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Pending
        );

        let recovered = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/kg/facts", ALICE_TOKEN, payload))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        let recovered_body = body_json(recovered).await;
        assert_eq!(recovered_body["triple_id"], triple_id);

        // The fact still exists exactly once.
        let query_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/query",
                ALICE_TOKEN,
                json!({"entity": "Robin", "direction": "outgoing"}),
            ))
            .await
            .unwrap();
        assert_eq!(body_json(query_resp).await["count"], 1);

        assert_eq!(
            harness.state.storage.receipt_store().get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Completed
        );
        let restored = harness
            .state
            .storage
            .operational_store()
            .get_changes_since(OffsetDateTime::UNIX_EPOCH, 10_000)
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == "kg_fact_added" && event.entity_id == triple_id)
            .count();
        assert_eq!(restored, 1, "KG add recovery must restore its missing event exactly once");
    }

    #[tokio::test]
    async fn kg_invalidate_with_operation_id_is_idempotent() {
        let harness = make_harness().await;

        let add_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                json!({"subject": "Sam", "predicate": "manages", "object": "Team"}),
            ))
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::OK);

        let op = "op-kg-invalidate-1";
        let payload = json!({
            "subject": "Sam",
            "predicate": "manages",
            "object": "Team",
            "ended": "2026-07-01",
            "operation_id": op,
        });
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_body = body_json(first).await;
        assert!(first_body["invalidated"].as_u64().unwrap() > 0);

        // Replay returns the stored success response.
        let replay = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                payload,
            ))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        assert_eq!(body_json(replay).await["success"], true);

        // Invalidate of a never-added triple under an operation id is a converged success.
        let never_added = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                json!({
                    "subject": "Nobody",
                    "predicate": "owns",
                    "object": "Nothing",
                    "operation_id": "op-kg-invalidate-2",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(never_added.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn kg_invalidate_recovery_restores_missing_event_when_effect_is_already_gone() {
        let harness = make_harness().await;
        let add = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                json!({"subject": "RecoverInvalidate", "predicate": "owns", "object": "Item"}),
            ))
            .await
            .unwrap();
        assert_eq!(add.status(), StatusCode::OK);

        let op = "op-kg-invalidate-recover-event-1";
        let payload = json!({
            "subject": "RecoverInvalidate",
            "predicate": "owns",
            "object": "Item",
            "ended": "2026-08-01",
            "operation_id": op,
        });
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(body_json(first).await["invalidated"], 1);

        let sqlite_path = harness.state.storage.layout().sqlite_path.clone();
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
            conn.execute(
                "DELETE FROM change_log WHERE entity_id=?1 AND event_type='kg_fact_invalidated'",
                ["RecoverInvalidate → owns → Item"],
            )
            .unwrap();
        }

        let recovered = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                payload,
            ))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        assert_eq!(body_json(recovered).await["success"], true);

        let restored = harness
            .state
            .storage
            .operational_store()
            .get_changes_since(OffsetDateTime::UNIX_EPOCH, 10_000)
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.event_type == "kg_fact_invalidated"
                    && event.entity_id == "RecoverInvalidate → owns → Item"
            })
            .count();
        assert_eq!(restored, 1, "recovery must restore the invalidation event exactly once");
    }

    #[tokio::test]
    async fn kg_invalidate_recovery_reuses_pinned_implicit_end_date() {
        let harness = make_harness().await;
        let add = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                json!({"subject": "PinnedDate", "predicate": "owns", "object": "Item"}),
            ))
            .await
            .unwrap();
        assert_eq!(add.status(), StatusCode::OK);

        let op = "op-kg-invalidate-pinned-date-1";
        let request_hash = mutation_request_hash(&[
            ("subject", json!("PinnedDate")),
            ("predicate", json!("owns")),
            ("object", json!("Item")),
            ("ended", json!(Option::<String>::None)),
        ]);
        let receipts = harness.state.storage.receipt_store();
        assert!(matches!(
            receipts
                .begin_receipt(&NewReceipt {
                    operation_key: OwnerScopedKey::new(None, op).unwrap(),
                    operation_kind: RECEIPT_KIND_KG_INVALIDATE.to_owned(),
                    request_hash,
                    target_id: canonical_kg_triple("PinnedDate", "owns", "Item"),
                    provenance: None,
                })
                .unwrap(),
            ReceiptOutcome::Fresh(_)
        ));
        // Model the first attempt resolving an omitted date, then crashing before
        // applying the graph mutation. The retry must use this durable date even
        // if the wall clock has crossed midnight.
        receipts.set_receipt_details(op, &json!({"ended": "2026-01-02"})).unwrap();

        let retry = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                json!({
                    "subject": "PinnedDate",
                    "predicate": "owns",
                    "object": "Item",
                    "operation_id": op,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(body_json(retry).await["ended"], "2026-01-02");

        let runtime = KnowledgeGraphRuntime::new(harness.state.storage.operational_store());
        let rows = runtime.query_entity("PinnedDate", None, QueryDirection::Outgoing).unwrap();
        assert_eq!(
            rows.iter().find(|row| row.object == "Item").and_then(|row| row.valid_to.as_deref()),
            Some("2026-01-02")
        );
        let events = harness
            .state
            .storage
            .operational_store()
            .get_changes_since(OffsetDateTime::UNIX_EPOCH, 10_000)
            .unwrap();
        assert!(events.iter().any(|event| {
            event.event_type == "kg_fact_invalidated"
                && event
                    .details_json
                    .as_deref()
                    .is_some_and(|details| details.contains("2026-01-02"))
        }));
    }

    #[tokio::test]
    async fn kg_invalidate_recovery_does_not_emit_event_before_effect() {
        let harness = make_harness().await;
        let add = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                json!({"subject": "PreEffect", "predicate": "owns", "object": "Item"}),
            ))
            .await
            .unwrap();
        assert_eq!(add.status(), StatusCode::OK);

        // Make the fact inactive before the operation receipt exists. This models a pending
        // receipt left by a crash immediately after begin_receipt, before invalidation ran.
        let ended = OffsetDateTime::now_utc().date().previous_day().unwrap();
        let runtime = KnowledgeGraphRuntime::new(harness.state.storage.operational_store());
        assert_eq!(
            runtime
                .invalidate("PreEffect", "owns", "Item", ended, OffsetDateTime::now_utc())
                .unwrap(),
            1
        );

        let op = "op-kg-invalidate-pre-effect-1";
        let ended_text = format_date(ended);
        let receipts = harness.state.storage.receipt_store();
        assert!(matches!(
            receipts
                .begin_receipt(&NewReceipt {
                    operation_key: OwnerScopedKey::new(None, op).unwrap(),
                    operation_kind: RECEIPT_KIND_KG_INVALIDATE.to_owned(),
                    request_hash: mutation_request_hash(&[
                        ("subject", json!("PreEffect")),
                        ("predicate", json!("owns")),
                        ("object", json!("Item")),
                        ("ended", json!(Some(ended_text.clone()))),
                    ]),
                    target_id: canonical_kg_triple("PreEffect", "owns", "Item"),
                    provenance: None,
                })
                .unwrap(),
            ReceiptOutcome::Fresh(_)
        ));
        // The date is pinned, but there is deliberately no post-effect marker.
        receipts.set_receipt_details(op, &json!({"ended": ended_text})).unwrap();

        let retry = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                json!({
                    "subject": "PreEffect",
                    "predicate": "owns",
                    "object": "Item",
                    "ended": format_date(ended),
                    "operation_id": op,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(body_json(retry).await["invalidated"], 0);

        let events = harness
            .state
            .storage
            .operational_store()
            .get_changes_since(OffsetDateTime::UNIX_EPOCH, 10_000)
            .unwrap();
        assert!(!events.iter().any(|event| {
            event.event_type == "kg_fact_invalidated"
                && event.entity_id == "PreEffect → owns → Item"
        }));
    }

    #[tokio::test]
    async fn kg_receipt_with_long_fields_succeeds_without_exceeding_target_length_limit() {
        let harness = make_harness().await;

        let subject = format!("Subject_{}", "s".repeat(120));
        let predicate = format!("predicate_{}", "p".repeat(120));
        let object = format!("Object_{}", "o".repeat(120));

        let op = "op-kg-long-fields-1";
        let payload = json!({
            "subject": subject,
            "predicate": predicate,
            "object": object,
            "operation_id": op,
        });

        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_body = body_json(first).await;
        assert_eq!(first_body["success"], true);
        let triple_id = first_body["triple_id"].as_str().unwrap().to_owned();

        // Stored receipt target_id is fixed-length and within limits.
        let receipt =
            harness.state.storage.receipt_store().get_receipt(op).unwrap().expect("receipt exists");
        assert_eq!(receipt.status, agentpalace_storage::ReceiptState::Completed);
        assert_eq!(receipt.target_id, canonical_kg_triple(&subject, &predicate, &object));
        assert!(receipt.target_id.starts_with("kg:"));
        assert!(receipt.target_id.len() <= 256);

        // Identical replay succeeds and returns the same response.
        let replay = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts",
                ALICE_TOKEN,
                payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay_body = body_json(replay).await;
        assert_eq!(replay_body["triple_id"], triple_id);

        // Rewind receipt to pending (simulating crash) and verify retry recovers cleanly.
        let sqlite_path = harness.state.storage.layout().sqlite_path.clone();
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
        }
        let recovered = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/kg/facts", ALICE_TOKEN, payload))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        let recovered_body = body_json(recovered).await;
        assert_eq!(recovered_body["triple_id"], triple_id);

        // Invalidate with long fields and operation_id also succeeds and replays.
        let inv_op = "op-kg-inv-long-fields-1";
        let inv_payload = json!({
            "subject": subject,
            "predicate": predicate,
            "object": object,
            "ended": "2026-08-01",
            "operation_id": inv_op,
        });
        let inv_first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                inv_payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(inv_first.status(), StatusCode::OK);

        let inv_receipt = harness
            .state
            .storage
            .receipt_store()
            .get_receipt(inv_op)
            .unwrap()
            .expect("invalidate receipt exists");
        assert_eq!(inv_receipt.status, agentpalace_storage::ReceiptState::Completed);
        assert_eq!(inv_receipt.target_id, canonical_kg_triple(&subject, &predicate, &object));
        assert!(inv_receipt.target_id.starts_with("kg:"));
        assert!(inv_receipt.target_id.len() <= 256);

        let inv_replay = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/facts/invalidate",
                ALICE_TOKEN,
                inv_payload,
            ))
            .await
            .unwrap();
        assert_eq!(inv_replay.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn add_recovers_pending_receipt_after_crash_without_effect() {
        let harness = make_harness().await;

        // Simulate a crash that happened *after* begin_receipt but *before* the mutation applied:
        // a pending receipt exists with the exact request hash the handler will compute, and the
        // target drawer does not exist yet. The retry must re-apply the mutation and complete.
        let op = "op-add-recover-1";
        let drawer_id = "recover-target-without-effect-0001";
        let hash = mutation_request_hash(&[
            ("wing", json!("wing_code")),
            ("room", json!("idem-test")),
            ("content", json!("recover pending receipt content")),
            ("source_file", json!(Option::<String>::None)),
            ("effective_added_by", json!("alice")),
            ("drawer_id", json!(Some(drawer_id.to_owned()))),
        ]);
        let receipts = harness.state.storage.receipt_store();
        let outcome = receipts
            .begin_receipt(&agentpalace_storage::NewReceipt {
                    operation_key: OwnerScopedKey::new(None, op).unwrap(),
                operation_kind: agentpalace_storage::RECEIPT_KIND_DRAWER_ADD.to_owned(),
                request_hash: hash,
                target_id: drawer_id.to_owned(),
                provenance: None,
            })
            .unwrap();
        assert!(matches!(outcome, agentpalace_storage::ReceiptOutcome::Fresh(_)));

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code",
                    "room": "idem-test",
                    "content": "recover pending receipt content",
                    "drawer_id": Some(drawer_id),
                    "operation_id": op,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["success"], true);
        assert_eq!(body["drawer_id"], drawer_id);

        let receipt = receipts.get_receipt(op).unwrap().unwrap();
        assert_eq!(receipt.status, agentpalace_storage::ReceiptState::Completed);
        assert_eq!(receipt.target_id, drawer_id);

        // The mutation took effect exactly once.
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{drawer_id}"), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn add_recovers_pending_receipt_with_preapplied_effect_detects_mismatch() {
        let harness = make_harness().await;

        let op = "op-add-recover-mismatch-1";
        let payload = json!({
            "wing": "wing_code",
            "room": "idem-test",
            "content": "original drawer content",
            "operation_id": op,
        });

        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, payload.clone()))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let drawer_id = body_json(first).await["drawer_id"].as_str().unwrap().to_owned();

        // Rewind receipt to pending (simulating crash before completion).
        let sqlite_path = harness.state.storage.layout().sqlite_path.clone();
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
        }

        // Matching recovery succeeds.
        let recovered = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, payload.clone()))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        assert_eq!(body_json(recovered).await["drawer_id"], drawer_id);

        // Rewind receipt to pending again.
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
        }

        // Mismatched content on the recovered drawer in the database triggers Conflict.
        // Update the receipt request hash to match a modified request payload, but keep target_id pointing to the existing drawer.
        let mismatched_payload = json!({
            "wing": "wing_code",
            "room": "idem-test",
            "content": "different content entirely",
            "drawer_id": drawer_id,
            "operation_id": op,
        });
        let mismatched_hash = mutation_request_hash(&[
            ("wing", json!("wing_code")),
            ("room", json!("idem-test")),
            ("content", json!("different content entirely")),
            ("source_file", json!(Option::<String>::None)),
            ("added_by", json!(Option::<String>::None)),
            ("drawer_id", json!(Some(drawer_id.clone()))),
        ]);
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET request_hash=?1 WHERE operation_id=?2",
                rusqlite::params![mismatched_hash, op],
            )
            .unwrap();
        }

        let conflict_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                mismatched_payload,
            ))
            .await
            .unwrap();
        assert_eq!(conflict_resp.status(), StatusCode::CONFLICT);
        let conflict_body = body_json(conflict_resp).await;
        assert_eq!(conflict_body["code"], "operation_id_conflict");
    }

    #[tokio::test]
    async fn add_recovery_rejects_mismatched_source_file_and_added_by() {
        let harness = make_harness().await;
        let op = "op-add-recover-metadata-mismatch-1";
        let original = json!({
            "wing": "wing_code",
            "room": "metadata-recovery",
            "content": "metadata recovery content",
            "source_file": "original.md",
            "added_by": "importer",
            "operation_id": op,
        });
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, original))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let drawer_id = body_json(first).await["drawer_id"].as_str().unwrap().to_owned();

        let sqlite_path = harness.state.storage.layout().sqlite_path.clone();
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
        }

        // Rewind the request hash to the metadata-mismatched retry so the handler reaches its
        // pre-applied-effect validation instead of stopping at the receipt hash conflict.
        let mismatched = json!({
            "wing": "wing_code",
            "room": "metadata-recovery",
            "content": "metadata recovery content",
            "source_file": "different.md",
            "added_by": "other-importer",
            "drawer_id": drawer_id,
            "operation_id": op,
        });
        let mismatched_hash = mutation_request_hash(&[
            ("wing", json!("wing_code")),
            ("room", json!("metadata-recovery")),
            ("content", json!("metadata recovery content")),
            ("source_file", json!(Some("different.md"))),
            ("added_by", json!(Some("other-importer"))),
            ("drawer_id", json!(Some(drawer_id.clone()))),
        ]);
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET request_hash=?1 WHERE operation_id=?2",
                rusqlite::params![mismatched_hash, op],
            )
            .unwrap();
        }

        let conflict = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, mismatched))
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(conflict).await["code"], "operation_id_conflict");
        assert_eq!(
            harness.state.storage.receipt_store().get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Pending
        );
    }

    #[tokio::test]
    async fn add_recovers_pending_receipt_with_preapplied_effect() {
        let harness = make_harness().await;

        // First apply the mutation fully (drawer exists, receipt completed), then rewind the
        // receipt to `pending` — the durable signature of a crash between the storage commit and
        // the `complete_receipt` call. The retry must detect the effect via the target's stable
        // state and converge without creating a second drawer.
        let op = "op-add-recover-2";
        let drawer_id = "recover-target-preapplied-0002";
        let first_uri_payload = json!({
            "wing": "wing_code",
            "room": "idem-test",
            "content": "recover preapplied effect content",
            "drawer_id": Some(drawer_id),
            "operation_id": op,
        });
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                first_uri_payload,
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(body_json(first).await["drawer_id"], drawer_id);

        let sqlite_path = harness.state.storage.layout().sqlite_path.clone();
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
        }
        assert_eq!(
            harness.state.storage.receipt_store().get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Pending,
            "precondition: receipt rewound to pending"
        );

        let second = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_code",
                    "room": "idem-test",
                    "content": "recover preapplied effect content",
                    "drawer_id": Some(drawer_id),
                    "operation_id": op,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let second_body = body_json(second).await;
        assert_eq!(second_body["success"], true);
        assert_eq!(second_body["drawer_id"], drawer_id);

        // The pending receipt completed again, and only one drawer exists under the target id.
        assert_eq!(
            harness.state.storage.receipt_store().get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Completed
        );
        let all = harness
            .state
            .storage
            .drawer_store()
            .list_drawers(&DrawerFilter::default())
            .await
            .unwrap();
        let duplicates =
            all.iter().filter(|drawer| drawer.id.as_str() == drawer_id).collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 1, "recovery must not duplicate the drawer");
    }

    // Crash window for operation-aware adds: the drawer committed but the
    // `drawer_added` change event never landed before the crash. Recovery must
    // restore exactly one event with scoped wing/room details before completing
    // the receipt — and a repeated recovery (a second crash after the restore)
    // must not duplicate it.
    #[tokio::test]
    async fn add_recovery_restores_missing_drawer_added_event_exactly_once() {
        let harness = make_harness().await;

        let op = "op-add-recover-event-1";
        let drawer_id = "recover-missing-event-0001";
        let payload = json!({
            "wing": "wing_code",
            "room": "idem-test",
            "content": "recover missing event content",
            "drawer_id": Some(drawer_id),
            "operation_id": op,
        });

        // First attempt applies fully: drawer, change event, and completed receipt.
        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, payload.clone()))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(body_json(first).await["drawer_id"], drawer_id);

        let sqlite_path = harness.state.storage.layout().sqlite_path.clone();
        // Rewind to the crash signature: drawer committed, event missing, receipt pending.
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "DELETE FROM change_log WHERE entity_id=?1 AND event_type='drawer_added'",
                [drawer_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
        }

        // Recovery succeeds and restores exactly one event with scoped metadata.
        let recovered = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, payload.clone()))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        assert_eq!(body_json(recovered).await["drawer_id"], drawer_id);
        assert_eq!(
            harness.state.storage.receipt_store().get_receipt(op).unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Completed
        );

        let restored_events = |harness: &Harness| -> Vec<ChangeEvent> {
            harness
                .state
                .storage
                .operational_store()
                .get_changes_since(OffsetDateTime::UNIX_EPOCH, 10_000)
                .unwrap()
                .into_iter()
                .filter(|e| e.event_type == "drawer_added" && e.entity_id == drawer_id)
                .collect()
        };

        let restored = restored_events(&harness);
        assert_eq!(restored.len(), 1, "recovery must restore exactly one drawer_added event");
        assert_eq!(restored[0].actor.as_deref(), Some("alice"));
        let details: Value =
            serde_json::from_str(restored[0].details_json.as_deref().unwrap_or_default()).unwrap();
        assert_eq!(details["wing"], "wing_code");
        assert_eq!(details["room"], "idem-test");

        // A second crash after the restore (receipt rewound again) must not duplicate the
        // event: the atomic append-if-absent restore sees the already-restored event.
        {
            let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
            conn.execute(
                "UPDATE mutation_receipts SET status='pending', response_json=NULL, completed_at=NULL \
                 WHERE operation_id=?1",
                [op],
            )
            .unwrap();
        }
        let again = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers", ALICE_TOKEN, payload))
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(restored_events(&harness).len(), 1, "repeated recovery must not duplicate");
    }

    /// URL-encodes the cursor string so it can be embedded in a query string.
    fn urlencoded(s: &str) -> String {
        s.chars()
            .flat_map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                    vec![ch]
                } else {
                    let encoded = format!("%{:02X}", ch as u32);
                    encoded.chars().collect::<Vec<_>>()
                }
            })
            .collect()
    }

    // ─── Scoped-token authorization (issue #102 Stage 2) ─────────────────────

    /// Seeds one drawer in `wing_alpha` (room `alpha-room`) and one in
    /// `wing_beta` (room `beta-room`) via the unrestricted `alice` token, for
    /// Group C filtering tests and Group B wrong/right-wing tests. Returns
    /// the two drawer ids `(alpha_id, beta_id)`.
    async fn seed_two_wings(harness: &Harness) -> (String, String) {
        let mut ids = Vec::with_capacity(2);
        for (wing, room, content) in [
            ("wing_alpha", "alpha-room", "alpha wing content about rust programming patterns"),
            ("wing_beta", "beta-room", "beta wing content about javascript tooling ecosystems"),
        ] {
            let resp = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/drawers",
                    ALICE_TOKEN,
                    json!({"wing": wing, "room": room, "content": content}),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "seeding {wing} failed");
            let body = body_json(resp).await;
            ids.push(body["drawer_id"].as_str().unwrap().to_owned());
        }
        (ids[0].clone(), ids[1].clone())
    }

    /// Seeds `count` drawers into `wing`, each containing `"rust"` so every
    /// one lands in the same deterministic-stub embedding bucket (see
    /// `DeterministicStubProvider::vector_for`) and therefore ties for
    /// similarity against a matching query. Written via `/v1/ingest/batch`
    /// rather than `POST /v1/drawers` because the latter runs near-duplicate
    /// detection — seeding several same-bucket drawers through it would 409
    /// on everything after the first. Used by the pagination-completeness
    /// tests below, which need many tied candidates to exercise ranking and
    /// the over-fetch heuristic.
    async fn seed_rust_bucket_drawers(harness: &Harness, wing: &str, count: usize) {
        let files: Vec<Value> = (0..count)
            .map(|i| {
                json!({
                    "relative_path": format!("{wing}/pagination-{i}.txt"),
                    "content_hash": format!("ch-{wing}-{i}"),
                    "chunks": [{
                        "chunk_index": 0,
                        "room": "pagination",
                        "text": format!("rust pagination filler content number {i}"),
                    }],
                })
            })
            .collect();
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": wing,
                    "repo_id": format!("github.com/acme/{wing}-pagination"),
                    "files": files,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "seeding {wing} failed");
    }

    // Grandfathering (absent `scopes` = unrestricted), one route per group.

    #[tokio::test]
    async fn grandfathered_token_covers_group_a_write() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_any", "room": "r", "content": "grandfathering group a write proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn grandfathered_token_covers_group_b_get() {
        let harness = make_harness().await;
        let add_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_any", "room": "r", "content": "grandfathering group b get proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::OK);
        let drawer_id = body_json(add_resp).await["drawer_id"].as_str().unwrap().to_owned();

        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{drawer_id}"), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn grandfathered_token_covers_group_d_kg_query() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/query",
                ALICE_TOKEN,
                json!({"entity": "GrandfatherProof", "direction": "outgoing"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    // Group C's grandfathering is covered by the `alice` assertions inside
    // the `group_c_*_filters_to_visible_wings` tests below.

    // `scopes: []` is a deliberate lockout, distinct from absent `scopes`.

    #[tokio::test]
    async fn empty_scopes_denied_distinct_from_absent_scopes() {
        let harness = make_harness().await;

        // Absent scopes (alice): unrestricted.
        let alice_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/query",
                ALICE_TOKEN,
                json!({"entity": "ScopeDistinctionProof", "direction": "outgoing"}),
            ))
            .await
            .unwrap();
        assert_eq!(alice_resp.status(), StatusCode::OK, "absent scopes must be unrestricted");

        // Explicit empty scopes (locked): denied, on the exact same route.
        let locked_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/kg/query",
                LOCKED_TOKEN,
                json!({"entity": "ScopeDistinctionProof", "direction": "outgoing"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            locked_resp.status(),
            StatusCode::FORBIDDEN,
            "`scopes: []` must not behave like absent scopes"
        );
    }

    #[tokio::test]
    async fn locked_token_denied_on_group_a() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                LOCKED_TOKEN,
                json!({"query": "anything"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    // Group A: wrong wing -> 403, right wing -> 200. Covers both the
    // body-derived wing routes named explicitly in the design doc
    // (`POST /v1/drawers`, `POST /v1/ingest/batch`) plus search (body,
    // optional wing) and list (query, optional wing).

    #[tokio::test]
    async fn scoped_token_group_a_search_wing_enforcement() {
        let harness = make_harness().await;

        let wrong = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                SCOPED_ALPHA_TOKEN,
                json!({"query": "anything", "wing": "wing_beta"}),
            ))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN, "wrong wing must be 403 on Group A");

        let right = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                SCOPED_ALPHA_TOKEN,
                json!({"query": "anything", "wing": "wing_alpha"}),
            ))
            .await
            .unwrap();
        assert_eq!(right.status(), StatusCode::OK, "right wing must be 200");
    }

    #[tokio::test]
    async fn scoped_token_group_a_add_wing_enforcement() {
        let harness = make_harness().await;

        let wrong = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                SCOPED_ALPHA_TOKEN,
                json!({"wing": "wing_beta", "room": "r", "content": "wrong wing add attempt content"}),
            ))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

        let right = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                SCOPED_ALPHA_TOKEN,
                json!({"wing": "wing_alpha", "room": "r", "content": "right wing add attempt content"}),
            ))
            .await
            .unwrap();
        assert_eq!(right.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn scoped_token_group_a_ingest_wing_enforcement() {
        let harness = make_harness().await;
        let file = |path: &str| {
            json!({
                "relative_path": path,
                "content_hash": format!("ch-{path}"),
                "chunks": [{"chunk_index": 0, "room": "backend", "text": "ingest scope enforcement content"}],
            })
        };

        let wrong = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                SCOPED_ALPHA_TOKEN,
                json!({"wing": "wing_beta", "repo_id": "github.com/acme/x", "files": [file("a.rs")]}),
            ))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

        let right = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                SCOPED_ALPHA_TOKEN,
                json!({"wing": "wing_alpha", "repo_id": "github.com/acme/x", "files": [file("b.rs")]}),
            ))
            .await
            .unwrap();
        assert_eq!(right.status(), StatusCode::OK);
        let body = body_json(right).await;
        assert_eq!(body["files"][0]["status"], "ingested");
    }

    #[tokio::test]
    async fn scoped_token_group_a_list_query_wing_enforcement() {
        let harness = make_harness().await;
        seed_two_wings(&harness).await;

        let wrong = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/drawers?wing=wing_beta", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

        let right = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/drawers?wing=wing_alpha", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(right.status(), StatusCode::OK);
        let body = body_json(right).await;
        assert_eq!(body["drawers"].as_array().unwrap().len(), 1);
    }

    // Group B: wrong wing -> 404 (not 403); right wing -> 200.

    #[tokio::test]
    async fn scoped_token_group_b_get_wrong_wing_returns_404() {
        let harness = make_harness().await;
        let (_alpha_id, beta_id) = seed_two_wings(&harness).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{beta_id}"), SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "Group B masks scope denial as 404, not 403, matching the diary guard"
        );
    }

    #[tokio::test]
    async fn scoped_token_group_b_get_right_wing_returns_200() {
        let harness = make_harness().await;
        let (alpha_id, _beta_id) = seed_two_wings(&harness).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{alpha_id}"), SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn scoped_token_group_b_delete_wrong_wing_returns_404_and_does_not_delete() {
        let harness = make_harness().await;
        let (_alpha_id, beta_id) = seed_two_wings(&harness).await;

        let del_req = Request::builder()
            .method(Method::DELETE)
            .uri(format!("/v1/drawers/{beta_id}"))
            .header(header::AUTHORIZATION, format!("Bearer {SCOPED_ALPHA_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let del_resp = harness.router.clone().oneshot(del_req).await.unwrap();
        assert_eq!(del_resp.status(), StatusCode::NOT_FOUND);

        // Confirm the denied delete did not actually remove the drawer.
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{beta_id}"), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(
            get_resp.status(),
            StatusCode::OK,
            "denied delete must not have removed the drawer"
        );
    }

    // Wrong operation with the right wing -> 403.

    #[tokio::test]
    async fn readonly_scope_wrong_operation_returns_403() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                READONLY_ALPHA_TOKEN,
                json!({"wing": "wing_alpha", "room": "r", "content": "readonly write attempt content"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "a read-only token must not be able to write, even to its own wing"
        );
    }

    // `"*"` wing works.

    #[tokio::test]
    async fn wildcard_wing_scope_allows_any_wing() {
        let harness = make_harness().await;
        seed_two_wings(&harness).await;

        for wing in ["wing_alpha", "wing_beta"] {
            let resp = harness
                .router
                .clone()
                .oneshot(authed_get(&format!("/v1/drawers?wing={wing}"), WILDCARD_TOKEN))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "wildcard scope must authorize {wing}");
        }
    }

    // Wing spelling normalisation: a token scoped to a short-form wing name
    // authorizes a request naming the `wing_`-prefixed form.

    #[tokio::test]
    async fn wing_scope_short_form_normalizes_to_prefixed_request_wing() {
        let harness = make_harness().await;

        let right = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                SHORT_WING_TOKEN,
                json!({"wing": "wing_myproject", "room": "r", "content": "short form wing normalization proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            right.status(),
            StatusCode::OK,
            "`myproject` in the token file must authorize `wing_myproject` in the request"
        );

        let wrong = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                SHORT_WING_TOKEN,
                json!({"wing": "wing_otherproject", "room": "r", "content": "short form wing normalization negative proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    }

    // `normalize_scope_wing` unit coverage: two dimensions, aliased
    // differently. The prefix is aliased (an unprefixed valid entry expands
    // to itself plus a `WING_PREFIX`-prepended sibling, case untouched);
    // case is never aliased (an already-valid entry, prefixed or not, keeps
    // exactly the case it was written with — `wing_MyProject` and
    // `wing_myproject` can be two distinct wings holding different data, and
    // folding one into the other in an authorization grant would be a
    // privilege escalation). See the doc comment on `normalize_scope_wing`
    // for the full precedence.

    #[test]
    fn normalize_scope_wing_prefixed_exact_yields_only_verbatim_case_significant() {
        // Prefixed exact: nothing to alias on the prefix dimension (already
        // has `WING_PREFIX`), and the case dimension is never aliased, so
        // `wing_MyProject` expands to itself alone — NOT also
        // `wing_myproject`, which the pre-fix version incorrectly added.
        assert_eq!(normalize_scope_wing("wing_MyProject").unwrap(), vec!["wing_MyProject"]);
    }

    #[test]
    fn normalize_scope_wing_unprefixed_exact_yields_verbatim_and_prefixed_aliases() {
        // Unprefixed exact. `WingId::new` does not require `WING_PREFIX`, so
        // `project_alpha` is a valid `WingId` on its own — REST-stored wings
        // may legitimately be spelled this way — and must be kept verbatim,
        // with the prefixed spelling added as a second alias (prefix
        // dimension aliased).
        assert_eq!(
            normalize_scope_wing("project_alpha").unwrap(),
            vec!["project_alpha", "wing_project_alpha"]
        );
    }

    #[test]
    fn normalize_scope_wing_unprefixed_mixed_case_preserves_case_in_both_aliases() {
        // Pins the split: prefix aliasing still applies to a mixed-case
        // unprefixed entry, but neither alias it produces folds case —
        // `MyProject` must not become `myproject` on either spelling.
        assert_eq!(normalize_scope_wing("MyProject").unwrap(), vec!["MyProject", "wing_MyProject"]);
    }

    #[test]
    fn normalize_scope_wing_short_form_prefixes_without_folding_case() {
        // Short form, already lowercase, so case-preservation is not visible
        // here — `normalize_scope_wing_unprefixed_mixed_case_preserves_case_in_both_aliases`
        // above is what actually pins that case is untouched. This test
        // pins only that the prefix dimension still aliases: `myproject` is
        // itself a valid `WingId` (verbatim) and gains the `wing_`-prefixed
        // sibling REST/MCP paths may build.
        assert_eq!(normalize_scope_wing("myproject").unwrap(), vec!["myproject", "wing_myproject"]);
    }

    #[test]
    fn normalize_scope_wing_preserves_wildcard() {
        assert_eq!(normalize_scope_wing("*").unwrap(), vec!["*"]);
    }

    // End-to-end proof that case is NOT aliased: a token scoped to an
    // already-prefixed, mixed-case wing id authorizes a request naming that
    // exact wing — and only that exact spelling. A request naming its
    // lowercased form must be rejected: `wing_MyProject` and
    // `wing_myproject` can be two distinct, independently-stored wings, and
    // folding one into the other here would silently widen the grant beyond
    // what the operator wrote — a privilege escalation, not a convenience.

    #[tokio::test]
    async fn wing_scope_exact_prefixed_form_preserved_verbatim_case_significant() {
        let harness = make_harness().await;

        let right = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                UPPERCASE_WING_TOKEN,
                json!({"wing": "wing_MyProject", "room": "r", "content": "uppercase wing verbatim proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            right.status(),
            StatusCode::OK,
            "`wing_MyProject` in the token file must authorize the identical `wing_MyProject` in the request"
        );

        let lowercased = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                UPPERCASE_WING_TOKEN,
                json!({"wing": "wing_myproject", "room": "r", "content": "uppercase wing verbatim negative proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            lowercased.status(),
            StatusCode::FORBIDDEN,
            "a verbatim-form scope must not also grant a case-folded alias — \
             `wing_MyProject` and `wing_myproject` can be two distinct wings"
        );
    }

    // End-to-end proof of the unprefixed-exact case (finding #2): a scope
    // entry with no `WING_PREFIX` authorizes a request naming that exact
    // unprefixed wing, matching how REST paths build wings with `WingId::new`
    // (verbatim, no transform) rather than `WingId::normalized`.

    #[tokio::test]
    async fn wing_scope_unprefixed_exact_authorizes_unprefixed_request_wing() {
        let harness = make_harness().await;

        let unprefixed = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                UNPREFIXED_WING_TOKEN,
                json!({"wing": "project_gamma", "room": "r", "content": "unprefixed wing verbatim proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            unprefixed.status(),
            StatusCode::OK,
            "`project_gamma` in the token file must authorize the identical unprefixed `project_gamma` in the request"
        );

        let normalized = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                UNPREFIXED_WING_TOKEN,
                json!({"wing": "wing_project_gamma", "room": "r", "content": "rust cli tooling ecosystem documentation for the staging cluster"}),
            ))
            .await
            .unwrap();
        assert_eq!(
            normalized.status(),
            StatusCode::OK,
            "`project_gamma` in the token file must also authorize its normalized alias `wing_project_gamma`"
        );

        let wrong = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                UNPREFIXED_WING_TOKEN,
                json!({"wing": "wing_otherproject", "room": "r", "content": "unprefixed wing negative proof"}),
            ))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    }

    // Group C: filter aggregate routes to visible wings rather than reject.

    #[tokio::test]
    async fn group_c_taxonomy_filters_to_visible_wings() {
        let harness = make_harness().await;
        seed_two_wings(&harness).await;

        let scoped = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/taxonomy", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(scoped.status(), StatusCode::OK);
        let scoped_body = body_json(scoped).await;
        let taxonomy = scoped_body["taxonomy"].as_object().unwrap();
        assert!(taxonomy.contains_key("wing_alpha"));
        assert!(
            !taxonomy.contains_key("wing_beta"),
            "scoped token must not see wing_beta in taxonomy"
        );

        let alice =
            harness.router.clone().oneshot(authed_get("/v1/taxonomy", ALICE_TOKEN)).await.unwrap();
        let alice_body = body_json(alice).await;
        let alice_taxonomy = alice_body["taxonomy"].as_object().unwrap();
        assert!(alice_taxonomy.contains_key("wing_alpha"));
        assert!(
            alice_taxonomy.contains_key("wing_beta"),
            "unrestricted (grandfathered) token must see both wings"
        );
    }

    #[tokio::test]
    async fn group_c_wings_filters_to_visible_wings() {
        let harness = make_harness().await;
        seed_two_wings(&harness).await;

        let scoped = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/wings", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        let scoped_body = body_json(scoped).await;
        let wings = scoped_body["wings"].as_object().unwrap();
        assert!(wings.contains_key("wing_alpha"));
        assert!(!wings.contains_key("wing_beta"));

        let alice =
            harness.router.clone().oneshot(authed_get("/v1/wings", ALICE_TOKEN)).await.unwrap();
        let alice_body = body_json(alice).await;
        let alice_wings = alice_body["wings"].as_object().unwrap();
        assert!(alice_wings.contains_key("wing_alpha"));
        assert!(alice_wings.contains_key("wing_beta"));
    }

    #[tokio::test]
    async fn group_c_rooms_filters_to_visible_wings() {
        let harness = make_harness().await;
        seed_two_wings(&harness).await;

        let scoped = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/rooms", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        let scoped_body = body_json(scoped).await;
        let rooms = scoped_body["rooms"].as_object().unwrap();
        assert!(rooms.contains_key("alpha-room"));
        assert!(!rooms.contains_key("beta-room"), "scoped token must not see wing_beta's rooms");

        let alice =
            harness.router.clone().oneshot(authed_get("/v1/rooms", ALICE_TOKEN)).await.unwrap();
        let alice_body = body_json(alice).await;
        let alice_rooms = alice_body["rooms"].as_object().unwrap();
        assert!(alice_rooms.contains_key("alpha-room"));
        assert!(alice_rooms.contains_key("beta-room"));
    }

    #[tokio::test]
    async fn group_c_changes_filters_to_visible_wings() {
        let harness = make_harness().await;
        let (alpha_id, beta_id) = seed_two_wings(&harness).await;

        let scoped = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        let scoped_body = body_json(scoped).await;
        let scoped_events = scoped_body["events"].as_array().unwrap();
        assert!(scoped_events.iter().any(|e| e["entity_id"] == alpha_id));
        assert!(
            !scoped_events.iter().any(|e| e["entity_id"] == beta_id),
            "scoped token must not see wing_beta's change events: {scoped_events:?}"
        );

        let alice = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", ALICE_TOKEN))
            .await
            .unwrap();
        let alice_body = body_json(alice).await;
        let alice_events = alice_body["events"].as_array().unwrap();
        assert!(alice_events.iter().any(|e| e["entity_id"] == alpha_id));
        assert!(alice_events.iter().any(|e| e["entity_id"] == beta_id));
    }

    // A drawer move (issue #88, `agentpalace_move_drawer`) records one `drawer_moved` event per
    // side, each naming only its own wing: a token scoped to the old wing sees the `out` event
    // and never the destination wing's name, and the reverse.
    #[tokio::test]
    async fn changes_shows_each_side_of_a_drawer_move_only_to_its_own_wing() {
        let harness = make_harness().await;
        let (alpha_id, _) = seed_two_wings(&harness).await;
        let outcome = harness
            .state
            .storage
            .move_drawer(&agentpalace_storage::DrawerMove {
                drawer_id: DrawerId::new(alpha_id.as_str()).unwrap(),
                wing: WingId::new("wing_beta").unwrap(),
                room: None,
                moved_by: "tidier".to_owned(),
                by: None,
                expected_wing: None,
                expected_room: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(outcome, agentpalace_storage::MoveDrawerOutcome::Moved { event_error: None, .. }),
            "{outcome:?}"
        );

        let feed = |token: &'static str| {
            let router = harness.router.clone();
            async move {
                let response =
                    router.oneshot(authed_get("/v1/changes?limit=50", token)).await.unwrap();
                body_json(response).await["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|event| event["event_type"] == "drawer_moved")
                    .cloned()
                    .collect::<Vec<_>>()
            }
        };
        let scoped = feed(SCOPED_ALPHA_TOKEN).await;
        assert_eq!(scoped.len(), 1, "the alpha-scoped token sees the out event only: {scoped:?}");
        assert_eq!(scoped[0]["entity_id"], alpha_id.as_str());
        assert_eq!(scoped[0]["actor"], "tidier");
        let scoped_text = serde_json::to_string(&scoped).unwrap();
        assert!(scoped_text.contains("\"out\""), "{scoped_text}");
        assert!(!scoped_text.contains("wing_beta"), "no destination wing leak: {scoped_text}");

        let alice = feed(ALICE_TOKEN).await;
        assert_eq!(alice.len(), 2, "an unrestricted token sees both sides: {alice:?}");
    }

    // `/v1/changes` must fail CLOSED: an event whose wing cannot be
    // determined (e.g. an older or remote-fallback `drawer_deleted` with no
    // wing in `details_json`) must be hidden from a scoped token, not shown
    // by default. An unrestricted token must still see it.
    #[tokio::test]
    async fn changes_hides_wingless_event_from_scoped_token_but_not_unrestricted() {
        let harness = make_harness().await;

        // Inject a wing-less `drawer_deleted` event directly into the change
        // log, bypassing the server's own routes (which always record wing
        // on delete) to simulate the shape an older palace, or the
        // agentpalace-mcp remote-fallback delete path, could already contain.
        harness
            .state
            .storage
            .operational_store()
            .append_event(&ChangeEvent {
                event_type: "drawer_deleted".to_owned(),
                occurred_at: OffsetDateTime::now_utc(),
                entity_id: "wingless-drawer-deletion-id".to_owned(),
                actor: None,
                details_json: None,
            })
            .unwrap();

        let scoped = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        let scoped_body = body_json(scoped).await;
        let scoped_events = scoped_body["events"].as_array().unwrap();
        assert!(
            !scoped_events.iter().any(|e| e["entity_id"] == "wingless-drawer-deletion-id"),
            "a wing-less event must fail closed (hidden) for a scoped token: {scoped_events:?}"
        );

        let alice = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/changes?limit=50", ALICE_TOKEN))
            .await
            .unwrap();
        let alice_body = body_json(alice).await;
        let alice_events = alice_body["events"].as_array().unwrap();
        assert!(
            alice_events.iter().any(|e| e["entity_id"] == "wingless-drawer-deletion-id"),
            "an unrestricted token must still see it (grandfathering unaffected): {alice_events:?}"
        );
    }

    // `check_duplicate` is Group C, not operation-only: its response can
    // reveal cross-wing content, so matches must be filtered to visible
    // wings, and `is_duplicate` must reflect that filtering, not bypass it.
    #[tokio::test]
    async fn check_duplicate_filters_matches_to_visible_wings() {
        let harness = make_harness().await;
        seed_two_wings(&harness).await;

        // wing_beta's own content verbatim, to maximize the chance the
        // deterministic stub embedding reports it as a near-duplicate.
        let query_content = "beta wing content about javascript tooling ecosystems";

        // Sanity: an unrestricted token does see the wing_beta match.
        let alice_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/check_duplicate",
                ALICE_TOKEN,
                json!({"content": query_content}),
            ))
            .await
            .unwrap();
        assert_eq!(alice_resp.status(), StatusCode::OK);
        let alice_body = body_json(alice_resp).await;
        let alice_matches = alice_body["matches"].as_array().unwrap();
        assert!(
            alice_matches.iter().any(|m| m["wing"] == "wing_beta"),
            "sanity check failed: wing_beta should be a duplicate candidate: {alice_matches:?}"
        );
        assert_eq!(alice_body["is_duplicate"], true);

        // The scoped token (wing_alpha only) must see neither the match nor
        // a true `is_duplicate`, even though the content duplicates a
        // wing_beta drawer almost exactly.
        let scoped_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/check_duplicate",
                SCOPED_ALPHA_TOKEN,
                json!({"content": query_content}),
            ))
            .await
            .unwrap();
        assert_eq!(
            scoped_resp.status(),
            StatusCode::OK,
            "must filter, not 403 — the caller does hold read"
        );
        let scoped_body = body_json(scoped_resp).await;
        let scoped_matches = scoped_body["matches"].as_array().unwrap();
        assert!(
            scoped_matches.iter().all(|m| m["wing"] != "wing_beta"),
            "cross-wing check_duplicate must filter out wings the token cannot see: {scoped_matches:?}"
        );
        assert_eq!(
            scoped_body["is_duplicate"], false,
            "is_duplicate must be computed after filtering, not before — otherwise the boolean \
             alone is a cross-wing content oracle: {scoped_body}"
        );
    }

    // `route_drawers_add`'s own near-duplicate check has the identical shape:
    // it scans every wing via `find_duplicates`, so its 409 response (and the
    // `matches` it carries, with `wing`/`room` per match) would otherwise be
    // a cross-wing content oracle for a scoped writer. Matches outside the
    // caller's visible wings must be filtered out before the 409 decision is
    // made, not after.
    #[tokio::test]
    async fn add_drawer_duplicate_check_filters_to_visible_wings() {
        let harness = make_harness().await;
        seed_two_wings(&harness).await;

        // wing_beta's own content verbatim, so it is a near-duplicate of the
        // existing wing_beta drawer regardless of who is asking.
        let duplicate_content = "beta wing content about javascript tooling ecosystems";

        // Sanity: an unrestricted caller writing the same content to
        // wing_alpha is still blocked by the wing_beta duplicate — proves
        // duplicate detection itself still fires when the match IS visible.
        // 409 means this does not commit anything.
        let alice_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_alpha", "room": "dup-room", "content": duplicate_content}),
            ))
            .await
            .unwrap();
        assert_eq!(
            alice_resp.status(),
            StatusCode::CONFLICT,
            "sanity check failed: an unrestricted caller should see the wing_beta duplicate"
        );

        // The scoped token (wing_alpha only) writing the identical content to
        // a wing it CAN write must succeed: the wing_beta duplicate is
        // outside its visible wings, so it must never surface as a 409 —
        // that 409 (and its `matches` body) would otherwise let a scoped
        // writer learn about wing_beta's content.
        let scoped_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                SCOPED_ALPHA_TOKEN,
                json!({"wing": "wing_alpha", "room": "dup-room", "content": duplicate_content}),
            ))
            .await
            .unwrap();
        assert_eq!(
            scoped_resp.status(),
            StatusCode::OK,
            "cross-wing duplicate must not block a write the token is otherwise allowed to make"
        );

        // The write really did commit — this is the documented trade-off
        // (docs/Federation.md §1.5): the store now holds duplicate content
        // across wing_alpha and wing_beta, because reporting the duplicate
        // would have disclosed wing_beta's content to a caller that cannot
        // read it.
        let drawer_id = body_json(scoped_resp).await["drawer_id"].as_str().unwrap().to_owned();
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{drawer_id}"), SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(
            get_resp.status(),
            StatusCode::OK,
            "the duplicate-content drawer must have committed"
        );
    }

    // An unknown operation string in the token file is a load error.

    #[test]
    fn token_registry_rejects_unknown_operation() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {
                    "token": "x", "name": "bad_op", "enabled": true,
                    "scopes": [{"wings": ["*"], "operations": ["reed"]}],
                },
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let err = TokenRegistry::load(token_file).unwrap_err();
        assert!(matches!(err, ServerError::TokenFile(_)), "{err}");
    }

    // 401 (no/invalid token) and 403 (valid token, wrong scope) stay distinct.

    #[tokio::test]
    async fn unauthorized_and_forbidden_are_distinct_status_codes() {
        let harness = make_harness().await;

        let no_token_req =
            Request::builder().method(Method::GET).uri("/v1/kg/stats").body(Body::empty()).unwrap();
        let no_token_resp = harness.router.clone().oneshot(no_token_req).await.unwrap();
        assert_eq!(no_token_resp.status(), StatusCode::UNAUTHORIZED);

        let locked_resp =
            harness.router.clone().oneshot(authed_get("/v1/kg/stats", LOCKED_TOKEN)).await.unwrap();
        assert_eq!(locked_resp.status(), StatusCode::FORBIDDEN);

        assert_ne!(no_token_resp.status(), locked_resp.status());
    }

    // Hot reload picks up a scope change (the registry already reloads on
    // mtime change; this proves it applies to the new scope logic too).

    #[tokio::test]
    async fn hot_reload_picks_up_scope_change() {
        let harness = make_harness().await;

        // Initially scoped to wing_alpha only.
        let before = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                SCOPED_ALPHA_TOKEN,
                json!({"query": "x", "wing": "wing_beta"}),
            ))
            .await
            .unwrap();
        assert_eq!(before.status(), StatusCode::FORBIDDEN);

        // Rewrite the token file, dropping scoped_alpha's `scopes` entirely
        // (now unrestricted), and wait past the mtime granularity the
        // registry's reload check relies on.
        let token_file = harness._tempdir.path().join("tokens.json");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": ALICE_TOKEN, "name": "alice", "enabled": true},
                {"token": BOB_TOKEN, "name": "bob", "enabled": false},
                {"token": SCOPED_ALPHA_TOKEN, "name": "scoped_alpha", "enabled": true},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let after = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                SCOPED_ALPHA_TOKEN,
                json!({"query": "x", "wing": "wing_beta"}),
            ))
            .await
            .unwrap();
        assert_eq!(after.status(), StatusCode::OK, "hot reload must pick up the widened scope");
    }

    // Bonus: a wing-absent search must filter cross-wing candidates to what
    // the token can see, not merely reject an explicit wrong wing.

    #[tokio::test]
    async fn search_without_wing_filters_cross_wing_results_to_visible_scope() {
        let harness = make_harness().await;
        let (_alpha_id, beta_id) = seed_two_wings(&harness).await;

        // Query with wing_beta's own content verbatim, maximizing the chance
        // the deterministic stub embedding surfaces it as a top candidate.
        let query = json!({
            "query": "beta wing content about javascript tooling ecosystems",
            "limit": 10,
        });

        // Sanity: an unrestricted token's unfiltered search does surface it.
        let alice_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                ALICE_TOKEN,
                query.clone(),
            ))
            .await
            .unwrap();
        let alice_body = body_json(alice_resp).await;
        let alice_results = alice_body["results"].as_array().unwrap();
        assert!(
            alice_results.iter().any(|r| r["drawer_id"] == beta_id),
            "sanity check failed: wing_beta drawer should be a search candidate: {alice_results:?}"
        );

        // The scoped token, searching the same query with no wing filter,
        // must never see wing_beta's drawer even though it is a candidate.
        let scoped_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                SCOPED_ALPHA_TOKEN,
                query,
            ))
            .await
            .unwrap();
        let scoped_body = body_json(scoped_resp).await;
        let scoped_results = scoped_body["results"].as_array().unwrap();
        assert!(
            scoped_results.iter().all(|r| r["drawer_id"] != beta_id),
            "cross-wing search must filter out wings the token cannot see: {scoped_results:?}"
        );
        assert!(scoped_results.iter().all(|r| r["wing"] == "wing_alpha"));
    }

    // Pagination correctness, not security: scope (and diary) filtering runs
    // AFTER the storage/search layer has already applied `limit`, so without
    // an over-fetch a token whose visible results are outranked by invisible
    // ones could get fewer than `limit` results even though enough visible
    // candidates exist further down. `route_drawers_list` already over-fetches
    // 2x and filters before truncating (see the comment on its
    // `storage_limit`); `route_drawers_search` now follows the same pattern.

    #[tokio::test]
    async fn search_pagination_reaches_full_page_when_visible_results_rank_below_invisible() {
        let harness = make_harness().await;

        // Equal-sized groups (3 + 3) in the same embedding bucket, so every
        // drawer ties for top similarity against a matching query. Tied
        // matches sort by wing id ascending (`compare_ranked_matches` in
        // agentpalace-search), and "wing_0hidden" < "wing_alpha"
        // lexicographically, so all 3 invisible drawers rank strictly ahead
        // of all 3 visible ones. A raw fetch of exactly `limit` (3) would
        // therefore surface zero visible results; only a >=2x over-fetch
        // reaches the visible tier.
        const LIMIT: usize = 3;
        seed_rust_bucket_drawers(&harness, "wing_0hidden", LIMIT).await;
        seed_rust_bucket_drawers(&harness, "wing_alpha", LIMIT).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                SCOPED_ALPHA_TOKEN,
                json!({"query": "rust pagination filler content", "limit": LIMIT}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let results = body["results"].as_array().unwrap();
        assert_eq!(
            results.len(),
            LIMIT,
            "a scoped token must still get a full page when its visible results rank below \
             invisible ones: {results:?}"
        );
        assert!(results.iter().all(|r| r["wing"] == "wing_alpha"));
    }

    #[tokio::test]
    async fn list_pagination_reaches_full_page_when_visible_rows_are_outnumbered_by_invisible_ones()
    {
        // Maintenance disabled so no background compaction can reorder rows
        // mid-test — `list_drawers` has no ranking (a plain storage scan),
        // so this test relies on insertion order: seeding the 3 invisible
        // rows before the 3 visible ones puts every invisible row ahead of
        // every visible one in the raw, un-over-fetched order.
        let harness = make_harness_with_maintenance_config(false, false).await;

        const LIMIT: usize = 3;
        seed_rust_bucket_drawers(&harness, "wing_0hidden", LIMIT).await;
        seed_rust_bucket_drawers(&harness, "wing_alpha", LIMIT).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers?limit={LIMIT}"), SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let drawers = body["drawers"].as_array().unwrap();
        assert_eq!(
            drawers.len(),
            LIMIT,
            "a scoped token must still get a full page when its visible rows are outnumbered by \
             invisible ones earlier in storage order: {drawers:?}"
        );
        assert!(drawers.iter().all(|d| d["wing"] == "wing_alpha"));
    }

    // Finding #1 regression: the test above uses equal-sized groups (3 + 3),
    // which the old `limit * 2` over-fetch-then-filter still happened to
    // cover. This test seeds far more invisible rows than any fixed
    // over-fetch multiplier would reach, proving visibility is now enforced
    // by the storage query itself (`DrawerFilter::wings`) rather than by
    // filtering an already-limited page — the old code would return zero
    // rows here, permanently, since `route_drawers_list` has no cursor to
    // continue from.

    #[tokio::test]
    async fn list_pagination_reaches_full_page_when_invisible_rows_vastly_outnumber_the_page() {
        // Maintenance disabled — see the comment on the sibling test above;
        // insertion order matters here too.
        let harness = make_harness_with_maintenance_config(false, false).await;

        const LIMIT: usize = 3;
        // 10 invisible rows is well beyond `LIMIT * 2` (6): the old
        // over-fetch-then-filter code would fetch only 6 rows from storage,
        // all invisible, filter every one of them out, and return an empty
        // page with `next_cursor: None` — the visible rows seeded below
        // would be unreachable forever.
        const HIDDEN: usize = 10;
        seed_rust_bucket_drawers(&harness, "wing_0hidden", HIDDEN).await;
        seed_rust_bucket_drawers(&harness, "wing_alpha", LIMIT).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers?limit={LIMIT}"), SCOPED_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let drawers = body["drawers"].as_array().unwrap();
        assert_eq!(
            drawers.len(),
            LIMIT,
            "a scoped token must still get a full page when invisible rows vastly outnumber the \
             over-fetch window, not a permanently-truncated page: {drawers:?}"
        );
        assert!(drawers.iter().all(|d| d["wing"] == "wing_alpha"));
    }

    // ─── Ingest harness variant ───────────────────────────────────────────────

    /// Builds a harness with a custom checkouts map.
    async fn make_harness_with_checkouts(
        checkouts: std::collections::BTreeMap<String, std::path::PathBuf>,
    ) -> Harness {
        let tempdir = TempDir::new().unwrap();
        let palace_path = tempdir.path().join("palace");

        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": ALICE_TOKEN, "name": "alice", "enabled": true},
                {"token": BOB_TOKEN, "name": "bob", "enabled": false},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let config = AgentPalaceConfig {
            schema_version: 1,
            collection_name: "agentpalace_drawers".to_owned(),
            palace_path,
            embedding_profile: EmbeddingProfile::Balanced,
            low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
            server: ServerRuntimeConfig {
                bind: "127.0.0.1:8765".parse().unwrap(),
                token_file: tempdir.path().join("tokens.json"),
                checkouts,
            },
            federation: FederationRuntimeConfig::default(),
            maintenance: MaintenanceRuntimeConfig::defaults(),
            search: agentpalace_config::SearchRuntimeConfig::defaults(),
        };
        let tokens = TokenRegistry::load(token_file).unwrap();
        let provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
        let (router, state) = build_router(config, provider, tokens).await.unwrap();
        Harness { router, state, _tempdir: tempdir }
    }

    // ─── 9. Ingest batch ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn checkout_preflight_bounds_entries_before_checkout_io() {
        let harness = make_harness().await;
        for (count, repeated, expected) in [
            (MAX_INGEST_FILES + 1, false, StatusCode::BAD_REQUEST),
            (2, true, StatusCode::BAD_REQUEST),
            (MAX_INGEST_FILES, false, StatusCode::CONFLICT),
        ] {
            let files: Vec<_> = (0..count)
                .map(|index| {
                    json!({
                        "relative_path":format!("file{}.rs", if repeated {0} else {index}),
                        "file_hash":"hash"
                    })
                })
                .collect();
            let response = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/ingest/preflight",
                    ALICE_TOKEN,
                    json!({"wing":"wing_unmapped", "files":files}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "count={count}, repeated={repeated}");
        }
    }

    #[tokio::test]
    async fn checkout_recovery_finishes_committed_effect_after_drift() {
        for (applied, missing) in [(true, false), (true, true), (false, false), (false, true)] {
            let checkout = TempDir::new().unwrap();
            let path = checkout.path().join("a.rs");
            std::fs::write(&path, "original").unwrap();
            let harness = make_harness_with_checkouts(std::collections::BTreeMap::from([(
                "wing_checkout".to_owned(),
                checkout.path().to_path_buf(),
            )]))
            .await;
            let request: IngestBatchRequest = serde_json::from_value(json!({
                "wing":"wing_checkout", "repo_id":"repo",
                "replication":{"batch_id":"batch", "record_id":"crash-record"},
                "files":[{"relative_path":"a.rs", "content_hash":"v1", "file_hash":hash_bytes(b"original"),
                    "chunks":[{"chunk_index":0,"room":"general","text":"original",
                        "byte_start":0,"byte_end":8,"line_start":1,"line_end":1}]}]
            })).unwrap();
            let source_key = format!("projects:wing_checkout:{}:a.rs", hash_text("repo"));
            let stale_id = DrawerId::new("stale-recovery-drawer").unwrap();
            if applied {
                let mut legacy = request.clone();
                legacy.replication = None;
                let response = harness
                    .router
                    .clone()
                    .oneshot(authed_json_request(
                        Method::POST,
                        "/v1/ingest/batch",
                        ALICE_TOKEN,
                        json!(legacy),
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                // Recreate the crash window: current metadata committed, but an
                // obsolete drawer remains until receipt completion runs cleanup.
                let current = harness
                    .state
                    .storage
                    .operational_store()
                    .committed_drawer_ids_for_source_key(&source_key)
                    .unwrap();
                let mut stale = harness
                    .state
                    .storage
                    .drawer_store()
                    .get_drawer(&current[0])
                    .await
                    .unwrap()
                    .unwrap();
                stale.id = stale_id.clone();
                harness
                    .state
                    .storage
                    .drawer_store()
                    .put_drawers(&[stale], DuplicateStrategy::Error)
                    .await
                    .unwrap();
            }
            let receipts = harness.state.storage.receipt_store();
            receipts
                .begin_receipt(&NewReceipt {
                    operation_key: OwnerScopedKey::new(None, "crash-record").unwrap(),
                    operation_kind: "ingest_file".to_owned(),
                    request_hash: mutation_request_hash(&[
                        ("request", json!(&request)),
                        ("identity", json!("alice")),
                    ]),
                    target_id: hash_text("wing_checkout:repo:a.rs"),
                    provenance: None,
                })
                .unwrap();
            receipts.set_receipt_details("crash-record", &json!({
                "source_key":source_key, "previous_ids":if applied {vec![stale_id.clone()]} else {vec![]}
            })).unwrap();
            if missing {
                std::fs::remove_file(&path).unwrap();
            } else {
                std::fs::write(&path, "changed").unwrap();
            }
            let response = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/ingest/batch",
                    ALICE_TOKEN,
                    json!(request),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if applied { StatusCode::OK } else { StatusCode::CONFLICT }
            );
            if applied {
                assert_eq!(body_json(response).await["files"][0]["status"], "skipped_unchanged");
                assert!(
                    harness
                        .state
                        .storage
                        .drawer_store()
                        .get_drawer(&stale_id)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            assert_eq!(
                receipts.get_receipt("crash-record").unwrap().unwrap().response.is_some(),
                applied
            );
        }
    }

    #[tokio::test]
    async fn checkout_preflight_detects_commit_drift_and_dirty_bytes() {
        let checkout = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(checkout.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init"]);
        std::fs::write(checkout.path().join("a.rs"), "original").unwrap();
        git(&["add", "a.rs"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "initial",
        ]);
        let commit = git(&["rev-parse", "HEAD"]);
        let harness = make_harness_with_checkouts(std::collections::BTreeMap::from([(
            "wing_checkout".to_owned(),
            checkout.path().to_path_buf(),
        )]))
        .await;
        let send = |request| {
            harness.router.clone().oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/preflight",
                ALICE_TOKEN,
                request,
            ))
        };
        let mut request = json!({"wing":"wing_checkout", "commit_hash":commit,
            "files":[{"relative_path":"a.rs", "file_hash":hash_bytes(b"original")}]});
        let response = send(request.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["checkout_commit"], commit);
        request["commit_hash"] = json!("0000000000000000000000000000000000000000");
        let response = send(request.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(body_json(response).await["message"].as_str().unwrap().contains(&commit));
        request["commit_hash"] = json!(commit);
        std::fs::write(checkout.path().join("a.rs"), "dirty").unwrap();
        let response = send(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(body_json(response).await["message"].as_str().unwrap().contains("file_hash"));
    }

    #[tokio::test]
    async fn checkout_preflight_enforces_scope_before_disclosing_checkout_state() {
        let harness = make_harness().await;
        for (token, wing, expected) in [
            ("invalid-token", "wing_beta", StatusCode::UNAUTHORIZED),
            (SCOPED_ALPHA_TOKEN, "wing_beta", StatusCode::FORBIDDEN),
            (ALICE_TOKEN, "wing_agents", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let response = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/ingest/preflight",
                    token,
                    json!({"wing":wing,"files":[{"relative_path":"a.rs","file_hash":"hash"}]}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        for path in
            ["../outside.rs", "/absolute", "C:/absolute", ".git/config", ".env", "src\\a.rs"]
        {
            let response = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/ingest/preflight",
                    ALICE_TOKEN,
                    json!({"wing":"wing_test","files":[{"relative_path":path,"file_hash":"hash"}]}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn checkout_rejection_is_atomic_and_receipt_can_retry_after_repair() {
        let checkout = TempDir::new().unwrap();
        std::fs::write(checkout.path().join("a.rs"), "original").unwrap();
        let harness = make_harness_with_checkouts(std::collections::BTreeMap::from([(
            "wing_checkout".to_owned(),
            checkout.path().to_path_buf(),
        )]))
        .await;
        let send = |request| {
            harness.router.clone().oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                request,
            ))
        };
        let file = |path: &str| {
            json!({"relative_path":path,"content_hash":"v1",
            "file_hash":hash_bytes(b"original"), "chunks":[{"chunk_index":0,"room":"general",
            "text":"original","byte_start":0,"byte_end":8,"line_start":1,"line_end":1}]})
        };
        let request = json!({"wing":"wing_checkout","repo_id":"repo",
            "files":[file("a.rs"),file("missing.rs"),file("also-missing.rs")]});
        let response = send(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(body_json(response).await["message"].as_str().unwrap().contains("2 file(s)"));
        let source_key = format!("projects:wing_checkout:{}:a.rs", hash_text("repo"));
        assert!(
            harness
                .state
                .storage
                .operational_store()
                .get_ingested_file(&source_key)
                .unwrap()
                .is_none()
        );

        let request = json!({"wing":"wing_checkout","repo_id":"repo",
            "replication":{"batch_id":"b","record_id":"checkout-record"},
            "files":[file("missing.rs")]});
        assert_eq!(send(request.clone()).await.unwrap().status(), StatusCode::CONFLICT);
        std::fs::write(checkout.path().join("missing.rs"), "original").unwrap();
        let response = send(request.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let original = body_json(response).await;
        assert_eq!(original["files"][0]["status"], "ingested");
        std::fs::write(checkout.path().join("missing.rs"), "moved on").unwrap();
        let response = send(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await, original);
    }

    /// Happy path: 2 files (one with file_hash+ranges, one content-row without)
    /// → both "ingested", correct drawers_written, search finds them.
    #[tokio::test]
    async fn ingest_batch_happy_path_two_files() {
        let checkout = TempDir::new().unwrap();
        std::fs::create_dir(checkout.path().join("src")).unwrap();
        let source = "authentication logic password hashing";
        std::fs::write(checkout.path().join("src/auth.rs"), source).unwrap();
        let harness = make_harness_with_checkouts(std::collections::BTreeMap::from([(
            "wing_project".to_owned(),
            checkout.path().to_path_buf(),
        )]))
        .await;

        let req = json!({
            "wing": "wing_project",
            "repo_id": "github.com/acme/myrepo",
            "commit_hash": "abc123",
            "files": [
                {
                    // file_hash present → locator rows backed by matching bytes
                    "relative_path": "src/auth.rs",
                    "content_hash": "ch-auth-v1",
                    "file_hash": hash_bytes(source.as_bytes()),
                    "chunks": [
                        {
                            "chunk_index": 0,
                            "room": "backend",
                            "text": "authentication logic password hashing",
                            "byte_start": 0, "byte_end": 37,
                            "line_start": 1, "line_end": 2
                        }
                    ]
                },
                {
                    // no file_hash → content rows
                    "relative_path": "docs/readme.md",
                    "content_hash": "ch-readme-v1",
                    "chunks": [
                        {
                            "chunk_index": 0,
                            "room": "docs",
                            "text": "project documentation overview guide"
                        }
                    ]
                }
            ]
        });

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/ingest/batch", ALICE_TOKEN, req))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;

        let files = body["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["status"], "ingested");
        assert_eq!(files[0]["drawers_written"], 1u64);
        assert_eq!(files[1]["status"], "ingested");
        assert_eq!(files[1]["drawers_written"], 1u64);

        // Validated checkout needs no warning.
        let warnings = body["warnings"].as_array().unwrap();
        assert!(warnings.is_empty());

        // List drawers should show 2 rows in the wing
        let list_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/drawers?wing=wing_project", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = body_json(list_resp).await;
        let drawers = list_body["drawers"].as_array().unwrap();
        assert_eq!(drawers.len(), 2);
    }

    /// Idempotent re-push: same request twice → second round is skipped_unchanged.
    #[tokio::test]
    async fn ingest_batch_idempotent_repush() {
        let harness = make_harness().await;

        let req = json!({
            "wing": "wing_idem",
            "repo_id": "github.com/acme/repo2",
            "files": [
                {
                    "relative_path": "src/main.rs",
                    "content_hash": "stable-hash",
                    "chunks": [
                        {
                            "chunk_index": 0, "room": "backend",
                            "text": "main entry point program"
                        }
                    ]
                }
            ]
        });

        // First push
        let resp1 = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                req.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let body1 = body_json(resp1).await;
        assert_eq!(body1["files"][0]["status"], "ingested");

        // Second push — same content_hash
        let resp2 = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/ingest/batch", ALICE_TOKEN, req))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = body_json(resp2).await;
        assert_eq!(body2["files"][0]["status"], "skipped_unchanged");
        assert_eq!(body2["files"][0]["drawers_written"], 0u64);
    }

    #[tokio::test]
    async fn resumable_ingest_locks_each_source_without_blocking_other_files() {
        let harness = make_harness().await;
        let locked_key = format!("projects:wing_parallel:{}:b.rs", hash_text("repo"));
        let guard = harness.state.storage.lock_ingest_source(&locked_key).await.unwrap();
        let file = |path: &str| {
            json!({"relative_path":path,"content_hash":"v1",
            "chunks":[{"chunk_index":0,"room":"general","text":"source content"}]})
        };
        let send = |request| {
            harness.router.clone().oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                request,
            ))
        };
        let legacy = send(json!({"wing":"wing_parallel","repo_id":"repo",
            "files":[file("a.rs"),file("b.rs")]}));
        tokio::pin!(legacy);
        let first_key = format!("projects:wing_parallel:{}:a.rs", hash_text("repo"));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    response = &mut legacy => panic!("batch passed locked source: {:?}", response),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {
                        if harness.state.storage.operational_store().get_ingested_file(&first_key).unwrap().is_some() {
                            break;
                        }
                    }
                }
            }
        }).await.unwrap();
        // The batch waits on b.rs, having released a.rs. A receipt for a.rs must complete.
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            send(json!({
            "wing":"wing_parallel","repo_id":"repo",
            "replication":{"batch_id":"parallel","record_id":"free"},
            "files":[file("a.rs")]})),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let same = send(json!({"wing":"wing_parallel","repo_id":"repo",
            "replication":{"batch_id":"parallel","record_id":"blocked"},
            "files":[file("b.rs")]}));
        tokio::pin!(same);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut same).await.is_err()
        );
        assert!(harness.state.storage.receipt_store().get_receipt("blocked").unwrap().is_none());
        drop(guard);
        let (legacy, same) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(legacy, same)
        })
        .await
        .unwrap();
        assert_eq!(legacy.unwrap().status(), StatusCode::OK);
        assert_eq!(same.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn resumable_ingest_replay_preserves_newer_updates_and_removals() {
        let harness = make_harness().await;
        let first = json!({
            "wing":"wing_replay", "repo_id":"repo",
            "replication":{"batch_id":"batch1", "record_id":"record1"},
            "files":[{"relative_path":"a.rs", "content_hash":"v1",
                "chunks":[{"chunk_index":0,"room":"general","text":"first source content"}]}]
        });
        let send = |request| {
            harness.router.clone().oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                request,
            ))
        };
        let original = body_json(send(first.clone()).await.unwrap()).await;
        assert_eq!(original["files"][0]["status"], "ingested");
        let mut second = first.clone();
        second["replication"]["record_id"] = json!("record2");
        second["files"][0]["content_hash"] = json!("v2");
        second["files"][0]["chunks"][0]["text"] = json!("newer source content");
        assert_eq!(
            body_json(send(second.clone()).await.unwrap()).await["files"][0]["status"],
            "ingested"
        );
        assert_eq!(body_json(send(first.clone()).await.unwrap()).await, original);
        let source_key = format!("projects:wing_replay:{}:a.rs", hash_text("repo"));
        assert_eq!(
            harness
                .state
                .storage
                .operational_store()
                .get_ingested_file(&source_key)
                .unwrap()
                .unwrap()
                .content_hash,
            "v2"
        );
        let mut conflicting = first.clone();
        conflicting["files"][0]["content_hash"] = json!("conflict");
        assert_eq!(send(conflicting).await.unwrap().status(), StatusCode::CONFLICT);

        let mut removal = first.clone();
        removal["replication"]["record_id"] = json!("record3");
        removal["replication"]["remove"] = json!(true);
        removal["files"][0]["chunks"] = json!([]);
        assert_eq!(
            body_json(send(removal.clone()).await.unwrap()).await["files"][0]["status"],
            "removed"
        );
        assert_eq!(body_json(send(second).await.unwrap()).await["files"][0]["status"], "ingested");
        assert!(
            harness
                .state
                .storage
                .operational_store()
                .get_ingested_file(&source_key)
                .unwrap()
                .is_none()
        );
        assert_eq!(body_json(send(removal).await.unwrap()).await["files"][0]["status"], "removed");
    }

    #[tokio::test]
    async fn resumable_ingest_recovers_receipt_before_and_after_effect() {
        for applied in [false, true] {
            let harness = make_harness().await;
            let request: IngestBatchRequest = serde_json::from_value(json!({
                "wing":"wing_recover", "repo_id":"repo",
                "replication":{"batch_id":"batch1", "record_id":"record1"},
                "files":[{"relative_path":"a.rs","content_hash":"v1", "chunks":[
                    {"chunk_index":0,"room":"general","text":"recoverable source content"}]}]
            }))
            .unwrap();
            if applied {
                let mut legacy = request.clone();
                legacy.replication = None;
                let response = harness
                    .router
                    .clone()
                    .oneshot(authed_json_request(
                        Method::POST,
                        "/v1/ingest/batch",
                        ALICE_TOKEN,
                        json!(legacy),
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
            }
            harness
                .state
                .storage
                .receipt_store()
                .begin_receipt(&NewReceipt {
                    operation_key: OwnerScopedKey::new(None, "record1").unwrap(),
                    operation_kind: "ingest_file".into(),
                    request_hash: mutation_request_hash(&[
                        ("request", json!(&request)),
                        ("identity", json!("alice")),
                    ]),
                    target_id: hash_text("wing_recover:repo:a.rs"),
                    provenance: None,
                })
                .unwrap();
            let response = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/ingest/batch",
                    ALICE_TOKEN,
                    json!(request),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response).await;
            assert_eq!(
                body["files"][0]["status"],
                if applied { "skipped_unchanged" } else { "ingested" }
            );
            assert_eq!(
                harness
                    .state
                    .storage
                    .receipt_store()
                    .get_receipt("record1")
                    .unwrap()
                    .unwrap()
                    .status,
                agentpalace_storage::ReceiptState::Completed
            );
        }
    }

    #[tokio::test]
    async fn resumable_ingest_terminal_file_rejection_is_receipted() {
        let harness = make_harness().await;
        let request = json!({"wing":"wing_reject", "repo_id":"repo",
            "replication":{"batch_id":"batch1", "record_id":"bad-record"},
            "files":[{"relative_path":"../secret", "content_hash":"bad", "chunks":[]}]});
        for _ in 0..2 {
            let response = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/ingest/batch",
                    ALICE_TOKEN,
                    request.clone(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_json(response).await["files"][0]["status"], "failed");
        }
        assert_eq!(
            harness
                .state
                .storage
                .receipt_store()
                .get_receipt("bad-record")
                .unwrap()
                .unwrap()
                .status,
            agentpalace_storage::ReceiptState::Completed
        );
    }

    /// Changed file: modified content_hash + fewer chunks → "ingested" and dropped
    /// chunk's drawer is gone.
    #[tokio::test]
    async fn ingest_batch_changed_file_drops_old_drawers() {
        let harness = make_harness().await;

        // Initial: 2 chunks
        let req_v1 = json!({
            "wing": "wing_change",
            "repo_id": "github.com/acme/change-test",
            "files": [
                {
                    "relative_path": "src/lib.rs",
                    "content_hash": "hash-v1",
                    "chunks": [
                        {"chunk_index": 0, "room": "backend",
                         "text": "library initialization setup configuration"},
                        {"chunk_index": 1, "room": "backend",
                         "text": "library helper utilities functions methods"}
                    ]
                }
            ]
        });

        let r1 = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/ingest/batch", ALICE_TOKEN, req_v1))
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let b1 = body_json(r1).await;
        assert_eq!(b1["files"][0]["drawers_written"], 2u64);

        // Modified: 1 chunk only, different content_hash
        let req_v2 = json!({
            "wing": "wing_change",
            "repo_id": "github.com/acme/change-test",
            "files": [
                {
                    "relative_path": "src/lib.rs",
                    "content_hash": "hash-v2",
                    "chunks": [
                        {"chunk_index": 0, "room": "backend",
                         "text": "library initialization setup configuration"}
                    ]
                }
            ]
        });

        let r2 = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/ingest/batch", ALICE_TOKEN, req_v2))
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let b2 = body_json(r2).await;
        assert_eq!(b2["files"][0]["status"], "ingested");
        assert_eq!(b2["files"][0]["drawers_written"], 1u64);

        // Only 1 drawer should remain
        let list_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/drawers?wing=wing_change", ALICE_TOKEN))
            .await
            .unwrap();
        let list_body = body_json(list_resp).await;
        let drawers = list_body["drawers"].as_array().unwrap();
        assert_eq!(drawers.len(), 1, "dropped chunk should be gone");
    }

    /// Diary wing → 422.
    #[tokio::test]
    async fn ingest_batch_diary_wing_rejected() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_agents",
                    "repo_id": "github.com/acme/repo",
                    "files": [
                        {
                            "relative_path": "f.rs",
                            "content_hash": "ch",
                            "chunks": [
                                {"chunk_index": 0, "room": "general", "text": "some text"}
                            ]
                        }
                    ]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_json(resp).await;
        assert_eq!(body["code"], "diary_not_federated");
    }

    /// Diary chunk room → 422.
    #[tokio::test]
    async fn ingest_batch_diary_chunk_room_rejected() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_project",
                    "repo_id": "github.com/acme/repo",
                    "files": [
                        {
                            "relative_path": "f.rs",
                            "content_hash": "ch",
                            "chunks": [
                                {"chunk_index": 0, "room": "diary", "text": "diary text"}
                            ]
                        }
                    ]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_json(resp).await;
        assert_eq!(body["code"], "diary_not_federated");
    }

    /// Empty files array → 400.
    #[tokio::test]
    async fn ingest_batch_empty_files_returns_400() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({"wing": "wing_x", "repo_id": "github.com/acme/r", "files": []}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// Missing token → 401.
    #[tokio::test]
    async fn ingest_batch_without_token_returns_401() {
        let harness = make_harness().await;
        let req = Request::builder()
            .method(Method::POST)
            .uri("/v1/ingest/batch")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "wing": "wing_x",
                    "repo_id": "github.com/acme/r",
                    "files": []
                }))
                .unwrap(),
            ))
            .unwrap();
        let resp = harness.router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// byte_end < byte_start → file result "failed" (200 with per-file error).
    #[tokio::test]
    async fn ingest_batch_invalid_byte_range_fails_file_not_request() {
        let checkout = TempDir::new().unwrap();
        std::fs::create_dir(checkout.path().join("src")).unwrap();
        std::fs::write(checkout.path().join("src/bad.rs"), "some code here").unwrap();
        let harness = make_harness_with_checkouts(std::collections::BTreeMap::from([(
            "wing_range".to_owned(),
            checkout.path().to_path_buf(),
        )]))
        .await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_range",
                    "repo_id": "github.com/acme/repo",
                    "files": [
                        {
                            "relative_path": "src/bad.rs",
                            "content_hash": "ch-bad",
                            "file_hash": hash_bytes(b"some code here"),
                            "chunks": [
                                {
                                    "chunk_index": 0, "room": "backend",
                                    "text": "some code here",
                                    "byte_start": 10, "byte_end": 5,  // invalid: end < start
                                    "line_start": 1, "line_end": 1
                                }
                            ]
                        }
                    ]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "overall request should be 200");
        let body = body_json(resp).await;
        let files = body["files"].as_array().unwrap();
        assert_eq!(files[0]["status"], "failed");
        assert!(files[0]["error"].as_str().unwrap().contains("byte_end"));
    }

    /// line_end < line_start → file result "failed" (200 with per-file error).
    #[tokio::test]
    async fn ingest_batch_invalid_line_range_fails_file() {
        let checkout = TempDir::new().unwrap();
        std::fs::create_dir(checkout.path().join("src")).unwrap();
        std::fs::write(checkout.path().join("src/bad.rs"), "some code here").unwrap();
        let harness = make_harness_with_checkouts(std::collections::BTreeMap::from([(
            "wing_lines".to_owned(),
            checkout.path().to_path_buf(),
        )]))
        .await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_lines",
                    "repo_id": "github.com/acme/repo",
                    "files": [
                        {
                            "relative_path": "src/bad.rs",
                            "content_hash": "ch-bad",
                            "file_hash": hash_bytes(b"some code here"),
                            "chunks": [
                                {
                                    "chunk_index": 0, "room": "backend",
                                    "text": "some code here",
                                    "byte_start": 0, "byte_end": 14,
                                    "line_start": 9, "line_end": 3  // invalid: end < start
                                }
                            ]
                        }
                    ]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "overall request should be 200");
        let body = body_json(resp).await;
        let files = body["files"].as_array().unwrap();
        assert_eq!(files[0]["status"], "failed");
        assert!(files[0]["error"].as_str().unwrap().contains("line_end"));
    }

    /// Checkout-mapped wing: file_hash matches the file's bytes → search result is non-stale.
    #[tokio::test]
    async fn ingest_batch_checkout_mapped_resolves_non_stale() {
        use agentpalace_core::hash_bytes;
        use std::collections::BTreeMap;

        // Write a real file into a tempdir
        let checkout_dir = TempDir::new().unwrap();
        let file_content = b"fn authenticate(user: &str, pass: &str) -> bool { true }";
        let rel_path = "src/auth.rs";
        std::fs::create_dir_all(checkout_dir.path().join("src")).unwrap();
        std::fs::write(checkout_dir.path().join(rel_path), file_content).unwrap();

        let file_hash = hash_bytes(file_content);
        let byte_start: u64 = 0;
        let byte_end: u64 = file_content.len() as u64;

        let wing = "wing_checkout";
        let mut checkouts = BTreeMap::new();
        checkouts.insert(wing.to_owned(), checkout_dir.path().to_path_buf());
        let harness = make_harness_with_checkouts(checkouts).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": wing,
                    "repo_id": "github.com/acme/checkout-test",
                    "commit_hash": "deadbeef",
                    "files": [
                        {
                            "relative_path": rel_path,
                            "content_hash": "ch-auth-checkout",
                            "file_hash": file_hash,
                            "chunks": [
                                {
                                    "chunk_index": 0,
                                    "room": "backend",
                                    "text": std::str::from_utf8(file_content).unwrap(),
                                    "byte_start": byte_start,
                                    "byte_end": byte_end,
                                    "line_start": 1,
                                    "line_end": 1
                                }
                            ]
                        }
                    ]
                }),
            ))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["files"][0]["status"], "ingested");
        // No missing-checkout warning
        assert!(body["warnings"].as_array().unwrap().is_empty(), "should have no warnings");

        // Search should find the drawer and it should NOT be stale
        let search_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                ALICE_TOKEN,
                json!({"query": "authenticate user password", "limit": 5}),
            ))
            .await
            .unwrap();
        assert_eq!(search_resp.status(), StatusCode::OK);
        let search_body = body_json(search_resp).await;
        let results = search_body["results"].as_array().unwrap();
        assert!(!results.is_empty(), "search should find the ingested drawer");
        // stale field absent or false means not stale
        let stale = results[0].get("stale").and_then(|v| v.as_bool()).unwrap_or(false);
        assert!(!stale, "locator should resolve non-stale with matching file hash");
    }

    #[tokio::test]
    async fn ingest_batch_checkout_mapped_rejects_file_hash_mismatch() {
        use std::collections::BTreeMap;

        let checkout_dir = TempDir::new().unwrap();
        let rel_path = "src/secret.rs";
        std::fs::create_dir_all(checkout_dir.path().join("src")).unwrap();
        std::fs::write(checkout_dir.path().join(rel_path), b"server side secret bytes").unwrap();

        let wing = "wing_checkout_mismatch";
        let mut checkouts = BTreeMap::new();
        checkouts.insert(wing.to_owned(), checkout_dir.path().to_path_buf());
        let harness = make_harness_with_checkouts(checkouts).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": wing,
                    "repo_id": "github.com/acme/checkout-test",
                    "files": [
                        {
                            "relative_path": rel_path,
                            "content_hash": "ch-secret-checkout",
                            "file_hash": "deadbeef",
                            "chunks": [
                                {
                                    "chunk_index": 0,
                                    "room": "backend",
                                    "text": "client supplied benign text",
                                    "byte_start": 0,
                                    "byte_end": 23,
                                    "line_start": 1,
                                    "line_end": 1
                                }
                            ]
                        }
                    ]
                }),
            ))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_json(resp).await;
        assert!(body.to_string().contains("file_hash does not match"));
    }

    /// Unmapped wing fails before storing any unresolvable rows.
    #[tokio::test]
    async fn ingest_batch_unmapped_wing_rejected_without_writes() {
        // No checkouts configured — use default harness
        let harness = make_harness().await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_unmapped",
                    "repo_id": "github.com/acme/unmapped",
                    "files": [
                        {
                            "relative_path": "src/stale.rs",
                            "content_hash": "ch-stale",
                            "file_hash": "some-file-hash-that-wont-match",
                            "chunks": [
                                {
                                    "chunk_index": 0,
                                    "room": "backend",
                                    "text": "stale locator row from unmapped wing",
                                    "byte_start": 0, "byte_end": 36,
                                    "line_start": 1, "line_end": 1
                                }
                            ]
                        }
                    ]
                }),
            ))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_json(resp).await;
        assert!(body.to_string().contains("no checkout configured"));
        assert!(body.to_string().contains("wing_unmapped"));

        // Rejected batch left no searchable rows.
        let search_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/search",
                ALICE_TOKEN,
                json!({"query": "stale locator row unmapped", "limit": 5}),
            ))
            .await
            .unwrap();
        assert_eq!(search_resp.status(), StatusCode::OK);
        let search_body = body_json(search_resp).await;
        let results = search_body["results"].as_array().unwrap();
        assert!(results.is_empty(), "rejected batch must not write drawers");
    }

    /// Path traversal / absolute / backslash relative_path → per-file "failed".
    #[tokio::test]
    async fn ingest_batch_rejects_unsafe_relative_paths() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_paths",
                    "repo_id": "github.com/acme/paths",
                    "files": [
                        {"relative_path": "../../etc/passwd", "content_hash": "c1",
                         "chunks": [{"chunk_index": 0, "room": "general", "text": "x y z"}]},
                        {"relative_path": "/abs/path.rs", "content_hash": "c2",
                         "chunks": [{"chunk_index": 0, "room": "general", "text": "x y z"}]},
                        {"relative_path": "src\\win.rs", "content_hash": "c3",
                         "chunks": [{"chunk_index": 0, "room": "general", "text": "x y z"}]},
                        {"relative_path": ".git/config", "content_hash": "c5",
                         "chunks": [{"chunk_index": 0, "room": "general", "text": "x y z"}]},
                        {"relative_path": ".env", "content_hash": "c6",
                         "chunks": [{"chunk_index": 0, "room": "general", "text": "x y z"}]},
                        {"relative_path": "src/ok.rs", "content_hash": "c4",
                         "chunks": [{"chunk_index": 0, "room": "general",
                                     "text": "perfectly safe path content"}]}
                    ]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let files = body["files"].as_array().unwrap();
        assert_eq!(files[0]["status"], "failed");
        assert_eq!(files[1]["status"], "failed");
        assert_eq!(files[2]["status"], "failed");
        assert_eq!(files[3]["status"], "failed", ".git path must be rejected");
        assert_eq!(files[4]["status"], "failed", ".env path must be rejected");
        assert_eq!(files[5]["status"], "ingested", "safe path must still ingest");
    }

    /// Duplicate chunk_index within one file → per-file "failed".
    #[tokio::test]
    async fn ingest_batch_rejects_duplicate_chunk_index() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/ingest/batch",
                ALICE_TOKEN,
                json!({
                    "wing": "wing_dup",
                    "repo_id": "github.com/acme/dup",
                    "files": [
                        {"relative_path": "src/dup.rs", "content_hash": "c1",
                         "chunks": [
                            {"chunk_index": 0, "room": "general", "text": "first chunk text"},
                            {"chunk_index": 0, "room": "general", "text": "second chunk text"}
                         ]}
                    ]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["files"][0]["status"], "failed");
        assert!(body["files"][0]["error"].as_str().unwrap().contains("duplicate chunk_index"));
    }

    /// info endpoint now includes "ingest" capability.
    #[tokio::test]
    async fn info_includes_ingest_capability() {
        let harness = make_harness().await;
        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let caps = body["capabilities"].as_array().unwrap();
        let cap_strings: Vec<&str> = caps.iter().filter_map(|v| v.as_str()).collect();
        assert!(cap_strings.contains(&"ingest"), "capabilities must include 'ingest'");
    }

    #[tokio::test]
    async fn info_returns_maintenance_enabled_and_null_last_run() {
        let harness = make_harness().await;
        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["maintenance_enabled"], true);
        assert_eq!(body["maintenance_background_enabled"], true);
        assert_eq!(body["maintenance_idle_secs"], 300u64);
        assert!(body["maintenance_last_run"].is_null());
        // Status should be idle or one of the post-run states (the startup
        // check may have completed by now).
        let status = &body["maintenance_status"];
        assert!(
            status.is_string() || status.is_object(),
            "maintenance_status must be a string (unit variant) or object (struct variant): {status}",
        );
    }

    #[tokio::test]
    async fn info_returns_maintenance_disabled_fields() {
        let harness = make_harness_with_maintenance(false).await;
        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["maintenance_enabled"], false);
        assert_eq!(body["maintenance_background_enabled"], true);
        assert_eq!(body["maintenance_idle_secs"], 300u64);
        assert!(body["maintenance_last_run"].is_null());
        assert_eq!(body["maintenance_status"], "disabled");
    }

    #[tokio::test]
    async fn info_reports_manual_only_maintenance() {
        let harness = make_harness_with_maintenance_config(true, false).await;
        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["maintenance_enabled"], true);
        assert_eq!(body["maintenance_background_enabled"], false);
        assert_eq!(body["maintenance_status"], "idle");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_disabled() {
        let harness = make_harness_with_maintenance(false).await;
        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["maintenance_status"], "disabled");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_completed_after_startup() {
        let harness = make_harness().await;
        // Wait for the startup check to complete (up to 5 s).
        for _ in 0..100 {
            let resp =
                harness.router.clone().oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = body_json(resp).await;
            let status = &body["maintenance_status"];
            // startup check should transition from "idle" to some post-run state.
            if status.is_object() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("maintenance did not transition from idle after startup check");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_skipped_not_idle_when_busy() {
        // Use a very short idle_secs so the startup check completes quickly,
        // then keep sending requests to ensure the background check is skipped.
        let short_idle =
            MaintenanceRuntimeConfig { idle_secs: 1, ..MaintenanceRuntimeConfig::defaults() };
        let harness = build_with_maintenance(short_idle).await;

        // Wait for startup check to finish.
        for _ in 0..50 {
            if harness.state.last_maintenance_status.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Directly set the status to simulate the "skipped (activity)" state
        // that the scheduler writes when it detects recent activity.
        *harness.state.maintenance_status.lock().unwrap() =
            MaintenanceStatus::Skipped { reason: FedMaintenanceSkipReason::NotIdle };

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let status = &body["maintenance_status"];
        assert_eq!(status["skipped"]["reason"], "not_idle");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_aborted_concurrent() {
        let harness = make_harness().await;
        *harness.state.maintenance_status.lock().unwrap() =
            MaintenanceStatus::Aborted { reason: FedMaintenanceAbortReason::ConcurrentRun };

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let status = &body["maintenance_status"];
        assert_eq!(status["aborted"]["reason"], "concurrent_run");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_failed() {
        let harness = make_harness().await;
        *harness.state.maintenance_status.lock().unwrap() =
            MaintenanceStatus::Failed { message: "simulated error".into() };

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let status = &body["maintenance_status"];
        assert_eq!(status["failed"]["message"], "simulated error");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_completed_success() {
        let harness = make_harness().await;
        *harness.state.maintenance_status.lock().unwrap() =
            MaintenanceStatus::Completed { status: FedMaintenanceRunStatus::Success };

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let status = &body["maintenance_status"];
        assert_eq!(status["completed"]["status"], "success");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_completed_partial() {
        let harness = make_harness().await;
        *harness.state.maintenance_status.lock().unwrap() =
            MaintenanceStatus::Completed { status: FedMaintenanceRunStatus::Partial };

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let status = &body["maintenance_status"];
        assert_eq!(status["completed"]["status"], "partial");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_completed_failure() {
        let harness = make_harness().await;
        *harness.state.maintenance_status.lock().unwrap() =
            MaintenanceStatus::Completed { status: FedMaintenanceRunStatus::Failure };

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let status = &body["maintenance_status"];
        assert_eq!(status["completed"]["status"], "failure");
    }

    #[tokio::test]
    async fn info_returns_maintenance_status_running() {
        let harness = make_harness().await;
        *harness.state.maintenance_status.lock().unwrap() = MaintenanceStatus::Running;

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let status = &body["maintenance_status"];
        assert_eq!(status, "running");
    }

    // ─── 10. Scheduler ────────────────────────────────────────────────────────

    /// Builds a router returning the state handle for scheduler introspection.
    async fn build_with_maintenance(maintenance: MaintenanceRuntimeConfig) -> Harness {
        let tempdir = TempDir::new().unwrap();
        let palace_path = tempdir.path().join("palace");

        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": ALICE_TOKEN, "name": "alice", "enabled": true},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let config = AgentPalaceConfig {
            schema_version: 1,
            collection_name: "agentpalace_drawers".to_owned(),
            palace_path,
            embedding_profile: EmbeddingProfile::Balanced,
            low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
            server: ServerRuntimeConfig {
                bind: "127.0.0.1:8765".parse().unwrap(),
                token_file,
                checkouts: std::collections::BTreeMap::new(),
            },
            federation: FederationRuntimeConfig::default(),
            maintenance,
            search: agentpalace_config::SearchRuntimeConfig::defaults(),
        };
        let tokens = TokenRegistry::load(config.server.token_file.clone()).unwrap();
        let provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
        let (router, state) = build_router(config, provider, tokens).await.unwrap();
        Harness { router, state, _tempdir: tempdir }
    }

    #[tokio::test]
    async fn maintenance_startup_check_records_status() {
        let harness = build_with_maintenance(MaintenanceRuntimeConfig::defaults()).await;
        // The background task runs an immediate startup check.  Poll until
        // the status is populated (should complete within a few hundred ms).
        for _ in 0..50 {
            if harness.state.last_maintenance_status.lock().unwrap().is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("startup maintenance check did not record status within 2.5 s");
    }

    #[tokio::test]
    async fn maintenance_disabled_creates_no_scheduler() {
        let disabled =
            MaintenanceRuntimeConfig { enabled: false, ..MaintenanceRuntimeConfig::defaults() };
        let harness = build_with_maintenance(disabled).await;
        // Wait long enough that even a startup check would have run.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let status = harness.state.last_maintenance_status.lock().unwrap().take();
        assert!(status.is_none(), "disabled maintenance must not record status");
    }

    #[tokio::test]
    async fn manual_maintenance_creates_no_scheduler() {
        let manual = MaintenanceRuntimeConfig {
            background_enabled: false,
            ..MaintenanceRuntimeConfig::defaults()
        };
        let harness = build_with_maintenance(manual).await;
        // A manual-only configuration must not perform the startup check.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let status = harness.state.last_maintenance_status.lock().unwrap().take();
        assert!(status.is_none(), "manual maintenance must not record status");
    }

    #[tokio::test]
    async fn maintenance_health_check_does_not_signal_write_activity() {
        let harness = make_harness().await;
        let request =
            Request::builder().method(Method::GET).uri("/v1/health").body(Body::empty()).unwrap();
        let _ = harness.router.clone().oneshot(request).await.unwrap();
        assert!(
            !harness.state.storage.take_activity_signal(),
            "read-only health checks must not postpone maintenance",
        );
    }

    #[tokio::test]
    async fn maintenance_runs_after_one_idle_period() {
        use agentpalace_storage::{MaintenanceOutcome, MaintenanceSkipReason};

        let short_idle =
            MaintenanceRuntimeConfig { idle_secs: 1, ..MaintenanceRuntimeConfig::defaults() };
        let harness = build_with_maintenance(short_idle).await;

        // Wait for the startup check to complete.
        for _ in 0..50 {
            if harness.state.last_maintenance_status.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Clear the startup status so we can detect the next run.
        *harness.state.last_maintenance_status.lock().unwrap() = None;

        // Simulate a completed write to establish the idle period.
        harness.state.storage.signal_activity();

        // The scheduler phase begins at startup, so a write immediately after
        // the startup pass may wait almost two full intervals. Poll rather
        // than assuming a particular phase alignment.
        let mut status = None;
        for _ in 0..70 {
            status = harness.state.last_maintenance_status.lock().unwrap().take();
            if status.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(status.is_some(), "maintenance should have run after one idle period");
        let summary = status.unwrap();
        let stale_signal_skipped = summary.tier_results.iter().any(|r| {
            matches!(
                r.outcome,
                MaintenanceOutcome::Skipped { reason: MaintenanceSkipReason::NotIdle }
            )
        });
        assert!(
            !stale_signal_skipped,
            "maintenance must not be skipped by a stale activity signal",
        );
    }

    #[tokio::test]
    async fn info_shows_maintenance_last_run_after_startup_check() {
        let harness = make_harness().await;
        // Wait for the startup check to record a last_maintenance_status.
        for _ in 0..100 {
            if harness.state.last_maintenance_status.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        // After a startup check, maintenance_last_run should be a non-null object.
        assert!(
            body["maintenance_last_run"].is_object(),
            "maintenance_last_run must be an object after startup: {}",
            body,
        );
        assert!(
            body["maintenance_last_run"]["run_id"].is_number(),
            "run_id must be present in maintenance_last_run",
        );
        assert!(
            body["maintenance_last_run"]["status"].is_string(),
            "status must be present in maintenance_last_run",
        );
    }

    #[tokio::test]
    async fn info_shows_maintenance_tier_results_in_last_run() {
        let harness = make_harness().await;
        // Wait for the startup check to record a last_maintenance_status.
        for _ in 0..100 {
            if harness.state.last_maintenance_status.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let resp = harness.router.oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let last_run = &body["maintenance_last_run"];
        let tier_results = last_run["tier_results"].as_array();
        assert!(
            tier_results.is_some() && !tier_results.unwrap().is_empty(),
            "maintenance_last_run must contain tier_results after startup: {}",
            body,
        );
    }

    // ─── 11. Hub-only scheduling ─────────────────────────────────────────────

    #[tokio::test]
    async fn scheduler_task_spawned_by_build_router_not_by_engine_open() {
        // The background scheduler is only spawned by build_router (the HTTP
        // hub path).  Opening StorageEngine directly (CLI/API path) must NOT
        // start periodic maintenance.
        let tempdir = TempDir::new().unwrap();
        let engine = agentpalace_storage::StorageEngine::open(
            tempdir.path().join("palace"),
            EmbeddingProfile::Balanced,
        )
        .await
        .unwrap();

        // Wait long enough for a scheduler to have run if one were spawned.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // Manual pass works correctly — no background scheduler is running
        // because engine.open() does not spawn one.
        let settings = agentpalace_storage::MaintenanceSettings {
            enabled: true,
            idle_secs: 0,
            ..agentpalace_storage::MaintenanceSettings::default()
        };
        let summary = engine.run_maintenance(&settings).await.unwrap();
        assert_eq!(summary.tier_results.len(), 3, "manual maintenance should run all tiers");

        // Now confirm that build_router DOES spawn a scheduler by checking
        // that the startup maintenance check populates last_maintenance_status.
        let harness = build_with_maintenance(MaintenanceRuntimeConfig::defaults()).await;
        for _ in 0..50 {
            if harness.state.last_maintenance_status.lock().unwrap().is_some() {
                return; // scheduler ran the startup check
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("build_router should spawn a scheduler that runs the startup check");
    }

    // ─── Coordination over the wire (issue #102 Stage 3) ─────────────────────

    #[tokio::test]
    async fn info_advertises_coordination_capability() {
        let harness = make_harness().await;
        let resp =
            harness.router.clone().oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let capabilities = body["capabilities"].as_array().unwrap();
        assert!(capabilities.iter().any(|c| c == "coordination"));
    }

    /// Creates a coordination task in `wing` via `token` and returns its id.
    async fn create_task(harness: &Harness, token: &str, wing: &str, key: &str) -> String {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                token,
                json!({
                    "title": "t",
                    "description": "d",
                    "wing": wing,
                    "idempotency_key": key,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "task creation should succeed");
        body_json(resp).await["task_id"].as_str().unwrap().to_owned()
    }

    /// Seeds a task in `wing_beta`, plus a message/artifact/result attached to
    /// it, via the unrestricted `alice` token — for the Group B 404-masking
    /// tests below, where `coord_alpha` (scoped to `wing_alpha` only) must
    /// never learn these exist. Returns `(task_id, message_id, artifact_id,
    /// result_id)`.
    async fn seed_coordination_wing_beta_fixtures(
        harness: &Harness,
    ) -> (String, String, String, String) {
        let task_id = create_task(harness, ALICE_TOKEN, "wing_beta", "beta-masking-task").await;

        let message_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/messages",
                ALICE_TOKEN,
                json!({
                    "task_id": task_id, "recipient": "someone", "kind": "status",
                    "payload": {}, "idempotency_key": "beta-message-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(message_resp.status(), StatusCode::OK);
        let message_id = body_json(message_resp).await["message_id"].as_str().unwrap().to_owned();

        let artifact_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/artifacts",
                ALICE_TOKEN,
                json!({
                    "task_id": task_id, "role": "output", "media_type": "text/plain",
                    "content": "beta artifact", "idempotency_key": "beta-artifact-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(artifact_resp.status(), StatusCode::OK);
        let artifact_id =
            body_json(artifact_resp).await["artifact_id"].as_str().unwrap().to_owned();

        let result_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/results",
                ALICE_TOKEN,
                json!({"task_id": task_id, "payload": {}, "idempotency_key": "beta-result-1"}),
            ))
            .await
            .unwrap();
        assert_eq!(result_resp.status(), StatusCode::OK);
        let result_id = body_json(result_resp).await["result_id"].as_str().unwrap().to_owned();

        (task_id, message_id, artifact_id, result_id)
    }

    #[tokio::test]
    async fn coordination_task_lifecycle_create_claim_renew_transition() {
        let harness = make_harness().await;

        let create_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "Ship the thing",
                    "description": "do it well",
                    "wing": "wing_alpha",
                    "idempotency_key": "lifecycle-create-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::OK);
        let task = body_json(create_resp).await;
        assert_eq!(task["state"], "pending");
        assert_eq!(task["revision"], 0);
        assert_eq!(task["wing"], "wing_alpha");
        assert_eq!(task["created_by"], "coord_alpha");
        let task_id = task["task_id"].as_str().unwrap().to_owned();

        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/coordination/tasks/{task_id}"), COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(body_json(get_resp).await["task_id"], task_id);

        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::OK);
        let claimed = body_json(claim_resp).await;
        assert_eq!(claimed["state"], "running");
        assert_eq!(claimed["revision"], 1);
        assert_eq!(claimed["owner"], "coord_alpha");

        let renew_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/renew"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 1, "lease_seconds": 600}),
            ))
            .await
            .unwrap();
        assert_eq!(renew_resp.status(), StatusCode::OK);
        let renewed = body_json(renew_resp).await;
        assert_eq!(renewed["revision"], 2);
        assert_eq!(renewed["state"], "running");

        let transition_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/transition"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 2, "state": "completed"}),
            ))
            .await
            .unwrap();
        assert_eq!(transition_resp.status(), StatusCode::OK);
        let completed = body_json(transition_resp).await;
        assert_eq!(completed["state"], "completed");
        assert_eq!(completed["revision"], 3);
        assert!(completed["owner"].is_null());
    }

    #[tokio::test]
    async fn coordination_message_send_get_ack_and_inbox() {
        let harness = make_harness().await;
        let task_id =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "message-lifecycle-task").await;

        let send_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/messages",
                COORD_ALPHA_TOKEN,
                json!({
                    "task_id": task_id,
                    "recipient": "coord_alpha",
                    "kind": "status",
                    "payload": {"progress": "started"},
                    "idempotency_key": "message-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(send_resp.status(), StatusCode::OK);
        let message = body_json(send_resp).await;
        assert_eq!(message["sender"], "coord_alpha");
        assert_eq!(message["recipient"], "coord_alpha");
        assert!(message["acknowledged_at"].is_null());
        let message_id = message["message_id"].as_str().unwrap().to_owned();

        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/messages/{message_id}"),
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(body_json(get_resp).await["message_id"], message_id);

        let ack_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/messages/{message_id}/ack"),
                COORD_ALPHA_TOKEN,
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::OK);
        let acked = body_json(ack_resp).await;
        assert_eq!(acked["acknowledged_by"], "coord_alpha");
        assert!(acked["acknowledged_at"].is_string());

        let inbox_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/inbox?recipient=coord_alpha", COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(inbox_resp.status(), StatusCode::OK);
        let inbox = body_json(inbox_resp).await;
        let messages = inbox["messages"].as_array().unwrap();
        assert!(
            messages
                .iter()
                .any(|m| m["message_id"] == message_id && m["acknowledged_by"] == "coord_alpha")
        );
    }

    /// Regression for Codex finding 3832912248: a federated acknowledgement
    /// must succeed when the acknowledging token's identity differs from the
    /// message's recipient, as long as the claimed `actor` equals that
    /// recipient exactly. `COORD_WIDE_TOKEN`'s identity is `coord_wide`; the
    /// message here is addressed to `worker-b`, a name that is neither
    /// `coord_wide` nor any other configured token's identity, so this only
    /// passes if `route_coordination_message_ack` stops running the ack
    /// actor through `resolve_coordination_actor`'s identity-prefixing rule
    /// when the claim already matches the recipient. See
    /// `resolve_ack_actor`.
    #[tokio::test]
    async fn coordination_message_ack_succeeds_when_claim_matches_recipient_not_identity() {
        let harness = make_harness().await;
        let task_id =
            create_task(&harness, COORD_WIDE_TOKEN, "wing_alpha", "ack-identity-mismatch-task")
                .await;

        let send_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/messages",
                COORD_WIDE_TOKEN,
                json!({
                    "task_id": task_id,
                    "recipient": "worker-b",
                    "kind": "status",
                    "payload": {"progress": "started"},
                    "idempotency_key": "ack-identity-mismatch-message",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(send_resp.status(), StatusCode::OK);
        let message = body_json(send_resp).await;
        assert_eq!(message["recipient"], "worker-b");
        let message_id = message["message_id"].as_str().unwrap().to_owned();

        // The authenticated token identity (`coord_wide`) genuinely differs
        // from the claimed actor (`worker-b`) — the scenario the finding
        // requires. Before the fix this was mangled to
        // `coord_wide:worker-b`, which never equals the stored recipient, so
        // the ack was rejected as a coordination conflict.
        let ack_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/messages/{message_id}/ack"),
                COORD_WIDE_TOKEN,
                json!({"actor": "worker-b"}),
            ))
            .await
            .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::OK);
        let acked = body_json(ack_resp).await;
        assert_eq!(acked["acknowledged_by"], "worker-b");
        assert!(acked["acknowledged_at"].is_string());
    }

    /// Companion to the regression above: a claimed ack actor that is
    /// neither the caller's own token identity nor the message's recipient
    /// must still be rejected — proving the fix narrows the bypass to an
    /// exact recipient match rather than removing `resolve_coordination_actor`'s
    /// identity-prefixing protection altogether. `coord_wide` claims to be
    /// `someone_else`, which is not `worker-b` (the actual recipient), so
    /// `resolve_ack_actor` must still route it through the ordinary
    /// prefixing rule (`coord_wide:someone_else`), which cannot equal the
    /// stored recipient either way.
    #[tokio::test]
    async fn coordination_message_ack_still_rejects_a_claim_impersonating_someone_else() {
        let harness = make_harness().await;
        let task_id =
            create_task(&harness, COORD_WIDE_TOKEN, "wing_alpha", "ack-impersonation-task").await;

        let send_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/messages",
                COORD_WIDE_TOKEN,
                json!({
                    "task_id": task_id,
                    "recipient": "worker-b",
                    "kind": "status",
                    "payload": {"progress": "started"},
                    "idempotency_key": "ack-impersonation-message",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(send_resp.status(), StatusCode::OK);
        let message_id = body_json(send_resp).await["message_id"].as_str().unwrap().to_owned();

        let ack_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/messages/{message_id}/ack"),
                COORD_WIDE_TOKEN,
                json!({"actor": "someone_else"}),
            ))
            .await
            .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::CONFLICT);
        let body = body_json(ack_resp).await;
        assert_eq!(body["code"], "coordination_conflict");
    }

    #[tokio::test]
    async fn coordination_artifact_put_and_get() {
        let harness = make_harness().await;
        let task_id = create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "artifact-task").await;

        let put_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/artifacts",
                COORD_ALPHA_TOKEN,
                json!({
                    "task_id": task_id,
                    "role": "output",
                    "media_type": "text/plain",
                    "content": "artifact body",
                    "idempotency_key": "artifact-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(put_resp.status(), StatusCode::OK);
        let artifact = body_json(put_resp).await;
        assert_eq!(artifact["created_by"], "coord_alpha");
        assert_eq!(artifact["content"], "artifact body");
        let artifact_id = artifact["artifact_id"].as_str().unwrap().to_owned();

        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/artifacts/{artifact_id}"),
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let fetched = body_json(get_resp).await;
        assert_eq!(fetched["artifact_id"], artifact_id);
        assert_eq!(fetched["content_hash"], artifact["content_hash"]);
    }

    #[tokio::test]
    async fn coordination_result_put_and_get() {
        let harness = make_harness().await;
        let task_id = create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "result-task").await;

        let put_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/results",
                COORD_ALPHA_TOKEN,
                json!({
                    "task_id": task_id,
                    "payload": {"score": 42},
                    "idempotency_key": "result-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(put_resp.status(), StatusCode::OK);
        let result = body_json(put_resp).await;
        assert_eq!(result["created_by"], "coord_alpha");
        assert_eq!(result["payload"]["score"], 42);
        let result_id = result["result_id"].as_str().unwrap().to_owned();

        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/results/{result_id}"),
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(body_json(get_resp).await["result_id"], result_id);
    }

    #[tokio::test]
    async fn coordination_task_list_authorization_pagination_and_claim() {
        let harness = make_harness().await;
        let a = create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "list-a").await;
        create_task(&harness, ALICE_TOKEN, "wing_beta", "list-hidden").await;
        let b = create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "list-b").await;
        let response = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/tasks?limit=1", COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_json(response).await;
        assert_eq!(page["tasks"][0]["task_id"], a);
        assert!(page["tasks"][0].get("description").is_none());
        let cursor = page["next_cursor"].as_str().unwrap();
        let response = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/tasks?limit=1&cursor={cursor}"),
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        let page = body_json(response).await;
        assert_eq!(page["tasks"][0]["task_id"], b);
        assert!(page["next_cursor"].is_null());
        for wing in ["wing_beta", "wing_agents", "wing_unscoped"] {
            let response = harness
                .router
                .clone()
                .oneshot(authed_get(
                    &format!("/v1/coordination/tasks?wing={wing}"),
                    COORD_ALPHA_TOKEN,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let hidden = body_json(response).await;
            assert_eq!(hidden["tasks"], json!([]));
            assert!(hidden["next_cursor"].is_null());
        }
        let denied = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/tasks", "invalid-token"))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let forbidden = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/tasks", COORD_WRITE_ONLY_TOKEN))
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        let invalid = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/tasks?cursor=bad", COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let tiny = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/tasks?byte_budget=128", COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert!(!tiny.status().is_success());
        let claimed = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{b}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision":page["tasks"][0]["revision"],"lease_seconds":300}),
            ))
            .await
            .unwrap();
        assert_eq!(claimed.status(), StatusCode::OK);
        assert!(body_json(claimed).await.get("description").is_some());
    }

    #[tokio::test]
    async fn coordination_events_feed_pages_with_cursor() {
        let harness = make_harness().await;
        let task_id = create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "events-task").await;
        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::OK);

        // Page through with limit=1, following next_cursor, collecting every
        // event for this task; the cursor is opaque, so it is only ever
        // round-tripped verbatim, never parsed.
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let uri = match &cursor {
                Some(c) => format!(
                    "/v1/coordination/events?task_id={task_id}&limit=1&cursor={}",
                    urlencoded(c)
                ),
                None => format!("/v1/coordination/events?task_id={task_id}&limit=1"),
            };
            let resp =
                harness.router.clone().oneshot(authed_get(&uri, COORD_ALPHA_TOKEN)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let page = body_json(resp).await;
            let events = page["events"].as_array().unwrap().clone();
            assert!(events.len() <= 1);
            seen.extend(events);
            let next = page["next_cursor"].as_str().map(str::to_owned);
            assert!(seen.len() <= 10, "paging should terminate well before this");
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(seen.len(), 2, "expected task_created + task_claimed");
        assert_eq!(seen[0]["event_type"], "task_created");
        assert_eq!(seen[1]["event_type"], "task_claimed");
    }

    #[tokio::test]
    async fn coordination_task_get_masks_invisible_wing_as_404() {
        let harness = make_harness().await;
        let (task_id, ..) = seed_coordination_wing_beta_fixtures(&harness).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/coordination/tasks/{task_id}"), COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(resp).await["code"], "not_found");

        // A genuinely missing task gets the identical 404 shape — the caller
        // can never distinguish "does not exist" from "exists, wrong wing".
        let missing_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/tasks/task_missing", COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn coordination_message_get_masks_invisible_wing_as_404() {
        let harness = make_harness().await;
        let (_, message_id, ..) = seed_coordination_wing_beta_fixtures(&harness).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/messages/{message_id}"),
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn coordination_artifact_get_masks_invisible_wing_as_404() {
        let harness = make_harness().await;
        let (_, _, artifact_id, _) = seed_coordination_wing_beta_fixtures(&harness).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/artifacts/{artifact_id}"),
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn coordination_result_get_masks_invisible_wing_as_404() {
        let harness = make_harness().await;
        let (.., result_id) = seed_coordination_wing_beta_fixtures(&harness).await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/results/{result_id}"),
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn coordination_actor_impersonation_is_prefixed_not_trusted() {
        let harness = make_harness().await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "impersonation-1",
                    "created_by": "someone-else",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // The authenticated identity wins: a claimed name that disagrees with
        // it is folded in as `{identity}:{claimed}`, never trusted verbatim —
        // a remote caller cannot impersonate a local actor.
        assert_eq!(body_json(resp).await["created_by"], "coord_alpha:someone-else");

        let resp2 = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "impersonation-2",
                    "created_by": "coord_alpha",
                }),
            ))
            .await
            .unwrap();
        // A claimed name equal to the identity is stored bare, not doubled up.
        assert_eq!(body_json(resp2).await["created_by"], "coord_alpha");
    }

    #[tokio::test]
    async fn coordination_handoff_rejects_foreign_identity_namespaces() {
        let harness = make_harness().await;
        let task_id =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "handoff-namespace").await;
        let response = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision":0,"lease_seconds":300}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = harness.router.clone().oneshot(authed_json_request(
            Method::POST, "/v1/coordination/artifacts", COORD_ALPHA_TOKEN,
            json!({"task_id":task_id,"role":"checkpoint","media_type":"application/json","content":"{}","idempotency_key":"checkpoint-namespace"}),
        )).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let artifact = body_json(response).await;
        for executor in [
            "claude",
            "coord_beta:worker",
            "coord_alpha:",
            "coord_alpha:worker:other",
            "coord_alpha_other:worker",
        ] {
            let response = harness.router.clone().oneshot(authed_json_request(
                Method::POST, &format!("/v1/coordination/tasks/{task_id}/transition"), COORD_ALPHA_TOKEN,
                json!({"expected_revision":1,"state":"pending","details":{"reason":"move","checkpoint_handoff":{"executor":executor,"artifact_id":artifact["artifact_id"]}}}),
            )).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{executor}");
            assert!(body_json(response).await.to_string().contains("coord_alpha:<worker>"));
        }
        // Same-token identities, including the bare token itself, are valid targets.
        for (revision, executor, actor) in
            [(1, "coord_alpha:worker", None), (2, "coord_alpha", Some("worker"))]
        {
            let response = harness.router.clone().oneshot(authed_json_request(
                Method::POST, &format!("/v1/coordination/tasks/{task_id}/transition"), COORD_ALPHA_TOKEN,
                json!({"expected_revision":revision,"actor":actor,"state":"pending","details":{"reason":"move","checkpoint_handoff":{"executor":executor,"artifact_id":artifact["artifact_id"]}}}),
            )).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_json(response).await["owner"], executor);
        }
    }

    #[tokio::test]
    async fn coordination_stale_revision_conflict_reports_actual_revision() {
        let harness = make_harness().await;
        let task_id =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "stale-revision-task").await;

        let first = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(body_json(first).await["revision"], 1);

        // Renewing at the now-stale revision 0 is a revision conflict, not a
        // silent overwrite, and the body carries the real current revision
        // rather than requiring the client to re-fetch to find out.
        let stale = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/renew"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let body = body_json(stale).await;
        assert_eq!(body["code"], "revision_conflict");
        assert_eq!(body["expected_revision"], 0);
        assert_eq!(body["actual_revision"], 1);
    }

    #[tokio::test]
    async fn coordination_claim_of_task_leased_by_another_worker_is_conflict() {
        let harness = make_harness().await;
        let task_id = create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "leased-task").await;

        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300, "worker": "worker-a"}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::OK);
        assert_eq!(body_json(claim_resp).await["revision"], 1);

        // A second worker claims at the now-*correct* revision — this is not
        // a stale-revision conflict, it is a live-lease conflict: worker-a's
        // 300s lease has not expired, so the wire shape carries no revision
        // pair (retrying with a fresher revision would not help).
        let second = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 1, "lease_seconds": 300, "worker": "worker-b"}),
            ))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let body = body_json(second).await;
        assert_eq!(body["code"], "coordination_conflict");
        assert!(body["expected_revision"].is_null());
        assert!(body["actual_revision"].is_null());
    }

    #[tokio::test]
    async fn coordination_events_feed_filters_by_wing_and_fails_closed() {
        let harness = make_harness().await;
        let alpha_task =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "wing-filter-alpha").await;
        let _beta_task = create_task(&harness, ALICE_TOKEN, "wing_beta", "wing-filter-beta").await;

        let resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/events?limit=100", COORD_ALPHA_TOKEN))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let page = body_json(resp).await;
        let events = page["events"].as_array().unwrap();
        assert!(!events.is_empty());
        // A token scoped to wing_alpha sees only wing_alpha's events, even
        // though wing_beta's task_created event exists in the same
        // underlying feed: the same fail-closed-by-default rule
        // `change_event_visible` uses for `/v1/changes`, applied here to a
        // column that (unlike the generic changes feed) is always populated,
        // so nothing is ever admitted for lack of a determinable wing.
        assert!(events.iter().all(|event| event["wing"] == "wing_alpha"));
        assert!(events.iter().any(|event| event["entity_id"] == alpha_task));

        let all_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/events?limit=100", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(all_resp.status(), StatusCode::OK);
        let all_events = body_json(all_resp).await["events"].as_array().unwrap().clone();
        assert!(all_events.iter().any(|event| event["wing"] == "wing_alpha"));
        assert!(all_events.iter().any(|event| event["wing"] == "wing_beta"));
    }

    #[tokio::test]
    async fn coordination_write_scope_without_claim_can_create_but_not_claim() {
        let harness = make_harness().await;

        let create_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_WRITE_ONLY_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "write-only-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::OK);
        let task_id = body_json(create_resp).await["task_id"].as_str().unwrap().to_owned();

        // The operation gate rejects before the handler (and its wing check)
        // ever run — `coord_write_only` holds no `coordination_claim` grant
        // for any wing, so this is 403 (operation not permitted at all), not
        // the 404 wing-masking the get/message/artifact/result tests exercise.
        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_WRITE_ONLY_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn coordination_claim_scope_implies_write_on_every_write_route() {
        // issue #102 Stage 7: a token scoped to `coordination_claim` alone
        // (no `coordination_write`) must reach every write route, because
        // claiming a task inherently requires the writes claiming itself
        // entails. `COORD_CLAIM_ONLY_TOKEN` carries no `coordination_read`
        // either, so this also proves the implication runs claim -> write
        // only, not claim -> read.
        let harness = make_harness().await;

        let create_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_CLAIM_ONLY_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "claim-only-create-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::OK, "claim-only token should create a task");
        let task_id = body_json(create_resp).await["task_id"].as_str().unwrap().to_owned();

        let message_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/messages",
                COORD_CLAIM_ONLY_TOKEN,
                json!({
                    "task_id": task_id, "recipient": "someone", "kind": "status",
                    "payload": {}, "idempotency_key": "claim-only-message-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(message_resp.status(), StatusCode::OK, "claim-only token should send a message");
        let message_id = body_json(message_resp).await["message_id"].as_str().unwrap().to_owned();

        let ack_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/messages/{message_id}/ack"),
                COORD_CLAIM_ONLY_TOKEN,
                json!({"actor": "someone"}),
            ))
            .await
            .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::OK, "claim-only token should ack a message");

        let artifact_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/artifacts",
                COORD_CLAIM_ONLY_TOKEN,
                json!({
                    "task_id": task_id, "role": "output", "media_type": "text/plain",
                    "content": "claim-only artifact", "idempotency_key": "claim-only-artifact-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(
            artifact_resp.status(),
            StatusCode::OK,
            "claim-only token should put an artifact"
        );

        let result_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/results",
                COORD_CLAIM_ONLY_TOKEN,
                json!({
                    "task_id": task_id, "payload": {},
                    "idempotency_key": "claim-only-result-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(result_resp.status(), StatusCode::OK, "claim-only token should put a result");

        // The implication does not extend to reads: no `coordination_read`
        // grant means the coarse operation gate rejects before the
        // handler's wing check ever runs.
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/tasks/{task_id}"),
                COORD_CLAIM_ONLY_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::FORBIDDEN);

        let inbox_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/inbox?recipient=someone", COORD_CLAIM_ONLY_TOKEN))
            .await
            .unwrap();
        assert_eq!(inbox_resp.status(), StatusCode::FORBIDDEN);
    }

    // ─── Coordination review-finding regressions (2026-08-20) ───────────────

    #[tokio::test]
    async fn coordination_task_create_in_wing_agents_is_rejected_with_422() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                ALICE_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_agents",
                    "idempotency_key": "diary-create-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(resp).await["code"], "diary_not_federated");
    }

    /// Mirrors `coordination_task_create_in_wing_agents_is_rejected_with_422` for the other
    /// reserved wing (issue #102 Stage 8): `wing_unscoped` is refused outright too, with its own
    /// typed code rather than storage's untyped invariant surfacing as a 500.
    #[tokio::test]
    async fn coordination_task_create_in_wing_unscoped_is_rejected_with_422() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                ALICE_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_unscoped",
                    "idempotency_key": "unscoped-create-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(resp).await["code"], "unscoped_not_federated");
    }

    /// Mirrors `coordination_wing_agents_task_is_masked_from_every_route`'s claim assertion for
    /// `wing_unscoped` (issue #102 Stage 8): a claim (write-shaped) against a task already
    /// parked there is rejected with the explicit 422, not masked as 404 — a write is not an
    /// existence-oracle risk the way a read is.
    ///
    /// Unlike `wing_agents` (which storage happily creates tasks in — only the server refuses to
    /// federate them), `CoordinationStore::create_task` itself refuses `wing_unscoped`
    /// outright, so there is no in-process way to produce this row; it seeds one directly via
    /// SQL against the same sqlite file the harness's `CoordinationStore` opens, exactly the way
    /// `wing_unscoped` rows exist in the wild: pre-dating wings entirely (see
    /// `ensure_schema_upgrades_a_pre_phase3_palace_and_preserves_existing_tasks` in
    /// `agentpalace-storage`, which does the same thing for the storage-level tests).
    #[tokio::test]
    async fn coordination_task_claim_in_wing_unscoped_is_rejected_with_422() {
        let harness = make_harness().await;
        let db_path = harness.state.config.palace_path.join("storage.sqlite3");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open storage db");
            conn.execute(
                "INSERT INTO coordination_tasks(task_id,title,description,state,revision,created_by,dependencies_json,idempotency_key,created_at,updated_at,wing) \
                 VALUES ('task_unscoped_seed','legacy','d','pending',0,'alice','[]','unscoped-seed-1','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','wing_unscoped')",
                [],
            )
            .expect("seed legacy wing_unscoped task row");
        }

        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks/task_unscoped_seed/claim",
                ALICE_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(claim_resp).await["code"], "unscoped_not_federated");

        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/tasks/task_unscoped_seed", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::NOT_FOUND, "a read stays masked as 404");
    }

    /// Replaying a task-create idempotency key whose stored legacy task is on `wing_unscoped`
    /// must return 422 `unscoped_not_federated`, not 409 `idempotency_key_conflict`
    /// (issue #102 Stage 8).
    #[tokio::test]
    async fn coordination_task_create_replay_in_wing_unscoped_is_rejected_with_422() {
        let harness = make_harness().await;
        let db_path = harness.state.config.palace_path.join("storage.sqlite3");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open storage db");
            conn.execute(
                "INSERT INTO coordination_tasks(task_id,title,description,state,revision,created_by,dependencies_json,idempotency_key,created_at,updated_at,wing) \
                 VALUES ('task_unscoped_replay_seed','legacy','d','pending',0,'alice','[]','unscoped-replay-key-1','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','wing_unscoped')",
                [],
            )
            .expect("seed legacy wing_unscoped task row");
        }

        let replay_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                ALICE_TOKEN,
                json!({
                    "title": "replayed task",
                    "description": "d",
                    "wing": "wing_alpha",
                    "idempotency_key": "unscoped-replay-key-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(replay_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(replay_resp).await["code"], "unscoped_not_federated");
    }

    /// Seeds a task directly in `wing_agents` via the coordination store
    /// (bypassing the HTTP create route, which now refuses to create one at
    /// all — see `coordination_task_create_in_wing_agents_is_rejected_with_422`),
    /// plus a message on it. Proves every read and feed route still masks
    /// pre-existing `wing_agents` coordination state, and that a write
    /// against it is rejected outright, regardless of the caller's token
    /// scope.
    #[tokio::test]
    async fn coordination_wing_agents_task_is_masked_from_every_route() {
        let harness = make_harness().await;
        let task = harness
            .state
            .coordination
            .create_task(&NewTask {
                title: "diary-shaped".into(),
                description: "d".into(),
                created_by: "alice".into(),
                wing: "wing_agents".into(),
                idempotency_key: "diary-seed-1".into(),
                parent_id: None,
                dependencies: vec![],
                budget: None,
                expires_at: None,
            })
            .expect("seed wing_agents task directly through storage");
        let message = harness
            .state
            .coordination
            .send_message(&NewMessage {
                task_id: task.task_id.clone(),
                sender: "alice".into(),
                recipient: "someone".into(),
                kind: "status".into(),
                payload: serde_json::json!({}),
                idempotency_key: "diary-seed-message-1".into(),
                envelope_version: 1,
            })
            .expect("seed message on the wing_agents task");

        // GET is masked as 404, unrestricted ALICE_TOKEN included — the
        // diary override applies regardless of scope, not just to a
        // narrowly-scoped caller.
        let get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/coordination/tasks/{}", task.task_id), ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::NOT_FOUND);

        let message_get_resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                &format!("/v1/coordination/messages/{}", message.message_id),
                ALICE_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(message_get_resp.status(), StatusCode::NOT_FOUND);

        // A write against the task (claim) is rejected with the explicit
        // diary error, not masked as 404 — a write is not an
        // existence-oracle risk the way a read is.
        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{}/claim", task.task_id),
                ALICE_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(claim_resp).await["code"], "diary_not_federated");

        // The inbox never surfaces the seeded message, whether unfiltered or
        // explicitly filtered to wing_agents.
        let inbox_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/inbox?recipient=someone", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(inbox_resp.status(), StatusCode::OK);
        let inbox = body_json(inbox_resp).await;
        assert!(inbox["messages"].as_array().unwrap().is_empty());

        let inbox_wing_resp = harness
            .router
            .clone()
            .oneshot(authed_get(
                "/v1/coordination/inbox?recipient=someone&wing=wing_agents",
                ALICE_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(inbox_wing_resp.status(), StatusCode::OK);
        assert!(body_json(inbox_wing_resp).await["messages"].as_array().unwrap().is_empty());

        // The event feed never surfaces wing_agents events either, whether
        // unfiltered or explicitly filtered.
        let events_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/events?limit=200", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(events_resp.status(), StatusCode::OK);
        let events = body_json(events_resp).await;
        assert!(
            events["events"].as_array().unwrap().iter().all(|e| e["wing"] != "wing_agents"),
            "no wing_agents event should ever be federated"
        );

        let events_wing_resp = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/events?wing=wing_agents&limit=200", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(events_wing_resp.status(), StatusCode::OK);
        assert!(body_json(events_wing_resp).await["events"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn coordination_events_cursor_does_not_leak_invisible_wing_volume() {
        let harness = make_harness().await;
        // wing_secret is invisible to COORD_ALPHA_TOKEN (scoped to wing_alpha only). Seed two
        // events in it — a pre-fix cursor computed over the unfiltered page would report
        // `has_more: true` and hand back a real sequence number here, distinguishing "has
        // events" from "empty" in a single request even though the response's own `events`
        // list is (correctly) empty either way.
        let secret_task = create_task(&harness, ALICE_TOKEN, "wing_secret", "leak-secret-1").await;
        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{secret_task}/claim"),
                ALICE_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::OK);

        let with_events = harness
            .router
            .clone()
            .oneshot(authed_get(
                "/v1/coordination/events?wing=wing_secret&limit=1",
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(with_events.status(), StatusCode::OK);

        // A wing that genuinely has zero events must produce the identical body: same empty
        // list, same null cursor — otherwise the cursor is an existence-and-volume oracle for
        // wings this token cannot see, exactly the class of leak `4cac227` closed for
        // `parent_id`/`dependencies`.
        let without_events = harness
            .router
            .clone()
            .oneshot(authed_get(
                "/v1/coordination/events?wing=wing_ghost&limit=1",
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(without_events.status(), StatusCode::OK);

        assert_eq!(body_json(with_events).await, body_json(without_events).await);
    }

    #[tokio::test]
    async fn coordination_events_cursor_does_not_leak_diary_wing_volume() {
        let harness = make_harness().await;
        // Seed two wing_agents events directly through storage — the HTTP create route refuses
        // to create a task there at all (`coordination_task_create_in_wing_agents_is_rejected_with_422`).
        let task = harness
            .state
            .coordination
            .create_task(&NewTask {
                title: "diary-shaped".into(),
                description: "d".into(),
                created_by: "alice".into(),
                wing: "wing_agents".into(),
                idempotency_key: "leak-diary-1".into(),
                parent_id: None,
                dependencies: vec![],
                budget: None,
                expires_at: None,
            })
            .expect("seed wing_agents task directly through storage");
        harness
            .state
            .coordination
            .send_message(&NewMessage {
                task_id: task.task_id.clone(),
                sender: "alice".into(),
                recipient: "someone".into(),
                kind: "status".into(),
                payload: serde_json::json!({}),
                idempotency_key: "leak-diary-message-1".into(),
                envelope_version: 1,
            })
            .expect("seed message on the wing_agents task");

        // ALICE_TOKEN is unrestricted, but the diary hard-override still applies unconditionally:
        // an explicit `?wing=wing_agents` filter must be indistinguishable from a wing with no
        // events at all, for every caller, not just a narrowly scoped one.
        let with_events = harness
            .router
            .clone()
            .oneshot(authed_get("/v1/coordination/events?wing=wing_agents&limit=1", ALICE_TOKEN))
            .await
            .unwrap();
        assert_eq!(with_events.status(), StatusCode::OK);

        let without_events = harness
            .router
            .clone()
            .oneshot(authed_get(
                "/v1/coordination/events?wing=wing_ghost_diary&limit=1",
                ALICE_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(without_events.status(), StatusCode::OK);

        assert_eq!(body_json(with_events).await, body_json(without_events).await);
    }

    #[tokio::test]
    async fn coordination_events_pagination_of_own_wing_is_unaffected_by_interleaved_invisible_rows()
     {
        let harness = make_harness().await;
        // Interleave wing_alpha (visible to COORD_ALPHA_TOKEN) and wing_beta (invisible) task
        // creation so visible and invisible global sequence numbers alternate. This is the
        // regression that matters most: a visibility filter applied incorrectly could shift or
        // miscount the cursor boundary when invisible rows sit *between* visible ones, not just
        // at the edges of the feed.
        let alpha1 =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "interleave-alpha-1").await;
        let _beta1 = create_task(&harness, ALICE_TOKEN, "wing_beta", "interleave-beta-1").await;
        let alpha2 =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "interleave-alpha-2").await;
        let _beta2 = create_task(&harness, ALICE_TOKEN, "wing_beta", "interleave-beta-2").await;
        let alpha3 =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "interleave-alpha-3").await;

        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let uri = match &cursor {
                Some(c) => format!("/v1/coordination/events?limit=1&cursor={}", urlencoded(c)),
                None => "/v1/coordination/events?limit=1".to_owned(),
            };
            let resp =
                harness.router.clone().oneshot(authed_get(&uri, COORD_ALPHA_TOKEN)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let page = body_json(resp).await;
            let events = page["events"].as_array().unwrap().clone();
            assert!(events.len() <= 1);
            seen.extend(events);
            let next = page["next_cursor"].as_str().map(str::to_owned);
            assert!(seen.len() <= 20, "paging should terminate well before this");
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert!(
            seen.iter().all(|e| e["wing"] == "wing_alpha"),
            "an invisible wing must never surface, interleaved or not"
        );
        assert_eq!(
            seen.len(),
            3,
            "task_created for each of the three alpha tasks, none skipped or duplicated"
        );
        assert_eq!(seen[0]["entity_id"], alpha1);
        assert_eq!(seen[1]["entity_id"], alpha2);
        assert_eq!(seen[2]["entity_id"], alpha3);
    }

    #[tokio::test]
    async fn coordination_inbox_cursor_does_not_leak_invisible_wing_recipient_volume() {
        let harness = make_harness().await;
        // wing_secret is invisible to COORD_ALPHA_TOKEN. Seed three messages to a recipient
        // name COORD_ALPHA_TOKEN merely guesses at — `recipient` is compared against no
        // identity, by design, so any coordination_read token may probe any recipient string.
        let secret_task =
            create_task(&harness, ALICE_TOKEN, "wing_secret", "leak-inbox-secret-1").await;
        for key in ["leak-inbox-1", "leak-inbox-2", "leak-inbox-3"] {
            let resp = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/coordination/messages",
                    ALICE_TOKEN,
                    json!({
                        "task_id": secret_task, "recipient": "victim_agent", "kind": "status",
                        "payload": {}, "idempotency_key": key,
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }

        let with_messages = harness
            .router
            .clone()
            .oneshot(authed_get(
                "/v1/coordination/inbox?recipient=victim_agent&limit=1",
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(with_messages.status(), StatusCode::OK);

        // A recipient with genuinely zero messages must produce the identical body.
        let without_messages = harness
            .router
            .clone()
            .oneshot(authed_get(
                "/v1/coordination/inbox?recipient=victim_ghost&limit=1",
                COORD_ALPHA_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(without_messages.status(), StatusCode::OK);

        assert_eq!(body_json(with_messages).await, body_json(without_messages).await);
    }

    #[tokio::test]
    async fn coordination_idempotency_replay_across_narrowed_scope_is_conflict() {
        let harness = make_harness().await;

        // coord_wide is initially scoped to every wing; create a task in
        // wing_beta under a key it will replay below.
        let original = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_WIDE_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_beta",
                    "idempotency_key": "narrowed-replay-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(original.status(), StatusCode::OK);
        assert_eq!(body_json(original).await["wing"], "wing_beta");

        // Narrow coord_wide's scope to wing_alpha only, then wait past the
        // registry's mtime-based reload granularity (matches
        // `hot_reload_picks_up_scope_change`).
        let token_file = harness._tempdir.path().join("tokens.json");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let mut tokens = default_tokens_json();
        for entry in tokens.as_array_mut().unwrap() {
            if entry["name"] == "coord_wide" {
                entry["scopes"] = json!([{
                    "wings": ["wing_alpha"],
                    "operations": ["coordination_read", "coordination_write", "coordination_claim"],
                }]);
            }
        }
        std::fs::write(&token_file, serde_json::to_string(&tokens).unwrap()).unwrap();
        restrict_token_file(&token_file);

        // Replaying the same key, now naming an authorized wing_alpha wing,
        // must not hand back the wing_beta task: the wing the caller can now
        // see was never authorized for the record storage actually has.
        let replay = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_WIDE_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "narrowed-replay-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        let body = body_json(replay).await;
        assert_eq!(body["code"], "idempotency_key_conflict");
        // The message must not disclose the wing or any task content.
        let message = body["message"].as_str().unwrap();
        assert!(!message.contains("wing_beta"), "{message}");
    }

    #[tokio::test]
    async fn coordination_message_replay_across_unauthorized_task_is_conflict() {
        let harness = make_harness().await;

        // coord_wide creates a task in wing_beta, then sends a message on it
        // under a key it will replay below.
        let beta_task =
            create_task(&harness, COORD_WIDE_TOKEN, "wing_beta", "msg-replay-beta").await;
        let original = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/messages",
                COORD_WIDE_TOKEN,
                json!({
                    "task_id": beta_task, "recipient": "someone", "kind": "status",
                    "payload": {}, "idempotency_key": "msg-replay-key-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(original.status(), StatusCode::OK);

        // Narrow scope to wing_alpha only.
        let token_file = harness._tempdir.path().join("tokens.json");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let mut tokens = default_tokens_json();
        for entry in tokens.as_array_mut().unwrap() {
            if entry["name"] == "coord_wide" {
                entry["scopes"] = json!([{
                    "wings": ["wing_alpha"],
                    "operations": ["coordination_read", "coordination_write", "coordination_claim"],
                }]);
            }
        }
        std::fs::write(&token_file, serde_json::to_string(&tokens).unwrap()).unwrap();
        restrict_token_file(&token_file);

        // Create a decoy task in the now-authorized wing_alpha, then replay
        // the message key against it. The replay must not return the
        // original wing_beta message.
        let alpha_task =
            create_task(&harness, COORD_WIDE_TOKEN, "wing_alpha", "msg-replay-alpha").await;
        let replay = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/messages",
                COORD_WIDE_TOKEN,
                json!({
                    "task_id": alpha_task, "recipient": "someone", "kind": "status",
                    "payload": {}, "idempotency_key": "msg-replay-key-1",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(replay).await["code"], "idempotency_key_conflict");
    }

    #[tokio::test]
    async fn coordination_inbox_cursor_does_not_skip_the_second_visible_message() {
        let harness = make_harness().await;
        let task_id =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "inbox-cursor-task").await;

        for key in ["inbox-cursor-1", "inbox-cursor-2"] {
            let resp = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/coordination/messages",
                    COORD_ALPHA_TOKEN,
                    json!({
                        "task_id": task_id, "recipient": "coord_alpha", "kind": "status",
                        "payload": {}, "idempotency_key": key,
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }

        // Page through with limit=1, following next_cursor, exactly as
        // `coordination_events_feed_pages_with_cursor` does for events.
        // Before the fix, storage found no third message and reported
        // `next_cursor: None` on the very first (over-fetched) page even
        // though a second visible message was still unread, making it
        // permanently unreachable.
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let uri = match &cursor {
                Some(c) => format!(
                    "/v1/coordination/inbox?recipient=coord_alpha&limit=1&cursor={}",
                    urlencoded(c)
                ),
                None => "/v1/coordination/inbox?recipient=coord_alpha&limit=1".to_owned(),
            };
            let resp =
                harness.router.clone().oneshot(authed_get(&uri, COORD_ALPHA_TOKEN)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let page = body_json(resp).await;
            let messages = page["messages"].as_array().unwrap().clone();
            assert!(messages.len() <= 1);
            seen.extend(messages);
            let next = page["next_cursor"].as_str().map(str::to_owned);
            assert!(seen.len() <= 10, "paging should terminate well before this");
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(seen.len(), 2, "both visible messages must eventually be reachable");
    }

    #[test]
    fn token_registry_rejects_colon_in_token_name() {
        let tempdir = TempDir::new().unwrap();
        let token_file = tempdir.path().join("tokens.json");
        std::fs::write(
            &token_file,
            serde_json::to_string(&serde_json::json!([
                {"token": ALICE_TOKEN, "name": "ci:worker", "enabled": true},
            ]))
            .unwrap(),
        )
        .unwrap();
        restrict_token_file(&token_file);

        let err = TokenRegistry::load(token_file).unwrap_err();
        assert!(err.to_string().contains("must not contain"), "{err}");
    }

    #[tokio::test]
    async fn coordination_claimed_actor_containing_colon_is_rejected() {
        let harness = make_harness().await;
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "colon-claim-1",
                    "created_by": "ci:worker",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn coordination_claim_with_oversized_lease_seconds_returns_400_not_a_panic() {
        let harness = make_harness().await;
        let task_id =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "oversized-lease-route-task")
                .await;

        let claim_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": i64::MAX}),
            ))
            .await
            .unwrap();
        assert_eq!(claim_resp.status(), StatusCode::BAD_REQUEST);

        // A sane claim, then an oversized renewal, exercises the same bound
        // on the renew route.
        let ok_claim = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/claim"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 0, "lease_seconds": 300}),
            ))
            .await
            .unwrap();
        assert_eq!(ok_claim.status(), StatusCode::OK);

        let renew_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                &format!("/v1/coordination/tasks/{task_id}/renew"),
                COORD_ALPHA_TOKEN,
                json!({"expected_revision": 1, "lease_seconds": i64::MAX}),
            ))
            .await
            .unwrap();
        assert_eq!(renew_resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn coordination_task_create_masks_unauthorized_dependency_as_missing() {
        let harness = make_harness().await;
        // A real task, hidden in wing_beta, that coord_alpha (scoped to
        // wing_alpha only) cannot see.
        let hidden_dependency =
            create_task(&harness, ALICE_TOKEN, "wing_beta", "oracle-hidden-dependency").await;

        let hidden_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "oracle-hidden-1",
                    "dependencies": [hidden_dependency],
                }),
            ))
            .await
            .unwrap();

        let missing_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "oracle-missing-1",
                    "dependencies": ["task_does_not_exist_at_all"],
                }),
            ))
            .await
            .unwrap();

        // A hidden, real cross-wing id and a genuinely nonexistent id must be
        // indistinguishable: same status, same error shape — otherwise the
        // route is an existence oracle for wings this token cannot read.
        assert_eq!(hidden_resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(hidden_resp).await["code"], "not_found");
        assert_eq!(body_json(missing_resp).await["code"], "not_found");

        // Same rule for `parent_id`.
        let hidden_parent_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "oracle-hidden-parent-1",
                    "parent_id": hidden_dependency,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(hidden_parent_resp.status(), StatusCode::NOT_FOUND);

        // A visible dependency still works normally.
        let visible_dependency =
            create_task(&harness, COORD_ALPHA_TOKEN, "wing_alpha", "oracle-visible-dependency")
                .await;
        let visible_resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/coordination/tasks",
                COORD_ALPHA_TOKEN,
                json!({
                    "title": "t", "description": "d", "wing": "wing_alpha",
                    "idempotency_key": "oracle-visible-1",
                    "dependencies": [visible_dependency],
                }),
            ))
            .await
            .unwrap();
        assert_eq!(visible_resp.status(), StatusCode::OK);
    }

    // ─── Drawer corrections (issue #156) ─────────────────────────────────────

    /// POST `body` to `/v1/drawers/corrections` with `token`; returns status and JSON body.
    async fn post_correction(harness: &Harness, token: &str, body: Value) -> (StatusCode, Value) {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers/corrections", token, body))
            .await
            .unwrap();
        let status = resp.status();
        (status, body_json(resp).await)
    }

    /// Files one drawer through `POST /v1/drawers` (near-duplicates allowed) and returns its ID.
    async fn add_for_correction(
        harness: &Harness,
        token: &str,
        wing: &str,
        room: &str,
        content: &str,
    ) -> String {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                token,
                json!({"wing": wing, "room": room, "content": content, "allow_near_duplicate": true}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "seeding {content} failed");
        body_json(resp).await["drawer_id"].as_str().unwrap().to_owned()
    }

    async fn search_as(harness: &Harness, token: &str, body: Value) -> Value {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers/search", token, body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        body_json(resp).await
    }

    async fn get_drawer_as(harness: &Harness, token: &str, id: &str) -> (StatusCode, Value) {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_get(&format!("/v1/drawers/{id}"), token))
            .await
            .unwrap();
        let status = resp.status();
        (status, body_json(resp).await)
    }

    #[tokio::test]
    async fn info_advertises_drawer_corrections_v1() {
        let harness = make_harness().await;
        let resp = harness.router.clone().oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        let body = body_json(resp).await;
        let capabilities = body["capabilities"].as_array().unwrap();
        assert!(capabilities.iter().any(|c| c == "drawer_corrections_v1"), "{body}");
    }

    #[tokio::test]
    async fn corrections_route_replays_an_explicit_operation_after_its_target_was_deleted() {
        let harness = make_harness().await;
        let target = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust soon deleted").await;
        let request = json!({"kind": "retracted", "reason": "r", "targets": [target], "operation_id": "op-deleted"});
        let (_, filed) = post_correction(&harness, ALICE_TOKEN, request.clone()).await;
        assert_eq!(filed["success"], true, "{filed}");
        let resp = harness
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/v1/drawers/{target}"))
                    .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let (_, replay) = post_correction(&harness, ALICE_TOKEN, request).await;
        assert_eq!(replay["replayed"], true, "{replay}");
        assert_eq!(replay["correction_id"], filed["correction_id"]);
        // Without an earlier record of that operation the target is simply missing.
        let (_, missing) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [target], "operation_id": "op-new"}),
        )
        .await;
        assert_eq!(missing["reason"], "targets_missing", "{missing}");
    }

    #[tokio::test]
    async fn corrections_route_files_each_kind_withdraws_and_replays() {
        let harness = make_harness().await;
        let superseded = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust fact one").await;
        let corrected = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "auth fact two").await;
        let retracted = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "session fact three").await;

        let superseded_request = json!({
            "kind": "superseded", "targets": [superseded], "content": "the newer first fact",
            "reason": "moved on", "valid_to": "2026-11-01", "operation_id": "op-superseded",
            "added_by": "agent-x",
        });
        let (status, first) = post_correction(&harness, ALICE_TOKEN, superseded_request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["success"], true, "{first}");
        assert_eq!(first["kind"], "superseded");
        assert_eq!(first["wing"], "wing_alpha");
        assert_eq!(first["room"], "facts");
        assert_eq!(first["valid_to"], "2026-11-01");
        assert_eq!(first["replayed"], false);
        assert_eq!(first["by"]["credential"]["name"], "alice", "{first}");
        assert_eq!(first["by"]["agent"]["name"], "agent-x", "{first}");
        let replacement = first["replacement_drawer_id"].as_str().unwrap().to_owned();

        // A replayed retry answers with the stored correction and writes nothing new.
        let (status, replay) = post_correction(&harness, ALICE_TOKEN, superseded_request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(replay["replayed"], true, "{replay}");
        assert_eq!(replay["correction_id"], first["correction_id"]);
        assert_eq!(replay["replacement_drawer_id"], first["replacement_drawer_id"]);

        let (_, fixed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "corrected", "targets": [corrected], "content": "the fixed second fact", "reason": "typo"}),
        )
        .await;
        assert_eq!(fixed["success"], true, "{fixed}");
        assert_eq!(fixed["kind"], "corrected");

        let (_, retraction) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "targets": [retracted], "reason": "never true"}),
        )
        .await;
        assert_eq!(retraction["success"], true, "{retraction}");
        assert!(retraction["replacement_drawer_id"].is_null());

        let (_, withdrawal) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"action": "withdraw", "correction_id": retraction["correction_id"], "reason": "it was true"}),
        )
        .await;
        assert_eq!(withdrawal["success"], true, "{withdrawal}");
        assert_eq!(withdrawal["action"], "withdraw");
        assert_eq!(withdrawal["correction_id"], retraction["correction_id"]);

        // GET /v1/drawers/{id} carries the correction members of a corrected drawer and of a
        // replacement, and none for an uncorrected drawer.
        let (_, target) = get_drawer_as(&harness, ALICE_TOKEN, &superseded).await;
        assert_eq!(target["head_correction_id"], first["correction_id"], "{target}");
        assert_eq!(target["corrections"].as_array().unwrap().len(), 1);
        assert_eq!(target["chain"]["end"]["drawer_id"], replacement.as_str());
        let (_, current) = get_drawer_as(&harness, ALICE_TOKEN, &replacement).await;
        assert_eq!(current["introduced_by"]["correction_id"], first["correction_id"], "{current}");
        assert_eq!(current["ingest_mode"], "federation_write");
        let plain = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "cli fact four").await;
        let (_, plain) = get_drawer_as(&harness, ALICE_TOKEN, &plain).await;
        assert!(plain.get("head_correction_id").is_none(), "{plain}");
        assert!(plain.get("corrections").is_none(), "{plain}");
    }

    #[tokio::test]
    async fn corrections_route_refusals_store_nothing() {
        let harness = make_harness().await;
        let (alpha, beta) = seed_two_wings(&harness).await;
        let other = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "auth other alpha").await;

        // Parameter errors are 400.
        for body in [
            json!({"action": "rewrite", "reason": "r", "targets": [alpha]}),
            json!({"reason": "r", "targets": [alpha]}),
            json!({"kind": "retracted", "reason": "r", "targets": [alpha], "content": "x"}),
            json!({"kind": "corrected", "reason": "r", "targets": [alpha]}),
            json!({"kind": "retracted", "reason": "r", "targets": []}),
            json!({"kind": "retracted", "reason": "r", "targets": [alpha], "operation_id": "derived:x"}),
            json!({"kind": "retracted", "reason": "r", "targets": [alpha], "record_id": "corr_nothex"}),
            json!({"action": "withdraw", "reason": "r", "correction_id": "c", "targets": [alpha]}),
            json!({"kind": "retracted", "reason": "   ", "targets": [alpha]}),
        ] {
            let (status, answer) = post_correction(&harness, ALICE_TOKEN, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {answer}");
        }

        let refused = |answer: &Value, reason: &str| {
            assert_eq!(answer["success"], false, "{answer}");
            assert_eq!(answer["reason"], reason, "{answer}");
        };
        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": ["drawer_nowhere"]}),
        )
        .await;
        refused(&answer, "targets_missing");
        assert_eq!(answer["target_ids"], json!(["drawer_nowhere"]));

        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [alpha, beta]}),
        )
        .await;
        refused(&answer, "target_in_another_wing");

        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [alpha], "expected_heads": {alpha.clone(): "corr_00000000000000000000000000000000"}}),
        )
        .await;
        refused(&answer, "head_mismatch");

        // An exact copy of an existing drawer as the replacement.
        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "corrected", "reason": "r", "targets": [other], "content": "beta wing content about javascript tooling ecosystems"}),
        )
        .await;
        refused(&answer, "duplicate");

        // A mined drawer is not correctable.
        seed_rust_bucket_drawers(&harness, "wing_alpha", 1).await;
        let mined = harness
            .state
            .storage
            .drawer_store()
            .list_drawers(&DrawerFilter::default())
            .await
            .unwrap()
            .into_iter()
            .find(|drawer| drawer.ingest_mode != "federation_write")
            .unwrap();
        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [mined.id.as_str()]}),
        )
        .await;
        refused(&answer, "target_not_correctable");

        // Operation reuse, a taken record ID, and withdrawal refusals.
        let (_, filed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "first", "targets": [alpha], "operation_id": "op-1",
                   "record_id": "corr_0123456789abcdef0123456789abcdef"}),
        )
        .await;
        assert_eq!(filed["success"], true, "{filed}");
        assert_eq!(filed["correction_id"], "corr_0123456789abcdef0123456789abcdef");
        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "second", "targets": [alpha], "operation_id": "op-1"}),
        )
        .await;
        refused(&answer, "operation_reused");
        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "other", "targets": [other], "operation_id": "op-2",
                   "record_id": "corr_0123456789abcdef0123456789abcdef"}),
        )
        .await;
        refused(&answer, "correction_id_taken");
        let (_, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"action": "withdraw", "reason": "r", "correction_id": "corr_ffffffffffffffffffffffffffffffff"}),
        )
        .await;
        refused(&answer, "correction_not_found");
        let withdraw = |operation_id: &str| {
            json!({"action": "withdraw", "reason": "r", "correction_id": filed["correction_id"], "operation_id": operation_id})
        };
        let (_, answer) = post_correction(&harness, ALICE_TOKEN, withdraw("w-1")).await;
        assert_eq!(answer["success"], true, "{answer}");
        let (_, answer) = post_correction(&harness, ALICE_TOKEN, withdraw("w-2")).await;
        refused(&answer, "already_withdrawn");

        // A supplied replacement ID that is one of the targets is invalid input.
        let (status, answer) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "corrected", "reason": "r", "targets": [other], "content": "a cycle of its own",
                   "replacement_drawer_id": other}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

        // Nothing was stored for any refusal: `other` has no corrections.
        let (_, other_read) = get_drawer_as(&harness, ALICE_TOKEN, &other).await;
        assert!(other_read.get("corrections").is_none(), "{other_read}");
    }

    #[tokio::test]
    async fn corrections_route_scoped_token_never_reaches_another_wing() {
        let harness = make_harness().await;
        let (alpha, beta) = seed_two_wings(&harness).await;

        // A beta target is reported as missing, exactly like a drawer that does not exist,
        // both alone and next to a writable target.
        let (status, answer) = post_correction(
            &harness,
            SCOPED_ALPHA_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [beta]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["reason"], "targets_missing", "{answer}");
        assert_eq!(answer["target_ids"], json!([beta]));
        // Only the caller's own input comes back: no wing, room or stored member of beta.
        assert!(answer.get("wing").is_none() && answer.get("targets").is_none(), "{answer}");
        let (_, answer) = post_correction(
            &harness,
            SCOPED_ALPHA_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [alpha, beta]}),
        )
        .await;
        assert_eq!(answer["reason"], "targets_missing", "{answer}");
        assert_eq!(answer["target_ids"], json!([beta]));

        // An explicit wing the token cannot write is 403; a read-only token is 403.
        let (status, _) = post_correction(
            &harness,
            SCOPED_ALPHA_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [beta], "wing": "wing_beta"}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = post_correction(
            &harness,
            READONLY_ALPHA_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [alpha]}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Nothing was stored for beta.
        let (_, beta_read) = get_drawer_as(&harness, ALICE_TOKEN, &beta).await;
        assert!(beta_read.get("corrections").is_none(), "{beta_read}");

        // A beta correction cannot be withdrawn, nor told apart from one that does not exist.
        let (_, filed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [beta]}),
        )
        .await;
        assert_eq!(filed["success"], true, "{filed}");
        let (_, answer) = post_correction(
            &harness,
            SCOPED_ALPHA_TOKEN,
            json!({"action": "withdraw", "reason": "r", "correction_id": filed["correction_id"]}),
        )
        .await;
        assert_eq!(answer["reason"], "correction_not_found", "{answer}");

        // The scoped token can correct its own wing; the actor is the token name.
        let (_, own) = post_correction(
            &harness,
            SCOPED_ALPHA_TOKEN,
            json!({"kind": "corrected", "reason": "r", "targets": [alpha], "content": "alpha replacement text"}),
        )
        .await;
        assert_eq!(own["success"], true, "{own}");
        assert_eq!(own["by"]["credential"]["name"], "scoped_alpha");
        assert!(own["by"]["agent"].is_null(), "{own}");
    }

    #[tokio::test]
    async fn search_applies_corrections_server_side() {
        let harness = make_harness().await;
        // Three rust-bucket drawers: two corrected by one correction (collapse), one retracted.
        let first = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust note first").await;
        let second = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust note second").await;
        let third = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust note third").await;

        // Before any correction the hits pass through with no correction members.
        let before = search_as(&harness, ALICE_TOKEN, json!({"query": "rust", "limit": 3})).await;
        assert!(before.get("retracted").is_none(), "{before}");
        for result in before["results"].as_array().unwrap() {
            for member in ["replaces", "similarity_source", "correction", "replacement_missing"] {
                assert!(result.get(member).is_none(), "{member} leaked: {result}");
            }
        }

        let (_, merged) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "superseded", "reason": "merged", "targets": [first, second], "content": "auth merged note"}),
        )
        .await;
        assert_eq!(merged["success"], true, "{merged}");
        let replacement = merged["replacement_drawer_id"].as_str().unwrap().to_owned();
        let (_, retraction) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "wrong", "targets": [third]}),
        )
        .await;
        assert_eq!(retraction["success"], true, "{retraction}");

        // The palace holds only these four drawers, so the page is short: one result standing
        // for both corrected hits, and the retraction listed beside it.
        let page = search_as(&harness, ALICE_TOKEN, json!({"query": "rust", "limit": 3})).await;
        let results = page["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{page}");
        assert_eq!(results[0]["drawer_id"], replacement.as_str());
        assert_eq!(results[0]["similarity_source"], "replaced");
        let replaced = results[0]["replaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["drawer_id"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(replaced, [first.clone(), second.clone()].into_iter().collect());
        assert_eq!(results[0]["replaces"][0]["correction_id"], merged["correction_id"]);
        let retracted = page["retracted"].as_array().unwrap();
        assert_eq!(retracted.len(), 1, "{page}");
        assert_eq!(retracted[0]["drawer_id"], third.as_str());
        assert_eq!(retracted[0]["correction_id"], retraction["correction_id"]);

        // The wire DTO the client deserializes carries the same members.
        let parsed: DrawerSearchResponse = serde_json::from_value(page.clone()).unwrap();
        assert_eq!(parsed.results[0].replaces.len(), 2);
        assert_eq!(parsed.retracted.len(), 1);
    }

    #[tokio::test]
    async fn search_shows_a_changed_target_as_itself() {
        let harness = make_harness().await;
        let target = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust body before").await;
        let (_, filed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "corrected", "reason": "r", "targets": [target], "content": "auth replacement body"}),
        )
        .await;
        assert_eq!(filed["success"], true, "{filed}");
        // Re-file the target under its own ID with a different body.
        let resp = harness
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/v1/drawers/{target}"))
                    .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_alpha", "room": "facts", "content": "rust body after",
                       "drawer_id": target, "allow_near_duplicate": true}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let page = search_as(&harness, ALICE_TOKEN, json!({"query": "rust", "limit": 2})).await;
        let hit = page["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|result| result["drawer_id"] == target.as_str())
            .unwrap_or_else(|| panic!("changed target must be shown as itself: {page}"));
        assert!(hit.get("replaces").is_none(), "{hit}");
        assert_eq!(hit["correction"]["target_changed"], true, "{hit}");
        assert_eq!(hit["correction"]["correction_id"], filed["correction_id"]);
    }

    #[tokio::test]
    async fn search_swap_never_shows_a_scoped_token_another_wings_drawer() {
        let harness = make_harness().await;
        let alpha = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust alpha note").await;
        let beta = add_for_correction(&harness, ALICE_TOKEN, "wing_beta", "facts", "rust beta note").await;
        let beta_gone = add_for_correction(&harness, ALICE_TOKEN, "wing_beta", "facts", "rust beta wrong").await;
        let (_, beta_fix) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "corrected", "reason": "r", "targets": [beta], "content": "auth beta replacement"}),
        )
        .await;
        assert_eq!(beta_fix["success"], true, "{beta_fix}");
        let (_, beta_retraction) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "r", "targets": [beta_gone]}),
        )
        .await;
        assert_eq!(beta_retraction["success"], true, "{beta_retraction}");

        // Sanity: the unrestricted token sees the beta swap.
        let page = search_as(&harness, ALICE_TOKEN, json!({"query": "rust", "limit": 5})).await;
        assert!(page.to_string().contains(beta.as_str()), "{page}");

        let page = search_as(&harness, SCOPED_ALPHA_TOKEN, json!({"query": "rust", "limit": 5})).await;
        let text = page.to_string();
        assert!(!text.contains("wing_beta"), "{page}");
        assert!(!text.contains(beta.as_str()), "{page}");
        assert!(!text.contains(beta_gone.as_str()), "{page}");
        assert!(!text.contains(beta_fix["replacement_drawer_id"].as_str().unwrap()), "{page}");
        assert!(text.contains(alpha.as_str()), "{page}");
    }

    #[tokio::test]
    async fn duplicate_matches_carry_the_correction_member() {
        let harness = make_harness().await;
        let target = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "facts", "rust fact to retract").await;
        let (_, filed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "retracted", "reason": "wrong", "targets": [target]}),
        )
        .await;
        assert_eq!(filed["success"], true, "{filed}");

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers",
                ALICE_TOKEN,
                json!({"wing": "wing_alpha", "room": "facts", "content": "rust fact to retract"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_json(resp).await;
        let entry = body["matches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == target.as_str())
            .unwrap_or_else(|| panic!("{body}"));
        assert_eq!(entry["correction"]["kind"], "retracted", "{body}");
        assert_eq!(entry["correction"]["correction_id"], filed["correction_id"]);

        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(
                Method::POST,
                "/v1/drawers/check_duplicate",
                ALICE_TOKEN,
                json!({"content": "rust fact to retract"}),
            ))
            .await
            .unwrap();
        let body = body_json(resp).await;
        let entry = body["matches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == target.as_str())
            .unwrap_or_else(|| panic!("{body}"));
        assert_eq!(entry["correction"]["kind"], "retracted", "{body}");
    }

    /// Move a drawer with the storage move, bypassing the route's authorization.
    async fn move_to(harness: &Harness, drawer_id: &str, wing: &str) {
        let outcome = harness
            .state
            .storage
            .move_drawer(&agentpalace_storage::DrawerMove {
                drawer_id: DrawerId::new(drawer_id).unwrap(),
                wing: WingId::new(wing).unwrap(),
                room: None,
                moved_by: "test".to_owned(),
                by: None,
                expected_wing: None,
                expected_room: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(outcome, agentpalace_storage::MoveDrawerOutcome::Moved { .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_moved_targets_old_wing_correction_history_is_hidden_from_a_token_scoped_elsewhere() {
        let harness = make_harness().await;
        let moved = add_for_correction(&harness, ALICE_TOKEN, "wing_beta", "facts", "auth beta fact one").await;
        let stays = add_for_correction(&harness, ALICE_TOKEN, "wing_beta", "facts", "auth beta fact two").await;
        let (_, filed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "corrected", "reason": "beta-only reason", "targets": [moved, stays],
                   "content": "the beta account that replaces both"}),
        )
        .await;
        assert_eq!(filed["success"], true, "{filed}");
        let correction_id = filed["correction_id"].as_str().unwrap().to_owned();
        let replacement = filed["replacement_drawer_id"].as_str().unwrap().to_owned();
        let (_, withdrawn) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"action": "withdraw", "correction_id": correction_id, "reason": "undo"}),
        )
        .await;
        assert_eq!(withdrawn["success"], true, "{withdrawn}");
        move_to(&harness, &moved, "wing_alpha").await;

        // A token that may read only wing_alpha sees the plain drawer.
        let (status, body) = get_drawer_as(&harness, READONLY_ALPHA_TOKEN, &moved).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["wing"], "wing_alpha", "{body}");
        for member in ["corrections", "introduced_by", "chain", "head_correction_id", "target_changed"] {
            assert!(body.get(member).is_none(), "`{member}` leaked: {body}");
        }
        let text = body.to_string();
        for hidden in [correction_id.as_str(), stays.as_str(), replacement.as_str(), "beta-only reason"] {
            assert!(!text.contains(hidden), "`{hidden}` leaked: {text}");
        }

        // An unscoped token still gets the history.
        let (_, body) = get_drawer_as(&harness, ALICE_TOKEN, &moved).await;
        assert_eq!(body["corrections"][0]["correction_id"], correction_id.as_str(), "{body}");
        assert!(!body["corrections"][0]["withdrawn"].is_null(), "{body}");
    }

    #[tokio::test]
    async fn a_moved_former_replacements_introduced_by_is_hidden_from_a_token_scoped_elsewhere() {
        let harness = make_harness().await;
        let target = add_for_correction(&harness, ALICE_TOKEN, "wing_beta", "facts", "session beta fact").await;
        let (_, filed) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"kind": "superseded", "reason": "beta-only reason", "targets": [target],
                   "content": "the newer beta account"}),
        )
        .await;
        assert_eq!(filed["success"], true, "{filed}");
        let correction_id = filed["correction_id"].as_str().unwrap().to_owned();
        let replacement = filed["replacement_drawer_id"].as_str().unwrap().to_owned();
        let (_, withdrawn) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"action": "withdraw", "correction_id": correction_id, "reason": "undo"}),
        )
        .await;
        assert_eq!(withdrawn["success"], true, "{withdrawn}");
        move_to(&harness, &replacement, "wing_alpha").await;

        let (status, body) = get_drawer_as(&harness, READONLY_ALPHA_TOKEN, &replacement).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for member in ["corrections", "introduced_by", "chain", "head_correction_id", "target_changed"] {
            assert!(body.get(member).is_none(), "`{member}` leaked: {body}");
        }
        let text = body.to_string();
        for hidden in [correction_id.as_str(), target.as_str(), "beta-only reason"] {
            assert!(!text.contains(hidden), "`{hidden}` leaked: {text}");
        }

        let (_, body) = get_drawer_as(&harness, ALICE_TOKEN, &replacement).await;
        assert_eq!(body["introduced_by"]["correction_id"], correction_id.as_str(), "{body}");
    }

    /// File a drawer straight into storage, as this palace's own local path can (a diary
    /// entry in a project wing included).
    async fn seed_direct(harness: &Harness, wing: &str, room: &str, ingest_mode: &str, content: &str) -> DrawerRecord {
        let id = DrawerId::new(format!("drawer_{wing}_{room}_{}", &hash_text(content)[..16])).unwrap();
        let drawer = build_drawer_record(
            &harness.state,
            id.clone(),
            WingId::new(wing).unwrap(),
            RoomId::new(room).unwrap(),
            String::new(),
            "local".to_owned(),
            ingest_mode.to_owned(),
            content.to_owned(),
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
        harness
            .state
            .storage
            .commit_ingest(IngestCommitRequest {
                ingest_kind: "mcp_write".to_owned(),
                source_key: format!("mcp:{}", id.as_str()),
                source_file: String::new(),
                content_hash: drawer.content_hash.clone(),
                drawers: vec![drawer.clone()],
                duplicate_strategy: DuplicateStrategy::Error,
            })
            .await
            .unwrap();
        drawer
    }

    /// File a correction through storage with the local actor, as the local MCP tool does.
    async fn correct_locally(
        harness: &Harness,
        kind: CorrectionKind,
        wing: &str,
        targets: &[&DrawerRecord],
        replacement: Option<DrawerRecord>,
        operation_id: &str,
    ) -> agentpalace_storage::CorrectionRecord {
        let request = NewCorrection {
            kind,
            wing: WingId::new(wing).unwrap(),
            targets: targets.iter().map(|drawer| drawer.id.clone()).collect(),
            expected_heads: BTreeMap::new(),
            replacement: replacement.as_ref().map(|drawer| ProposedReplacement {
                drawer_id: drawer.id.clone(),
                room: drawer.room.clone(),
                content_hash: drawer.content_hash.clone(),
            }),
            reason: "filed locally".to_owned(),
            valid_to: None,
            actor: CorrectionActor { owner: OwnerIdentity::Local, agent: None, credential: None },
            operation_id: operation_id.to_owned(),
            correction_id: None,
        };
        let record = match harness.state.storage.begin_correction(&request).await.unwrap() {
            BeginCorrection::Fresh(record) => record,
            other => panic!("{other:?}"),
        };
        let commit = replacement.map(|drawer| IngestCommitRequest {
            ingest_kind: "mcp_write".to_owned(),
            source_key: format!("mcp:{}", drawer.id.as_str()),
            source_file: String::new(),
            content_hash: drawer.content_hash.clone(),
            drawers: vec![drawer],
            duplicate_strategy: DuplicateStrategy::Error,
        });
        match harness.state.storage.complete_correction(&record.correction_id, commit).await.unwrap() {
            CompleteCorrection::Committed(record) => record,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_correction_naming_a_diary_entry_never_exposes_it_over_http() {
        let harness = make_harness().await;
        let ordinary = seed_direct(&harness, "wing_alpha", "facts", "mcp", "auth migration parity ordinary fact").await;
        let diary = seed_direct(&harness, "wing_alpha", "diary", "diary", "a private diary entry about the week").await;
        // A correction of a diary entry and an ordinary drawer, the diary entry first, so its
        // replacement is filed in the diary room; then that replacement is retracted, so a
        // search hit on the ordinary drawer is a retraction reached through the diary
        // replacement.
        let replacement = DrawerRecord {
            id: DrawerId::new("drawer_wing_alpha_diary_replacement_0001").unwrap(),
            ..seed_direct(&harness, "wing_alpha", "scratch", "mcp", "unused seed for a replacement body").await
        };
        let replacement = DrawerRecord {
            room: RoomId::new("diary").unwrap(),
            content: "the corrected private account".to_owned(),
            content_hash: hash_text("the corrected private account"),
            ..replacement
        };
        let first =
            correct_locally(&harness, CorrectionKind::Corrected, "wing_alpha", &[&diary, &ordinary], Some(replacement.clone()), "op-diary-1")
                .await;
        let stored_replacement = harness.state.storage.drawer_store().get_drawer(&replacement.id).await.unwrap().unwrap();
        correct_locally(&harness, CorrectionKind::Retracted, "wing_alpha", &[&stored_replacement], None, "op-diary-2").await;
        let hidden = [
            diary.id.as_str().to_owned(),
            diary.content_hash.clone(),
            replacement.id.as_str().to_owned(),
            first.correction_id.clone(),
        ];

        // The read of the ordinary drawer: the record naming the diary entry is hidden whole.
        let (status, body) = get_drawer_as(&harness, ALICE_TOKEN, ordinary.id.as_str()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for member in ["corrections", "introduced_by", "chain", "head_correction_id"] {
            assert!(body.get(member).is_none(), "`{member}` leaked: {body}");
        }
        let text = body.to_string();
        for value in &hidden {
            assert!(!text.contains(value.as_str()), "`{value}` leaked: {text}");
        }

        // A search that hits the ordinary drawer: it is listed as retracted, without the
        // diary replacement it reached the retraction through.
        let page = search_as(
            &harness,
            ALICE_TOKEN,
            json!({"query": "auth migration parity ordinary fact", "wing": "wing_alpha", "limit": 5}),
        )
        .await;
        let retracted = page["retracted"].as_array().unwrap_or_else(|| panic!("{page}"));
        let entry = retracted
            .iter()
            .find(|entry| entry["drawer_id"] == ordinary.id.as_str())
            .unwrap_or_else(|| panic!("{page}"));
        assert!(entry.get("chain_end_id").is_none(), "{page}");
        let text = page.to_string();
        for value in [&hidden[0], &hidden[1], &hidden[2]] {
            assert!(!text.contains(value.as_str()), "`{value}` leaked: {text}");
        }
    }

    #[tokio::test]
    async fn a_drawer_named_like_a_static_drawers_route_stays_reachable() {
        let harness = make_harness().await;
        for name in ["corrections", "search", "check_duplicate", "moves"] {
            let resp = harness
                .router
                .clone()
                .oneshot(authed_json_request(
                    Method::POST,
                    "/v1/drawers",
                    ALICE_TOKEN,
                    json!({"wing": "wing_alpha", "room": "facts", "drawer_id": name,
                           "content": format!("rust drawer whose id is {name}"), "allow_near_duplicate": true}),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "adding `{name}`");
            let (status, body) = get_drawer_as(&harness, ALICE_TOKEN, name).await;
            assert_eq!(status, StatusCode::OK, "{name}: {body}");
            assert_eq!(body["id"], name, "{body}");
            // The read is authorized like any other: a token without that wing gets a 404.
            let (status, _) = get_drawer_as(&harness, LOCKED_TOKEN, name).await;
            assert_ne!(status, StatusCode::OK, "{name}");
            let delete = Request::builder()
                .method(Method::DELETE)
                .uri(format!("/v1/drawers/{name}"))
                .header(header::AUTHORIZATION, format!("Bearer {ALICE_TOKEN}"))
                .body(Body::empty())
                .unwrap();
            let resp = harness.router.clone().oneshot(delete).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "deleting `{name}`");
            let (status, _) = get_drawer_as(&harness, ALICE_TOKEN, name).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{name}");
        }
    }

    // ─── Drawer moves (issue #88) ────────────────────────────────────────────

    /// POST `body` to `/v1/drawers/moves` with `token`; returns status and JSON body (`null`
    /// when the body is not JSON, as for a request the JSON extractor rejects).
    async fn post_move(harness: &Harness, token: &str, body: Value) -> (StatusCode, Value) {
        let resp = harness
            .router
            .clone()
            .oneshot(authed_json_request(Method::POST, "/v1/drawers/moves", token, body))
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Every `drawer_moved` event in the change log, oldest first.
    fn moved_events(harness: &Harness) -> Vec<ChangeEvent> {
        let mut events = harness
            .state
            .storage
            .operational_store()
            .get_recent_changes(200)
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == "drawer_moved")
            .collect::<Vec<_>>();
        events.sort_by_key(|event| event.occurred_at);
        events
    }

    /// The stored wing and room of `id`.
    async fn place_of(harness: &Harness, id: &str) -> (String, String) {
        let drawer = harness
            .state
            .storage
            .drawer_store()
            .get_drawer(&DrawerId::new(id).unwrap())
            .await
            .unwrap()
            .unwrap();
        (drawer.wing.as_str().to_owned(), drawer.room.as_str().to_owned())
    }

    /// Every stored row, in every view, by ID: compared before and after to show nothing was
    /// written.
    async fn all_rows(harness: &Harness) -> Vec<DrawerRecord> {
        let mut rows = harness
            .state
            .storage
            .drawer_store()
            .list_drawers(&DrawerFilter { include_all_views: true, ..DrawerFilter::default() })
            .await
            .unwrap();
        rows.sort_by(|left, right| left.id.cmp(&right.id));
        rows
    }

    fn place(wing: &str, room: &str) -> (String, String) {
        (wing.to_owned(), room.to_owned())
    }

    #[tokio::test]
    async fn info_advertises_drawer_moves_v1() {
        let harness = make_harness().await;
        let resp = harness.router.clone().oneshot(authed_get("/v1/info", ALICE_TOKEN)).await.unwrap();
        let body = body_json(resp).await;
        let capabilities = body["capabilities"].as_array().unwrap();
        assert!(capabilities.iter().any(|c| c == "drawer_moves_v1"), "{body}");
    }

    #[tokio::test]
    async fn moves_route_moves_between_wings_and_rooms_replays_and_records_two_events() {
        let harness = make_harness().await;
        let id = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "notes", "rust note to be moved").await;

        let request = json!({"drawer_id": id, "wing": "wing_beta", "room": "archive", "moved_by": "tidier"});
        let (status, moved) = post_move(&harness, ALICE_TOKEN, request.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            moved,
            json!({"success": true, "moved": true, "drawer_id": id, "wing": "wing_beta", "room": "archive",
                   "from_wing": "wing_alpha", "from_room": "notes"})
        );
        assert_eq!(place_of(&harness, &id).await, place("wing_beta", "archive"));
        let (_, read) = get_drawer_as(&harness, ALICE_TOKEN, &id).await;
        assert_eq!(read["id"], id.as_str(), "the drawer keeps its ID: {read}");
        assert_eq!(read["wing"], "wing_beta", "{read}");

        // The two change events: one per side, the asserted agent as actor, and `by` naming the
        // authenticated credential and the asserted agent.
        let events = moved_events(&harness);
        assert_eq!(events.len(), 2, "{events:?}");
        let details = events
            .iter()
            .map(|event| serde_json::from_str::<Value>(event.details_json.as_deref().unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            (details[0]["direction"].as_str(), details[0]["wing"].as_str(), details[0]["room"].as_str()),
            (Some("out"), Some("wing_alpha"), Some("notes"))
        );
        assert_eq!(
            (details[1]["direction"].as_str(), details[1]["wing"].as_str(), details[1]["room"].as_str()),
            (Some("in"), Some("wing_beta"), Some("archive"))
        );
        for (event, details) in events.iter().zip(&details) {
            assert_eq!(event.entity_id, id);
            assert_eq!(event.actor.as_deref(), Some("tidier"));
            assert_eq!(details["by"]["credential"]["name"], "alice", "{details}");
            assert_eq!(details["by"]["agent"]["name"], "tidier", "{details}");
            assert!(!details.to_string().contains(if details["direction"] == "out" { "wing_beta" } else { "wing_alpha" }));
        }

        // A replay after a lost response: already there, `moved: false`, nothing written.
        let before = all_rows(&harness).await;
        let (status, replay) = post_move(&harness, ALICE_TOKEN, request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            replay,
            json!({"success": true, "moved": false, "drawer_id": id, "wing": "wing_beta", "room": "archive",
                   "from_wing": "wing_beta", "from_room": "archive"})
        );
        assert_eq!(all_rows(&harness).await, before, "nothing was written");
        assert_eq!(moved_events(&harness).len(), 2);

        // A room-only move; with no `moved_by` the token is the actor.
        let (_, room_only) = post_move(&harness, ALICE_TOKEN, json!({"drawer_id": id, "wing": "wing_beta", "room": "shelf"})).await;
        assert_eq!(room_only["moved"], true, "{room_only}");
        assert_eq!((room_only["from_room"].as_str(), room_only["room"].as_str()), (Some("archive"), Some("shelf")));
        assert_eq!(place_of(&harness, &id).await, place("wing_beta", "shelf"));
        let events = moved_events(&harness);
        assert_eq!(events.len(), 4);
        assert_eq!(events[3].actor.as_deref(), Some("alice"));
    }

    /// A keyed move replays its committed answer: a retry after another client moved the drawer
    /// elsewhere does not move it back. The same operation ID with another request is a 409. A
    /// refused attempt completes no receipt, so its retry is evaluated again.
    #[tokio::test]
    async fn moves_route_replays_a_committed_operation_and_never_moves_the_drawer_back() {
        let harness = make_harness().await;
        let id = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "notes", "rust note moved once").await;
        let request = json!({"drawer_id": id, "wing": "wing_beta", "room": "archive", "operation_id": "op-move-1"});
        let (status, first) = post_move(&harness, ALICE_TOKEN, request.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["moved"], true, "{first}");

        // The answer was lost; meanwhile another client moved the drawer on.
        let (_, other) = post_move(&harness, ALICE_TOKEN, json!({"drawer_id": id, "wing": "wing_beta", "room": "shelf"})).await;
        assert_eq!(other["moved"], true, "{other}");
        let before = all_rows(&harness).await;
        let (status, retried) = post_move(&harness, ALICE_TOKEN, request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(retried, first, "the original answer is replayed");
        assert_eq!(place_of(&harness, &id).await, place("wing_beta", "shelf"), "not moved back");
        assert_eq!(all_rows(&harness).await, before, "nothing was written");
        assert_eq!(moved_events(&harness).len(), 4);

        // The same operation ID with a different request.
        let (status, conflict) = post_move(
            &harness,
            ALICE_TOKEN,
            json!({"drawer_id": id, "wing": "wing_beta", "room": "attic", "operation_id": "op-move-1"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(place_of(&harness, &id).await, place("wing_beta", "shelf"));

        // A refusal is not recorded: once the correction holding the drawer is withdrawn, the
        // same keyed request moves it.
        let held = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "notes", "javascript fact held").await;
        let (_, filed) =
            post_correction(&harness, ALICE_TOKEN, json!({"kind": "retracted", "reason": "r", "targets": [held]})).await;
        assert_eq!(filed["success"], true, "{filed}");
        let keyed = json!({"drawer_id": held, "wing": "wing_beta", "operation_id": "op-move-2"});
        let (_, refused) = post_move(&harness, ALICE_TOKEN, keyed.clone()).await;
        assert_eq!(refused["reason"], "drawer_in_correction", "{refused}");
        let (_, withdrawn) = post_correction(
            &harness,
            ALICE_TOKEN,
            json!({"action": "withdraw", "reason": "r", "correction_id": filed["correction_id"]}),
        )
        .await;
        assert_eq!(withdrawn["success"], true, "{withdrawn}");
        let (_, moved) = post_move(&harness, ALICE_TOKEN, keyed).await;
        assert_eq!(moved["moved"], true, "{moved}");
        assert_eq!(place_of(&harness, &held).await, place("wing_beta", "notes"));
    }

    #[tokio::test]
    async fn moves_route_refusals_store_nothing() {
        let harness = make_harness().await;
        let id = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "notes", "rust note that stays").await;
        let mined = seed_direct(&harness, "wing_alpha", "notes", "projects", "auth migration parity mined chunk").await;
        let held = add_for_correction(&harness, ALICE_TOKEN, "wing_alpha", "notes", "javascript fact to correct").await;
        let (_, filed) =
            post_correction(&harness, ALICE_TOKEN, json!({"kind": "retracted", "reason": "r", "targets": [held]})).await;
        assert_eq!(filed["success"], true, "{filed}");
        let before = all_rows(&harness).await;

        let (status, missing) = post_move(&harness, ALICE_TOKEN, json!({"drawer_id": "drawer_none", "wing": "wing_beta"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(missing["success"], false, "{missing}");
        assert_eq!(missing["reason"], "not_found", "{missing}");

        let (status, mined_refusal) =
            post_move(&harness, ALICE_TOKEN, json!({"drawer_id": mined.id.as_str(), "wing": "wing_beta"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(mined_refusal["reason"], "target_not_movable", "{mined_refusal}");
        assert_eq!(mined_refusal["kind"], "source_backed", "{mined_refusal}");

        let (status, held_refusal) = post_move(&harness, ALICE_TOKEN, json!({"drawer_id": held, "wing": "wing_beta"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(held_refusal["reason"], "drawer_in_correction", "{held_refusal}");
        assert_eq!(held_refusal["correction_id"], filed["correction_id"], "{held_refusal}");

        // Invalid input is 400; a diary destination is refused as on `POST /v1/drawers`.
        for body in [
            json!({"drawer_id": "", "wing": "wing_beta"}),
            json!({"drawer_id": id, "wing": ""}),
            json!({"drawer_id": id, "wing": "wing_beta", "room": ""}),
            json!({"wing": "wing_beta"}),
        ] {
            let (status, answer) = post_move(&harness, ALICE_TOKEN, body.clone()).await;
            assert!(status.is_client_error() && status != StatusCode::FORBIDDEN, "{body}: {status} {answer}");
        }
        for body in [
            json!({"drawer_id": id, "wing": "wing_agents"}),
            json!({"drawer_id": id, "wing": "wing_beta", "room": "diary"}),
        ] {
            let (status, answer) = post_move(&harness, ALICE_TOKEN, body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
        }

        assert_eq!(all_rows(&harness).await, before, "nothing was written");
        assert!(moved_events(&harness).is_empty());
        for drawer in [id.as_str(), mined.id.as_str(), held.as_str()] {
            assert_eq!(place_of(&harness, drawer).await, place("wing_alpha", "notes"), "{drawer}");
        }
    }

    #[tokio::test]
    async fn moves_route_scoped_token_never_reaches_another_wing() {
        let harness = make_harness().await;
        let (alpha, beta) = seed_two_wings(&harness).await;

        // Scoped to the destination only: a drawer in another wing is `not_found`, exactly like
        // a drawer this palace does not hold, and nothing of that wing comes back.
        let (status, hidden) =
            post_move(&harness, SCOPED_ALPHA_TOKEN, json!({"drawer_id": beta, "wing": "wing_alpha"})).await;
        assert_eq!(status, StatusCode::OK);
        let (_, absent) =
            post_move(&harness, SCOPED_ALPHA_TOKEN, json!({"drawer_id": "drawer_none", "wing": "wing_alpha"})).await;
        assert_eq!(hidden["reason"], "not_found", "{hidden}");
        let mut expected = absent.clone();
        expected["drawer_id"] = json!(beta);
        assert_eq!(hidden, expected, "a hidden drawer reads exactly like an absent one");
        // The drawer ID is the caller's own input; nothing else may name the hidden wing.
        let mut rest = hidden.clone();
        rest.as_object_mut().unwrap().remove("drawer_id");
        let text = rest.to_string();
        for leak in ["wing_beta", "beta-room", "javascript"] {
            assert!(!text.contains(leak), "{leak} leaked: {text}");
        }
        assert_eq!(place_of(&harness, &beta).await, place("wing_beta", "beta-room"));

        // Scoped to the source only: the destination is refused like an add to that wing.
        let (status, _) =
            post_move(&harness, SCOPED_ALPHA_TOKEN, json!({"drawer_id": alpha, "wing": "wing_beta"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // A read-only token cannot move at all.
        let (status, _) =
            post_move(&harness, READONLY_ALPHA_TOKEN, json!({"drawer_id": alpha, "wing": "wing_alpha", "room": "other"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(place_of(&harness, &alpha).await, place("wing_alpha", "alpha-room"));

        // A diary entry, even in a wing the token may write, is `not_found`.
        let diary = seed_direct(&harness, "wing_alpha", "diary", "diary", "a private diary entry about the week").await;
        let (status, refused) =
            post_move(&harness, ALICE_TOKEN, json!({"drawer_id": diary.id.as_str(), "wing": "wing_alpha", "room": "notes"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refused["reason"], "not_found", "{refused}");
        assert!(!refused.to_string().contains("diary entry"), "{refused}");
        assert_eq!(place_of(&harness, diary.id.as_str()).await, place("wing_alpha", "diary"));

        // Within its own wing the scoped token moves, and is the recorded credential.
        let (_, own) =
            post_move(&harness, SCOPED_ALPHA_TOKEN, json!({"drawer_id": alpha, "wing": "wing_alpha", "room": "other"})).await;
        assert_eq!(own["moved"], true, "{own}");
        let events = moved_events(&harness);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].actor.as_deref(), Some("scoped_alpha"));
        assert!(moved_events(&harness).iter().all(|event| event.entity_id == alpha));
    }

    /// A correction filed through this palace's own local path may name a diary entry. A move
    /// refused because the drawer is held by such a correction does not name the correction,
    /// which `GET /v1/drawers/{id}` hides too.
    #[tokio::test]
    async fn a_move_refusal_never_names_a_correction_that_names_a_diary_entry() {
        let harness = make_harness().await;
        let ordinary = seed_direct(&harness, "wing_alpha", "facts", "mcp", "auth migration parity ordinary fact").await;
        let diary = seed_direct(&harness, "wing_alpha", "diary", "diary", "a private diary entry about the week").await;
        let record =
            correct_locally(&harness, CorrectionKind::Retracted, "wing_alpha", &[&ordinary, &diary], None, "op-move-diary")
                .await;

        let (status, refused) =
            post_move(&harness, ALICE_TOKEN, json!({"drawer_id": ordinary.id.as_str(), "wing": "wing_beta"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refused["reason"], "drawer_in_correction", "{refused}");
        let text = refused.to_string();
        for hidden in [record.correction_id.as_str(), diary.id.as_str()] {
            assert!(!text.contains(hidden), "{hidden} leaked: {text}");
        }
        assert_eq!(place_of(&harness, ordinary.id.as_str()).await, place("wing_alpha", "facts"));
    }
}
