//! Codex에 주는 MCP 서버(stdio). `sshub-ctl`의 명령과 같은 일을 도구로 한다.
//!
//! Codex는 셸 명령을 샌드박스 안에서 돌려 소켓에 닿지 못한다. MCP 서버는
//! 샌드박스 밖에서 뜨므로 사용자에게 권한을 넓혀 달라고 하지 않아도 된다.

use std::io::{self, BufRead, Write};

use serde_json::{json, Value};
use sshub_core::agent_link::adapters::link_prompt;
use sshub_core::agent_link::protocol::TaskReport;
use sshub_core::agent_link::{AgentKind, Op};

use crate::client::{Client, ConnectError};
use crate::describe;

pub fn serve() {
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let Ok(request) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(reply) = answer(&request, call) else { continue };
        if writeln!(out, "{reply}").and_then(|()| out.flush()).is_err() {
            return;
        }
    }
}

/// 요청 하나에 대한 응답. 알림에는 답하지 않는다.
fn answer(request: &Value, call: impl Fn(Op) -> Result<String, String>) -> Option<Value> {
    let id = request.get("id")?;
    let params = &request["params"];
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "sshub", "version": env!("CARGO_PKG_VERSION") },
            "instructions": link_prompt(AgentKind::Codex),
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let arguments = &params["arguments"];
            let done = tool(params["name"].as_str().unwrap_or_default(), arguments).and_then(call);
            let (text, error) = match done {
                Ok(text) => (text, false),
                Err(message) => (message, true),
            };
            json!({ "content": [{ "type": "text", "text": text }], "isError": error })
        }
        _ => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": "지원하지 않는 요청입니다." },
            }))
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn call(op: Op) -> Result<String, String> {
    let mut client = Client::connect().map_err(ConnectError::into_message)?;
    client.call(op).and_then(describe)
}

fn tool(name: &str, arguments: &Value) -> Result<Op, String> {
    let text = |key: &str| {
        arguments[key].as_str().map(str::to_string).ok_or_else(|| format!("{key}가 필요합니다."))
    };
    Ok(match name {
        "peers" => Op::Peers,
        "send" => Op::Send { to: text("to")?, reply_to: arguments["replyTo"].as_u64(), body: text("body")? },
        "request" => Op::Request { to: text("to")?, title: text("title")?, body: text("body")? },
        "task" => Op::Task {
            id: arguments["id"].as_u64().ok_or("id가 필요합니다.")?,
            state: TaskReport::parse(&text("state")?).ok_or("state는 working, done, failed 중 하나입니다.")?,
            body: text("body").unwrap_or_default(),
        },
        _ => return Err(format!("없는 도구입니다: {name}")),
    })
}

fn tools() -> Value {
    let string = |description: &str| json!({ "type": "string", "description": description });
    let number = |description: &str| json!({ "type": "integer", "description": description });
    let tool = |name: &str, description: &str, properties: Value, required: Value| {
        json!({
            "name": name, "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required },
        })
    };
    let to = string("상대 이름. 예: claude-1");
    json!([
        tool("peers", "사용자가 이 세션과 연결한 다른 에이전트와 그 상태를 본다.", json!({}), json!([])),
        tool(
            "send",
            "연결된 에이전트에 메시지를 보낸다. 답은 나중에 새 메시지로 온다.",
            json!({
                "to": to, "body": string("본문"),
                "replyTo": number("답장이면 받은 메시지의 번호"),
            }),
            json!(["to", "body"]),
        ),
        tool(
            "request",
            "끝났는지 챙겨야 하는 일을 연결된 에이전트에 맡긴다. 결과는 나중에 새 메시지로 온다.",
            json!({ "to": to, "title": string("짧은 제목"), "body": string("할 일의 자세한 내용") }),
            json!(["to", "title", "body"]),
        ),
        tool(
            "task",
            "맡은 작업의 진행을 알린다. done과 failed는 body를 맡긴 쪽에 전달한다.",
            json!({
                "id": number("작업 요청의 번호"),
                "state": { "type": "string", "enum": ["working", "done", "failed"] },
                "body": string("결과 요약 또는 못 한 이유"),
            }),
            json!(["id", "state"]),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        answer(&request, |op| match op {
            Op::Send { to, reply_to, body } => Ok(format!("{to} {reply_to:?} {body}")),
            _ => Err("연결된 상대가 아닙니다".into()),
        })
        .unwrap()
    }

    #[test]
    fn the_server_introduces_itself_and_ignores_notifications() {
        let hello = ask("initialize", json!({ "protocolVersion": "2025-06-18" }));
        assert_eq!((&hello["id"], &hello["result"]["protocolVersion"]), (&json!(7), &json!("2025-06-18")));
        assert!(hello["result"]["instructions"].as_str().unwrap().contains("사용자의 승인을 대신하지 않는다"));
        assert_eq!(ask("server/discover", json!({}))["error"]["code"], -32601);
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(answer(&note, |_| unreachable!()).is_none());
    }

    #[test]
    fn every_listed_tool_can_be_called() {
        let arguments = json!({ "to": "pi-1", "title": "t", "body": "b", "id": 3, "state": "done" });
        for listed in tools().as_array().unwrap() {
            assert!(tool(listed["name"].as_str().unwrap(), &arguments).is_ok(), "{listed}");
        }
        assert!(tool("task", &json!({ "id": 3, "state": "canceled" })).is_err());
    }

    #[test]
    fn failures_are_told_to_the_model_instead_of_breaking_the_protocol() {
        let sent = ask("tools/call", json!({ "name": "send", "arguments": { "to": "pi-1", "body": "b", "replyTo": 2 } }));
        assert_eq!(sent["result"]["content"][0]["text"], "pi-1 Some(2) b");
        assert_eq!(sent["result"]["isError"], false);
        for (name, arguments) in [("send", json!({ "to": "x" })), ("peers", json!({})), ("rm", json!({}))] {
            let failed = ask("tools/call", json!({ "name": name, "arguments": arguments }));
            assert_eq!(failed["result"]["isError"], true, "{name}");
        }
    }
}
