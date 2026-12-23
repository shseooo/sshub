//! `sshub-ctl codex` — Codex를 이 pane 전용 app-server와 함께 띄우고 중계기에 잇는다.
//!
//! Codex에는 밖에서 메시지를 넣는 길이 app-server뿐이다. 계정 공용 서버를 쓰면 어느
//! pane의 대화인지 알 수 없으므로 전용 서버를 띄우고 TUI를 거기 붙인다(`--remote`).
//! 훅은 쓰지 않는다 — 사용자가 신뢰를 승인해야 하고, 건너뛰는 플래그는 우리 것이
//! 아닌 훅까지 믿게 만든다.

mod bridge;

use std::fs::{DirBuilder, File};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use sshub_core::agent_link::protocol::Activity;
use sshub_core::agent_link::{AgentKind, Op, Reply, ENV_SOCK, ENV_TOKEN};

use crate::client::{Client, ConnectError};
use crate::ws;
use bridge::{Bridge, Out};

const START_TIMEOUT: Duration = Duration::from_secs(20);
/// 방금 시작한 턴이 기록될 때까지 두는 틈.
const RECHECK: Duration = Duration::from_millis(300);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// 창이 닫혔는데도 TUI가 끝나지 않을 때 기다려 주는 시간.
const HANGUP_GRACE_SECS: u32 = 3;

pub fn launch(args: &[&str]) -> Result<ExitCode, String> {
    let link = match Client::connect() {
        Ok(link) => link,
        // 연계가 꺼져 있다. 띄우는 것까지 막을 이유는 없다.
        Err(ConnectError::Unavailable(_)) => {
            return Err(cannot_run(&Command::new("codex").args(args).exec()));
        }
        Err(error) => return Err(error.into_message()),
    };
    // 서버를 띄우기 전에 건다. 그 사이 창이 닫히면 서버만 남는다.
    forward_signals();
    let server = Server::start()?;
    let codex = server.connect()?;
    let link_thread = run_bridge(link, codex)?;

    let mut tui = Command::new("codex")
        .args(args)
        .arg("--remote")
        .arg(server.address())
        .spawn()
        .map_err(|e| cannot_run(&e))?;
    TUI.store(tui.id() as i32, Ordering::SeqCst);
    let status = tui.wait();
    TUI.store(0, Ordering::SeqCst);
    drop(server);
    let _ = link_thread.join();
    // 끝난 것과 연결만 끊긴 것을 구별해 준다. 멈춤 상태도 이것으로 풀린다.
    if let Ok(mut link) = Client::connect() {
        let _ = link.call(Op::State { state: Activity::Offline });
    }
    let status = status.map_err(|e| e.to_string())?;
    let code = status.code().or(status.signal().map(|s| 128 + s)).unwrap_or(1);
    Ok(ExitCode::from(code as u8))
}

fn cannot_run(error: &io::Error) -> String {
    format!("codex를 실행하지 못했습니다: {error}")
}

static TUI: AtomicI32 = AtomicI32::new(0);

/// 우리가 먼저 죽으면 app-server가 남는다. 신호는 TUI에 넘기고, TUI가 끝난 뒤
/// 정리하고 끝낸다. 무시(SIG_IGN)로 걸면 그 설정이 TUI에도 물려진다.
fn forward_signals() {
    extern "C" fn forward(signal: libc::c_int) {
        let tui = TUI.load(Ordering::SeqCst);
        if signal == libc::SIGINT {
            return;
        }
        // SAFETY: kill, alarm, _exit는 신호 처리기에서 불러도 된다.
        unsafe {
            if tui <= 0 {
                // 아직 띄우지 않았거나 이미 끝났다. 정리는 본래 흐름이 한다.
                return;
            }
            if signal == libc::SIGALRM {
                libc::kill(tui, libc::SIGKILL);
            } else {
                libc::kill(tui, signal);
                libc::alarm(HANGUP_GRACE_SECS);
            }
        }
    }
    for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT, libc::SIGALRM] {
        // SAFETY: 처리기는 원자 변수를 읽고 신호를 보내기만 한다.
        unsafe { libc::signal(signal, forward as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
}

/// 이 pane 전용 app-server. drop하면 끝내고 임시 폴더를 지운다.
struct Server {
    child: Child,
    dir: PathBuf,
}

impl Server {
    fn start() -> Result<Server, String> {
        let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let name = format!("sshub-codex-{}-{}", std::process::id(), stamp.subsec_nanos());
        let dir = std::env::temp_dir().join(name);
        // 소켓에 닿을 수 있으면 Codex를 부릴 수 있다. 본인만 들어올 수 있게 한다.
        DirBuilder::new().mode(0o700).create(&dir).map_err(|e| e.to_string())?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let child = File::create(dir.join("log")).and_then(|log| {
            Command::new("codex")
                .args(["app-server", "--listen", &address(&dir), "-c", &mcp_config(&exe)])
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                // codex가 래퍼로 깔려 있으면 진짜는 그 자식이다. 묶어서 끝낸다.
                .process_group(0)
                .spawn()
        });
        match child {
            Ok(child) => Ok(Server { child, dir }),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(cannot_run(&error))
            }
        }
    }

    fn address(&self) -> String {
        address(&self.dir)
    }

    fn connect(&self) -> Result<BufReader<UnixStream>, String> {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            match open(&self.dir.join("s")) {
                Ok(stream) => return Ok(stream),
                Err(_) if Instant::now() < deadline && self.alive() => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    let log = std::fs::read_to_string(self.dir.join("log")).unwrap_or_default();
                    let last = log.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("");
                    return Err(format!(
                        "Codex app-server에 연결하지 못했습니다: {error}\n{last}\n\
                         codex를 최신 버전으로 올려 보세요. 연계 없이 쓰려면 codex를 직접 실행하세요."
                    ));
                }
            }
        }
    }

    fn alive(&self) -> bool {
        // SAFETY: 신호 0은 존재만 확인한다. 거두지 않은 자식의 pid는 재사용되지 않는다.
        unsafe { libc::kill(-(self.child.id() as i32), 0) == 0 }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let group = -(self.child.id() as i32);
        // SAFETY: 우리가 만든 프로세스 그룹에만 보낸다.
        unsafe { libc::kill(group, libc::SIGTERM) };
        let deadline = Instant::now() + STOP_TIMEOUT;
        // 래퍼가 먼저 끝나도 진짜 서버는 남을 수 있어 묶음 전체를 기다린다. 래퍼를
        // 거두면 번호가 남의 것이 될 수 있으므로 거두는 것은 마지막에 한다.
        while self.alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.alive() {
            unsafe { libc::kill(group, libc::SIGKILL) };
        }
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn address(dir: &Path) -> String {
    format!("unix://{}", dir.join("s").display())
}

/// 사용자의 `config.toml`은 그대로 두고 이 서버에만 우리 MCP 서버를 더한다. 승인을
/// 묻지 않는 것은 우리 도구뿐이다 — 보낼 수 있는 상대는 사용자가 연결한 곳뿐이다.
fn mcp_config(exe: &Path) -> String {
    // TOML의 큰따옴표 문자열은 JSON 문자열을 그대로 받는다.
    let command = json!(exe.to_string_lossy());
    format!(
        "mcp_servers.sshub={{command={command},args=[\"mcp\"],\
         env_vars=[\"{ENV_SOCK}\",\"{ENV_TOKEN}\"],default_tools_approval_mode=\"approve\"}}"
    )
}

/// 접속하고 인사를 마친다. 이 뒤로는 대화의 시작을 놓치지 않는다.
fn open(socket: &Path) -> io::Result<BufReader<UnixStream>> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(START_TIMEOUT))?;
    let mut stream = Stream(BufReader::new(stream));
    ws::handshake(&mut stream)?;
    let mut stream = stream.0;
    let hello = json!({ "id": 0, "method": "initialize", "params": {
        "clientInfo": { "name": "sshub", "title": "sshub", "version": env!("CARGO_PKG_VERSION") },
        "capabilities": { "experimentalApi": true },
    }});
    ws::write_text(stream.get_mut(), &hello.to_string())?;
    loop {
        match ws::read(&mut stream)? {
            ws::Message::Text(text) => {
                let reply: Value = serde_json::from_str(&text)?;
                if reply["id"] == 0 && reply.get("method").is_none() {
                    if let Some(error) = reply.get("error") {
                        return Err(io::Error::other(error.to_string()));
                    }
                    break;
                }
            }
            ws::Message::Ping(payload) => ws::write_pong(stream.get_mut(), &payload)?,
            ws::Message::Close => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }
    ws::write_text(stream.get_mut(), &json!({ "method": "initialized" }).to_string())?;
    stream.get_ref().set_read_timeout(None)?;
    Ok(stream)
}

/// 버퍼를 두고 읽으면서 같은 소켓에 쓴다.
struct Stream(BufReader<UnixStream>);

impl io::Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl io::BufRead for Stream {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.0.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        self.0.consume(n)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.get_mut().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.get_mut().flush()
    }
}

enum Event {
    Codex(ws::Message),
    Hub(Reply),
    /// 한쪽이 끝났다. 다리만 걷고 TUI는 그대로 둔다.
    Closed,
}

fn run_bridge(
    link: Client,
    mut codex: BufReader<UnixStream>,
) -> Result<std::thread::JoinHandle<()>, String> {
    link.set_timeout(None)?;
    let mut to_link = link.try_clone()?;
    let mut to_codex = codex.get_ref().try_clone().map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();

    let events = tx.clone();
    std::thread::spawn(move || {
        while let Ok(message) = ws::read(&mut codex) {
            if events.send(Event::Codex(message)).is_err() {
                return;
            }
        }
        let _ = events.send(Event::Closed);
    });
    let mut link = link;
    std::thread::spawn(move || {
        while let Ok(Some(reply)) = link.read() {
            let last = matches!(reply, Reply::Released);
            if tx.send(Event::Hub(reply)).is_err() || last {
                break;
            }
        }
        let _ = tx.send(Event::Closed);
    });

    Ok(std::thread::spawn(move || {
        let mut bridge = Bridge::default();
        let mut out = bridge.start(Op::Listen { agent: AgentKind::Codex });
        loop {
            for out in out.drain(..) {
                let sent = match out {
                    Out::Codex(message) => {
                        ws::write_text(&mut to_codex, &message.to_string()).map_err(|e| e.to_string())
                    }
                    Out::Hub(op) => to_link.request(op),
                };
                if sent.is_err() {
                    return;
                }
            }
            let event = if bridge.wants_tick() {
                match rx.recv_timeout(RECHECK) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        out = bridge.on_tick();
                        continue;
                    }
                    other => other.map_err(|_| ()),
                }
            } else {
                rx.recv().map_err(|_| ())
            };
            out = match event {
                Ok(Event::Hub(reply)) => bridge.on_hub(reply),
                Ok(Event::Codex(ws::Message::Text(text))) => {
                    serde_json::from_str(&text).map(|m| bridge.on_codex(&m)).unwrap_or_default()
                }
                Ok(Event::Codex(ws::Message::Ping(payload))) => {
                    if ws::write_pong(&mut to_codex, &payload).is_err() {
                        return;
                    }
                    Vec::new()
                }
                Ok(Event::Codex(ws::Message::Close) | Event::Closed) | Err(_) => return,
            };
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// codex가 래퍼로 깔려 있으면 래퍼가 먼저 끝나고 진짜 서버는 더 버틸 수 있다.
    #[test]
    fn a_server_that_outlives_its_wrapper_is_stopped_too() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let child = Command::new("/bin/sh")
            .args(["-c", r#"(trap "" TERM; echo ready > "$0.ready"; exec sleep 60) & echo $! > "$0"; wait"#])
            .arg(&pid_file)
            .process_group(0)
            .spawn()
            .unwrap();
        while !dir.path().join("pid.ready").exists() || !pid_file.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let server_dir = dir.path().join("server");
        std::fs::create_dir(&server_dir).unwrap();

        drop(Server { child, dir: server_dir.clone() });
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: 신호 0은 존재만 확인하고, SIGKILL은 이 테스트가 띄운 것에만 간다.
        let left = unsafe { libc::kill(pid, 0) } == 0;
        if left {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(!left, "래퍼 뒤의 서버가 남았다");
        assert!(!server_dir.exists());
    }
}
