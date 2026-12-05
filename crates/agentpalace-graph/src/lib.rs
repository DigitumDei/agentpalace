#![allow(missing_docs)]

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use aho_corasick::AhoCorasick;
use agentpalace_core::{
    DrawerId, DrawerRecord, PersistedProvenance, ProvenanceResponse,
    is_repository_mined_ingest_mode,
};
use agentpalace_storage::{
    DrawerFilter, DrawerStore, EntityRecord, EntityRegistryStore, GraphDocument, GraphStore,
    KnowledgeGraphFact, KnowledgeGraphStore, RoomGraphRow, ToolStateStore,
    core::AgentPalaceError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::{Date, OffsetDateTime};

pub use agentpalace_core as core;
pub use agentpalace_storage as storage;

const REGISTRY_SCHEMA_VERSION: u32 = 1;
/// `graph_documents` key of the persisted palace graph (see [`PersistedPalaceGraph`]). The
/// key predates the snapshot format number and is kept so older documents are replaced.
pub const PALACE_GRAPH_KEY: &str = "palace_graph:v1";
const REGISTRY_MODE_CONFIG_KEY: &str = "entity_registry.mode";
const DEFAULT_ENTITY_READ_CHARS: usize = 5_000;
const PERSON_CONTEXT_PATTERNS: &[&str] = &[
    "{name} said",
    "{name} asked",
    "{name} told",
    "{name} replied",
    "{name} laughed",
    "{name} smiled",
    "{name} cried",
    "{name} felt",
    "{name} thinks",
    "{name} wants",
    "{name} loves",
    "{name} hates",
    "{name} knows",
    "{name} decided",
    "{name} pushed",
    "{name} wrote",
    "hey {name}",
    "thanks {name}",
    "hi {name}",
    "dear {name}",
];
const PROJECT_CONTEXT_PATTERNS: &[&str] = &[
    "building {name}",
    "built {name}",
    "shipping {name}",
    "shipped {name}",
    "launching {name}",
    "launched {name}",
    "deployed {name}",
    "deploying {name}",
    "the {name} architecture",
    "the {name} pipeline",
    "the {name} system",
    "the {name} repo",
    "import {name}",
    "pip install {name}",
];
const PRONOUN_PATTERNS: &[&str] =
    &[" she ", " her ", " hers ", " he ", " him ", " his ", " they ", " them ", " their "];
const COMMON_ENGLISH_WORDS: &[&str] = &[
    "ever", "grace", "will", "bill", "mark", "april", "may", "june", "joy", "hope", "faith",
    "chance", "chase", "hunter", "dash", "flash", "star", "sky", "river", "brook", "lane", "art",
    "clay", "gil", "nat", "max", "rex", "ray", "jay", "rose", "violet", "lily", "ivy", "ash",
    "reed", "sage",
];
const PERSON_DISAMBIGUATION_PATTERNS: &[&str] = &[
    "{name} said",
    "{name} told",
    "{name} asked",
    "{name} was",
    "{name} is",
    "with {name}",
    "saw {name}",
    "called {name}",
    "hey {name}",
    "thanks {name}",
    "my friend {name}",
];
const CONCEPT_DISAMBIGUATION_PATTERNS: &[&str] = &[
    "the {name} of",
    "have you {name}",
    "if you {name}",
    "{name} since",
    "{name} again",
    "not {name}",
    "{name} more",
    "would {name}",
    "could {name}",
    "will {name}",
];
const STOPWORDS: &[&str] = &[
    "the",
    "a",
    "an",
    "and",
    "or",
    "but",
    "in",
    "on",
    "at",
    "to",
    "for",
    "of",
    "with",
    "by",
    "from",
    "as",
    "is",
    "was",
    "are",
    "were",
    "be",
    "been",
    "being",
    "have",
    "has",
    "had",
    "do",
    "does",
    "did",
    "will",
    "would",
    "could",
    "should",
    "may",
    "might",
    "must",
    "shall",
    "can",
    "this",
    "that",
    "these",
    "those",
    "it",
    "its",
    "they",
    "them",
    "their",
    "we",
    "our",
    "you",
    "your",
    "i",
    "my",
    "me",
    "he",
    "she",
    "his",
    "her",
    "who",
    "what",
    "when",
    "where",
    "why",
    "how",
    "which",
    "if",
    "then",
    "so",
    "not",
    "no",
    "yes",
    "ok",
    "okay",
    "just",
    "very",
    "really",
    "also",
    "already",
    "still",
    "even",
    "only",
    "here",
    "there",
    "now",
    "too",
    "up",
    "out",
    "about",
    "like",
    "use",
    "get",
    "got",
    "make",
    "made",
    "take",
    "put",
    "come",
    "go",
    "see",
    "know",
    "think",
    "new",
    "old",
    "all",
    "any",
    "some",
    "return",
    "print",
    "def",
    "class",
    "import",
    "step",
    "usage",
    "run",
    "check",
    "find",
    "add",
    "set",
    "list",
    "args",
    "dict",
    "str",
    "int",
    "bool",
    "path",
    "file",
    "type",
    "name",
    "note",
    "example",
    "option",
    "result",
    "error",
    "warning",
    "info",
    "every",
    "each",
    "next",
    "last",
    "first",
    "second",
    "stack",
    "layer",
    "mode",
    "test",
    "stop",
    "start",
    "copy",
    "move",
    "source",
    "target",
    "output",
    "input",
    "data",
    "item",
    "key",
    "value",
    "returns",
    "raises",
    "yields",
    "self",
    "cls",
    "kwargs",
    "world",
    "well",
    "want",
    "topic",
    "choose",
    "social",
    "cars",
    "phones",
    "healthcare",
    "human",
    "humans",
    "people",
    "things",
    "something",
    "nothing",
    "everything",
    "anything",
    "someone",
    "everyone",
    "anyone",
    "way",
    "time",
    "day",
    "life",
    "place",
    "thing",
    "part",
    "kind",
    "sort",
    "case",
    "point",
    "idea",
    "fact",
    "sense",
    "question",
    "answer",
    "reason",
    "number",
    "version",
    "system",
    "hey",
    "hi",
    "hello",
    "thanks",
    "thank",
    "right",
    "let",
    "click",
    "hit",
    "press",
    "tap",
    "drag",
    "drop",
    "open",
    "close",
    "save",
    "load",
    "launch",
    "install",
    "download",
    "upload",
    "scroll",
    "select",
    "enter",
    "submit",
    "cancel",
    "confirm",
    "delete",
    "paste",
    "write",
    "read",
    "search",
    "show",
    "hide",
];

#[derive(Debug, Error)]
pub enum GraphError {
    #[error(transparent)]
    Storage(#[from] agentpalace_storage::StorageError),
    #[error(transparent)]
    Core(#[from] AgentPalaceError),
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid registry entity payload for `{entity_id}`: {source}")]
    InvalidRegistryPayload {
        entity_id: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("unknown entity `{name}`")]
    UnknownEntity { name: String },
    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, GraphError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Person,
    Project,
    Tool,
    Concept,
    Unknown,
    Uncertain,
}

impl EntityKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Project => "project",
            Self::Tool => "tool",
            Self::Concept => "concept",
            Self::Unknown => "unknown",
            Self::Uncertain => "uncertain",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub schema_version: u32,
    pub name: String,
    pub canonical_name: String,
    pub entity_type: EntityKind,
    pub source: String,
    pub contexts: Vec<String>,
    pub aliases: Vec<String>,
    pub relationship: Option<String>,
    pub confidence: u16,
    pub ambiguous: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityRegistry {
    pub mode: String,
    pub entries: Vec<RegistryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedPerson {
    pub name: String,
    pub relationship: Option<String>,
    pub context: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupResult {
    pub entity_type: EntityKind,
    pub confidence: u16,
    pub source: String,
    pub canonical_name: String,
    pub needs_disambiguation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityCandidate {
    pub name: String,
    pub entity_type: EntityKind,
    pub confidence: u16,
    pub frequency: usize,
    pub signals: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EntityDetectionReport {
    pub people: Vec<EntityCandidate>,
    pub projects: Vec<EntityCandidate>,
    pub uncertain: Vec<EntityCandidate>,
}

/// Whether a palace room was filled by repository mining or by hand (issue #132).
///
/// Ordering is significant: `Curated` sorts before `Mined`, which is how every graph listing
/// puts curated rooms first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoomOrigin {
    /// At least one drawer in the room was not written by repository mining.
    #[default]
    Curated,
    /// Every drawer in the room was written by repository mining
    /// ([`agentpalace_core::REPOSITORY_MINED_INGEST_MODES`]): a directory-room.
    Mined,
}

impl RoomOrigin {
    /// Classify a room from its drawer count and how many of those drawers were mined.
    pub fn classify(count: usize, mined_count: usize) -> Self {
        if count > 0 && mined_count == count { Self::Mined } else { Self::Curated }
    }

    /// `true` for [`RoomOrigin::Mined`].
    pub fn is_mined(self) -> bool {
        self == Self::Mined
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PalaceRoomNode {
    pub room: String,
    pub wings: Vec<String>,
    pub halls: Vec<String>,
    pub count: usize,
    pub dates: Vec<String>,
    /// Drawers in this room written by repository mining.
    #[serde(default)]
    pub mined_count: usize,
    /// `mined` when every drawer in the room is mined, otherwise `curated`.
    #[serde(default)]
    pub origin: RoomOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PalaceTunnel {
    pub room: String,
    pub wings: Vec<String>,
    pub halls: Vec<String>,
    pub count: usize,
    pub recent: Option<String>,
    #[serde(default)]
    pub origin: RoomOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PalaceTraversalStep {
    pub room: String,
    pub wings: Vec<String>,
    pub halls: Vec<String>,
    pub count: usize,
    pub hop: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connected_via: Vec<String>,
    #[serde(default)]
    pub origin: RoomOrigin,
    /// Set on the start step (hop 0) only, and only when `limit` cut steps: how many were cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PalaceGraphStats {
    pub total_rooms: usize,
    pub tunnel_rooms: usize,
    pub total_edges: usize,
    pub rooms_per_wing: BTreeMap<String, usize>,
    pub top_tunnels: Vec<PalaceTunnelSummary>,
    /// Rooms whose drawers are all mined (counted in `total_rooms`).
    #[serde(default)]
    pub mined_rooms: usize,
    /// Tunnel rooms whose drawers are all mined (counted in `tunnel_rooms`).
    #[serde(default)]
    pub mined_tunnel_rooms: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PalaceTunnelSummary {
    pub room: String,
    pub wings: Vec<String>,
    pub count: usize,
    #[serde(default)]
    pub origin: RoomOrigin,
}

/// Default number of steps `traverse_graph` returns, the start room included.
pub const DEFAULT_TRAVERSE_LIMIT: usize = 50;
/// Largest accepted traversal `limit`.
pub const MAX_TRAVERSE_LIMIT: usize = 200;
/// Number of tunnels listed in `PalaceGraphStats::top_tunnels`.
pub const TOP_TUNNELS: usize = 10;

/// Clamp a caller-supplied traversal limit to `1..=MAX_TRAVERSE_LIMIT`, defaulting to
/// [`DEFAULT_TRAVERSE_LIMIT`].
pub fn clamp_traverse_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_TRAVERSE_LIMIT).clamp(1, MAX_TRAVERSE_LIMIT)
}

/// Options for [`traverse_graph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraverseOptions {
    /// List mined rooms (after curated ones within each hop). When `false`, mined rooms are
    /// neither listed nor walked through; the start room is always listed.
    pub include_mined: bool,
    /// Maximum steps returned, the start room included. Callers should clamp it with
    /// [`clamp_traverse_limit`]; zero is treated as one.
    pub limit: usize,
}

impl Default for TraverseOptions {
    fn default() -> Self {
        Self { include_mined: true, limit: DEFAULT_TRAVERSE_LIMIT }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PalaceGraphSnapshot {
    pub nodes: BTreeMap<String, PalaceRoomNode>,
    pub tunnels: Vec<PalaceTunnel>,
    pub stats: PalaceGraphStats,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryDirection {
    Outgoing,
    Incoming,
    Both,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeQueryRow {
    pub direction: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub confidence: f32,
    pub source_closet: Option<String>,
    pub current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeTimelineRow {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeGraphStats {
    pub entities: usize,
    pub triples: usize,
    pub current_facts: usize,
    pub expired_facts: usize,
    pub relationship_types: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AddFactRequest {
    pub subject: String,
    pub subject_type: EntityKind,
    pub predicate: String,
    pub object: String,
    pub object_type: EntityKind,
    pub valid_from: Option<Date>,
    pub valid_to: Option<Date>,
    pub confidence: f32,
    pub source_drawer_id: Option<DrawerId>,
    pub source_file: Option<String>,
}

impl EntityRegistry {
    pub fn empty(mode: impl Into<String>) -> Self {
        Self { mode: mode.into(), entries: Vec::new() }
    }

    pub fn seed(
        mode: impl Into<String>,
        people: &[SeedPerson],
        projects: &[String],
        aliases: &BTreeMap<String, String>,
    ) -> Self {
        let mut entries = BTreeMap::<String, RegistryEntry>::new();
        let mut reverse_aliases = BTreeMap::<String, Vec<String>>::new();
        for (alias, canonical) in aliases {
            reverse_aliases.entry(canonical.to_ascii_lowercase()).or_default().push(alias.clone());
        }

        for person in people {
            let canonical = person.name.trim().to_owned();
            if canonical.is_empty() {
                continue;
            }
            let aliases =
                reverse_aliases.get(&canonical.to_ascii_lowercase()).cloned().unwrap_or_default();
            insert_registry_entry(
                &mut entries,
                RegistryEntry {
                    schema_version: REGISTRY_SCHEMA_VERSION,
                    name: canonical.clone(),
                    canonical_name: canonical.clone(),
                    entity_type: EntityKind::Person,
                    source: "onboarding".to_owned(),
                    contexts: vec![person.context.clone()],
                    aliases: aliases.clone(),
                    relationship: person.relationship.clone(),
                    confidence: 100,
                    ambiguous: COMMON_ENGLISH_WORDS
                        .iter()
                        .any(|word| word.eq_ignore_ascii_case(&canonical)),
                },
            );
            for alias in aliases {
                insert_registry_entry(
                    &mut entries,
                    RegistryEntry {
                        schema_version: REGISTRY_SCHEMA_VERSION,
                        name: alias.clone(),
                        canonical_name: canonical.clone(),
                        entity_type: EntityKind::Person,
                        source: "onboarding".to_owned(),
                        contexts: vec![person.context.clone()],
                        aliases: vec![canonical.clone()],
                        relationship: person.relationship.clone(),
                        confidence: 100,
                        ambiguous: COMMON_ENGLISH_WORDS
                            .iter()
                            .any(|word| word.eq_ignore_ascii_case(&alias)),
                    },
                );
            }
        }

        for project in projects {
            let name = project.trim();
            if name.is_empty() {
                continue;
            }
            insert_registry_entry(
                &mut entries,
                RegistryEntry {
                    schema_version: REGISTRY_SCHEMA_VERSION,
                    name: name.to_owned(),
                    canonical_name: name.to_owned(),
                    entity_type: EntityKind::Project,
                    source: "onboarding".to_owned(),
                    contexts: vec!["work".to_owned()],
                    aliases: Vec::new(),
                    relationship: None,
                    confidence: 100,
                    ambiguous: false,
                },
            );
        }

        Self { mode: mode.into(), entries: entries.into_values().collect() }
    }

    pub fn lookup(&self, word: &str, context: &str) -> LookupResult {
        let lower = word.to_ascii_lowercase();
        if let Some(entry) = self.entries.iter().find(|entry| {
            entry.name.eq_ignore_ascii_case(word)
                || entry.aliases.iter().any(|alias| alias.eq_ignore_ascii_case(word))
        }) {
            if entry.ambiguous {
                if let Some(result) = disambiguate(word, context, entry) {
                    return result;
                }
            }
            return LookupResult {
                entity_type: entry.entity_type.clone(),
                confidence: entry.confidence,
                source: entry.source.clone(),
                canonical_name: entry.canonical_name.clone(),
                needs_disambiguation: false,
            };
        }

        if COMMON_ENGLISH_WORDS.iter().any(|candidate| *candidate == lower) {
            return LookupResult {
                entity_type: EntityKind::Unknown,
                confidence: 0,
                source: "none".to_owned(),
                canonical_name: word.to_owned(),
                needs_disambiguation: true,
            };
        }

        LookupResult {
            entity_type: EntityKind::Unknown,
            confidence: 0,
            source: "none".to_owned(),
            canonical_name: word.to_owned(),
            needs_disambiguation: false,
        }
    }

    pub fn persist<S>(&self, store: &S, updated_at: OffsetDateTime) -> Result<()>
    where
        S: EntityRegistryStore + ToolStateStore,
    {
        for entry in &self.entries {
            let entity_id = entity_id(&entry.entity_type, &entry.name);
            store.upsert_entity(&EntityRecord {
                entity_id,
                entity_type: entry.entity_type.as_str().to_owned(),
                payload: serde_json::to_value(entry)?,
                updated_at,
            })?;
        }
        store.put_config(&agentpalace_storage::ConfigEntry {
            config_key: REGISTRY_MODE_CONFIG_KEY.to_owned(),
            config_value: self.mode.clone(),
        })?;
        Ok(())
    }

    pub fn load<S>(store: &S) -> Result<Self>
    where
        S: EntityRegistryStore + ToolStateStore,
    {
        let mut entries = Vec::new();
        for entity in store.list_entities()? {
            let entry =
                serde_json::from_value::<RegistryEntry>(entity.payload).map_err(|source| {
                    GraphError::InvalidRegistryPayload { entity_id: entity.entity_id, source }
                })?;
            entries.push(entry);
        }
        entries.sort_by(|left, right| {
            left.entity_type
                .as_str()
                .cmp(right.entity_type.as_str())
                .then(left.name.cmp(&right.name))
        });
        let mode = store
            .get_config(REGISTRY_MODE_CONFIG_KEY)?
            .map(|entry| entry.config_value)
            .unwrap_or_else(|| "personal".to_owned());
        Ok(Self { mode, entries })
    }
}

pub fn detect_entities_in_texts(texts: &[String]) -> EntityDetectionReport {
    let combined = texts.join("\n");
    let lines = combined.lines().map(str::to_owned).collect::<Vec<_>>();
    let lower_combined = format!(" {} ", combined.to_ascii_lowercase());
    let lower_lines = lines.iter().map(|line| line.to_ascii_lowercase()).collect::<Vec<_>>();
    let mut counts = BTreeMap::<String, usize>::new();

    for token in extract_candidates(&combined) {
        *counts.entry(token).or_default() += 1;
    }

    let mut people = Vec::new();
    let mut projects = Vec::new();
    let mut uncertain = Vec::new();

    for (name, frequency) in counts {
        if frequency < 3 {
            continue;
        }
        let candidate = classify_candidate(&name, frequency, &lower_combined, &lower_lines);
        match candidate.entity_type {
            EntityKind::Person => people.push(candidate),
            EntityKind::Project => projects.push(candidate),
            _ => uncertain.push(candidate),
        }
    }

    people.sort_by(|left, right| {
        right.confidence.cmp(&left.confidence).then(left.name.cmp(&right.name))
    });
    projects.sort_by(|left, right| {
        right.confidence.cmp(&left.confidence).then(left.name.cmp(&right.name))
    });
    uncertain.sort_by(|left, right| {
        right.frequency.cmp(&left.frequency).then(left.name.cmp(&right.name))
    });

    EntityDetectionReport { people, projects, uncertain }
}

pub fn detect_entities_in_files(
    paths: &[PathBuf],
    max_files: usize,
) -> Result<EntityDetectionReport> {
    let mut texts = Vec::new();
    for path in paths.iter().take(max_files) {
        texts.push(read_text_prefix(path)?);
    }
    Ok(detect_entities_in_texts(&texts))
}

/// Builds a [`PalaceGraphSnapshot`] one drawer at a time from the columns the graph needs.
///
/// Rooms are grouped by name; a room present in two or more wings is a tunnel. The `general`
/// room is skipped. A room's [`RoomOrigin`] is `mined` only when every drawer in it was written
/// by repository mining ([`agentpalace_core::is_repository_mined_ingest_mode`]).
#[derive(Debug, Default)]
pub struct PalaceGraphBuilder {
    rooms: BTreeMap<String, RoomAccumulator>,
}

impl PalaceGraphBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Account for one drawer.
    pub fn add(&mut self, row: RoomGraphRow<'_>) {
        if row.room == "general" {
            return;
        }
        if !self.rooms.contains_key(row.room) {
            self.rooms.insert(row.room.to_owned(), RoomAccumulator::default());
        }
        let Some(entry) = self.rooms.get_mut(row.room) else {
            return;
        };
        entry.count += 1;
        if is_repository_mined_ingest_mode(row.ingest_mode) {
            entry.mined_count += 1;
        }
        if !entry.wings.contains(row.wing) {
            entry.wings.insert(row.wing.to_owned());
        }
        if let Some(hall) = row.hall
            && !entry.halls.contains(hall)
        {
            entry.halls.insert(hall.to_owned());
        }
        if let Some(date) = row.date {
            entry.dates.insert(date);
        }
    }

    /// Account for one full drawer record.
    pub fn add_drawer(&mut self, drawer: &DrawerRecord) {
        self.add(RoomGraphRow {
            wing: drawer.wing.as_str(),
            room: drawer.room.as_str(),
            hall: drawer.hall.as_deref(),
            date: drawer.date,
            ingest_mode: &drawer.ingest_mode,
        });
    }

    pub fn finish(self) -> PalaceGraphSnapshot {
        let mut nodes = BTreeMap::new();
        let mut rooms_per_wing = BTreeMap::<String, usize>::new();
        let mut tunnels = Vec::new();
        let mut total_edges = 0usize;
        let mut mined_rooms = 0usize;

        for (room, data) in self.rooms {
            for wing in &data.wings {
                *rooms_per_wing.entry(wing.clone()).or_default() += 1;
            }
            let wing_count = data.wings.len();
            if wing_count >= 2 {
                // One edge per unordered wing pair per hall (or one when the room has no hall).
                let pairs = wing_count * (wing_count - 1) / 2;
                total_edges += pairs * data.halls.len().max(1);
            }
            let origin = RoomOrigin::classify(data.count, data.mined_count);
            if origin.is_mined() {
                mined_rooms += 1;
            }
            let recent_dates = data.dates.iter().rev().take(5).copied().collect::<Vec<_>>();
            let node = PalaceRoomNode {
                room: room.clone(),
                wings: data.wings.into_iter().collect(),
                halls: data.halls.into_iter().collect(),
                count: data.count,
                dates: recent_dates.into_iter().rev().map(format_date).collect(),
                mined_count: data.mined_count,
                origin,
            };
            if node.wings.len() >= 2 {
                tunnels.push(PalaceTunnel {
                    room: room.clone(),
                    wings: node.wings.clone(),
                    halls: node.halls.clone(),
                    count: node.count,
                    recent: node.dates.last().cloned(),
                    origin,
                });
            }
            nodes.insert(room, node);
        }

        tunnels.sort_by(tunnel_order);
        let stats = PalaceGraphStats {
            total_rooms: nodes.len(),
            tunnel_rooms: tunnels.len(),
            total_edges,
            rooms_per_wing,
            top_tunnels: top_tunnel_summaries(&tunnels, false),
            mined_rooms,
            mined_tunnel_rooms: tunnels.iter().filter(|tunnel| tunnel.origin.is_mined()).count(),
        };

        PalaceGraphSnapshot { nodes, tunnels, stats }
    }
}

pub fn derive_palace_graph(drawers: &[DrawerRecord]) -> PalaceGraphSnapshot {
    let mut builder = PalaceGraphBuilder::new();
    for drawer in drawers {
        builder.add_drawer(drawer);
    }
    builder.finish()
}

/// Derive the palace graph from the canonical view of `store`, streaming only the projected
/// columns the graph needs (wing, room, hall, date, ingest mode).
pub async fn derive_palace_graph_from_store<S>(store: &S) -> Result<PalaceGraphSnapshot>
where
    S: DrawerStore + ?Sized,
{
    let mut builder = PalaceGraphBuilder::new();
    store.visit_room_graph_rows(&DrawerFilter::default(), &mut |row| builder.add(row)).await?;
    Ok(builder.finish())
}

/// Walk the rooms reachable from `start_room` through shared wings, up to `max_hops` hops.
///
/// The start room is always the first step (hop 0). Every later step is ordered by: hop
/// ascending; curated before mined; wings shared with the room it was reached from
/// (`connected_via`) descending; wings the room spans descending; drawer count descending;
/// room name. A room reachable from several rooms of the previous hop is reached from the one
/// it shares most wings with. At most `options.limit` steps are returned, the start room
/// included; when steps are cut, the start step's `omitted` says how many.
pub fn traverse_graph(
    snapshot: &PalaceGraphSnapshot,
    start_room: &str,
    max_hops: usize,
    options: TraverseOptions,
) -> Vec<PalaceTraversalStep> {
    let Some(start) = snapshot.nodes.get(start_room) else {
        return Vec::new();
    };

    let candidates = snapshot
        .nodes
        .values()
        .filter(|node| options.include_mined || !node.origin.is_mined())
        .collect::<Vec<_>>();
    let mut visited = BTreeSet::from([start.room.as_str()]);
    let mut steps = vec![traversal_step(start, 0, Vec::new())];
    let mut level = vec![start];

    for hop in 1..=max_hops {
        // Rooms with the same wing list are interchangeable as parents: they share the same
        // wings with every candidate. Keep each distinct list once, at its first position in
        // rank order, so "first parent in rank order wins a tie" is unchanged.
        let mut seen = BTreeSet::<&[String]>::new();
        let parents = level
            .iter()
            .map(|parent| parent.wings.as_slice())
            .filter(|wings| seen.insert(wings))
            .collect::<Vec<_>>();
        let level_wings =
            parents.iter().flat_map(|wings| wings.iter().map(String::as_str)).collect::<BTreeSet<_>>();

        let mut next = Vec::<(&PalaceRoomNode, Vec<String>)>::new();
        for &node in &candidates {
            if visited.contains(node.room.as_str())
                || !node.wings.iter().any(|wing| level_wings.contains(wing.as_str()))
            {
                continue;
            }
            let mut best: Option<(&[String], usize)> = None;
            for &parent in &parents {
                let count = shared_wing_count(parent, &node.wings);
                if count > best.map_or(0, |(_, best_count)| best_count) {
                    best = Some((parent, count));
                    if count == node.wings.len() {
                        break; // Nothing can share more; a later tie never wins.
                    }
                }
            }
            if let Some((parent, _)) = best {
                next.push((node, shared_wings(parent, &node.wings)));
            }
        }
        if next.is_empty() {
            break;
        }
        next.sort_by(|left, right| {
            step_rank(left.0, &left.1).cmp(&step_rank(right.0, &right.1))
        });
        level = Vec::with_capacity(next.len());
        for (node, shared) in next {
            visited.insert(node.room.as_str());
            level.push(node);
            steps.push(traversal_step(node, hop, shared));
        }
    }

    let limit = options.limit.max(1);
    let omitted = steps.len().saturating_sub(limit);
    steps.truncate(limit);
    if omitted > 0
        && let Some(first) = steps.first_mut()
    {
        first.omitted = Some(omitted);
    }
    steps
}

/// Tunnels whose wings include `wing_a` and `wing_b` (each optional), ordered curated before
/// mined, then by wings spanned descending, drawer count descending, and room name.
pub fn find_tunnels(
    snapshot: &PalaceGraphSnapshot,
    wing_a: Option<&str>,
    wing_b: Option<&str>,
    include_mined: bool,
) -> Vec<PalaceTunnel> {
    let mut tunnels = snapshot
        .tunnels
        .iter()
        .filter(|tunnel| {
            (include_mined || !tunnel.origin.is_mined())
                && wing_a.is_none_or(|wing| tunnel.wings.iter().any(|candidate| candidate == wing))
                && wing_b.is_none_or(|wing| tunnel.wings.iter().any(|candidate| candidate == wing))
        })
        .cloned()
        .collect::<Vec<_>>();
    tunnels.sort_by(tunnel_order);
    tunnels
}

/// The snapshot's stats with `top_tunnels` listing curated tunnels only, or every tunnel when
/// `include_mined`. All counts always cover every room.
pub fn palace_graph_stats(snapshot: &PalaceGraphSnapshot, include_mined: bool) -> PalaceGraphStats {
    let mut stats = snapshot.stats.clone();
    stats.top_tunnels = top_tunnel_summaries(&snapshot.tunnels, include_mined);
    stats
}

/// Format number of the persisted palace graph document. Documents with any other format,
/// including the bare snapshots older builds wrote, are ignored and replaced.
pub const PALACE_GRAPH_FORMAT: u32 = 2;

/// The persisted palace graph document: a snapshot and the drawer data version it describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedPalaceGraph {
    pub format: u32,
    /// [`DrawerStore::data_version`] of the drawer data the snapshot was derived from.
    pub data_version: String,
    pub snapshot: PalaceGraphSnapshot,
}

pub fn persist_palace_graph<S>(
    store: &S,
    snapshot: &PalaceGraphSnapshot,
    data_version: &str,
    updated_at: OffsetDateTime,
) -> Result<()>
where
    S: GraphStore + ?Sized,
{
    store.put_graph_document(&GraphDocument {
        graph_key: PALACE_GRAPH_KEY.to_owned(),
        payload: serde_json::to_value(PersistedPalaceGraph {
            format: PALACE_GRAPH_FORMAT,
            data_version: data_version.to_owned(),
            snapshot: snapshot.clone(),
        })?,
        updated_at,
    })?;
    Ok(())
}

/// The persisted palace graph document, or `None` when there is none or it is not in the
/// current [`PALACE_GRAPH_FORMAT`] (for example one written by an older build).
pub fn load_palace_graph<S>(store: &S) -> Result<Option<PersistedPalaceGraph>>
where
    S: GraphStore + ?Sized,
{
    Ok(store.get_graph_document(PALACE_GRAPH_KEY)?.and_then(|document| {
        if !is_current_graph_document(&document.payload, None) {
            return None;
        }
        serde_json::from_value::<PersistedPalaceGraph>(document.payload).ok()
    }))
}

/// The persisted snapshot only when it is in the current format and records `data_version`.
fn load_palace_graph_for_version<S>(
    store: &S,
    data_version: &str,
) -> Result<Option<PalaceGraphSnapshot>>
where
    S: GraphStore + ?Sized,
{
    Ok(store.get_graph_document(PALACE_GRAPH_KEY)?.and_then(|document| {
        // Check the cheap envelope members before decoding the whole snapshot.
        if !is_current_graph_document(&document.payload, Some(data_version)) {
            return None;
        }
        serde_json::from_value::<PersistedPalaceGraph>(document.payload)
            .ok()
            .map(|persisted| persisted.snapshot)
    }))
}

fn is_current_graph_document(payload: &serde_json::Value, data_version: Option<&str>) -> bool {
    payload.get("format").and_then(serde_json::Value::as_u64)
        == Some(u64::from(PALACE_GRAPH_FORMAT))
        && match (payload.get("data_version").and_then(serde_json::Value::as_str), data_version) {
            (Some(stored), Some(wanted)) => stored == wanted,
            (Some(_), None) => true,
            (None, _) => false,
        }
}

/// Where [`PalaceGraphCache::snapshot`] found the snapshot it returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PalaceGraphSource {
    /// The in-memory snapshot was for the current data version.
    Memory,
    /// The persisted document was for the current data version.
    Persisted,
    /// Derived from the drawer store.
    Derived,
}

/// The result of [`PalaceGraphCache::snapshot`].
#[derive(Debug)]
pub struct PalaceGraphLookup {
    pub snapshot: Arc<PalaceGraphSnapshot>,
    pub source: PalaceGraphSource,
    /// The drawer data version the snapshot describes; `None` when the store cannot tell.
    pub data_version: Option<String>,
    /// Failures reading or writing the persisted document. They never fail the lookup; the
    /// caller should log them.
    pub warnings: Vec<GraphError>,
}

/// Reuses a palace graph snapshot while the drawer data has not changed (issue #132).
///
/// Each lookup reads the drawer store's current [`DrawerStore::data_version`]. A snapshot is
/// reused only when it records exactly that version: first the one in memory, then the
/// persisted document. Otherwise the graph is derived, kept in memory and persisted with its
/// version. When the store cannot report a version the graph is derived on every lookup.
///
/// The version is read *before* deriving. A write that lands during the derivation can only
/// make the snapshot newer than the version it is filed under, and since every write produces
/// a token never seen before, that version can never be current again, so the snapshot is
/// never served for data it does not describe.
#[derive(Debug, Default)]
pub struct PalaceGraphCache {
    memory: Option<(String, Arc<PalaceGraphSnapshot>)>,
    derivations: u64,
}

impl PalaceGraphCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many times this cache has derived the graph from the drawer store.
    pub fn derivations(&self) -> u64 {
        self.derivations
    }

    pub async fn snapshot<D, G>(&mut self, drawers: &D, documents: &G) -> Result<PalaceGraphLookup>
    where
        D: DrawerStore + ?Sized,
        G: GraphStore + Sync + ?Sized,
    {
        let Some(version) = drawers.data_version().await? else {
            self.memory = None;
            let snapshot = Arc::new(self.derive(drawers).await?);
            return Ok(PalaceGraphLookup {
                snapshot,
                source: PalaceGraphSource::Derived,
                data_version: None,
                warnings: Vec::new(),
            });
        };

        if let Some((cached, snapshot)) = &self.memory
            && *cached == version
        {
            return Ok(PalaceGraphLookup {
                snapshot: snapshot.clone(),
                source: PalaceGraphSource::Memory,
                data_version: Some(version),
                warnings: Vec::new(),
            });
        }

        let mut warnings = Vec::new();
        match load_palace_graph_for_version(documents, &version) {
            Ok(Some(snapshot)) => {
                let snapshot = Arc::new(snapshot);
                self.memory = Some((version.clone(), snapshot.clone()));
                return Ok(PalaceGraphLookup {
                    snapshot,
                    source: PalaceGraphSource::Persisted,
                    data_version: Some(version),
                    warnings,
                });
            }
            Ok(None) => {}
            Err(error) => warnings.push(error),
        }

        let snapshot = Arc::new(self.derive(drawers).await?);
        if let Err(error) =
            persist_palace_graph(documents, &snapshot, &version, OffsetDateTime::now_utc())
        {
            warnings.push(error);
        }
        self.memory = Some((version.clone(), snapshot.clone()));
        Ok(PalaceGraphLookup {
            snapshot,
            source: PalaceGraphSource::Derived,
            data_version: Some(version),
            warnings,
        })
    }

    async fn derive<D>(&mut self, drawers: &D) -> Result<PalaceGraphSnapshot>
    where
        D: DrawerStore + ?Sized,
    {
        self.derivations += 1;
        derive_palace_graph_from_store(drawers).await
    }
}

fn traversal_step(node: &PalaceRoomNode, hop: usize, connected_via: Vec<String>) -> PalaceTraversalStep {
    PalaceTraversalStep {
        room: node.room.clone(),
        wings: node.wings.clone(),
        halls: node.halls.clone(),
        count: node.count,
        hop,
        connected_via,
        origin: node.origin,
        omitted: None,
    }
}

/// Sort key within one hop: curated first, then shared wings, wings spanned and drawer count
/// (all descending), then room name.
fn step_rank<'a>(
    node: &'a PalaceRoomNode,
    shared: &[String],
) -> (RoomOrigin, Reverse<usize>, Reverse<usize>, Reverse<usize>, &'a str) {
    (
        node.origin,
        Reverse(shared.len()),
        Reverse(node.wings.len()),
        Reverse(node.count),
        node.room.as_str(),
    )
}

fn tunnel_order(left: &PalaceTunnel, right: &PalaceTunnel) -> Ordering {
    left.origin
        .cmp(&right.origin)
        .then(right.wings.len().cmp(&left.wings.len()))
        .then(right.count.cmp(&left.count))
        .then(left.room.cmp(&right.room))
}

fn top_tunnel_summaries(tunnels: &[PalaceTunnel], include_mined: bool) -> Vec<PalaceTunnelSummary> {
    let mut selected = tunnels
        .iter()
        .filter(|tunnel| include_mined || !tunnel.origin.is_mined())
        .collect::<Vec<_>>();
    selected.sort_by(|left, right| tunnel_order(left, right));
    selected
        .into_iter()
        .take(TOP_TUNNELS)
        .map(|tunnel| PalaceTunnelSummary {
            room: tunnel.room.clone(),
            wings: tunnel.wings.clone(),
            count: tunnel.count,
            origin: tunnel.origin,
        })
        .collect()
}

/// How many wings two sorted lists share, without allocating.
fn shared_wing_count(left: &[String], right: &[String]) -> usize {
    let (mut i, mut j, mut count) = (0, 0, 0);
    while let (Some(l), Some(r)) = (left.get(i), right.get(j)) {
        match l.cmp(r) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                count += 1;
                i += 1;
                j += 1;
            }
        }
    }
    count
}

/// Wings present in both sorted lists, in order.
fn shared_wings(left: &[String], right: &[String]) -> Vec<String> {
    let mut shared = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                shared.push(left[i].clone());
                i += 1;
                j += 1;
            }
        }
    }
    shared
}

pub struct KnowledgeGraphRuntime<'a, S> {
    store: &'a S,
}

impl<'a, S> KnowledgeGraphRuntime<'a, S>
where
    S: EntityRegistryStore + KnowledgeGraphStore,
{
    pub fn new(store: &'a S) -> Self {
        Self { store }
    }

    pub fn add_fact(&self, request: AddFactRequest, now: OffsetDateTime) -> Result<String> {
        self.add_fact_with_provenance(request, now, None)
    }

    pub fn add_fact_with_provenance(
        &self,
        request: AddFactRequest,
        now: OffsetDateTime,
        provenance: Option<PersistedProvenance>,
    ) -> Result<String> {
        let subject_id = self.ensure_entity(&request.subject, request.subject_type.clone(), now)?;
        let object_id = self.ensure_entity(&request.object, request.object_type.clone(), now)?;
        let predicate = canonicalize_label(&request.predicate);

        if let Some(existing) = self.store.find_active_fact(&subject_id, &predicate, &object_id)? {
            return Ok(existing.fact_id);
        }

        let fact_id = format!(
            "fact:{}:{}:{}:{}",
            subject_id,
            predicate,
            object_id,
            request.valid_from.map(format_date).unwrap_or_else(|| now.unix_timestamp().to_string())
        );

        self.store.upsert_fact(&KnowledgeGraphFact {
            fact_id: fact_id.clone(),
            subject_entity_id: subject_id,
            predicate,
            object_entity_id: object_id,
            valid_from: request.valid_from,
            valid_to: request.valid_to,
            confidence: request.confidence,
            source_drawer_id: request.source_drawer_id,
            source_file: request.source_file,
            created_at: now,
            updated_at: now,
            provenance,
        })?;

        Ok(fact_id)
    }

    pub fn invalidate(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        ended_at: Date,
        now: OffsetDateTime,
    ) -> Result<usize> {
        self.invalidate_with_provenance(subject, predicate, object, ended_at, now, None)
    }

    pub fn invalidate_with_provenance(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        ended_at: Date,
        now: OffsetDateTime,
        provenance: Option<&PersistedProvenance>,
    ) -> Result<usize> {
        let subject_id = self.resolve_entity_id(subject)?;
        let object_id = self.resolve_entity_id(object)?;
        self.store
            .invalidate_active_fact_with_provenance(
                &subject_id,
                &canonicalize_label(predicate),
                &object_id,
                ended_at,
                now,
                provenance,
            )
            .map_err(GraphError::from)
    }

    pub fn query_entity(
        &self,
        name: &str,
        as_of: Option<Date>,
        direction: QueryDirection,
    ) -> Result<Vec<KnowledgeQueryRow>> {
        let entity_id = self.resolve_entity_id(name)?;
        let facts = self.store.list_facts_for_entity(&entity_id)?;
        let entity_names = self.name_lookup_for_fact_ids(&facts, Some(entity_id.clone()))?;
        let today = OffsetDateTime::now_utc().date();
        let display_name = entity_names
            .get(&entity_id)
            .cloned()
            .unwrap_or_else(|| denormalize_entity_id(&entity_id));
        let mut rows = facts
            .into_iter()
            .filter(|fact| match as_of {
                Some(date) => is_active_on(fact, date),
                None => true,
            })
            .filter_map(|fact| {
                if fact.subject_entity_id == entity_id
                    && matches!(direction, QueryDirection::Outgoing | QueryDirection::Both)
                {
                    return Some(KnowledgeQueryRow {
                        direction: "outgoing".to_owned(),
                        subject: display_name.clone(),
                        predicate: fact.predicate.clone(),
                        object: entity_names
                            .get(&fact.object_entity_id)
                            .cloned()
                            .unwrap_or_else(|| denormalize_entity_id(&fact.object_entity_id)),
                        valid_from: fact.valid_from.map(format_date),
                        valid_to: fact.valid_to.map(format_date),
                        confidence: fact.confidence,
                        source_closet: fact
                            .source_drawer_id
                            .as_ref()
                            .map(|drawer_id| drawer_id.as_str().to_owned())
                            .or_else(|| fact.source_file.clone()),
                        current: is_active_on(&fact, today),
                        provenance: fact.provenance.as_ref().map(PersistedProvenance::response),
                    });
                }
                if fact.object_entity_id == entity_id
                    && matches!(direction, QueryDirection::Incoming | QueryDirection::Both)
                {
                    return Some(KnowledgeQueryRow {
                        direction: "incoming".to_owned(),
                        subject: entity_names
                            .get(&fact.subject_entity_id)
                            .cloned()
                            .unwrap_or_else(|| denormalize_entity_id(&fact.subject_entity_id)),
                        predicate: fact.predicate.clone(),
                        object: display_name.clone(),
                        valid_from: fact.valid_from.map(format_date),
                        valid_to: fact.valid_to.map(format_date),
                        confidence: fact.confidence,
                        source_closet: fact
                            .source_drawer_id
                            .as_ref()
                            .map(|drawer_id| drawer_id.as_str().to_owned())
                            .or_else(|| fact.source_file.clone()),
                        current: is_active_on(&fact, today),
                        provenance: fact.provenance.as_ref().map(PersistedProvenance::response),
                    });
                }
                None
            })
            .collect::<Vec<_>>();

        rows.sort_by(|left, right| {
            left.valid_from
                .cmp(&right.valid_from)
                .then(left.direction.cmp(&right.direction))
                .then(left.predicate.cmp(&right.predicate))
                .then(left.object.cmp(&right.object))
        });
        Ok(rows)
    }

    pub fn timeline(&self, entity_name: Option<&str>) -> Result<Vec<KnowledgeTimelineRow>> {
        let today = OffsetDateTime::now_utc().date();
        let anchor_entity_id = entity_name.map(|name| self.resolve_entity_id(name)).transpose()?;
        let facts = match &anchor_entity_id {
            Some(entity_id) => self.store.list_facts_for_entity(entity_id)?,
            None => self.store.list_facts_limited(100)?,
        };
        let entity_names = self.name_lookup_for_fact_ids(&facts, anchor_entity_id)?;

        let mut rows = facts
            .into_iter()
            .map(|fact| {
                let current = is_active_on(&fact, today);
                KnowledgeTimelineRow {
                    subject: entity_names
                        .get(&fact.subject_entity_id)
                        .cloned()
                        .unwrap_or_else(|| denormalize_entity_id(&fact.subject_entity_id)),
                    predicate: fact.predicate,
                    object: entity_names
                        .get(&fact.object_entity_id)
                        .cloned()
                        .unwrap_or_else(|| denormalize_entity_id(&fact.object_entity_id)),
                    valid_from: fact.valid_from.map(format_date),
                    valid_to: fact.valid_to.map(format_date),
                    current,
                    provenance: fact.provenance.as_ref().map(PersistedProvenance::response),
                }
            })
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| {
            left.valid_from
                .cmp(&right.valid_from)
                .then(left.predicate.cmp(&right.predicate))
                .then(left.subject.cmp(&right.subject))
                .then(left.object.cmp(&right.object))
        });
        Ok(rows)
    }

    pub fn stats(&self) -> Result<KnowledgeGraphStats> {
        let facts = self.store.list_facts()?;
        let entities = canonical_entity_count(&self.store.list_entities()?);
        let today = OffsetDateTime::now_utc().date();
        let current = facts.iter().filter(|fact| is_active_on(fact, today)).count();
        let predicates = facts
            .iter()
            .map(|fact| fact.predicate.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        Ok(KnowledgeGraphStats {
            entities,
            triples: facts.len(),
            current_facts: current,
            expired_facts: facts.len().saturating_sub(current),
            relationship_types: predicates,
        })
    }

    fn ensure_entity(
        &self,
        name: &str,
        entity_type: EntityKind,
        updated_at: OffsetDateTime,
    ) -> Result<String> {
        if let Some(existing) = self.find_registered_entity(name, Some(&entity_type))? {
            return Ok(existing);
        }

        let entity_id = entity_id(&entity_type, name);
        if self.store.get_entity(&entity_id)?.is_none() {
            let entry = RegistryEntry {
                schema_version: REGISTRY_SCHEMA_VERSION,
                name: name.to_owned(),
                canonical_name: name.to_owned(),
                entity_type: entity_type.clone(),
                source: "graph".to_owned(),
                contexts: Vec::new(),
                aliases: Vec::new(),
                relationship: None,
                confidence: 100,
                ambiguous: false,
            };
            self.store.upsert_entity(&EntityRecord {
                entity_id: entity_id.clone(),
                entity_type: entity_type.as_str().to_owned(),
                payload: serde_json::to_value(entry)?,
                updated_at,
            })?;
        }
        Ok(entity_id)
    }

    fn name_lookup_for_fact_ids(
        &self,
        facts: &[KnowledgeGraphFact],
        anchor_entity_id: Option<String>,
    ) -> Result<BTreeMap<String, String>> {
        let mut entity_ids = facts
            .iter()
            .flat_map(|fact| [fact.subject_entity_id.clone(), fact.object_entity_id.clone()])
            .collect::<BTreeSet<_>>();
        if let Some(entity_id) = anchor_entity_id {
            entity_ids.insert(entity_id);
        }

        let mut names = BTreeMap::new();
        let entity_ids = entity_ids.into_iter().collect::<Vec<_>>();
        for entity in self.store.list_entities_by_ids(&entity_ids)? {
            if let Ok(entry) = serde_json::from_value::<RegistryEntry>(entity.payload) {
                names.insert(entity.entity_id, entry.canonical_name);
            }
        }
        Ok(names)
    }

    fn resolve_entity_id(&self, name: &str) -> Result<String> {
        if let Some(entity_id) = self.find_registered_entity(name, None)? {
            return Ok(entity_id);
        }

        let canonical = canonicalize_label(name);
        let entities = self.store.list_entities()?;
        for entity in entities {
            if serde_json::from_value::<RegistryEntry>(entity.payload.clone()).is_err()
                && entity.entity_id.ends_with(&canonical)
            {
                return Ok(entity.entity_id);
            }
        }
        Err(GraphError::UnknownEntity { name: name.to_owned() })
    }

    fn find_registered_entity(
        &self,
        name: &str,
        expected_type: Option<&EntityKind>,
    ) -> Result<Option<String>> {
        for entity in self.store.list_entities()? {
            let Ok(entry) = serde_json::from_value::<RegistryEntry>(entity.payload) else {
                continue;
            };
            if expected_type.is_some_and(|kind| &entry.entity_type != kind) {
                continue;
            }
            if entry.name.eq_ignore_ascii_case(name)
                || entry.canonical_name.eq_ignore_ascii_case(name)
                || entry.aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name))
            {
                return Ok(Some(entity_id(&entry.entity_type, &entry.canonical_name)));
            }
        }
        Ok(None)
    }
}

#[derive(Debug, Default)]
struct RoomAccumulator {
    wings: BTreeSet<String>,
    halls: BTreeSet<String>,
    dates: BTreeSet<Date>,
    count: usize,
    mined_count: usize,
}

fn insert_registry_entry(map: &mut BTreeMap<String, RegistryEntry>, entry: RegistryEntry) {
    map.insert(entry.name.to_ascii_lowercase(), entry);
}

fn canonical_entity_count(entities: &[EntityRecord]) -> usize {
    entities
        .iter()
        .map(|entity| {
            serde_json::from_value::<RegistryEntry>(entity.payload.clone())
                .map(|entry| entity_id(&entry.entity_type, &entry.canonical_name))
                .unwrap_or_else(|_| entity.entity_id.clone())
        })
        .collect::<BTreeSet<_>>()
        .len()
}

fn extract_candidates(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        for token in line.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-') {
            if token.len() < 2 || !token.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()) {
                continue;
            }
            if STOPWORDS.iter().any(|word| word.eq_ignore_ascii_case(token)) {
                continue;
            }
            names.push(token.trim_matches('-').to_owned());
        }

        let words = line.split_whitespace().collect::<Vec<_>>();
        for pair in words.windows(2) {
            if pair.iter().all(|word| word.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()))
            {
                let candidate = format!("{} {}", sanitize_token(pair[0]), sanitize_token(pair[1]));
                if candidate
                    .split_whitespace()
                    .all(|word| !STOPWORDS.iter().any(|stop| stop.eq_ignore_ascii_case(word)))
                {
                    names.push(candidate);
                }
            }
        }
    }
    names
}

fn classify_candidate(
    name: &str,
    frequency: usize,
    lower_text: &str,
    lower_lines: &[String],
) -> EntityCandidate {
    let lower_name = name.to_ascii_lowercase();
    let (mut person_score, mut person_signals) =
        score_context_patterns(PERSON_CONTEXT_PATTERNS, &lower_name, lower_text, "person context");
    let (mut project_score, mut project_signals) = score_context_patterns(
        PROJECT_CONTEXT_PATTERNS,
        &lower_name,
        lower_text,
        "project context",
    );
    if lower_text.contains(&format!(" {}.py", lower_name))
        || lower_text.contains(&format!(" import {}", lower_name))
        || lower_text.contains(&format!(" {}-core", lower_name))
    {
        project_score += 3;
        project_signals.push("code reference".to_owned());
    }

    let mut pronoun_hits = 0usize;
    for (index, line) in lower_lines.iter().enumerate() {
        if !line.contains(&lower_name) {
            continue;
        }
        let window = lower_lines
            .iter()
            .skip(index.saturating_sub(2))
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        if PRONOUN_PATTERNS.iter().any(|pronoun| window.contains(pronoun)) {
            pronoun_hits += 1;
        }
    }
    if pronoun_hits > 0 {
        person_score += pronoun_hits * 2;
        person_signals.push(format!("pronoun nearby ({pronoun_hits}x)"));
    }

    let total = person_score + project_score;
    let (entity_type, confidence, mut signals) = if total == 0 {
        (
            EntityKind::Uncertain,
            (frequency.saturating_mul(8)).min(40) as u16,
            vec![format!("appears {frequency}x, no strong type signals")],
        )
    } else {
        let person_ratio = person_score as f32 / total as f32;
        if person_ratio >= 0.7
            && person_score >= 5
            && (signal_categories(&person_signals) >= 2 || person_signals.len() >= 2)
        {
            (EntityKind::Person, (50.0 + person_ratio * 49.0).round() as u16, person_signals)
        } else if person_ratio <= 0.3 {
            (
                EntityKind::Project,
                (50.0 + (1.0 - person_ratio) * 49.0).round() as u16,
                project_signals,
            )
        } else {
            let mut combined = person_signals;
            combined.extend(project_signals);
            combined.push("mixed signals".to_owned());
            (EntityKind::Uncertain, 50, combined)
        }
    };
    signals.truncate(3);

    EntityCandidate { name: name.to_owned(), entity_type, confidence, frequency, signals }
}

fn read_text_prefix(path: &PathBuf) -> Result<String> {
    let max_bytes = (DEFAULT_ENTITY_READ_CHARS.saturating_mul(4)) as u64;
    let mut file =
        File::open(path).map_err(|source| GraphError::Io { path: path.clone(), source })?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(max_bytes)
        .read_to_end(&mut bytes)
        .map_err(|source| GraphError::Io { path: path.clone(), source })?;

    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => {
            let valid_up_to = err.utf8_error().valid_up_to();
            String::from_utf8_lossy(&err.into_bytes()[..valid_up_to]).into_owned()
        }
    };

    Ok(text.chars().take(DEFAULT_ENTITY_READ_CHARS).collect())
}

fn score_context_patterns(
    patterns: &[&str],
    lower_name: &str,
    lower_text: &str,
    signal_label: &str,
) -> (usize, Vec<String>) {
    let compiled =
        patterns.iter().map(|pattern| pattern.replace("{name}", lower_name)).collect::<Vec<_>>();
    let counts = count_pattern_occurrences(&compiled, lower_text);
    let total = counts.iter().sum::<usize>() * 2;
    let signals = counts
        .into_iter()
        .filter(|count| *count > 0)
        .map(|count| format!("{signal_label} ({count}x)"))
        .collect::<Vec<_>>();
    (total, signals)
}

fn count_pattern_occurrences(patterns: &[String], haystack: &str) -> Vec<usize> {
    if patterns.is_empty() {
        return Vec::new();
    }

    let Ok(automaton) = AhoCorasick::new(patterns) else {
        return vec![0; patterns.len()];
    };

    let mut counts = vec![0; patterns.len()];
    for mat in automaton.find_iter(haystack) {
        counts[mat.pattern().as_usize()] += 1;
    }
    counts
}

fn signal_categories(signals: &[String]) -> usize {
    signals
        .iter()
        .map(|signal| {
            if signal.contains("pronoun") {
                "pronoun"
            } else if signal.contains("project") || signal.contains("code") {
                "project"
            } else {
                "person"
            }
        })
        .collect::<BTreeSet<_>>()
        .len()
}

fn disambiguate(word: &str, context: &str, entry: &RegistryEntry) -> Option<LookupResult> {
    let lower_word = word.to_ascii_lowercase();
    let lower_context = format!(" {} ", context.to_ascii_lowercase());
    let person_score = PERSON_DISAMBIGUATION_PATTERNS
        .iter()
        .filter(|pattern| lower_context.contains(&pattern.replace("{name}", &lower_word)))
        .count();
    let concept_score = CONCEPT_DISAMBIGUATION_PATTERNS
        .iter()
        .filter(|pattern| lower_context.contains(&pattern.replace("{name}", &lower_word)))
        .count();

    if person_score > concept_score {
        return Some(LookupResult {
            entity_type: entry.entity_type.clone(),
            confidence: (70 + person_score as u16 * 10).min(95),
            source: entry.source.clone(),
            canonical_name: entry.canonical_name.clone(),
            needs_disambiguation: false,
        });
    }
    if concept_score > person_score {
        return Some(LookupResult {
            entity_type: EntityKind::Concept,
            confidence: (70 + concept_score as u16 * 10).min(90),
            source: "context_disambiguated".to_owned(),
            canonical_name: word.to_owned(),
            needs_disambiguation: false,
        });
    }
    None
}

fn entity_id(entity_type: &EntityKind, name: &str) -> String {
    let kind = match entity_type {
        EntityKind::Unknown => "unknown",
        other => other.as_str(),
    };
    format!("{kind}:{}", canonicalize_label(name))
}

fn denormalize_entity_id(entity_id: &str) -> String {
    entity_id
        .split_once(':')
        .map(|(_, value)| value.replace('_', " "))
        .unwrap_or_else(|| entity_id.replace('_', " "))
}

fn canonicalize_label(value: &str) -> String {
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

fn sanitize_token(token: &str) -> String {
    token.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-').to_owned()
}

fn format_date(date: Date) -> String {
    date.format(&time::macros::format_description!("[year]-[month]-[day]"))
        .unwrap_or_else(|_| date.to_string())
}

fn is_active_on(fact: &KnowledgeGraphFact, date: Date) -> bool {
    fact.valid_from.is_none_or(|from| from <= date) && fact.valid_to.is_none_or(|to| to >= date)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fs;

    use async_trait::async_trait;
    use agentpalace_storage::IngestManifestStore;
    use tempfile::tempdir;
    use time::macros::{date, datetime};

    use super::*;

    #[test]
    fn entity_detection_classifies_people_and_projects_without_network_access() {
        let report = detect_entities_in_texts(&[String::from(
            "Kai said we should ship AgentPalace.\nKai wrote the patch.\nHi Kai.\nWe built AgentPalace.\nAgentPalace architecture is stable.\nInstall AgentPalace with pip install AgentPalace.",
        )]);

        assert_eq!(report.people[0].name, "Kai");
        assert_eq!(report.people[0].entity_type, EntityKind::Person);
        assert_eq!(report.projects[0].name, "AgentPalace");
        assert_eq!(report.projects[0].entity_type, EntityKind::Project);
    }

    #[test]
    fn registry_persists_and_disambiguates_ambiguous_names() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();

        let registry = EntityRegistry::seed(
            "personal",
            &[SeedPerson {
                name: "Grace".to_owned(),
                relationship: Some("friend".to_owned()),
                context: "personal".to_owned(),
            }],
            &["AgentPalace".to_owned()],
            &BTreeMap::new(),
        );
        registry.persist(&store, datetime!(2026-04-12 00:00:00 UTC)).unwrap();

        let loaded = EntityRegistry::load(&store).unwrap();
        let person = loaded.lookup("Grace", "Grace said hello");
        let concept = loaded.lookup("Grace", "the grace of the design");

        assert_eq!(person.entity_type, EntityKind::Person);
        assert_eq!(concept.entity_type, EntityKind::Concept);
    }

    #[test]
    fn registry_persists_mode_and_all_aliases() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();

        let registry = EntityRegistry::seed(
            "work",
            &[SeedPerson {
                name: "Katherine".to_owned(),
                relationship: Some("teammate".to_owned()),
                context: "work".to_owned(),
            }],
            &[],
            &BTreeMap::from([
                (String::from("Kat"), String::from("Katherine")),
                (String::from("Katie"), String::from("Katherine")),
            ]),
        );
        registry.persist(&store, datetime!(2026-04-12 00:00:00 UTC)).unwrap();

        let loaded = EntityRegistry::load(&store).unwrap();
        let runtime = KnowledgeGraphRuntime::new(&store);
        let stats = runtime.stats().unwrap();

        assert_eq!(loaded.mode, "work");
        assert_eq!(
            loaded.entries.iter().find(|entry| entry.name == "Katherine").unwrap().aliases,
            vec![String::from("Kat"), String::from("Katie")]
        );
        assert_eq!(runtime.resolve_entity_id("Kat").unwrap(), "person:katherine");
        assert_eq!(runtime.resolve_entity_id("Katie").unwrap(), "person:katherine");
        assert_eq!(stats.entities, 1);
    }

    #[test]
    fn derives_palace_graph_with_duplicate_safe_tunnels_and_traversal() {
        let drawers = vec![
            drawer(
                "wing_code",
                "auth-migration",
                Some("hall_discoveries"),
                Some(date!(2026 - 04 - 02)),
            ),
            drawer("wing_team", "auth-migration", Some("hall_facts"), Some(date!(2026 - 04 - 02))),
            drawer("wing_team", "auth-migration", Some("hall_facts"), Some(date!(2026 - 04 - 02))),
            drawer("wing_team", "phase0-rollout", Some("hall_events"), Some(date!(2026 - 04 - 03))),
            drawer("project_alpha", "backend", None, None),
            drawer("project_alpha", "frontend", None, None),
            drawer("strategy_convos", "launch-plan", None, None),
            drawer("wing_user", "general", None, None),
        ];

        let snapshot = derive_palace_graph(&drawers);
        let tunnels = find_tunnels(&snapshot, Some("wing_code"), Some("wing_team"), true);
        let traversal =
            traverse_graph(&snapshot, "auth-migration", 2, TraverseOptions::default());

        assert_eq!(snapshot.stats.total_rooms, 5);
        assert_eq!(snapshot.stats.tunnel_rooms, 1);
        assert_eq!(snapshot.stats.total_edges, 2);
        assert_eq!(tunnels[0].room, "auth-migration");
        assert_eq!(traversal[1].room, "phase0-rollout");
    }

    #[test]
    fn detects_entities_from_files() {
        let tempdir = tempdir().unwrap();
        let path = tempdir.path().join("notes.txt");
        fs::write(
            &path,
            "Kai said we should ship AgentPalace.\nKai wrote the patch.\nHi Kai.\nWe built AgentPalace.\nAgentPalace architecture is stable.\n",
        )
        .unwrap();

        let report = detect_entities_in_files(&[path], 1).unwrap();

        assert_eq!(report.people[0].name, "Kai");
        assert_eq!(report.projects[0].name, "AgentPalace");
    }

    #[test]
    fn persists_and_loads_palace_graph() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();

        let snapshot = derive_palace_graph(&[
            drawer("wing_code", "auth-migration", Some("hall_a"), Some(date!(2026 - 04 - 02))),
            drawer("wing_team", "auth-migration", Some("hall_b"), Some(date!(2026 - 04 - 03))),
        ]);
        persist_palace_graph(&store, &snapshot, "v7", datetime!(2026-04-12 00:00:00 UTC))
            .unwrap();

        assert_eq!(
            load_palace_graph(&store).unwrap(),
            Some(PersistedPalaceGraph {
                format: PALACE_GRAPH_FORMAT,
                data_version: "v7".to_owned(),
                snapshot: snapshot.clone(),
            })
        );
        assert_eq!(load_palace_graph_for_version(&store, "v7").unwrap(), Some(snapshot));
        assert_eq!(load_palace_graph_for_version(&store, "v8").unwrap(), None);
    }

    #[test]
    fn finds_all_tunnels_when_no_filters_are_given() {
        let snapshot = derive_palace_graph(&[
            drawer("wing_code", "auth-migration", Some("hall_a"), Some(date!(2026 - 04 - 02))),
            drawer("wing_team", "auth-migration", Some("hall_b"), Some(date!(2026 - 04 - 03))),
            drawer("project_alpha", "backend", None, None),
            drawer("strategy_convos", "launch-plan", None, None),
        ]);

        let tunnels = find_tunnels(&snapshot, None, None, true);

        assert_eq!(tunnels.len(), snapshot.tunnels.len());
        assert_eq!(tunnels[0].room, "auth-migration");
    }

    #[test]
    fn traversal_returns_empty_for_unknown_room() {
        let snapshot = derive_palace_graph(&[drawer("wing_code", "auth-migration", None, None)]);
        assert!(
            traverse_graph(&snapshot, "missing-room", 2, TraverseOptions::default()).is_empty()
        );
    }

    #[test]
    fn persists_and_queries_temporal_knowledge_graph() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();
        let runtime = KnowledgeGraphRuntime::new(&store);

        runtime
            .add_fact(
                AddFactRequest {
                    subject: "Rust Rewrite".to_owned(),
                    subject_type: EntityKind::Project,
                    predicate: "preserves".to_owned(),
                    object: "CLI Parity".to_owned(),
                    object_type: EntityKind::Concept,
                    valid_from: Some(date!(2026 - 04 - 02)),
                    valid_to: None,
                    confidence: 1.0,
                    source_drawer_id: None,
                    source_file: None,
                },
                datetime!(2026-04-02 09:00:00 UTC),
            )
            .unwrap();
        runtime
            .add_fact(
                AddFactRequest {
                    subject: "Rust Rewrite".to_owned(),
                    subject_type: EntityKind::Project,
                    predicate: "targets".to_owned(),
                    object: "Phase 1".to_owned(),
                    object_type: EntityKind::Concept,
                    valid_from: Some(date!(2026 - 04 - 03)),
                    valid_to: None,
                    confidence: 1.0,
                    source_drawer_id: None,
                    source_file: None,
                },
                datetime!(2026-04-03 09:00:00 UTC),
            )
            .unwrap();
        runtime
            .invalidate(
                "Rust Rewrite",
                "targets",
                "Phase 1",
                date!(2026 - 04 - 04),
                datetime!(2026-04-04 00:00:00 UTC),
            )
            .unwrap();

        let query = runtime.query_entity("Rust Rewrite", None, QueryDirection::Outgoing).unwrap();
        let timeline = runtime.timeline(Some("Rust Rewrite")).unwrap();
        let stats = runtime.stats().unwrap();

        assert_eq!(query.len(), 2);
        assert_eq!(query[1].valid_to.as_deref(), Some("2026-04-04"));
        assert_eq!(timeline.len(), 2);
        assert_eq!(stats.current_facts, 1);
        assert_eq!(stats.expired_facts, 1);
    }

    #[test]
    fn query_entity_preserves_string_provenance_without_drawer_id() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();
        let runtime = KnowledgeGraphRuntime::new(&store);

        runtime
            .add_fact(
                AddFactRequest {
                    subject: "Rust Rewrite".to_owned(),
                    subject_type: EntityKind::Project,
                    predicate: "documents".to_owned(),
                    object: "Migration Plan".to_owned(),
                    object_type: EntityKind::Concept,
                    valid_from: Some(date!(2026 - 04 - 02)),
                    valid_to: None,
                    confidence: 1.0,
                    source_drawer_id: None,
                    source_file: Some("freeform source ref".to_owned()),
                },
                datetime!(2026-04-02 09:00:00 UTC),
            )
            .unwrap();

        let query = runtime.query_entity("Rust Rewrite", None, QueryDirection::Outgoing).unwrap();

        assert_eq!(query.len(), 1);
        assert_eq!(query[0].source_closet.as_deref(), Some("freeform source ref"));
    }

    #[test]
    fn future_dated_facts_are_not_marked_current() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();
        let runtime = KnowledgeGraphRuntime::new(&store);
        let today = OffsetDateTime::now_utc().date();
        let tomorrow = today.next_day().unwrap();

        runtime
            .add_fact(
                AddFactRequest {
                    subject: "Rust Rewrite".to_owned(),
                    subject_type: EntityKind::Project,
                    predicate: "starts".to_owned(),
                    object: "Phase 7".to_owned(),
                    object_type: EntityKind::Concept,
                    valid_from: Some(tomorrow),
                    valid_to: None,
                    confidence: 1.0,
                    source_drawer_id: None,
                    source_file: None,
                },
                OffsetDateTime::now_utc(),
            )
            .unwrap();

        let query = runtime.query_entity("Rust Rewrite", None, QueryDirection::Outgoing).unwrap();
        let timeline = runtime.timeline(None).unwrap();
        let stats = runtime.stats().unwrap();

        assert_eq!(query.len(), 1);
        assert!(!query[0].current);
        assert_eq!(timeline.len(), 1);
        assert!(!timeline[0].current);
        assert_eq!(stats.current_facts, 0);
        assert_eq!(stats.expired_facts, 1);
    }

    #[test]
    fn knowledge_graph_uses_canonical_entity_ids_for_aliases() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();

        let registry = EntityRegistry::seed(
            "personal",
            &[SeedPerson {
                name: "Katherine".to_owned(),
                relationship: Some("teammate".to_owned()),
                context: "work".to_owned(),
            }],
            &[],
            &BTreeMap::from([(String::from("Kat"), String::from("Katherine"))]),
        );
        registry.persist(&store, datetime!(2026-04-12 00:00:00 UTC)).unwrap();

        let runtime = KnowledgeGraphRuntime::new(&store);
        runtime
            .add_fact(
                AddFactRequest {
                    subject: "Kat".to_owned(),
                    subject_type: EntityKind::Person,
                    predicate: "supports".to_owned(),
                    object: "AgentPalace".to_owned(),
                    object_type: EntityKind::Project,
                    valid_from: Some(date!(2026 - 04 - 12)),
                    valid_to: None,
                    confidence: 0.9,
                    source_drawer_id: None,
                    source_file: None,
                },
                datetime!(2026-04-12 09:00:00 UTC),
            )
            .unwrap();

        let facts = store.list_facts().unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].subject_entity_id, "person:katherine");

        let query = runtime.query_entity("Kat", None, QueryDirection::Outgoing).unwrap();
        assert_eq!(query.len(), 1);
        assert_eq!(query[0].subject, "Katherine");
    }

    #[test]
    fn querying_unknown_entities_returns_error() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();
        let runtime = KnowledgeGraphRuntime::new(&store);

        let err = runtime.query_entity("Missing", None, QueryDirection::Outgoing).unwrap_err();
        assert!(matches!(err, GraphError::UnknownEntity { .. }));
    }

    #[test]
    fn global_timeline_is_limited_to_one_hundred_rows() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();
        let runtime = KnowledgeGraphRuntime::new(&store);

        for index in 0..101 {
            runtime
                .add_fact(
                    AddFactRequest {
                        subject: format!("Project {index:03}"),
                        subject_type: EntityKind::Project,
                        predicate: "references".to_owned(),
                        object: format!("Concept {index:03}"),
                        object_type: EntityKind::Concept,
                        valid_from: Some(date!(2026 - 04 - 01)),
                        valid_to: None,
                        confidence: 1.0,
                        source_drawer_id: None,
                        source_file: None,
                    },
                    datetime!(2026-04-01 09:00:00 UTC),
                )
                .unwrap();
        }

        let rows = runtime.timeline(None).unwrap();

        assert_eq!(rows.len(), 100);
        assert_eq!(rows[0].subject, "Project 000");
    }

    #[test]
    fn stats_handles_empty_store() {
        let tempdir = tempdir().unwrap();
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();
        let runtime = KnowledgeGraphRuntime::new(&store);

        assert_eq!(
            runtime.stats().unwrap(),
            KnowledgeGraphStats {
                entities: 0,
                triples: 0,
                current_facts: 0,
                expired_facts: 0,
                relationship_types: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn derives_graph_from_drawer_store() {
        struct MemoryStore(Vec<DrawerRecord>);

        #[async_trait]
        impl DrawerStore for MemoryStore {
            async fn ensure_schema(&self) -> agentpalace_storage::Result<()> {
                Ok(())
            }
            async fn put_drawers(
                &self,
                _drawers: &[DrawerRecord],
                _strategy: agentpalace_storage::DuplicateStrategy,
            ) -> agentpalace_storage::Result<()> {
                Ok(())
            }
            async fn get_drawer(
                &self,
                _id: &DrawerId,
            ) -> agentpalace_storage::Result<Option<DrawerRecord>> {
                Ok(None)
            }
            async fn delete_drawers(&self, _ids: &[DrawerId]) -> agentpalace_storage::Result<usize> {
                Ok(0)
            }
            async fn search_drawers(
                &self,
                _request: &agentpalace_storage::SearchRequest,
            ) -> agentpalace_storage::Result<Vec<agentpalace_storage::DrawerMatch>> {
                Ok(Vec::new())
            }
            async fn list_drawers(
                &self,
                _filter: &DrawerFilter,
            ) -> agentpalace_storage::Result<Vec<DrawerRecord>> {
                let mut drawers = self.0.clone();
                if let Some(limit) = _filter.limit {
                    drawers.truncate(limit);
                }
                Ok(drawers)
            }
        }

        let store = MemoryStore(vec![drawer(
            "wing_code",
            "auth-migration",
            Some("hall_facts"),
            Some(date!(2026 - 04 - 02)),
        )]);
        let snapshot = derive_palace_graph_from_store(&store).await.unwrap();
        assert_eq!(snapshot.stats.total_rooms, 1);
    }

    fn row<'a>(wing: &'a str, room: &'a str, ingest_mode: &'a str) -> RoomGraphRow<'a> {
        RoomGraphRow { wing, room, hall: None, date: None, ingest_mode }
    }

    #[test]
    fn rooms_are_mined_only_when_every_drawer_is_repository_mined() {
        let mut builder = PalaceGraphBuilder::new();
        for _ in 0..3 {
            builder.add(row("w1", "src", "projects"));
        }
        builder.add(row("w2", "branchy", "projects-branch"));
        builder.add(row("w1", "mixed", "projects"));
        builder.add(row("w1", "mixed", "projects"));
        builder.add(row("w2", "mixed", "mcp"));
        builder.add(row("w1", "notes", "mcp"));
        builder.add(row("w1", "notes", "diary"));
        builder.add(row("w1", "chats", "convos"));
        let snapshot = builder.finish();

        let node = |room: &str| snapshot.nodes.get(room).unwrap();
        assert_eq!((node("src").origin, node("src").mined_count, node("src").count), (RoomOrigin::Mined, 3, 3));
        assert_eq!(node("branchy").origin, RoomOrigin::Mined);
        assert_eq!((node("mixed").origin, node("mixed").mined_count, node("mixed").count), (RoomOrigin::Curated, 2, 3));
        assert_eq!((node("notes").origin, node("notes").mined_count), (RoomOrigin::Curated, 0));
        // Conversation mining files topic rooms, not directories: curated.
        assert_eq!((node("chats").origin, node("chats").mined_count), (RoomOrigin::Curated, 0));
        assert_eq!(snapshot.stats.mined_rooms, 2);
        assert_eq!(snapshot.stats.mined_tunnel_rooms, 0);
        assert_eq!(snapshot.stats.tunnel_rooms, 1);
        assert_eq!(snapshot.tunnels[0].origin, RoomOrigin::Curated);
        assert_eq!(RoomOrigin::classify(0, 0), RoomOrigin::Curated);
        assert_eq!(serde_json::to_value(RoomOrigin::Mined).unwrap(), "mined");
        assert_eq!(serde_json::to_value(RoomOrigin::Curated).unwrap(), "curated");
    }

    const CURATED_ROOMS: [&str; 6] =
        ["operations", "decisions", "reference", "architecture", "configuration", "diary"];

    /// A palace shaped like issue #132's: a curated start room in 8 wings, curated rooms with a
    /// few drawers each spanning 3-7 wings, one wing with 40 mined single-wing directory-rooms of
    /// 300 drawers each, and mined multi-wing directory-rooms.
    fn issue_shaped_palace(reverse: bool) -> PalaceGraphSnapshot {
        let wings = (0..8).map(|index| format!("wing_{index}")).collect::<Vec<_>>();
        let mut rows = Vec::<(String, String, &'static str)>::new();
        for wing in &wings {
            rows.push((wing.clone(), "investigations".to_owned(), "mcp"));
        }
        for (offset, room) in CURATED_ROOMS.iter().enumerate() {
            for wing in wings.iter().skip(offset % 2).take(3 + offset % 5) {
                for _ in 0..3 {
                    rows.push((wing.clone(), (*room).to_owned(), "mcp"));
                }
            }
        }
        for patch in 0..40 {
            for _ in 0..300 {
                rows.push(("wing_0".to_owned(), format!("banking_{patch:02}_patch"), "projects"));
            }
        }
        for (room, span) in [("src", 4), ("documentation", 3), (".pipelines", 2)] {
            for wing in wings.iter().take(span) {
                for _ in 0..500 {
                    rows.push((wing.clone(), room.to_owned(), "projects"));
                }
            }
        }
        if reverse {
            rows.reverse();
        }
        let mut builder = PalaceGraphBuilder::new();
        for (wing, room, mode) in &rows {
            builder.add(row(wing, room, mode));
        }
        builder.finish()
    }

    #[test]
    fn traversal_lists_curated_tunnels_before_mined_directory_rooms() {
        let snapshot = issue_shaped_palace(false);
        let steps =
            traverse_graph(&snapshot, "investigations", 1, TraverseOptions::default());

        assert_eq!(steps[0].room, "investigations");
        assert_eq!(steps[0].hop, 0);
        assert!(steps[1..].iter().all(|step| step.hop == 1));
        let position = |room: &str| steps.iter().position(|step| step.room == room);
        let last_curated = CURATED_ROOMS
            .iter()
            .map(|room| position(room).unwrap_or_else(|| panic!("{room} missing")))
            .max()
            .unwrap();
        assert!(last_curated < 10, "every curated room must be in the first 10 steps");
        let first_single_wing_mined = steps
            .iter()
            .position(|step| step.origin == RoomOrigin::Mined && step.wings.len() == 1)
            .unwrap();
        assert!(last_curated < first_single_wing_mined);
        // Curated rooms come first, ranked by shared wings; then mined multi-wing rooms ahead of
        // the single-wing directory-rooms despite those having fewer drawers per wing.
        assert!(steps[1..=6].iter().all(|step| step.origin == RoomOrigin::Curated));
        assert!(
            steps[1..=6]
                .windows(2)
                .all(|pair| pair[0].connected_via.len() >= pair[1].connected_via.len())
        );
        assert_eq!(
            steps[7..10].iter().map(|step| step.room.as_str()).collect::<Vec<_>>(),
            ["src", "documentation", ".pipelines"]
        );
        assert!(steps[10..].iter().all(|step| step.origin == RoomOrigin::Mined));

        // 1 start + 6 curated + 3 multi-wing mined + 40 patches = 50: exactly the default limit.
        assert_eq!(steps.len(), 50);
        assert_eq!(steps[0].omitted, None);
        assert!(steps.iter().all(|step| step.omitted.is_none()));
    }

    #[test]
    fn traversal_limit_reports_omitted_steps_and_include_mined_false_drops_mined_rooms() {
        let snapshot = issue_shaped_palace(false);

        let limited = traverse_graph(
            &snapshot,
            "investigations",
            1,
            TraverseOptions { include_mined: true, limit: 5 },
        );
        assert_eq!(limited.len(), 5);
        assert_eq!(limited[0].room, "investigations");
        assert_eq!(limited[0].omitted, Some(45));
        assert!(limited[1..].iter().all(|step| step.omitted.is_none()));

        let only_start = traverse_graph(
            &snapshot,
            "investigations",
            1,
            TraverseOptions { include_mined: true, limit: 0 },
        );
        assert_eq!(only_start.len(), 1);
        assert_eq!(only_start[0].omitted, Some(49));

        let curated = traverse_graph(
            &snapshot,
            "investigations",
            3,
            TraverseOptions { include_mined: false, limit: DEFAULT_TRAVERSE_LIMIT },
        );
        assert_eq!(curated.len(), 7);
        assert!(curated.iter().all(|step| step.origin == RoomOrigin::Curated));
        assert_eq!(curated[0].omitted, None);

        // A mined start room is still listed when mined rooms are excluded.
        let from_mined = traverse_graph(
            &snapshot,
            "banking_00_patch",
            1,
            TraverseOptions { include_mined: false, limit: DEFAULT_TRAVERSE_LIMIT },
        );
        assert_eq!(from_mined[0].room, "banking_00_patch");
        assert_eq!(from_mined[0].origin, RoomOrigin::Mined);
        assert!(from_mined[1..].iter().all(|step| step.origin == RoomOrigin::Curated));

        assert_eq!(clamp_traverse_limit(None), 50);
        assert_eq!(clamp_traverse_limit(Some(0)), 1);
        assert_eq!(clamp_traverse_limit(Some(10_000)), MAX_TRAVERSE_LIMIT);
    }

    #[test]
    fn traversal_reaches_each_room_from_the_previous_hop_room_it_shares_most_wings_with() {
        let snapshot = derive_palace_graph(&[
            drawer("a", "start", None, None),
            drawer("a", "narrow", None, None),
            drawer("z", "narrow", None, None),
            drawer("a", "wide", None, None),
            drawer("b", "wide", None, None),
            drawer("c", "wide", None, None),
            drawer("b", "far", None, None),
            drawer("c", "far", None, None),
            drawer("z", "far", None, None),
        ]);
        let steps = traverse_graph(&snapshot, "start", 2, TraverseOptions::default());
        let far = steps.iter().find(|step| step.room == "far").unwrap();
        assert_eq!(far.hop, 2);
        assert_eq!(far.connected_via, vec!["b".to_owned(), "c".to_owned()]);
        assert_eq!(steps[1].room, "wide");
    }

    #[test]
    fn a_shared_wing_tie_between_parents_goes_to_the_first_in_rank_order() {
        // `alpha` and `beta` both reach `far` through one wing, from different wing lists.
        // `beta` ranks first in hop 1 (more drawers), although `alpha` sorts first by name.
        let snapshot = derive_palace_graph(&[
            drawer("a", "start", None, None),
            drawer("a", "alpha", None, None),
            drawer("x", "alpha", None, None),
            drawer("a", "beta", None, None),
            drawer("z", "beta", None, None),
            drawer("z", "beta", None, None),
            drawer("x", "far", None, None),
            drawer("z", "far", None, None),
        ]);
        let steps = traverse_graph(&snapshot, "start", 2, TraverseOptions::default());
        let rooms = steps.iter().map(|step| step.room.as_str()).collect::<Vec<_>>();
        assert_eq!(rooms, ["start", "beta", "alpha", "far"]);
        assert_eq!(steps[3].hop, 2);
        assert_eq!(steps[3].connected_via, vec!["z".to_owned()]);
    }

    #[test]
    fn graph_derivation_and_traversal_are_deterministic() {
        let forward = issue_shaped_palace(false);
        let reverse = issue_shaped_palace(true);
        assert_eq!(forward, reverse);
        for options in [
            TraverseOptions::default(),
            TraverseOptions { include_mined: false, limit: 3 },
            TraverseOptions { include_mined: true, limit: MAX_TRAVERSE_LIMIT },
        ] {
            assert_eq!(
                traverse_graph(&forward, "investigations", 2, options),
                traverse_graph(&reverse, "investigations", 2, options)
            );
        }
        assert_eq!(find_tunnels(&forward, None, None, true), find_tunnels(&reverse, None, None, true));
    }

    #[test]
    fn tunnels_and_top_tunnels_rank_curated_first_and_hide_mined_by_default() {
        let snapshot = issue_shaped_palace(false);

        let all = find_tunnels(&snapshot, None, None, true);
        let names = all.iter().map(|tunnel| tunnel.room.as_str()).collect::<Vec<_>>();
        let first_mined = all.iter().position(|tunnel| tunnel.origin == RoomOrigin::Mined).unwrap();
        assert_eq!(first_mined, 7, "{names:?}");
        assert!(all[..first_mined].iter().all(|tunnel| tunnel.origin == RoomOrigin::Curated));
        assert!(all[first_mined..].iter().all(|tunnel| tunnel.origin == RoomOrigin::Mined));
        assert_eq!(names[0], "investigations");
        assert!(all[..first_mined].windows(2).all(|pair| pair[0].wings.len() >= pair[1].wings.len()));
        assert_eq!(&names[first_mined..], ["src", "documentation", ".pipelines"]);

        let curated = find_tunnels(&snapshot, None, None, false);
        assert_eq!(curated, all[..first_mined].to_vec());
        let between = find_tunnels(&snapshot, Some("wing_0"), Some("wing_1"), true);
        assert!(between.iter().all(|tunnel| {
            tunnel.wings.contains(&"wing_0".to_owned()) && tunnel.wings.contains(&"wing_1".to_owned())
        }));

        let default_stats = palace_graph_stats(&snapshot, false);
        assert_eq!(default_stats, snapshot.stats);
        assert_eq!(default_stats.top_tunnels.len(), 7);
        assert!(default_stats.top_tunnels.iter().all(|tunnel| tunnel.origin == RoomOrigin::Curated));
        assert_eq!(default_stats.total_rooms, 1 + 6 + 40 + 3);
        assert_eq!(default_stats.tunnel_rooms, 10);
        assert_eq!(default_stats.mined_rooms, 43);
        assert_eq!(default_stats.mined_tunnel_rooms, 3);

        let with_mined = palace_graph_stats(&snapshot, true);
        assert_eq!(with_mined.top_tunnels.len(), TOP_TUNNELS);
        assert_eq!(with_mined.top_tunnels[7].room, "src");
        assert_eq!(with_mined.top_tunnels[7].origin, RoomOrigin::Mined);
        assert_eq!(
            (with_mined.total_rooms, with_mined.tunnel_rooms, with_mined.total_edges),
            (default_stats.total_rooms, default_stats.tunnel_rooms, default_stats.total_edges)
        );
    }

    #[test]
    fn edge_count_matches_wing_pairs_per_hall() {
        let snapshot = derive_palace_graph(&[
            drawer("a", "room", Some("h1"), None),
            drawer("b", "room", Some("h2"), None),
            drawer("c", "room", None, None),
            drawer("a", "bare", None, None),
            drawer("b", "bare", None, None),
        ]);
        // `room`: 3 wing pairs x 2 halls; `bare`: 1 pair x 1.
        assert_eq!(snapshot.stats.total_edges, 7);
    }

    struct VersionedStore {
        rows: std::sync::Mutex<Vec<(String, String, String)>>,
        version: std::sync::Mutex<Option<String>>,
        scans: std::sync::atomic::AtomicUsize,
    }

    impl VersionedStore {
        fn new(version: Option<&str>) -> Self {
            Self {
                rows: std::sync::Mutex::new(vec![
                    ("w1".to_owned(), "shared".to_owned(), "mcp".to_owned()),
                    ("w2".to_owned(), "shared".to_owned(), "mcp".to_owned()),
                ]),
                version: std::sync::Mutex::new(version.map(str::to_owned)),
                scans: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn write(&self, wing: &str, room: &str, version: &str) {
            self.rows.lock().unwrap().push((wing.to_owned(), room.to_owned(), "mcp".to_owned()));
            *self.version.lock().unwrap() = Some(version.to_owned());
        }
    }

    #[async_trait]
    impl DrawerStore for VersionedStore {
        async fn ensure_schema(&self) -> agentpalace_storage::Result<()> {
            Ok(())
        }
        async fn put_drawers(
            &self,
            _drawers: &[DrawerRecord],
            _strategy: agentpalace_storage::DuplicateStrategy,
        ) -> agentpalace_storage::Result<()> {
            Ok(())
        }
        async fn get_drawer(&self, _id: &DrawerId) -> agentpalace_storage::Result<Option<DrawerRecord>> {
            Ok(None)
        }
        async fn delete_drawers(&self, _ids: &[DrawerId]) -> agentpalace_storage::Result<usize> {
            Ok(0)
        }
        async fn search_drawers(
            &self,
            _request: &agentpalace_storage::SearchRequest,
        ) -> agentpalace_storage::Result<Vec<agentpalace_storage::DrawerMatch>> {
            Ok(Vec::new())
        }
        async fn list_drawers(
            &self,
            _filter: &DrawerFilter,
        ) -> agentpalace_storage::Result<Vec<DrawerRecord>> {
            panic!("the graph must not materialize drawers");
        }
        async fn data_version(&self) -> agentpalace_storage::Result<Option<String>> {
            Ok(self.version.lock().unwrap().clone())
        }
        async fn visit_room_graph_rows(
            &self,
            _filter: &DrawerFilter,
            visit: &mut (dyn for<'r> FnMut(RoomGraphRow<'r>) + Send),
        ) -> agentpalace_storage::Result<()> {
            self.scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let rows = self.rows.lock().unwrap().clone();
            for (wing, room, mode) in &rows {
                visit(row(wing, room, mode));
            }
            Ok(())
        }
    }

    struct FailingDocuments;

    impl GraphStore for FailingDocuments {
        fn put_graph_document(&self, _graph: &GraphDocument) -> agentpalace_storage::Result<()> {
            Err(agentpalace_storage::StorageError::Invariant("disk full".to_owned()))
        }
        fn get_graph_document(
            &self,
            _graph_key: &str,
        ) -> agentpalace_storage::Result<Option<GraphDocument>> {
            Err(agentpalace_storage::StorageError::Invariant("unreadable".to_owned()))
        }
    }

    fn documents(tempdir: &tempfile::TempDir) -> agentpalace_storage::SqliteOperationalStore {
        let store =
            agentpalace_storage::SqliteOperationalStore::new(tempdir.path().join("state.sqlite3"));
        store.ensure_schema().unwrap();
        store
    }

    #[tokio::test]
    async fn cache_reuses_a_snapshot_only_for_the_same_data_version() {
        let tempdir = tempdir().unwrap();
        let documents = documents(&tempdir);
        let drawers = VersionedStore::new(Some("v1"));
        let mut cache = PalaceGraphCache::new();

        let first = cache.snapshot(&drawers, &documents).await.unwrap();
        assert_eq!(first.source, PalaceGraphSource::Derived);
        assert!(first.warnings.is_empty());
        let second = cache.snapshot(&drawers, &documents).await.unwrap();
        assert_eq!(second.source, PalaceGraphSource::Memory);
        assert_eq!(cache.derivations(), 1);
        assert_eq!(load_palace_graph(&documents).unwrap().unwrap().data_version, "v1");

        // Another process on the same palace: nothing in memory, the persisted one is current.
        let mut other = PalaceGraphCache::new();
        let reused = other.snapshot(&drawers, &documents).await.unwrap();
        assert_eq!(reused.source, PalaceGraphSource::Persisted);
        assert_eq!(reused.snapshot, first.snapshot);
        assert_eq!(other.derivations(), 0);

        // A write changes the version: both caches re-derive and see the new room.
        drawers.write("w3", "fresh", "v2");
        let after = cache.snapshot(&drawers, &documents).await.unwrap();
        assert_eq!(after.source, PalaceGraphSource::Derived);
        assert!(after.snapshot.nodes.contains_key("fresh"));
        let other_after = other.snapshot(&drawers, &documents).await.unwrap();
        assert_eq!(other_after.source, PalaceGraphSource::Persisted);
        assert!(other_after.snapshot.nodes.contains_key("fresh"));
        assert_eq!(drawers.scans.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cache_derives_every_time_when_the_version_is_unknown() {
        let tempdir = tempdir().unwrap();
        let documents = documents(&tempdir);
        let drawers = VersionedStore::new(None);
        let mut cache = PalaceGraphCache::new();
        for _ in 0..3 {
            let lookup = cache.snapshot(&drawers, &documents).await.unwrap();
            assert_eq!(lookup.source, PalaceGraphSource::Derived);
            assert_eq!(lookup.data_version, None);
        }
        assert_eq!(cache.derivations(), 3);
        assert_eq!(documents.get_graph_document(PALACE_GRAPH_KEY).unwrap(), None);
    }

    #[tokio::test]
    async fn cache_ignores_and_replaces_an_old_format_document() {
        let tempdir = tempdir().unwrap();
        let documents = documents(&tempdir);
        let drawers = VersionedStore::new(Some("v1"));
        // What an older build wrote: the bare snapshot, no format or data version.
        let stale = derive_palace_graph(&[drawer("old", "ghost", None, None)]);
        documents
            .put_graph_document(&GraphDocument {
                graph_key: PALACE_GRAPH_KEY.to_owned(),
                payload: serde_json::to_value(&stale).unwrap(),
                updated_at: datetime!(2026-01-01 00:00:00 UTC),
            })
            .unwrap();
        assert_eq!(load_palace_graph(&documents).unwrap(), None);

        // A current-format document for another version is ignored too.
        let mut cache = PalaceGraphCache::new();
        let lookup = cache.snapshot(&drawers, &documents).await.unwrap();
        assert_eq!(lookup.source, PalaceGraphSource::Derived);
        assert!(!lookup.snapshot.nodes.contains_key("ghost"));
        let persisted = load_palace_graph(&documents).unwrap().unwrap();
        assert_eq!((persisted.format, persisted.data_version.as_str()), (PALACE_GRAPH_FORMAT, "v1"));

        persist_palace_graph(&documents, &stale, "v0", datetime!(2026-01-01 00:00:00 UTC)).unwrap();
        let mut fresh = PalaceGraphCache::new();
        let lookup = fresh.snapshot(&drawers, &documents).await.unwrap();
        assert_eq!(lookup.source, PalaceGraphSource::Derived);
        assert!(!lookup.snapshot.nodes.contains_key("ghost"));
    }

    #[tokio::test]
    async fn cache_reports_persistence_failures_without_failing() {
        let drawers = VersionedStore::new(Some("v1"));
        let mut cache = PalaceGraphCache::new();
        let lookup = cache.snapshot(&drawers, &FailingDocuments).await.unwrap();
        assert_eq!(lookup.source, PalaceGraphSource::Derived);
        assert_eq!(lookup.warnings.len(), 2, "{:?}", lookup.warnings);
        assert!(lookup.snapshot.nodes.contains_key("shared"));
        // The in-memory snapshot still serves the next call.
        let again = cache.snapshot(&drawers, &FailingDocuments).await.unwrap();
        assert_eq!(again.source, PalaceGraphSource::Memory);
    }

    fn drawer(wing: &str, room: &str, hall: Option<&str>, date: Option<Date>) -> DrawerRecord {
        DrawerRecord {
            id: DrawerId::new(format!("{wing}/{room}/0")).unwrap(),
            wing: wing.try_into().unwrap(),
            room: room.try_into().unwrap(),
            hall: hall.map(str::to_owned),
            date,
            source_file: "fixture.txt".to_owned(),
            chunk_index: 0,
            ingest_mode: "tests".to_owned(),
            extract_mode: None,
            added_by: "tests".to_owned(),
            filed_at: datetime!(2026-04-12 00:00:00 UTC),
            importance: None,
            emotional_weight: None,
            weight: None,
            content: "payload".to_owned(),
            content_hash: "hash".to_owned(),
            embedding: Vec::new(),
            locator: None,
            view_metadata: None,
            provenance: None,
        }
    }
}
