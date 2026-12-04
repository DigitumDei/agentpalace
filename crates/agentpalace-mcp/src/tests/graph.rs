//! Palace graph tools: mined versus curated rooms, ranking, and the snapshot reused while the
//! drawer data is unchanged (issue #132).
//!
//! The harness seeds `auth-migration` in `wing_code` and `wing_team` with `fixtures` drawers,
//! which count as curated.

use agentpalace_storage::GraphStore;

use super::*;

async fn call(
    server: &McpServer<DeterministicStubProvider>,
    name: &str,
    arguments: Value,
) -> Value {
    let response = server.handle_request(tool_call(1, name, arguments)).await;
    decode_tool_payload(&response)
        .unwrap_or_else(|| panic!("`{name}` returned no payload: {response}"))
}

async fn add(
    server: &McpServer<DeterministicStubProvider>,
    wing: &str,
    room: &str,
    content: &str,
) -> String {
    let payload = call(
        server,
        "agentpalace_add_drawer",
        json!({"wing": wing, "room": room, "content": content, "allow_near_duplicate": true}),
    )
    .await;
    assert_eq!(payload["success"], true, "add failed: {payload}");
    payload["drawer_id"].as_str().unwrap().to_owned()
}

fn mined_drawer(id: &str, wing: &str, room: &str) -> DrawerRecord {
    let mut drawer =
        test_diary_drawer(id, &format!("mined source {id}"), datetime!(2026-04-11 09:00:00 UTC));
    drawer.wing = WingId::new(wing).unwrap();
    drawer.room = RoomId::new(room).unwrap();
    drawer.hall = None;
    drawer.ingest_mode = "projects".to_owned();
    drawer.source_file = format!("{room}/{id}.rs");
    drawer
}

/// Adds mined `src` (in both seeded wings: a mined tunnel) and mined `build` (`wing_code`
/// only), plus a curated `planning` room in `wing_team`.
async fn seed_mixed_palace(harness: &TestHarness) {
    {
        let runtime = harness.server.runtime.lock().await;
        let drawers = vec![
            mined_drawer("m1", "wing_code", "src"),
            mined_drawer("m2", "wing_code", "src"),
            mined_drawer("m3", "wing_team", "src"),
            mined_drawer("m4", "wing_code", "build"),
            mined_drawer("m5", "wing_code", "build"),
            mined_drawer("m6", "wing_code", "build"),
        ];
        runtime
            .storage
            .drawer_store()
            .put_drawers(&drawers, DuplicateStrategy::Error)
            .await
            .unwrap();
    }
    add(&harness.server, "wing_team", "planning", "quarterly planning notes for the team").await;
}

fn rooms(steps: &Value) -> Vec<String> {
    steps.as_array().unwrap().iter().map(|step| step["room"].as_str().unwrap().to_owned()).collect()
}

async fn derivations(server: &McpServer<DeterministicStubProvider>) -> u64 {
    server.runtime.lock().await.graph_cache.derivations()
}

#[tokio::test]
async fn traverse_ranks_curated_rooms_first_and_honours_include_mined_and_limit() {
    let harness = test_harness().await;
    seed_mixed_palace(&harness).await;

    let steps = call(
        &harness.server,
        "agentpalace_traverse",
        json!({"start_room": "auth-migration", "max_hops": 1}),
    )
    .await;
    // Still a bare array of steps, as before.
    assert_eq!(rooms(&steps), ["auth-migration", "planning", "src", "build"]);
    let steps = steps.as_array().unwrap();
    assert_eq!(steps[0]["hop"], 0);
    assert_eq!(steps[0]["origin"], "curated");
    assert!(steps[0].get("omitted").is_none(), "no `omitted` when nothing is cut");
    // `planning` shares one wing, `src` two: curated still comes first.
    assert_eq!(steps[1]["origin"], "curated");
    assert_eq!(steps[1]["connected_via"], json!(["wing_team"]));
    assert_eq!(steps[2]["origin"], "mined");
    assert_eq!(steps[2]["connected_via"], json!(["wing_code", "wing_team"]));
    assert_eq!(steps[3]["origin"], "mined");
    assert_eq!(steps[3]["count"], 3);

    let curated = call(
        &harness.server,
        "agentpalace_traverse",
        json!({"start_room": "auth-migration", "max_hops": 2, "include_mined": false}),
    )
    .await;
    assert_eq!(rooms(&curated), ["auth-migration", "planning"]);

    let limited = call(
        &harness.server,
        "agentpalace_traverse",
        json!({"start_room": "auth-migration", "max_hops": 1, "limit": 2}),
    )
    .await;
    assert_eq!(rooms(&limited), ["auth-migration", "planning"]);
    assert_eq!(limited[0]["omitted"], 2);
    assert!(limited[1].get("omitted").is_none());

    // `limit` is clamped to 1..=200.
    let clamped = call(
        &harness.server,
        "agentpalace_traverse",
        json!({"start_room": "auth-migration", "max_hops": 1, "limit": 0}),
    )
    .await;
    assert_eq!(rooms(&clamped), ["auth-migration"]);
    assert_eq!(clamped[0]["omitted"], 3);

    let bad = harness
        .server
        .handle_request(tool_call(
            2,
            "agentpalace_traverse",
            json!({"start_room": "auth-migration", "include_mined": "no"}),
        ))
        .await;
    assert!(bad["error"]["message"].as_str().unwrap().contains("include_mined"), "{bad}");
}

#[tokio::test]
async fn find_tunnels_and_graph_stats_classify_mined_rooms() {
    let harness = test_harness().await;
    seed_mixed_palace(&harness).await;

    let tunnels = call(&harness.server, "agentpalace_find_tunnels", json!({})).await;
    assert_eq!(rooms(&tunnels), ["auth-migration", "src"]);
    assert_eq!(tunnels[0]["origin"], "curated");
    assert_eq!(tunnels[1]["origin"], "mined");
    let curated =
        call(&harness.server, "agentpalace_find_tunnels", json!({"include_mined": false})).await;
    assert_eq!(rooms(&curated), ["auth-migration"]);

    let stats = call(&harness.server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(stats["total_rooms"], 4);
    assert_eq!(stats["tunnel_rooms"], 2);
    assert_eq!(stats["mined_rooms"], 2);
    assert_eq!(stats["mined_tunnel_rooms"], 1);
    assert_eq!(stats["total_edges"], 3, "{stats}");
    assert_eq!(rooms(&stats["top_tunnels"]), ["auth-migration"]);
    assert_eq!(stats["top_tunnels"][0]["origin"], "curated");

    let all =
        call(&harness.server, "agentpalace_graph_stats", json!({"include_mined": true})).await;
    assert_eq!(rooms(&all["top_tunnels"]), ["auth-migration", "src"]);
    assert_eq!(all["top_tunnels"][1]["origin"], "mined");
    for key in ["total_rooms", "tunnel_rooms", "total_edges", "mined_rooms", "mined_tunnel_rooms"] {
        assert_eq!(all[key], stats[key], "{key}");
    }
}

#[tokio::test]
async fn graph_snapshot_is_reused_until_an_add_delete_or_mine_changes_the_drawers() {
    let harness = test_harness().await;
    let server = &harness.server;

    call(server, "agentpalace_graph_stats", json!({})).await;
    call(server, "agentpalace_traverse", json!({"start_room": "auth-migration"})).await;
    call(server, "agentpalace_find_tunnels", json!({})).await;
    call(server, "agentpalace_graph_stats", json!({"include_mined": true})).await;
    assert_eq!(derivations(server).await, 1, "unchanged drawers must reuse the snapshot");
    {
        let runtime = server.runtime.lock().await;
        let version = runtime.storage.drawer_store().data_version().await.unwrap().unwrap();
        let persisted = agentpalace_graph::load_palace_graph(runtime.storage.operational_store())
            .unwrap()
            .unwrap();
        assert_eq!(persisted.format, agentpalace_graph::PALACE_GRAPH_FORMAT);
        assert_eq!(persisted.data_version, version);
        assert_eq!(persisted.snapshot.stats.total_rooms, 1);
    }

    // Add.
    let added = add(server, "wing_ops", "runbooks", "how to restart the ingest worker").await;
    let stats = call(server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(stats["total_rooms"], 2);
    assert_eq!(derivations(server).await, 2);
    call(server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(derivations(server).await, 2);

    // Delete.
    let deleted = call(server, "agentpalace_delete_drawer", json!({"drawer_id": added})).await;
    assert_eq!(deleted["success"], true, "{deleted}");
    let stats = call(server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(stats["total_rooms"], 1);
    assert_eq!(derivations(server).await, 3);

    // Repository mining.
    let project = TempDir::new().unwrap();
    std::fs::create_dir_all(project.path().join("backend")).unwrap();
    std::fs::write(
        project.path().join("agentpalace.yaml"),
        "wing: wing_code\nrooms:\n  - name: backend\n    keywords: [auth]\n  - name: general\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("backend/auth.py"),
        "def login():\n    return 'auth token'\n".repeat(40),
    )
    .unwrap();
    {
        let runtime = server.runtime.lock().await;
        let config = agentpalace_config::ConfigLoader::load_project_config(project.path()).unwrap();
        let mut provider = DeterministicStubProvider::new(EmbeddingProfile::Balanced);
        let summary = agentpalace_ingest::ingest_project_with_config(
            &runtime.storage,
            &mut provider,
            &agentpalace_ingest::ProjectIngestRequest::new(project.path()),
            &config,
            Some("graph-test-project"),
        )
        .await
        .unwrap();
        assert!(summary.drawers_written > 0, "{summary:?}");
    }
    let mined = call(server, "agentpalace_traverse", json!({"start_room": "backend"})).await;
    assert_eq!(mined[0]["room"], "backend", "{mined}");
    assert_eq!(mined[0]["origin"], "mined");
    assert_eq!(derivations(server).await, 4);
    let stats = call(server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(stats["mined_rooms"], 1);
    assert_eq!(derivations(server).await, 4);
}

#[tokio::test]
async fn a_second_server_on_the_same_palace_sees_the_firsts_writes() {
    let harness = test_harness().await;
    let config = harness.server.runtime.lock().await.config.clone();
    let second =
        McpServer::from_parts(config, DeterministicStubProvider::new(EmbeddingProfile::Balanced))
            .await
            .unwrap();

    let first_stats = call(&harness.server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(first_stats["total_rooms"], 1);
    assert_eq!(derivations(&harness.server).await, 1);
    // The second instance reuses the snapshot the first persisted for the same data.
    let second_stats = call(&second, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(second_stats, first_stats);
    assert_eq!(derivations(&second).await, 0);

    // The second instance writes; the first must not serve its in-memory snapshot.
    add(&second, "wing_team", "crossover", "notes shared across the two servers").await;
    let steps = call(
        &harness.server,
        "agentpalace_traverse",
        json!({"start_room": "auth-migration", "max_hops": 1}),
    )
    .await;
    assert_eq!(rooms(&steps), ["auth-migration", "crossover"]);
    assert_eq!(derivations(&harness.server).await, 2);

    // And the first's write is seen by the second, again through the persisted snapshot.
    add(&harness.server, "wing_code", "handoff", "notes written by the first server").await;
    let stats = call(&harness.server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(stats["total_rooms"], 3);
    let stats = call(&second, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(stats["total_rooms"], 3);
    assert_eq!(derivations(&second).await, 0);
}

#[tokio::test]
async fn an_old_format_persisted_snapshot_is_ignored_and_replaced() {
    let harness = test_harness().await;
    {
        let runtime = harness.server.runtime.lock().await;
        // What an older build persisted: the bare snapshot, no format or data version.
        let stale = agentpalace_graph::derive_palace_graph(&[mined_drawer(
            "ghost",
            "wing_old",
            "ghost-room",
        )]);
        runtime
            .storage
            .operational_store()
            .put_graph_document(&agentpalace_storage::GraphDocument {
                graph_key: agentpalace_graph::PALACE_GRAPH_KEY.to_owned(),
                payload: serde_json::to_value(&stale).unwrap(),
                updated_at: datetime!(2026-01-01 00:00:00 UTC),
            })
            .unwrap();
    }

    let stats = call(&harness.server, "agentpalace_graph_stats", json!({})).await;
    assert_eq!(stats["total_rooms"], 1, "{stats}");
    assert_eq!(rooms(&stats["top_tunnels"]), ["auth-migration"]);
    assert_eq!(derivations(&harness.server).await, 1);
    let runtime = harness.server.runtime.lock().await;
    let persisted =
        agentpalace_graph::load_palace_graph(runtime.storage.operational_store()).unwrap().unwrap();
    assert_eq!(persisted.format, agentpalace_graph::PALACE_GRAPH_FORMAT);
    assert!(!persisted.snapshot.nodes.contains_key("ghost-room"));
}

#[test]
fn graph_tool_arguments_are_declared_and_the_tool_count_is_unchanged() {
    assert_eq!(tool_definitions().len(), 74);
    let schema = |name: &str| {
        tool_definitions().into_iter().find(|tool| tool.name == name).unwrap().input_schema
    };
    let traverse = schema("agentpalace_traverse");
    assert_eq!(traverse["properties"]["include_mined"]["type"], "boolean");
    assert_eq!(traverse["properties"]["limit"]["type"], "integer");
    assert_eq!(traverse["required"], json!(["start_room"]));
    assert_eq!(
        schema("agentpalace_find_tunnels")["properties"]["include_mined"]["type"],
        "boolean"
    );
    assert_eq!(schema("agentpalace_graph_stats")["properties"]["include_mined"]["type"], "boolean");
}
