//! Contract: the MCP stdio client speaks a real handshake against the
//! bundled `mcp_stub` server (spec: worker-context-memory-mcp,
//! lifecycle/mcp-tool-access). Fully offline — the stub is a plain process,
//! no network involved.

use agentflow::mcp::{parse_config, Registry, ServerEntry};
use serde_json::json;
use std::sync::Mutex;

/// Collect warnings without sharing state across parallel tests.
fn warnings() -> std::sync::Mutex<Vec<String>> {
    Mutex::new(Vec::new())
}

fn stub_entry(name: &str) -> ServerEntry {
    ServerEntry {
        name: name.to_string(),
        command: env!("CARGO_BIN_EXE_mcp_stub").to_string(),
        args: Vec::new(),
        env: Vec::new(),
        cwd: None,
        timeout_s: 10,
    }
}

// spec: lifecycle/mcp-tool-access-for-builtin-workers#tool-call-round-trip
#[test]
fn client_handshake_lists_and_calls_tools() {
    let mut cfg = agentflow::mcp::Config::default();
    cfg.servers.push(stub_entry("stub"));
    let mut reg = Registry::start(&cfg, &|_| {});

    assert!(!reg.is_empty(), "stub is up and advertised tools");
    let names: Vec<String> = reg
        .schemas()
        .iter()
        .map(|s| {
            s["function"]["name"]
                .as_str()
                .expect("schema has a name")
                .to_string()
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "mcp__stub__echo".to_string(),
            "mcp__stub__fail".to_string(),
            "mcp__stub__slow".to_string()
        ],
        "tools carry the mcp__server__tool names: {names:?}"
    );
    // Description and input schema pass through.
    let echo_schema = &reg.schemas()[0]["function"];
    assert!(
        echo_schema["description"]
            .as_str()
            .unwrap()
            .contains("Echo the given message"),
        "description passthrough: {echo_schema}"
    );
    assert!(
        echo_schema["parameters"]["properties"]["message"].is_object(),
        "input schema passthrough: {echo_schema}"
    );

    // Round-trip.
    let out = reg
        .call("mcp__stub__echo", &json!({"message": "hi"}), &|_| {})
        .expect("echo round-trips");
    assert_eq!(out, "ECHO:hi");

    // MCP-level error surfaces as an error result.
    let err = reg
        .call("mcp__stub__fail", &json!({}), &|_| {})
        .unwrap_err();
    assert!(err.contains("stub boom"), "isError text surfaced: {err}");

    // Unknown tool on a live server errors, attempt continues.
    assert!(
        reg.call("mcp__stub__nope", &json!({}), &|_| {}).is_err(),
        "unknown tool errors"
    );
}

#[test]
fn client_times_out_on_a_slow_server() {
    let mut entry = stub_entry("slow");
    entry.timeout_s = 1;
    let mut cfg = agentflow::mcp::Config::default();
    cfg.servers.push(entry);
    let mut reg = Registry::start(&cfg, &|_| {});
    let err = reg
        .call("mcp__slow__slow", &json!({}), &|_| {})
        .expect_err("2s sleep must exceed the 1s timeout");
    assert!(err.contains("timed out"), "{err}");
    let post = reg.call("mcp__slow__echo", &json!({"message": "x"}), &|_| {});
    assert!(
        post == Ok("ECHO:x".to_string()) || post.is_err(),
        "no panic after a timeout: {post:?}"
    );
}

#[test]
fn registry_schemas_and_call_route_by_server_name() {
    let mut cfg = agentflow::mcp::Config::default();
    cfg.servers.push(stub_entry("alpha"));
    cfg.servers.push(stub_entry("beta"));
    let mut reg = Registry::start(&cfg, &|_| {});
    let names: Vec<&str> = reg
        .schemas()
        .iter()
        .map(|s| s["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 6, "both servers' tools: {names:?}");
    assert!(names.contains(&"mcp__alpha__echo"));
    assert!(names.contains(&"mcp__beta__echo"));
    // Routing hits the right child.
    assert_eq!(
        reg.call("mcp__beta__echo", &json!({"message": "b"}), &|_| {})
            .unwrap(),
        "ECHO:b"
    );
}

#[test]
fn parse_config_rejects_garbage_and_reports() {
    let w = warnings();
    let lk = |_: &str| None;
    assert!(parse_config("}{", &lk, &|e| w.lock().unwrap().push(e.into())).is_err());
    let empty = parse_config("{}", &lk, &|_| {}).unwrap();
    assert!(empty.servers.is_empty(), "empty file = no servers");
    assert!(empty.servers.is_empty());
}
