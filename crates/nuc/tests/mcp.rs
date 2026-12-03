//! `nuc mcp` over stdio: the MCP handshake and per-request eras, the tool's schema, and its
//! answers and errors outside a view.

mod common;

use common::claude_grep::Mcp;
use common::TestServer;
use serde_json::{json, Value};

fn modern(extra: Value) -> Value {
    let mut params = json!({"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    }});
    params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    params
}

#[test]
fn the_legacy_handshake_then_the_grep_tool() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = TestServer::start();
    server.land(0, &[("a.txt", Some(b"needle\n")), ("dir/b.txt", Some(b"hay\nneedle two\n")), ("c.txt", Some(b"hay\n"))]);
    let mut mcp = Mcp::start(home.path(), work.path(), Some(&server.addr));

    let before = mcp.request("tools/list", json!({}));
    assert_eq!(before["error"]["code"], -32602, "neither _meta nor initialize: {before}");

    let init = mcp.initialize();
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "{init}");
    assert_eq!(init["result"]["serverInfo"]["name"], "nuc");
    assert!(init["result"]["capabilities"]["tools"].is_object(), "{init}");
    // initialized was a notification: the next line out answers the ping.
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));

    let list = mcp.request("tools/list", json!({}));
    assert!(list["result"].get("resultType").is_none(), "a legacy result carries no resultType: {list}");
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "grep");
    let schema = &tools[0]["inputSchema"];
    let types: Vec<(String, String)> = schema["properties"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v["type"].as_str().unwrap().to_string()))
        .collect();
    let want = [
        ("-A", "number"), ("-B", "number"), ("-C", "number"), ("-i", "boolean"), ("-n", "boolean"), ("-o", "boolean"),
        ("context", "number"), ("glob", "string"), ("head_limit", "number"), ("multiline", "boolean"), ("offset", "number"),
        ("output_mode", "string"), ("path", "string"), ("pattern", "string"), ("type", "string"),
    ];
    assert_eq!(types, want.map(|(k, t)| (k.to_string(), t.to_string())));
    assert_eq!(schema["required"], json!(["pattern"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["output_mode"]["enum"], json!(["content", "files_with_matches", "count"]));
    assert_eq!(schema["properties"]["multiline"]["default"], false);

    // Outside a view: the server's latest line, tree paths in path order.
    assert_eq!(mcp.grep(&json!({"pattern": "needle"})), ("Found 2 files\na.txt\ndir/b.txt".to_string(), false));
    assert_eq!(mcp.grep(&json!({"pattern": "needle", "output_mode": "content", "-n": false})), ("a.txt:needle\ndir/b.txt:needle two".to_string(), false));
    assert_eq!(
        mcp.grep(&json!({"pattern": "needle", "output_mode": "count"})),
        ("a.txt:1\ndir/b.txt:1\n\nFound 2 total occurrences across 2 files.".to_string(), false)
    );
    let (text, err) = mcp.grep(&json!({"pattern": "(unclosed"}));
    assert!(err && text.starts_with("Search failed — ripgrep rejected the pattern, glob, or file type without searching:\nrg: regex parse error:"), "{text}");
    let (text, err) = mcp.grep(&json!({"pattern": "x", "head_limit": "3"}));
    assert!(err && text.contains("head_limit"), "{text}");
    let (text, err) = mcp.grep(&json!({"pattern": "x", "include": "*.rs"}));
    assert!(err && text.contains("include"), "{text}");

    let unknown = mcp.request("tools/call", json!({"name": "Grep", "arguments": {"pattern": "x"}}));
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    assert_eq!(mcp.request("resources/list", json!({}))["error"]["code"], -32601);
    mcp.send_raw("{not json");
    let bad = mcp.read();
    assert_eq!((bad["id"].clone(), bad["error"]["code"].clone()), (Value::Null, json!(-32700)), "{bad}");
    mcp.finish();
}

#[test]
fn a_request_carrying_its_version_is_served_without_a_handshake() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = TestServer::start();
    server.land(0, &[("a.txt", Some(b"needle\n"))]);
    let mut mcp = Mcp::start(home.path(), work.path(), Some(&server.addr));

    let discover = mcp.request("server/discover", modern(json!({})));
    assert_eq!(discover["result"]["supportedVersions"], json!(["2026-07-28"]), "{discover}");
    assert_eq!(discover["result"]["resultType"], "complete");
    assert_eq!(discover["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "nuc");

    let list = mcp.request("tools/list", modern(json!({})));
    assert_eq!((list["result"]["resultType"].as_str(), list["result"]["tools"][0]["name"].as_str()), (Some("complete"), Some("grep")), "{list}");
    let call = mcp.request("tools/call", modern(json!({"name": "grep", "arguments": {"pattern": "needle"}})));
    assert_eq!(call["result"]["content"][0]["text"], "Found 1 file\na.txt", "{call}");
    assert_eq!(call["result"]["isError"], false);

    let mut old = modern(json!({}));
    old["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
    let refused = mcp.request("tools/list", old);
    assert_eq!(refused["error"]["code"], -32022, "{refused}");
    assert_eq!(refused["error"]["data"]["requested"], "2099-01-01");
    assert!(refused["error"]["data"]["supported"].as_array().unwrap().contains(&json!("2026-07-28")));

    let mut bare = modern(json!({}));
    bare["_meta"].as_object_mut().unwrap().remove("io.modelcontextprotocol/clientCapabilities");
    assert_eq!(mcp.request("tools/list", bare)["error"]["code"], -32602);
    mcp.finish();
}

#[test]
fn outside_a_view_with_no_server_it_points_at_the_built_in_grep() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut mcp = Mcp::start(home.path(), work.path(), None);
    mcp.initialize();
    let (text, err) = mcp.grep(&json!({"pattern": "x"}));
    assert!(err && text.contains("Use the built-in Grep"), "{text}");
    mcp.finish();

    // A server that does not answer is a tool error, not a dead connection.
    let mut mcp = Mcp::start(home.path(), work.path(), Some("127.0.0.1:1"));
    mcp.initialize();
    let (text, err) = mcp.grep(&json!({"pattern": "x"}));
    assert!(err && !text.is_empty(), "{text}");
    assert_eq!(mcp.request("ping", json!({}))["result"], json!({}));
    mcp.finish();
}
