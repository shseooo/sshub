//! 소켓 서버. 연결마다 읽기·쓰기 스레드를 하나씩 쓴다 — 동시 연결은 pane 수
//! 정도라 비동기 런타임을 들일 이유가 없다.
//!
//! 쓰기를 따로 떼어 둔 이유는 응답하지 않는 클라이언트가 잠금을 쥔 채 중계기
//! 전체(그리고 GPUI 메인 스레드)를 멈추지 못하게 하기 위해서다.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::OsRng;

use super::hub::{ConnId, Effect, Hub, LinkError, PaneView, Record, Task};
use super::protocol::{Op, Reply, Request, ServerMessage, MAX_LINE_BYTES, PROTOCOL_VERSION};
use crate::fsutil::rm_force;

/// macOS `sun_path`는 NUL을 포함해 104바이트다.
const MAX_SOCKET_PATH: usize = 103;
const MAX_CONNECTIONS: usize = 128;
/// 대기 연결이 아닌데 아무 말이 없으면 끊는다.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

struct Connection {
    tx: Sender<Reply>,
    stream: UnixStream,
}

#[derive(Default)]
struct Inner {
    hub: Hub,
    connections: HashMap<ConnId, Connection>,
    last_conn: ConnId,
}

impl Inner {
    fn apply(&self, effects: Vec<Effect>) {
        for Effect { conn, reply } in effects {
            if let Some(connection) = self.connections.get(&conn) {
                let _ = connection.tx.send(reply);
            }
        }
    }
}

/// 상태가 바뀔 때마다 부른다. 어느 스레드에서든 불리므로 신호만 보내야 한다.
pub type ChangeSignal = Box<dyn Fn() + Send + Sync>;

struct Shared {
    inner: Mutex<Inner>,
    stopping: AtomicBool,
    changed: ChangeSignal,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 실행 중인 중계기. drop하면 연결을 모두 끊고 소켓 파일을 지운다.
pub struct AgentLinkServer {
    shared: Arc<Shared>,
    path: PathBuf,
}

impl AgentLinkServer {
    /// `dir` 안에 이 프로세스 전용 소켓을 연다.
    pub fn start(dir: &Path, changed: ChangeSignal) -> io::Result<AgentLinkServer> {
        remove_dead_sockets(dir);
        let path = dir.join(socket_name(std::process::id()));
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("소켓 경로가 너무 깁니다({MAX_SOCKET_PATH}바이트 초과): {}", path.display()),
            ));
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

        let shared = Arc::new(Shared {
            inner: Mutex::default(),
            stopping: AtomicBool::new(false),
            changed,
        });
        let accept = shared.clone();
        thread::Builder::new()
            .name("agent-link".into())
            .spawn(move || accept_loop(listener, accept))?;
        Ok(AgentLinkServer { shared, path })
    }

    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// pane을 등록하고 새 토큰을 돌려준다. 이전 토큰은 무효가 된다.
    pub fn register(&self, session: &str) -> String {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.change(|hub| ((), hub.register(session, token.clone())));
        token
    }

    pub fn unregister(&self, session: &str) {
        self.change(|hub| ((), hub.unregister(session)));
    }

    pub fn link(&self, a: &str, b: &str) -> Result<(), LinkError> {
        self.change(|hub| (hub.link(a, b), Vec::new()))
    }

    pub fn unlink(&self, a: &str, b: &str) {
        self.change(|hub| ((), hub.unlink(a, b)));
    }

    /// 전달을 멈춘다. 보낸 메시지는 쌓인다.
    pub fn pause(&self, a: &str, b: &str) {
        self.change(|hub| (hub.pause(a, b), Vec::new()));
    }

    /// 연결마다 자동으로 전달할 수. `None`이면 무제한.
    pub fn set_limit(&self, limit: Option<u32>) {
        self.change(|hub| ((), hub.set_limit(limit)));
    }

    /// 멈췄거나 예산이 바닥난 연결을 이어 간다.
    pub fn resume(&self, a: &str, b: &str) {
        self.change(|hub| ((), hub.resume(a, b)));
    }

    /// 접속한 에이전트의 이름. 아직 없으면 `None`.
    pub fn agent_name(&self, session: &str) -> Option<String> {
        self.shared.lock().hub.agent_name(session).map(str::to_string)
    }

    pub fn has_pane(&self, session: &str) -> bool {
        self.shared.lock().hub.has_pane(session)
    }

    pub fn views(&self) -> Vec<PaneView> {
        self.shared.lock().hub.views()
    }

    pub fn history(&self) -> Vec<Record> {
        self.shared.lock().hub.history()
    }

    /// 이번 실행에서 맡긴 작업. 오래된 것부터.
    pub fn tasks(&self) -> Vec<Task> {
        self.shared.lock().hub.tasks()
    }

    /// 사용자가 이 pane의 에이전트에 친 말. 오래된 것부터.
    pub fn prompts(&self, session: &str) -> Vec<String> {
        self.shared.lock().hub.prompts(session)
    }

    pub fn forget_prompt(&self, session: &str, text: &str) {
        self.change(|hub| (hub.forget_prompt(session, text), Vec::new()));
    }

    fn change<T>(&self, f: impl FnOnce(&mut Hub) -> (T, Vec<Effect>)) -> T {
        let mut inner = self.shared.lock();
        let (value, effects) = f(&mut inner.hub);
        inner.apply(effects);
        drop(inner);
        (self.shared.changed)();
        value
    }
}

impl Drop for AgentLinkServer {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        // accept에서 자고 있는 스레드를 깨운다.
        let _ = UnixStream::connect(&self.path);
        let _ = rm_force(&self.path);
        for connection in self.shared.lock().connections.values() {
            let _ = connection.stream.shutdown(Shutdown::Both);
        }
    }
}

fn socket_name(pid: u32) -> String {
    format!("sshub_agent_{pid}.sock")
}

/// 비정상 종료로 남은 소켓을 지운다. 살아 있는 다른 sshub의 것은 두고, 이름이
/// 같아도 소켓이 아닌 파일은 건드리지 않는다.
fn remove_dead_sockets(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|n| n.strip_prefix("sshub_agent_")?.strip_suffix(".sock"))
            .and_then(|n| n.parse::<i32>().ok())
            .filter(|pid| *pid > 0);
        let Some(pid) = pid else { continue };
        if !entry.file_type().is_ok_and(|t| t.is_socket()) {
            continue;
        }
        // 내 pid라면 재사용된 pid다 — 방금 시작했으니 내가 만든 것일 수 없다.
        let mine = pid as u32 == std::process::id();
        // SAFETY: 신호 0은 존재 여부만 확인하고 아무것도 보내지 않는다.
        let dead = unsafe { libc::kill(pid, 0) } == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if mine || dead {
            let _ = rm_force(&entry.path());
        }
    }
}

fn accept_loop(listener: UnixListener, shared: Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        match stream {
            Ok(stream) => {
                // 연결 하나를 못 열어도 중계기는 계속 돈다.
                let _ = open_connection(stream, &shared);
            }
            // fd 고갈 같은 오류는 바로 되풀이된다 — CPU를 태우지 않게 쉰다.
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn open_connection(stream: UnixStream, shared: &Arc<Shared>) -> io::Result<()> {
    stream.set_read_timeout(Some(IDLE_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let writer = stream.try_clone()?;
    let reader = stream.try_clone()?;
    let (tx, rx) = mpsc::channel::<Reply>();

    let conn = {
        let mut inner = shared.lock();
        // 잠금 안에서 다시 본다. 종료가 연결 목록을 훑은 뒤에 끼어들면 그
        // 연결만 끊기지 않고 남는다.
        if shared.stopping.load(Ordering::SeqCst) || inner.connections.len() >= MAX_CONNECTIONS {
            return Ok(());
        }
        inner.last_conn += 1;
        let conn = inner.last_conn;
        inner.connections.insert(conn, Connection { tx, stream });
        conn
    };

    let spawned = thread::Builder::new()
        .name("agent-link-write".into())
        .spawn(move || write_loop(writer, rx))
        .and_then(|_| {
            let shared = shared.clone();
            thread::Builder::new().name("agent-link-read".into()).spawn(move || {
                read_loop(reader, conn, &shared);
                close_connection(conn, &shared);
            })
        });
    if let Err(error) = spawned {
        close_connection(conn, shared);
        return Err(error);
    }
    Ok(())
}

fn close_connection(conn: ConnId, shared: &Shared) {
    let mut inner = shared.lock();
    inner.hub.connection_closed(conn);
    // tx가 사라지면 쓰기 스레드가 남은 응답을 마저 쓰고 소켓을 닫는다.
    inner.connections.remove(&conn);
    drop(inner);
    (shared.changed)();
}

fn write_loop(mut stream: UnixStream, rx: mpsc::Receiver<Reply>) {
    for reply in rx {
        let Ok(mut line) = serde_json::to_vec(&ServerMessage::from(reply)) else { break };
        line.push(b'\n');
        if stream.write_all(&line).is_err() {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn read_loop(stream: UnixStream, conn: ConnId, shared: &Shared) {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.by_ref().take(MAX_LINE_BYTES as u64 + 1).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        // 개행 없이 끝났으면 한도를 넘었거나 도중에 끊긴 것이다.
        if line.last() != Some(&b'\n') {
            if line.len() > MAX_LINE_BYTES {
                reply_error(shared, conn, "too_large", "요청이 너무 큽니다.");
            }
            return;
        }
        let request = match serde_json::from_slice::<Request>(&line) {
            Ok(request) if request.v == PROTOCOL_VERSION => request,
            Ok(_) => {
                reply_error(shared, conn, "bad_version", "sshub와 sshub-ctl의 버전이 다릅니다.");
                return;
            }
            Err(_) => {
                reply_error(shared, conn, "bad_request", "요청 형식이 올바르지 않습니다.");
                return;
            }
        };
        if matches!(request.op, Op::Wait { .. } | Op::Listen { .. })
            && reader.get_ref().set_read_timeout(None).is_err()
        {
            return;
        }
        if !handle(shared, conn, request) {
            return;
        }
    }
}

fn reply_error(shared: &Shared, conn: ConnId, code: &str, message: &str) {
    let reply = Reply::Error { code: code.into(), message: message.into() };
    shared.lock().apply(vec![Effect { conn, reply }]);
}

/// 요청 하나를 처리한다. 인증에 실패하면 `false` — 연결을 끊는다.
fn handle(shared: &Shared, conn: ConnId, request: Request) -> bool {
    let mut inner = shared.lock();
    let hub = &mut inner.hub;
    let session = match hub.authenticate(&request.token) {
        Ok(session) => session,
        Err(error) => {
            inner.apply(vec![Effect { conn, reply: error.into() }]);
            return false;
        }
    };
    let result = match request.op {
        Op::Peers => Ok((hub.peers(&session), Vec::new())),
        Op::Send { to, reply_to, body } => hub.send(&session, &to, reply_to, &body),
        Op::Request { to, title, body } => hub.request(&session, &to, &title, &body),
        Op::Task { id, state, body } => hub.report_task(&session, id, state, &body),
        Op::Prompt { text } => {
            hub.prompt(&session, &text);
            Ok((Reply::Ok, Vec::new()))
        }
        Op::Wait { agent } => Ok((Reply::Ok, hub.listen(&session, conn, agent, true))),
        Op::Listen { agent } => Ok((Reply::Ok, hub.listen(&session, conn, agent, false))),
        Op::State { state } => Ok((Reply::Ok, hub.set_activity(&session, state))),
        Op::Ack { id } => hub.ack(&session, conn, id).map(|()| (Reply::Ok, Vec::new())),
    };
    let (reply, effects) = result.unwrap_or_else(|error| (error.into(), Vec::new()));
    // 응답이 먼저, 그로 인한 전달이 나중이어야 클라이언트가 순서대로 읽는다.
    inner.apply(vec![Effect { conn, reply }]);
    inner.apply(effects);
    drop(inner);
    (shared.changed)();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn start(dir: &Path) -> io::Result<AgentLinkServer> {
        AgentLinkServer::start(dir, Box::new(|| {}))
    }

    struct Client(BufReader<UnixStream>);

    impl Client {
        fn new(server: &AgentLinkServer) -> Client {
            let stream = UnixStream::connect(server.socket_path()).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            Client(BufReader::new(stream))
        }
        fn write(&mut self, bytes: &[u8]) {
            // 서버가 먼저 끊으면 쓰기가 실패할 수 있다. 판정은 읽기로 한다.
            let _ = self.0.get_mut().write_all(bytes);
        }
        fn read(&mut self) -> Option<Value> {
            let mut line = String::new();
            match self.0.read_line(&mut line) {
                Ok(0) => None,
                Ok(_) => Some(serde_json::from_str(&line).unwrap()),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => None,
                Err(e) => panic!("응답을 받지 못했다: {e}"),
            }
        }
        fn call(&mut self, request: Value) -> Value {
            self.write(format!("{request}\n").as_bytes());
            self.read().expect("응답")
        }
    }

    #[test]
    fn the_socket_is_private_and_disappears_with_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path()).unwrap();
        let path = server.socket_path().to_path_buf();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let token = server.register("a");
        let mut client = Client::new(&server);
        client.call(json!({"v":1,"op":"wait","token":token,"agent":"claude"}));
        drop(server);
        assert!(!path.exists());
        assert_eq!(client.read(), None, "기다리던 연결도 끊긴다");
    }

    #[test]
    fn only_dead_sockets_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        // 끝난 자식의 pid는 죽은 pid다.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let dead = dir.path().join(socket_name(dead_pid));
        let alive = dir.path().join(socket_name(std::os::unix::process::parent_id()));
        let _dead = UnixListener::bind(&dead).unwrap();
        let _alive = UnixListener::bind(&alive).unwrap();
        let regular = dir.path().join("sshub_agent_999999.sock");
        std::fs::write(&regular, "사용자 파일").unwrap();
        let other = dir.path().join("sshub.json");
        std::fs::write(&other, "{}").unwrap();

        let _server = start(dir.path()).unwrap();
        assert!(!dead.exists());
        assert!(alive.exists() && regular.exists() && other.exists());
    }

    #[test]
    fn a_path_too_long_for_a_socket_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let long = dir.path().join("x".repeat(MAX_SOCKET_PATH));
        std::fs::create_dir(&long).unwrap();
        let error = start(&long).err().expect("실패해야 한다");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_bad_token_is_refused_and_disconnected() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path()).unwrap();
        let old = server.register("a");
        let new = server.register("a");
        assert_ne!(old, new);
        let mut client = Client::new(&server);
        let reply = client.call(json!({"v":1,"op":"peers","token":old}));
        assert_eq!(reply["code"], "bad_token");
        assert_eq!(client.read(), None);
        assert_eq!(Client::new(&server).call(json!({"v":1,"op":"peers","token":new}))["op"], "peers");
    }

    #[test]
    fn a_forged_sender_field_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path()).unwrap();
        let (a, b) = (server.register("a"), server.register("b"));
        let (mut ca, mut cb) = (Client::new(&server), Client::new(&server));
        ca.call(json!({"v":1,"op":"wait","token":a,"agent":"claude"}));
        cb.call(json!({"v":1,"op":"wait","token":b,"agent":"pi"}));
        server.link("a", "b").unwrap();
        Client::new(&server).call(json!({
            "v":1,"op":"send","token":a,"from":"user","to":"pi-1","body":"x"
        }));
        assert_eq!(cb.read().unwrap()["from"], "claude-1");
    }

    #[test]
    fn malformed_requests_do_not_hurt_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let server = start(dir.path()).unwrap();
        let token = server.register("a");
        for (line, code) in [
            ("not json\n".to_string(), "bad_request"),
            (format!("{}\n", json!({"v":2,"op":"peers","token":token})), "bad_version"),
            (format!("{}\n", json!({"v":1,"op":"link","token":token})), "bad_request"),
        ] {
            let mut client = Client::new(&server);
            client.write(line.as_bytes());
            assert_eq!(client.read().unwrap()["code"], code);
            assert_eq!(client.read(), None);
        }
        // 개행 없는 거대한 줄은 끝까지 읽지 않고 끊는다.
        let mut client = Client::new(&server);
        client.write(&vec![b'x'; MAX_LINE_BYTES * 2]);
        while client.read().is_some() {}
        assert_eq!(Client::new(&server).call(json!({"v":1,"op":"peers","token":token}))["op"], "peers");
    }

    #[test]
    fn requests_signal_a_change_without_holding_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let changed = Box::new(move || tx.lock().unwrap().send(()).unwrap_or(()));
        let server = AgentLinkServer::start(dir.path(), changed).unwrap();
        let token = server.register("a");
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut client = Client::new(&server);
        client.call(json!({"v":1,"op":"wait","token":token,"agent":"claude"}));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(server.views()[0].name, "claude-1");
    }
}
