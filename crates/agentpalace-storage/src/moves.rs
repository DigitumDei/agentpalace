//! Moving one drawer to another wing or room (issue #88).
//!
//! A move rewrites the drawer's `wing` and `room` columns and nothing else, in one LanceDB
//! write ([`DrawerStore::replace_drawer`], an update-only merge that commits as one table
//! version), so the drawer is in exactly one wing at every moment. The drawer keeps its ID: a
//! drawer ID is opaque, and the wing and room spelled inside a generated ID are where the drawer
//! was first filed, not where it is now. Content, content hash, embedding, `filed_at`,
//! `added_by`, stored provenance and every other column are written back unchanged; nothing is
//! re-embedded.
//!
//! After the write, two `drawer_moved` change events are appended in one SQLite transaction:
//! one in the old wing and room (`direction: "out"`), one in the new (`direction: "in"`). Each
//! carries only its own side's wing and room, so a reader whose token is scoped to one wing
//! does not learn the other wing's name from the change feed. A move made through a federation
//! server also records who made it under `by` in both events. A crash between the LanceDB write
//! and that transaction leaves a moved drawer with no events.
//!
//! Moves on one engine are serialized. A caller that authorized a move against the drawer's
//! current wing passes that wing as `expected_wing` (and the room it read as `expected_room`,
//! when the room matters too); the move then happens only if the drawer is still there,
//! checked both before the write and by the write itself.
//!
//! Only authored drawers move. Diary entries (their summary rows are tied to the entry) and
//! mined or source-backed drawers (the next mining run would recreate them in their old place)
//! are refused, as is a drawer that is a target or the replacement of a pending or live
//! correction (committed correction records store their wing and room and never change).

use agentpalace_core::{
    DIARY_ROOM, DrawerId, DrawerRecord, RoomId, SHARED_AGENT_DIARY_WING, WingId,
};
use rusqlite::{OptionalExtension, TransactionBehavior};
use serde_json::json;
use time::{Duration, OffsetDateTime};

use crate::engine::StorageEngine;
use crate::error::Result;
use crate::sqlite::{ChangeEvent, append_event_in};
use crate::types::DrawerStore;

/// Change-log event type appended, twice, when a drawer moves.
pub const EVENT_DRAWER_MOVED: &str = "drawer_moved";

/// `DrawerRecord::ingest_mode` values that may move: authored drawers, filed locally
/// (`mcp`) or by a federation client (`federation_write`). Diary (`diary`) and every mined or
/// imported mode are refused.
pub const MOVABLE_INGEST_MODES: &[&str] = &["mcp", "federation_write"];

/// How long the event transaction waits for the SQLite write lock before failing.
const WRITE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(5_000);

/// Input to [`StorageEngine::move_drawer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerMove {
    /// The drawer to move.
    pub drawer_id: DrawerId,
    /// The destination wing.
    pub wing: WingId,
    /// The destination room; `None` keeps the drawer's room.
    pub room: Option<RoomId>,
    /// Caller-asserted label recorded as the actor of the change events.
    pub moved_by: String,
    /// Who moved it, when more is known than `moved_by`: a move through a federation server
    /// records the authenticated owner, the token as credential and the asserted agent here
    /// (the `by` shape of a correction). Added to both events' details as `by`; `None` leaves
    /// the details as `wing`, `room` and `direction` only.
    pub by: Option<serde_json::Value>,
    /// Precondition: move only if the drawer is still in this wing. A caller that authorized
    /// the move against the drawer's wing (the federation server) passes that wing, so a drawer
    /// moved elsewhere since is answered [`MoveRejection::NotFound`] and left where it is.
    /// `None` (local moves) checks nothing.
    pub expected_wing: Option<WingId>,
    /// Precondition, with `expected_wing` only: move only if the drawer is also still in this
    /// room. A `write: both` move passes the place it read and queued for the remote, so a
    /// drawer whose room changed since (another process's move) is answered
    /// [`MoveRejection::NotFound`] and left where it is. Ignored when `expected_wing` is `None`.
    pub expected_room: Option<RoomId>,
}

/// Why a drawer is not movable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotMovableReason {
    /// A diary entry: diary ingest mode, the diary room, or the shared agent diary wing.
    Diary,
    /// Mined, imported, locator-backed or carrying repository view metadata.
    SourceBacked,
}

impl NotMovableReason {
    /// Stable wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Diary => "diary",
            Self::SourceBacked => "source_backed",
        }
    }
}

/// An expected refusal of [`StorageEngine::move_drawer`]. Nothing is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveRejection {
    /// No such drawer in this palace, or it vanished before the write.
    NotFound,
    /// The drawer is a diary entry or a mined or source-backed drawer.
    NotMovable {
        /// Which rule refused it.
        reason: NotMovableReason,
        /// The drawer's stored ingest mode.
        ingest_mode: String,
    },
    /// The drawer is a target or the replacement of a pending correction, or of a committed
    /// correction that is not withdrawn.
    InCorrection {
        /// That correction.
        correction_id: String,
    },
    /// The destination is the diary room or the shared agent diary wing, which hold diary
    /// entries only.
    DiaryDestination,
}

/// Outcome of [`StorageEngine::move_drawer`].
#[derive(Debug, Clone, PartialEq)]
pub enum MoveDrawerOutcome {
    /// The drawer moved.
    Moved {
        /// Where it was.
        from_wing: WingId,
        /// Where it was.
        from_room: RoomId,
        /// Where it is now.
        wing: WingId,
        /// Where it is now.
        room: RoomId,
        /// Set when the drawer moved but its change events could not be recorded.
        event_error: Option<String>,
    },
    /// The drawer was already in the requested wing and room; nothing was written.
    Unchanged {
        /// Its wing.
        wing: WingId,
        /// Its room.
        room: RoomId,
    },
    /// Refused; nothing was written.
    Rejected(MoveRejection),
}

/// Whether `drawer` is a diary entry, by the rules the diary tools and federation routing use.
fn is_diary_entry(drawer: &DrawerRecord) -> bool {
    drawer.ingest_mode == "diary"
        || drawer.room.as_str() == DIARY_ROOM
        || drawer.wing.as_str() == SHARED_AGENT_DIARY_WING
}

/// Why `drawer` cannot move, if it cannot. The source-backed rule is the correction code's
/// mined-target rule (anything outside the authored modes) plus any locator or view metadata.
pub fn not_movable_reason(drawer: &DrawerRecord) -> Option<NotMovableReason> {
    if is_diary_entry(drawer) {
        Some(NotMovableReason::Diary)
    } else if !MOVABLE_INGEST_MODES.contains(&drawer.ingest_mode.as_str())
        || drawer.locator.is_some()
        || drawer.view_metadata.is_some()
    {
        Some(NotMovableReason::SourceBacked)
    } else {
        None
    }
}

impl StorageEngine {
    /// Move one drawer to another wing and/or room.
    ///
    /// Order: read the drawer in every view (missing: [`MoveRejection::NotFound`]); refuse a
    /// diary or source-backed drawer, then a diary destination, then a drawer held by a
    /// pending or live correction; a drawer already in the requested place is
    /// [`MoveDrawerOutcome::Unchanged`]; otherwise the row is written back with only `wing` and
    /// `room` changed, in one table version. A row that vanished before the write is
    /// [`MoveRejection::NotFound`] and nothing is inserted. The two `drawer_moved` events are
    /// then appended in one transaction; if that fails the move stands and the error is
    /// returned in [`MoveDrawerOutcome::Moved::event_error`].
    ///
    /// Moves on one engine are serialized, so the read, the checks and the write are one
    /// decision against other moves. With [`DrawerMove::expected_wing`] set, a drawer not in
    /// that wing (or not in [`DrawerMove::expected_room`], when given) is
    /// [`MoveRejection::NotFound`], and the write itself is conditional on the stored wing
    /// (and room), so even a writer outside this engine cannot slip a move in between.
    ///
    /// The correction check and the write are not one transaction: a correction begun between
    /// them is not seen.
    pub async fn move_drawer(&self, request: &DrawerMove) -> Result<MoveDrawerOutcome> {
        let _serialized = self.move_lock.lock().await;
        let Some(current) = self.drawer_store().get_drawer(&request.drawer_id).await? else {
            return Ok(MoveDrawerOutcome::Rejected(MoveRejection::NotFound));
        };
        if let Some(expected) = &request.expected_wing {
            let room_differs =
                request.expected_room.as_ref().is_some_and(|room| *room != current.room);
            if *expected != current.wing || room_differs {
                return Ok(MoveDrawerOutcome::Rejected(MoveRejection::NotFound));
            }
        }
        let wing = request.wing.clone();
        let room = request.room.clone().unwrap_or_else(|| current.room.clone());
        if let Some(reason) = not_movable_reason(&current) {
            return Ok(MoveDrawerOutcome::Rejected(MoveRejection::NotMovable {
                reason,
                ingest_mode: current.ingest_mode,
            }));
        }
        if wing.as_str() == SHARED_AGENT_DIARY_WING || room.as_str() == DIARY_ROOM {
            return Ok(MoveDrawerOutcome::Rejected(MoveRejection::DiaryDestination));
        }
        if let Some(correction_id) = self.correction_holding(&current.id)? {
            return Ok(MoveDrawerOutcome::Rejected(MoveRejection::InCorrection { correction_id }));
        }
        if current.wing == wing && current.room == room {
            return Ok(MoveDrawerOutcome::Unchanged { wing, room });
        }

        let from_wing = current.wing.clone();
        let from_room = current.room.clone();
        let mut moved = current;
        moved.wing = wing.clone();
        moved.room = room.clone();
        self.signal_activity();
        let written = match &request.expected_wing {
            Some(expected) => {
                self.drawer_store()
                    .replace_drawer_in_place(&moved, expected, request.expected_room.as_ref())
                    .await?
            }
            None => self.drawer_store().replace_drawer(&moved).await?,
        };
        if !written {
            return Ok(MoveDrawerOutcome::Rejected(MoveRejection::NotFound));
        }

        let event_error = self
            .append_move_events(
                &moved.id,
                (&request.moved_by, request.by.as_ref()),
                (&from_wing, &from_room),
                (&wing, &room),
            )
            .err()
            .map(|error| error.to_string());
        Ok(MoveDrawerOutcome::Moved { from_wing, from_room, wing, room, event_error })
    }

    /// The pending correction, or committed and unwithdrawn correction, that names `drawer_id`
    /// as a target or as its replacement, if any.
    fn correction_holding(&self, drawer_id: &DrawerId) -> Result<Option<String>> {
        let connection = self.operational_store().open_connection()?;
        let correction_id = connection
            .query_row(
                "SELECT c.correction_id FROM drawer_corrections c
                 WHERE c.action = 'correct'
                   AND (c.state = 'pending'
                        OR (c.state = 'committed' AND NOT EXISTS (
                            SELECT 1 FROM drawer_corrections w
                            WHERE w.withdraws_id = c.correction_id AND w.state = 'committed')))
                   AND (c.replacement_id = ?1 OR EXISTS (
                        SELECT 1 FROM drawer_correction_targets t
                        WHERE t.correction_id = c.correction_id AND t.target_id = ?1))
                 ORDER BY c.created_at ASC, c.correction_id ASC
                 LIMIT 1",
                [drawer_id.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(correction_id)
    }

    /// Append the `out` and `in` events of one move in one transaction.
    fn append_move_events(
        &self,
        drawer_id: &DrawerId,
        (moved_by, by): (&str, Option<&serde_json::Value>),
        from: (&WingId, &RoomId),
        to: (&WingId, &RoomId),
    ) -> Result<()> {
        let now = OffsetDateTime::now_utc();
        let event = |direction: &str, (wing, room): (&WingId, &RoomId), occurred_at| {
            let mut details =
                json!({"wing": wing.as_str(), "room": room.as_str(), "direction": direction});
            if let Some(by) = by {
                details["by"] = by.clone();
            }
            ChangeEvent {
                event_type: EVENT_DRAWER_MOVED.to_owned(),
                occurred_at,
                entity_id: drawer_id.as_str().to_owned(),
                actor: Some(moved_by.to_owned()),
                details_json: Some(details.to_string()),
            }
        };
        let mut connection = self.operational_store().open_connection()?;
        connection.busy_timeout(WRITE_BUSY_TIMEOUT)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A change ID is the event time plus the entity, so the two events of one move need
        // distinct times; `in` is stamped one nanosecond after `out`.
        append_event_in(&transaction, &event("out", from, now), None)?;
        append_event_in(&transaction, &event("in", to, now + Duration::nanoseconds(1)), None)?;
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::Value;
    use tempfile::{TempDir, tempdir};
    use time::macros::datetime;

    use super::*;
    use crate::corrections::{
        BeginCorrection, CompleteCorrection, CorrectionActor, CorrectionKind, NewCorrection,
        NewWithdrawal, ProposedReplacement, WithdrawCorrection,
    };
    use crate::sqlite::ChangeLogStore;
    use crate::types::{DrawerFilter, DuplicateStrategy, IngestCommitRequest};
    use agentpalace_core::{
        AgentAttribution, EmbeddingProfile, OwnerIdentity, PersistedProvenance, SourceLocator,
    };

    fn did(id: &str) -> DrawerId {
        DrawerId::new(id).unwrap()
    }

    fn wing(name: &str) -> WingId {
        WingId::new(name).unwrap()
    }

    fn room(name: &str) -> RoomId {
        RoomId::new(name).unwrap()
    }

    fn drawer(id: &str, wing_name: &str, room_name: &str, ingest_mode: &str) -> DrawerRecord {
        let dimensions = EmbeddingProfile::Balanced.metadata().dimensions;
        let filed_at = datetime!(2026-11-01 09:30:00.123456 UTC);
        DrawerRecord {
            id: did(id),
            wing: wing(wing_name),
            room: room(room_name),
            hall: Some("hall_facts".to_owned()),
            date: None,
            source_file: "notes.md".to_owned(),
            chunk_index: 0,
            ingest_mode: ingest_mode.to_owned(),
            extract_mode: None,
            added_by: "filer".to_owned(),
            filed_at,
            importance: Some(0.5),
            emotional_weight: None,
            weight: None,
            content: format!("body of {id}"),
            content_hash: format!("hash-{id}"),
            embedding: (0..dimensions).map(|index| index as f32 / dimensions as f32).collect(),
            locator: None,
            view_metadata: None,
            provenance: Some(
                PersistedProvenance::local_write("palace-test", "filer", None, &[], filed_at)
                    .unwrap(),
            ),
        }
    }

    async fn open() -> (TempDir, StorageEngine) {
        let tempdir = tempdir().unwrap();
        let engine = StorageEngine::open(tempdir.path(), EmbeddingProfile::Balanced).await.unwrap();
        (tempdir, engine)
    }

    async fn file(engine: &StorageEngine, record: &DrawerRecord) {
        engine
            .commit_ingest(IngestCommitRequest {
                ingest_kind: "mcp_write".to_owned(),
                source_key: format!("mcp:{}", record.id),
                source_file: record.source_file.clone(),
                content_hash: record.content_hash.clone(),
                drawers: vec![record.clone()],
                duplicate_strategy: DuplicateStrategy::Error,
            })
            .await
            .unwrap();
    }

    fn request(id: &str, wing_name: &str, room_name: Option<&str>) -> DrawerMove {
        DrawerMove {
            drawer_id: did(id),
            wing: wing(wing_name),
            room: room_name.map(room),
            moved_by: "mover".to_owned(),
            by: None,
            expected_wing: None,
            expected_room: None,
        }
    }

    async fn stored(engine: &StorageEngine, id: &str) -> DrawerRecord {
        engine.drawer_store().get_drawer(&did(id)).await.unwrap().unwrap()
    }

    fn move_events(engine: &StorageEngine) -> Vec<(String, Value)> {
        engine
            .operational_store()
            .get_recent_changes(100)
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == EVENT_DRAWER_MOVED)
            .map(|event| {
                assert_eq!(event.actor.as_deref(), Some("mover"));
                (event.entity_id, serde_json::from_str(event.details_json.as_deref().unwrap()).unwrap())
            })
            .collect()
    }

    fn actor() -> CorrectionActor {
        CorrectionActor {
            owner: OwnerIdentity::Local,
            agent: Some(AgentAttribution::caller_asserted("tester").unwrap()),
            credential: None,
        }
    }

    fn correction(targets: &[&str], replacement: Option<&DrawerRecord>, op: &str) -> NewCorrection {
        NewCorrection {
            kind: if replacement.is_some() { CorrectionKind::Corrected } else { CorrectionKind::Retracted },
            wing: wing("wing_alpha"),
            targets: targets.iter().map(|id| did(id)).collect(),
            expected_heads: BTreeMap::new(),
            replacement: replacement.map(|drawer| ProposedReplacement {
                drawer_id: drawer.id.clone(),
                room: drawer.room.clone(),
                content_hash: drawer.content_hash.clone(),
            }),
            reason: "wrong".to_owned(),
            valid_to: None,
            actor: actor(),
            operation_id: op.to_owned(),
            correction_id: None,
        }
    }

    async fn begin(engine: &StorageEngine, request: &NewCorrection) -> String {
        match engine.begin_correction(request).await.unwrap() {
            BeginCorrection::Fresh(record) => record.correction_id,
            other => panic!("expected Fresh, got {other:?}"),
        }
    }

    async fn commit_correction(
        engine: &StorageEngine,
        request: &NewCorrection,
        replacement: Option<&DrawerRecord>,
    ) -> String {
        let correction_id = begin(engine, request).await;
        let ingest = replacement.map(|drawer| IngestCommitRequest {
            ingest_kind: "mcp_write".to_owned(),
            source_key: format!("mcp:{}", drawer.id),
            source_file: drawer.source_file.clone(),
            content_hash: drawer.content_hash.clone(),
            drawers: vec![drawer.clone()],
            duplicate_strategy: DuplicateStrategy::Error,
        });
        match engine.complete_correction(&correction_id, ingest).await.unwrap() {
            CompleteCorrection::Committed(record) => record.correction_id,
            other => panic!("expected Committed, got {other:?}"),
        }
    }

    fn rejection(outcome: MoveDrawerOutcome) -> MoveRejection {
        match outcome {
            MoveDrawerOutcome::Rejected(rejection) => rejection,
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_move_changes_only_wing_and_room_in_one_version_and_records_two_events() {
        let (_dir, engine) = open().await;
        let original = drawer("drawer_wing_alpha_notes_1", "wing_alpha", "notes", "mcp");
        file(&engine, &original).await;
        let before = stored(&engine, "drawer_wing_alpha_notes_1").await;
        let version = engine.drawer_store().table_version().await.unwrap();

        let outcome = engine
            .move_drawer(&request("drawer_wing_alpha_notes_1", "wing_beta", Some("archive")))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            MoveDrawerOutcome::Moved {
                from_wing: wing("wing_alpha"),
                from_room: room("notes"),
                wing: wing("wing_beta"),
                room: room("archive"),
                event_error: None,
            }
        );
        assert_eq!(engine.drawer_store().table_version().await.unwrap(), version + 1);

        let after = stored(&engine, "drawer_wing_alpha_notes_1").await;
        let mut expected = before.clone();
        expected.wing = wing("wing_beta");
        expected.room = room("archive");
        assert_eq!(after, expected, "only wing and room change");
        let all = engine
            .drawer_store()
            .list_drawers(&DrawerFilter { include_all_views: true, ..DrawerFilter::default() })
            .await
            .unwrap();
        assert_eq!(all.len(), 1, "the row is updated in place, not copied");

        let events = move_events(&engine);
        assert_eq!(events.len(), 2, "{events:?}");
        let out = events.iter().find(|(_, details)| details["direction"] == "out").unwrap();
        let into = events.iter().find(|(_, details)| details["direction"] == "in").unwrap();
        assert_eq!(out.0, "drawer_wing_alpha_notes_1");
        assert_eq!(into.0, "drawer_wing_alpha_notes_1");
        assert_eq!(out.1, json!({"wing": "wing_alpha", "room": "notes", "direction": "out"}));
        assert_eq!(into.1, json!({"wing": "wing_beta", "room": "archive", "direction": "in"}));
    }

    /// A row a newer build wrote can carry top-level provenance members this build does not
    /// know. The row is read, not refused, and a rewrite of the row (here a move) writes
    /// those members back unchanged.
    #[tokio::test]
    async fn unknown_provenance_members_survive_a_read_and_a_move() {
        let (_dir, engine) = open().await;
        let mut record = drawer("drawer_newer", "wing_alpha", "notes", "mcp");
        let mut provenance = serde_json::to_value(record.provenance.as_ref().unwrap()).unwrap();
        let derived = json!([{"palace_id": "palace-test", "drawer_id": "drawer_a", "relation": "cites"}]);
        provenance["derived_from"] = derived.clone();
        record.provenance = Some(serde_json::from_value(provenance.clone()).unwrap());
        file(&engine, &record).await;

        let read = stored(&engine, "drawer_newer").await;
        assert_eq!(serde_json::to_value(read.provenance.as_ref().unwrap()).unwrap(), provenance);

        engine.move_drawer(&request("drawer_newer", "wing_beta", None)).await.unwrap();
        let moved = stored(&engine, "drawer_newer").await;
        assert_eq!(moved.wing, wing("wing_beta"));
        let kept = moved.provenance.as_ref().unwrap().unknown_members();
        assert_eq!(kept.get("derived_from"), Some(&derived), "{kept:?}");
        assert_eq!(serde_json::to_value(moved.provenance.as_ref().unwrap()).unwrap(), provenance);
    }

    #[tokio::test]
    async fn a_known_actor_is_recorded_as_by_on_both_events() {
        let (_dir, engine) = open().await;
        file(&engine, &drawer("drawer_by", "wing_alpha", "notes", "mcp")).await;
        let by = json!({"owner": {"status": "unknown"}, "credential": {"name": "token-a"}, "agent": null});
        let mut move_request = request("drawer_by", "wing_beta", None);
        move_request.by = Some(by.clone());
        engine.move_drawer(&move_request).await.unwrap();
        let events = move_events(&engine);
        assert_eq!(events.len(), 2, "{events:?}");
        for (_, details) in &events {
            assert_eq!(details["by"], by, "{details}");
        }
    }

    #[tokio::test]
    async fn an_expected_wing_that_no_longer_holds_the_drawer_changes_nothing() {
        let (_dir, engine) = open().await;
        file(&engine, &drawer("drawer_p", "wing_gamma", "notes", "mcp")).await;
        let before = stored(&engine, "drawer_p").await;
        let version = engine.drawer_store().table_version().await.unwrap();

        // The caller authorized against wing_alpha, but the drawer is now in wing_gamma.
        let mut move_request = request("drawer_p", "wing_beta", Some("archive"));
        move_request.expected_wing = Some(wing("wing_alpha"));
        assert_eq!(rejection(engine.move_drawer(&move_request).await.unwrap()), MoveRejection::NotFound);
        assert_eq!(stored(&engine, "drawer_p").await, before);
        assert_eq!(engine.drawer_store().table_version().await.unwrap(), version);
        assert!(move_events(&engine).is_empty());

        // The conditional write alone refuses too, for a writer that skipped the read.
        let mut moved = before.clone();
        moved.wing = wing("wing_beta");
        // (LanceDB may still commit an empty version here; the row is what matters.)
        assert!(!engine.drawer_store().replace_drawer_in_place(&moved, &wing("wing_alpha"), None).await.unwrap());
        assert_eq!(stored(&engine, "drawer_p").await, before);

        // The right expected wing moves it.
        move_request.expected_wing = Some(wing("wing_gamma"));
        let outcome = engine.move_drawer(&move_request).await.unwrap();
        assert!(matches!(outcome, MoveDrawerOutcome::Moved { .. }), "{outcome:?}");
        assert_eq!(stored(&engine, "drawer_p").await.wing, wing("wing_beta"));
    }

    #[tokio::test]
    async fn an_expected_room_that_no_longer_holds_the_drawer_changes_nothing() {
        let (_dir, engine) = open().await;
        file(&engine, &drawer("drawer_q", "wing_alpha", "shelf", "mcp")).await;
        let before = stored(&engine, "drawer_q").await;

        // The caller read room `notes`, but the drawer is now in room `shelf` of the same wing.
        let mut move_request = request("drawer_q", "wing_alpha", Some("archive"));
        move_request.expected_wing = Some(wing("wing_alpha"));
        move_request.expected_room = Some(room("notes"));
        assert_eq!(rejection(engine.move_drawer(&move_request).await.unwrap()), MoveRejection::NotFound);
        assert_eq!(stored(&engine, "drawer_q").await, before);
        assert!(move_events(&engine).is_empty());

        // The conditional write alone refuses too, for a writer that skipped the read.
        let mut moved = before.clone();
        moved.room = room("archive");
        let refused = engine
            .drawer_store()
            .replace_drawer_in_place(&moved, &wing("wing_alpha"), Some(&room("notes")))
            .await
            .unwrap();
        assert!(!refused);
        assert_eq!(stored(&engine, "drawer_q").await, before);

        // The right place moves it.
        move_request.expected_room = Some(room("shelf"));
        let outcome = engine.move_drawer(&move_request).await.unwrap();
        assert!(matches!(outcome, MoveDrawerOutcome::Moved { .. }), "{outcome:?}");
        assert_eq!(stored(&engine, "drawer_q").await.room, room("archive"));
    }

    #[tokio::test]
    async fn room_only_moves_omitted_rooms_and_no_op_moves() {
        let (_dir, engine) = open().await;
        file(&engine, &drawer("drawer_a", "wing_alpha", "notes", "mcp")).await;

        // Another room in the same wing.
        let outcome = engine.move_drawer(&request("drawer_a", "wing_alpha", Some("ideas"))).await.unwrap();
        assert!(matches!(outcome, MoveDrawerOutcome::Moved { .. }), "{outcome:?}");
        assert_eq!(stored(&engine, "drawer_a").await.room, room("ideas"));

        // `room` omitted keeps the room.
        let outcome = engine.move_drawer(&request("drawer_a", "wing_beta", None)).await.unwrap();
        assert!(matches!(outcome, MoveDrawerOutcome::Moved { .. }), "{outcome:?}");
        let after = stored(&engine, "drawer_a").await;
        assert_eq!((after.wing, after.room), (wing("wing_beta"), room("ideas")));
        assert_eq!(move_events(&engine).len(), 4);

        // Already there: nothing written, no events.
        let version = engine.drawer_store().table_version().await.unwrap();
        for room_name in [None, Some("ideas")] {
            let outcome =
                engine.move_drawer(&request("drawer_a", "wing_beta", room_name)).await.unwrap();
            assert_eq!(
                outcome,
                MoveDrawerOutcome::Unchanged { wing: wing("wing_beta"), room: room("ideas") }
            );
        }
        assert_eq!(engine.drawer_store().table_version().await.unwrap(), version);
        assert_eq!(move_events(&engine).len(), 4);
    }

    #[tokio::test]
    async fn missing_diary_and_source_backed_drawers_are_refused_and_nothing_is_written() {
        let (_dir, engine) = open().await;
        assert_eq!(
            rejection(engine.move_drawer(&request("drawer_none", "wing_beta", None)).await.unwrap()),
            MoveRejection::NotFound
        );

        let diary_mode = drawer("diary_mode", "wing_alpha", "journal", "diary");
        let diary_room = drawer("diary_room", "wing_alpha", DIARY_ROOM, "mcp");
        let diary_wing = drawer("diary_wing", SHARED_AGENT_DIARY_WING, "notes", "mcp");
        let mined = drawer("mined", "wing_alpha", "notes", "projects");
        let mut located = drawer("located", "wing_alpha", "notes", "mcp");
        located.locator = Some(SourceLocator {
            byte_start: 0,
            byte_end: 4,
            line_start: 1,
            line_end: 1,
            file_hash: "h".to_owned(),
            resolve_root: "/checkout".to_owned(),
            commit_hash: None,
        });
        for record in [&diary_mode, &diary_room, &diary_wing, &mined, &located] {
            file(&engine, record).await;
        }
        let version = engine.drawer_store().table_version().await.unwrap();
        for (id, reason) in [
            ("diary_mode", NotMovableReason::Diary),
            ("diary_room", NotMovableReason::Diary),
            ("diary_wing", NotMovableReason::Diary),
            ("mined", NotMovableReason::SourceBacked),
            ("located", NotMovableReason::SourceBacked),
        ] {
            match rejection(engine.move_drawer(&request(id, "wing_beta", None)).await.unwrap()) {
                MoveRejection::NotMovable { reason: actual, .. } => assert_eq!(actual, reason, "{id}"),
                other => panic!("{id}: expected NotMovable, got {other:?}"),
            }
        }
        // An ordinary drawer cannot be moved into the diary room or the shared diary wing.
        file(&engine, &drawer("plain", "wing_alpha", "notes", "mcp")).await;
        let version_with_plain = engine.drawer_store().table_version().await.unwrap();
        assert!(version_with_plain > version);
        for (wing_name, room_name) in [("wing_beta", Some(DIARY_ROOM)), (SHARED_AGENT_DIARY_WING, None)] {
            assert_eq!(
                rejection(engine.move_drawer(&request("plain", wing_name, room_name)).await.unwrap()),
                MoveRejection::DiaryDestination
            );
        }
        assert_eq!(engine.drawer_store().table_version().await.unwrap(), version_with_plain);
        assert!(move_events(&engine).is_empty());
    }

    #[tokio::test]
    async fn targets_and_replacements_of_pending_and_live_corrections_are_refused() {
        let (_dir, engine) = open().await;
        for id in ["target", "pending_target", "retracted"] {
            file(&engine, &drawer(id, "wing_alpha", "notes", "mcp")).await;
        }
        let replacement = drawer("replacement", "wing_alpha", "notes", "mcp");
        let committed = commit_correction(
            &engine,
            &correction(&["target"], Some(&replacement), "op-1"),
            Some(&replacement),
        )
        .await;
        let pending = begin(&engine, &correction(&["pending_target"], None, "op-2")).await;
        let retraction = commit_correction(&engine, &correction(&["retracted"], None, "op-3"), None).await;

        for (id, expected) in [
            ("target", &committed),
            ("replacement", &committed),
            ("pending_target", &pending),
            ("retracted", &retraction),
        ] {
            assert_eq!(
                rejection(engine.move_drawer(&request(id, "wing_beta", None)).await.unwrap()),
                MoveRejection::InCorrection { correction_id: expected.clone() },
                "{id}"
            );
        }

        // Withdrawn: both the target and the replacement move again.
        match engine
            .withdraw_correction(&NewWithdrawal {
                correction_id: committed.clone(),
                wing: wing("wing_alpha"),
                reason: "never mind".to_owned(),
                actor: actor(),
                operation_id: "op-4".to_owned(),
                withdrawal_id: None,
            })
            .await
            .unwrap()
        {
            WithdrawCorrection::Committed(_) => {}
            other => panic!("expected Committed, got {other:?}"),
        }
        for id in ["target", "replacement"] {
            let outcome = engine.move_drawer(&request(id, "wing_beta", None)).await.unwrap();
            assert!(matches!(outcome, MoveDrawerOutcome::Moved { .. }), "{id}: {outcome:?}");
        }
    }

    #[tokio::test]
    async fn a_moved_drawer_survives_reconcile_in_its_new_wing() {
        let (dir, engine) = open().await;
        file(&engine, &drawer("drawer_r", "wing_alpha", "notes", "mcp")).await;
        engine.move_drawer(&request("drawer_r", "wing_beta", None)).await.unwrap();
        engine.reconcile().await.unwrap();
        drop(engine);
        // Opening reconciles again.
        let engine = StorageEngine::open(dir.path(), EmbeddingProfile::Balanced).await.unwrap();
        assert_eq!(stored(&engine, "drawer_r").await.wing, wing("wing_beta"));
        let alpha = engine
            .drawer_store()
            .list_drawers(&DrawerFilter { wing: Some(wing("wing_alpha")), ..DrawerFilter::default() })
            .await
            .unwrap();
        assert!(alpha.is_empty());
    }
}
