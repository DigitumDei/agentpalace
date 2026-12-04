#![allow(clippy::unwrap_used, missing_docs)]
//! Wall-clock measurement of one `agentpalace_traverse` call on a 24,000-drawer temporary
//! palace shaped like the one in issue #132. Ignored by default; run it with
//!
//! ```text
//! cargo test -p agentpalace-mcp --release --test traverse_bench -- --ignored --nocapture
//! ```
//!
//! It never touches a real palace: everything lives in a `TempDir`.

use std::time::Instant;

use agentpalace_config::{
    AgentPalaceConfig, FederationRuntimeConfig, LowCpuRuntimeConfig, MaintenanceRuntimeConfig,
    ServerRuntimeConfig,
};
use agentpalace_core::{DrawerId, DrawerRecord, EmbeddingProfile, RoomId, WingId};
use agentpalace_mcp::{DeterministicStubProvider, JsonRpcRequest, McpServer, decode_tool_payload};
use agentpalace_storage::{DrawerStore, DuplicateStrategy, StorageEngine};
use serde_json::json;
use tempfile::TempDir;
use time::macros::datetime;

fn config(dir: &TempDir) -> AgentPalaceConfig {
    let mut maintenance = MaintenanceRuntimeConfig::defaults();
    maintenance.background_enabled = false;
    AgentPalaceConfig {
        schema_version: 1,
        collection_name: "agentpalace_drawers".to_owned(),
        palace_path: dir.path().join("palace"),
        embedding_profile: EmbeddingProfile::Balanced,
        low_cpu: LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced),
        server: ServerRuntimeConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            token_file: dir.path().join("tokens.json"),
            checkouts: std::collections::BTreeMap::new(),
        },
        maintenance,
        search: agentpalace_config::SearchRuntimeConfig::defaults(),
        federation: FederationRuntimeConfig::default(),
    }
}

fn drawer(index: usize, wing: &str, room: &str, ingest_mode: &str) -> DrawerRecord {
    let dimensions = EmbeddingProfile::Balanced.metadata().dimensions;
    let content = format!("drawer {index} in {wing}/{room}: {}", "lorem ipsum ".repeat(40));
    DrawerRecord {
        id: DrawerId::new(format!("{wing}/{room}/{index:06}")).unwrap(),
        wing: WingId::new(wing).unwrap(),
        room: RoomId::new(room).unwrap(),
        hall: Some("hall_facts".to_owned()),
        date: None,
        source_file: format!("{room}/file-{index}.md"),
        chunk_index: 0,
        ingest_mode: ingest_mode.to_owned(),
        extract_mode: None,
        added_by: "bench".to_owned(),
        filed_at: datetime!(2026-09-01 00:00:00 UTC),
        importance: None,
        emotional_weight: None,
        weight: None,
        content_hash: format!("hash-{index}"),
        content,
        embedding: vec![0.01; dimensions],
        locator: None,
        view_metadata: None,
        provenance: None,
    }
}

/// 24,000 drawers: curated multi-wing rooms with a few drawers each, one wing with 60 mined
/// single-wing directory-rooms of 350 drawers each, and mined multi-wing rooms such as `src`.
fn fixture() -> Vec<DrawerRecord> {
    let wings = (0..8).map(|index| format!("wing_project_{index}")).collect::<Vec<_>>();
    let mut drawers = Vec::new();
    let mut index = 0usize;
    let mut push = |drawers: &mut Vec<DrawerRecord>, wing: &str, room: &str, mode: &str| {
        drawers.push(drawer(index, wing, room, mode));
        index += 1;
    };
    for wing in &wings {
        for _ in 0..3 {
            push(&mut drawers, wing, "investigations", "mcp");
        }
    }
    for (offset, room) in
        ["operations", "decisions", "reference", "architecture", "configuration", "diary-notes"]
            .iter()
            .enumerate()
    {
        for wing in wings.iter().skip(offset % 3).take(5) {
            for _ in 0..4 {
                push(&mut drawers, wing, room, "mcp");
            }
        }
    }
    for room in 0..60 {
        for _ in 0..350 {
            push(&mut drawers, "wing_project_0", &format!("banking_{room:02}_patch"), "projects");
        }
    }
    for wing in wings.iter().take(4) {
        for _ in 0..(24_000usize.saturating_sub(21_000 + 24 + 120) / 4) {
            push(&mut drawers, wing, "src", "projects");
        }
    }
    drawers
}

fn traverse_request(id: u64) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: Some("2.0".to_owned()),
        id: Some(json!(id)),
        method: "tools/call".to_owned(),
        params: json!({
            "name": "agentpalace_traverse",
            "arguments": {"start_room": "investigations", "max_hops": 1},
        }),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "timing measurement; run explicitly with --ignored --nocapture"]
async fn traverse_latency_on_a_24k_drawer_palace() {
    let dir = TempDir::new().unwrap();
    let config = config(&dir);
    let drawers = fixture();
    let total = drawers.len();
    {
        let engine =
            StorageEngine::open(&config.palace_path, EmbeddingProfile::Balanced).await.unwrap();
        for chunk in drawers.chunks(4_000) {
            engine.drawer_store().put_drawers(chunk, DuplicateStrategy::Error).await.unwrap();
        }
    }
    println!("fixture: {total} drawers");

    let server = McpServer::from_parts(
        config.clone(),
        DeterministicStubProvider::new(EmbeddingProfile::Balanced),
    )
    .await
    .unwrap();
    let mut id = 0;
    let mut time_call = |label: &str| {
        id += 1;
        let request = traverse_request(id);
        let server = server.clone();
        let label = label.to_owned();
        async move {
            let started = Instant::now();
            let response = server.handle_request(request).await;
            let elapsed = started.elapsed();
            let payload = decode_tool_payload(&response).unwrap();
            let steps = payload.as_array().map_or(0, Vec::len);
            println!("{label}: {:.1} ms ({steps} steps)", elapsed.as_secs_f64() * 1_000.0);
        }
    };
    time_call("first call (cold: no snapshot in memory or persisted)").await;
    for run in 1..=5 {
        time_call(&format!("repeat call {run} (warm)")).await;
    }
    drop(server);

    // A fresh process on the same palace: nothing in memory, but a persisted snapshot exists.
    let second =
        McpServer::from_parts(config, DeterministicStubProvider::new(EmbeddingProfile::Balanced))
            .await
            .unwrap();
    let started = Instant::now();
    let response = second.handle_request(traverse_request(100)).await;
    let elapsed = started.elapsed();
    assert!(decode_tool_payload(&response).is_some());
    println!(
        "new server instance, first call (persisted snapshot only): {:.1} ms",
        elapsed.as_secs_f64() * 1_000.0
    );

    // Where the time goes: a tool call that touches no storage, then the storage steps alone.
    let started = Instant::now();
    second
        .handle_request(JsonRpcRequest {
            jsonrpc: Some("2.0".to_owned()),
            id: Some(json!(101)),
            method: "tools/call".to_owned(),
            params: json!({"name": "agentpalace_get_aaak_spec", "arguments": {}}),
        })
        .await;
    println!(
        "breakdown: agentpalace_get_aaak_spec call (no graph work): {:.1} ms",
        started.elapsed().as_secs_f64() * 1_000.0
    );
    let engine =
        StorageEngine::open(&config_path(&dir), EmbeddingProfile::Balanced).await.unwrap();
    let started = Instant::now();
    let version = engine.drawer_store().data_version().await.unwrap();
    println!(
        "breakdown: data_version read: {:.1} ms ({})",
        started.elapsed().as_secs_f64() * 1_000.0,
        version.is_some()
    );
    let persisted = agentpalace_graph::load_palace_graph(engine.operational_store())
        .unwrap()
        .map(|document| document.data_version);
    println!(
        "breakdown: persisted snapshot version matches current: {}",
        persisted.as_deref() == version.as_deref()
    );
    let started = Instant::now();
    agentpalace_graph::derive_palace_graph_from_store(engine.drawer_store()).await.unwrap();
    println!(
        "breakdown: derive from projected columns: {:.1} ms",
        started.elapsed().as_secs_f64() * 1_000.0
    );
    let started = Instant::now();
    let all = engine
        .drawer_store()
        .list_drawers(&agentpalace_storage::DrawerFilter::default())
        .await
        .unwrap();
    println!(
        "breakdown: full list_drawers scan (the old derivation input): {:.1} ms ({} rows)",
        started.elapsed().as_secs_f64() * 1_000.0,
        all.len()
    );
}

fn config_path(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join("palace")
}

/// About 24,000 drawers in 889 rooms over 22 wings, close to the issue's palace (912 rooms,
/// 22 wings): a curated `investigations` room in every wing, six curated rooms in 3-7 wings,
/// 40 mined single-wing directory-rooms per wing (25 drawers each), and mined multi-wing
/// `src` and `documentation`.
fn many_room_fixture() -> Vec<DrawerRecord> {
    let wings = (0..22).map(|index| format!("wing_{index:02}")).collect::<Vec<_>>();
    let mut drawers = Vec::new();
    let mut index = 0usize;
    let mut push = |drawers: &mut Vec<DrawerRecord>, wing: &str, room: &str, mode: &str| {
        drawers.push(drawer(index, wing, room, mode));
        index += 1;
    };
    for wing in &wings {
        for _ in 0..3 {
            push(&mut drawers, wing, "investigations", "mcp");
        }
    }
    let curated: [(&str, &[usize]); 6] = [
        ("operations", &[0, 1, 2]),
        ("decisions", &[3, 4, 5]),
        ("reference", &[0, 5, 10]),
        ("architecture", &[10, 11, 12, 13, 14]),
        ("configuration", &[15, 16, 17, 18, 19, 20, 21]),
        ("diary-notes", &[1, 7, 13, 19]),
    ];
    for (room, members) in curated {
        for &wing in members {
            for _ in 0..4 {
                push(&mut drawers, &wings[wing], room, "mcp");
            }
        }
    }
    for (number, wing) in wings.iter().enumerate() {
        for room in 0..40 {
            for _ in 0..25 {
                push(&mut drawers, wing, &format!("dir_{number:02}_{room:02}"), "projects");
            }
        }
    }
    for (room, span, each) in [("src", 4, 300), ("documentation", 3, 200)] {
        for wing in wings.iter().take(span) {
            for _ in 0..each {
                push(&mut drawers, wing, room, "projects");
            }
        }
    }
    drawers
}

/// Rooms per hop from `start` over shared wings, every room included (no limit).
fn hop_sizes(snapshot: &agentpalace_graph::PalaceGraphSnapshot, start: &str) -> Vec<usize> {
    let mut visited = std::collections::BTreeSet::from([start.to_owned()]);
    let mut wings =
        snapshot.nodes[start].wings.iter().cloned().collect::<std::collections::BTreeSet<_>>();
    let mut sizes = vec![1];
    loop {
        let next = snapshot
            .nodes
            .values()
            .filter(|node| {
                !visited.contains(&node.room) && node.wings.iter().any(|w| wings.contains(w))
            })
            .collect::<Vec<_>>();
        if next.is_empty() {
            return sizes;
        }
        sizes.push(next.len());
        for node in next {
            visited.insert(node.room.clone());
            wings.extend(node.wings.iter().cloned());
        }
    }
}

fn traverse_call(id: u64, arguments: serde_json::Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: Some("2.0".to_owned()),
        id: Some(json!(id)),
        method: "tools/call".to_owned(),
        params: json!({"name": "agentpalace_traverse", "arguments": arguments}),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "timing measurement; run explicitly with --ignored --nocapture"]
async fn default_two_hop_traverse_on_a_many_room_palace() {
    let dir = TempDir::new().unwrap();
    let config = config(&dir);
    let drawers = many_room_fixture();
    let total = drawers.len();
    {
        let engine =
            StorageEngine::open(&config.palace_path, EmbeddingProfile::Balanced).await.unwrap();
        for chunk in drawers.chunks(4_000) {
            engine.drawer_store().put_drawers(chunk, DuplicateStrategy::Error).await.unwrap();
        }
        let snapshot =
            agentpalace_graph::derive_palace_graph_from_store(engine.drawer_store()).await.unwrap();
        println!("many-room fixture: {total} drawers, {} rooms", snapshot.nodes.len());
        for start in ["investigations", "operations"] {
            println!(
                "hop sizes from {start} (rooms per hop, hop 0 first): {:?}",
                hop_sizes(&snapshot, start)
            );
        }
    }

    let server =
        McpServer::from_parts(config, DeterministicStubProvider::new(EmbeddingProfile::Balanced))
            .await
            .unwrap();
    let mut id = 0;
    for start in ["investigations", "operations"] {
        for _ in 0..6 {
            id += 1;
            let started = Instant::now();
            let response =
                server.handle_request(traverse_call(id, json!({"start_room": start}))).await;
            let elapsed = started.elapsed();
            let steps = decode_tool_payload(&response).unwrap().as_array().map_or(0, Vec::len);
            let label = if id == 1 { "cold" } else { "warm" };
            println!(
                "default traverse (2 hops) from {start}, {label}: {:.2} ms ({steps} steps)",
                elapsed.as_secs_f64() * 1_000.0
            );
        }
    }
}
