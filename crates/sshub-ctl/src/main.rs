//! sshub-ctl — pane 안의 에이전트가 sshub 중계기와 말하는 CLI
//! (docs/DESIGN-agent-link.md §6).
//!
//! 종료 코드에 뜻이 있다. Claude Code의 `asyncRewake` 훅은 **2로 끝나면** stderr
//! 내용으로 세션을 깨우므로, 2는 `wait`가 메시지를 받았을 때만 쓴다.

mod client;
mod codex;
mod mcp;
mod ws;

use std::io::{self, Read, Write};
use std::process::ExitCode;
use std::time::Duration;

use client::{unexpected, Client, ConnectError};
use sshub_core::agent_link::protocol::{clip_bytes, Activity, TaskReport, MAX_BODY_BYTES};
use sshub_core::agent_link::{AgentKind, Op, Reply};

const USAGE: &str = "\
사용법:
  sshub-ctl peers                       연결된 상대 목록
  sshub-ctl send <상대> [--reply-to N]  메시지 보내기 (본문은 stdin)
  sshub-ctl request <상대> <제목>       작업 맡기기 (자세한 내용은 stdin)
  sshub-ctl task <번호> working         맡은 작업을 시작했다고 알림
  sshub-ctl task <번호> done|failed     맡은 작업을 끝냄 (결과는 stdin, 맡긴 쪽에 전달)
  sshub-ctl wait --agent <종류>         메시지 하나를 기다림 (훅용, 받으면 종료 코드 2)
  sshub-ctl state <상태>                상태 보고 (훅용)
  sshub-ctl prompt                      사용자 입력 보고 (훅용, stdin은 훅의 JSON)
  sshub-ctl codex [인자…]               Codex를 연계해서 띄움
  sshub-ctl mcp                         Codex용 MCP 서버

종류: claude, pi, opencode, codex
상태: idle, busy, interrupted, offline";

const RECEIVED: u8 = 2;
/// 훅 입력의 한도. 프롬프트에 붙여 넣은 글까지 들어온다.
const MAX_HOOK_BYTES: u64 = 4 * 1024 * 1024;
const PARENT_CHECK: Duration = Duration::from_millis(500);

enum Command {
    Help,
    Peers,
    Send { to: String, reply_to: Option<u64> },
    Wait(AgentKind),
    State(Activity),
    Request { to: String, title: String },
    Task { id: u64, state: TaskReport },
    Prompt,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match &args[..] {
        ["codex", rest @ ..] => codex::launch(rest),
        ["mcp"] => {
            mcp::serve();
            Ok(ExitCode::SUCCESS)
        }
        args => parse(args).ok_or_else(|| USAGE.to_string()).and_then(run),
    };
    match done {
        Ok(code) => code,
        Err(message) => {
            let _ = writeln!(io::stderr(), "{message}");
            ExitCode::FAILURE
        }
    }
}

fn parse(args: &[&str]) -> Option<Command> {
    Some(match args {
        ["help" | "--help" | "-h"] => Command::Help,
        ["peers"] => Command::Peers,
        ["send", to] if !to.starts_with('-') => Command::Send { to: to.to_string(), reply_to: None },
        ["send", to, "--reply-to", id] | ["send", "--reply-to", id, to] => {
            Command::Send { to: to.to_string(), reply_to: Some(id.parse().ok()?) }
        }
        ["wait", "--agent", kind] => Command::Wait(AgentKind::parse(kind)?),
        ["request", to, title] if !to.starts_with('-') => {
            Command::Request { to: to.to_string(), title: title.to_string() }
        }
        ["task", id, state] => {
            Command::Task { id: id.parse().ok()?, state: TaskReport::parse(state)? }
        }
        ["prompt"] => Command::Prompt,
        ["state", "idle"] => Command::State(Activity::Idle),
        ["state", "busy"] => Command::State(Activity::Busy),
        ["state", "interrupted"] => Command::State(Activity::Interrupted),
        ["state", "offline"] => Command::State(Activity::Offline),
        _ => return None,
    })
}

fn run(command: Command) -> Result<ExitCode, String> {
    if matches!(command, Command::Help) {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    // 훅은 연계가 꺼져 있거나 sshub가 끝난 뒤에도 불린다. 그때마다 에이전트
    // 화면에 오류를 띄우면 안 되므로 조용히 끝낸다.
    let hook = matches!(command, Command::Wait(_) | Command::State(_) | Command::Prompt);
    let mut client = match Client::connect() {
        Ok(client) => client,
        Err(ConnectError::Unavailable(_)) if hook => return Ok(ExitCode::SUCCESS),
        Err(error) => return Err(error.into_message()),
    };
    let op = match command {
        Command::Help => unreachable!("위에서 처리했다"),
        Command::Wait(agent) => return wait(client, agent),
        Command::State(state) => return client.call(Op::State { state }).map(|_| ExitCode::SUCCESS),
        Command::Prompt => return prompt(client),
        Command::Peers => Op::Peers,
        Command::Send { to, reply_to } => Op::Send { to, reply_to, body: body()? },
        Command::Request { to, title } => Op::Request { to, title, body: body()? },
        Command::Task { id, state: TaskReport::Working } => {
            Op::Task { id, state: TaskReport::Working, body: String::new() }
        }
        Command::Task { id, state } => Op::Task { id, state, body: body()? },
    };
    println!("{}", describe(client.call(op)?)?);
    Ok(ExitCode::SUCCESS)
}

/// 응답을 에이전트가 읽을 글로 바꾼다.
fn describe(reply: Reply) -> Result<String, String> {
    Ok(match reply {
        Reply::Ok => "기록했습니다.".to_string(),
        Reply::Sent { id, held: true } => format!(
            "#{id} 대기 중: 자동 전달 한도에 닿았습니다. 사용자가 sshub에서 재개해야 전달됩니다."
        ),
        Reply::Sent { id, held: false } => {
            format!("#{id} 보냄. 답은 나중에 새 메시지로 옵니다. 기다리지 말고 할 일을 마치세요.")
        }
        Reply::Peers { me, peers } => {
            let mut lines: Vec<String> = me.map(|me| format!("나: {me}")).into_iter().collect();
            if peers.is_empty() {
                lines.push("연결된 상대가 없습니다. 연결은 사용자가 sshub에서 맺습니다.".to_string());
            }
            lines.extend(peers.iter().map(|p| format!("{}\t{}", p.name, p.status.as_str())));
            lines.join("\n")
        }
        _ => return Err(unexpected()),
    })
}

/// stdin에서 본문을 읽는다.
fn body() -> Result<String, String> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("본문을 읽지 못했습니다: {e}"))?;
    // 한도에서 잘린 자리가 글자 중간일 수 있으므로 크기를 먼저 본다.
    if bytes.len() > MAX_BODY_BYTES {
        return Err(format!(
            "본문이 너무 큽니다(최대 {MAX_BODY_BYTES}바이트). 파일에 저장하고 경로를 보내세요."
        ));
    }
    String::from_utf8(bytes).map_err(|_| "본문이 UTF-8이 아닙니다.".to_string())
}

/// Claude의 `UserPromptSubmit` 훅. 바빠졌다는 보고가 본래 일이고, 친 말은 보여
/// 주기만 하는 것이라 읽지 못해도 넘어간다.
fn prompt(mut client: Client) -> Result<ExitCode, String> {
    client.call(Op::State { state: Activity::Busy })?;
    let mut input = Vec::new();
    let _ = io::stdin().lock().take(MAX_HOOK_BYTES).read_to_end(&mut input);
    let input: serde_json::Value = serde_json::from_slice(&input).unwrap_or_default();
    if let Some(text) = input["prompt"].as_str().and_then(typed_text) {
        client.call(Op::Prompt { text: clip_bytes(&text, MAX_BODY_BYTES).to_string() })?;
    }
    Ok(ExitCode::SUCCESS)
}

/// 훅이 준 글에서 사용자가 친 것만 남긴다. Claude Code가 스스로 넣은 글이면 `None`.
///
/// 훅 입력에는 출처가 없어 글의 첫머리로 가린다. 사용자가 이런 글을 붙여넣으면
/// `<pasted_content …>` 줄이 앞에 오므로 여기 걸리지 않는다.
fn typed_text(prompt: &str) -> Option<String> {
    const INJECTED: [&str; 5] = [
        "<task-notification",
        "<system-reminder",
        "<cross-session-message",
        "<teammate-message",
        "<channel ",
    ];
    if INJECTED.iter().any(|tag| prompt.trim_start().starts_with(tag)) {
        return None;
    }
    let marker = |line: &str| {
        (line.starts_with("<pasted_content id=") || line.starts_with("</pasted_content id="))
            && line.ends_with('>')
    };
    Some(prompt.lines().filter(|line| !marker(line.trim())).collect::<Vec<_>>().join("\n"))
}

fn wait(mut client: Client, agent: AgentKind) -> Result<ExitCode, String> {
    exit_with_parent();
    client.set_timeout(None)?;
    client.request(Op::Wait { agent })?;
    // 넘겨받겠다고 알린 메시지. `Ok`를 받기 전에는 출력하지 않는다 — 그 사이
    // 사용자가 입력했다면 중계기가 메시지를 되가져간다.
    let mut acking: Option<(u64, String)> = None;
    let mut next: Option<(u64, String)> = None;
    loop {
        match client.read()? {
            Some(Reply::Deliver { id, text, .. }) => next = Some((id, text)),
            Some(Reply::Ok) => {
                if let Some((_, text)) = acking {
                    let _ = writeln!(io::stderr(), "{text}");
                    return Ok(ExitCode::from(RECEIVED));
                }
            }
            Some(Reply::Error { message, .. }) => {
                if acking.take().is_none() {
                    return Err(message);
                }
            }
            Some(Reply::Released) | None => return Ok(ExitCode::SUCCESS),
            Some(_) => return Err(unexpected()),
        }
        if acking.is_none() {
            if let Some((id, text)) = next.take() {
                client.request(Op::Ack { id })?;
                acking = Some((id, text));
            }
        }
    }
}

/// 에이전트가 끝나면 함께 끝난다. 혼자 남으면 다음 메시지를 받아 버려서, 보낸
/// 쪽에는 전달됐다고 나오는데 아무도 읽지 못한다.
fn exit_with_parent() {
    let parent = std::os::unix::process::parent_id();
    std::thread::spawn(move || loop {
        std::thread::sleep(PARENT_CHECK);
        if std::os::unix::process::parent_id() != parent {
            std::process::exit(0);
        }
    });
}
