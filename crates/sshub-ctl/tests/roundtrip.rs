//! M1 완료 기준: 가짜 에이전트 둘이 실제 `sshub-ctl` 바이너리와 실제 소켓으로
//! 메시지를 주고받는다.

use std::io::Write;
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use sshub_core::agent_link::{AgentLinkServer, PeerStatus, TaskState, ENV_SOCK, ENV_TOKEN};

struct Pane<'a> {
    server: &'a AgentLinkServer,
    session: &'static str,
    kind: &'static str,
    token: String,
}

impl<'a> Pane<'a> {
    fn new(server: &'a AgentLinkServer, session: &'static str, kind: &'static str) -> Self {
        Pane { server, session, kind, token: server.register(session) }
    }

    fn spawn(&self, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_sshub-ctl"))
            .args(args)
            .env(ENV_SOCK, self.server.socket_path())
            .env(ENV_TOKEN, &self.token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn run(&self, args: &[&str], stdin: &[u8]) -> Output {
        let mut child = self.spawn(args);
        // 본문 한도를 넘기면 ctl이 다 읽지 않고 끝나므로 쓰기 실패는 정상이다.
        let _ = child.stdin.take().unwrap().write_all(stdin);
        finish(child)
    }

    /// 쉬는 에이전트가 메시지를 기다린다.
    fn wait(&self) -> Child {
        self.spawn(&["wait", "--agent", self.kind])
    }

    /// 처음 접속해 이름을 받을 때까지 기다린다.
    fn attach(&self) -> Child {
        let child = self.wait();
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.server.agent_name(self.session).is_none() {
            assert!(Instant::now() < deadline, "에이전트가 접속하지 못했다");
            sleep(Duration::from_millis(5));
        }
        child
    }
}

/// 끝날 때까지 기다리되, 걸린 프로세스가 테스트를 붙잡지 못하게 한다.
fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("sshub-ctl이 끝나지 않았다");
        }
        sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn two_fake_agents_exchange_a_question_and_an_answer() {
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let claude = Pane::new(&server, "a", "claude");
    let pi = Pane::new(&server, "b", "pi");
    let claude_wait = claude.attach();
    let pi_wait = pi.attach();
    server.link("a", "b").unwrap();

    // claude가 일을 시작하면 기다리던 wait는 조용히 물러난다.
    assert!(claude.run(&["state", "busy"], b"").status.success());
    assert_eq!(finish(claude_wait).status.code(), Some(0));

    let sent = claude.run(&["send", "pi-1"], "diff를 봐 줘\n\"$HOME\" `x`".as_bytes());
    assert!(sent.status.success(), "{}", stderr(&sent));
    let got = finish(pi_wait);
    assert_eq!(got.status.code(), Some(2), "종료 코드 2가 에이전트를 깨운다");
    let text = stderr(&got);
    assert!(text.contains("claude-1") && text.contains("--reply-to 1"), "{text}");
    assert!(text.contains("diff를 봐 줘\n\"$HOME\" `x`"), "본문이 그대로 간다: {text}");

    // claude는 아직 일하는 중이다. 답은 턴이 끝나고 다시 기다릴 때 온다.
    assert!(pi.run(&["send", "claude-1", "--reply-to", "1"], "좋습니다".as_bytes()).status.success());
    let answer = finish(claude.wait());
    assert_eq!(answer.status.code(), Some(2));
    let text = stderr(&answer);
    assert!(text.contains("#1에 대한 답") && text.contains("좋습니다"), "{text}");
}

#[test]
fn peers_lists_only_linked_agents() {
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let a = Pane::new(&server, "a", "claude");
    let b = Pane::new(&server, "b", "opencode");
    let mut waits = [a.attach(), b.attach()];
    assert!(!stdout(&a.run(&["peers"], b"")).contains("opencode-1"));
    server.link("a", "b").unwrap();
    let listed = stdout(&a.run(&["peers"], b""));
    assert!(listed.contains("나: claude-1") && listed.contains("opencode-1\tidle"), "{listed}");
    for child in &mut waits {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[test]
fn failures_explain_themselves_and_never_exit_with_the_wake_code() {
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let a = Pane::new(&server, "a", "claude");
    let big = vec![b'x'; 200 * 1024];
    for (args, stdin, hint) in [
        (&["send", "pi-1"][..], &b"x"[..], "연결된 상대가 아닙니다"),
        (&["send", "pi-1"][..], &big[..], "너무 큽니다"),
        (&["send", "pi-1"][..], &b"\xff"[..], "UTF-8"),
        (&["send"][..], &b""[..], "사용법"),
        (&["wait", "--agent", "vim"][..], &b""[..], "사용법"),
    ] {
        let out = a.run(args, stdin);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(stderr(&out).contains(hint), "{args:?}: {}", stderr(&out));
    }
    let forged = Pane { token: "0".repeat(64), ..Pane::new(&server, "c", "pi") };
    let out = forged.run(&["wait", "--agent", "pi"], b"");
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("인증"));
}

#[test]
fn hooks_stay_quiet_when_there_is_no_broker() {
    let dir = tempfile::tempdir().unwrap();
    for (args, code) in [
        (&["wait", "--agent", "claude"][..], 0),
        (&["state", "busy"][..], 0),
        (&["peers"][..], 1),
    ] {
        for gone in [None, Some(dir.path().join("gone.sock"))] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_sshub-ctl"));
            command.args(args).env_remove(ENV_SOCK).env_remove(ENV_TOKEN);
            if let Some(path) = gone {
                command.env(ENV_SOCK, path).env(ENV_TOKEN, "t");
            }
            let out = command.output().unwrap();
            assert_eq!(out.status.code(), Some(code), "{args:?}");
            assert_eq!(out.stderr.is_empty(), code == 0, "{args:?}");
        }
    }
}

#[test]
fn a_waiting_hook_ends_quietly_when_the_app_quits() {
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let wait = Pane::new(&server, "a", "claude").attach();
    drop(server);
    let out = finish(wait);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
}

#[test]
fn a_waiting_hook_does_not_outlive_its_agent() {
    use sshub_core::agent_link::PeerStatus;
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let token = server.register("a");
    // 에이전트 역할의 셸이 훅을 띄워 놓고 먼저 죽는다.
    let mut agent = Command::new("/bin/sh")
        .args(["-c", "\"$0\" wait --agent claude & sleep 30", env!("CARGO_BIN_EXE_sshub-ctl")])
        .env(ENV_SOCK, server.socket_path())
        .env(ENV_TOKEN, &token)
        .spawn()
        .unwrap();
    let status = |want| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.views().first().map(|v| v.status) != Some(want) {
            assert!(Instant::now() < deadline, "{want:?}가 되지 않았다");
            sleep(Duration::from_millis(10));
        }
    };
    status(PeerStatus::Idle);
    agent.kill().unwrap();
    agent.wait().unwrap();
    status(PeerStatus::Disconnected);
}

#[test]
fn a_task_is_requested_worked_on_and_finished() {
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let claude = Pane::new(&server, "a", "claude");
    let pi = Pane::new(&server, "b", "pi");
    let claude_wait = claude.attach();
    let pi_wait = pi.attach();
    server.link("a", "b").unwrap();

    let asked = claude.run(&["request", "pi-1", "테스트 돌리기"], b"cargo test");
    assert!(asked.status.success(), "{}", stderr(&asked));
    let text = stderr(&finish(pi_wait));
    assert!(text.contains("작업 요청 #1 「테스트 돌리기」") && text.contains("task 1 done"), "{text}");

    assert!(pi.run(&["task", "1", "working"], b"").status.success());
    assert_eq!(server.tasks()[0].state, TaskState::Working);
    assert!(!claude.run(&["task", "1", "done"], b"").status.success(), "맡은 쪽만 끝낼 수 있다");
    assert!(pi.run(&["task", "1", "done"], "모두 통과".as_bytes()).status.success());
    assert_eq!(server.tasks()[0].state, TaskState::Done);
    let text = stderr(&finish(claude_wait));
    assert!(text.contains("완료") && text.contains("모두 통과"), "{text}");
}

#[test]
fn the_prompt_hook_marks_the_agent_busy_and_records_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let claude = Pane::new(&server, "a", "claude");
    let wait = claude.attach();
    let hook = |input: &str| {
        let out = claude.run(&["prompt"], input.as_bytes());
        // 훅의 출력은 대화에 섞여 들어간다.
        assert!(out.status.success() && out.stdout.is_empty(), "{}", stderr(&out));
    };
    hook(r#"{"hook_event_name":"UserPromptSubmit","prompt":"테스트를 고쳐 줘"}"#);
    assert_eq!(finish(wait).status.code(), Some(0));
    assert_eq!(server.prompts("a"), ["테스트를 고쳐 줘"]);
    hook("깨진 입력");
    assert_eq!(server.views()[0].status, PeerStatus::Busy);
}

/// Claude Code는 깨어날 때와 백그라운드 작업이 끝날 때도 `UserPromptSubmit`을 부른다.
#[test]
fn only_what_the_user_typed_is_recorded_as_a_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
    let claude = Pane::new(&server, "a", "claude");
    let wait = claude.attach();
    let hook = |prompt: &str| {
        let input = serde_json::json!({ "prompt": prompt }).to_string();
        assert!(claude.run(&["prompt"], input.as_bytes()).status.success());
    };
    hook(
        "<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>\n\
         <system-reminder>\nStop hook blocking error from command \"SessionStart:startup\": \
         [sshub] 메시지 #1 — 보낸 이: codex-1\n---\n안녕!\n</system-reminder>",
    );
    assert_eq!(finish(wait).status.code(), Some(0), "깨어난 것도 바쁜 것이다");
    hook("<cross-session-message from=\"x\">다른 세션</cross-session-message>");
    assert!(server.prompts("a").is_empty(), "{:?}", server.prompts("a"));

    hook("<div>가 왜 안 닫혀?");
    hook("이 로그 봐 줘\n<pasted_content id=\"69a0\">\n<task-notification>\n오류\n</pasted_content id=\"69a0\">\n고쳐 줘");
    assert_eq!(
        server.prompts("a"),
        ["<div>가 왜 안 닫혀?", "이 로그 봐 줘\n<task-notification>\n오류\n고쳐 줘"]
    );
}
