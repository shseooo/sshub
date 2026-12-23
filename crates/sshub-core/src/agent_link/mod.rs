//! 에이전트 연계 (docs/DESIGN-agent-link.md) — 분할 pane의 코딩 에이전트끼리
//! 메시지를 주고받게 하는 중계기.
//!
//! - `protocol`: 와이어 형식, 크기 제한, 본문 정리와 표시 틀
//! - `hub`: 신원·연결·메시지함·예산·전달 상태. I/O가 없는 순수 상태 기계
//! - `adapters`: 에이전트에 싣는 훅·확장 파일과 실행 인자
//! - `server`: Unix 소켓과 스레드. 정책은 모두 `hub`에 맡긴다

pub mod adapters;
pub mod hub;
pub mod protocol;
pub mod server;

pub use hub::{LinkView, PaneView, Record, RecordState, Task, TaskState, LINK_BUDGET};
pub use protocol::{AgentKind, Op, PeerInfo, PeerStatus, Reply, Request, ServerMessage};
pub use server::AgentLinkServer;

/// 메시지 기록에 보여 줄 로컬 시각 `HH:MM`. 기록은 이번 실행 것뿐이라 날짜는 뺀다.
pub fn format_clock(at: std::time::SystemTime) -> String {
    let local: chrono::DateTime<chrono::Local> = at.into();
    local.format("%H:%M").to_string()
}

/// pane에 신원을 주는 환경 변수. 로컬 pane에만 넣는다.
pub const ENV_SOCK: &str = "SSHUB_AGENT_SOCK";
pub const ENV_TOKEN: &str = "SSHUB_AGENT_TOKEN";
pub const ENV_CTL: &str = "SSHUB_CTL";
