//! opencode (`opencode`) — 새 세션 시작만 지원한다.
//!
//! 세션이 SQLite 하나에 모여 있어 "세션 하나 = 파일 하나"인 목록에 맞지 않고,
//! 남의 DB 형식에 기대지 않으려고 읽지 않는다.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::super::{AgentSession, Env, SessionAgent};

pub struct Opencode;

impl SessionAgent for Opencode {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn display_name(&self) -> &'static str {
        "opencode"
    }

    fn new_session_command(&self) -> String {
        "opencode".to_string()
    }

    fn is_available(&self, env: &Env) -> bool {
        let data = match env.var("XDG_DATA_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => env.home.join(".local/share"),
        };
        data.join("opencode").is_dir()
    }

    fn lists_sessions(&self) -> bool {
        false
    }

    fn session_files(&self, _env: &Env, _cwd: &Path) -> Vec<(SystemTime, PathBuf)> {
        Vec::new()
    }

    fn parse_session(&self, _path: &Path, _cwd: &Path) -> Option<AgentSession> {
        None
    }

    fn resume_command(&self, session_id: &str) -> String {
        format!("opencode --session {session_id}")
    }
}
