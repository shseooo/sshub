//! Codex CLI (`codex`) — `~/.codex/sessions/<년>/<월>/<일>/rollout-<시각>-<uuid>.jsonl`.
//!
//! 폴더가 cwd가 아니라 **시작한 날짜**로 나뉜다. 그래서 최근 파일부터 첫 줄
//! (`session_meta`)의 `cwd`를 보고 고른다. 제목은 `~/.codex/session_index.jsonl`의
//! `thread_name`(나중 줄이 최신), 없으면 첫 사용자 메시지.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use super::super::{jsonl, newest_jsonl, title_line, AgentSession, Env, SessionAgent};

pub struct Codex;

const TITLE_CHARS: usize = 48;
/// 첫 줄을 읽어 볼 파일 수. 다른 폴더의 세션도 섞여 있어 다 읽으면 메뉴가 늦는다.
const MAX_CANDIDATES: usize = 300;

impl Codex {
    fn home(env: &Env) -> PathBuf {
        match env.var("CODEX_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => env.home.join(".codex"),
        }
    }

    fn thread_name(session_file: &Path, id: &str) -> Option<String> {
        // <home>/sessions/년/월/일/파일
        let index = session_file.ancestors().nth(5)?.join("session_index.jsonl");
        let mut name = None;
        jsonl::scan(&index, &[id], |v| {
            if v.get("id").and_then(Value::as_str) == Some(id) {
                name = v.get("thread_name").and_then(Value::as_str).map(str::to_string).or(name.take());
            }
            true
        });
        name
    }

    fn first_prompt(path: &Path) -> Option<String> {
        let mut prompt = None;
        jsonl::scan(path, &["\"UserMessage\"", "\"user_message\""], |v| {
            let payload = &v["payload"];
            prompt = match payload["type"].as_str() {
                Some("item_completed") if payload["item"]["type"] == "UserMessage" => {
                    jsonl::content_text(&payload["item"]["content"])
                }
                // 옛 버전의 기록.
                Some("user_message") => payload["message"].as_str().map(str::to_string),
                _ => None,
            };
            prompt.is_none()
        });
        prompt
    }
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

impl SessionAgent for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn new_session_command(&self) -> String {
        "codex".to_string()
    }

    fn is_available(&self, env: &Env) -> bool {
        Self::home(env).is_dir()
    }

    fn session_files(&self, env: &Env, _cwd: &Path) -> Vec<(SystemTime, PathBuf)> {
        let days = subdirs(&Self::home(env).join("sessions"))
            .iter()
            .flat_map(|year| subdirs(year))
            .flat_map(|month| subdirs(&month))
            .collect::<Vec<_>>();
        // 오래 전에 시작한 세션도 어제 이어서 썼을 수 있어 날짜가 아니라 mtime으로 고른다.
        let mut files = newest_jsonl(&days);
        files.truncate(MAX_CANDIDATES);
        files
    }

    fn parse_session(&self, path: &Path, cwd: &Path) -> Option<AgentSession> {
        let header = jsonl::first_line(path)?;
        let meta = &header["payload"];
        if header["type"] != "session_meta"
            || meta["cwd"].as_str() != Some(cwd.to_string_lossy().as_ref())
        {
            return None;
        }
        // 하위 에이전트의 대화는 사용자가 이어 갈 것이 아니다.
        if meta["thread_source"].as_str().is_some_and(|source| source != "user") {
            return None;
        }
        let id = meta["id"].as_str()?.to_string();
        let title = Self::thread_name(path, &id).or_else(|| Self::first_prompt(path))?;
        Some(AgentSession {
            agent: self.id(),
            id,
            title: title_line(&title, TITLE_CHARS),
            updated_at: SystemTime::UNIX_EPOCH,
        })
    }

    fn resume_command(&self, session_id: &str) -> String {
        format!("codex resume {session_id}")
    }
}
