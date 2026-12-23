//! Codex app-server와 중계기를 잇는 상태 기계. I/O를 하지 않는다.
//!
//! app-server는 이 pane 전용이라 여기 보이는 대화는 모두 이 pane의 것이다. 그래도
//! 하위 에이전트나 제목을 짓는 대화가 섞이므로 사용자가 보고 있는 것을 가려낸다.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Value};
use sshub_core::agent_link::protocol::{clip_bytes, Activity, MAX_BODY_BYTES};
use sshub_core::agent_link::{Op, Reply};

/// 이어서 연 대화에서 불러올 지난 턴 수.
const HISTORY_TURNS: u64 = 20;
const MAX_RECHECKS: u32 = 10;

pub enum Out {
    Codex(Value),
    Hub(Op),
}

/// 보낸 요청이 무엇이었는지. 응답에는 번호만 온다.
enum Pending {
    /// 사용자가 보고 있는 대화일 수 있는지 확인한다.
    Look,
    /// 지난 프롬프트를 불러온다.
    History,
    /// 방금 시작했거나 끝난 턴을 본다.
    LastTurn,
    /// 메시지를 넣는다.
    Deliver,
}

#[derive(Default)]
pub struct Bridge {
    last_request: u64,
    pending: HashMap<u64, (Pending, String)>,
    /// 중계기는 요청한 순서대로 답한다. 메시지를 넘겨받겠다는 확인이면 그 본문.
    asked: VecDeque<Option<String>>,
    /// 사용자가 보고 있는 대화.
    target: Option<String>,
    idle: bool,
    /// 시작 알림이 턴 기록보다 먼저 왔다. 조금 뒤에 다시 물어야 한다.
    recheck: bool,
    /// 이 턴에서 다시 물은 횟수. 사용자 메시지가 없는 턴에서 끝없이 묻지 않게 한다.
    rechecks: u32,
    /// 이미 알린 사용자 메시지.
    seen: HashSet<String>,
}

impl Bridge {
    /// 중계기에 접속할 때 보낼 것들.
    pub fn start(&mut self, listen: Op) -> Vec<Out> {
        let mut out = Vec::new();
        self.hub(listen, None, &mut out);
        self.state(Activity::Starting, &mut out);
        out
    }

    /// 잠시 뒤 [`Self::on_tick`]을 불러 달라.
    pub fn wants_tick(&self) -> bool {
        self.recheck
    }

    pub fn on_tick(&mut self) -> Vec<Out> {
        let mut out = Vec::new();
        self.recheck = false;
        self.rechecks += 1;
        if !self.idle {
            self.turns(1, Pending::LastTurn, &mut out);
        }
        out
    }

    pub fn on_hub(&mut self, reply: Reply) -> Vec<Out> {
        let mut out = Vec::new();
        match reply {
            Reply::Deliver { id, text, .. } => {
                if self.target.is_some() {
                    self.hub(Op::Ack { id }, Some(text), &mut out);
                }
            }
            Reply::Released => {}
            // 확인을 거절당한 메시지는 대기열로 돌아가 있다. 넣지 않는다.
            reply => {
                let acked = self.asked.pop_front().flatten();
                if let (Some(text), Some(target), true) =
                    (acked, self.target.clone(), !matches!(reply, Reply::Error { .. }))
                {
                    let input = json!([{ "type": "text", "text": text }]);
                    let params = json!({ "threadId": target, "input": input });
                    self.ask("turn/start", params, Pending::Deliver, &target, &mut out);
                }
            }
        }
        out
    }

    pub fn on_codex(&mut self, message: &Value) -> Vec<Out> {
        let mut out = Vec::new();
        let params = &message["params"];
        match message["method"].as_str() {
            // 번호가 있는 요청은 승인 질문 같은 것이다. TUI에도 같은 것이 가서
            // 사용자가 답한다. 여기서 답하면 사용자 대신 승인하는 셈이다.
            Some(_) if message.get("id").is_some() => {}
            Some("thread/started") => self.adopt(&params["thread"], &mut out),
            Some("thread/closed") => {
                if self.target.as_deref() == params["threadId"].as_str() {
                    self.lost(&mut out);
                }
            }
            Some("thread/status/changed") => {
                let Some(id) = params["threadId"].as_str() else { return out };
                let status = params["status"]["type"].as_str().unwrap_or_default();
                if self.target.as_deref() == Some(id) {
                    self.on_status(status, &mut out);
                } else if status == "active" {
                    self.look(id, &mut out);
                }
            }
            // `/resume`으로 다른 대화를 열면 대화 자체의 알림은 없고 이것만 온다.
            // 놓치면 화면에 없는 대화로 메시지가 들어간다.
            Some("thread/goal/cleared" | "thread/goal/updated") => {
                if let Some(id) = params["threadId"].as_str() {
                    if self.target.as_deref() != Some(id) {
                        self.look(id, &mut out);
                    }
                }
            }
            Some(_) => {}
            None => self.on_response(message, &mut out),
        }
        out
    }

    fn on_response(&mut self, message: &Value, out: &mut Vec<Out>) {
        let Some((pending, thread)) =
            message["id"].as_u64().and_then(|id| self.pending.remove(&id))
        else {
            return;
        };
        let result = message.get("result");
        if let (Pending::Look, Some(result)) = (&pending, result) {
            return self.adopt(&result["thread"], out);
        }
        // 응답을 기다리는 사이 다른 대화로 옮겼다.
        if self.target.as_ref() != Some(&thread) {
            return;
        }
        match pending {
            Pending::Look => {}
            Pending::Deliver => {
                if result.is_none() {
                    self.lost(out);
                }
            }
            Pending::History => self.report_prompts(result, out),
            Pending::LastTurn => {
                self.report_prompts(result, out);
                if !self.idle {
                    // 턴이 먼저 생기고 사용자가 친 말이 그 뒤에 붙는다.
                    let turn = result.map(|r| &r["data"][0]);
                    let recorded = turn.is_some_and(|turn| {
                        turn["status"] == "inProgress"
                            && turn["items"]
                                .as_array()
                                .is_some_and(|items| items.iter().any(|i| i["type"] == "userMessage"))
                    });
                    self.recheck = !recorded && self.rechecks < MAX_RECHECKS;
                    return;
                }
                match result.and_then(|r| r["data"][0]["status"].as_str()) {
                    // 시작할 때 물은 것의 답이 늦게 왔다. 끝난 뒤에 물은 답이 또 온다.
                    Some("inProgress") => {}
                    Some("interrupted") => self.state(Activity::Interrupted, out),
                    _ => self.state(Activity::Idle, out),
                }
            }
        }
    }

    /// 사용자가 보는 대화로 삼는다. 임시 대화와 하위 에이전트는 아니다.
    fn adopt(&mut self, thread: &Value, out: &mut Vec<Out>) {
        let Some(id) = thread["id"].as_str() else { return };
        if thread["ephemeral"] == true
            || !thread["parentThreadId"].is_null()
            || thread["threadSource"].as_str().is_some_and(|source| source != "user")
            || self.target.as_deref() == Some(id)
        {
            return;
        }
        self.target = Some(id.to_string());
        match thread["status"]["type"].as_str() {
            Some("active") => self.on_status("active", out),
            _ => {
                self.idle = true;
                self.state(Activity::Idle, out);
                self.turns(HISTORY_TURNS, Pending::History, out);
            }
        }
    }

    fn on_status(&mut self, status: &str, out: &mut Vec<Out>) {
        self.idle = status != "active";
        self.recheck = false;
        self.rechecks = 0;
        match status {
            "active" => {
                self.state(Activity::Busy, out);
                self.turns(1, Pending::LastTurn, out);
            }
            // 스스로 끝났는지 사용자가 멈췄는지는 턴을 봐야 안다.
            "idle" | "systemError" => self.turns(1, Pending::LastTurn, out),
            _ => self.lost(out),
        }
    }

    fn lost(&mut self, out: &mut Vec<Out>) {
        self.target = None;
        self.state(Activity::Starting, out);
    }

    /// 새 턴이 앞에 오는 목록에서, 아직 알리지 않은 사용자 메시지를 오래된 것부터
    /// 알린다.
    fn report_prompts(&mut self, result: Option<&Value>, out: &mut Vec<Out>) {
        let turns = result.and_then(|r| r["data"].as_array()).map(Vec::as_slice).unwrap_or_default();
        for item in turns.iter().rev().flat_map(|turn| turn["items"].as_array().into_iter().flatten()) {
            let (Some("userMessage"), Some(id)) = (item["type"].as_str(), item["id"].as_str()) else {
                continue;
            };
            if !self.seen.insert(id.to_string()) {
                continue;
            }
            let parts = item["content"].as_array().into_iter().flatten();
            let text: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
            let text = clip_bytes(&text.join("\n"), MAX_BODY_BYTES).to_string();
            self.hub(Op::Prompt { text }, None, out);
        }
    }

    fn look(&mut self, thread: &str, out: &mut Vec<Out>) {
        let params = json!({ "threadId": thread, "includeTurns": false });
        self.ask("thread/read", params, Pending::Look, thread, out);
    }

    fn turns(&mut self, limit: u64, pending: Pending, out: &mut Vec<Out>) {
        let Some(thread) = self.target.clone() else { return };
        let params = json!({ "threadId": thread, "limit": limit });
        self.ask("thread/turns/list", params, pending, &thread, out);
    }

    fn ask(&mut self, method: &str, params: Value, pending: Pending, thread: &str, out: &mut Vec<Out>) {
        self.last_request += 1;
        self.pending.insert(self.last_request, (pending, thread.to_string()));
        out.push(Out::Codex(json!({ "id": self.last_request, "method": method, "params": params })));
    }

    fn state(&mut self, state: Activity, out: &mut Vec<Out>) {
        self.hub(Op::State { state }, None, out);
    }

    fn hub(&mut self, op: Op, acking: Option<String>, out: &mut Vec<Out>) {
        self.asked.push_back(acking);
        out.push(Out::Hub(op));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sshub_core::agent_link::AgentKind;

    /// 나간 것을 짧은 글로 줄인다. 중계기에는 바로 `Ok`로 답한다.
    fn run(bridge: &mut Bridge, out: Vec<Out>) -> Vec<String> {
        let mut seen = Vec::new();
        for out in out {
            match out {
                Out::Codex(v) => seen.push(format!(
                    "codex {} {}",
                    v["method"].as_str().unwrap(),
                    v["params"]["threadId"].as_str().unwrap()
                )),
                Out::Hub(op) => {
                    let v = serde_json::to_value(&op).unwrap();
                    let rest = [&v["state"], &v["text"], &v["id"]].map(|x| match x {
                        Value::Null => String::new(),
                        Value::String(s) => s.clone(),
                        x => x.to_string(),
                    });
                    seen.push(format!("hub {} {}", v["op"].as_str().unwrap(), rest.concat()));
                    let next = bridge.on_hub(Reply::Ok);
                    seen.extend(run(bridge, next));
                }
            }
        }
        seen
    }

    fn notify(bridge: &mut Bridge, method: &str, params: Value) -> Vec<String> {
        let out = bridge.on_codex(&json!({ "method": method, "params": params }));
        run(bridge, out)
    }

    fn status(bridge: &mut Bridge, thread: &str, status: &str) -> Vec<String> {
        notify(bridge, "thread/status/changed", json!({ "threadId": thread, "status": { "type": status } }))
    }

    /// 마지막 요청에 답한다.
    fn respond(bridge: &mut Bridge, result: Value) -> Vec<String> {
        let out = bridge.on_codex(&json!({ "id": bridge.last_request, "result": result }));
        run(bridge, out)
    }

    fn turn(status: &str, id: &str, text: &str) -> Value {
        json!({ "status": status, "items": [
            { "type": "userMessage", "id": id, "content": [{ "type": "text", "text": text }] },
            { "type": "agentMessage", "id": "m", "text": "답" },
        ]})
    }

    fn thread(id: &str) -> Value {
        json!({ "id": id, "ephemeral": false, "parentThreadId": null, "threadSource": "user",
                "status": { "type": "idle" } })
    }

    fn ready() -> Bridge {
        let mut bridge = Bridge::default();
        let out = bridge.start(Op::Listen { agent: AgentKind::Codex });
        assert_eq!(run(&mut bridge, out), ["hub listen ", "hub state starting"]);
        assert_eq!(
            notify(&mut bridge, "thread/started", json!({ "thread": thread("t") })),
            ["hub state idle", "codex thread/turns/list t"]
        );
        bridge
    }

    fn deliver() -> Reply {
        Reply::Deliver { id: 5, from: "pi-1".into(), reply_to: None, body: "b".into(), text: "본문".into() }
    }

    #[test]
    fn a_message_is_started_as_a_turn_only_after_the_relay_confirms() {
        let mut bridge = ready();
        let out = bridge.on_hub(deliver());
        assert!(matches!(&out[..], [Out::Hub(Op::Ack { id: 5 })]), "확인 전에는 넣지 않는다");
        let refused = Reply::Error { code: "nothing_to_ack".into(), message: String::new() };
        assert!(bridge.on_hub(refused).is_empty(), "되돌아간 메시지는 버린다");

        let out = bridge.on_hub(deliver());
        assert_eq!(out.len(), 1);
        let out = bridge.on_hub(Reply::Ok);
        let [Out::Codex(request)] = &out[..] else { panic!("턴을 시작해야 한다") };
        assert_eq!(request["method"], "turn/start");
        assert_eq!(request["params"]["input"][0]["text"], "본문");
    }

    #[test]
    fn stopping_is_told_apart_from_finishing() {
        let mut bridge = ready();
        assert_eq!(status(&mut bridge, "t", "active"), ["hub state busy", "codex thread/turns/list t"]);
        assert_eq!(respond(&mut bridge, json!({ "data": [turn("inProgress", "u1", "안녕")] })), ["hub prompt 안녕"]);
        assert_eq!(status(&mut bridge, "t", "idle"), ["codex thread/turns/list t"]);
        assert_eq!(
            respond(&mut bridge, json!({ "data": [turn("interrupted", "u1", "안녕")] })),
            ["hub state interrupted"],
            "같은 말을 두 번 알리지 않는다"
        );
        status(&mut bridge, "t", "active");
        status(&mut bridge, "t", "idle");
        assert_eq!(
            respond(&mut bridge, json!({ "data": [turn("completed", "u2", "계속")] })),
            ["hub prompt 계속", "hub state idle"]
        );
    }

    #[test]
    fn the_prompt_is_asked_for_again_when_the_turn_is_not_recorded_yet() {
        let mut bridge = ready();
        status(&mut bridge, "t", "active");
        assert!(respond(&mut bridge, json!({ "data": [{ "status": "inProgress", "items": [] }] })).is_empty());
        assert!(bridge.wants_tick());
        let out = bridge.on_tick();
        assert_eq!(run(&mut bridge, out), ["codex thread/turns/list t"]);
        assert_eq!(respond(&mut bridge, json!({ "data": [turn("inProgress", "u", "안녕")] })), ["hub prompt 안녕"]);
        assert!(!bridge.wants_tick());
    }

    #[test]
    fn a_late_answer_does_not_make_a_working_agent_look_idle() {
        let mut bridge = ready();
        status(&mut bridge, "t", "idle");
        status(&mut bridge, "t", "active");
        let late = bridge.last_request - 1;
        let out = bridge.on_codex(&json!({ "id": late, "result": { "data": [turn("completed", "u", "x")] } }));
        assert_eq!(run(&mut bridge, out), ["hub prompt x"]);
    }

    #[test]
    fn it_follows_the_conversation_the_user_is_looking_at() {
        let mut bridge = ready();
        for (key, value) in
            [("ephemeral", json!(true)), ("parentThreadId", json!("t")), ("threadSource", json!("subagent"))]
        {
            let mut other = thread("x");
            other[key] = value;
            assert!(notify(&mut bridge, "thread/started", json!({ "thread": other })).is_empty(), "{key}");
        }
        // /resume
        assert_eq!(
            notify(&mut bridge, "thread/goal/cleared", json!({ "threadId": "old" })),
            ["codex thread/read old"]
        );
        assert_eq!(
            respond(&mut bridge, json!({ "thread": thread("old") })),
            ["hub state idle", "codex thread/turns/list old"]
        );
        let history = json!({ "data": [turn("completed", "b", "나중"), turn("completed", "a", "먼저")] });
        assert_eq!(respond(&mut bridge, history), ["hub prompt 먼저", "hub prompt 나중"]);
        // 이전 대화의 일은 더 이상 이 pane의 상태가 아니다.
        assert!(notify(&mut bridge, "thread/closed", json!({ "threadId": "t" })).is_empty());
        assert_eq!(notify(&mut bridge, "thread/closed", json!({ "threadId": "old" })), ["hub state starting"]);
        assert!(bridge.on_hub(deliver()).is_empty(), "넣을 대화가 없으면 받지 않는다");
    }

    #[test]
    fn approval_questions_are_left_to_the_user() {
        let mut bridge = ready();
        let question = json!({ "id": 0, "method": "item/commandExecution/requestApproval", "params": {} });
        assert!(bridge.on_codex(&question).is_empty());
    }
}
