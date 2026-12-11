use std::collections::BTreeMap;
use std::sync::Arc;

use agentpalace_core::DrawerId;
use agentpalace_federation::{
    AddDrawerRequest, DrawerCorrectionRequest, DrawerMoveRequest, KgAddFactRequest,
    KgInvalidateRequest,
};
use agentpalace_remote::{RemoteApi, RemoteError};
use agentpalace_storage::{
    DrawerStore, LanceDrawerStore, OutboxOperation, OutboxStore, RevisionedWrite,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{Duration, OffsetDateTime};

use crate::metrics::PhaseMeter;

const WORKER_ID: &str = "mcp-replication-worker";
const LEASE_TTL: Duration = Duration::seconds(30);
const IDLE_POLL: std::time::Duration = std::time::Duration::from_millis(250);
const MAX_BACKOFF_SECONDS: i64 = 300;
pub(crate) const OUTBOX_ACTOR: &str = "mcp-federation";
pub(crate) const OUTBOX_MAX_ATTEMPTS: i64 = 10;

/// Durable payload stored in the replication outbox. Every mutation carries its stable
/// operation id at delivery time; the id is deliberately not duplicated inside this value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ReplicationMutation {
    IngestFile {
        request: agentpalace_federation::IngestBatchRequest,
    },
    DrawerAdd {
        request: AddDrawerRequest,
    },
    DrawerDelete {
        drawer_id: String,
    },
    KgAdd {
        request: KgAddFactRequest,
        /// Local source provenance used for idempotency checks. The remote wire DTO does not
        /// carry this field, but a keyed local retry must still reject a provenance mismatch.
        #[serde(default)]
        source_closet: Option<String>,
    },
    KgInvalidate {
        request: KgInvalidateRequest,
    },
    /// A correction or withdrawal filed locally in a `write: both` wing (issue #156). The
    /// request carries the local record's ID (`record_id`) and, for a correction with a
    /// replacement, its pinned replacement drawer ID, so both palaces share one identity.
    DrawerCorrection {
        request: DrawerCorrectionRequest,
    },
    /// A move committed locally between two `write: both` wings of the same remote (issue
    /// #88). The request names the destination wing and room explicitly, so the remote copy
    /// ends where the local one did. Its ordering key is the drawer ID, so it is delivered
    /// after the drawer's own queued add.
    DrawerMove {
        request: DrawerMoveRequest,
    },
}

/// Why one delivery attempt did not complete.
enum DeliveryFailure {
    /// A transport or protocol error; retried when [`RemoteError::is_retryable`].
    Remote(RemoteError),
    /// The remote refused a replicated correction (or move) because these targets (or the
    /// moved drawer) are not there.
    TargetsMissing { target_ids: Vec<String> },
    /// The remote refused a replicated move because its drawer is held by a correction there
    /// (`drawer_in_correction`), naming that correction when it may.
    InCorrection { drawer_id: String, correction_id: Option<String> },
    /// The remote refused a replicated correction because its targets are not all in one wing
    /// there (`target_in_another_wing`). Carries the correction's own targets.
    TargetInAnotherWing { target_ids: Vec<String> },
    /// The remote refused a replicated correction or move for any other reason: permanent,
    /// and the local correction or move stays as it is.
    Refused(String),
}

impl From<RemoteError> for DeliveryFailure {
    fn from(error: RemoteError) -> Self {
        Self::Remote(error)
    }
}

/// What to do with a claimed operation after one delivery attempt.
enum Disposition {
    Delivered,
    Retry(String),
    Fail(String),
}

impl ReplicationMutation {
    pub(crate) fn into_value(self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(self)
    }
}

/// Run one durable replication dispatcher for the lifetime of the MCP process.
///
/// Delivery is sequential per configured remote. SQLite claim leases provide cross-process
/// exclusion, while the outbox's ordering key keeps mutations for one logical entity ordered.
/// `local_palace_id` is this palace's ID, sent as a replica's first-filing palace (#212);
/// `drawers` is where a replica's first filing time is read (see [`LocalPalace`]).
pub(crate) async fn run_replication_worker(
    outbox: OutboxStore,
    remotes: BTreeMap<String, Arc<dyn RemoteApi>>,
    metrics: PhaseMeter,
    local_palace_id: String,
    drawers: LanceDrawerStore,
) {
    let local = LocalPalace { palace_id: &local_palace_id, drawers: Some(&drawers) };
    loop {
        let mut did_work = false;
        for (remote_name, remote) in &remotes {
            match claim_one(&outbox, remote_name) {
                Ok(Some(operation)) => {
                    did_work = true;
                    deliver_claimed(&outbox, remote.as_ref(), operation, &metrics, local).await;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    remote = %remote_name,
                    %error,
                    "failed to claim durable replication operation"
                ),
            }
        }
        if !did_work {
            tokio::time::sleep(IDLE_POLL).await;
        }
    }
}

/// This palace as delivery sees it (issue #212): what a replica says about its first filing.
#[derive(Clone, Copy)]
pub(crate) struct LocalPalace<'a> {
    /// This palace's ID, sent as `origin_palace_id`.
    palace_id: &'a str,
    /// This palace's drawers, read for `origin_filed_at`. `None` sends no first filing time.
    drawers: Option<&'a LanceDrawerStore>,
}

/// A palace known by its ID alone: replicas are delivered without a first filing time.
impl<'a> From<&'a str> for LocalPalace<'a> {
    fn from(palace_id: &'a str) -> Self {
        Self { palace_id, drawers: None }
    }
}

impl LocalPalace<'_> {
    /// When this palace filed `drawer_id`, for a replica's `origin_filed_at`, and only when
    /// an origin is sent with it (`origin`).
    ///
    /// Read at delivery, like the origin, so a mutation queued before the member existed
    /// carries it too, and the queued payload stays the same on every retry. `None` when the
    /// drawer is no longer held here (it was deleted before delivery), cannot be read, or its
    /// time cannot be written as RFC 3339. The replica is then delivered without the member:
    /// a missing first filing time is not a reason to hold a write back.
    async fn first_filed_at(
        &self,
        origin: Option<&String>,
        drawer_id: Option<&String>,
    ) -> Option<String> {
        let (_, drawers, drawer_id) = (origin?, self.drawers?, drawer_id?);
        let id = DrawerId::new(drawer_id).ok()?;
        match drawers.get_drawer(&id).await {
            Ok(drawer) => drawer?
                .filed_at
                .to_offset(time::UtcOffset::UTC)
                .format(&time::format_description::well_known::Rfc3339)
                .ok(),
            Err(error) => {
                tracing::warn!(%drawer_id, %error, "could not read a replica's first filing time");
                None
            }
        }
    }
}

fn claim_one(
    outbox: &OutboxStore,
    remote_name: &str,
) -> agentpalace_storage::Result<Option<OutboxOperation>> {
    if let Some(operation) =
        outbox.reclaim_expired_lease(Some(remote_name), WORKER_ID, LEASE_TTL)?
    {
        return Ok(Some(operation));
    }
    outbox.claim_next(remote_name, WORKER_ID, LEASE_TTL)
}

async fn deliver_claimed(
    outbox: &OutboxStore,
    remote: &dyn RemoteApi,
    operation: OutboxOperation,
    metrics: &PhaseMeter,
    local: impl Into<LocalPalace<'_>>,
) {
    let local = local.into();
    let started_at = std::time::Instant::now();
    let queue_age_ms = (OffsetDateTime::now_utc() - operation.created_at).whole_milliseconds();
    metrics.record("outbox_wait", std::time::Duration::from_millis(queue_age_ms.max(0) as u64));
    let disposition = match earlier_operation_disposition(outbox, &operation) {
        // Held back before anything is sent.
        Some(disposition) => disposition,
        None => match deliver_outcome(remote, &operation, local).await {
            Ok(()) => Disposition::Delivered,
            Err(DeliveryFailure::Remote(error)) if error.is_retryable() => {
                Disposition::Retry(bounded_error(&error))
            }
            Err(DeliveryFailure::Remote(error)) => Disposition::Fail(bounded_error(&error)),
            Err(DeliveryFailure::Refused(message)) => Disposition::Fail(bounded_message(message)),
            Err(DeliveryFailure::TargetsMissing { target_ids }) => {
                target_missing_disposition(outbox, &operation, &target_ids)
            }
            Err(DeliveryFailure::InCorrection { drawer_id, correction_id }) => {
                in_correction_disposition(outbox, &operation, &drawer_id, correction_id.as_deref())
            }
            Err(DeliveryFailure::TargetInAnotherWing { target_ids }) => {
                target_in_another_wing_disposition(outbox, &operation, &target_ids)
            }
        },
    };
    let elapsed_ms = started_at.elapsed().as_millis() as u64;
    metrics.record("delivery_attempt", std::time::Duration::from_millis(elapsed_ms));
    match disposition {
        Disposition::Delivered => {
            match outbox.acknowledge(&operation.operation_id, WORKER_ID, operation.revision) {
                Ok(RevisionedWrite::Applied(_)) => {
                    metrics.record("remote_acknowledge", started_at.elapsed());
                    tracing::info!(
                        operation_id = %operation.operation_id,
                        remote = %operation.destination_remote,
                        attempt = operation.attempt_count + 1,
                        elapsed_ms,
                        queue_age_ms = (OffsetDateTime::now_utc() - operation.created_at)
                            .whole_milliseconds(),
                        "durable replication operation acknowledged"
                    );
                }
                Ok(RevisionedWrite::Conflict { actual_revision }) => {
                    tracing::warn!(
                        operation_id = %operation.operation_id,
                        ?actual_revision,
                        "remote mutation succeeded but outbox acknowledgement lost a revision race; safe replay will follow"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        operation_id = %operation.operation_id,
                        %error,
                        "remote mutation succeeded but outbox acknowledgement failed; safe replay will follow"
                    );
                }
            }
        }
        Disposition::Retry(error) => {
            let retry_at = OffsetDateTime::now_utc() + retry_backoff(&operation);
            match outbox.schedule_retry(
                &operation.operation_id,
                WORKER_ID,
                operation.revision,
                &error,
                retry_at,
            ) {
                Ok(RevisionedWrite::Applied(_)) => {
                    tracing::warn!(
                        operation_id = %operation.operation_id,
                        remote = %operation.destination_remote,
                        attempt = operation.attempt_count + 1,
                        retry_at = %retry_at,
                        elapsed_ms,
                        %error,
                        "durable replication attempt will retry"
                    );
                }
                Ok(RevisionedWrite::Conflict { actual_revision }) => {
                    tracing::warn!(
                        operation_id = %operation.operation_id,
                        ?actual_revision,
                        "failed to persist durable replication retry because the lease was reclaimed"
                    );
                }
                Err(store_error) => {
                    tracing::warn!(
                        operation_id = %operation.operation_id,
                        %store_error,
                        "failed to persist durable replication retry"
                    );
                }
            }
        }
        Disposition::Fail(error) => {
            match outbox.fail(&operation.operation_id, WORKER_ID, operation.revision, &error) {
                Ok(RevisionedWrite::Applied(_)) => {
                    tracing::error!(
                        operation_id = %operation.operation_id,
                        remote = %operation.destination_remote,
                        attempt = operation.attempt_count + 1,
                        elapsed_ms,
                        %error,
                        "durable replication operation failed permanently"
                    );
                }
                Ok(RevisionedWrite::Conflict { actual_revision }) => {
                    tracing::warn!(
                        operation_id = %operation.operation_id,
                        ?actual_revision,
                        "failed to persist terminal replication failure because the lease was reclaimed"
                    );
                }
                Err(store_error) => {
                    tracing::warn!(
                        operation_id = %operation.operation_id,
                        %store_error,
                        "failed to persist terminal replication failure"
                    );
                }
            }
        }
    }
}

/// The "target missing" rule of a replicated correction (issue #156): retry while this outbox
/// still holds an undelivered mutation that creates one of the missing targets on the same
/// remote (its add, or a correction whose pinned replacement it is); otherwise fail
/// permanently, which shows as a dead letter in `agentpalace_status`.
fn target_missing_disposition(
    outbox: &OutboxStore,
    operation: &OutboxOperation,
    target_ids: &[String],
) -> Disposition {
    for target in target_ids {
        match outbox.holds_undelivered_creator(&operation.destination_remote, target) {
            Ok(true) => {
                return Disposition::Retry(bounded_message(format!(
                    "target `{target}` is not on remote `{}` yet; a queued write that creates it \
                     has not been delivered",
                    operation.destination_remote
                )));
            }
            Ok(false) => {}
            Err(error) => {
                // The rule cannot be evaluated; keep the correction rather than drop it.
                return Disposition::Retry(bounded_message(format!(
                    "could not check the outbox for a write creating `{target}`: {error}"
                )));
            }
        }
    }
    Disposition::Fail(bounded_message(format!(
        "targets [{}] are not on remote `{}`, and nothing queued here creates them",
        target_ids.join(", "),
        operation.destination_remote
    )))
}

/// The "earlier operation" rule of a replicated correction (issue #88), checked before
/// sending. The correction is not sent, and is retried, while this outbox still holds, for
/// the same remote and queued before the correction (a lower sequence), either of these:
///
/// - an undelivered move of one of its targets. Locally that move happened first. Delivered
///   first, the correction would hold the drawer on the remote, and the move would be refused
///   there for good (a move within one wing changes only the room, so the remote would
///   accept the correction and never refuse it);
/// - an undelivered correction naming one of its targets, as a target or as its
///   replacement. Locally that correction was filed first, and this one usually expects it
///   as the drawer's head (`expected_heads`). Delivered first, it would be refused with a
///   head mismatch for good.
///
/// A withdrawal names no drawer and does not wait here. Its ordering key is the withdrawn
/// correction's first target, the key that correction was queued under, so it already
/// follows that correction. `None`: send as usual. If the outbox cannot be checked, the
/// correction is retried, as the refusal rules keep what they cannot judge.
///
/// No two operations can wait for each other. Every wait between moves and corrections
/// points at an operation with a lower sequence: here, a correction waits for earlier moves
/// and corrections; on a refusal, a move waits for earlier corrections and withdrawals
/// (`drawer_in_correction`), and a correction waits for earlier moves
/// (`target_in_another_wing`). The target-missing rules wait for the write that creates a
/// drawer, which had to exist locally before anything naming it was queued. Adds wait for
/// nothing. A chain of waits whose sequences only go down cannot loop back.
fn earlier_operation_disposition(
    outbox: &OutboxStore,
    operation: &OutboxOperation,
) -> Option<Disposition> {
    if operation.mutation_kind != "drawer_correction" {
        return None;
    }
    let request = &operation.payload["request"];
    if request["action"] == "withdraw" {
        return None;
    }
    let remote = &operation.destination_remote;
    let targets = request["targets"].as_array()?;
    for target in targets.iter().filter_map(Value::as_str) {
        let held_by = outbox
            .holds_undelivered_move_of(remote, target, operation.sequence)
            .map(|held| held.then_some("move"))
            .and_then(|held| match held {
                Some(kind) => Ok(Some(kind)),
                None => outbox
                    .holds_earlier_undelivered_correction_naming(remote, target, operation.sequence)
                    .map(|held| held.then_some("correction")),
            });
        match held_by {
            Ok(Some(kind)) => {
                return Some(Disposition::Retry(bounded_message(format!(
                    "a {kind} of target `{target}` queued before this correction has not been \
                     delivered to remote `{remote}` yet; the correction waits for it"
                ))));
            }
            Ok(None) => {}
            Err(error) => {
                return Some(Disposition::Retry(bounded_message(format!(
                    "could not check the outbox for an earlier write of `{target}`: {error}"
                ))));
            }
        }
    }
    None
}

/// The "in correction" rule of a replicated move (issue #88): the remote refused the move
/// because a correction holds its drawer there. Retry while this outbox still holds an
/// undelivered correction or withdrawal for the same remote, queued before this move, that
/// bears on the drawer (see [`OutboxStore::holds_undelivered_correction_of`]), since
/// delivering it may free the drawer; otherwise fail permanently. The local move stands
/// either way.
fn in_correction_disposition(
    outbox: &OutboxStore,
    operation: &OutboxOperation,
    drawer_id: &str,
    correction_id: Option<&str>,
) -> Disposition {
    let remote = &operation.destination_remote;
    match outbox.holds_undelivered_correction_of(remote, drawer_id, correction_id, operation.sequence) {
        Ok(true) => Disposition::Retry(bounded_message(format!(
            "drawer `{drawer_id}` is held by a correction on remote `{remote}`; a queued \
             correction or withdrawal touching it has not been delivered"
        ))),
        Ok(false) => Disposition::Fail(bounded_message(format!(
            "remote `{remote}` refused the replicated move of `{drawer_id}` (reason \
             `drawer_in_correction`{}), and nothing queued here changes that",
            correction_id.map(|id| format!(", correction `{id}`")).unwrap_or_default()
        ))),
        // The rule cannot be evaluated; keep the move rather than drop it.
        Err(error) => Disposition::Retry(bounded_message(format!(
            "could not check the outbox for a correction touching `{drawer_id}`: {error}"
        ))),
    }
}

/// The "target in another wing" rule of a replicated correction (issue #88): the remote refused
/// the correction because its targets are not all in one wing there. Retry while this outbox
/// still holds an undelivered move of one of the targets for the same remote, queued before
/// this correction (see [`OutboxStore::holds_undelivered_move_of`]), since delivering it may
/// bring the target into the correction's wing; otherwise fail permanently. The local
/// correction stands either way. Since [`earlier_operation_disposition`] holds a correction back
/// before it is sent while any such move is undelivered, and a later-queued operation never
/// gets a smaller sequence, this retry no longer fires; it is kept as a backstop.
fn target_in_another_wing_disposition(
    outbox: &OutboxStore,
    operation: &OutboxOperation,
    target_ids: &[String],
) -> Disposition {
    let remote = &operation.destination_remote;
    for target in target_ids {
        match outbox.holds_undelivered_move_of(remote, target, operation.sequence) {
            Ok(true) => {
                return Disposition::Retry(bounded_message(format!(
                    "target `{target}` is in another wing on remote `{remote}`; a queued move of \
                     it has not been delivered"
                )));
            }
            Ok(false) => {}
            // The rule cannot be evaluated; keep the correction rather than drop it.
            Err(error) => {
                return Disposition::Retry(bounded_message(format!(
                    "could not check the outbox for a move of `{target}`: {error}"
                )));
            }
        }
    }
    Disposition::Fail(bounded_message(format!(
        "remote `{remote}` refused the replicated correction (reason `target_in_another_wing`): \
         its targets [{}] are not all in one wing there, and nothing queued here moves them",
        target_ids.join(", ")
    )))
}

#[cfg(test)]
async fn deliver(
    remote: &dyn RemoteApi,
    operation: &OutboxOperation,
    local: impl Into<LocalPalace<'_>>,
) -> Result<(), RemoteError> {
    deliver_outcome(remote, operation, local.into()).await.map_err(|failure| match failure {
        DeliveryFailure::Remote(error) => error,
        DeliveryFailure::TargetsMissing { target_ids } => RemoteError::InvalidResponse {
            remote: operation.destination_remote.clone(),
            message: format!("targets missing: {}", target_ids.join(", ")),
        },
        DeliveryFailure::InCorrection { drawer_id, .. } => RemoteError::InvalidResponse {
            remote: operation.destination_remote.clone(),
            message: format!("drawer in correction: {drawer_id}"),
        },
        DeliveryFailure::TargetInAnotherWing { target_ids } => RemoteError::InvalidResponse {
            remote: operation.destination_remote.clone(),
            message: format!("target in another wing: {}", target_ids.join(", ")),
        },
        DeliveryFailure::Refused(message) => RemoteError::InvalidResponse {
            remote: operation.destination_remote.clone(),
            message,
        },
    })
}

/// The first-filing palace to send with a replica (#212): this palace's ID, but only to a
/// remote that advertises `replica_origin_v1`. Any other remote gets the request without
/// the member, exactly as before. Filled at delivery, not when the mutation was queued, so
/// mutations queued before this member existed carry it too.
///
/// The first filing time (`origin_filed_at`) is filled at delivery too, and only when an
/// origin is sent: see [`LocalPalace::first_filed_at`].
fn replica_origin_for(
    info: &agentpalace_federation::InfoResponse,
    local_palace_id: &str,
) -> Option<String> {
    info.capabilities
        .iter()
        .any(|value| value == agentpalace_federation::REPLICA_ORIGIN_V1_CAPABILITY)
        .then(|| local_palace_id.to_owned())
}

async fn deliver_outcome(
    remote: &dyn RemoteApi,
    operation: &OutboxOperation,
    local: LocalPalace<'_>,
) -> Result<(), DeliveryFailure> {
    let info = remote.info().await?;
    if !info.capabilities.iter().any(|value| value == "idempotent_mutations") {
        return Err(RemoteError::CapabilityMissing {
            remote: operation.destination_remote.clone(),
            capability: "idempotent_mutations".to_owned(),
        }
        .into());
    }

    let mutation = serde_json::from_value::<ReplicationMutation>(operation.payload.clone())
        .map_err(|error| RemoteError::InvalidConfig {
            remote: operation.destination_remote.clone(),
            message: format!("invalid durable replication payload: {error}"),
        })?;
    let mut request = match mutation {
        ReplicationMutation::DrawerCorrection { request } => request,
        ReplicationMutation::DrawerMove { request } => {
            return deliver_move(remote, operation, request).await;
        }
        other => {
            return deliver_mutation(remote, operation, &info, other, local)
                .await
                .map_err(DeliveryFailure::from);
        }
    };
    {
        // The client refuses a remote without `drawer_corrections_v1` before sending anything;
        // that is a terminal `CapabilityMissing`.
        request.operation_id = Some(operation.operation_id.clone());
        // Only a correction that files a replacement under a pinned ID carries an origin; a
        // withdrawal or a retraction files no drawer.
        request.origin_palace_id = request
            .replacement_drawer_id
            .as_ref()
            .and_then(|_| replica_origin_for(&info, local.palace_id));
        request.origin_filed_at = local
            .first_filed_at(
                request.origin_palace_id.as_ref(),
                request.replacement_drawer_id.as_ref(),
            )
            .await;
        let targets = request.targets.clone();
        let answer = remote.correct_drawer(request).await?;
        if answer["success"] == true {
            return Ok(());
        }
        let reason = answer["reason"].as_str().unwrap_or("unknown").to_owned();
        if reason == "targets_missing" {
            let target_ids = answer["target_ids"]
                .as_array()
                .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            return Err(DeliveryFailure::TargetsMissing { target_ids });
        }
        if reason == "target_in_another_wing" {
            return Err(DeliveryFailure::TargetInAnotherWing { target_ids: targets });
        }
        let message = answer["message"].as_str().unwrap_or_default();
        Err(DeliveryFailure::Refused(format!(
            "remote `{}` refused the replicated correction (reason `{reason}`): {message}",
            operation.destination_remote
        )))
    }
}

/// Deliver a replicated move (issue #88). Success, including `moved: false` (the remote copy is
/// already there, as after a replay), completes it. `not_found` is the "target missing" rule of
/// corrections: retried while this outbox still holds an undelivered write that creates the
/// drawer on that remote, otherwise permanent. `drawer_in_correction` is retried while this
/// outbox still holds an undelivered correction or withdrawal touching the drawer on that
/// remote, otherwise permanent. Any other refusal is permanent. The local move
/// is never rolled back. The client refuses a remote without `drawer_moves_v1` before sending
/// anything; that is a terminal `CapabilityMissing`.
async fn deliver_move(
    remote: &dyn RemoteApi,
    operation: &OutboxOperation,
    mut request: DrawerMoveRequest,
) -> Result<(), DeliveryFailure> {
    request.operation_id = Some(operation.operation_id.clone());
    let drawer_id = request.drawer_id.clone();
    let answer = remote.move_drawer(request).await?;
    if answer["success"] == true {
        return Ok(());
    }
    let reason = answer["reason"].as_str().unwrap_or("unknown").to_owned();
    if reason == "not_found" {
        return Err(DeliveryFailure::TargetsMissing { target_ids: vec![drawer_id] });
    }
    if reason == "drawer_in_correction" {
        let correction_id = answer["correction_id"].as_str().map(str::to_owned);
        return Err(DeliveryFailure::InCorrection { drawer_id, correction_id });
    }
    let message = answer["message"].as_str().unwrap_or_default();
    Err(DeliveryFailure::Refused(format!(
        "remote `{}` refused the replicated move of `{drawer_id}` (reason `{reason}`): {message}",
        operation.destination_remote
    )))
}

async fn deliver_mutation(
    remote: &dyn RemoteApi,
    operation: &OutboxOperation,
    info: &agentpalace_federation::InfoResponse,
    mutation: ReplicationMutation,
    local: LocalPalace<'_>,
) -> Result<(), RemoteError> {
    match mutation {
        ReplicationMutation::IngestFile { request } => {
            if !info.capabilities.iter().any(|value| value == "resumable_ingest") {
                return Err(RemoteError::CapabilityMissing {
                    remote: operation.destination_remote.clone(),
                    capability: "resumable_ingest".to_owned(),
                });
            }
            let response = remote.ingest_batch(request.clone()).await?;
            let file = response
                .files
                .first()
                .filter(|file| {
                    response.files.len() == 1
                        && request
                            .files
                            .first()
                            .is_some_and(|input| input.relative_path == file.relative_path)
                })
                .ok_or_else(|| RemoteError::UnknownOutcome {
                    remote: operation.destination_remote.clone(),
                    message: "ingest response did not identify exactly one requested file"
                        .to_owned(),
                })?;
            match file.status.as_str() {
                "ingested" | "skipped_unchanged" | "removed" => Ok(()),
                "failed" => Err(RemoteError::InvalidConfig {
                    remote: operation.destination_remote.clone(),
                    message: file.error.clone().unwrap_or_else(|| "file rejected".to_owned()),
                }),
                _ => Err(RemoteError::UnknownOutcome {
                    remote: operation.destination_remote.clone(),
                    message: file
                        .error
                        .clone()
                        .unwrap_or_else(|| "file outcome unknown".to_owned()),
                }),
            }
        }
        ReplicationMutation::DrawerAdd { mut request } => {
            // Older servers silently ignore unknown request fields, so source
            // attribution is only delivered to a remote that can store it (#157).
            let carries_source = request.source_author.is_some() || !request.source_refs.is_empty();
            if carries_source
                && !info
                    .capabilities
                    .iter()
                    .any(|value| value == agentpalace_federation::PROVENANCE_V1_CAPABILITY)
            {
                return Err(RemoteError::CapabilityMissing {
                    remote: operation.destination_remote.clone(),
                    capability: agentpalace_federation::PROVENANCE_V1_CAPABILITY.to_owned(),
                });
            }
            request.operation_id = Some(operation.operation_id.clone());
            request.origin_palace_id = replica_origin_for(info, local.palace_id);
            request.origin_filed_at = local
                .first_filed_at(request.origin_palace_id.as_ref(), request.drawer_id.as_ref())
                .await;
            let response = remote.add_drawer(request).await?;
            if response.success {
                Ok(())
            } else {
                Err(RemoteError::InvalidResponse {
                    remote: operation.destination_remote.clone(),
                    message: "drawer add returned success=false".to_owned(),
                })
            }
        }
        ReplicationMutation::DrawerDelete { drawer_id } => {
            remote.delete_drawer_with_operation_id(&drawer_id, Some(&operation.operation_id)).await
        }
        ReplicationMutation::KgAdd { mut request, .. } => {
            request.operation_id = Some(operation.operation_id.clone());
            remote.kg_add_fact(request).await.map(|_| ())
        }
        ReplicationMutation::KgInvalidate { mut request } => {
            request.operation_id = Some(operation.operation_id.clone());
            remote.kg_invalidate(request).await.map(|_| ())
        }
        // Delivered by `deliver_outcome`, which reads the correction's (or move's) own answer.
        ReplicationMutation::DrawerCorrection { .. } | ReplicationMutation::DrawerMove { .. } => {
            Err(RemoteError::InvalidConfig {
                remote: operation.destination_remote.clone(),
                message: "drawer corrections and moves are delivered by deliver_outcome".to_owned(),
            })
        }
    }
}

fn bounded_message(mut message: String) -> String {
    if message.len() > 1_024 {
        let mut boundary = 1_024;
        while boundary > 0 && !message.is_char_boundary(boundary) {
            boundary -= 1;
        }
        message.truncate(boundary);
    }
    message
}

fn retry_backoff(operation: &OutboxOperation) -> Duration {
    let exponent = u32::try_from(operation.attempt_count.clamp(0, 8)).unwrap_or(8);
    let base = 1_i64.checked_shl(exponent).unwrap_or(MAX_BACKOFF_SECONDS);
    let capped = base.min(MAX_BACKOFF_SECONDS);
    let hash =
        blake3::hash(format!("{}:{}", operation.operation_id, operation.attempt_count).as_bytes());
    let jitter_millis = u16::from_le_bytes([hash.as_bytes()[0], hash.as_bytes()[1]]) as i64 % 1_000;
    Duration::seconds(capped) + Duration::milliseconds(jitter_millis)
}

fn bounded_error(error: &RemoteError) -> String {
    bounded_message(error.to_string())
}

pub(crate) fn expect_applied<T>(write: RevisionedWrite<T>, action: &str) -> Result<T, String> {
    match write {
        RevisionedWrite::Applied(value) => Ok(value),
        RevisionedWrite::Conflict { actual_revision } => Err(format!(
            "outbox {action} lost a revision race (actual revision {actual_revision:?})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The delivering palace's ID in these tests.
    const LOCAL_PALACE: &str = "5d4c3b2a-1f0e-4d9c-8b7a-6f5e4d3c2b1a";

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn ingest_worker_resumes_partial_batch_after_lost_ack_and_keeps_terminal_failure() {
        use agentpalace_config::{
            FederationRuntimeConfig, LowCpuRuntimeConfig, MaintenanceRuntimeConfig,
            AgentPalaceConfig, ServerRuntimeConfig,
        };
        use agentpalace_core::EmbeddingProfile;
        use agentpalace_remote::{RemoteClient, RemoteEndpoint};
        use agentpalace_storage::{NewOutboxOperation, OutboxState};
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let token_path = directory.path().join("tokens.json");
        std::fs::write(&token_path, r#"[{"token":"test-token","name":"test","enabled":true}]"#)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let config = AgentPalaceConfig {
            schema_version: 1,
            collection_name: "agentpalace_drawers".into(),
            palace_path: directory.path().join("remote"),
            embedding_profile: EmbeddingProfile::Balanced,
            low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
            maintenance: MaintenanceRuntimeConfig::defaults(),
            search: agentpalace_config::SearchRuntimeConfig::defaults(),
            federation: FederationRuntimeConfig::default(),
            server: ServerRuntimeConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                token_file: token_path.clone(),
                checkouts: BTreeMap::new(),
            },
        };
        let (router, state) = agentpalace_server::build_router(
            config,
            agentpalace_embeddings::DeterministicStubProvider::new(EmbeddingProfile::Balanced),
            agentpalace_server::TokenRegistry::load(token_path).unwrap(),
        )
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let remote = RemoteClient::new(RemoteEndpoint {
            name: "hub".into(),
            base_url: format!("http://{address}"),
            token: Some("test-token".into()),
            oauth: None,
            timeout: std::time::Duration::from_secs(2),
        })
        .unwrap();
        let offline = RemoteClient::new(RemoteEndpoint {
            name: "hub".into(),
            base_url: "http://127.0.0.1:1".into(),
            token: Some("test-token".into()),
            oauth: None,
            timeout: std::time::Duration::from_millis(100),
        })
        .unwrap();
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        for (id, file) in [("first", "first.rs"), ("second", "second.rs"), ("bad", "../bad")] {
            let request: agentpalace_federation::IngestBatchRequest = serde_json::from_value(json!({
                "wing":"wing_test", "repo_id":"repo", "replication":{"batch_id":"batch1","record_id":id},
                "files":[{"relative_path":file,"content_hash":id,"chunks":[
                    {"chunk_index":0,"room":"general","text":"durable worker source content"}]}]
            })).unwrap();
            let operation = outbox
                .enqueue(&NewOutboxOperation {
                    created_by: "test".into(),
                    idempotency_key: id.into(),
                    mutation_kind: "ingest_file".into(),
                    entity_id: file.into(),
                    destination_remote: "hub".into(),
                    ordering_key: file.into(),
                    payload: json!({"kind":"ingest_file","request":request}),
                    max_attempts: 10,
                })
                .unwrap();
            outbox.activate(&operation.operation_id, operation.revision).unwrap();
        }
        let metrics = PhaseMeter::default();
        let first = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, first.clone(), &metrics, LOCAL_PALACE).await;
        let second = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &offline, second.clone(), &metrics, LOCAL_PALACE).await;
        let bad = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, bad.clone(), &metrics, LOCAL_PALACE).await;
        let status = outbox.ingestion_backlog().unwrap();
        assert_eq!(status["pending_batches"], 1);
        assert_eq!(status["retryable_batches"], 1);
        assert_eq!(status["failed_batches"], 1);
        assert_eq!(status["files_by_state"]["replicated"], 1);
        assert!(status["oldest_pending_age_seconds"].as_i64().is_some());
        drop(outbox);
        // Reopen after a process restart; make the persisted retry due without a wall-clock wait.
        rusqlite::Connection::open(&path).unwrap().execute(
            "UPDATE replication_outbox SET retry_after='2000-01-01T00:00:00Z' WHERE state='retryable'", []).unwrap();
        let outbox = OutboxStore::new(&path);
        let recovered = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(recovered.operation_id, second.operation_id);
        // Crash after remote application but before durable acknowledgement.
        deliver(&remote, &recovered, LOCAL_PALACE).await.unwrap();
        rusqlite::Connection::open(&path).unwrap().execute(
            "UPDATE replication_outbox SET lease_expires_at='2000-01-01T00:00:00Z' WHERE state='leased'", []).unwrap();
        drop(outbox);
        let outbox = OutboxStore::new(&path);
        let replay = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(replay.operation_id, second.operation_id);
        deliver_claimed(&outbox, &remote, replay, &metrics, LOCAL_PALACE).await;
        assert!(claim_one(&outbox, "hub").unwrap().is_none());
        assert_eq!(outbox.get_operation(&first.operation_id).unwrap().unwrap().attempt_count, 0);
        assert_eq!(
            outbox.get_operation(&bad.operation_id).unwrap().unwrap().state,
            OutboxState::Failed
        );
        assert_eq!(outbox.ingestion_backlog().unwrap()["pending_batches"], 0);
        assert_eq!(
            state.storage.receipt_store().get_receipt("second").unwrap().unwrap().status,
            agentpalace_storage::ReceiptState::Completed
        );
        handle.abort();
    }

    #[test]
    fn retry_backoff_is_bounded_and_stable() {
        let operation = OutboxOperation {
            operation_id: "op-1".to_owned(),
            sequence: 1,
            created_by: "test".to_owned(),
            idempotency_key: "test".to_owned(),
            mutation_kind: "test".to_owned(),
            entity_id: "entity".to_owned(),
            destination_remote: "remote".to_owned(),
            ordering_key: "entity".to_owned(),
            entity_sequence: 1,
            state: agentpalace_storage::OutboxState::Leased,
            revision: 1,
            lease_owner: Some(WORKER_ID.to_owned()),
            lease_expires_at: None,
            attempt_count: 99,
            max_attempts: 10,
            retry_after: None,
            last_error: None,
            payload: serde_json::json!({}),
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };
        let first = retry_backoff(&operation);
        assert_eq!(first, retry_backoff(&operation));
        assert!(first >= Duration::seconds(256));
        assert!(first < Duration::seconds(MAX_BACKOFF_SECONDS + 1));
    }

    #[test]
    fn bounded_error_truncates_on_utf8_char_boundary_without_panic() {
        // Construct a *formatted* error whose byte 1024 lands in the middle of a multibyte
        // UTF-8 sequence. `bounded_error` truncates `to_string()`, which includes this prefix.
        let prefix =
            RemoteError::Unreachable { remote: "actuarius".into(), message: String::new() }
                .to_string();
        let mut msg = "a".repeat(1023 - prefix.len());
        msg.push('\u{2014}');
        msg.push_str("extra content after the boundary");

        let err = RemoteError::Unreachable { remote: "actuarius".into(), message: msg };
        let full = err.to_string();
        assert!(full.len() > 1024);
        assert_eq!(full.as_bytes()[1023], 0xE2);
        assert!(!full.is_char_boundary(1024));
        let truncated = bounded_error(&err);
        assert!(truncated.len() <= 1024);
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    // ─── Replicated drawer corrections (issue #156) ──────────────────────────────

    /// A real federation server in a temporary directory, and a client bound to it as `hub`.
    #[allow(clippy::unwrap_used)]
    async fn correction_hub(
        directory: &std::path::Path,
    ) -> (agentpalace_remote::RemoteClient, tokio::task::JoinHandle<()>) {
        use agentpalace_config::{
            AgentPalaceConfig, FederationRuntimeConfig, LowCpuRuntimeConfig,
            MaintenanceRuntimeConfig, ServerRuntimeConfig,
        };
        use agentpalace_core::EmbeddingProfile;
        use agentpalace_remote::{RemoteClient, RemoteEndpoint};
        let token_path = directory.join("tokens.json");
        std::fs::write(&token_path, r#"[{"token":"test-token","name":"test","enabled":true}]"#)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let config = AgentPalaceConfig {
            schema_version: 1,
            collection_name: "agentpalace_drawers".into(),
            palace_path: directory.join("remote"),
            embedding_profile: EmbeddingProfile::Balanced,
            low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
            maintenance: MaintenanceRuntimeConfig::defaults(),
            search: agentpalace_config::SearchRuntimeConfig::defaults(),
            federation: FederationRuntimeConfig::default(),
            server: ServerRuntimeConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                token_file: token_path.clone(),
                checkouts: BTreeMap::new(),
            },
        };
        let (router, _state) = agentpalace_server::build_router(
            config,
            agentpalace_embeddings::DeterministicStubProvider::new(EmbeddingProfile::Balanced),
            agentpalace_server::TokenRegistry::load(token_path).unwrap(),
        )
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let remote = RemoteClient::new(RemoteEndpoint {
            name: "hub".into(),
            base_url: format!("http://{address}"),
            token: Some("test-token".into()),
            oauth: None,
            // Generous: a slow, loaded test machine must not turn a delivery into an unknown
            // outcome, which these tests would read as a retry.
            timeout: std::time::Duration::from_secs(60),
        })
        .unwrap();
        (remote, handle)
    }

    fn add_request(content: &str, drawer_id: Option<&str>) -> AddDrawerRequest {
        AddDrawerRequest {
            wing: "wing_corr".into(),
            room: "facts".into(),
            content: content.into(),
            source_file: None,
            added_by: Some("seed".into()),
            drawer_id: drawer_id.map(str::to_owned),
            operation_id: None,
            allow_near_duplicate: true,
            origin_palace_id: None,
            origin_filed_at: None,
            source_author: None,
            source_refs: Vec::new(),
        }
    }

    /// File a drawer on the hub directly and return its ID.
    #[allow(clippy::unwrap_used)]
    async fn hub_drawer(remote: &dyn RemoteApi, content: &str) -> String {
        let response = remote.add_drawer(add_request(content, None)).await.unwrap();
        assert!(response.success);
        response.drawer_id.unwrap()
    }

    #[allow(clippy::unwrap_used)]
    fn queue(
        outbox: &OutboxStore,
        key: &str,
        kind: &str,
        entity: &str,
        ordering_key: &str,
        mutation: ReplicationMutation,
    ) -> OutboxOperation {
        let operation = outbox
            .enqueue(&agentpalace_storage::NewOutboxOperation {
                created_by: OUTBOX_ACTOR.into(),
                idempotency_key: key.into(),
                mutation_kind: kind.into(),
                entity_id: entity.into(),
                destination_remote: "hub".into(),
                ordering_key: ordering_key.into(),
                payload: mutation.into_value().unwrap(),
                max_attempts: OUTBOX_MAX_ATTEMPTS,
            })
            .unwrap();
        match outbox.activate(&operation.operation_id, operation.revision).unwrap() {
            RevisionedWrite::Applied(operation) => operation,
            RevisionedWrite::Conflict { .. } => panic!("fresh outbox row lost activation"),
        }
    }

    fn correction(
        record_id: &str,
        targets: &[&str],
        content: &str,
        replacement: &str,
    ) -> ReplicationMutation {
        ReplicationMutation::DrawerCorrection {
            request: DrawerCorrectionRequest {
                action: Some("correct".into()),
                reason: "replicated in a test".into(),
                kind: Some("corrected".into()),
                targets: targets.iter().map(|id| (*id).to_owned()).collect(),
                content: Some(content.into()),
                wing: Some("wing_corr".into()),
                added_by: Some("tester".into()),
                record_id: Some(record_id.into()),
                replacement_drawer_id: Some(replacement.into()),
                ..DrawerCorrectionRequest::default()
            },
        }
    }

    /// Make every scheduled retry due now, as the existing worker test does, instead of
    /// waiting out the backoff.
    #[allow(clippy::unwrap_used)]
    fn make_retries_due(path: &std::path::Path) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute(
                "UPDATE replication_outbox SET retry_after='2000-01-01T00:00:00Z' WHERE state='retryable'",
                [],
            )
            .unwrap();
    }

    #[allow(clippy::unwrap_used)]
    fn state_of(outbox: &OutboxStore, operation: &OutboxOperation) -> agentpalace_storage::OutboxState {
        let current = outbox.get_operation(&operation.operation_id).unwrap().unwrap();
        if let Some(error) = &current.last_error {
            eprintln!("{}: {error}", current.operation_id);
        }
        current.state
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn correction_waits_for_a_queued_add_of_a_later_target() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let first = hub_drawer(&remote, "the deploy runs every tuesday at noon").await;
        let late = "drawer_wing_corr_facts_00000000000000000000000000000001";
        let record_id = "corr_0000000000000000000000000000000a";
        let replacement = "drawer_wing_corr_facts_0000000000000000000000000000000b";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        // The correction was queued before the add of its second target reached the hub, and
        // its ordering key (its first target) does not order it after that add.
        let corr = queue(
            &outbox,
            "drawer_correction:a",
            "drawer_correction",
            record_id,
            &first,
            correction(record_id, &[&first, late], "the deploy runs on wednesdays", replacement),
        );
        let add = queue(
            &outbox,
            "drawer-add:late",
            "drawer_added",
            late,
            late,
            ReplicationMutation::DrawerAdd {
                request: add_request("the deploy needs two approvals", Some(late)),
            },
        );
        let metrics = PhaseMeter::default();

        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let waiting = outbox.get_operation(&corr.operation_id).unwrap().unwrap();
        assert_eq!(waiting.state, OutboxState::Retryable, "{waiting:?}");
        assert!(waiting.last_error.as_deref().unwrap_or_default().contains(late), "{waiting:?}");
        assert!(remote.get_drawer(replacement).await.is_err(), "nothing was stored on the hub");

        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, add.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &add), OutboxState::Replicated);

        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);
        let held = remote.get_drawer(late).await.unwrap();
        assert_eq!(held["head_correction_id"], record_id, "{held}");
        let replacement_drawer = remote.get_drawer(replacement).await.unwrap();
        assert_eq!(replacement_drawer["introduced_by"]["correction_id"], record_id, "{replacement_drawer}");
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn correction_of_a_replacement_waits_for_the_correction_creating_it() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let original = hub_drawer(&remote, "the release train leaves on fridays").await;
        let first_id = "corr_000000000000000000000000000000c1";
        let first_replacement = "drawer_wing_corr_facts_000000000000000000000000000000a1";
        let second_id = "corr_000000000000000000000000000000c2";
        let second_replacement = "drawer_wing_corr_facts_000000000000000000000000000000a2";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        // The correction of the replacement is claimed before the correction that creates the
        // replacement (they have different ordering keys).
        let second = queue(
            &outbox,
            "drawer_correction:c2",
            "drawer_correction",
            second_id,
            first_replacement,
            correction(second_id, &[first_replacement], "the release train leaves on mondays", second_replacement),
        );
        let first = queue(
            &outbox,
            "drawer_correction:c1",
            "drawer_correction",
            first_id,
            &original,
            correction(first_id, &[&original], "the release train leaves on thursdays", first_replacement),
        );
        let metrics = PhaseMeter::default();

        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, second.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &second), OutboxState::Retryable);

        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, first.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &first), OutboxState::Replicated);

        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, second.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &second), OutboxState::Replicated);
        let middle = remote.get_drawer(first_replacement).await.unwrap();
        assert_eq!(middle["introduced_by"]["correction_id"], first_id, "{middle}");
        assert_eq!(middle["head_correction_id"], second_id, "{middle}");
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn correction_of_a_target_that_never_arrives_is_a_dead_letter() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let present = hub_drawer(&remote, "the office closes at six").await;
        let absent = "drawer_wing_corr_facts_000000000000000000000000000000ff";
        let record_id = "corr_000000000000000000000000000000dd";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let corr = queue(
            &outbox,
            "drawer_correction:dd",
            "drawer_correction",
            record_id,
            &present,
            correction(
                record_id,
                &[&present, absent],
                "the office closes at seven",
                "drawer_wing_corr_facts_000000000000000000000000000000ee",
            ),
        );
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, claimed, &PhaseMeter::default(), LOCAL_PALACE).await;
        let failed = outbox.get_operation(&corr.operation_id).unwrap().unwrap();
        assert_eq!(failed.state, OutboxState::Failed, "{failed:?}");
        assert!(failed.last_error.as_deref().unwrap_or_default().contains(absent), "{failed:?}");
        assert!(
            outbox
                .list_failed(10)
                .unwrap()
                .iter()
                .any(|operation| operation.operation_id == corr.operation_id),
            "the dead letter is listed with the terminal failures status reports"
        );
        assert!(claim_one(&outbox, "hub").unwrap().is_none());
        let untouched = remote.get_drawer(&present).await.unwrap();
        assert!(untouched["corrections"].as_array().is_none_or(Vec::is_empty), "{untouched}");
        handle.abort();
    }

    // ─── Replicated drawer moves (issue #88) ─────────────────────────────────────

    fn drawer_move(drawer_id: &str, wing: &str, room: &str) -> ReplicationMutation {
        ReplicationMutation::DrawerMove {
            request: DrawerMoveRequest {
                drawer_id: drawer_id.into(),
                wing: wing.into(),
                room: Some(room.into()),
                moved_by: Some("tester".into()),
                operation_id: None,
            },
        }
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_move_queued_behind_an_undelivered_add_lands_in_the_new_wing() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let id = "drawer_wing_corr_facts_000000000000000000000000000000a8";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        // The add names the old wing, as the local add staged it; the move follows it in the
        // drawer's ordering group.
        let add = queue(
            &outbox,
            "drawer-add:a8",
            "drawer_added",
            id,
            id,
            ReplicationMutation::DrawerAdd { request: add_request("the standup moved to ten", Some(id)) },
        );
        let moved = queue(&outbox, "drawer-move:a8", "drawer_move", id, id, drawer_move(id, "wing_moved", "archive"));
        let metrics = PhaseMeter::default();

        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, add.operation_id, "the add is delivered first");
        assert!(claim_one(&outbox, "hub").unwrap().is_none(), "the move waits behind its add");
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &add), OutboxState::Replicated);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &moved), OutboxState::Replicated);

        let held = remote.get_drawer(id).await.unwrap();
        assert_eq!((held["wing"].as_str(), held["room"].as_str()), (Some("wing_moved"), Some("archive")), "{held}");
        // Delivered again (a lost acknowledgement), the hub replays its stored answer.
        deliver(&remote, &moved, LOCAL_PALACE).await.unwrap();
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_move_waits_while_a_queued_add_creating_its_drawer_is_undelivered() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let id = "drawer_wing_corr_facts_000000000000000000000000000000b8";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        // Different ordering keys, so the move is claimed before the add that creates its drawer.
        let moved = queue(&outbox, "drawer-move:b8", "drawer_move", id, "elsewhere", drawer_move(id, "wing_moved", "facts"));
        let add = queue(
            &outbox,
            "drawer-add:b8",
            "drawer_added",
            id,
            id,
            ReplicationMutation::DrawerAdd { request: add_request("the retro is on thursdays", Some(id)) },
        );
        let metrics = PhaseMeter::default();

        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let waiting = outbox.get_operation(&moved.operation_id).unwrap().unwrap();
        assert_eq!(waiting.state, OutboxState::Retryable, "{waiting:?}");
        assert!(waiting.last_error.as_deref().unwrap_or_default().contains(id), "{waiting:?}");

        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, add.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &moved), OutboxState::Replicated);
        assert_eq!(remote.get_drawer(id).await.unwrap()["wing"], "wing_moved");
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_move_whose_drawer_never_arrives_or_is_refused_is_a_dead_letter() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let metrics = PhaseMeter::default();

        // Nothing queued creates the drawer: permanent.
        let absent = "drawer_wing_corr_facts_000000000000000000000000000000c8";
        let lost = queue(&outbox, "drawer-move:c8", "drawer_move", absent, absent, drawer_move(absent, "wing_moved", "facts"));
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let failed = outbox.get_operation(&lost.operation_id).unwrap().unwrap();
        assert_eq!(failed.state, OutboxState::Failed, "{failed:?}");
        assert!(failed.last_error.as_deref().unwrap_or_default().contains(absent), "{failed:?}");
        assert!(outbox.list_failed(10).unwrap().iter().any(|operation| operation.operation_id == lost.operation_id));

        // The remote copy was corrected directly: `drawer_in_correction` is permanent too, and
        // the remote copy stays where it is.
        let held = hub_drawer(&remote, "the demo is on the first friday").await;
        let corrected = remote
            .correct_drawer(DrawerCorrectionRequest {
                reason: "no demo this month".into(),
                kind: Some("retracted".into()),
                targets: vec![held.clone()],
                ..DrawerCorrectionRequest::default()
            })
            .await
            .unwrap();
        assert_eq!(corrected["success"], true, "{corrected}");
        let refused = queue(&outbox, "drawer-move:d8", "drawer_move", &held, &held, drawer_move(&held, "wing_moved", "facts"));
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let failed = outbox.get_operation(&refused.operation_id).unwrap().unwrap();
        assert_eq!(failed.state, OutboxState::Failed, "{failed:?}");
        assert!(failed.last_error.as_deref().unwrap_or_default().contains("drawer_in_correction"), "{failed:?}");
        assert_eq!(remote.get_drawer(&held).await.unwrap()["wing"], "wing_corr");
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_move_claimed_before_its_queued_withdrawal_waits_and_lands_after_it() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let target = hub_drawer(&remote, "the all-hands is on mondays").await;
        let record_id = "corr_000000000000000000000000000000e1";
        let withdrawal_id = "corr_000000000000000000000000000000e2";
        let replacement = "drawer_wing_corr_facts_000000000000000000000000000000e1";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let metrics = PhaseMeter::default();

        // The correction reached the hub.
        let corr = queue(
            &outbox,
            "drawer_correction:e1",
            "drawer_correction",
            record_id,
            &target,
            correction(record_id, &[&target], "the all-hands is on tuesdays", replacement),
        );
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);

        // Locally the correction was withdrawn (queued under its first target), then its former
        // replacement was moved (queued under the replacement's ID).
        let withdrawal = queue(
            &outbox,
            "drawer_correction:e2",
            "drawer_correction",
            withdrawal_id,
            &target,
            ReplicationMutation::DrawerCorrection {
                request: DrawerCorrectionRequest {
                    action: Some("withdraw".into()),
                    reason: "it was mondays after all".into(),
                    correction_id: Some(record_id.into()),
                    wing: Some("wing_corr".into()),
                    added_by: Some("tester".into()),
                    record_id: Some(withdrawal_id.into()),
                    ..DrawerCorrectionRequest::default()
                },
            },
        );
        let moved = queue(
            &outbox,
            "drawer-move:e1",
            "drawer_move",
            replacement,
            replacement,
            drawer_move(replacement, "wing_moved", "facts"),
        );

        // The withdrawal's first attempt hits a transient error.
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, withdrawal.operation_id);
        let later = OffsetDateTime::now_utc() + time::Duration::hours(1);
        assert!(matches!(
            outbox.schedule_retry(&claimed.operation_id, WORKER_ID, claimed.revision, "transient", later).unwrap(),
            RevisionedWrite::Applied(_)
        ));

        // So the move is delivered first; the hub still holds the drawer in the correction.
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let waiting = outbox.get_operation(&moved.operation_id).unwrap().unwrap();
        assert_eq!(waiting.state, OutboxState::Retryable, "{waiting:?}");
        assert!(waiting.last_error.as_deref().unwrap_or_default().contains(replacement), "{waiting:?}");
        assert_eq!(remote.get_drawer(replacement).await.unwrap()["wing"], "wing_corr");

        // The withdrawal lands, then the retried move does.
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, withdrawal.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &withdrawal), OutboxState::Replicated);
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &moved), OutboxState::Replicated);
        assert_eq!(remote.get_drawer(replacement).await.unwrap()["wing"], "wing_moved");
        handle.abort();
    }

    /// File a drawer on the hub in `wing` and return its ID.
    #[allow(clippy::unwrap_used)]
    async fn hub_drawer_in(remote: &dyn RemoteApi, wing: &str, content: &str) -> String {
        let mut request = add_request(content, None);
        request.wing = wing.into();
        let response = remote.add_drawer(request).await.unwrap();
        assert!(response.success);
        response.drawer_id.unwrap()
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_correction_claimed_before_the_move_of_its_target_waits_and_lands_after_it() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let first = hub_drawer(&remote, "the cafeteria opens at eight").await;
        let moved_in = hub_drawer_in(&remote, "wing_elsewhere", "the cafeteria closes at three").await;
        let record_id = "corr_000000000000000000000000000000f1";
        let replacement = "drawer_wing_corr_facts_000000000000000000000000000000f1";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let metrics = PhaseMeter::default();

        // Locally the second drawer was moved into the first one's wing (queued under its own
        // ID), then both were corrected together (queued under the first target).
        let moved = queue(
            &outbox,
            "drawer-move:f1",
            "drawer_move",
            &moved_in,
            &moved_in,
            drawer_move(&moved_in, "wing_corr", "facts"),
        );
        let corr = queue(
            &outbox,
            "drawer_correction:f1",
            "drawer_correction",
            record_id,
            &first,
            correction(record_id, &[&first, &moved_in], "the cafeteria opens at nine", replacement),
        );

        // The move's first attempt hits a transient error, so the correction is delivered first.
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        let later = OffsetDateTime::now_utc() + time::Duration::hours(1);
        assert!(matches!(
            outbox.schedule_retry(&claimed.operation_id, WORKER_ID, claimed.revision, "transient", later).unwrap(),
            RevisionedWrite::Applied(_)
        ));
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let waiting = outbox.get_operation(&corr.operation_id).unwrap().unwrap();
        assert_eq!(waiting.state, OutboxState::Retryable, "{waiting:?}");
        assert!(waiting.last_error.as_deref().unwrap_or_default().contains(&moved_in), "{waiting:?}");
        assert!(remote.get_drawer(replacement).await.is_err(), "nothing was stored on the hub");

        // The move lands, then the retried correction does.
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &moved), OutboxState::Replicated);
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);
        assert_eq!(remote.get_drawer(&moved_in).await.unwrap()["head_correction_id"], record_id);
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_correction_waits_unsent_for_an_earlier_room_move_of_its_target() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let first = hub_drawer(&remote, "the library opens at nine").await;
        let shelved = hub_drawer(&remote, "the library closes at five").await;
        let record_id = "corr_000000000000000000000000000000f3";
        let replacement = "drawer_wing_corr_facts_000000000000000000000000000000f3";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let metrics = PhaseMeter::default();

        // Locally the second drawer moved to another room of the same wing (queued under its
        // own ID), then both drawers were corrected together (queued under the first target).
        let moved = queue(
            &outbox,
            "drawer-move:f3",
            "drawer_move",
            &shelved,
            &shelved,
            drawer_move(&shelved, "wing_corr", "archive"),
        );
        let corr = queue(
            &outbox,
            "drawer_correction:f3",
            "drawer_correction",
            record_id,
            &first,
            correction(record_id, &[&first, &shelved], "the library opens at ten", replacement),
        );

        // The move's first attempt hits a transient error; the correction is claimed next and
        // held back without being sent.
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        let later = OffsetDateTime::now_utc() + time::Duration::hours(1);
        assert!(matches!(
            outbox.schedule_retry(&claimed.operation_id, WORKER_ID, claimed.revision, "transient", later).unwrap(),
            RevisionedWrite::Applied(_)
        ));
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let waiting = outbox.get_operation(&corr.operation_id).unwrap().unwrap();
        assert_eq!(waiting.state, OutboxState::Retryable, "{waiting:?}");
        assert!(waiting.last_error.as_deref().unwrap_or_default().contains(&shelved), "{waiting:?}");
        assert!(remote.get_drawer(replacement).await.is_err(), "the correction was not sent");
        assert!(remote.get_drawer(&shelved).await.unwrap()["head_correction_id"].is_null());

        // The move lands, then the correction; both palaces agree on the room.
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, moved.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &moved), OutboxState::Replicated);
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);
        let held = remote.get_drawer(&shelved).await.unwrap();
        assert_eq!((held["wing"].as_str(), held["room"].as_str()), (Some("wing_corr"), Some("archive")), "{held}");
        assert_eq!(held["head_correction_id"], record_id, "{held}");
        handle.abort();
    }

    /// [`correction`] expecting `head` as the head of `target`.
    fn correction_expecting(
        record_id: &str,
        targets: &[&str],
        content: &str,
        replacement: &str,
        (target, head): (&str, &str),
    ) -> ReplicationMutation {
        let mut mutation = correction(record_id, targets, content, replacement);
        if let ReplicationMutation::DrawerCorrection { request } = &mut mutation {
            request.expected_heads.insert(target.to_owned(), head.to_owned());
        }
        mutation
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_correction_waits_unsent_for_an_earlier_correction_of_its_target() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let first = hub_drawer(&remote, "the print room opens at eight").await;
        let second = hub_drawer(&remote, "the print room closes at four").await;
        let earlier_id = "corr_000000000000000000000000000000a5";
        let later_id = "corr_000000000000000000000000000000a6";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let metrics = PhaseMeter::default();

        // Locally C corrected [first, second] (queued under the first), then D corrected the
        // second alone, expecting C as its head (queued under the second).
        let earlier = queue(
            &outbox,
            "drawer_correction:a5",
            "drawer_correction",
            earlier_id,
            &first,
            correction(
                earlier_id,
                &[&first, &second],
                "the print room opens at nine",
                "drawer_wing_corr_facts_000000000000000000000000000000a5",
            ),
        );
        let later = queue(
            &outbox,
            "drawer_correction:a6",
            "drawer_correction",
            later_id,
            &second,
            correction_expecting(
                later_id,
                &[&second],
                "the print room closes at five",
                "drawer_wing_corr_facts_000000000000000000000000000000a6",
                (&second, earlier_id),
            ),
        );

        // C's first attempt hits a transient error; D is claimed next and held back unsent.
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, earlier.operation_id);
        let later_time = OffsetDateTime::now_utc() + time::Duration::hours(1);
        assert!(matches!(
            outbox.schedule_retry(&claimed.operation_id, WORKER_ID, claimed.revision, "transient", later_time).unwrap(),
            RevisionedWrite::Applied(_)
        ));
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, later.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        let waiting = outbox.get_operation(&later.operation_id).unwrap().unwrap();
        assert_eq!(waiting.state, OutboxState::Retryable, "{waiting:?}");
        assert!(waiting.last_error.as_deref().unwrap_or_default().contains(&second), "{waiting:?}");
        assert!(remote.get_drawer(&second).await.unwrap()["head_correction_id"].is_null(), "nothing was sent");

        // C lands, then D; the hub's history for the second drawer is C then D.
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, earlier.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &earlier), OutboxState::Replicated);
        make_retries_due(&path);
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, later.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &later), OutboxState::Replicated);
        let held = remote.get_drawer(&second).await.unwrap();
        assert_eq!(held["head_correction_id"], later_id, "{held}");
        let history = held["corrections"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["correction_id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(history, [earlier_id, later_id], "{held}");
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_correction_with_no_earlier_correction_of_its_targets_is_sent_at_once() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let elsewhere = hub_drawer(&remote, "the mail room opens at seven").await;
        let target = hub_drawer(&remote, "the mail room closes at three").await;
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let metrics = PhaseMeter::default();
        // An earlier, undelivered correction of another drawer does not hold this one back.
        let unrelated = queue(
            &outbox,
            "drawer_correction:a7",
            "drawer_correction",
            "corr_000000000000000000000000000000a7",
            &elsewhere,
            correction(
                "corr_000000000000000000000000000000a7",
                &[&elsewhere],
                "the mail room opens at eight",
                "drawer_wing_corr_facts_000000000000000000000000000000a7",
            ),
        );
        let corr = queue(
            &outbox,
            "drawer_correction:a8",
            "drawer_correction",
            "corr_000000000000000000000000000000a8",
            &target,
            correction(
                "corr_000000000000000000000000000000a8",
                &[&target],
                "the mail room closes at four",
                "drawer_wing_corr_facts_000000000000000000000000000000a8",
            ),
        );
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, unrelated.operation_id);
        let later = OffsetDateTime::now_utc() + time::Duration::hours(1);
        assert!(matches!(
            outbox.schedule_retry(&claimed.operation_id, WORKER_ID, claimed.revision, "transient", later).unwrap(),
            RevisionedWrite::Applied(_)
        ));
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_move_queued_after_a_correction_does_not_hold_it_back() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let first = hub_drawer(&remote, "the gym opens at six").await;
        let second = hub_drawer(&remote, "the gym closes at ten").await;
        let record_id = "corr_000000000000000000000000000000f4";
        let withdrawal_id = "corr_000000000000000000000000000000f5";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let metrics = PhaseMeter::default();

        // Locally: correct [first, second], withdraw it, then move the second drawer.
        let corr = queue(
            &outbox,
            "drawer_correction:f4",
            "drawer_correction",
            record_id,
            &first,
            correction(
                record_id,
                &[&first, &second],
                "the gym opens at seven",
                "drawer_wing_corr_facts_000000000000000000000000000000f4",
            ),
        );
        let withdrawal = queue(
            &outbox,
            "drawer_correction:f5",
            "drawer_correction",
            withdrawal_id,
            &first,
            ReplicationMutation::DrawerCorrection {
                request: DrawerCorrectionRequest {
                    action: Some("withdraw".into()),
                    reason: "it was six after all".into(),
                    correction_id: Some(record_id.into()),
                    wing: Some("wing_corr".into()),
                    added_by: Some("tester".into()),
                    record_id: Some(withdrawal_id.into()),
                    ..DrawerCorrectionRequest::default()
                },
            },
        );
        let moved = queue(
            &outbox,
            "drawer-move:f4",
            "drawer_move",
            &second,
            &second,
            drawer_move(&second, "wing_corr", "archive"),
        );

        // The correction is sent at once, though a move of its target is queued (later).
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        assert_eq!(claimed.operation_id, corr.operation_id);
        deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);
        for expected in [&withdrawal, &moved] {
            let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
            assert_eq!(claimed.operation_id, expected.operation_id);
            deliver_claimed(&outbox, &remote, claimed, &metrics, LOCAL_PALACE).await;
            assert_eq!(state_of(&outbox, expected), OutboxState::Replicated);
        }
        assert_eq!(remote.get_drawer(&second).await.unwrap()["room"], "archive");
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_correction_of_targets_in_two_wings_with_no_queued_move_is_a_dead_letter() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let first = hub_drawer(&remote, "the shuttle leaves at five").await;
        let other = hub_drawer_in(&remote, "wing_elsewhere", "the shuttle returns at seven").await;
        let record_id = "corr_000000000000000000000000000000f2";
        let path = directory.path().join("outbox.sqlite3");
        let outbox = OutboxStore::new(&path);
        outbox.ensure_schema().unwrap();
        let corr = queue(
            &outbox,
            "drawer_correction:f2",
            "drawer_correction",
            record_id,
            &first,
            correction(
                record_id,
                &[&first, &other],
                "the shuttle leaves at six",
                "drawer_wing_corr_facts_000000000000000000000000000000f2",
            ),
        );
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, claimed, &PhaseMeter::default(), LOCAL_PALACE).await;
        let failed = outbox.get_operation(&corr.operation_id).unwrap().unwrap();
        assert_eq!(failed.state, OutboxState::Failed, "{failed:?}");
        assert!(failed.last_error.as_deref().unwrap_or_default().contains("target_in_another_wing"), "{failed:?}");
        handle.abort();
    }

    // ─── Replica origin (issue #212) ─────────────────────────────────────────────

    /// The first-filing palace the hub recorded for `drawer_id`, if any.
    #[allow(clippy::unwrap_used)]
    async fn recorded_origin(remote: &dyn RemoteApi, drawer_id: &str) -> Option<String> {
        let held = remote.get_drawer(drawer_id).await.unwrap();
        held["provenance"]["federated_original"]["origin"]["origin_id"].as_str().map(str::to_owned)
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_drawer_add_queued_before_the_member_existed_is_delivered_with_it() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let outbox = OutboxStore::new(directory.path().join("outbox.sqlite3"));
        outbox.ensure_schema().unwrap();
        let drawer_id = "drawer_wing_corr_facts_000000000000000000000000000000c1";
        // The payload exactly as an older build queued it: no `origin_palace_id` member.
        let payload = serde_json::json!({
            "kind": "drawer_add",
            "request": {
                "wing": "wing_corr", "room": "facts", "content": "the canteen opens at eleven",
                "added_by": "seed", "drawer_id": drawer_id, "allow_near_duplicate": true
            }
        });
        assert!(!payload.to_string().contains("origin_palace_id"));
        let operation = outbox
            .enqueue(&agentpalace_storage::NewOutboxOperation {
                created_by: OUTBOX_ACTOR.into(),
                idempotency_key: "drawer-add:old".into(),
                mutation_kind: "drawer_added".into(),
                entity_id: drawer_id.into(),
                destination_remote: "hub".into(),
                ordering_key: drawer_id.into(),
                payload,
                max_attempts: OUTBOX_MAX_ATTEMPTS,
            })
            .unwrap();
        outbox.activate(&operation.operation_id, operation.revision).unwrap();
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, claimed, &PhaseMeter::default(), LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &operation), OutboxState::Replicated);
        assert_eq!(recorded_origin(&remote, drawer_id).await.as_deref(), Some(LOCAL_PALACE));
        handle.abort();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_replicated_correction_records_its_replacement_origin() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let target = hub_drawer(&remote, "the parking garage closes at ten").await;
        let record_id = "corr_000000000000000000000000000000c2";
        let replacement = "drawer_wing_corr_facts_000000000000000000000000000000c2";
        let outbox = OutboxStore::new(directory.path().join("outbox.sqlite3"));
        outbox.ensure_schema().unwrap();
        let corr = queue(
            &outbox,
            "drawer_correction:c2",
            "drawer_correction",
            record_id,
            &target,
            correction(record_id, &[&target], "the parking garage closes at eleven", replacement),
        );
        let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
        deliver_claimed(&outbox, &remote, claimed, &PhaseMeter::default(), LOCAL_PALACE).await;
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);
        assert_eq!(recorded_origin(&remote, replacement).await.as_deref(), Some(LOCAL_PALACE));
        // The target was filed on the hub directly and keeps the hub as its origin.
        assert_eq!(recorded_origin(&remote, &target).await, None);
        handle.abort();
    }

    /// When the local drawers of [`local_drawers`] were filed: well before any delivery.
    const FIRST_FILED: &str = "2026-11-20T06:00:00Z";

    /// A local drawer store holding `ids`, each filed at [`FIRST_FILED`].
    #[allow(clippy::unwrap_used)]
    async fn local_drawers(directory: &std::path::Path, ids: &[&str]) -> LanceDrawerStore {
        use agentpalace_core::{DrawerRecord, EmbeddingProfile, RoomId, WingId};
        let profile = EmbeddingProfile::Balanced;
        let store = LanceDrawerStore::new(directory.join("local_lance"), profile);
        store.ensure_schema().await.unwrap();
        let records = ids
            .iter()
            .map(|id| DrawerRecord {
                id: DrawerId::new(*id).unwrap(),
                wing: WingId::new("wing_corr").unwrap(),
                room: RoomId::new("facts").unwrap(),
                hall: None,
                date: None,
                source_file: String::new(),
                chunk_index: 0,
                ingest_mode: "mcp".to_owned(),
                extract_mode: None,
                added_by: "seed".to_owned(),
                filed_at: time::macros::datetime!(2026-11-20 06:00:00 UTC),
                importance: None,
                emotional_weight: None,
                weight: None,
                content: format!("held locally as {id}"),
                content_hash: format!("hash-{id}"),
                embedding: vec![0.25; profile.metadata().dimensions],
                locator: None,
                view_metadata: None,
                provenance: None,
            })
            .collect::<Vec<_>>();
        store.put_drawers(&records, agentpalace_storage::DuplicateStrategy::Error).await.unwrap();
        store
    }

    /// The first filing time the hub reports for `drawer_id` (`content_origin.filed_at` of a
    /// search hit: `GET /v1/drawers/{id}` answers in the older shape, which has no such member).
    #[allow(clippy::unwrap_used)]
    async fn reported_first_filing(remote: &dyn RemoteApi, drawer_id: &str) -> Option<String> {
        let found = remote
            .search_drawers(agentpalace_federation::DrawerSearchRequest {
                query: "what the hub holds".into(),
                wing: Some("wing_corr".into()),
                room: None,
                view: None,
                limit: Some(50),
                prefer: None,
            })
            .await
            .unwrap();
        let hit = found
            .results
            .iter()
            .find(|hit| hit.drawer_id == drawer_id)
            .unwrap_or_else(|| panic!("`{drawer_id}` is not among the hub's hits: {found:?}"));
        let provenance = hit.provenance.as_ref().expect("a 0.3 hub reports provenance");
        assert_eq!(provenance["content_origin"]["palace_id"], LOCAL_PALACE, "{provenance}");
        provenance["content_origin"]["filed_at"].as_str().map(str::to_owned)
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_replica_is_delivered_with_the_time_this_palace_first_filed_it() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (remote, handle) = correction_hub(directory.path()).await;
        let target = hub_drawer(&remote, "the gym opens at six").await;
        let added = "drawer_wing_corr_facts_000000000000000000000000000000d1";
        let gone = "drawer_wing_corr_facts_000000000000000000000000000000d2";
        let record_id = "corr_000000000000000000000000000000d3";
        let replacement = "drawer_wing_corr_facts_000000000000000000000000000000d3";
        // `gone` was deleted here before its replica was delivered.
        let drawers = local_drawers(directory.path(), &[added, replacement]).await;
        let local = LocalPalace { palace_id: LOCAL_PALACE, drawers: Some(&drawers) };
        let outbox = OutboxStore::new(directory.path().join("outbox.sqlite3"));
        outbox.ensure_schema().unwrap();
        let queued = [
            queue(
                &outbox,
                "drawer-add:d1",
                "drawer_added",
                added,
                added,
                ReplicationMutation::DrawerAdd {
                    request: add_request("the pool is cleaned on fridays", Some(added)),
                },
            ),
            queue(
                &outbox,
                "drawer-add:d2",
                "drawer_added",
                gone,
                gone,
                ReplicationMutation::DrawerAdd {
                    request: add_request("the sauna is closed in august", Some(gone)),
                },
            ),
            queue(
                &outbox,
                "drawer_correction:d3",
                "drawer_correction",
                record_id,
                &target,
                correction(record_id, &[&target], "the gym opens at seven", replacement),
            ),
        ];
        // The queued payload carries no time: it is read when the replica is delivered.
        for operation in &queued {
            assert!(!operation.payload.to_string().contains("origin_filed_at"), "{operation:?}");
        }
        for _ in 0..queued.len() {
            let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
            deliver_claimed(&outbox, &remote, claimed, &PhaseMeter::default(), local).await;
        }
        for operation in &queued {
            assert_eq!(state_of(&outbox, operation), OutboxState::Replicated);
        }
        assert_eq!(reported_first_filing(&remote, added).await.as_deref(), Some(FIRST_FILED));
        assert_eq!(reported_first_filing(&remote, replacement).await.as_deref(), Some(FIRST_FILED));
        // A drawer no longer held here is still delivered, with its origin and without a time.
        assert_eq!(reported_first_filing(&remote, gone).await, None);
        handle.abort();
    }

    /// A real hub seen through a client that hides `replica_origin_v1`, as an older hub would,
    /// and records every add and correction request it is asked to send.
    struct OlderHub {
        inner: agentpalace_remote::RemoteClient,
        sent: std::sync::Mutex<Vec<Value>>,
    }

    impl OlderHub {
        #[allow(clippy::unwrap_used)]
        fn record(&self, request: &impl Serialize) {
            self.sent.lock().unwrap().push(serde_json::to_value(request).unwrap());
        }
    }

    #[async_trait::async_trait]
    impl RemoteApi for OlderHub {
        async fn info(&self) -> agentpalace_remote::Result<agentpalace_federation::InfoResponse> {
            let mut info = self.inner.info().await?;
            info.capabilities
                .retain(|value| value != agentpalace_federation::REPLICA_ORIGIN_V1_CAPABILITY);
            Ok(info)
        }
        async fn search_drawers(
            &self,
            req: agentpalace_federation::DrawerSearchRequest,
        ) -> agentpalace_remote::Result<agentpalace_federation::DrawerSearchResponse> {
            self.inner.search_drawers(req).await
        }
        async fn check_duplicate(
            &self,
            req: agentpalace_federation::CheckDuplicateRequest,
        ) -> agentpalace_remote::Result<agentpalace_federation::CheckDuplicateResponse> {
            self.inner.check_duplicate(req).await
        }
        async fn add_drawer(
            &self,
            req: AddDrawerRequest,
        ) -> agentpalace_remote::Result<agentpalace_federation::AddDrawerResponse> {
            self.record(&req);
            self.inner.add_drawer(req).await
        }
        async fn list_drawers(
            &self,
            query: agentpalace_federation::ListDrawersQuery,
        ) -> agentpalace_remote::Result<agentpalace_federation::ListDrawersResponse> {
            self.inner.list_drawers(query).await
        }
        async fn get_drawer(&self, drawer_id: &str) -> agentpalace_remote::Result<Value> {
            self.inner.get_drawer(drawer_id).await
        }
        async fn delete_drawer(&self, drawer_id: &str) -> agentpalace_remote::Result<()> {
            self.inner.delete_drawer(drawer_id).await
        }
        async fn correct_drawer(
            &self,
            req: DrawerCorrectionRequest,
        ) -> agentpalace_remote::Result<Value> {
            self.record(&req);
            self.inner.correct_drawer(req).await
        }
        async fn kg_query(
            &self,
            req: agentpalace_federation::KgQueryRequest,
        ) -> agentpalace_remote::Result<Value> {
            self.inner.kg_query(req).await
        }
        async fn kg_add_fact(&self, req: KgAddFactRequest) -> agentpalace_remote::Result<Value> {
            self.inner.kg_add_fact(req).await
        }
        async fn kg_invalidate(&self, req: KgInvalidateRequest) -> agentpalace_remote::Result<Value> {
            self.inner.kg_invalidate(req).await
        }
        async fn kg_timeline(&self, entity: Option<&str>) -> agentpalace_remote::Result<Value> {
            self.inner.kg_timeline(entity).await
        }
        async fn kg_stats(&self) -> agentpalace_remote::Result<Value> {
            self.inner.kg_stats().await
        }
        async fn taxonomy(&self) -> agentpalace_remote::Result<Value> {
            self.inner.taxonomy().await
        }
        async fn wings(&self) -> agentpalace_remote::Result<Value> {
            self.inner.wings().await
        }
        async fn rooms(&self, wing: Option<&str>) -> agentpalace_remote::Result<Value> {
            self.inner.rooms(wing).await
        }
        async fn changes(
            &self,
            query: agentpalace_federation::ChangesQuery,
        ) -> agentpalace_remote::Result<agentpalace_federation::ChangesResponse> {
            self.inner.changes(query).await
        }
        async fn ingest_batch(
            &self,
            req: agentpalace_federation::IngestBatchRequest,
        ) -> agentpalace_remote::Result<agentpalace_federation::IngestBatchResponse> {
            self.inner.ingest_batch(req).await
        }
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_hub_without_the_capability_still_receives_replicas_without_the_member() {
        use agentpalace_storage::OutboxState;
        let directory = tempfile::tempdir().unwrap();
        let (client, handle) = correction_hub(directory.path()).await;
        let older = OlderHub { inner: client, sent: std::sync::Mutex::new(Vec::new()) };
        let target = hub_drawer(&older.inner, "the lift is serviced on mondays").await;
        let added = "drawer_wing_corr_facts_000000000000000000000000000000c3";
        let record_id = "corr_000000000000000000000000000000c3";
        let replacement = "drawer_wing_corr_facts_000000000000000000000000000000c4";
        // Both drawers are held here, so only the missing capability keeps their time back.
        let drawers = local_drawers(directory.path(), &[added, replacement]).await;
        let local = LocalPalace { palace_id: LOCAL_PALACE, drawers: Some(&drawers) };
        let outbox = OutboxStore::new(directory.path().join("outbox.sqlite3"));
        outbox.ensure_schema().unwrap();
        let add = queue(
            &outbox,
            "drawer-add:c3",
            "drawer_added",
            added,
            added,
            ReplicationMutation::DrawerAdd {
                request: add_request("the boiler is checked every spring", Some(added)),
            },
        );
        let corr = queue(
            &outbox,
            "drawer_correction:c3",
            "drawer_correction",
            record_id,
            &target,
            correction(record_id, &[&target], "the lift is serviced on tuesdays", replacement),
        );
        for _ in 0..2 {
            let claimed = claim_one(&outbox, "hub").unwrap().unwrap();
            deliver_claimed(&outbox, &older, claimed, &PhaseMeter::default(), local).await;
        }
        assert_eq!(state_of(&outbox, &add), OutboxState::Replicated);
        assert_eq!(state_of(&outbox, &corr), OutboxState::Replicated);
        let sent = older.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent.iter().all(|request| request.get("origin_palace_id").is_none()), "{sent:?}");
        assert!(sent.iter().all(|request| request.get("origin_filed_at").is_none()), "{sent:?}");
        // The hub received both and, without the member, records itself as the origin.
        assert_eq!(recorded_origin(&older, added).await, None);
        assert_eq!(recorded_origin(&older, replacement).await, None);
        handle.abort();
    }
}
