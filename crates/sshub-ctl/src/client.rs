//! 중계기와의 연결.

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use sshub_core::agent_link::protocol::PROTOCOL_VERSION;
use sshub_core::agent_link::{Op, Reply, Request, ServerMessage, ENV_SOCK, ENV_TOKEN};

const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

pub enum ConnectError {
    /// 중계기가 없다 (연계가 꺼졌거나, sshub 밖이거나, 앱이 끝났다).
    Unavailable(String),
    Failed(String),
}

impl ConnectError {
    pub fn into_message(self) -> String {
        match self {
            ConnectError::Unavailable(message) | ConnectError::Failed(message) => message,
        }
    }
}

pub struct Client {
    reader: BufReader<UnixStream>,
    token: String,
}

impl Client {
    pub fn connect() -> Result<Client, ConnectError> {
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

    pub fn set_timeout(&self, timeout: Option<Duration>) -> Result<(), String> {
        self.reader.get_ref().set_read_timeout(timeout).map_err(|e| e.to_string())
    }

    /// 같은 연결의 두 번째 손잡이. 한쪽은 읽고 한쪽은 쓰는 데 쓴다.
    pub fn try_clone(&self) -> Result<Client, String> {
        let stream = self.reader.get_ref().try_clone().map_err(|e| e.to_string())?;
        Ok(Client { reader: BufReader::new(stream), token: self.token.clone() })
    }

    pub fn request(&mut self, op: Op) -> Result<(), String> {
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
    pub fn read(&mut self) -> Result<Option<Reply>, String> {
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

    pub fn call(&mut self, op: Op) -> Result<Reply, String> {
        self.request(op)?;
        match self.read()? {
            Some(Reply::Error { message, .. }) => Err(message),
            Some(reply) => Ok(reply),
            None => Err("sshub가 연결을 끊었습니다.".to_string()),
        }
    }
}

pub fn unexpected() -> String {
    "sshub의 응답을 이해하지 못했습니다. sshub와 sshub-ctl의 버전이 다를 수 있습니다.".to_string()
}
