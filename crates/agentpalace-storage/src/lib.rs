//! Storage layer for AgentPalace Rust crates.

mod coordination;
mod corrections;
mod delegation;
mod engine;
mod error;
mod lance;
mod maintenance;
mod moves;
mod outbox;
mod receipt;
mod replicated_ingest;
mod skills;
mod sqlite;
mod types;

pub use coordination::{
    Artifact, CoordinationCursor, CoordinationEvent, CoordinationEventPage, CoordinationStore,
    CoordinationVisibility, EXECUTOR_AFFINITY_CONFLICT, INVALID_TRANSITION_PREFIX, ImportedTask,
    InboxPage, LEASE_DURATION_OUT_OF_RANGE, LEASE_HAS_EXPIRED, LEASE_HELD_BY_ANOTHER_WORKER,
    MAX_PAYLOAD_BYTES, Message, NOT_FOUND_SUFFIX, NewArtifact, NewMessage, NewTask, NewTaskResult,
    ONLY_LEASE_OWNER_MAY_RENEW, ONLY_OWNER_MAY_TRANSITION, ONLY_RECIPIENT_MAY_ACKNOWLEDGE,
    TASK_HAS_EXPIRED, TASK_LIST_MAX_LIMIT, TASK_LIST_PAGE_BYTES, TASK_LIST_TITLE_BYTES,
    TERMINAL_TASK_CANNOT_BE_CLAIMED, Task, TaskListFilter, TaskListItem, TaskListPage, TaskResult,
    TaskState, UNSCOPED_WING,
};
pub use corrections::{
    BeginCorrection, CORRECTABLE_INGEST_MODES, CompleteCorrection, CorrectionAction,
    CorrectionActor, CorrectionChain, CorrectionChainEnd, CorrectionHead, CorrectionHistory,
    CorrectionKind, CorrectionLink, CorrectionRecord, CorrectionRejection, CorrectionState,
    CorrectionTarget, DERIVED_OPERATION_ID_PREFIX, DrawerCorrectionStore, EVENT_DRAWER_CORRECTED,
    EVENT_DRAWER_CORRECTION_WITHDRAWN, HeadMismatch, MAX_CORRECTION_CHAIN_STEPS,
    MAX_CORRECTION_OPERATION_ID_BYTES, MAX_CORRECTION_REASON_BYTES, MAX_CORRECTION_TARGETS,
    NewCorrection, NewWithdrawal, NotCorrectableTarget, ProposedReplacement, TargetWing,
    WithdrawCorrection, correction_idempotency_scope, derived_correction_operation_id,
    derived_withdrawal_operation_id, is_valid_correction_id,
};
pub use delegation::{
    Checkpoint, CheckpointType, DelegationStore, NewCheckpoint, NewSpan, Span, SpanStatus,
    StopReason, Trace, TraceNode,
};
pub use engine::StorageEngine;
pub use error::{Result, StorageError};
pub use lance::{FragmentStats, LanceDrawerStore, OptimizeMetrics, PruneMetrics, VectorIndexStats};
pub use maintenance::{
    MaintenanceAbortReason, MaintenanceOutcome, MaintenanceRunStatus, MaintenanceRunSummary,
    MaintenanceSettings, MaintenanceSkipReason, MaintenanceTier, MaintenanceTierResult,
};
pub use moves::{
    DrawerMove, EVENT_DRAWER_MOVED, MOVABLE_INGEST_MODES, MoveDrawerOutcome, MoveRejection,
    NotMovableReason, not_movable_reason,
};
pub use outbox::{
    NewOutboxOperation, OUTBOX_CANCELLABLE_STATE_REQUIRED, OUTBOX_LEASE_DURATION_OUT_OF_RANGE,
    OUTBOX_LEASE_HAS_EXPIRED, OUTBOX_LEASE_HELD_BY_ANOTHER_WORKER, OUTBOX_ONLY_LEASE_OWNER,
    OUTBOX_ONLY_STAGED_MAY_ACTIVATE, OUTBOX_OPERATION_NOT_ACTIVATED,
    OUTBOX_OPERATION_NOT_IN_FLIGHT, OUTBOX_OPERATION_TERMINAL, OUTBOX_PREDECESSOR_IN_FLIGHT,
    OUTBOX_RETRY_NOT_DUE, OutboxBacklog, OutboxOperation, OutboxState, OutboxStore,
};
pub use receipt::{
    MutationReceipt, MutationReceiptStore, NewReceipt, RECEIPT_KIND_DRAWER_ADD,
    RECEIPT_KIND_DRAWER_DELETE, RECEIPT_KIND_DRAWER_MOVE, RECEIPT_KIND_KG_ADD,
    RECEIPT_KIND_KG_INVALIDATE, ReceiptOutcome, ReceiptKey, ReceiptState,
};
pub use replicated_ingest::ReplicatedSource;
pub use skills::{
    NewSkill, NewSkillOutcome, Skill, SkillOutcome, SkillOutcomeResult, SkillReview, SkillScope,
    SkillStatus, SkillStore,
};
pub use sqlite::{
    ChangeCursor, ChangeEvent, ChangeLogStore, ChangePage, DiaryStore, EntityRegistryStore,
    GraphStore, IngestManifestStore, KnowledgeGraphStore, MaintenanceLeaseStore, SelfModelStore,
    PALACE_ID_CONFIG_KEY, SqliteOperationalStore, ToolStateStore,
};
pub use types::{
    AgentLineageRecord, ConfigEntry, DrawerFilter, DrawerMatch, DrawerStore, DuplicateStrategy,
    EntityRecord, GraphDocument, IngestCommitRequest, IngestFileRecord, IngestManifestEntry,
    IngestRun, IngestRunStatus, KnowledgeGraphFact, LineageMigrationRecord,
    PROVISIONAL_OBSERVATION_TTL, RetryableRun, RevisionedWrite, RoomGraphRow, SearchRequest,
    SelfObservationRecord, SelfObservationScope,
    SelfObservationStatus, StorageLayout, ToolStateEntry,
};

pub use agentpalace_core as core;
