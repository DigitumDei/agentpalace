//! Total response budget for `agentpalace_wake_up` (issue #146).
//!
//! Wake-up assembles several independently sized sections. This module bounds the whole
//! response:
//!
//! 1. **Section caps** (deterministic, applied first by the caller): the diary keeps at most
//!    `max(diary_max, diary_limit)` newest entries, `status.wings` keeps the 30 wings with the
//!    most drawers, and terminal replication failures are grouped by remote and error text with
//!    at most 5 groups.
//! 2. **Budget pass**: while the pretty-printed response is larger than the budget, whole
//!    entries are dropped, oldest first within a section, in [`Section::TRIM_ORDER`], until it
//!    fits or every section is at its floor. The floors keep the project context: the
//!    [`PROJECT_CHANGES_FLOOR`] newest `current_project.changes`, the [`WINGS_FLOOR`] largest
//!    wings, and the diary entries the `diary_limit` minimum guarantees; every other section
//!    can go to zero. Mandatory members (identity, identity packet,
//!    protocol and AAAK text, palace id, the `budget` object) live in the draft's base and are
//!    never touched.
//!
//! Every section that dropped anything gets an `omitted` object naming the tool call that
//! returns what was dropped. Trimming changes only the response, never stored data.

use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{McpError, ToolError, ToolResult, format_rfc3339};

/// Default `budget_bytes`.
pub(crate) const DEFAULT_BUDGET_BYTES: usize = 16_384;
/// Smallest accepted `budget_bytes`; smaller requests are raised to it.
pub(crate) const MIN_BUDGET_BYTES: usize = 4_096;
/// Largest accepted `budget_bytes`; larger requests are lowered to it.
pub(crate) const MAX_BUDGET_BYTES: usize = 262_144;
/// Default `diary_max`.
pub(crate) const DEFAULT_DIARY_MAX: usize = 20;
/// Largest accepted `diary_max`.
pub(crate) const MAX_DIARY_MAX: usize = 100;
/// `status.wings` keeps this many wings, those with the most drawers.
pub(crate) const WINGS_CAP: usize = 30;
/// The budget pass never trims `status.wings` below this many (the largest) wings.
pub(crate) const WINGS_FLOOR: usize = 10;
/// The budget pass never trims `current_project.changes` below this many (the newest) events.
pub(crate) const PROJECT_CHANGES_FLOOR: usize = 3;
/// At most this many replication failure groups are reported.
pub(crate) const FAILURE_GROUPS_CAP: usize = 5;
/// Wake-up groups this many of the most recent terminal replication failures. It is also the
/// largest `failure_limit` `agentpalace_status` accepts, so the `retrieve` call can return
/// every operation wake-up grouped.
pub(crate) const FAILURE_SCAN_LIMIT: usize = 100;
/// Most change events read when computing a change section's `retrieve.limit`.
pub(crate) const CHANGE_FEED_SCAN_LIMIT: usize = 10_000;

const MEASURED_AS: &str =
    "UTF-8 bytes of this response as the tool returns it (pretty-printed JSON text)";

/// Trimmable wake-up sections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    RemoteChanges,
    LatestChanges,
    ReplicationFailures,
    StatusWings,
    ProjectChanges,
    Diary,
}

impl Section {
    /// The order in which the budget pass empties sections.
    pub(crate) const TRIM_ORDER: [Self; 6] = [
        Self::RemoteChanges,
        Self::LatestChanges,
        Self::ReplicationFailures,
        Self::StatusWings,
        Self::ProjectChanges,
        Self::Diary,
    ];

    /// Key of this section in `budget.sections`.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::RemoteChanges => "remote_changes",
            Self::LatestChanges => "latest_changes",
            Self::ReplicationFailures => "replication_failures",
            Self::StatusWings => "status_wings",
            Self::ProjectChanges => "current_project_changes",
            Self::Diary => "diary",
        }
    }
}

/// The entries of one trimmable section, in display order, and the order the budget pass
/// removes them in.
#[derive(Debug, Default)]
pub(crate) struct Entries {
    items: Vec<Value>,
    /// Indices into `items`; the budget pass removes `removal_order[..trimmed]`.
    removal_order: Vec<usize>,
    /// Entries the budget pass never removes.
    floor: usize,
    trimmed: usize,
}

impl Entries {
    /// Entries listed oldest first (change feeds): the budget pass removes from the front, so
    /// the `floor` it never removes are the newest.
    pub(crate) fn ascending(items: Vec<Value>, floor: usize) -> Self {
        let removal_order = (0..items.len()).collect();
        let floor = floor.min(items.len());
        Self { items, removal_order, floor, trimmed: 0 }
    }

    /// Entries listed most important first (diary newest first, wings by size, failure groups
    /// newest first): the budget pass removes from the back, never below `floor`.
    pub(crate) fn descending(items: Vec<Value>, floor: usize) -> Self {
        let removal_order = (0..items.len()).rev().collect();
        let floor = floor.min(items.len());
        Self { items, removal_order, floor, trimmed: 0 }
    }

    /// Entries with an explicit removal order (`removal_order` must be a permutation of the
    /// item indices).
    pub(crate) fn with_order(items: Vec<Value>, removal_order: Vec<usize>) -> Self {
        Self { items, removal_order, floor: 0, trimmed: 0 }
    }

    fn can_trim(&self) -> bool {
        self.items.len() - self.trimmed > self.floor
    }

    fn kept_count(&self) -> usize {
        self.items.len() - self.trimmed
    }

    fn removed_mask(&self) -> Vec<bool> {
        let mut mask = vec![false; self.items.len()];
        for index in &self.removal_order[..self.trimmed] {
            mask[*index] = true;
        }
        mask
    }

    /// Kept entries with their indices, in display order.
    fn kept(&self) -> impl Iterator<Item = (usize, &Value)> {
        let mask = self.removed_mask();
        self.items.iter().enumerate().filter(move |(index, _)| !mask[*index])
    }

    /// Removed entries, in display order.
    fn removed(&self) -> Vec<&Value> {
        let mask = self.removed_mask();
        self.items
            .iter()
            .enumerate()
            .filter(|(index, _)| mask[*index])
            .map(|(_, item)| item)
            .collect()
    }

    pub(crate) fn first(&self) -> Option<&Value> {
        self.items.first()
    }
}

/// A rendered wake-up response.
#[derive(Debug)]
pub(crate) struct Rendered {
    /// The response; its actual size is `budget.used_bytes`.
    pub(crate) payload: Value,
    /// Size with clock-generated values at full width; the budget pass compares this, so the
    /// selection does not depend on how many digits the current time happens to need.
    pub(crate) measured: usize,
}

/// Change events read from `agentpalace_get_changes_since`'s local query with `since`, used to
/// compute the exact `limit` that reaches the newest omitted event (ties included).
#[derive(Debug)]
pub(crate) struct ChangeFeed {
    pub(crate) since: String,
    pub(crate) events: Vec<Value>,
}

/// The wake-up response before the budget pass.
#[derive(Debug)]
pub(crate) struct WakeUpDraft {
    /// The response with every trimmable section empty and no omission metadata.
    pub(crate) base: Value,
    pub(crate) limit_bytes: usize,
    pub(crate) remote: Entries,
    /// Remote name for each `remote` item.
    pub(crate) remote_names: Vec<String>,
    /// `since`/`limit` wake-up used for its remote fan-out.
    pub(crate) remote_since: String,
    pub(crate) remote_limit: usize,
    pub(crate) latest: Entries,
    /// Latest-change events left out because `current_project.changes` already shows them.
    pub(crate) latest_repeated: usize,
    pub(crate) latest_feed: Option<ChangeFeed>,
    pub(crate) failures: Entries,
    /// Failed operations in each `failures` group.
    pub(crate) failure_operations: Vec<usize>,
    /// Groups and operations the group cap dropped.
    pub(crate) failure_cap_groups: usize,
    pub(crate) failure_cap_operations: usize,
    /// Failed operations wake-up read and grouped.
    pub(crate) failures_scanned: usize,
    pub(crate) wings: Entries,
    /// Wings and drawers the wing cap dropped.
    pub(crate) wings_cap_count: usize,
    pub(crate) wings_cap_drawers: usize,
    pub(crate) project: Entries,
    pub(crate) project_wing: Option<String>,
    pub(crate) project_feed: Option<ChangeFeed>,
    pub(crate) diary: Entries,
    /// Last-update time of every entry the diary window selected, newest first (its length is
    /// the diary `total`; `diary.items` holds only the capped prefix).
    pub(crate) diary_updated: Vec<OffsetDateTime>,
    pub(crate) diary_since: String,
}

impl WakeUpDraft {
    /// Remove one more entry, from the first section in [`Section::TRIM_ORDER`] above its floor.
    /// Returns the section trimmed, or `None` when every section is at its floor.
    pub(crate) fn trim_one(&mut self) -> Option<Section> {
        for section in Section::TRIM_ORDER {
            let entries = self.entries_mut(section);
            if entries.can_trim() {
                entries.trimmed += 1;
                return Some(section);
            }
        }
        None
    }

    /// Trim every section to its floor (used when mandatory content alone is over budget).
    pub(crate) fn trim_to_floors(&mut self) {
        for section in Section::TRIM_ORDER {
            let entries = self.entries_mut(section);
            entries.trimmed = entries.items.len() - entries.floor;
        }
    }

    /// The `since` a change section's feed must be read from, when that section has dropped
    /// entries and its feed is not loaded yet.
    pub(crate) fn feed_needed(&self, section: Section) -> ToolResult<Option<OffsetDateTime>> {
        let (entries, feed) = match section {
            Section::LatestChanges => (&self.latest, &self.latest_feed),
            Section::ProjectChanges => (&self.project, &self.project_feed),
            _ => return Ok(None),
        };
        if feed.is_some() || entries.trimmed == 0 {
            return Ok(None);
        }
        entries.first().map(feed_since).transpose()
    }

    fn entries_mut(&mut self, section: Section) -> &mut Entries {
        match section {
            Section::RemoteChanges => &mut self.remote,
            Section::LatestChanges => &mut self.latest,
            Section::ReplicationFailures => &mut self.failures,
            Section::StatusWings => &mut self.wings,
            Section::ProjectChanges => &mut self.project,
            Section::Diary => &mut self.diary,
        }
    }

    /// Size of the response with every trimmable section empty and no omission metadata, the
    /// `budget` object included.
    pub(crate) fn mandatory_bytes(&self) -> ToolResult<usize> {
        let mut sections = Map::new();
        for section in Section::TRIM_ORDER {
            if section == Section::RemoteChanges && self.base.get("remote_changes").is_none() {
                continue;
            }
            sections
                .insert(section.key().to_owned(), json!({"bytes": 0, "returned": 0, "omitted": 0}));
        }
        let budget = self.budget_object(0, false, sections);
        Ok(attach_budget(at_full_width(&self.base), budget)?.1)
    }

    /// The response as currently trimmed, with its `budget` object, and its sizes.
    pub(crate) fn render(&self, mandatory_bytes: usize, over_budget: bool) -> ToolResult<Rendered> {
        #[cfg(test)]
        counters::bump(&counters::RENDERS);
        let mut payload = self.base.clone();
        let mut sections = Map::new();

        // remote_changes
        if let Some(remotes) = payload.get_mut("remote_changes").and_then(Value::as_object_mut) {
            for (index, event) in self.remote.kept() {
                let name = &self.remote_names[index];
                if let Some(events) = remotes
                    .get_mut(name)
                    .and_then(|remote| remote.get_mut("events"))
                    .and_then(Value::as_array_mut)
                {
                    events.push(event.clone());
                }
            }
            let bytes = pretty_len(&payload["remote_changes"])?;
            if self.remote.trimmed > 0 {
                let mut by_remote = Map::new();
                let mask = self.remote.removed_mask();
                for (index, name) in self.remote_names.iter().enumerate() {
                    if mask[index] {
                        let count = by_remote.get(name).and_then(Value::as_u64).unwrap_or(0);
                        by_remote.insert(name.clone(), json!(count + 1));
                    }
                }
                payload["remote_changes_omitted"] = json!({
                    "count": self.remote.trimmed,
                    "by_remote": by_remote,
                    "retrieve": {
                        "tool": "agentpalace_get_changes_since",
                        "arguments": {"since": self.remote_since, "limit": self.remote_limit},
                    },
                });
            }
            sections.insert(
                Section::RemoteChanges.key().to_owned(),
                section_stats(bytes, self.remote.kept_count(), self.remote.trimmed),
            );
        }

        // latest_changes
        payload["latest_changes"] = Value::Array(kept_values(&self.latest));
        let bytes = pretty_len(&payload["latest_changes"])?;
        if self.latest.trimmed > 0 {
            payload["latest_changes_omitted"] = change_omission(
                self.latest.trimmed,
                self.latest_feed.as_ref(),
                &self.latest.removed(),
            );
        }
        let mut latest_stats = section_stats(bytes, self.latest.kept_count(), self.latest.trimmed);
        latest_stats["repeated_in_current_project"] = json!(self.latest_repeated);
        sections.insert(Section::LatestChanges.key().to_owned(), latest_stats);

        // status.replication.recent_terminal_failures
        payload["status"]["replication"]["recent_terminal_failures"] =
            Value::Array(kept_values(&self.failures));
        let bytes = pretty_len(&payload["status"]["replication"]["recent_terminal_failures"])?;
        let failure_groups_omitted = self.failure_cap_groups + self.failures.trimmed;
        if failure_groups_omitted > 0 {
            let mask = self.failures.removed_mask();
            let trimmed_operations: usize = self
                .failure_operations
                .iter()
                .enumerate()
                .filter(|(index, _)| mask[*index])
                .map(|(_, operations)| operations)
                .sum();
            payload["status"]["replication"]["recent_terminal_failures_omitted"] = json!({
                "count": failure_groups_omitted,
                "operations": self.failure_cap_operations + trimmed_operations,
                "retrieve": {
                    "tool": "agentpalace_status",
                    "arguments": {"failure_limit": self.failures_scanned},
                },
            });
        }
        sections.insert(
            Section::ReplicationFailures.key().to_owned(),
            section_stats(bytes, self.failures.kept_count(), failure_groups_omitted),
        );

        // status.wings
        let mut wings = Map::new();
        for (_, wing) in self.wings.kept() {
            if let (Some(name), Some(count)) = (wing[0].as_str(), wing.get(1)) {
                wings.insert(name.to_owned(), count.clone());
            }
        }
        payload["status"]["wings"] = Value::Object(wings);
        let bytes = pretty_len(&payload["status"]["wings"])?;
        let wings_omitted = self.wings_cap_count + self.wings.trimmed;
        if wings_omitted > 0 {
            let trimmed_drawers: u64 =
                self.wings.removed().iter().filter_map(|wing| wing[1].as_u64()).sum();
            payload["status"]["wings_omitted"] = json!({
                "count": wings_omitted,
                "drawers": self.wings_cap_drawers as u64 + trimmed_drawers,
                "retrieve": {"tool": "agentpalace_status", "arguments": {}},
            });
        }
        sections.insert(
            Section::StatusWings.key().to_owned(),
            section_stats(bytes, self.wings.kept_count(), wings_omitted),
        );

        // current_project.changes
        payload["current_project"]["changes"] = Value::Array(kept_values(&self.project));
        let bytes = pretty_len(&payload["current_project"]["changes"])?;
        if self.project.trimmed > 0 {
            let mut omitted = change_omission(
                self.project.trimmed,
                self.project_feed.as_ref(),
                &self.project.removed(),
            );
            omitted["filter_wing"] = json!(self.project_wing);
            payload["current_project"]["omitted"] = omitted;
        }
        sections.insert(
            Section::ProjectChanges.key().to_owned(),
            section_stats(bytes, self.project.kept_count(), self.project.trimmed),
        );

        // diary
        let diary_total = self.diary_updated.len();
        let diary_kept = self.diary.kept_count();
        let diary_omitted = diary_total - diary_kept;
        if payload["diary"].get("entries").is_some() {
            payload["diary"]["entries"] = Value::Array(kept_values(&self.diary));
            if payload["diary"].get("showing").is_some() {
                payload["diary"]["showing"] = json!(diary_kept);
            }
        }
        let bytes = pretty_len(&payload["diary"]["entries"])?;
        if diary_omitted > 0 {
            payload["diary"]["omitted"] = json!({
                "count": diary_omitted,
                "retrieve": self.diary_retrieve(diary_kept)?,
            });
        }
        sections.insert(
            Section::Diary.key().to_owned(),
            section_stats(bytes, diary_kept, diary_omitted),
        );

        let budget = self.budget_object(mandatory_bytes, over_budget, sections);
        let measured = attach_budget(at_full_width(&payload), budget.clone())?.1;
        let (payload, _) = attach_budget(payload, budget)?;
        Ok(Rendered { payload, measured })
    }

    /// `agentpalace_diary_read` arguments returning every diary entry after the first `kept`.
    /// Every omitted entry is inside the window: the window rule adds older entries only while
    /// fewer than `diary_limit` are shown, and those are always kept. The inclusive `until` is
    /// the newest omitted entry's last update, so `last_n` also counts kept entries that share
    /// that exact time; those come back too.
    fn diary_retrieve(&self, kept: usize) -> ToolResult<Value> {
        let Some(newest_omitted) = self.diary_updated.get(kept).copied() else {
            return Ok(Value::Null);
        };
        let last_n =
            self.diary_updated.iter().filter(|updated| **updated <= newest_omitted).count();
        Ok(json!({
            "tool": "agentpalace_diary_read",
            "arguments": {
                "since": self.diary_since,
                "until": format_rfc3339(newest_omitted)?,
                "last_n": last_n,
            },
        }))
    }

    fn budget_object(
        &self,
        mandatory_bytes: usize,
        over_budget: bool,
        sections: Map<String, Value>,
    ) -> Value {
        json!({
            "limit_bytes": self.limit_bytes,
            "used_bytes": 0,
            "mandatory_bytes": mandatory_bytes,
            "over_budget": over_budget,
            "measured_as": MEASURED_AS,
            "sections": sections,
        })
    }
}

/// Group terminal replication failures (newest first) by remote and error text. Each group is
/// its newest operation with `count` and `newest_failed_at` added; groups are ordered by their
/// newest failure, newest first. Returns each group with its operation count.
pub(crate) fn group_failures(failures: &[Value]) -> Vec<(Value, usize)> {
    let mut groups: Vec<(Value, usize)> = Vec::new();
    for failure in failures {
        let key = (&failure["remote"], &failure["last_error"]);
        if let Some((_, count)) =
            groups.iter_mut().find(|(group, _)| (&group["remote"], &group["last_error"]) == key)
        {
            *count += 1;
        } else {
            groups.push((failure.clone(), 1));
        }
    }
    for (group, count) in &mut groups {
        group["count"] = json!(*count);
        group["newest_failed_at"] = group["failed_at"].clone();
    }
    groups
}

/// Remote fan-out events flattened to `(remote name, event)` in response order, and their
/// removal order: oldest `occurred_at` first (unparseable timestamps count as oldest), then
/// remote name, then position.
pub(crate) fn flatten_remote_events(remote_changes: &mut Value) -> (Vec<String>, Entries) {
    let mut names = Vec::new();
    let mut items = Vec::new();
    if let Some(remotes) = remote_changes.as_object_mut() {
        for (name, remote) in remotes.iter_mut() {
            if let Some(events) = remote.get_mut("events").and_then(Value::as_array_mut) {
                for event in events.drain(..) {
                    names.push(name.clone());
                    items.push(event);
                }
            }
        }
    }
    let mut order: Vec<usize> = (0..items.len()).collect();
    let occurred = |index: usize| {
        items[index]["occurred_at"]
            .as_str()
            .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok())
    };
    order.sort_by(|left, right| {
        let (l, r) = (occurred(*left), occurred(*right));
        l.is_some()
            .cmp(&r.is_some())
            .then(l.cmp(&r))
            .then_with(|| names[*left].cmp(&names[*right]))
            .then(left.cmp(right))
    });
    (names, Entries::with_order(items, order))
}

/// `since` for a change section's feed: one nanosecond before its oldest entry, because
/// `agentpalace_get_changes_since` returns events strictly after `since`.
fn feed_since(oldest: &Value) -> ToolResult<OffsetDateTime> {
    let raw = oldest["occurred_at"].as_str().unwrap_or_default();
    let occurred = OffsetDateTime::parse(raw, &Rfc3339).map_err(|error| {
        ToolError::Internal(McpError::TimeFormat(format!(
            "change event occurred_at `{raw}`: {error}"
        )))
    })?;
    Ok(occurred - Duration::nanoseconds(1))
}

/// The omission object of a change section: `count`, `retrieve`, and `complete: false` when
/// following `retrieve` does not reach every removed event.
fn change_omission(count: usize, feed: Option<&ChangeFeed>, removed: &[&Value]) -> Value {
    let (retrieve, complete) = change_retrieve(feed, removed);
    let mut omitted = json!({"count": count, "retrieve": retrieve});
    if !complete {
        omitted["complete"] = json!(false);
    }
    omitted
}

/// `agentpalace_get_changes_since` arguments for the removed events of a change section, and
/// whether they return every one of them. `since` is just before the oldest entry of the
/// section (always the first removed), and `limit` reaches the newest removed event in the feed
/// read with that `since`.
///
/// The feed read stops at [`CHANGE_FEED_SCAN_LIMIT`] events. When a section's events are spread
/// over more palace-wide events than that (a quiet project wing in a busy palace), the newest
/// removed events lie beyond the feed. `limit` then covers the whole feed, the result is
/// incomplete (`false`), and the caller pages on from the last event it receives with further
/// `agentpalace_get_changes_since` calls.
fn change_retrieve(feed: Option<&ChangeFeed>, removed: &[&Value]) -> (Value, bool) {
    let Some(feed) = feed else {
        return (Value::Null, false);
    };
    let mut limit = 0;
    let mut found = 0;
    for (index, event) in feed.events.iter().enumerate() {
        if removed.contains(&event) {
            limit = index + 1;
            found += 1;
        }
    }
    let complete = found >= removed.len();
    if !complete {
        limit = feed.events.len().max(limit);
    }
    let retrieve = json!({
        "tool": "agentpalace_get_changes_since",
        "arguments": {"since": feed.since, "limit": limit},
    });
    (retrieve, complete)
}

fn kept_values(entries: &Entries) -> Vec<Value> {
    entries.kept().map(|(_, item)| item.clone()).collect()
}

fn section_stats(bytes: usize, returned: usize, omitted: usize) -> Value {
    json!({"bytes": bytes, "returned": returned, "omitted": omitted})
}

/// Pretty-printed length, the form the tool returns its response in.
pub(crate) fn pretty_len(value: &Value) -> ToolResult<usize> {
    #[cfg(test)]
    counters::bump(&counters::PRETTY_PRINTS);
    serde_json::to_string_pretty(value)
        .map(|text| text.len())
        .map_err(|error| ToolError::Internal(McpError::Json(error)))
}

/// Members wake-up fills from the clock at call time. RFC 3339 output drops trailing zeros
/// from the fraction, so their width varies from call to call.
const CLOCK_GENERATED: [&str; 1] = ["/identity_packet/compiled_at"];
/// Width of a UTC RFC 3339 timestamp with nine fractional digits.
const FULL_TIMESTAMP_WIDTH: usize = "2026-01-01T00:00:00.000000000Z".len();

/// `payload` with each clock-generated timestamp replaced by a placeholder of at least full
/// width, for measuring.
fn at_full_width(payload: &Value) -> Value {
    let mut payload = payload.clone();
    for pointer in CLOCK_GENERATED {
        let width = payload.pointer(pointer).and_then(Value::as_str).map(str::len);
        if let (Some(width), Some(value)) = (width, payload.pointer_mut(pointer)) {
            *value = json!("0".repeat(width.max(FULL_TIMESTAMP_WIDTH)));
        }
    }
    payload
}

/// Insert `budget` with `used_bytes` equal to the size of the whole response, budget included.
/// The size depends only on the digit count of `used_bytes`, so this settles in a few passes.
fn attach_budget(mut payload: Value, mut budget: Value) -> ToolResult<(Value, usize)> {
    let mut used = 0;
    for _ in 0..8 {
        budget["used_bytes"] = json!(used);
        payload["budget"] = budget.clone();
        let size = pretty_len(&payload)?;
        if size == used {
            return Ok((payload, used));
        }
        used = size;
    }
    Err(ToolError::Internal(McpError::Execution("wake-up budget size did not settle".to_owned())))
}

/// Process-wide cost counters for the measurement test. Tool calls may run on another thread,
/// so these are global: the counts are exact only when that test runs on its own.
#[cfg(test)]
pub(crate) mod counters {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Calls to `WakeUpDraft::render`.
    pub(crate) static RENDERS: AtomicUsize = AtomicUsize::new(0);
    /// Pretty-prints of a value (whole response or a section) for measuring.
    pub(crate) static PRETTY_PRINTS: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn bump(counter: &AtomicUsize) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// `(renders, pretty_prints)` since the last call, resetting both.
    pub(crate) fn take() -> (usize, usize) {
        (RENDERS.swap(0, Ordering::Relaxed), PRETTY_PRINTS.swap(0, Ordering::Relaxed))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod unit_tests {
    use super::*;

    fn event(n: usize) -> Value {
        json!({"event_type": "drawer_added", "entity_id": format!("e{n}")})
    }

    #[test]
    fn change_retrieve_reaches_the_newest_removed_event() {
        let feed = ChangeFeed { since: "s".to_owned(), events: (0..6).map(event).collect() };
        let (removed_a, removed_b) = (event(1), event(3));
        let (retrieve, complete) = change_retrieve(Some(&feed), &[&removed_a, &removed_b]);
        assert!(complete);
        assert_eq!(retrieve["arguments"]["limit"], 4);
        let omitted = change_omission(2, Some(&feed), &[&removed_a, &removed_b]);
        assert!(omitted.get("complete").is_none());
    }

    #[test]
    fn change_retrieve_reports_incomplete_when_the_feed_scan_stops_short() {
        // The feed read stopped (at its scan limit) before the newest removed event.
        let feed = ChangeFeed { since: "s".to_owned(), events: (0..4).map(event).collect() };
        let (in_feed, beyond_feed) = (event(2), event(9));
        let (retrieve, complete) = change_retrieve(Some(&feed), &[&in_feed, &beyond_feed]);
        assert!(!complete);
        assert_eq!(retrieve["arguments"]["limit"], 4, "the whole feed is requested");
        let omitted = change_omission(2, Some(&feed), &[&in_feed, &beyond_feed]);
        assert_eq!(omitted["complete"], false);
    }

    #[test]
    fn ascending_entries_keep_the_newest_floor() {
        let mut entries = Entries::ascending(vec![json!(1), json!(2), json!(3), json!(4)], 3);
        assert!(entries.can_trim());
        entries.trimmed += 1;
        assert!(!entries.can_trim());
        assert_eq!(kept_values(&entries), vec![json!(2), json!(3), json!(4)]);
        let short = Entries::ascending(vec![json!(1), json!(2)], 3);
        assert!(!short.can_trim(), "fewer entries than the floor are all kept");
    }

    #[test]
    fn group_failures_counts_by_remote_and_error_and_keeps_newest_example() {
        let failures = vec![
            json!({"operation_id": "a", "remote": "hub", "last_error": "x", "failed_at": "t3"}),
            json!({"operation_id": "b", "remote": "lab", "last_error": "x", "failed_at": "t2"}),
            json!({"operation_id": "c", "remote": "hub", "last_error": "x", "failed_at": "t1"}),
            json!({"operation_id": "d", "remote": "hub", "last_error": "y", "failed_at": "t0"}),
        ];
        let groups = group_failures(&failures);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].0["operation_id"], "a");
        assert_eq!(groups[0].0["count"], 2);
        assert_eq!(groups[0].0["newest_failed_at"], "t3");
        assert_eq!(groups[0].1, 2);
        assert_eq!(groups[1].0["operation_id"], "b");
        assert_eq!(groups[2].0["operation_id"], "d");
    }

    #[test]
    fn attach_budget_reports_its_own_serialized_size() {
        let (payload, used) =
            attach_budget(json!({"a": "x".repeat(9_990)}), json!({"used_bytes": 0})).unwrap();
        assert_eq!(used, serde_json::to_string_pretty(&payload).unwrap().len());
        assert_eq!(payload["budget"]["used_bytes"], used);
    }

    #[test]
    fn clock_generated_timestamps_measure_at_one_width() {
        let short = json!({"identity_packet": {"compiled_at": "2026-12-04T20:13:33.1Z"}});
        let long = json!({"identity_packet": {"compiled_at": "2026-12-04T20:13:33.123456789Z"}});
        assert_eq!(
            pretty_len(&at_full_width(&short)).unwrap(),
            pretty_len(&at_full_width(&long)).unwrap()
        );
        assert!(pretty_len(&at_full_width(&short)).unwrap() >= pretty_len(&short).unwrap());
    }

    #[test]
    fn descending_entries_never_trim_below_floor() {
        let mut entries = Entries::descending(vec![json!(1), json!(2), json!(3)], 2);
        assert!(entries.can_trim());
        entries.trimmed += 1;
        assert!(!entries.can_trim());
        assert_eq!(kept_values(&entries), vec![json!(1), json!(2)]);
        assert_eq!(entries.removed(), vec![&json!(3)]);
    }
}
