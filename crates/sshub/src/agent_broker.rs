//! 앱 쪽 에이전트 중계기 (docs/DESIGN-agent-link.md §3) — 로컬 pane에 신원을
//! 주고, pane의 수명을 중계기에 알린다. 소켓과 정책은 `sshub_core::agent_link`.

use std::io;
use std::path::{Path, PathBuf};

use sshub_core::agent_link::adapters::Adapters;
use sshub_core::agent_link::server::ChangeSignal;
use sshub_core::agent_link::{AgentKind, AgentLinkServer, ENV_CTL, ENV_SOCK, ENV_TOKEN};
use gpui::App;
use sshub_core::AppPaths;
use sshub_splits::SessionId;

use crate::session_registry;
use crate::state::app_state;

pub struct AgentBroker {
    server: AgentLinkServer,
    ctl: PathBuf,
    adapters: Adapters,
}

impl AgentBroker {
    /// `ctl`은 `sshub-ctl`의 절대 경로다. 없으면 에이전트가 답장할 수 없으므로
    /// 반쯤 동작하는 상태로 두지 않고 시작하지 않는다.
    pub fn start(paths: &AppPaths, ctl: PathBuf, changed: ChangeSignal) -> io::Result<AgentBroker> {
        if !ctl.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("sshub-ctl이 없습니다: {}", ctl.display()),
            ));
        }
        let adapters = Adapters::install(&paths.app_data)?;
        let server = AgentLinkServer::start(&paths.app_data, changed)?;
        Ok(AgentBroker { server, ctl, adapters })
    }

    /// 실행 파일 옆의 `sshub-ctl` (번들에서는 `Contents/MacOS/`).
    pub fn bundled_ctl() -> io::Result<PathBuf> {
        let exe = std::env::current_exe()?;
        Ok(exe.parent().unwrap_or(Path::new("/")).join("sshub-ctl"))
    }

    /// pane을 등록하고 그 셸에 넣을 환경 변수를 돌려준다. 시작할 때마다 토큰이
    /// 바뀌므로 이전 셸에서 살아남은 프로세스는 더 이상 이 pane 행세를 못 한다.
    pub fn open_pane(&self, session: &SessionId) -> Vec<(String, String)> {
        let token = self.server.register(session.as_str());
        [
            (ENV_SOCK, self.server.socket_path().to_string_lossy().into_owned()),
            (ENV_TOKEN, token),
            (ENV_CTL, self.ctl.to_string_lossy().into_owned()),
        ]
        .map(|(key, value)| (key.to_string(), value))
        .into()
    }

    pub fn close_pane(&self, session: &SessionId) {
        self.server.unregister(session.as_str());
    }

    /// 이 pane에서 띄울 에이전트 명령줄에 어댑터를 싣는다. 신원이 없는 pane(연계를
    /// 켜기 전에 연 것)이면 그대로 둔다.
    pub fn launch_command(&self, session: &SessionId, agent: &str, command: String) -> String {
        AgentKind::parse(agent)
            .filter(|_| self.server.has_pane(session.as_str()))
            .map(|kind| self.adapters.launch_command(kind, &command))
            .unwrap_or(command)
    }

    pub fn server(&self) -> &AgentLinkServer {
        &self.server
    }
}

/// 설정에 맞춰 중계기를 켜거나 끈다. 켜도 이미 떠 있는 pane은 신원이 없어서
/// 새로 여는 pane부터 쓸 수 있다.
pub fn set_enabled(on: bool, paths: &AppPaths, cx: &mut App) -> io::Result<()> {
    let registry = session_registry::registry(cx);
    if !on {
        registry.update(cx, |registry, cx| registry.stop_agents(cx));
        return Ok(());
    }
    let ctl = AgentBroker::bundled_ctl()?;
    registry.update(cx, |registry, cx| registry.start_agents(paths, ctl, cx))?;
    apply_limit(cx);
    Ok(())
}

/// 설정의 자동 전달 건수를 중계기에 알린다. 꺼져 있으면 켤 때 적용된다.
pub fn apply_limit(cx: &mut App) {
    let limit = app_state(cx).read(cx).settings.agent_link_limit;
    if let Some(broker) = session_registry::registry(cx).read(cx).agent_broker() {
        broker.server().set_limit((limit > 0).then_some(limit));
    }
}

/// 물려받은 신원을 지운다. sshub를 sshub pane에서 띄우면(개발 실행) 바깥 pane의
/// 토큰이 SSH pane을 포함한 모든 자식에게 새어 나간다. 스레드를 만들기 전에
/// 불러야 한다.
pub fn scrub_inherited_env() {
    for name in [ENV_SOCK, ENV_TOKEN, ENV_CTL] {
        std::env::remove_var(name);
    }
}
