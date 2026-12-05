//! `agentpalace_move_drawer` (issue #88): one drawer to another wing or room in one atomic
//! write, keeping its ID. The storage rules are unit-tested in `agentpalace-storage`
//! (`moves.rs`); these tests drive the tool end to end with stub embeddings.
//!
//! The stub embedder sorts text into keyword buckets; contents below avoid the bucket keywords
//! ("auth", "migration", "parity", "session", "diary", "ops", "rust", "cli") so they share the
//! catch-all bucket and an exact copy is always found by the duplicate search.

use super::*;

async fn call(harness: &TestHarness, name: &str, arguments: Value) -> Value {
    let response = harness.server.handle_request(tool_call(1, name, arguments)).await;
    decode_tool_payload(&response)
        .unwrap_or_else(|| panic!("`{name}` returned no payload: {response}"))
}

async fn call_error(harness: &TestHarness, name: &str, arguments: Value) -> String {
    let response = harness.server.handle_request(tool_call(1, name, arguments)).await;
    response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("`{name}` did not fail: {response}"))
        .to_owned()
}

async fn add(harness: &TestHarness, wing: &str, room: &str, content: &str) -> String {
    let payload = call(
        harness,
        "agentpalace_add_drawer",
        json!({"wing": wing, "room": room, "content": content, "added_by": "filer",
               "allow_near_duplicate": true}),
    )
    .await;
    assert_eq!(payload["success"], true, "add failed: {payload}");
    payload["drawer_id"].as_str().unwrap().to_owned()
}

async fn move_drawer(harness: &TestHarness, arguments: Value) -> Value {
    call(harness, "agentpalace_move_drawer", arguments).await
}

async fn get_drawer(harness: &TestHarness, drawer_id: &str) -> Value {
    call(harness, "agentpalace_get_drawer", json!({"drawer_id": drawer_id})).await
}

async fn wings(harness: &TestHarness) -> Value {
    call(harness, "agentpalace_list_wings", json!({})).await["wings"].clone()
}

async fn move_events(harness: &TestHarness) -> Vec<ChangeEvent> {
    let runtime = harness.server.runtime.lock().await;
    runtime
        .storage
        .operational_store()
        .get_recent_changes(200)
        .unwrap()
        .into_iter()
        .filter(|event| event.event_type == "drawer_moved")
        .collect()
}

fn details(event: &ChangeEvent) -> Value {
    serde_json::from_str(event.details_json.as_deref().unwrap()).unwrap()
}

/// Every stored row, in every view, by ID: compared before and after to show nothing was written.
async fn snapshot(harness: &TestHarness) -> Vec<DrawerRecord> {
    let runtime = harness.server.runtime.lock().await;
    let mut rows = runtime
        .storage
        .drawer_store()
        .list_drawers(&DrawerFilter { include_all_views: true, ..DrawerFilter::default() })
        .await
        .unwrap();
    rows.sort_by(|left, right| left.id.cmp(&right.id));
    rows
}

/// An authored drawer written straight to storage (for wings whose adds route remotely).
fn authored(id: &str, wing: &str, room: &str, content: &str) -> DrawerRecord {
    let mut record = test_diary_drawer(id, content, OffsetDateTime::now_utc());
    record.wing = WingId::new(wing).unwrap();
    record.room = RoomId::new(room).unwrap();
    record.hall = None;
    record.source_file = String::new();
    record.ingest_mode = "mcp".to_owned();
    record.added_by = "mcp".to_owned();
    record
}

/// Commit `record` with the stub embedding of its content, so search can find it.
async fn commit(harness: &TestHarness, record: &DrawerRecord) {
    let mut runtime = harness.server.runtime.lock().await;
    let request = EmbeddingRequest::new(vec![record.content.clone()]).unwrap();
    let mut record = record.clone();
    record.embedding = runtime.search.provider_mut().embed(&request).unwrap().vectors()[0].clone();
    runtime
        .storage
        .commit_ingest(IngestCommitRequest {
            ingest_kind: "mcp_write".to_owned(),
            source_key: format!("mcp:{}", record.id),
            source_file: String::new(),
            content_hash: record.content_hash.clone(),
            drawers: vec![record.clone()],
            duplicate_strategy: DuplicateStrategy::Error,
        })
        .await
        .unwrap();
}

#[test]
fn tool_surface_lists_move_drawer_with_its_schema() {
    let tools = tool_definitions();
    assert_eq!(tools.len(), 75);
    let tool = tools.iter().find(|tool| tool.name == "agentpalace_move_drawer").unwrap();
    assert_eq!(tool.input_schema["required"], json!(["drawer_id", "wing"]));
    for field in ["drawer_id", "wing", "room", "moved_by", "from_wing"] {
        assert!(tool.input_schema["properties"].get(field).is_some(), "{field}");
    }
}

#[tokio::test]
async fn a_move_keeps_the_drawer_and_relists_it_under_the_new_wing() {
    let h = test_harness().await;
    let content = "Planning note: the team offsite is booked for the second week of March.";
    let id = add(&h, "wing_old", "planning", content).await;
    let before = get_drawer(&h, &id).await["drawer"].clone();
    assert!(wings(&h).await.get("wing_old").is_some());

    let moved = move_drawer(&h, json!({"drawer_id": id, "wing": "wing_new", "room": "events", "moved_by": "tidier"})).await;
    assert_eq!(
        moved,
        json!({"success": true, "moved": true, "drawer_id": id, "wing": "wing_new", "room": "events",
               "from_wing": "wing_old", "from_room": "planning"})
    );

    // Same ID, content, filing time, filer and stored provenance; only the place changed.
    let after = get_drawer(&h, &id).await["drawer"].clone();
    let mut expected = before.clone();
    expected["wing"] = json!("wing_new");
    expected["room"] = json!("events");
    assert_eq!(after, expected);
    assert_eq!(after["added_by"], "filer");
    assert_eq!(after["provenance"]["filed"]["agent"]["name"], "filer");

    // Search finds it in the new wing and not in the old one.
    let page = call(&h, "agentpalace_search", json!({"query": "team offsite booked", "wing": "wing_new"})).await;
    let hit = page["results"].as_array().unwrap().iter().find(|hit| hit["drawer_id"] == id.as_str());
    let hit = hit.unwrap_or_else(|| panic!("not found in the new wing: {page}"));
    assert_eq!(hit["wing"], "wing_new");
    assert_eq!(hit["room"], "events");
    assert_eq!(hit["text"], content);
    let old = call(&h, "agentpalace_search", json!({"query": "team offsite booked", "wing": "wing_old"})).await;
    assert!(old["results"].as_array().unwrap().iter().all(|hit| hit["drawer_id"] != id.as_str()), "{old}");

    // The emptied wing is gone from the wing list.
    let listed = wings(&h).await;
    assert!(listed.get("wing_old").is_none(), "{listed}");
    assert_eq!(listed["wing_new"], 1);
    let rooms = call(&h, "agentpalace_list_rooms", json!({"wing": "wing_new"})).await;
    assert_eq!(rooms["rooms"]["events"], 1, "{rooms}");
}

#[tokio::test]
async fn room_only_moves_omitted_rooms_and_no_op_moves() {
    let h = test_harness().await;
    let id = add(&h, "wing_a", "inbox", "Errand note: return the library books on Friday.").await;

    let same_wing = move_drawer(&h, json!({"drawer_id": id, "wing": "wing_a", "room": "done"})).await;
    assert_eq!(same_wing["moved"], true, "{same_wing}");
    assert_eq!((same_wing["from_room"].as_str(), same_wing["room"].as_str()), (Some("inbox"), Some("done")));

    let keep_room = move_drawer(&h, json!({"drawer_id": id, "wing": "wing_b"})).await;
    assert_eq!(keep_room["moved"], true, "{keep_room}");
    assert_eq!(keep_room["room"], "done");
    assert_eq!(keep_room["from_wing"], "wing_a");
    assert_eq!(move_events(&h).await.len(), 4);

    // Already there: success, `moved: false`, nothing written, no events.
    let before = snapshot(&h).await;
    for arguments in [json!({"drawer_id": id, "wing": "wing_b"}), json!({"drawer_id": id, "wing": "wing_b", "room": "done"})] {
        let unchanged = move_drawer(&h, arguments).await;
        assert_eq!(
            unchanged,
            json!({"success": true, "moved": false, "drawer_id": id, "wing": "wing_b", "room": "done",
                   "from_wing": "wing_b", "from_room": "done"})
        );
    }
    assert_eq!(snapshot(&h).await, before);
    assert_eq!(move_events(&h).await.len(), 4);
}

#[tokio::test]
async fn the_two_events_name_only_their_own_side_and_wake_up_shows_them() {
    let h = test_harness().await;
    let id = add(&h, "wing_source", "drafts", "Garden plan: the roses go along the east fence.").await;
    move_drawer(&h, json!({"drawer_id": id, "wing": "wing_target", "room": "final", "moved_by": "tidier"})).await;

    let events = move_events(&h).await;
    assert_eq!(events.len(), 2, "{events:?}");
    for event in &events {
        assert_eq!(event.entity_id, id);
        assert_eq!(event.actor.as_deref(), Some("tidier"));
    }
    let out = events.iter().find(|event| details(event)["direction"] == "out").unwrap();
    let into = events.iter().find(|event| details(event)["direction"] == "in").unwrap();
    assert_eq!(details(out), json!({"wing": "wing_source", "room": "drafts", "direction": "out"}));
    assert_eq!(details(into), json!({"wing": "wing_target", "room": "final", "direction": "in"}));
    // No cross-wing leak in the event bodies.
    assert!(!out.details_json.as_deref().unwrap().contains("wing_target"));
    assert!(!into.details_json.as_deref().unwrap().contains("wing_source"));

    let wake = call(&h, "agentpalace_wake_up", json!({"wing": "wing_target", "latest_limit": 20})).await;
    let summaries = |list: &Value| {
        list.as_array().unwrap().iter().map(|event| event["summary"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let latest = summaries(&wake["latest_changes"]);
    assert!(latest.contains(&format!("tidier moved drawer {id} out of wing_source/drafts")), "{latest:?}");
    // The project wing's own event is listed under `current_project` and is not repeated in
    // `latest_changes` (#146).
    assert!(!latest.contains(&format!("tidier moved drawer {id} into wing_target/final")), "{latest:?}");
    // The project history for the new wing shows only its own side.
    let project = summaries(&wake["current_project"]["changes"]);
    assert!(project.contains(&format!("tidier moved drawer {id} into wing_target/final")), "{project:?}");
    assert!(!project.iter().any(|summary| summary.contains("out of")), "{project:?}");
}

#[tokio::test]
async fn missing_diary_and_mined_drawers_are_refused_and_nothing_is_written() {
    let h = test_harness().await;
    let missing = move_drawer(&h, json!({"drawer_id": "drawer_nope", "wing": "wing_b"})).await;
    assert_eq!(missing["success"], false);
    assert_eq!(missing["reason"], "not_found");
    assert_eq!(missing["drawer_id"], "drawer_nope");

    let diary = call(
        &h,
        "agentpalace_diary_write",
        json!({"agent_name": "claude", "entry": "Wrote the weekly summary.", "summary": "weekly summary"}),
    )
    .await;
    let diary_id = diary["entry_id"].as_str().unwrap().to_owned();
    // Seed drawers are imported fixtures (`ingest_mode: fixtures`).
    let mined = "wing_code/auth-migration/0001";
    let before = snapshot(&h).await;
    for (id, kind) in [(diary_id.as_str(), "diary"), (mined, "source_backed")] {
        let refused = move_drawer(&h, json!({"drawer_id": id, "wing": "wing_elsewhere"})).await;
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(refused["reason"], "target_not_movable", "{refused}");
        assert_eq!(refused["kind"], kind, "{refused}");
    }
    assert_eq!(snapshot(&h).await, before);
    assert!(move_events(&h).await.is_empty());

    // Moving an ordinary drawer into the diary room or wing is an invalid argument.
    let id = add(&h, "wing_a", "notes", "Kitchen note: the oven timer is broken.").await;
    for arguments in [
        json!({"drawer_id": id, "wing": "wing_a", "room": "diary"}),
        json!({"drawer_id": id, "wing": "wing_agents"}),
    ] {
        let error = call_error(&h, "agentpalace_move_drawer", arguments).await;
        assert!(error.contains("diary entries only"), "{error}");
    }
    assert_eq!(get_drawer(&h, &id).await["drawer"]["wing"], "wing_a");
}

#[tokio::test]
async fn drawers_held_by_corrections_are_refused_until_withdrawn() {
    let h = test_harness().await;
    let target = add(&h, "wing_facts", "astro", "Sky note: the comet returns every 70 years.").await;
    let corrected = call(
        &h,
        "agentpalace_correct_drawer",
        json!({"targets": [target], "kind": "corrected", "reason": "wrong period",
               "content": "Sky note: the comet returns every 76 years."}),
    )
    .await;
    assert_eq!(corrected["success"], true, "{corrected}");
    let correction_id = corrected["correction_id"].as_str().unwrap().to_owned();
    let replacement = corrected["replacement_drawer_id"].as_str().unwrap().to_owned();

    for id in [&target, &replacement] {
        let refused = move_drawer(&h, json!({"drawer_id": id, "wing": "wing_other"})).await;
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(refused["reason"], "drawer_in_correction", "{refused}");
        assert_eq!(refused["correction_id"], correction_id.as_str(), "{refused}");
        assert_eq!(get_drawer(&h, id).await["drawer"]["wing"], "wing_facts");
    }

    // A pending correction (begun, never completed) holds its target too.
    let pending_target = add(&h, "wing_facts", "astro", "Sky note: the eclipse is visible at noon.").await;
    let pending_id = {
        let runtime = h.server.runtime.lock().await;
        let request = NewCorrection {
            kind: CorrectionKind::Retracted,
            wing: WingId::new("wing_facts").unwrap(),
            targets: vec![DrawerId::new(pending_target.as_str()).unwrap()],
            expected_heads: BTreeMap::new(),
            replacement: None,
            reason: "unsure".to_owned(),
            valid_to: None,
            actor: CorrectionActor {
                owner: OwnerIdentity::Local,
                agent: Some(AgentAttribution::caller_asserted("mcp").unwrap()),
                credential: None,
            },
            operation_id: "op-pending-move".to_owned(),
            correction_id: None,
        };
        match runtime.storage.begin_correction(&request).await.unwrap() {
            BeginCorrection::Fresh(record) => record.correction_id,
            other => panic!("expected Fresh, got {other:?}"),
        }
    };
    let refused = move_drawer(&h, json!({"drawer_id": pending_target, "wing": "wing_other"})).await;
    assert_eq!(refused["reason"], "drawer_in_correction", "{refused}");
    assert_eq!(refused["correction_id"], pending_id.as_str());
    assert!(move_events(&h).await.is_empty());

    // Withdrawn: target and replacement move.
    let withdrawn = call(
        &h,
        "agentpalace_correct_drawer",
        json!({"action": "withdraw", "correction_id": correction_id, "reason": "it was right"}),
    )
    .await;
    assert_eq!(withdrawn["success"], true, "{withdrawn}");
    for id in [&target, &replacement] {
        let moved = move_drawer(&h, json!({"drawer_id": id, "wing": "wing_other"})).await;
        assert_eq!(moved["moved"], true, "{moved}");
    }
}

/// A local wing and a remote-routed wing are not stored in the same palaces, nor are a `remote`
/// wing and a `write: both` wing: those moves are refused as `cross_palace_move` (issue #88
/// part 2; part 1 refused every remote-routed side with an invalid-argument error).
#[tokio::test]
async fn remote_routed_sources_and_destinations_are_refused() {
    let mut remotes: BTreeMap<String, Arc<dyn agentpalace_remote::RemoteApi>> = BTreeMap::new();
    remotes.insert("hub".to_owned(), Arc::new(LibMockRemote::default()));
    let mut router = make_lib_router(remotes);
    let rule = |mode, write| ResolvedRouteRule { mode, remote: Some("hub".to_owned()), write };
    router.rules.wings.insert("wing_remote".to_owned(), rule(RouteMode::Remote, WriteTarget::Remote));
    router.rules.wings.insert("wing_both".to_owned(), rule(RouteMode::Combined, WriteTarget::Both));
    router.rules.wings.insert("wing_here".to_owned(), rule(RouteMode::Local, WriteTarget::Local));
    router.rules.wings.insert("wing_there".to_owned(), rule(RouteMode::Local, WriteTarget::Local));
    let h = test_harness_with_mock_router(router).await;
    for (id, wing) in [("drawer_r", "wing_remote"), ("drawer_b", "wing_both"), ("drawer_h", "wing_here")] {
        commit(&h, &authored(id, wing, "notes", &format!("Routed note: a drawer in {wing}."))).await;
    }

    let before = snapshot(&h).await;
    let refused = |answer: &Value, routing: &str| {
        assert_eq!(answer["success"], false, "{answer}");
        assert_eq!(answer["reason"], "cross_palace_move", "{answer}");
        let message = answer["message"].as_str().unwrap();
        assert!(message.contains(routing) && message.contains("same palaces"), "{answer}");
    };
    // Remote-routed source, local destination.
    for (id, routing) in [("drawer_r", "(`remote`)"), ("drawer_b", "(`write: both`)")] {
        let answer = move_drawer(&h, json!({"drawer_id": id, "wing": "wing_there"})).await;
        refused(&answer, routing);
    }
    // Local source, remote-routed destination.
    for (wing, routing) in [("wing_remote", "(`remote`)"), ("wing_both", "(`write: both`)")] {
        let answer = move_drawer(&h, json!({"drawer_id": "drawer_h", "wing": wing})).await;
        refused(&answer, routing);
    }
    // `remote` with `write: both`, both ways, though both name the same remote.
    let answer = move_drawer(&h, json!({"drawer_id": "drawer_r", "wing": "wing_both"})).await;
    refused(&answer, "(`write: both`)");
    let answer = move_drawer(&h, json!({"drawer_id": "drawer_b", "wing": "wing_remote"})).await;
    refused(&answer, "(`remote`)");
    assert!(move_events(&h).await.is_empty());
    assert_eq!(snapshot(&h).await, before, "nothing was stored");

    // Local to local moves as usual.
    let moved = move_drawer(&h, json!({"drawer_id": "drawer_h", "wing": "wing_there"})).await;
    assert_eq!(moved["moved"], true, "{moved}");
}

/// The `drawer_move` outbox rows: `(state, payload)`.
async fn queued_moves(harness: &TestHarness) -> Vec<(String, Value)> {
    let path = harness.server.runtime.lock().await.storage.layout().sqlite_path.clone();
    let connection = rusqlite::Connection::open(path).unwrap();
    let mut statement = connection
        .prepare("SELECT state, payload_json FROM replication_outbox WHERE mutation_kind='drawer_move' ORDER BY sequence")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .unwrap()
        .map(|row| {
            let (state, payload) = row.unwrap();
            (state, serde_json::from_str(&payload).unwrap())
        })
        .collect()
}

/// A `write: both` move requires the drawer to still be in the wing and room it read, the place
/// its queued replication was planned from. If another writer (another process sharing the
/// palace) changed the room or the wing between the read and the local move, the move is
/// `not_found`, nothing moves, and the staged replication is cancelled, so the two palaces
/// cannot end up disagreeing. Undisturbed, the local move and the queued one name one room.
#[tokio::test]
async fn a_both_move_pins_the_room_and_wing_it_read_for_the_local_move() {
    let hook = CapabilityHook::default();
    let mut remotes: BTreeMap<String, Arc<dyn agentpalace_remote::RemoteApi>> = BTreeMap::new();
    remotes.insert(
        "hub".to_owned(),
        Arc::new(LibMockRemote { capability_hook: hook.clone(), ..LibMockRemote::default() }),
    );
    let mut router = make_lib_router(remotes);
    let both = ResolvedRouteRule {
        mode: RouteMode::Combined,
        remote: Some("hub".to_owned()),
        write: WriteTarget::Both,
    };
    router.rules.wings.insert("wing_pa".to_owned(), both.clone());
    router.rules.wings.insert("wing_pb".to_owned(), both);
    let h = test_harness_with_mock_router(router).await;
    for (id, content) in [
        ("drawer_drift", "Pinned note: the room drifts away."),
        ("drawer_roomonly", "Pinned note: a room-only move races."),
        ("drawer_gone", "Pinned note: the wing is read once."),
        ("drawer_calm", "Pinned note: nothing interferes."),
    ] {
        commit(&h, &authored(id, "wing_pa", "notes", content)).await;
    }
    let storage = h.server.runtime.lock().await.storage.clone();
    let side_move = |drawer: &str, wing: &str, room: &str| {
        let storage = storage.clone();
        let request = DrawerMove {
            drawer_id: DrawerId::new(drawer).unwrap(),
            wing: WingId::new(wing).unwrap(),
            room: Some(RoomId::new(room).unwrap()),
            moved_by: "another-writer".to_owned(),
            by: None,
            expected_wing: None,
            expected_room: None,
        };
        Box::pin(async move {
            let outcome = storage.move_drawer(&request).await.unwrap();
            assert!(matches!(outcome, MoveDrawerOutcome::Moved { .. }), "{outcome:?}");
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
    };
    let place = |answer: &Value| {
        (
            answer["drawer"]["wing"].as_str().unwrap().to_owned(),
            answer["drawer"]["room"].as_str().unwrap().to_owned(),
        )
    };

    // Each case: another writer changes the drawer's place after the tool read it.
    for (drawer, arguments, side_wing, side_room) in [
        // `room` omitted; the room changes.
        ("drawer_drift", json!({"drawer_id": "drawer_drift", "wing": "wing_pb"}), "wing_pa", "elsewhere"),
        // A room-only move; another room-only move wins the race.
        (
            "drawer_roomonly",
            json!({"drawer_id": "drawer_roomonly", "wing": "wing_pa", "room": "archive"}),
            "wing_pa",
            "shelf",
        ),
        // The drawer leaves its wing.
        ("drawer_gone", json!({"drawer_id": "drawer_gone", "wing": "wing_pb"}), "wing_local", "notes"),
    ] {
        *hook.lock().unwrap() = Some(side_move(drawer, side_wing, side_room));
        let refused = move_drawer(&h, arguments).await;
        assert!(hook.lock().unwrap().is_none(), "{drawer}: the hook ran inside the tool call");
        assert_eq!(refused["success"], false, "{drawer}: {refused}");
        assert_eq!(refused["reason"], "not_found", "{drawer}: {refused}");
        assert_eq!(
            place(&get_drawer(&h, drawer).await),
            (side_wing.to_owned(), side_room.to_owned()),
            "{drawer}: left where the other writer put it"
        );
    }
    let queued = queued_moves(&h).await;
    assert_eq!(queued.len(), 3, "{queued:?}");
    assert!(queued.iter().all(|(state, _)| state != "pending"), "nothing is deliverable: {queued:?}");

    // Undisturbed, the local move and the queued replication name one room.
    let moved = move_drawer(&h, json!({"drawer_id": "drawer_calm", "wing": "wing_pb"})).await;
    assert_eq!(moved["moved"], true, "{moved}");
    assert_eq!(place(&get_drawer(&h, "drawer_calm").await), ("wing_pb".to_owned(), "notes".to_owned()));
    let queued = queued_moves(&h).await;
    assert_eq!(queued.len(), 4, "{queued:?}");
    assert_eq!(queued[3].0, "pending", "{queued:?}");
    assert_eq!(queued[3].1["request"]["room"], "notes", "{queued:?}");

    // A drawer the palace did not hold when the tool read it, added by another writer during
    // the call: `not_found`, never an unreplicated local move.
    let mut late = authored("drawer_late", "wing_pa", "notes", "Pinned note: added mid-call.");
    {
        let mut runtime = h.server.runtime.lock().await;
        let request = EmbeddingRequest::new(vec![late.content.clone()]).unwrap();
        late.embedding = runtime.search.provider_mut().embed(&request).unwrap().vectors()[0].clone();
    }
    let adder = storage.clone();
    *hook.lock().unwrap() = Some(Box::pin(async move {
        adder
            .commit_ingest(IngestCommitRequest {
                ingest_kind: "mcp_write".to_owned(),
                source_key: format!("mcp:{}", late.id),
                source_file: String::new(),
                content_hash: late.content_hash.clone(),
                drawers: vec![late.clone()],
                duplicate_strategy: DuplicateStrategy::Error,
            })
            .await
            .unwrap();
    }));
    let refused =
        move_drawer(&h, json!({"drawer_id": "drawer_late", "from_wing": "wing_pa", "wing": "wing_pb"})).await;
    assert!(hook.lock().unwrap().is_none(), "the hook ran inside the tool call");
    assert_eq!(refused["reason"], "not_found", "{refused}");
    assert_eq!(place(&get_drawer(&h, "drawer_late").await), ("wing_pa".to_owned(), "notes".to_owned()));
    assert_eq!(queued_moves(&h).await.len(), 4, "nothing was staged for it");
}

#[tokio::test]
async fn a_moved_drawer_survives_reconcile_and_still_blocks_copies_in_its_old_wing() {
    let h = test_harness().await;
    let content = "Recipe note: the bread needs four hours to rise.";
    let id = add(&h, "wing_kitchen", "recipes", content).await;
    move_drawer(&h, json!({"drawer_id": id, "wing": "wing_baking"})).await;
    {
        let runtime = h.server.runtime.lock().await;
        runtime.storage.reconcile().await.unwrap();
    }
    let read = get_drawer(&h, &id).await;
    assert_eq!(read["drawer"]["wing"], "wing_baking", "{read}");
    assert_eq!(read["drawer"]["room"], "recipes");

    // Duplicate detection is unchanged: the content still exists, so filing it in the old wing
    // is refused, now with the move hint.
    let refused = call(
        &h,
        "agentpalace_add_drawer",
        json!({"wing": "wing_kitchen", "room": "recipes", "content": content}),
    )
    .await;
    assert_eq!(refused["success"], false, "{refused}");
    assert_eq!(refused["reason"], "duplicate");
    assert_eq!(refused["matches"][0]["id"], id.as_str());
    assert_eq!(refused["matches"][0]["wing"], "wing_baking");
    assert!(refused["hint"].as_str().unwrap().contains("agentpalace_move_drawer"), "{refused}");
}

#[tokio::test]
async fn a_cross_wing_exact_duplicate_refusal_hints_at_the_move_tool() {
    let h = test_harness().await;
    let content = "Travel note: the passport renewal takes six weeks.";
    let id = add(&h, "wing_home", "admin", content).await;

    let cross = call(&h, "agentpalace_add_drawer", json!({"wing": "wing_travel", "room": "admin", "content": content})).await;
    assert_eq!(cross["success"], false, "{cross}");
    assert_eq!(cross["reason"], "duplicate");
    assert_eq!(cross["matches"][0]["id"], id.as_str());
    let hint = cross["hint"].as_str().unwrap_or_else(|| panic!("no hint: {cross}"));
    assert!(hint.contains("agentpalace_move_drawer"), "{hint}");

    // An exact copy in the same wing (any room) gets no move hint.
    let same = call(&h, "agentpalace_add_drawer", json!({"wing": "wing_home", "room": "other", "content": content})).await;
    assert_eq!(same["reason"], "duplicate", "{same}");
    assert!(same.get("hint").is_none(), "{same}");
}

#[tokio::test]
async fn no_move_hint_when_the_copy_or_the_requested_wing_is_remote_routed() {
    let mut remotes: BTreeMap<String, Arc<dyn agentpalace_remote::RemoteApi>> = BTreeMap::new();
    remotes.insert("hub".to_owned(), Arc::new(LibMockRemote::default()));
    let mut router = make_lib_router(remotes);
    let rule = |mode, write| ResolvedRouteRule { mode, remote: Some("hub".to_owned()), write };
    router.rules.wings.insert("wing_both".to_owned(), rule(RouteMode::Combined, WriteTarget::Both));
    router.rules.wings.insert("wing_here".to_owned(), rule(RouteMode::Local, WriteTarget::Local));
    let h = test_harness_with_mock_router(router).await;
    let content = "Routed note: a copy held in a write-both wing.";
    commit(&h, &authored("drawer_both_copy", "wing_both", "notes", content)).await;

    let refused = call(&h, "agentpalace_add_drawer", json!({"wing": "wing_here", "room": "notes", "content": content})).await;
    assert_eq!(refused["reason"], "duplicate", "{refused}");
    assert!(refused.get("hint").is_none(), "a move out of a write: both wing would be refused: {refused}");
}
