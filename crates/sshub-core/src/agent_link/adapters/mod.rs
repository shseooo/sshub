//! 에이전트에 싣는 어댑터. 실행 인자로 **그 세션에만** 싣고, `~/.claude`나
//! `~/.pi` 같은 사용자 설정은 건드리지 않는다.

use std::fs::{DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::protocol::AgentKind;
use crate::favorite_paths::single_quote;
use crate::fsutil::atomic_write_0600;

/// (설치 경로, 내용)
const FILES: [(&str, &str); 6] = [
    (CLAUDE_CTL, "#!/bin/sh\nexec \"$SSHUB_CTL\" \"$@\"\n"),
    ("claude/.claude-plugin/plugin.json", include_str!("claude/plugin.json")),
    ("claude/hooks/hooks.json", include_str!("claude/hooks.json")),
    ("link.ts", include_str!("link.ts")),
    ("pi/index.ts", include_str!("pi/index.ts")),
    ("opencode/index.ts", include_str!("opencode/index.ts")),
];

/// 플러그인의 `bin/`은 Claude Code가 셸 도구의 PATH에 넣는다.
const CLAUDE_CTL: &str = "claude/bin/sshub-ctl";
const OPENCODE_LAUNCH: &str = "opencode/launch";
const LINK_PROMPT: &str = include_str!("link-prompt.md");

const SHELL_COMMANDS: &str = "\
- 연결된 상대 보기: `{CTL} peers`
- 보내기(본문은 stdin): `{CTL} send <상대> [--reply-to <번호>] <<'EOF'`
- 끝났는지 챙겨야 하는 일(리뷰, 테스트, 구현 등)을 맡기기(본문은 stdin): `{CTL} request <상대> '<짧은 제목>' <<'EOF'`
- 작업 요청을 받으면 `{CTL} task <번호> working`으로 시작을 알리고, 끝나면 결과 요약을 stdin으로 `{CTL} task <번호> done`, 못 하면 이유와 함께 `{CTL} task <번호> failed`. 결과는 맡긴 쪽에 전달되므로 따로 답장하지 않는다.";

const TOOL_COMMANDS: &str = "\
- 연결된 상대 보기: sshub 도구 `peers`
- 보내기: sshub 도구 `send`
- 끝났는지 챙겨야 하는 일(리뷰, 테스트, 구현 등)을 맡기기: sshub 도구 `request`
- 작업 요청을 받으면 sshub 도구 `task`로 `working`을 알리고, 끝나면 결과 요약과 함께 `done`, 못 하면 이유와 함께 `failed`. 결과는 맡긴 쪽에 전달되므로 따로 답장하지 않는다.";

/// 에이전트에 주는 안내. 명령을 부르는 방법만 에이전트마다 다르다.
pub fn link_prompt(agent: AgentKind) -> String {
    let commands = match agent.ctl_command() {
        Some(ctl) => SHELL_COMMANDS.replace("{CTL}", ctl),
        None => TOOL_COMMANDS.to_string(),
    };
    LINK_PROMPT.replace("{COMMANDS}", &commands)
}

fn prompt_file(agent: AgentKind) -> String {
    format!("{}-link-prompt.md", agent.as_str())
}

/// 디스크에 푼 어댑터.
#[derive(Debug, Clone)]
pub struct Adapters {
    root: PathBuf,
}

impl Adapters {
    /// 버전별 디렉터리에 푼다. 이미 떠 있는 에이전트가 다른 버전의 파일을 읽고
    /// 있을 수 있으므로 옛 버전을 덮어쓰지 않는다.
    pub fn install(app_data: &Path) -> io::Result<Adapters> {
        let root = app_data.join("sshub_agent_adapters").join(env!("CARGO_PKG_VERSION"));
        let mut files: Vec<(String, String)> =
            FILES.iter().map(|(name, content)| (name.to_string(), content.to_string())).collect();
        for agent in [AgentKind::Claude, AgentKind::Pi, AgentKind::Opencode] {
            files.push((prompt_file(agent), link_prompt(agent)));
        }
        let opencode_config = serde_json::json!({
            "plugins": [root.join("opencode")],
            "instructions": [root.join(prompt_file(AgentKind::Opencode))],
        });
        files.push((
            OPENCODE_LAUNCH.to_string(),
            include_str!("opencode/launch.sh")
                .replace("{CONFIG}", &single_quote(&opencode_config.to_string())),
        ));
        for (name, content) in &files {
            let path = root.join(name);
            if let Some(parent) = path.parent() {
                DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
            }
            // 그대로면 쓰지 않는다 — 실행 중인 에이전트가 파일 변경을 지켜볼 수 있다.
            if std::fs::read(&path).ok().as_deref() != Some(content.as_bytes()) {
                atomic_write_0600(&path, content.as_bytes())?;
            }
            if name == CLAUDE_CTL || name == OPENCODE_LAUNCH {
                std::fs::set_permissions(&path, Permissions::from_mode(0o700))?;
            }
        }
        Ok(Adapters { root })
    }

    /// 에이전트 명령줄에 어댑터를 싣는다. 경로에 공백이 있으므로 항상 인용한다.
    pub fn launch_command(&self, agent: AgentKind, command: &str) -> String {
        let quoted = |name: &str| single_quote(&self.root.join(name).to_string_lossy());
        match agent {
            AgentKind::Claude => format!(
                "{command} --plugin-dir {} --append-system-prompt-file {}",
                quoted("claude"),
                quoted(&prompt_file(agent)),
            ),
            // pi는 값이 파일 경로면 그 내용을 읽는다.
            AgentKind::Pi => format!(
                "{command} -e {} --append-system-prompt {}",
                quoted("pi/index.ts"),
                quoted(&prompt_file(agent)),
            ),
            // 환경 변수로 실어야 하는데 대입 문법은 셸마다 달라서 스크립트로 띄운다.
            AgentKind::Opencode => {
                let args = command.strip_prefix("opencode").unwrap_or_default();
                format!("{}{args}", quoted(OPENCODE_LAUNCH))
            }
            // 전용 서버를 띄우고 이어 주는 일은 sshub-ctl이 한다. 안내는 MCP로 준다.
            AgentKind::Codex => format!("\"$SSHUB_CTL\" {command}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_commands_survive_a_shell_with_spaces_and_quotes_in_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("Application Support/it's $HOME `x`");
        std::fs::create_dir_all(&app_data).unwrap();
        let adapters = Adapters::install(&app_data).unwrap();
        for agent in [AgentKind::Claude, AgentKind::Pi] {
            let args = adapters.launch_command(agent, "");
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("printf '%s\\n' {args}")])
                .output()
                .unwrap();
            let text = String::from_utf8(out.stdout).unwrap();
            let words: Vec<&str> = text.lines().collect();
            assert_eq!(words.len(), 4, "{words:?}");
            for path in [words[1], words[3]] {
                assert!(Path::new(path).starts_with(&app_data) && Path::new(path).exists(), "{path}");
            }
        }
    }

    #[test]
    fn opencode_is_launched_with_a_private_server_and_our_config() {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("Application Support/it's $HOME `x`");
        std::fs::create_dir_all(&app_data).unwrap();
        let command =
            Adapters::install(&app_data).unwrap().launch_command(AgentKind::Opencode, "opencode -s x");
        // 받은 설정과 인자를 그대로 보여 주는 가짜 opencode.
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let fake = bin.join("opencode");
        std::fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$OPENCODE_CONFIG_CONTENT\" \"$@\"\n").unwrap();
        std::fs::set_permissions(&fake, Permissions::from_mode(0o700)).unwrap();
        let run = |config: Option<&str>| {
            let mut shell = std::process::Command::new("/bin/sh");
            shell.args(["-c", &command]).env("PATH", format!("{}:/bin:/usr/bin", bin.display()));
            match config {
                Some(config) => shell.env("OPENCODE_CONFIG_CONTENT", config),
                None => shell.env_remove("OPENCODE_CONFIG_CONTENT"),
            };
            shell.output().unwrap()
        };

        let out = String::from_utf8(run(None).stdout).unwrap();
        let mut lines = out.lines();
        let config: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        for key in ["plugins", "instructions"] {
            let path = Path::new(config[key][0].as_str().unwrap());
            assert!(path.starts_with(&app_data) && path.exists(), "{path:?}");
        }
        assert_eq!(lines.collect::<Vec<_>>(), ["--standalone", "-s", "x"]);

        // 사용자가 쓰던 설정을 덮지 않는다.
        let refused = run(Some("{}"));
        assert!(!refused.status.success() && refused.stdout.is_empty());
        assert!(!refused.stderr.is_empty());
    }

    #[test]
    fn installing_again_leaves_unchanged_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = Adapters::install(dir.path()).unwrap().root;
        let file = root.join("pi/index.ts");
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(root.join("pi-link-prompt.md"), "손상됨").unwrap();
        Adapters::install(dir.path()).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), before);
        let prompt = |agent| std::fs::read_to_string(root.join(prompt_file(agent))).unwrap();
        assert!(prompt(AgentKind::Pi).contains("`\"$SSHUB_CTL\" peers`"));
        assert!(prompt(AgentKind::Claude).contains("`sshub-ctl peers`"));
        assert!(prompt(AgentKind::Claude).contains("sshub-ctl task <번호> done"));
        let codex = link_prompt(AgentKind::Codex);
        assert!(codex.contains("sshub 도구 `send`") && !codex.contains("CTL"), "{codex}");
    }

    /// 자동 압축은 작업 **도중에** `SessionStart`(compact)를 낸다. 그때 대기를
    /// 걸면 바쁜 에이전트가 유휴로 보여 메시지가 끼어든다.
    #[test]
    fn claude_hooks_wait_only_when_the_session_is_really_idle() {
        let hooks: serde_json::Value = serde_json::from_str(include_str!("claude/hooks.json")).unwrap();
        let hooks = &hooks["hooks"];
        assert_eq!(hooks["SessionStart"][0]["matcher"], "startup|resume|clear");
        for event in ["SessionStart", "Stop"] {
            let hook = &hooks[event][0]["hooks"][0];
            assert_eq!(hook["asyncRewake"], true);
            assert!(hook["timeout"].as_u64().unwrap() >= 86_400, "기본 600초면 유휴 중에 끊긴다");
        }
        // 상태 보고가 비동기면 바쁨이 대기보다 늦게 도착할 수 있다.
        assert!(hooks["UserPromptSubmit"][0]["hooks"][0].get("asyncRewake").is_none());
    }
}
