//! Drawer correction and supersession through the MCP tools (issue #156 PR 2).
//!
//! The stub embedder sorts text into four buckets by keyword ("auth/migration/parity",
//! "session/diary/ops", "rust/cli", and everything else); drawers in the query's bucket score
//! 1.0 and the seed drawers score lower. Contents below avoid those keywords unless a test
//! means to move a replacement out of the query's bucket (it then says "rust").
//!
//! The swap rules themselves (ranks, similarity choice, page cut) are unit-tested on crafted
//! hits in `agentpalace-search` (`corrections.rs`); these tests drive the tools end to end.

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
        json!({"wing": wing, "room": room, "content": content, "allow_near_duplicate": true}),
    )
    .await;
    assert_eq!(payload["success"], true, "add failed: {payload}");
    payload["drawer_id"].as_str().unwrap().to_owned()
}

async fn correct(harness: &TestHarness, arguments: Value) -> Value {
    call(harness, "agentpalace_correct_drawer", arguments).await
}

/// Correct and require success; returns `(correction_id, replacement_drawer_id)`.
async fn correct_ok(harness: &TestHarness, arguments: Value) -> (String, Option<String>) {
    let payload = correct(harness, arguments).await;
    assert_eq!(payload["success"], true, "correction failed: {payload}");
    (
        payload["correction_id"].as_str().unwrap().to_owned(),
        payload["replacement_drawer_id"].as_str().map(str::to_owned),
    )
}

async fn withdraw_ok(harness: &TestHarness, correction_id: &str) -> Value {
    let payload = correct(
        harness,
        json!({"action": "withdraw", "correction_id": correction_id, "reason": "withdrawn in test"}),
    )
    .await;
    assert_eq!(payload["success"], true, "withdrawal failed: {payload}");
    payload
}

async fn search(harness: &TestHarness, arguments: Value) -> Value {
    call(harness, "agentpalace_search", arguments).await
}

fn result_ids(payload: &Value) -> Vec<String> {
    payload["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["drawer_id"].as_str().unwrap().to_owned())
        .collect()
}

fn retracted_ids(payload: &Value) -> Vec<String> {
    payload
        .get("retracted")
        .and_then(Value::as_array)
        .map(|list| list.iter().map(|hit| hit["drawer_id"].as_str().unwrap().to_owned()).collect())
        .unwrap_or_default()
}

fn result<'a>(payload: &'a Value, drawer_id: &str) -> &'a Value {
    payload["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|result| result["drawer_id"] == drawer_id)
        .unwrap_or_else(|| panic!("`{drawer_id}` is not a result: {payload}"))
}

async fn get_drawer(harness: &TestHarness, drawer_id: &str) -> Value {
    call(harness, "agentpalace_get_drawer", json!({"drawer_id": drawer_id})).await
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

async fn commit(harness: &TestHarness, record: &DrawerRecord) {
    let runtime = harness.server.runtime.lock().await;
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
fn tool_surface_has_seventy_five_tools_including_the_correction_tools() {
    let names = tool_definitions().into_iter().map(|tool| tool.name).collect::<Vec<_>>();
    assert_eq!(names.len(), 75);
    assert!(names.contains(&"agentpalace_correct_drawer"));
    assert!(names.contains(&"agentpalace_get_drawer"));
    let unique = names.iter().collect::<BTreeSet<_>>();
    assert_eq!(unique.len(), names.len(), "tool names are unique");
}

#[tokio::test]
async fn correct_drawer_files_each_kind_and_enforces_the_content_rules() {
    let h = test_harness().await;
    let a = add(&h, "wing_facts", "astro", "Moon note: the moon is made of cheese.").await;
    let b = add(&h, "wing_facts", "astro", "Moon note: people first landed in 1970.").await;
    let c = add(&h, "wing_facts", "astro", "Moon note: the far side is always dark.").await;

    // Refusals store nothing.
    let error = correct_error(&h, json!({"targets": [c], "kind": "retracted", "reason": "x", "content": "y"})).await;
    assert!(error.contains("no `content`"), "{error}");
    for kind in ["corrected", "superseded"] {
        let error = correct_error(&h, json!({"targets": [a], "kind": kind, "reason": "x"})).await;
        assert!(error.contains("requires `content`"), "{error}");
    }
    let error = correct_error(
        &h,
        json!({"targets": [a], "kind": "corrected", "reason": "x", "content": "Moon note: z.", "valid_to": "2026-01-01"}),
    )
    .await;
    assert!(error.contains("valid_to"), "{error}");
    let error = correct_error(&h, json!({"targets": [a], "kind": "disputed", "reason": "x"})).await;
    assert!(error.contains("kind must be one of"), "{error}");
    assert_eq!(get_drawer(&h, &a).await["corrections"], json!([]));

    let corrected = correct(
        &h,
        json!({"targets": [a], "kind": "corrected", "reason": "it is rock", "content": "Moon note: the moon is rock and dust."}),
    )
    .await;
    assert_eq!(corrected["success"], true, "{corrected}");
    assert_eq!(corrected["kind"], "corrected");
    assert_eq!(corrected["wing"], "wing_facts");
    assert_eq!(corrected["room"], "astro");
    assert_eq!(corrected["targets"], json!([a]));
    assert_eq!(corrected["replayed"], false);
    assert_eq!(corrected["valid_to"], json!(null));
    assert_eq!(corrected["by"]["owner"]["status"], "local");
    assert_eq!(corrected["by"]["agent"]["name"], "mcp");
    assert_eq!(corrected["by"]["agent"]["assurance"], "caller_asserted");
    assert_eq!(corrected["by"]["credential"], json!(null));
    let replacement_a = corrected["replacement_drawer_id"].as_str().unwrap().to_owned();

    let superseded = correct(
        &h,
        json!({"targets": [b], "kind": "superseded", "reason": "the year was wrong",
               "content": "Moon note: people first landed in 1969.", "valid_to": "2026-01-01",
               "added_by": "historian"}),
    )
    .await;
    assert_eq!(superseded["success"], true, "{superseded}");
    assert_eq!(superseded["valid_to"], "2026-01-01");
    assert_eq!(superseded["by"]["agent"]["name"], "historian");
    let replacement_b = superseded["replacement_drawer_id"].as_str().unwrap().to_owned();

    let retracted = correct(&h, json!({"targets": [c], "kind": "retracted", "reason": "a myth"})).await;
    assert_eq!(retracted["success"], true, "{retracted}");
    assert_eq!(retracted["replacement_drawer_id"], json!(null));

    // The replacement is filed exactly as agentpalace_add_drawer files a drawer.
    let read = get_drawer(&h, &replacement_b).await;
    assert_eq!(read["drawer"]["ingest_mode"], "mcp");
    assert_eq!(read["drawer"]["added_by"], "historian");
    assert_eq!(read["drawer"]["wing"], "wing_facts");
    assert_eq!(read["drawer"]["room"], "astro");
    assert_eq!(read["drawer"]["provenance"]["filed"]["agent"]["name"], "historian");
    assert_eq!(read["drawer"]["provenance"]["filed"]["owner"]["status"], "local");
    assert_eq!(read["introduced_by"]["correction_id"], superseded["correction_id"]);

    let page = search(&h, json!({"query": "moon note", "wing": "wing_facts", "limit": 10})).await;
    let ids = result_ids(&page);
    assert!(ids.contains(&replacement_a) && ids.contains(&replacement_b), "{page}");
    assert!(!ids.contains(&a) && !ids.contains(&b) && !ids.contains(&c), "{page}");
    assert_eq!(retracted_ids(&page), std::slice::from_ref(&c));
    let listed = &page["retracted"][0];
    assert_eq!(listed["kind"], "retracted");
    assert_eq!(listed["reason"], "a myth");
    assert_eq!(listed["wing"], "wing_facts");
    assert_eq!(listed["room"], "astro");
    assert!(listed.get("text").is_none());
    assert_eq!(result(&page, &replacement_b)["replaces"][0]["valid_to"], "2026-01-01");
}

async fn correct_error(harness: &TestHarness, arguments: Value) -> String {
    call_error(harness, "agentpalace_correct_drawer", arguments).await
}

#[tokio::test]
async fn expected_heads_mismatches_list_every_target_with_its_actual_head() {
    let h = test_harness().await;
    let a = add(&h, "wing_heads", "notes", "Heads note: first claim about the lamp.").await;
    let b = add(&h, "wing_heads", "notes", "Heads note: second claim about the chair.").await;
    let (head_a, _) =
        correct_ok(&h, json!({"targets": [a], "kind": "retracted", "reason": "first pass"})).await;

    let attempt = |expected: Value| {
        json!({"targets": [a, b], "kind": "superseded", "reason": "both changed",
               "content": "Heads note: the lamp and chair were sold.", "expected_heads": expected})
    };
    // Missing: a is corrected but has no entry.
    let missing = correct(&h, attempt(json!({}))).await;
    assert_eq!(missing["success"], false);
    assert_eq!(missing["reason"], "head_mismatch");
    assert_eq!(
        missing["mismatches"],
        json!([{"target_id": a, "expected_head": null, "actual_head": head_a}])
    );
    // Extra and wrong at once: b has no head; a's entry names another correction.
    let both = correct(&h, attempt(json!({a.clone(): "corr_wrong", b.clone(): "corr_extra"}))).await;
    assert_eq!(both["reason"], "head_mismatch");
    let mismatches = both["mismatches"].as_array().unwrap();
    assert_eq!(mismatches.len(), 2, "{both}");
    assert!(mismatches.contains(&json!({"target_id": a, "expected_head": "corr_wrong", "actual_head": head_a})));
    assert!(mismatches.contains(&json!({"target_id": b, "expected_head": "corr_extra", "actual_head": null})));
    // Nothing was stored by the refusals.
    assert_eq!(get_drawer(&h, &b).await["corrections"], json!([]));

    // Right: one multi-target correction of both.
    let (correction, replacement) =
        correct_ok(&h, attempt(json!({a.clone(): head_a.clone()}))).await;
    let replacement = replacement.unwrap();
    for target in [&a, &b] {
        assert_eq!(get_drawer(&h, target).await["head_correction_id"], correction);
    }
    let page = search(&h, json!({"query": "heads note", "wing": "wing_heads"})).await;
    assert_eq!(result_ids(&page), std::slice::from_ref(&replacement));
    let replaced = result(&page, &replacement)["replaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["drawer_id"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(replaced, BTreeSet::from([a, b]));
}

#[tokio::test]
async fn chains_withdrawals_and_retracted_chain_ends_in_search() {
    let h = test_harness().await;
    let a = add(&h, "wing_garden", "beds", "Garden note: tomatoes ripen in May.").await;
    let query = json!({"query": "garden tomatoes", "wing": "wing_garden"});
    assert_eq!(result_ids(&search(&h, query.clone()).await), std::slice::from_ref(&a));

    // The replacements say "rust", so they are not hits themselves.
    let (first, r1) = correct_ok(
        &h,
        json!({"targets": [a], "kind": "corrected", "reason": "wrong month",
               "content": "Garden note, rust-proof edition: tomatoes ripen in June."}),
    )
    .await;
    let r1 = r1.unwrap();
    let page = search(&h, query.clone()).await;
    assert_eq!(result_ids(&page), std::slice::from_ref(&r1));
    let swapped = result(&page, &r1);
    assert_eq!(swapped["similarity_source"], "replaced");
    assert_eq!(swapped["similarity"], json!(1.0));
    assert_eq!(swapped["text"], "Garden note, rust-proof edition: tomatoes ripen in June.");
    let entry = &swapped["replaces"][0];
    assert_eq!(entry["drawer_id"], a);
    assert_eq!(entry["similarity"], json!(1.0));
    assert_eq!(entry["kind"], "corrected");
    assert_eq!(entry["reason"], "wrong month");
    assert_eq!(entry["correction_id"], first);
    assert_eq!(entry["by"]["agent"]["name"], "mcp");
    assert!(entry["recorded_at"].is_string());
    assert!(page.get("retracted").is_none());

    // Correcting the replacement makes a chain; search shows its end.
    let (second, r2) = correct_ok(
        &h,
        json!({"targets": [r1], "kind": "superseded", "reason": "the season shifted",
               "content": "Garden note, rust-proof edition: tomatoes ripen in July."}),
    )
    .await;
    let r2 = r2.unwrap();
    let page = search(&h, query.clone()).await;
    assert_eq!(result_ids(&page), std::slice::from_ref(&r2));
    assert_eq!(result(&page, &r2)["replaces"][0]["drawer_id"], a);
    assert_eq!(result(&page, &r2)["replaces"][0]["correction_id"], first);
    let read = get_drawer(&h, &a).await;
    assert_eq!(read["chain"]["links"][0]["drawer_id"], a);
    assert_eq!(read["chain"]["links"][1]["drawer_id"], r1);
    assert_eq!(read["chain"]["links"][1]["correction_id"], second);
    assert_eq!(read["chain"]["end"], json!({"kind": "current", "drawer_id": r2}));

    // A chain ending in a retraction drops the matched drawer into `retracted`.
    let (third, _) =
        correct_ok(&h, json!({"targets": [r2], "kind": "retracted", "reason": "no tomatoes"})).await;
    let page = search(&h, query.clone()).await;
    assert!(result_ids(&page).is_empty(), "{page}");
    let listed = &page["retracted"][0];
    assert_eq!(listed["drawer_id"], a);
    assert_eq!(listed["chain_end_id"], r2);
    assert_eq!(listed["correction_id"], third);
    assert_eq!(listed["reason"], "no tomatoes");

    // Withdrawals unwind the chain one step at a time and bring the target back.
    withdraw_ok(&h, &third).await;
    assert_eq!(result_ids(&search(&h, query.clone()).await), std::slice::from_ref(&r2));
    // A withdrawn correction's replacement stays an ordinary drawer, so it can still match
    // by itself (here with a lower score than the swapped result).
    withdraw_ok(&h, &second).await;
    assert_eq!(result_ids(&search(&h, query.clone()).await), [r1.clone(), r2.clone()]);
    let withdrawal = withdraw_ok(&h, &first).await;
    assert_eq!(withdrawal["action"], "withdraw");
    assert_eq!(withdrawal["correction_id"], first);
    let page = search(&h, query.clone()).await;
    let ids = result_ids(&page);
    assert_eq!(ids[0], a, "{page}");
    assert_eq!(ids.iter().collect::<BTreeSet<_>>(), BTreeSet::from([&a, &r1, &r2]));
    for id in [&a, &r1, &r2] {
        assert!(result(&page, id).get("replaces").is_none(), "{page}");
    }
    let again = correct(
        &h,
        json!({"action": "withdraw", "correction_id": first, "reason": "once more"}),
    )
    .await;
    assert_eq!(again["success"], false);
    assert_eq!(again["reason"], "already_withdrawn");
    let history = get_drawer(&h, &a).await;
    assert_eq!(history["head_correction_id"], json!(null));
    assert!(history["corrections"][0]["withdrawn"]["correction_id"].is_string());
}

#[tokio::test]
async fn a_replacement_that_also_matched_and_several_targets_collapse_into_one_result() {
    let h = test_harness().await;
    let a = add(&h, "wing_shelf", "books", "Shelf note: the atlas is on the top shelf.").await;
    let b = add(&h, "wing_shelf", "books", "Shelf note: the atlas has a blue cover.").await;
    // The replacement is in the query's bucket too, so it also matches by itself.
    let (_, replacement) = correct_ok(
        &h,
        json!({"targets": [a, b], "kind": "corrected", "reason": "it moved",
               "content": "Shelf note: the atlas moved to the desk."}),
    )
    .await;
    let replacement = replacement.unwrap();
    let page = search(&h, json!({"query": "shelf atlas", "wing": "wing_shelf"})).await;
    assert_eq!(result_ids(&page), std::slice::from_ref(&replacement), "one result for three hits: {page}");
    let replaced = result(&page, &replacement)["replaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["drawer_id"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(replaced, BTreeSet::from([a, b]));
}

#[tokio::test]
async fn a_diary_entry_edited_after_correction_is_returned_as_itself() {
    let h = test_harness().await;
    let written = call(
        &h,
        "agentpalace_diary_write",
        json!({"agent_name": "Writer", "entry": "Diary: met Sam at the market.", "summary": "met Sam"}),
    )
    .await;
    let entry = written["entry_id"].as_str().unwrap().to_owned();
    let (correction, _) =
        correct_ok(&h, json!({"targets": [entry], "kind": "retracted", "reason": "never happened"}))
            .await;
    let query = json!({"query": "diary Sam", "wing": SHARED_AGENT_DIARY_WING});
    let page = search(&h, query.clone()).await;
    assert!(!result_ids(&page).contains(&entry), "{page}");
    assert_eq!(retracted_ids(&page), std::slice::from_ref(&entry));

    let updated = call(
        &h,
        "agentpalace_diary_update",
        json!({"entry_id": entry, "agent_name": "Writer", "entry": "Diary: met Sam at the station."}),
    )
    .await;
    assert_eq!(updated["success"], true, "{updated}");
    let page = search(&h, query).await;
    let returned = result(&page, &entry);
    assert_eq!(returned["text"], "Diary: met Sam at the station.");
    assert_eq!(returned["correction"]["target_changed"], true);
    assert_eq!(returned["correction"]["kind"], "retracted");
    assert_eq!(returned["correction"]["correction_id"], correction);
    assert_eq!(returned["correction"]["current_drawer_id"], json!(null));
    assert!(returned.get("replaces").is_none());
    assert!(!retracted_ids(&page).contains(&entry));
    let read = get_drawer(&h, &entry).await;
    assert_eq!(read["target_changed"], true);
    assert_eq!(read["head_correction_id"], correction);
    assert_eq!(read["corrections"][0]["target_changed"], true);
}

#[tokio::test]
async fn a_short_page_is_not_refilled_and_a_deleted_replacement_leaves_the_hit() {
    let h = test_harness().await;
    let a = add(&h, "wing_pages", "notes", "Page note: alpha entry.").await;
    let b = add(&h, "wing_pages", "notes", "Page note: beta entry.").await;
    let c = add(&h, "wing_pages", "notes", "Page note: gamma entry.").await;
    for target in [&a, &b] {
        correct_ok(&h, json!({"targets": [target], "kind": "retracted", "reason": "stale"})).await;
    }
    let page = search(&h, json!({"query": "page note", "wing": "wing_pages", "limit": 2})).await;
    assert_eq!(result_ids(&page), std::slice::from_ref(&c), "a short page: {page}");
    let retracted = retracted_ids(&page).into_iter().collect::<BTreeSet<_>>();
    assert_eq!(retracted, BTreeSet::from([a, b]));

    let (correction, replacement) = correct_ok(
        &h,
        json!({"targets": [c], "kind": "corrected", "reason": "revised",
               "content": "Page note, rust edition: gamma entry revised."}),
    )
    .await;
    let deleted = call(
        &h,
        "agentpalace_delete_drawer",
        json!({"drawer_id": replacement.unwrap()}),
    )
    .await;
    assert_eq!(deleted["success"], true, "{deleted}");
    let page = search(&h, json!({"query": "page note", "wing": "wing_pages", "limit": 2})).await;
    assert_eq!(result_ids(&page), std::slice::from_ref(&c));
    let unswapped = result(&page, &c);
    assert_eq!(unswapped["replacement_missing"], true);
    assert_eq!(unswapped["correction_id"], correction);
    assert!(unswapped.get("replaces").is_none());
}

#[tokio::test]
async fn wing_filters_never_reach_another_wing_and_room_filters_select_matches() {
    let h = test_harness().await;
    let kitchen = add(&h, "wing_rooms", "kitchen", "Room note: the kettle is in the kitchen.").await;
    let hall = add(&h, "wing_rooms", "hall", "Room note: the umbrella stand is in the hall.").await;
    let other = add(&h, "wing_other", "kitchen", "Room note: the other wing keeps a kettle.").await;
    // Targets in the order given: the replacement goes in the first target's room.
    let (_, replacement) = correct_ok(
        &h,
        json!({"targets": [hall, kitchen], "kind": "corrected", "reason": "moved",
               "content": "Room note: everything moved to the attic."}),
    )
    .await;
    let replacement = replacement.unwrap();
    assert_eq!(get_drawer(&h, &replacement).await["drawer"]["room"], "hall");

    // The room filter selects what matched (the kitchen drawer); its replacement in the hall
    // still shows.
    let page =
        search(&h, json!({"query": "room note", "wing": "wing_rooms", "room": "kitchen"})).await;
    assert_eq!(result_ids(&page), std::slice::from_ref(&replacement));
    assert_eq!(result(&page, &replacement)["room"], "hall");
    assert_eq!(result(&page, &replacement)["replaces"][0]["drawer_id"], kitchen);

    // A wing filter only ever returns its own wing's drawers.
    let page = search(&h, json!({"query": "room note", "wing": "wing_other"})).await;
    assert_eq!(result_ids(&page), [other]);
    let page = search(&h, json!({"query": "room note", "wing": "wing_rooms"})).await;
    assert_eq!(result_ids(&page), [replacement]);
}

#[tokio::test]
async fn duplicate_checks_and_the_add_path_carry_the_correction() {
    let h = test_harness().await;
    let claim = "Claim note: the bridge opens at noon.";
    let a = add(&h, "wing_claims", "city", claim).await;
    let (retraction, _) =
        correct_ok(&h, json!({"targets": [a], "kind": "retracted", "reason": "it never opens"}))
            .await;
    let checked = call(&h, "agentpalace_check_duplicate", json!({"content": claim})).await;
    assert_eq!(checked["is_duplicate"], true);
    let matched = checked["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == a)
        .unwrap();
    assert_eq!(matched["relation"], "exact");
    assert_eq!(matched["correction"]["kind"], "retracted");
    assert_eq!(matched["correction"]["reason"], "it never opens");
    assert_eq!(matched["correction"]["correction_id"], retraction);
    assert_eq!(matched["correction"]["current_drawer_id"], json!(null));
    assert_eq!(matched["correction"]["target_changed"], false);
    assert_eq!(matched["correction"]["by"]["agent"]["name"], "mcp");

    let refused = call(
        &h,
        "agentpalace_add_drawer",
        json!({"wing": "wing_claims", "room": "city", "content": claim}),
    )
    .await;
    assert_eq!(refused["success"], false);
    assert_eq!(refused["reason"], "duplicate");
    let matched = refused["matches"].as_array().unwrap().iter().find(|e| e["id"] == a).unwrap();
    assert_eq!(matched["correction"]["kind"], "retracted");

    // A corrected (not retracted) match names its current account.
    let ferry = "Claim note: the ferry leaves at dawn.";
    let b = add(&h, "wing_claims", "city", ferry).await;
    let (_, replacement) = correct_ok(
        &h,
        json!({"targets": [b], "kind": "corrected", "reason": "wrong time",
               "content": "Claim note: the ferry leaves at dusk."}),
    )
    .await;
    let checked = call(&h, "agentpalace_check_duplicate", json!({"content": ferry})).await;
    let matched =
        checked["matches"].as_array().unwrap().iter().find(|entry| entry["id"] == b).unwrap();
    assert_eq!(matched["correction"]["current_drawer_id"], json!(replacement.unwrap()));
    // Uncorrected matches carry no member.
    assert!(
        checked["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["id"] != b && entry["id"] != a)
            .all(|entry| entry.get("correction").is_none()),
        "{checked}"
    );
}

#[tokio::test]
async fn get_drawer_reports_uncorrected_targets_replacements_and_missing_ids() {
    let h = test_harness().await;
    let plain = add(&h, "wing_read", "notes", "Read note: an untouched drawer.").await;
    let target = add(&h, "wing_read", "notes", "Read note: a drawer that will be corrected.").await;

    let read = get_drawer(&h, &plain).await;
    assert_eq!(read["found"], true);
    assert_eq!(read["drawer"]["drawer_id"], plain);
    assert_eq!(read["drawer"]["text"], "Read note: an untouched drawer.");
    assert_eq!(read["drawer"]["provenance"]["format"], 1);
    assert_eq!(read["head_correction_id"], json!(null));
    assert_eq!(read["target_changed"], false);
    assert_eq!(read["corrections"], json!([]));
    assert_eq!(read["introduced_by"], json!(null));
    assert_eq!(read["chain"], json!(null));

    let (correction, replacement) = correct_ok(
        &h,
        json!({"targets": [target], "kind": "superseded", "reason": "newer account",
               "content": "Read note: the corrected account.", "valid_to": "2026-11-30"}),
    )
    .await;
    let replacement = replacement.unwrap();
    let read = get_drawer(&h, &target).await;
    assert_eq!(read["head_correction_id"], correction);
    assert_eq!(read["target_changed"], false);
    let history = &read["corrections"][0];
    assert_eq!(history["correction_id"], correction);
    assert_eq!(history["kind"], "superseded");
    assert_eq!(history["valid_to"], "2026-11-30");
    assert_eq!(history["replacement_drawer_id"], replacement);
    assert_eq!(history["target_changed"], false);
    assert_eq!(history["withdrawn"], json!(null));
    assert_eq!(history["targets"][0]["drawer_id"], target);
    assert_eq!(read["chain"]["end"], json!({"kind": "current", "drawer_id": replacement}));
    // The target stays readable here although search shows its replacement.
    assert_eq!(read["drawer"]["text"], "Read note: a drawer that will be corrected.");

    let read = get_drawer(&h, &replacement).await;
    assert_eq!(read["introduced_by"]["correction_id"], correction);
    assert_eq!(read["corrections"], json!([]));
    assert_eq!(read["chain"], json!(null));

    let missing = get_drawer(&h, "drawer_does_not_exist").await;
    assert_eq!(missing, json!({"found": false, "drawer_id": "drawer_does_not_exist"}));
}

#[tokio::test]
async fn mined_foreign_missing_and_exact_copy_corrections_are_refused() {
    let h = test_harness().await;
    // Seed drawers are imported fixtures (`ingest_mode: fixtures`), not authored drawers.
    let mined = correct(
        &h,
        json!({"targets": ["wing_code/auth-migration/0001"], "kind": "retracted", "reason": "x"}),
    )
    .await;
    assert_eq!(mined["success"], false);
    assert_eq!(mined["reason"], "target_not_correctable");
    assert_eq!(mined["targets"][0]["ingest_mode"], "fixtures");

    let here = add(&h, "wing_one", "notes", "Wing note: this drawer lives in wing one.").await;
    let there = add(&h, "wing_two", "notes", "Wing note: this drawer lives in wing two.").await;
    let foreign = correct(
        &h,
        json!({"targets": [here, there], "kind": "retracted", "reason": "x"}),
    )
    .await;
    assert_eq!(foreign["reason"], "target_in_another_wing");
    assert_eq!(foreign["targets"], json!([{"target_id": there, "wing": "wing_two"}]));

    let missing =
        correct(&h, json!({"targets": ["drawer_nope"], "kind": "retracted", "reason": "x"})).await;
    assert_eq!(missing["reason"], "targets_missing");
    assert_eq!(missing["target_ids"], json!(["drawer_nope"]));

    // An exact copy of any drawer is refused as a replacement.
    let copy = correct(
        &h,
        json!({"targets": [here], "kind": "corrected", "reason": "x",
               "content": "Wing note: this drawer lives in wing two."}),
    )
    .await;
    assert_eq!(copy["success"], false);
    assert_eq!(copy["reason"], "duplicate");
    assert_eq!(copy["matches"][0]["id"], there);

    let error = correct_error(
        &h,
        json!({"targets": [here], "kind": "retracted", "reason": "x", "operation_id": "derived:abc"}),
    )
    .await;
    assert!(error.contains("reserved"), "{error}");
    assert_eq!(get_drawer(&h, &here).await["corrections"], json!([]));
}

#[tokio::test]
async fn corrections_follow_the_wings_write_routing() {
    let mut remotes: BTreeMap<String, Arc<dyn agentpalace_remote::RemoteApi>> = BTreeMap::new();
    remotes.insert("hub".to_owned(), Arc::new(LibMockRemote::default()));
    let mut router = make_lib_router(remotes);
    let rule = |mode, write| ResolvedRouteRule { mode, remote: Some("hub".to_owned()), write };
    router.rules.wings.insert("wing_remote".to_owned(), rule(RouteMode::Remote, WriteTarget::Remote));
    router.rules.wings.insert("wing_both".to_owned(), rule(RouteMode::Combined, WriteTarget::Both));
    router.rules.wings.insert("wing_here".to_owned(), rule(RouteMode::Local, WriteTarget::Local));
    let h = test_harness_with_mock_router(router).await;
    for (id, wing) in [("drawer_r", "wing_remote"), ("drawer_b", "wing_both"), ("drawer_h", "wing_here")]
    {
        commit(&h, &authored(id, wing, "notes", &format!("Routed note: a drawer in {wing}."))).await;
    }

    // A `remote`-routed wing sends the correction to its remote. This mock does not support
    // corrections (the `RemoteApi` default reports `drawer_corrections_v1` missing), so it
    // is refused and nothing is stored anywhere.
    let error = correct_error(
        &h,
        json!({"targets": ["drawer_r"], "kind": "corrected", "reason": "x", "content": "Routed note: fixed."}),
    )
    .await;
    assert!(error.contains("does not support drawer corrections") && error.contains("hub"), "{error}");
    assert_eq!(get_drawer(&h, "drawer_r").await["corrections"], json!([]));
    let checked =
        call(&h, "agentpalace_check_duplicate", json!({"content": "Routed note: fixed."})).await;
    assert!(
        checked["matches"].as_array().unwrap().iter().all(|entry| entry["relation"] != "exact"),
        "{checked}"
    );

    // A `write: both` wing files locally and queues the replication (the mock's capability is
    // unknown, so the local write is not blocked).
    let both = correct(
        &h,
        json!({"targets": ["drawer_b"], "kind": "corrected", "reason": "x", "content": "Routed note: fixed in both."}),
    )
    .await;
    assert_eq!(both["replication"]["remote"], "hub", "{both}");
    assert_eq!(get_drawer(&h, "drawer_b").await["corrections"][0]["correction_id"], both["correction_id"]);

    // A locally routed wing is corrected as usual.
    correct_ok(&h, json!({"targets": ["drawer_h"], "kind": "retracted", "reason": "x"})).await;
    // A target the local palace does not hold is reported missing, naming the limit.
    let missing =
        correct(&h, json!({"targets": ["drawer_elsewhere"], "kind": "retracted", "reason": "x"}))
            .await;
    assert_eq!(missing["reason"], "targets_missing");
    assert!(missing["message"].as_str().unwrap().contains("remote palace"), "{missing}");
}

#[tokio::test]
async fn retries_replay_with_explicit_and_derived_operation_ids() {
    let h = test_harness().await;
    let a = add(&h, "wing_retry", "notes", "Retry note: the gate code is 1234.").await;
    let b = add(&h, "wing_retry", "notes", "Retry note: the alarm is set at night.").await;

    let explicit = json!({"targets": [a], "kind": "corrected", "reason": "changed",
                          "content": "Retry note: the gate code is 9876.", "operation_id": "op-1"});
    let first = correct(&h, explicit.clone()).await;
    assert_eq!(first["replayed"], false, "{first}");
    let replay = correct(&h, explicit.clone()).await;
    assert_eq!(replay["replayed"], true, "{replay}");
    assert_eq!(replay["correction_id"], first["correction_id"]);
    assert_eq!(replay["replacement_drawer_id"], first["replacement_drawer_id"]);
    let mut reused = explicit.clone();
    reused["reason"] = json!("another reason");
    let conflict = correct(&h, reused).await;
    assert_eq!(conflict["success"], false);
    assert_eq!(conflict["reason"], "operation_reused");

    // Without an operation_id, an identical retry derives the same key.
    let derived = json!({"targets": [b], "kind": "corrected", "reason": "changed",
                         "content": "Retry note: the alarm is off at night."});
    let first = correct(&h, derived.clone()).await;
    assert_eq!(first["replayed"], false, "{first}");
    assert!(first["operation_id"].as_str().unwrap().starts_with("derived:"));
    let replay = correct(&h, derived.clone()).await;
    assert_eq!(replay["replayed"], true, "{replay}");
    assert_eq!(replay["correction_id"], first["correction_id"]);
    assert_eq!(replay["replacement_drawer_id"], first["replacement_drawer_id"]);
    assert!(replay.get("withdrawn").is_none());

    // After a withdrawal, the derived replay says so instead of filing again.
    withdraw_ok(&h, first["correction_id"].as_str().unwrap()).await;
    let replay = correct(&h, derived.clone()).await;
    assert_eq!(replay["replayed"], true);
    assert!(replay["withdrawn"]["withdrawal_id"].is_string(), "{replay}");
    assert!(replay["message"].as_str().unwrap().contains("new operation_id"), "{replay}");
    assert_eq!(get_drawer(&h, &b).await["head_correction_id"], json!(null));
    let mut fresh = derived;
    fresh["operation_id"] = json!("op-refile");
    let refiled = correct(&h, fresh).await;
    // The refiled replacement is an exact copy of the withdrawn correction's replacement,
    // which stays an ordinary drawer.
    assert_eq!(refiled["reason"], "duplicate", "{refiled}");
}

#[tokio::test]
async fn a_resumed_attempt_is_not_refused_by_its_own_partial_replacement() {
    let h = test_harness().await;
    let a = add(&h, "wing_resume", "notes", "Resume note: the meeting is on Monday.").await;
    let content = "Resume note: the meeting is on Tuesday.";
    let pinned = DrawerId::new("drawer_wing_resume_notes_pinned").unwrap();
    {
        // An earlier attempt began the correction and wrote its replacement, then stopped
        // before committing.
        let mut runtime = h.server.runtime.lock().await;
        let request = NewCorrection {
            kind: CorrectionKind::Corrected,
            wing: WingId::new("wing_resume").unwrap(),
            targets: vec![DrawerId::new(a.as_str()).unwrap()],
            expected_heads: BTreeMap::new(),
            replacement: Some(ProposedReplacement {
                drawer_id: pinned.clone(),
                room: RoomId::new("notes").unwrap(),
                content_hash: hash_text(content),
            }),
            reason: "moved".to_owned(),
            valid_to: None,
            actor: CorrectionActor {
                owner: OwnerIdentity::Local,
                agent: Some(AgentAttribution::caller_asserted("mcp").unwrap()),
                credential: None,
            },
            operation_id: "op-resume".to_owned(),
            correction_id: None,
        };
        let BeginCorrection::Fresh(_) = runtime.storage.begin_correction(&request).await.unwrap()
        else {
            panic!("expected a fresh correction");
        };
        // Built exactly as the tool builds it, so it is embedded and searchable.
        let partial = runtime
            .build_drawer_record(
                pinned.clone(),
                WingId::new("wing_resume").unwrap(),
                RoomId::new("notes").unwrap(),
                None,
                None,
                String::new(),
                "mcp".to_owned(),
                "mcp".to_owned(),
                content.to_owned(),
                OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();
        runtime
            .storage
            .drawer_store()
            .put_drawers(&[partial], DuplicateStrategy::Error)
            .await
            .unwrap();
    }

    let resumed = correct(
        &h,
        json!({"targets": [a], "kind": "corrected", "reason": "moved", "content": content,
               "operation_id": "op-resume"}),
    )
    .await;
    assert_eq!(resumed["success"], true, "{resumed}");
    assert_eq!(resumed["replayed"], false);
    assert_eq!(resumed["replacement_drawer_id"], pinned.as_str());
    let checked = call(&h, "agentpalace_check_duplicate", json!({"content": content})).await;
    let exact = checked["matches"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["relation"] == "exact")
        .collect::<Vec<_>>();
    assert_eq!(exact.len(), 1, "one replacement drawer, not two: {checked}");
    assert_eq!(exact[0]["id"], pinned.as_str());
    let page = search(&h, json!({"query": "resume note", "wing": "wing_resume"})).await;
    assert_eq!(result_ids(&page), [pinned.as_str().to_owned()]);
}

#[tokio::test]
async fn wake_up_shows_correction_and_withdrawal_events() {
    let h = test_harness().await;
    let a = add(&h, "wing_wake", "notes", "Wake note: the shop closes at five.").await;
    let (correction, replacement) = correct_ok(
        &h,
        json!({"targets": [a], "kind": "corrected", "reason": "wrong hour",
               "content": "Wake note: the shop closes at six.", "added_by": "fixer"}),
    )
    .await;
    let replacement = replacement.unwrap();
    withdraw_ok(&h, &correction).await;

    // With the project wing given, its events are listed under `current_project` and are not
    // repeated in `latest_changes` (#146). Without it they are in `latest_changes`.
    let woke = call(&h, "agentpalace_wake_up", json!({"wing": "wing_wake"})).await;
    assert!(
        !woke["latest_changes"].as_array().unwrap().iter().any(|event| {
            event["event_type"] == "drawer_corrected"
                || event["event_type"] == "drawer_correction_withdrawn"
        }),
        "project events must not be repeated in latest changes: {woke}"
    );
    let unscoped = call(&h, "agentpalace_wake_up", json!({})).await;
    for changes in [&unscoped["latest_changes"], &woke["current_project"]["changes"]] {
        let events = changes.as_array().unwrap();
        let corrected =
            events.iter().find(|event| event["event_type"] == "drawer_corrected").unwrap();
        assert_eq!(corrected["entity_id"], correction);
        assert_eq!(corrected["actor"], "fixer");
        assert_eq!(corrected["details"]["wing"], "wing_wake");
        assert_eq!(corrected["details"]["room"], "notes");
        assert_eq!(corrected["details"]["kind"], "corrected");
        assert_eq!(corrected["details"]["targets"], json!([a]));
        assert_eq!(corrected["details"]["replacement"], replacement);
        let summary = corrected["summary"].as_str().unwrap();
        assert!(summary.contains(&a) && summary.contains(&replacement), "{summary}");
        assert!(summary.contains("corrected") && summary.contains("wing_wake/notes"), "{summary}");

        let withdrawn = events
            .iter()
            .find(|event| event["event_type"] == "drawer_correction_withdrawn")
            .unwrap();
        assert_eq!(withdrawn["details"]["withdraws"], correction);
        assert_eq!(withdrawn["details"]["kind"], "corrected");
        assert_eq!(withdrawn["details"]["targets"], json!([a]));
        assert_eq!(withdrawn["details"]["replacement"], replacement);
        let summary = withdrawn["summary"].as_str().unwrap();
        assert!(summary.contains("withdrew") && summary.contains(&correction), "{summary}");
    }
    // The replacement has no separate `drawer_added` event: `drawer_corrected` is its event.
    let events = woke["latest_changes"].as_array().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| event["event_type"] == "drawer_added" && event["entity_id"] == replacement),
        "{events:?}"
    );
}

#[tokio::test]
async fn get_drawer_resolves_a_locator_backed_mined_drawer_and_reports_stale() {
    let h = test_harness().await;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("notes.md");
    let body = b"Mined note: the pump runs at dawn. Other text follows.";
    std::fs::write(&path, body).unwrap();
    let mut record = authored("wing_mined/pump/0001", "wing_mined", "pump", "");
    record.source_file = "notes.md".to_owned();
    record.ingest_mode = "projects".to_owned();
    record.content_hash = hash_text("Mined note: the pump runs at dawn.");
    record.locator = Some(agentpalace_core::SourceLocator {
        byte_start: 0,
        byte_end: 34,
        line_start: 1,
        line_end: 1,
        file_hash: agentpalace_core::hash_bytes(body),
        resolve_root: dir.path().to_string_lossy().into_owned(),
        commit_hash: None,
    });
    {
        let runtime = h.server.runtime.lock().await;
        runtime
            .storage
            .drawer_store()
            .put_drawers(&[record], DuplicateStrategy::Error)
            .await
            .unwrap();
    }

    let read = get_drawer(&h, "wing_mined/pump/0001").await;
    assert_eq!(read["found"], true, "{read}");
    assert_eq!(read["drawer"]["text"], "Mined note: the pump runs at dawn.");
    assert!(read["drawer"].get("stale").is_none(), "{read}");
    assert_eq!(read["drawer"]["provenance"]["source"]["stale"], false);

    // The file changed since mining: the snippet is not served from the new bytes.
    std::fs::write(&path, b"Rewritten: the pump was removed.").unwrap();
    let read = get_drawer(&h, "wing_mined/pump/0001").await;
    assert_eq!(read["drawer"]["stale"], true, "{read}");
    assert_eq!(read["drawer"]["provenance"]["source"]["stale"], true);
    assert!(read["drawer"]["text"].as_str().unwrap().starts_with("[stale]"), "{read}");
}

#[tokio::test]
async fn an_explicit_operation_id_replays_after_the_first_target_was_deleted() {
    let h = test_harness().await;
    let a = add(&h, "wing_gone", "notes", "Gone note: the hut has a red door.").await;
    let request = json!({"targets": [a], "kind": "corrected", "reason": "repainted",
                         "content": "Gone note: the hut has a green door.", "operation_id": "op-gone"});
    let first = correct(&h, request.clone()).await;
    assert_eq!(first["success"], true, "{first}");
    let deleted = call(&h, "agentpalace_delete_drawer", json!({"drawer_id": a})).await;
    assert_eq!(deleted["success"], true, "{deleted}");

    let replay = correct(&h, request.clone()).await;
    assert_eq!(replay["success"], true, "{replay}");
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["correction_id"], first["correction_id"]);
    assert_eq!(replay["replacement_drawer_id"], first["replacement_drawer_id"]);

    let mut changed = request.clone();
    changed["content"] = json!("Gone note: the hut has a blue door.");
    let reused = correct(&h, changed).await;
    assert_eq!(reused["success"], false, "{reused}");
    assert_eq!(reused["reason"], "operation_reused");

    // Without an operation_id there is nothing to recover, so the target is reported missing.
    let mut derived = request;
    derived.as_object_mut().unwrap().remove("operation_id");
    let missing = correct(&h, derived).await;
    assert_eq!(missing["reason"], "targets_missing", "{missing}");
    assert_eq!(missing["target_ids"], json!([a]));
}

#[test]
fn the_lineage_walk_reports_a_lineage_past_its_limit_instead_of_a_partial_one() {
    // ids[0] was introduced by a correction of ids[1], which was introduced by one of ids[2]...
    let ids = (0..=5)
        .map(|index| DrawerId::new(format!("drawer_chain_{index}").as_str()).unwrap())
        .collect::<Vec<_>>();
    let targets_of = |id: &DrawerId| -> std::result::Result<Vec<DrawerId>, std::convert::Infallible> {
        let at = ids.iter().position(|candidate| candidate == id).unwrap();
        Ok(ids.get(at + 1).cloned().into_iter().collect())
    };
    assert_eq!(
        lineage_ancestors(&ids[..1], 5, targets_of).unwrap(),
        Lineage::Complete(ids[1..].to_vec()),
        "nearest ancestor first, the start left out"
    );
    assert_eq!(lineage_ancestors(&ids[..1], 4, targets_of).unwrap(), Lineage::TooLong);
    assert_eq!(lineage_ancestors(&ids[..1], 0, targets_of).unwrap(), Lineage::TooLong);
    assert_eq!(lineage_ancestors(&ids[5..], 0, targets_of).unwrap(), Lineage::Complete(Vec::new()));

    // A cycle ends the walk: each drawer is visited once.
    let ring = |id: &DrawerId| -> std::result::Result<Vec<DrawerId>, std::convert::Infallible> {
        let at = ids.iter().position(|candidate| candidate == id).unwrap();
        Ok(vec![ids[(at + 1) % ids.len()].clone()])
    };
    assert_eq!(lineage_ancestors(&ids[..1], 5, ring).unwrap(), Lineage::Complete(ids[1..].to_vec()));
}

/// The lineage walk fails closed. Unit tests run it with a small limit
/// (`MAX_HELD_LINEAGE_DRAWERS`), so a short chain of corrections reaches it through the tools.
/// Up to the limit every correction of the chain is kept local by the first drawer's `diary:`
/// label. One step further the walk cannot reach that label, and the write is refused with an
/// error instead of following the wing's routing to the remote: for a correction, a delete
/// and a move.
#[tokio::test]
async fn a_lineage_past_the_walk_limit_is_refused_instead_of_routed_to_the_remote() {
    let mut remotes: BTreeMap<String, Arc<dyn agentpalace_remote::RemoteApi>> = BTreeMap::new();
    remotes.insert("hub".to_owned(), Arc::new(LibMockRemote::default()));
    let mut router = make_lib_router(remotes);
    let both = || ResolvedRouteRule {
        mode: RouteMode::Combined,
        remote: Some("hub".to_owned()),
        write: WriteTarget::Both,
    };
    router.rules.wings.insert("wing_deep".to_owned(), both());
    router.rules.wings.insert("wing_deep_to".to_owned(), both());
    let h = test_harness_with_mock_router(router).await;

    let first = call(
        &h,
        "agentpalace_add_drawer",
        json!({"wing": "wing_deep", "room": "notes", "content": "Deep note: revision 0 of the plan.",
               "source_file": "diary:deep"}),
    )
    .await;
    assert_eq!(first["success"], true, "{first}");
    let mut head = first["drawer_id"].as_str().unwrap().to_owned();
    let mut last_correction = String::new();
    // Revision 1 corrects the labelled drawer itself. Revision `n` corrects a replacement with
    // `n - 1` ancestors, so the last one here walks exactly the limit.
    for revision in 1..=MAX_HELD_LINEAGE_DRAWERS + 1 {
        let corrected = correct(
            &h,
            json!({"targets": [head], "kind": "corrected", "reason": "revised",
                   "content": format!("Deep note: revision {revision} of the plan.")}),
        )
        .await;
        assert_eq!(corrected["success"], true, "revision {revision}: {corrected}");
        assert!(corrected.get("replication").is_none(), "revision {revision}: {corrected}");
        head = corrected["replacement_drawer_id"].as_str().unwrap().to_owned();
        last_correction = corrected["correction_id"].as_str().unwrap().to_owned();
    }

    for (tool, arguments) in [
        (
            "agentpalace_correct_drawer",
            json!({"targets": [head], "kind": "corrected", "reason": "revised",
                   "content": "Deep note: one revision too many."}),
        ),
        ("agentpalace_delete_drawer", json!({"drawer_id": head})),
    ] {
        let error = call_error(&h, tool, arguments).await;
        assert!(error.contains("nothing was stored and nothing was sent"), "{tool}: {error}");
        assert!(error.contains(&head), "{tool}: {error}");
    }
    assert_eq!(get_drawer(&h, &head).await["corrections"], json!([]), "nothing was filed");

    // The withdrawal names the last target too, whose lineage is within the limit, so it is
    // found to be local. The former replacement then moves only if its own lineage can be read.
    let withdrawn = withdraw_ok(&h, &last_correction).await;
    assert!(withdrawn.get("replication").is_none(), "{withdrawn}");
    let error = call_error(
        &h,
        "agentpalace_move_drawer",
        json!({"drawer_id": head, "wing": "wing_deep_to"}),
    )
    .await;
    assert!(error.contains("nothing was stored and nothing was sent"), "move: {error}");
}
