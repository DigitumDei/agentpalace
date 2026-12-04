//! MCP capability profiles (#115): exact `tools/list` per profile, disabled tools answered as
//! unknown names, and no side effects from a disabled call.

use super::*;

/// The `memory` profile's `tools/list`, in order. Checked in so that a reclassification shows
/// up as a diff here.
const EXPECTED_MEMORY: &[&str] = &[
    "agentpalace_wake_up",
    "agentpalace_status",
    "agentpalace_remote_auth_start",
    "agentpalace_remote_auth_status",
    "agentpalace_list_wings",
    "agentpalace_list_rooms",
    "agentpalace_get_taxonomy",
    "agentpalace_get_aaak_spec",
    "agentpalace_kg_query",
    "agentpalace_kg_add",
    "agentpalace_kg_invalidate",
    "agentpalace_kg_timeline",
    "agentpalace_kg_stats",
    "agentpalace_traverse",
    "agentpalace_find_tunnels",
    "agentpalace_graph_stats",
    "agentpalace_search",
    "agentpalace_check_duplicate",
    "agentpalace_add_drawer",
    "agentpalace_delete_drawer",
    "agentpalace_move_drawer",
    "agentpalace_correct_drawer",
    "agentpalace_get_drawer",
    "agentpalace_diary_write",
    "agentpalace_diary_read",
    "agentpalace_diary_update",
    "agentpalace_get_changes_since",
    "agentpalace_identity_read",
    "agentpalace_identity_update",
    "agentpalace_lineage_set",
    "agentpalace_self_observation_propose",
    "agentpalace_self_observation_review",
    "agentpalace_identity_packet",
    "agentpalace_migration_record",
];

/// The `coordination` profile's `tools/list`, in order.
const EXPECTED_COORDINATION: &[&str] = &[
    "agentpalace_status",
    "agentpalace_remote_auth_start",
    "agentpalace_remote_auth_status",
    "agentpalace_coordination_wings",
    "agentpalace_task_create",
    "agentpalace_task_list",
    "agentpalace_task_get",
    "agentpalace_task_claim",
    "agentpalace_task_renew",
    "agentpalace_task_transition",
    "agentpalace_message_send",
    "agentpalace_message_get",
    "agentpalace_message_acknowledge",
    "agentpalace_inbox_read",
    "agentpalace_artifact_put",
    "agentpalace_artifact_get",
    "agentpalace_result_put",
    "agentpalace_result_get",
    "agentpalace_coordination_event_get",
    "agentpalace_coordination_events",
    "agentpalace_skill_propose",
    "agentpalace_skill_get",
    "agentpalace_skill_versions",
    "agentpalace_skill_list",
    "agentpalace_skill_record_outcome",
    "agentpalace_skill_promote",
    "agentpalace_skill_retire",
    "agentpalace_skill_reviews",
    "agentpalace_delegation_span_start",
    "agentpalace_delegation_span_get",
    "agentpalace_delegation_span_close",
    "agentpalace_delegation_spans_for_task",
    "agentpalace_delegation_checkpoint_append",
    "agentpalace_delegation_checkpoint_get",
    "agentpalace_delegation_trace",
    "agentpalace_a2a_agent_card",
    "agentpalace_a2a_task_import",
    "agentpalace_a2a_task_export",
    "agentpalace_a2a_message_import",
    "agentpalace_a2a_artifact_import",
    "agentpalace_mcp_tasks_get",
    "agentpalace_mcp_tasks_update",
    "agentpalace_mcp_tasks_cancel",
    "agentpalace_mcp_tasks_import",
];

/// A name that is not a tool on any profile.
const MADE_UP_TOOL: &str = "agentpalace_not_a_real_tool";

fn tools_list_request(id: i64) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: Some("2.0".to_owned()),
        id: Some(json!(id)),
        method: "tools/list".to_owned(),
        params: json!({}),
    }
}

async fn listed_names(server: &McpServer<DeterministicStubProvider>) -> Vec<String> {
    let response = server.handle_request(tools_list_request(1)).await;
    response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn profile_names_round_trip_and_reject_unknown_names() {
    for profile in McpProfile::ALL {
        assert_eq!(profile.as_str().parse::<McpProfile>().unwrap(), profile);
        assert_eq!(profile.to_string(), profile.as_str());
    }
    assert_eq!(McpProfile::default(), McpProfile::Full);
    assert!("bogus".parse::<McpProfile>().is_err());
    assert!("Memory".parse::<McpProfile>().is_err());
}

#[tokio::test]
async fn tools_list_is_exact_for_each_profile() {
    let harness = test_harness().await;
    let unprofiled = &harness.server;
    assert_eq!(unprofiled.profile(), McpProfile::Full);

    let memory = listed_names(&unprofiled.clone().with_profile(McpProfile::Memory)).await;
    assert_eq!(memory, EXPECTED_MEMORY);
    assert_eq!(McpProfile::Memory.tool_names(), EXPECTED_MEMORY);

    let coordination =
        listed_names(&unprofiled.clone().with_profile(McpProfile::Coordination)).await;
    assert_eq!(coordination, EXPECTED_COORDINATION);
    assert_eq!(McpProfile::Coordination.tool_names(), EXPECTED_COORDINATION);

    // `full` is byte-for-byte the unprofiled response, and is every tool.
    let full_server = unprofiled.clone().with_profile(McpProfile::Full);
    assert_eq!(
        serde_json::to_string(&full_server.handle_request(tools_list_request(7)).await).unwrap(),
        serde_json::to_string(&unprofiled.handle_request(tools_list_request(7)).await).unwrap()
    );
    let full = listed_names(&full_server).await;
    let all = ToolName::all().into_iter().map(|tool| tool.as_str().to_owned()).collect::<Vec<_>>();
    assert_eq!(full, all);
    assert_eq!(
        tool_definitions().into_iter().map(|tool| tool.name).collect::<Vec<_>>(),
        tool_definitions_for_profile(McpProfile::Full)
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>()
    );

    // memory ∪ coordination = full, and the overlap is exactly the shared tools.
    let union = memory.iter().chain(&coordination).cloned().collect::<BTreeSet<_>>();
    assert_eq!(union, full.iter().cloned().collect::<BTreeSet<_>>());
    let overlap = memory.iter().filter(|name| coordination.contains(name)).collect::<Vec<_>>();
    assert_eq!(
        overlap,
        ["agentpalace_status", "agentpalace_remote_auth_start", "agentpalace_remote_auth_status"]
    );

    // A restricted profile's definitions are the full definitions, unchanged.
    for profile in [McpProfile::Memory, McpProfile::Coordination] {
        for tool in tool_definitions_for_profile(profile) {
            let full_tool = tool_definitions().into_iter().find(|t| t.name == tool.name).unwrap();
            assert_eq!(tool.description, full_tool.description);
            assert_eq!(tool.input_schema, full_tool.input_schema);
        }
    }
}

/// Every tool outside a profile answers exactly as a made-up name does, apart from the echoed
/// name. All tools are covered, for both restricted profiles.
#[tokio::test]
async fn every_disabled_tool_is_indistinguishable_from_an_unknown_name() {
    let harness = test_harness().await;
    let mut checked = 0usize;
    for profile in [McpProfile::Memory, McpProfile::Coordination] {
        let server = harness.server.clone().with_profile(profile);
        for (index, tool) in ToolName::all().into_iter().enumerate() {
            if profile.offers(tool) {
                continue;
            }
            let id = i64::try_from(index).unwrap() + 100;
            let name = tool.as_str();
            for arguments in [json!({}), json!({"wing":"wing_x","content":"x","task_id":"t"})] {
                let disabled = server.handle_request(tool_call(id, name, arguments.clone())).await;
                let unknown = server.handle_request(tool_call(id, MADE_UP_TOOL, arguments)).await;
                let expected = serde_json::to_string(&unknown).unwrap().replace(MADE_UP_TOOL, name);
                assert_eq!(
                    serde_json::to_string(&disabled).unwrap(),
                    expected,
                    "{name} under {profile} must answer as an unknown tool"
                );
            }
            assert_eq!(
                server.handle_request(tool_call(id, name, json!({}))).await["error"]["message"],
                format!("Unknown tool: {name}")
            );
            checked += 1;
        }
    }
    // 75 tools: memory hides the 41 coordination-only tools, coordination hides the 31
    // memory-only tools.
    assert_eq!(checked, (ToolName::all().len() - EXPECTED_MEMORY.len())
        + (ToolName::all().len() - EXPECTED_COORDINATION.len()));
}

/// A disabled call returns before any queue permit or runtime lock: with every permit taken
/// and the runtime locked, it still answers immediately as an unknown tool, while an offered
/// tool reports the busy queue.
#[tokio::test]
async fn disabled_tool_returns_before_queue_permits_and_locks() {
    let low_cpu = LowCpuRuntimeConfig {
        enabled: true,
        queue_limit: 2,
        degraded_mode: false,
        ..LowCpuRuntimeConfig::defaults_for_profile(EmbeddingProfile::Balanced)
    };
    let harness = test_harness_with_config(low_cpu, EmbeddingProfile::Balanced).await;
    let server = harness.server.clone().with_profile(McpProfile::Memory);
    let _queue = server
        .queue_limit
        .clone()
        .acquire_many_owned(u32::try_from(server.queue_limit.available_permits()).unwrap())
        .await
        .unwrap();
    let _lease_queue = server
        .lease_queue_limit
        .clone()
        .acquire_many_owned(u32::try_from(server.lease_queue_limit.available_permits()).unwrap())
        .await
        .unwrap();
    let _runtime = server.runtime.lock().await;

    for name in ["agentpalace_task_create", "agentpalace_task_claim", MADE_UP_TOOL] {
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.handle_request(tool_call(1, name, json!({}))),
        )
        .await
        .expect("a disabled or unknown tool must not wait on a permit or lock");
        assert_eq!(response["error"]["code"], -32601, "{response}");
        assert_eq!(response["error"]["message"], format!("Unknown tool: {name}"));
    }
    let offered = server.handle_request(tool_call(2, "agentpalace_search", json!({}))).await;
    assert_eq!(offered["error"]["message"], "server busy: low_cpu queue limit exceeded");
}

async fn total_drawers(server: &McpServer<DeterministicStubProvider>) -> u64 {
    let status = server.handle_request(tool_call(900, "agentpalace_status", json!({}))).await;
    decode_tool_payload(&status).unwrap()["total_drawers"].as_u64().unwrap()
}

#[tokio::test]
async fn disabled_tools_have_no_side_effects() {
    let harness = test_harness().await;
    let full = harness.server.clone();
    let coordination = harness.server.clone().with_profile(McpProfile::Coordination);
    let memory = harness.server.clone().with_profile(McpProfile::Memory);

    let before = total_drawers(&full).await;
    let changes_before = decode_tool_payload(
        &full.handle_request(tool_call(901, "agentpalace_get_changes_since", json!({"limit":500}))).await,
    )
    .unwrap();
    let refused = coordination
        .handle_request(tool_call(
            1,
            "agentpalace_add_drawer",
            json!({"wing":"wing_profiles","room":"general",
                   "content":"A disabled add must never store this heliotrope note.",
                   "added_by":"profile-test"}),
        ))
        .await;
    assert_eq!(refused["error"]["message"], "Unknown tool: agentpalace_add_drawer");
    assert_eq!(total_drawers(&full).await, before);
    let changes_after = decode_tool_payload(
        &full.handle_request(tool_call(902, "agentpalace_get_changes_since", json!({"limit":500}))).await,
    )
    .unwrap();
    assert!(changes_before["events"].is_array(), "{changes_before}");
    assert_eq!(changes_after["events"], changes_before["events"]);

    let refused = memory
        .handle_request(tool_call(
            2,
            "agentpalace_task_create",
            json!({"title":"disabled","description":"must not exist","created_by":"profile-test",
                   "idempotency_key":"profile-disabled-task"}),
        ))
        .await;
    assert_eq!(refused["error"]["message"], "Unknown tool: agentpalace_task_create");
    let tasks = decode_tool_payload(
        &full.handle_request(tool_call(3, "agentpalace_task_list", json!({"created_by":"profile-test"}))).await,
    )
    .unwrap();
    assert_eq!(tasks["tasks"].as_array().map(Vec::len), Some(0), "{tasks}");
}

#[tokio::test]
async fn offered_tools_still_work_under_each_profile() {
    let harness = test_harness().await;
    let full = harness.server.clone();
    let memory = harness.server.clone().with_profile(McpProfile::Memory);
    let coordination = harness.server.clone().with_profile(McpProfile::Coordination);

    let before = total_drawers(&full).await;
    let added = memory
        .handle_request(tool_call(
            1,
            "agentpalace_add_drawer",
            json!({"wing":"wing_profiles","room":"general",
                   "content":"Memory profile stores this marigold observation.",
                   "added_by":"profile-test"}),
        ))
        .await;
    assert_eq!(decode_tool_payload(&added).unwrap()["success"], true, "{added}");
    assert_eq!(total_drawers(&full).await, before + 1);

    let created = coordination
        .handle_request(tool_call(
            2,
            "agentpalace_task_create",
            json!({"title":"profiled","description":"created under coordination",
                   "created_by":"profile-test","idempotency_key":"profile-task"}),
        ))
        .await;
    let task = decode_tool_payload(&created).unwrap();
    assert!(task["task_id"].as_str().is_some(), "{created}");
    let tasks = decode_tool_payload(
        &full.handle_request(tool_call(3, "agentpalace_task_list", json!({"created_by":"profile-test"}))).await,
    )
    .unwrap();
    assert_eq!(tasks["tasks"].as_array().map(Vec::len), Some(1), "{tasks}");

    for server in [&memory, &coordination] {
        let status = server.handle_request(tool_call(4, "agentpalace_status", json!({}))).await;
        assert!(decode_tool_payload(&status).unwrap().get("total_drawers").is_some(), "{status}");
    }
}
