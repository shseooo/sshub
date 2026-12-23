//! sshub-ctl — pane 안의 에이전트가 sshub 중계기와 말하는 CLI
//! (docs/DESIGN-agent-link.md §6).
//!
//! 종료 코드에 뜻이 있다. Claude Code의 `asyncRewake` 훅은 **2로 끝나면** stderr
//! 내용으로 세션을 깨우므로, 2는 `wait`가 메시지를 받았을 때만 쓴다.

use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::time::Duration;

use sshub_core::agent_link::protocol::{Activity, MAX_BODY_BYTES, PROTOCOL_VERSION};
use sshub_core::agent_link::{
    AgentKind, Op, Reply, Request, ServerMessage, ENV_SOCK, ENV_TOKEN,
};

const USAGE: &str = "\
사용법:
  sshub-ctl peers                       연결된 상대 목록
  sshub-ctl send <상대> [--reply-to N]  메시지 보내기 (본문은 stdin)
  sshub-ctl wait --agent <종류>         메시지 하나를 기다림 (훅용, 받으면 종료 코드 2)
  sshub-ctl state <상태>                상태 보고 (훅용)

종류: claude, pi, opencode
상태: idle, busy, interrupted, offline";

const RECEIVED: u8 = 2;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const PARENT_CHECK: Duration = Duration::from_millis(500);

enum Command {
    Help,
    Peers,
    Send { to: String, reply_to: Option<u64> },
    Wait(AgentKind),
    State(Activity),
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match parse(&args).ok_or_else(|| USAGE.to_string()).and_then(run) {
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
    let hook = matches!(command, Command::Wait(_) | Command::State(_));
    let client = match Client::connect() {
        Ok(client) => client,
        Err(ConnectError::Unavailable(_)) if hook => return Ok(ExitCode::SUCCESS),
        Err(ConnectError::Unavailable(m) | ConnectError::Failed(m)) => return Err(m),
    };
    match command {
        Command::Help => unreachable!("위에서 처리했다"),
        Command::Peers => peers(client),
        Command::Send { to, reply_to } => send(client, to, reply_to),
        Command::Wait(agent) => wait(client, agent),
        Command::State(state) => client.call(Op::State { state }).map(|_| ExitCode::SUCCESS),
    }
}

fn peers(client: Client) -> Result<ExitCode, String> {
    let Reply::Peers { me, peers } = client.call(Op::Peers)? else { return Err(unexpected()) };
    if let Some(me) = me {
        println!("나: {me}");
    }
    if peers.is_empty() {
        println!("연결된 상대가 없습니다. 연결은 사용자가 sshub에서 맺습니다.");
    }
    for peer in peers {
        println!("{}\t{}", peer.name, peer.status.as_str());
    }
    Ok(ExitCode::SUCCESS)
}

fn send(client: Client, to: String, reply_to: Option<u64>) -> Result<ExitCode, String> {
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
    let body = String::from_utf8(bytes).map_err(|_| "본문이 UTF-8이 아닙니다.".to_string())?;

    let Reply::Sent { id, held, confirm } = client.call(Op::Send { to: to.clone(), reply_to, body })? else {
        return Err(unexpected());
    };
    if confirm {
        println!("#{id} 확인 대기 중: 사용자가 sshub에서 승인해야 전달됩니다. 기다리지 말고 할 일을 마치세요.");
    } else if held {
        println!("#{id} 대기 중: 자동 전달 한도에 닿았습니다. 사용자가 sshub에서 재개해야 전달됩니다.");
    } else {
        println!("#{id} 보냄. 답은 나중에 새 메시지로 옵니다. 기다리지 말고 할 일을 마치세요.");
    }
    Ok(ExitCode::SUCCESS)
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

fn unexpected() -> String {
    "sshub의 응답을 이해하지 못했습니다. sshub와 sshub-ctl의 버전이 다를 수 있습니다.".to_string()
}

enum ConnectError {
    /// 중계기가 없다 (연계가 꺼졌거나, sshub 밖이거나, 앱이 끝났다).
    Unavailable(String),
    Failed(String),
}

struct Client {
    reader: BufReader<UnixStream>,
    token: String,
}

impl Client {
    fn connect() -> Result<Client, ConnectError> {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        let (Some(path), Some(token)) = (var(ENV_SOCK), var(ENV_TOKEN)) else {
            return Err(ConnectError::Unavailable(
                "에이전트 연계를 쓸 수 없습니다. 연계를 켠 sshub의 로컬 pane에서 실행하세요.".into(),
            ));
        };
        let stream = UnixStream::connect(&path).map_err(|error| match error.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
                ConnectError::Unavailable("sshub에 연결할 수 없습니다. 앱이 종료된 것 같습니다.".into())
            }
            ErrorKind::PermissionDenied => ConnectError::Failed(format!(
                "소켓 접근이 거부되었습니다. 에이전트의 샌드박스가 막았을 수 있습니다.\n\
                 Claude Code라면 사용자가 sandbox.network.allowUnixSockets에 다음 경로를 넣어야 합니다:\n{path}"
            )),
            _ => ConnectError::Failed(format!("sshub에 연결하지 못했습니다: {error}")),
        })?;
        let client = Client { reader: BufReader::new(stream), token };
        client.set_timeout(Some(REPLY_TIMEOUT)).map_err(ConnectError::Failed)?;
        Ok(client)
    }

    fn set_timeout(&self, timeout: Option<Duration>) -> Result<(), String> {
        self.reader.get_ref().set_read_timeout(timeout).map_err(|e| e.to_string())
    }

    fn request(&mut self, op: Op) -> Result<(), String> {
        let request = Request { v: PROTOCOL_VERSION, token: self.token.clone(), op };
        let mut line = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        line.push(b'\n');
        match self.reader.get_mut().write_all(&line) {
            // 상대가 먼저 닫았다. 닫기 전에 남긴 응답이 있을 수 있으니 읽기로 넘긴다.
            Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
            other => other.map_err(|e| format!("sshub에 요청하지 못했습니다: {e}")),
        }
    }

    /// 연결이 끝났으면 `None`.
    fn read(&mut self) -> Result<Option<Reply>, String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Ok(None),
            Ok(_) => serde_json::from_str::<ServerMessage>(&line)
                .map(|message| Some(message.reply))
                .map_err(|_| unexpected()),
            Err(e) if e.kind() == ErrorKind::ConnectionReset => Ok(None),
            Err(e) => Err(format!("sshub가 응답하지 않습니다: {e}")),
        }
    }

    fn call(mut self, op: Op) -> Result<Reply, String> {
        self.request(op)?;
        match self.read()? {
            Some(Reply::Error { message, .. }) => Err(message),
            Some(reply) => Ok(reply),
            None => Err("sshub가 연결을 끊었습니다.".to_string()),
        }
    }
}
