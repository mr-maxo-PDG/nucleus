//! `nuc mcp`: an MCP server over stdio whose one tool, `grep`, is Claude Code's Grep answered
//! by Nucleus. Dual-era (MCP 2026-07-28): a request with per-request `_meta` is served
//! statelessly; an `initialize` handshake picks a legacy revision for the rest of the process.

use crate::grep_tool::{self, Input, Setup};
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};

pub const MODERN: &str = "2026-07-28";
/// Revisions that open with `initialize`, newest first.
pub const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const UNSUPPORTED_VERSION: i64 = -32022;

fn server_info() -> Value {
    json!({"name": "nuc", "version": env!("CARGO_PKG_VERSION")})
}

fn tool() -> Value {
    json!({"name": grep_tool::NAME, "description": grep_tool::DESCRIPTION, "inputSchema": grep_tool::schema()})
}

/// One connection's state: only the legacy handshake leaves any.
#[derive(Default)]
pub struct Server {
    legacy: Option<String>,
}

enum Era {
    Modern,
    Legacy,
}

struct Failure {
    code: i64,
    message: String,
    data: Option<Value>,
}

fn fail(code: i64, message: impl Into<String>) -> Failure {
    Failure { code, message: message.into(), data: None }
}

impl Server {
    /// The reply to one line of input, if it wants one.
    pub fn handle(&mut self, setup: &Setup, line: &str) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(error_reply(Value::Null, fail(PARSE_ERROR, format!("parse error: {e}")))),
        };
        let Some(object) = message.as_object() else {
            return Some(error_reply(Value::Null, fail(INVALID_REQUEST, "a message must be a JSON object")));
        };
        let method = object.get("method").and_then(Value::as_str);
        let id = object.get("id").cloned();
        let (Some(method), Some(id)) = (method, id) else {
            // A notification, or a response to a request this server never sends.
            return None;
        };
        if id.is_null() || !(id.is_string() || id.is_i64() || id.is_u64()) {
            return Some(error_reply(Value::Null, fail(INVALID_REQUEST, "a request id must be a string or an integer")));
        }
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        Some(match self.answer(setup, method, &params) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(f) => error_reply(id, f),
        })
    }

    fn answer(&mut self, setup: &Setup, method: &str, params: &Value) -> Result<Value, Failure> {
        if method == "initialize" {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = LEGACY.iter().find(|v| **v == asked).unwrap_or(&LEGACY[0]).to_string();
            self.legacy = Some(version.clone());
            return Ok(json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": server_info()}));
        }
        let era = self.era(params)?;
        let result = match method {
            "ping" => json!({}),
            "server/discover" => json!({"supportedVersions": [MODERN], "capabilities": {"tools": {}}}),
            "tools/list" => json!({"tools": [tool()]}),
            "tools/call" => call(setup, params)?,
            _ => return Err(fail(METHOD_NOT_FOUND, format!("method not found: {method}"))),
        };
        Ok(match era {
            Era::Legacy => result,
            Era::Modern => {
                let mut result = result;
                let map = result.as_object_mut().expect("results are objects");
                map.insert("resultType".into(), json!("complete"));
                map.insert("_meta".into(), json!({SERVER_INFO_KEY: server_info()}));
                result
            }
        })
    }

    /// A request with `_meta` is modern whatever came before; without, it needs the handshake.
    fn era(&self, params: &Value) -> Result<Era, Failure> {
        let meta = params.get("_meta").and_then(Value::as_object);
        match meta.and_then(|m| m.get(VERSION_KEY)) {
            Some(version) => {
                if version.as_str() != Some(MODERN) {
                    let supported: Vec<&str> = std::iter::once(MODERN).chain(LEGACY).collect();
                    return Err(Failure {
                        code: UNSUPPORTED_VERSION,
                        message: "Unsupported protocol version".into(),
                        data: Some(json!({"supported": supported, "requested": version})),
                    });
                }
                if !meta.is_some_and(|m| m.get(CAPABILITIES_KEY).is_some_and(Value::is_object)) {
                    return Err(fail(INVALID_PARAMS, format!("_meta must carry {CAPABILITIES_KEY}")));
                }
                Ok(Era::Modern)
            }
            None if self.legacy.is_some() => Ok(Era::Legacy),
            None => Err(fail(
                INVALID_PARAMS,
                format!("_meta must carry {VERSION_KEY} ({MODERN}), or the connection must open with initialize (supported: {})", LEGACY.join(", ")),
            )),
        }
    }
}

fn call(setup: &Setup, params: &Value) -> Result<Value, Failure> {
    let name = params.get("name").and_then(Value::as_str).ok_or_else(|| fail(INVALID_PARAMS, "tools/call needs a tool name"))?;
    if name != grep_tool::NAME {
        return Err(fail(INVALID_PARAMS, format!("Unknown tool: {name}")));
    }
    let empty = Value::Object(Map::new());
    let args = params.get("arguments").unwrap_or(&empty);
    let outcome = Input::parse(args).and_then(|input| grep_tool::call(setup, &input));
    let (text, is_error) = match outcome {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    };
    Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
}

fn error_reply(id: Value, f: Failure) -> Value {
    let mut error = json!({"code": f.code, "message": f.message});
    if let Some(data) = f.data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

/// Serves until `input` ends.
pub fn serve(setup: &Setup, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    let mut server = Server::default();
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle(setup, &line) {
            // serde_json escapes every newline inside strings, so a reply is one line.
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}
