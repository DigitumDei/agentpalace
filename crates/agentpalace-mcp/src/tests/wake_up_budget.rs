//! Wake-up response budget (#146): fixtures, the size measurement, and the policy tests.
//!
//! The measurement test prints a per-section table; run it with
//! `cargo test -p agentpalace-mcp --locked wake_up_budget_measurement -- --nocapture`.

use super::*;

/// One diary drawer by `agent`, last written at `filed_at`, with a body of `body_len` characters
/// (the legacy summary is the first 400 characters of the body).
fn busy_diary_drawer(
    index: usize,
    agent: &str,
    filed_at: OffsetDateTime,
    body_len: usize,
) -> DrawerRecord {
    let head = format!("SESSION:{agent}.entry-{index:04} ");
    let filler = "worked on the federation backlog and recorded follow-ups; ";
    let mut content = head;
    while content.len() < body_len {
        content.push_str(filler);
    }
    content.truncate(body_len);
    let mut drawer = test_diary_drawer(&format!("diary_busy_{index:04}"), &content, filed_at);
    drawer.added_by = agent.to_owned();
    drawer
}

async fn put_drawers(harness: &TestHarness, drawers: Vec<DrawerRecord>) {
    let runtime = harness.server.runtime.lock().await;
    runtime.storage.drawer_store().put_drawers(&drawers, DuplicateStrategy::Error).await.unwrap();
}

/// `count` diary entries in the last 20 hours, spread over `agents`, newest first by index.
async fn seed_busy_diary(harness: &TestHarness, count: usize, agents: usize, body_len: usize) {
    let now = OffsetDateTime::now_utc();
    let drawers = (0..count)
        .map(|index| {
            let agent = format!("agent-{}", index % agents);
            let filed_at = now - Duration::seconds(i64::try_from(index).unwrap() * 4 * 60 + 30);
            busy_diary_drawer(index, &agent, filed_at, body_len)
        })
        .collect();
    put_drawers(harness, drawers).await;
}

/// `count` drawer writes in `wing` through the tool surface, so each logs a change event.
async fn seed_project_changes(harness: &TestHarness, wing: &str, count: usize) {
    for index in 0..count {
        let response = harness
            .server
            .handle_request(tool_call(
                70_000 + i64::try_from(index).unwrap(),
                "agentpalace_add_drawer",
                json!({
                    "wing": wing,
                    "room": "notes",
                    "content": format!(
                        "Project change number {index} in {wing} for the wake-up budget fixture."
                    ),
                    "added_by": "budget-agent",
                    "allow_near_duplicate": true,
                }),
            ))
            .await;
        assert_eq!(decode_tool_payload(&response).unwrap()["success"], true, "{response}");
    }
}

/// `wings` extra wings with `per_wing` drawers each (wing `n` holds `per_wing + n % 7` drawers so
/// the counts differ).
async fn seed_many_wings(harness: &TestHarness, wings: usize, per_wing: usize) {
    let now = datetime!(2026-04-11 09:00:00 UTC);
    let mut drawers = Vec::new();
    for wing in 0..wings {
        for index in 0..per_wing + wing % 7 {
            let mut drawer = test_diary_drawer(
                &format!("wing_many_{wing:02}/notes/{index:04}"),
                &format!("Many-wings fixture drawer {index} in wing {wing}."),
                now,
            );
            drawer.wing = WingId::new(format!("wing_many_{wing:02}")).unwrap();
            drawer.room = RoomId::new("notes").unwrap();
            drawer.ingest_mode = "fixtures".to_owned();
            drawer.source_file = "fixture.md".to_owned();
            drawers.push(drawer);
        }
    }
    put_drawers(harness, drawers).await;
}

/// Terminal replication failures: `(remote, error, count)` triples, written oldest first.
async fn seed_failures(harness: &TestHarness, spec: &[(&str, &str, usize)]) {
    let runtime = harness.server.runtime.lock().await;
    let outbox = &runtime.outbox;
    let mut serial = 0usize;
    for (remote, error, count) in spec {
        for _ in 0..*count {
            serial += 1;
            let op = outbox
                .enqueue(&NewOutboxOperation {
                    created_by: "budget-test".to_owned(),
                    idempotency_key: format!("budget-failure-{serial:04}"),
                    mutation_kind: "drawer_added".to_owned(),
                    entity_id: format!("wing_fed/notes/{serial:04}"),
                    destination_remote: (*remote).to_owned(),
                    ordering_key: format!("budget-order-{serial:04}"),
                    payload: json!({"request": {"content": "replicated drawer"}}),
                    max_attempts: 3,
                })
                .unwrap();
            let RevisionedWrite::Applied(op) =
                outbox.activate(&op.operation_id, op.revision).unwrap()
            else {
                panic!("activate conflicted");
            };
            let RevisionedWrite::Applied(op) = outbox
                .claim_by_id(&op.operation_id, "budget-worker", op.revision, Duration::minutes(5))
                .unwrap()
            else {
                panic!("claim conflicted");
            };
            let RevisionedWrite::Applied(_) =
                outbox.fail(&op.operation_id, "budget-worker", op.revision, error).unwrap()
            else {
                panic!("fail conflicted");
            };
        }
    }
}

/// Change events a mock remote returns: `count` events, a minute apart, in the last hour.
fn remote_events(remote: &str, count: usize) -> Vec<agentpalace_federation::ChangeEventDto> {
    let base = OffsetDateTime::now_utc() - Duration::hours(1);
    (0..count)
        .map(|index| agentpalace_federation::ChangeEventDto {
            event_type: "drawer_added".to_owned(),
            occurred_at: format_rfc3339(base + Duration::minutes(i64::try_from(index).unwrap()))
                .unwrap(),
            entity_id: format!("wing_{remote}/notes/{index:04}"),
            actor: Some(format!("{remote}-agent")),
            details: Some(json!({"wing": format!("wing_{remote}"), "room": "notes"})),
        })
        .collect()
}

async fn harness_with_remotes(names: &[&str], events_per_remote: usize) -> TestHarness {
    let mut remotes: BTreeMap<String, Arc<dyn agentpalace_remote::RemoteApi>> = BTreeMap::new();
    for name in names {
        remotes.insert(
            (*name).to_owned(),
            Arc::new(LibMockRemote {
                changes_events: remote_events(name, events_per_remote),
                ..LibMockRemote::default()
            }),
        );
    }
    test_harness_with_mock_router(make_lib_router(remotes)).await
}

async fn wake_up(harness: &TestHarness, arguments: Value) -> Value {
    let response =
        harness.server.handle_request(tool_call(71_000, "agentpalace_wake_up", arguments)).await;
    decode_tool_payload(&response).unwrap_or_else(|| panic!("wake-up failed: {response}"))
}

/// Size of a value as the tool serializes its response text.
fn pretty_len(value: &Value) -> usize {
    serde_json::to_string_pretty(value).unwrap().len()
}

fn remote_event_count(payload: &Value) -> usize {
    payload["remote_changes"].as_object().map_or(0, |remotes| {
        remotes.values().map(|remote| remote["events"].as_array().map_or(0, Vec::len)).sum()
    })
}

/// `(section, bytes, entries)` for one wake-up response. Bytes are each section pretty-printed
/// on its own, so they do not add up exactly to the total.
fn measure(payload: &Value) -> Vec<(&'static str, usize, usize)> {
    let len = |value: &Value| value.as_array().map_or(0, Vec::len);
    let identity = pretty_len(&payload["identity_path"]) + pretty_len(&payload["identity"]);
    vec![
        ("identity + path", identity, 1),
        ("identity_packet", pretty_len(&payload["identity_packet"]), 1),
        ("status (whole)", pretty_len(&payload["status"]), 1),
        (
            "status.protocol + aaak",
            pretty_len(&payload["status"]["protocol"])
                + pretty_len(&payload["status"]["aaak_dialect"]),
            1,
        ),
        (
            "status.wings",
            pretty_len(&payload["status"]["wings"]),
            payload["status"]["wings"].as_object().map_or(0, serde_json::Map::len),
        ),
        (
            "status.replication.failures",
            pretty_len(&payload["status"]["replication"]["recent_terminal_failures"]),
            len(&payload["status"]["replication"]["recent_terminal_failures"]),
        ),
        ("latest_changes", pretty_len(&payload["latest_changes"]), len(&payload["latest_changes"])),
        (
            "current_project",
            pretty_len(&payload["current_project"]),
            len(&payload["current_project"]["changes"]),
        ),
        ("diary", pretty_len(&payload["diary"]), len(&payload["diary"]["entries"])),
        ("remote_changes", pretty_len(&payload["remote_changes"]), remote_event_count(payload)),
        ("budget object", pretty_len(&payload["budget"]), 0),
        ("TOTAL (response text)", pretty_len(payload), 0),
    ]
}

fn print_measurement(fixture: &str, mode: &str, payload: &Value) {
    println!("\n### {fixture} — {mode}");
    println!("| section | bytes | ~tokens (bytes/4) | entries |");
    println!("|---|---:|---:|---:|");
    for (section, bytes, entries) in measure(payload) {
        println!("| {section} | {bytes} | {} | {entries} |", bytes / 4);
    }
}

/// Step 1 of #146: serialized size per section for the four reference fixtures. It asserts
/// only that each fixture produced what it was built to produce; the numbers are printed.
#[tokio::test]
async fn wake_up_budget_measurement() {
    let modes: [(&str, Value); 2] = [
        ("default arguments", json!({"agent_name": "agent-0", "wing": "wing_busy_project"})),
        (
            "largest budget (budget_bytes 262144, diary_max 100)",
            json!({
                "agent_name": "agent-0",
                "wing": "wing_busy_project",
                "budget_bytes": 262_144,
                "diary_max": 100
            }),
        ),
    ];

    // Quiet palace: the seeded fixture drawers, two diary entries, a short identity.
    let quiet = test_harness().await;
    seed_busy_diary(&quiet, 2, 2, 240).await;
    seed_project_changes(&quiet, "wing_busy_project", 3).await;
    // Busy day: 300 diary entries in the window across five agents, plus project traffic.
    let busy = test_harness().await;
    seed_busy_diary(&busy, 300, 5, 240).await;
    seed_project_changes(&busy, "wing_busy_project", 12).await;
    // Many wings: 60 extra wings.
    let wings = test_harness().await;
    seed_many_wings(&wings, 60, 2).await;
    seed_project_changes(&wings, "wing_busy_project", 3).await;
    // Several remotes with a replication failure backlog.
    let remotes = harness_with_remotes(&["hub", "lab", "nas"], 8).await;
    seed_busy_diary(&remotes, 10, 2, 240).await;
    seed_project_changes(&remotes, "wing_busy_project", 3).await;
    seed_failures(
        &remotes,
        &[
            ("hub", "remote rejected the write: wing is read-only", 12),
            ("lab", "remote rejected the write: payload exceeds limit", 9),
            ("nas", "remote rejected the write: unknown wing", 7),
            ("hub", "remote rejected the write: schema mismatch", 6),
            ("lab", "remote rejected the write: wing is read-only", 4),
            ("nas", "remote rejected the write: schema mismatch", 3),
            ("hub", "remote rejected the write: duplicate drawer id", 2),
        ],
    )
    .await;

    for (fixture, harness) in [
        ("quiet palace", &quiet),
        ("busy day", &busy),
        ("many wings", &wings),
        ("remotes", &remotes),
    ] {
        for (mode, arguments) in &modes {
            let payload = wake_up(harness, arguments.clone()).await;
            print_measurement(fixture, mode, &payload);
            assert!(payload["identity"].is_string());
        }
    }

    // Cost of one default call on the busy day. The counters are process-wide, so they are
    // exact only when this test runs on its own; the timing is a debug build's.
    crate::wake_up_budget::counters::take();
    let started = std::time::Instant::now();
    let payload = wake_up(&busy, modes[0].1.clone()).await;
    let elapsed = started.elapsed();
    let (renders, pretty_prints) = crate::wake_up_budget::counters::take();
    println!(
        "\nbusy day, default arguments: {} ms wall time, {renders} renders, \
         {pretty_prints} pretty-prints, {} bytes",
        elapsed.as_millis(),
        pretty_len(&payload)
    );
}

// ─── Policy tests ──────────────────────────────────────────────────────────────

/// The wake-up response text and its decoded payload.
async fn wake_up_text(harness: &TestHarness, arguments: Value) -> (String, Value) {
    let response =
        harness.server.handle_request(tool_call(71_001, "agentpalace_wake_up", arguments)).await;
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("wake-up failed: {response}"))
        .to_owned();
    let payload = serde_json::from_str(&text).unwrap();
    (text, payload)
}

async fn call(harness: &TestHarness, name: &str, arguments: Value) -> Value {
    let response = harness.server.handle_request(tool_call(71_002, name, arguments)).await;
    decode_tool_payload(&response).unwrap_or_else(|| panic!("{name} failed: {response}"))
}

/// Follow an omission object's `retrieve` member.
async fn follow(harness: &TestHarness, omitted: &Value) -> Value {
    let tool =
        omitted["retrieve"]["tool"].as_str().unwrap_or_else(|| panic!("no retrieve: {omitted}"));
    call(harness, tool, omitted["retrieve"]["arguments"].clone()).await
}

fn entry_ids(entries: &Value) -> BTreeSet<String> {
    entries
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["entry_id"].as_str().unwrap().to_owned())
        .collect()
}

fn assert_within_budget(text: &str, payload: &Value, limit: usize) {
    assert_eq!(payload["budget"]["limit_bytes"], limit, "{}", payload["budget"]);
    assert_eq!(payload["budget"]["used_bytes"], text.len(), "used_bytes must be the response size");
    assert!(text.len() <= limit, "response {} bytes exceeds budget {limit}", text.len());
    assert_eq!(payload["budget"]["over_budget"], false);
}

#[tokio::test]
async fn default_budget_bounds_a_busy_day_and_reports_omitted_diary_entries() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 300, 5, 240).await;

    let (text, payload) = wake_up_text(&harness, json!({"agent_name": "agent-0"})).await;

    assert_within_budget(&text, &payload, 16_384);
    let entries = payload["diary"]["entries"].as_array().unwrap();
    assert!(!entries.is_empty() && entries.len() <= 20, "diary cap: {}", entries.len());
    assert_eq!(payload["diary"]["total"], 300);
    assert_eq!(payload["diary"]["showing"], entries.len());
    assert_eq!(payload["diary"]["omitted"]["count"], 300 - entries.len());
    assert_eq!(payload["budget"]["sections"]["diary"]["returned"], entries.len());
    assert_eq!(payload["budget"]["sections"]["diary"]["omitted"], 300 - entries.len());
    // Newest first, across agents: the newest entries are entry-0000, entry-0001, ...
    for (index, entry) in entries.iter().enumerate() {
        assert_eq!(entry["entry_id"], format!("diary_busy_{index:04}"));
    }
    let agents: BTreeSet<&str> =
        entries.iter().map(|entry| entry["agent"].as_str().unwrap()).collect();
    assert_eq!(agents.len(), 5, "all five agents are represented: {agents:?}");
    assert!(payload["budget"]["mandatory_bytes"].as_u64().unwrap() < 16_384);
}

#[tokio::test]
async fn explicit_budget_and_diary_max_are_honoured() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 150, 3, 240).await;

    let (small_text, small) =
        wake_up_text(&harness, json!({"budget_bytes": 10_000, "diary_limit": 3})).await;
    assert_within_budget(&small_text, &small, 10_000);
    let small_count = small["diary"]["entries"].as_array().unwrap().len();
    assert!(small_count >= 3, "the diary_limit minimum is the floor: {small_count}");
    assert!(small_count < 20, "a 10 000-byte budget trims below the cap: {small_count}");
    assert_eq!(small["diary"]["omitted"]["count"], 150 - small_count);

    let (large_text, large) =
        wake_up_text(&harness, json!({"budget_bytes": 131_072, "diary_max": 100})).await;
    assert_within_budget(&large_text, &large, 131_072);
    assert_eq!(large["diary"]["entries"].as_array().unwrap().len(), 100);
    assert_eq!(large["diary"]["omitted"]["count"], 50);
}

#[tokio::test]
async fn budget_and_diary_max_are_clamped() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 120, 2, 120).await;

    let (_, low) =
        wake_up_text(&harness, json!({"budget_bytes": 10, "diary_max": 0, "diary_limit": 0})).await;
    assert_eq!(low["budget"]["limit_bytes"], 4_096);
    assert!(low["diary"]["entries"].as_array().unwrap().len() <= 1, "diary_max 0 clamps to 1");

    let (_, high) =
        wake_up_text(&harness, json!({"budget_bytes": 10_000_000, "diary_max": 1_000})).await;
    assert_eq!(high["budget"]["limit_bytes"], 262_144);
    assert_eq!(high["diary"]["entries"].as_array().unwrap().len(), 100, "diary_max clamps to 100");
}

#[tokio::test]
async fn diary_limit_larger_than_diary_max_stays_a_minimum() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 40, 2, 240).await;

    let (_, payload) =
        wake_up_text(&harness, json!({"diary_limit": 15, "diary_max": 5, "budget_bytes": 65_536}))
            .await;
    assert_eq!(payload["diary"]["entries"].as_array().unwrap().len(), 15);
    assert_eq!(payload["diary"]["omitted"]["count"], 25);

    // Even the smallest budget keeps the diary_limit minimum.
    let (_, tight) =
        wake_up_text(&harness, json!({"diary_limit": 15, "diary_max": 5, "budget_bytes": 4_096}))
            .await;
    assert_eq!(tight["diary"]["entries"].as_array().unwrap().len(), 15);
    assert_eq!(tight["budget"]["over_budget"], true);
}

#[tokio::test]
async fn diary_since_window_interacts_with_the_cap_and_retrieval() {
    let harness = test_harness().await;
    let base = datetime!(2026-04-01 00:00:00 UTC);
    let drawers = (0..30)
        .map(|index| {
            let minutes = i64::try_from(29 - index).unwrap();
            busy_diary_drawer(index, "agent-w", base + Duration::minutes(minutes), 120)
        })
        .collect();
    put_drawers(&harness, drawers).await;

    // Entry `n` was written at minute 29 - n. The window from minute 18 holds entries 0..=11.
    let (_, narrow) = wake_up_text(
        &harness,
        json!({"diary_since": "2026-04-01T00:18:00Z", "diary_limit": 5, "budget_bytes": 65_536}),
    )
    .await;
    assert_eq!(narrow["diary"]["entries"].as_array().unwrap().len(), 12);
    assert_eq!(narrow["diary"]["total"], 12);
    assert!(narrow["diary"].get("omitted").is_none());

    // The whole window: the cap keeps the newest 20 and retrieval returns the other 10.
    let (_, wide) = wake_up_text(
        &harness,
        json!({"diary_since": "2026-04-01T00:00:00Z", "diary_limit": 5, "budget_bytes": 65_536}),
    )
    .await;
    assert_eq!(wide["diary"]["entries"].as_array().unwrap().len(), 20);
    assert_eq!(wide["diary"]["omitted"]["count"], 10);
    assert_eq!(wide["diary"]["omitted"]["retrieve"]["arguments"]["since"], "2026-04-01T00:00:00Z");
    let retrieved = follow(&harness, &wide["diary"]["omitted"]).await;
    let expected: BTreeSet<String> =
        (20..30).map(|index| format!("diary_busy_{index:04}")).collect();
    assert_eq!(entry_ids(&retrieved["entries"]), expected);
}

#[tokio::test]
async fn omitted_diary_entries_are_retrievable_without_gaps() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 300, 5, 240).await;

    let (_, payload) = wake_up_text(&harness, json!({})).await;
    let returned = entry_ids(&payload["diary"]["entries"]);
    let retrieved = follow(&harness, &payload["diary"]["omitted"]).await;
    let retrieved = entry_ids(&retrieved["entries"]);

    let all: BTreeSet<String> = (0..300).map(|index| format!("diary_busy_{index:04}")).collect();
    let union: BTreeSet<String> = returned.union(&retrieved).cloned().collect();
    assert_eq!(union, all, "returned + retrieved must cover every diary entry in the window");
    assert_eq!(retrieved.len(), 300 - returned.len(), "no overlap when timestamps are distinct");
}

#[tokio::test]
async fn diary_retrieval_covers_entries_that_share_a_timestamp() {
    let harness = test_harness().await;
    let at = OffsetDateTime::now_utc() - Duration::hours(1);
    let drawers = (0..30).map(|index| busy_diary_drawer(index, "agent-t", at, 120)).collect();
    put_drawers(&harness, drawers).await;

    let (_, payload) = wake_up_text(&harness, json!({"budget_bytes": 65_536})).await;
    let returned = entry_ids(&payload["diary"]["entries"]);
    assert_eq!(returned.len(), 20);
    let retrieved = entry_ids(&follow(&harness, &payload["diary"]["omitted"]).await["entries"]);
    let union: BTreeSet<String> = returned.union(&retrieved).cloned().collect();
    assert_eq!(union.len(), 30, "ties at the boundary are returned, not lost");
}

#[tokio::test]
async fn replication_failures_are_grouped_capped_and_retrievable() {
    let harness = harness_with_remotes(&["hub", "lab", "nas"], 2).await;
    let spec: [(&str, &str, usize); 7] = [
        ("hub", "error A", 12),
        ("lab", "error B", 9),
        ("nas", "error C", 7),
        ("hub", "error D", 6),
        ("lab", "error A", 4),
        ("nas", "error D", 3),
        ("hub", "error E", 2),
    ];
    seed_failures(&harness, &spec).await;

    let (_, payload) = wake_up_text(&harness, json!({"budget_bytes": 65_536})).await;
    let groups = payload["status"]["replication"]["recent_terminal_failures"].as_array().unwrap();
    assert_eq!(groups.len(), 5);
    // Written oldest first, so the newest group is the last spec entry.
    assert_eq!(groups[0]["remote"], "hub");
    assert_eq!(groups[0]["last_error"], "error E");
    assert_eq!(groups[0]["count"], 2);
    assert_eq!(groups[0]["newest_failed_at"], groups[0]["failed_at"]);
    let omitted = &payload["status"]["replication"]["recent_terminal_failures_omitted"];
    assert_eq!(omitted["count"], 2);
    assert_eq!(omitted["operations"], 12 + 9);
    assert_eq!(omitted["retrieve"]["arguments"]["failure_limit"], 43);

    let status = follow(&harness, omitted).await;
    let failures = status["replication"]["recent_terminal_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 43);
    for (remote, error, count) in spec {
        let listed = failures
            .iter()
            .filter(|failure| failure["remote"] == remote && failure["last_error"] == error)
            .count();
        assert_eq!(listed, count, "{remote}/{error}");
    }
    let shown: u64 = groups.iter().map(|group| group["count"].as_u64().unwrap()).sum();
    assert_eq!(shown + omitted["operations"].as_u64().unwrap(), 43);
}

#[tokio::test]
async fn many_wings_keep_the_largest_thirty_and_sum_the_rest() {
    let harness = test_harness().await;
    seed_many_wings(&harness, 60, 2).await;

    let (_, payload) = wake_up_text(&harness, json!({"budget_bytes": 65_536})).await;
    let status = call(&harness, "agentpalace_status", json!({})).await;
    let all = status["wings"].as_object().unwrap();
    let kept = payload["status"]["wings"].as_object().unwrap();
    assert_eq!(kept.len(), 30);
    assert_eq!(payload["status"]["total_drawers"], status["total_drawers"]);

    let mut sorted: Vec<(&String, u64)> =
        all.iter().map(|(name, count)| (name, count.as_u64().unwrap())).collect();
    sorted.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(right.0)));
    let largest: BTreeSet<&String> = sorted.iter().take(30).map(|(name, _)| *name).collect();
    assert_eq!(kept.keys().collect::<BTreeSet<_>>(), largest);

    let omitted = &payload["status"]["wings_omitted"];
    assert_eq!(omitted["count"], all.len() - 30);
    let omitted_drawers: u64 = sorted.iter().skip(30).map(|(_, count)| count).sum();
    assert_eq!(omitted["drawers"], omitted_drawers);
    // Following `retrieve` lists every wing.
    let retrieved = follow(&harness, omitted).await;
    assert_eq!(retrieved["wings"].as_object().unwrap().len(), all.len());
}

#[tokio::test]
async fn oversized_mandatory_content_is_returned_whole_with_sections_at_floor() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 40, 2, 240).await;
    seed_project_changes(&harness, "wing_budget_project", 5).await;
    seed_project_changes(&harness, "wing_elsewhere", 2).await;
    seed_many_wings(&harness, 14, 1).await;
    let (_, full) = wake_up_text(
        &harness,
        json!({"wing": "wing_budget_project", "diary_limit": 3, "budget_bytes": 262_144}),
    )
    .await;
    let identity_path = harness.server.runtime.lock().await.identity_path();
    let identity = format!(
        "## L0 - IDENTITY\n{}",
        "Durable identity line that must survive. ".repeat(600).trim_end()
    );
    fs::write(&identity_path, format!("{identity}\n")).unwrap();

    let (text, payload) =
        wake_up_text(&harness, json!({"wing": "wing_budget_project", "diary_limit": 3})).await;

    assert_eq!(payload["identity"].as_str().unwrap(), identity, "identity intact, byte for byte");
    assert_eq!(payload["status"]["protocol"], PALACE_PROTOCOL);
    assert_eq!(payload["status"]["aaak_dialect"], AAAK_SPEC);
    assert!(payload["status"]["palace_id"].is_string());
    assert_eq!(payload["budget"]["over_budget"], true);
    assert!(payload["budget"]["mandatory_bytes"].as_u64().unwrap() > 16_384);
    assert_eq!(payload["budget"]["used_bytes"], text.len());
    assert_eq!(payload["diary"]["entries"].as_array().unwrap().len(), 3, "diary floor");
    assert!(payload["latest_changes"].as_array().unwrap().is_empty());
    // Project floor: the 3 newest of the 5 project changes.
    let full_project = full["current_project"]["changes"].as_array().unwrap();
    assert_eq!(full_project.len(), 5);
    assert_eq!(
        payload["current_project"]["changes"].as_array().unwrap().as_slice(),
        &full_project[2..]
    );
    assert_eq!(payload["current_project"]["omitted"]["count"], 2);
    // Wings floor: the 10 largest.
    let full_wings = full["status"]["wings"].as_object().unwrap();
    assert!(full_wings.len() > 10, "fixture has more wings than the floor");
    assert_eq!(payload["status"]["wings"].as_object().unwrap().len(), 10);
    assert_eq!(payload["status"]["wings_omitted"]["count"], full_wings.len() - 10);
    assert!(payload["latest_changes_omitted"]["count"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn busy_day_keeps_the_project_and_wing_floors_and_trims_the_diary_instead() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 300, 5, 240).await;
    seed_project_changes(&harness, "wing_budget_project", 6).await;

    let (_, full) =
        wake_up_text(&harness, json!({"wing": "wing_budget_project", "budget_bytes": 262_144}))
            .await;
    let full_project = full["current_project"]["changes"].as_array().unwrap();
    assert_eq!(full_project.len(), 6);
    let all_wings = full["status"]["wings"].as_object().unwrap().len();
    assert!(all_wings <= 10);

    let (text, payload) = wake_up_text(&harness, json!({"wing": "wing_budget_project"})).await;
    assert_within_budget(&text, &payload, 16_384);
    assert_eq!(
        payload["current_project"]["changes"].as_array().unwrap().as_slice(),
        &full_project[3..],
        "exactly the 3 newest project changes"
    );
    assert_eq!(payload["current_project"]["omitted"]["count"], 3);
    assert_eq!(payload["status"]["wings"].as_object().unwrap().len(), all_wings, "all wings");
    assert!(payload["status"].get("wings_omitted").is_none());

    // The diary gave way instead: fewer entries than without a project wing.
    let (_, no_project) = wake_up_text(&harness, json!({})).await;
    let with_floors = payload["diary"]["entries"].as_array().unwrap().len();
    let without = no_project["diary"]["entries"].as_array().unwrap().len();
    assert!(with_floors >= 10, "diary_limit floor: {with_floors}");
    assert!(with_floors < without, "diary trimmed further: {with_floors} vs {without}");
}

#[tokio::test]
async fn a_project_with_fewer_changes_than_the_floor_keeps_them_all() {
    let harness = test_harness().await;
    seed_busy_diary(&harness, 300, 5, 240).await;
    seed_project_changes(&harness, "wing_budget_project", 2).await;

    let (_, payload) = wake_up_text(&harness, json!({"wing": "wing_budget_project"})).await;
    assert_eq!(payload["current_project"]["changes"].as_array().unwrap().len(), 2);
    assert!(payload["current_project"].get("omitted").is_none());
}

#[tokio::test]
async fn an_event_shown_for_the_current_project_is_not_repeated_in_latest_changes() {
    let harness = test_harness().await;
    seed_project_changes(&harness, "wing_budget_project", 2).await;
    seed_project_changes(&harness, "wing_elsewhere", 1).await;

    let (_, payload) = wake_up_text(&harness, json!({"wing": "wing_budget_project"})).await;
    let project = payload["current_project"]["changes"].as_array().unwrap();
    let latest = payload["latest_changes"].as_array().unwrap();
    assert_eq!(project.len(), 2);
    assert!(project.iter().all(|event| !latest.contains(event)), "{payload}");
    assert!(latest.iter().any(|event| event["details"]["wing"] == "wing_elsewhere"));
    assert_eq!(payload["budget"]["sections"]["latest_changes"]["repeated_in_current_project"], 2);
}

#[tokio::test]
async fn omitted_changes_are_retrievable_without_gaps() {
    let harness = test_harness().await;
    seed_project_changes(&harness, "wing_budget_project", 16).await;
    seed_project_changes(&harness, "wing_elsewhere", 8).await;
    let arguments = |budget: usize| {
        json!({
            "wing": "wing_budget_project",
            "latest_limit": 16,
            "project_limit": 16,
            "diary_limit": 0,
            "budget_bytes": budget,
        })
    };
    let (_, full) = wake_up_text(&harness, arguments(262_144)).await;
    let full_latest = full["latest_changes"].as_array().unwrap().clone();
    let full_project = full["current_project"]["changes"].as_array().unwrap().clone();
    assert_eq!(full_project.len(), 16);
    assert!(!full_latest.is_empty());

    for budget in [4_096, 8_000, 14_000] {
        let (_, payload) = wake_up_text(&harness, arguments(budget)).await;
        let project = payload["current_project"]["changes"].as_array().unwrap();
        assert!(project.len() >= 3, "budget {budget}: project floor");
        assert_eq!(project.as_slice(), &full_project[16 - project.len()..], "newest kept");
        for (kept, full, omitted) in [
            (&payload["latest_changes"], &full_latest, &payload["latest_changes_omitted"]),
            (
                &payload["current_project"]["changes"],
                &full_project,
                &payload["current_project"]["omitted"],
            ),
        ] {
            let kept = kept.as_array().unwrap();
            let dropped: Vec<&Value> = full.iter().filter(|event| !kept.contains(event)).collect();
            if dropped.is_empty() {
                assert!(omitted.is_null(), "nothing dropped, no omission object: {omitted}");
                continue;
            }
            assert_eq!(omitted["count"], dropped.len(), "budget {budget}");
            assert!(omitted.get("complete").is_none(), "retrieval reaches every event");
            let retrieved = follow(&harness, omitted).await;
            let events = retrieved["events"].as_array().unwrap();
            for event in dropped {
                assert!(events.contains(event), "budget {budget}: {event} not retrieved");
            }
        }
    }
}

#[tokio::test]
async fn trimmed_remote_changes_are_retrievable() {
    let harness = harness_with_remotes(&["hub", "lab", "nas"], 8).await;
    seed_busy_diary(&harness, 30, 3, 120).await;

    let (_, full) = wake_up_text(&harness, json!({"budget_bytes": 262_144})).await;
    assert_eq!(remote_event_count(&full), 24);
    let (text, payload) = wake_up_text(&harness, json!({"budget_bytes": 14_000})).await;
    assert_within_budget(&text, &payload, 14_000);
    let omitted = &payload["remote_changes_omitted"];
    let dropped = 24 - remote_event_count(&payload);
    assert!(dropped > 0, "remote changes are trimmed first");
    assert_eq!(omitted["count"], dropped);
    assert_eq!(payload["budget"]["sections"]["remote_changes"]["omitted"], dropped);

    let retrieved = follow(&harness, omitted).await;
    let events = retrieved["events"].as_array().unwrap();
    for remote in full["remote_changes"].as_object().unwrap().values() {
        for event in remote["events"].as_array().unwrap() {
            assert!(events.contains(event), "{event} not retrievable");
        }
    }
}

#[tokio::test]
async fn the_same_palace_and_arguments_give_the_same_response() {
    let harness = harness_with_remotes(&["hub", "lab"], 8).await;
    seed_busy_diary(&harness, 120, 4, 240).await;
    seed_project_changes(&harness, "wing_budget_project", 12).await;
    seed_failures(&harness, &[("hub", "error A", 5), ("lab", "error B", 3)]).await;

    let arguments = json!({"wing": "wing_budget_project", "agent_name": "agent-1"});
    let strip = |mut payload: Value| {
        // Timestamps the tool generates from the clock.
        payload["identity_packet"]["compiled_at"] = Value::Null;
        payload["budget"]["used_bytes"] = Value::Null;
        payload["diary"]["since"] = Value::Null;
        if let Some(retrieve) = payload["diary"]["omitted"].get_mut("retrieve") {
            retrieve["arguments"]["since"] = Value::Null;
        }
        if let Some(retrieve) = payload["remote_changes_omitted"].get_mut("retrieve") {
            retrieve["arguments"]["since"] = Value::Null;
        }
        payload
    };
    let (_, first) = wake_up_text(&harness, arguments.clone()).await;
    let (_, second) = wake_up_text(&harness, arguments).await;
    assert!(first["diary"]["omitted"]["count"].as_u64().unwrap() > 0, "the budget trimmed");
    let (first, second) = (strip(first), strip(second));
    let mut differences = Vec::new();
    json_differences(&first, &second, "$", &mut differences);
    assert!(differences.is_empty(), "responses differ at {differences:?}");
}

/// JSON paths at which two values differ.
fn json_differences(left: &Value, right: &Value, path: &str, out: &mut Vec<String>) {
    match (left, right) {
        (Value::Object(l), Value::Object(r)) => {
            for key in l.keys().chain(r.keys()).collect::<BTreeSet<_>>() {
                json_differences(
                    l.get(key).unwrap_or(&Value::Null),
                    r.get(key).unwrap_or(&Value::Null),
                    &format!("{path}.{key}"),
                    out,
                );
            }
        }
        (Value::Array(l), Value::Array(r)) if l.len() == r.len() => {
            for (index, (l, r)) in l.iter().zip(r).enumerate() {
                json_differences(l, r, &format!("{path}[{index}]"), out);
            }
        }
        _ if left != right => out.push(format!("{path}: {left} != {right}")),
        _ => {}
    }
}
