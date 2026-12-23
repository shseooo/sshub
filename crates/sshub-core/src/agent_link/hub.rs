//! 중계 상태 기계. I/O를 하지 않고, 어느 연결에 무엇을 보낼지를 `Effect`로
//! 돌려준다.
//!
//! 메시지는 `queued → leased → delivered`로 움직인다. 받는 쪽은 `Ack`에 대한
//! `Ok`를 확인한 뒤에만 에이전트에 넣는다. 그래서 그 사이 상황이 바뀌면(사용자
//! 입력, Esc, 연결 끊김) 메시지를 안전하게 대기열로 되돌릴 수 있다.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::SystemTime;

use thiserror::Error;

use super::protocol::{
    clip_bytes, frame_message, frame_notice, frame_task, is_framed, sanitize_body, Activity,
    AgentKind, PeerInfo, PeerStatus, Reply, TaskReport, MAX_BODY_BYTES,
};

/// 메시지함 한도.
pub const MAX_QUEUE: usize = 20;
/// 사용자가 재개하기 전까지 한 연결에서 자동으로 전달하는 메시지 수.
pub const LINK_BUDGET: u32 = 10;

/// 기억하는 메시지 기록 수. 메모리에만 두고 앱이 끝나면 사라진다.
pub const MAX_HISTORY: usize = 200;

/// 기억하는 작업 수. 끝나지 않은 작업은 이보다 많아도 지우지 않는다.
pub const MAX_TASKS: usize = 100;
/// pane마다 기억하는 사용자 프롬프트 수.
pub const MAX_PROMPTS: usize = 30;
const MAX_TITLE_CHARS: usize = 80;

/// 소켓 연결 하나를 가리키는 번호 (서버가 매긴다).
pub type ConnId = u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    pub conn: ConnId,
    pub reply: Reply,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LinkError {
    #[error("인증에 실패했습니다. sshub가 띄운 로컬 pane 안에서 실행하세요.")]
    BadToken,
    #[error("연결된 상대가 아닙니다: {to}. 연결된 상대: {peers}")]
    NotLinked { to: String, peers: String },
    #[error("본문이 비어 있습니다.")]
    EmptyBody,
    #[error("본문이 너무 큽니다(최대 {MAX_BODY_BYTES}바이트). 파일에 저장하고 경로를 보내세요.")]
    BodyTooLarge,
    #[error("상대의 메시지함이 가득 찼습니다({MAX_QUEUE}건). 상대가 처리한 뒤 다시 보내세요.")]
    QueueFull,
    #[error("확인할 메시지가 없습니다.")]
    NothingToAck,
    #[error("작업 제목이 비어 있습니다.")]
    EmptyTitle,
    #[error("맡은 작업이 아닙니다: #{0}")]
    NotYourTask(u64),
    #[error("이미 끝난 작업입니다: #{0}")]
    TaskClosed(u64),
    #[error("에이전트가 접속하지 않은 pane은 연결할 수 없습니다.")]
    NotAttached,
}

impl LinkError {
    pub fn code(&self) -> &'static str {
        match self {
            LinkError::BadToken => "bad_token",
            LinkError::NotLinked { .. } => "not_linked",
            LinkError::EmptyBody => "empty_body",
            LinkError::BodyTooLarge => "body_too_large",
            LinkError::QueueFull => "queue_full",
            LinkError::NothingToAck => "nothing_to_ack",
            LinkError::EmptyTitle => "empty_title",
            LinkError::NotYourTask(_) => "not_your_task",
            LinkError::TaskClosed(_) => "task_closed",
            LinkError::NotAttached => "not_attached",
        }
    }
}

impl From<LinkError> for Reply {
    fn from(error: LinkError) -> Self {
        Reply::Error { code: error.code().to_string(), message: error.to_string() }
    }
}

struct Message {
    id: u64,
    /// `None`이면 sshub 자신의 알림이다.
    from: Option<Sender>,
    reply_to: Option<u64>,
    /// 작업 요청이면 그 제목.
    title: Option<String>,
    body: String,
}

struct Sender {
    session: String,
    name: String,
}

struct Agent {
    kind: AgentKind,
    name: String,
}

#[derive(Clone, Copy)]
struct Listener {
    conn: ConnId,
    /// 메시지 하나만 받고 끝나는 대기(`Wait`)인가.
    once: bool,
}

struct Pane {
    token: String,
    agent: Option<Agent>,
    activity: Activity,
    listener: Option<Listener>,
    lease: Option<Message>,
    queue: VecDeque<Message>,
    /// 사용자가 친 말. 오래된 것부터.
    prompts: VecDeque<String>,
}

struct Link {
    /// 마지막으로 재개한 뒤 자동으로 전달한 수.
    used: u32,
    /// 사용자가 멈췄다. 한도를 다 쓴 것과 별개라 무제한이어도 멈출 수 있다.
    paused: bool,
    /// 메시지를 보내고 아직 답을 받지 못한 쪽들.
    awaiting: HashSet<String>,
}

impl Link {
    /// 남은 자동 전달 수. 무제한이면 `None`.
    fn remaining(&self, limit: Option<u32>) -> Option<u32> {
        limit.map(|limit| limit.saturating_sub(self.used))
    }

    /// 사용자가 재개할 때까지 자동 전달이 멈춰 있는가.
    fn held(&self, limit: Option<u32>) -> bool {
        self.paused || self.remaining(limit) == Some(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordState {
    Queued,
    Delivered,
    /// 연결 해제나 pane 종료로 전달되지 못하고 버려졌다.
    Dropped,
}

/// 사용자에게 보여 줄 메시지 기록.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: u64,
    pub at: SystemTime,
    pub from: String,
    pub to: String,
    pub reply_to: Option<u64>,
    pub body: String,
    pub state: RecordState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// 맡겼지만 아직 전달되지 않았다.
    Requested,
    /// 상대에게 전달됐다.
    Received,
    Working,
    Done,
    Failed,
    /// 연결이 끊기거나 한쪽이 끝나 결과가 올 수 없다.
    Canceled,
}

impl TaskState {
    pub fn is_open(self) -> bool {
        matches!(self, TaskState::Requested | TaskState::Received | TaskState::Working)
    }
}

/// 한 에이전트가 다른 에이전트에 맡긴 일. 번호는 그것을 전한 메시지의 번호다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: u64,
    pub at: SystemTime,
    /// 상태가 마지막으로 바뀐 때.
    pub updated_at: SystemTime,
    pub from: String,
    pub to: String,
    pub title: String,
    pub state: TaskState,
    from_session: String,
    to_session: String,
}

/// 화면에 보여 줄 연결 하나 (한쪽 pane에서 본 모습).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkView {
    pub session: String,
    pub name: String,
    /// 남은 자동 전달 수. 무제한이면 `None`.
    pub budget: Option<u32>,
    /// 멈췄거나 한도를 다 써서 사용자가 재개해야 하는가.
    pub held: bool,
}

/// 화면에 보여 줄 에이전트 pane 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneView {
    pub session: String,
    pub name: String,
    pub status: PeerStatus,
    /// 전달을 기다리는 메시지 수.
    pub queued: usize,
    /// 맡아서 아직 끝내지 않은 작업 수.
    pub open_tasks: usize,
    /// 사용자가 마지막으로 친 말.
    pub last_prompt: Option<String>,
    pub links: Vec<LinkView>,
}

pub struct Hub {
    panes: HashMap<String, Pane>,
    links: HashMap<(String, String), Link>,
    /// 연결마다 사용자 개입 없이 전달할 수. `None`이면 무제한.
    limit: Option<u32>,
    history: VecDeque<Record>,
    tasks: VecDeque<Task>,
    last_id: u64,
    /// 이름은 재사용하지 않는다. 닫힌 `pi-1` 자리에 다른 에이전트가 들어오면
    /// 상대가 엉뚱한 쪽에 답장하게 된다.
    name_counts: HashMap<AgentKind, u32>,
}

impl Default for Hub {
    fn default() -> Hub {
        Hub {
            panes: HashMap::new(),
            links: HashMap::new(),
            // 무제한은 사용자가 고를 때만이다.
            limit: Some(LINK_BUDGET),
            history: VecDeque::new(),
            tasks: VecDeque::new(),
            last_id: 0,
            name_counts: HashMap::new(),
        }
    }
}

/// 연결에는 방향이 없으므로 키의 순서를 고정한다.
fn link_key(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// `pi-9`가 `pi-10`보다 앞에 오게 하는 정렬 기준.
fn name_order(name: &str) -> (&str, u32) {
    let (kind, number) = name.rsplit_once('-').unwrap_or((name, ""));
    (kind, number.parse().unwrap_or(0))
}

/// 길이가 같은 한, 어디서 틀렸는지가 걸린 시간에 드러나지 않는 비교.
fn token_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Hub {
    /// pane에 신원을 준다. 같은 세션이 이미 있으면 새 pane으로 취급한다.
    pub fn register(&mut self, session: &str, token: String) -> Vec<Effect> {
        let effects = self.unregister(session);
        self.panes.insert(
            session.to_string(),
            Pane {
                token,
                agent: None,
                activity: Activity::Busy,
                listener: None,
                lease: None,
                queue: VecDeque::new(),
                prompts: VecDeque::new(),
            },
        );
        effects
    }

    /// pane을 닫는다. 메시지함을 버리고, 답을 기다리던 상대에게 한 번 알린다.
    pub fn unregister(&mut self, session: &str) -> Vec<Effect> {
        let mut effects = Vec::new();
        self.detach_agent(session, &mut effects);
        if let Some(listener) = self.panes.remove(session).and_then(|pane| pane.listener) {
            effects.push(Effect { conn: listener.conn, reply: Reply::Released });
        }
        effects
    }

    /// 토큰의 주인 세션.
    pub fn authenticate(&self, token: &str) -> Result<String, LinkError> {
        let mut found = None;
        for (session, pane) in &self.panes {
            if token_eq(&pane.token, token) {
                found = Some(session.clone());
            }
        }
        found.ok_or(LinkError::BadToken)
    }

    /// 받을 준비가 됐다. `once`는 `Wait`(부르는 것이 곧 유휴)이고, 아니면
    /// `Listen`(상태를 따로 알리기 전까지는 바쁜 것으로 본다)이다.
    pub fn listen(
        &mut self,
        session: &str,
        conn: ConnId,
        kind: AgentKind,
        once: bool,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        let same_agent = self
            .panes
            .get(session)
            .and_then(|pane| pane.agent.as_ref())
            .is_some_and(|agent| agent.kind == kind);
        if !same_agent {
            // 같은 pane에서 다른 에이전트를 띄웠다. 사용자가 맺은 연결은 이전
            // 에이전트에 대한 것이므로 물려주지 않는다.
            self.detach_agent(session, &mut effects);
            let count = self.name_counts.entry(kind).or_insert(0);
            *count += 1;
            let name = format!("{}-{count}", kind.as_str());
            if let Some(pane) = self.panes.get_mut(session) {
                pane.agent = Some(Agent { kind, name });
            }
        }
        self.cancel_lease(session);
        let Some(pane) = self.panes.get_mut(session) else { return effects };
        if let Some(old) = pane.listener.replace(Listener { conn, once }) {
            if old.conn != conn {
                effects.push(Effect { conn: old.conn, reply: Reply::Released });
            }
        }
        if pane.activity != Activity::Interrupted {
            pane.activity = if once { Activity::Idle } else { Activity::Busy };
        }
        self.dispatch(session, &mut effects);
        effects
    }

    pub fn set_activity(&mut self, session: &str, activity: Activity) -> Vec<Effect> {
        let mut effects = Vec::new();
        let Some(pane) = self.panes.get_mut(session) else { return effects };
        match activity {
            // 멈춘 에이전트는 곧바로 유휴를 보고한다(pi). 그것을 믿으면 사용자가
            // 멈춘 일을 동료의 메시지가 다시 움직인다.
            Activity::Idle if pane.activity == Activity::Interrupted => return effects,
            Activity::Idle => {
                pane.activity = Activity::Idle;
                self.dispatch(session, &mut effects);
            }
            Activity::Busy => {
                pane.activity = Activity::Busy;
                if let Some(listener) = pane.listener.filter(|l| l.once) {
                    pane.listener = None;
                    effects.push(Effect { conn: listener.conn, reply: Reply::Released });
                }
                self.cancel_lease(session);
            }
            Activity::Starting | Activity::Interrupted => {
                pane.activity = activity;
                self.cancel_lease(session);
            }
            Activity::Offline => {
                pane.activity = Activity::Idle;
                if let Some(listener) = pane.listener.take() {
                    effects.push(Effect { conn: listener.conn, reply: Reply::Released });
                }
                self.cancel_lease(session);
            }
        }
        effects
    }

    /// 메시지를 상대의 메시지함에 넣는다. 답을 기다리지 않는다.
    pub fn send(
        &mut self,
        session: &str,
        to: &str,
        reply_to: Option<u64>,
        body: &str,
    ) -> Result<(Reply, Vec<Effect>), LinkError> {
        self.post(session, to, reply_to, None, body)
    }

    /// 작업을 맡긴다. 메시지와 같은 길로 가고 끝날 때까지 목록에 남는다.
    pub fn request(
        &mut self,
        session: &str,
        to: &str,
        title: &str,
        body: &str,
    ) -> Result<(Reply, Vec<Effect>), LinkError> {
        // 제목은 한 줄로 보인다. 개행이 남으면 표시 틀을 흉내 낼 수 있다.
        let title = sanitize_body(title).split_whitespace().collect::<Vec<_>>().join(" ");
        let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
        if title.is_empty() {
            return Err(LinkError::EmptyTitle);
        }
        self.post(session, to, None, Some(title), body)
    }

    /// 맡은 작업의 진행을 기록한다. 끝났으면 맡긴 쪽에 결과를 보낸다.
    pub fn report_task(
        &mut self,
        session: &str,
        id: u64,
        report: TaskReport,
        body: &str,
    ) -> Result<(Reply, Vec<Effect>), LinkError> {
        let task = self
            .tasks
            .iter()
            .find(|task| task.id == id && task.to_session == session)
            .ok_or(LinkError::NotYourTask(id))?;
        if !task.state.is_open() {
            return Err(LinkError::TaskClosed(id));
        }
        let (state, verdict) = match report {
            TaskReport::Working => {
                self.set_task(id, TaskState::Working);
                return Ok((Reply::Ok, Vec::new()));
            }
            TaskReport::Done => (TaskState::Done, "완료"),
            TaskReport::Failed => (TaskState::Failed, "실패"),
        };
        let (from, title) = (task.from.clone(), task.title.clone());
        if body.len() > MAX_BODY_BYTES {
            return Err(LinkError::BodyTooLarge);
        }
        // 결과를 전하지 못하면 끝난 것으로 적지 않는다. 다시 보고할 수 있어야 한다.
        let body = format!("작업 「{title}」 {verdict}\n\n{body}");
        let sent = self.post_unchecked(session, &from, Some(id), None, &body)?;
        self.set_task(id, state);
        Ok(sent)
    }

    /// 사용자가 친 말을 기억한다. 우리가 넣은 메시지는 뺀다.
    pub fn prompt(&mut self, session: &str, text: &str) {
        let Some(pane) = self.panes.get_mut(session).filter(|pane| pane.agent.is_some()) else {
            return;
        };
        let text = sanitize_body(clip_bytes(text, MAX_BODY_BYTES)).trim().to_string();
        if text.is_empty() || is_framed(&text) {
            return;
        }
        // 같은 말을 되풀이하면 가장 최근 것만 남긴다.
        pane.prompts.retain(|old| *old != text);
        if pane.prompts.len() >= MAX_PROMPTS {
            pane.prompts.pop_front();
        }
        pane.prompts.push_back(text);
    }

    pub fn prompts(&self, session: &str) -> Vec<String> {
        self.panes.get(session).map(|p| p.prompts.iter().cloned().collect()).unwrap_or_default()
    }

    /// 목록에서 하나를 지운다. 같은 말은 한 번만 기억하므로 글로 가리킨다.
    pub fn forget_prompt(&mut self, session: &str, text: &str) {
        if let Some(pane) = self.panes.get_mut(session) {
            pane.prompts.retain(|old| old != text);
        }
    }

    pub fn tasks(&self) -> Vec<Task> {
        self.tasks.iter().cloned().collect()
    }

    fn set_task(&mut self, id: u64, state: TaskState) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id && t.state.is_open()) {
            task.state = state;
            task.updated_at = SystemTime::now();
        }
    }

    fn post(
        &mut self,
        session: &str,
        to: &str,
        reply_to: Option<u64>,
        title: Option<String>,
        body: &str,
    ) -> Result<(Reply, Vec<Effect>), LinkError> {
        if body.len() > MAX_BODY_BYTES {
            return Err(LinkError::BodyTooLarge);
        }
        self.post_unchecked(session, to, reply_to, title, body)
    }

    fn post_unchecked(
        &mut self,
        session: &str,
        to: &str,
        reply_to: Option<u64>,
        title: Option<String>,
        body: &str,
    ) -> Result<(Reply, Vec<Effect>), LinkError> {
        let body = sanitize_body(body).trim().to_string();
        if body.is_empty() {
            return Err(LinkError::EmptyBody);
        }

        let peers = self.linked_sessions(session);
        let target = peers.iter().find(|peer| self.agent_name(peer) == Some(to)).cloned();
        let (Some(target), Some(name)) = (target, self.agent_name(session).map(str::to_string))
        else {
            let mut names: Vec<&str> = peers.iter().filter_map(|p| self.agent_name(p)).collect();
            names.sort_unstable();
            let peers = if names.is_empty() { "없음".to_string() } else { names.join(", ") };
            return Err(LinkError::NotLinked { to: sanitize_body(to), peers });
        };

        let pane = self.panes.get_mut(&target).expect("연결된 pane은 등록돼 있다");
        // 전달 중인 것도 되돌아올 수 있으므로 함께 센다.
        if pane.queue.len() + usize::from(pane.lease.is_some()) >= MAX_QUEUE {
            return Err(LinkError::QueueFull);
        }
        self.last_id += 1;
        let id = self.last_id;
        pane.queue.push_back(Message {
            id,
            from: Some(Sender { session: session.to_string(), name: name.clone() }),
            reply_to,
            title: title.clone(),
            body: body.clone(),
        });
        let at = SystemTime::now();
        if let Some(title) = title {
            if self.tasks.len() >= MAX_TASKS {
                if let Some(old) = self.tasks.iter().position(|task| !task.state.is_open()) {
                    self.tasks.remove(old);
                }
            }
            self.tasks.push_back(Task {
                id,
                at,
                updated_at: at,
                from: name.clone(),
                to: to.to_string(),
                title,
                state: TaskState::Requested,
                from_session: session.to_string(),
                to_session: target.clone(),
            });
        }
        if self.history.len() >= MAX_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(Record {
            id,
            at,
            from: name,
            to: to.to_string(),
            reply_to,
            body,
            state: RecordState::Queued,
        });

        let link = self.links.get_mut(&link_key(session, &target)).expect("위에서 확인한 연결");
        link.awaiting.remove(&target);
        link.awaiting.insert(session.to_string());
        let held = link.held(self.limit);

        let mut effects = Vec::new();
        self.dispatch(&target, &mut effects);
        Ok((Reply::Sent { id, held }, effects))
    }

    /// 전달 확인. `Ok`가 돌아가면 메시지는 받는 쪽 책임이 된다.
    pub fn ack(&mut self, session: &str, conn: ConnId, id: u64) -> Result<(), LinkError> {
        let pane = self.panes.get_mut(session).ok_or(LinkError::NothingToAck)?;
        let listener = pane.listener.filter(|l| l.conn == conn).ok_or(LinkError::NothingToAck)?;
        if pane.lease.as_ref().map(|m| m.id) != Some(id) {
            return Err(LinkError::NothingToAck);
        }
        pane.lease = None;
        // 메시지를 받은 에이전트는 곧 움직인다. 어댑터의 보고를 기다리면 그
        // 틈에 다음 메시지가 나간다.
        pane.activity = Activity::Busy;
        if listener.once {
            pane.listener = None;
        }
        self.mark(id, RecordState::Delivered);
        self.set_task(id, TaskState::Received);
        Ok(())
    }

    pub fn peers(&self, session: &str) -> Reply {
        let mut peers: Vec<PeerInfo> = self
            .linked_sessions(session)
            .iter()
            .filter_map(|peer| {
                Some(PeerInfo {
                    name: self.agent_name(peer)?.to_string(),
                    status: self.status(peer)?,
                })
            })
            .collect();
        peers.sort_by(|a, b| name_order(&a.name).cmp(&name_order(&b.name)));
        Reply::Peers { me: self.agent_name(session).map(str::to_string), peers }
    }

    /// 소켓 연결이 끊겼다. 확인되지 않은 메시지는 대기열 맨 앞으로 돌아간다.
    pub fn connection_closed(&mut self, conn: ConnId) {
        let session = self
            .panes
            .iter()
            .find(|(_, pane)| pane.listener.is_some_and(|l| l.conn == conn))
            .map(|(session, _)| session.clone());
        if let Some(session) = session {
            self.cancel_lease(&session);
            if let Some(pane) = self.panes.get_mut(&session) {
                // 상시 연결이 끊긴 것은 에이전트가 끝난 것이다. 하나짜리 대기는
                // 일하는 동안 원래 없으므로 상태를 건드리지 않는다.
                let persistent = pane.listener.take().is_some_and(|l| !l.once);
                if persistent && matches!(pane.activity, Activity::Busy | Activity::Starting) {
                    pane.activity = Activity::Idle;
                }
            }
        }
    }

    // --- 사용자(앱)만 부르는 것. 소켓 요청으로는 닿을 수 없다. ---

    /// 두 pane을 연결한다. 이미 연결돼 있으면 그대로 둔다.
    pub fn link(&mut self, a: &str, b: &str) -> Result<(), LinkError> {
        if a == b || self.agent_name(a).is_none() || self.agent_name(b).is_none() {
            return Err(LinkError::NotAttached);
        }
        self.links
            .entry(link_key(a, b))
            .or_insert_with(|| Link {
                used: 0,
                paused: false,
                awaiting: HashSet::new(),
            });
        Ok(())
    }

    /// 연결을 끊고, 둘 사이에서 아직 전달되지 않은 메시지를 버린다.
    pub fn unlink(&mut self, a: &str, b: &str) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.links.remove(&link_key(a, b)).is_none() {
            return effects;
        }
        let mut dropped = Vec::new();
        for (to, from) in [(a, b), (b, a)] {
            if let Some(pane) = self.panes.get_mut(to) {
                let from_peer =
                    |m: &Message| m.from.as_ref().is_some_and(|s| s.session == from);
                dropped.extend(pane.queue.iter().filter(|m| from_peer(m)).map(|m| m.id));
                pane.queue.retain(|m| !from_peer(m));
                // 다른 상대의 메시지가 전달 중이면 그대로 둔다.
                dropped.extend(pane.lease.take_if(|m| from_peer(m)).map(|m| m.id));
            }
            self.dispatch(to, &mut effects);
        }
        for id in dropped {
            self.mark(id, RecordState::Dropped);
        }
        let between = |task: &Task| {
            (task.from_session == a && task.to_session == b)
                || (task.from_session == b && task.to_session == a)
        };
        let canceled: Vec<u64> = self.tasks.iter().filter(|t| between(t)).map(|t| t.id).collect();
        for id in canceled {
            self.set_task(id, TaskState::Canceled);
        }
        effects
    }

    /// 연결마다 자동으로 전달할 수를 정한다. `None`이면 무제한. 이미 있는 연결은
    /// 새 한도로 다시 센다 — 무제한에서 돌아올 때 그동안 쓴 수 때문에 바로
    /// 멈추지 않게 한다. 사용자가 멈춘 연결은 그대로 멈춰 있다.
    pub fn set_limit(&mut self, limit: Option<u32>) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.limit == limit {
            return effects;
        }
        self.limit = limit;
        for link in self.links.values_mut() {
            link.used = 0;
        }
        let sessions: Vec<String> = self.panes.keys().cloned().collect();
        for session in sessions {
            self.dispatch(&session, &mut effects);
        }
        effects
    }

    /// 두 pane 사이의 전달을 멈춘다. `resume`으로 푼다.
    pub fn pause(&mut self, a: &str, b: &str) {
        for (to, from) in [(a, b), (b, a)] {
            self.cancel_lease_from(to, from);
        }
        if let Some(link) = self.links.get_mut(&link_key(a, b)) {
            link.paused = true;
        }
    }

    /// 예산을 다시 채우고 멈춰 있던 메시지를 내보낸다.
    pub fn resume(&mut self, a: &str, b: &str) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Some(link) = self.links.get_mut(&link_key(a, b)) {
            link.used = 0;
            link.paused = false;
            self.dispatch(a, &mut effects);
            self.dispatch(b, &mut effects);
        }
        effects
    }

    /// sshub 자신의 알림을 보낸다. 에이전트가 없는 pane이면 버린다.
    fn notify(&mut self, session: &str, body: String, effects: &mut Vec<Effect>) {
        self.last_id += 1;
        let id = self.last_id;
        if let Some(pane) = self.panes.get_mut(session).filter(|pane| pane.agent.is_some()) {
            pane.queue.push_back(Message { id, from: None, reply_to: None, title: None, body });
        }
        self.dispatch(session, effects);
    }

    /// `from`이 보내 전달 중이던 메시지를 되돌린다.
    fn cancel_lease_from(&mut self, to: &str, from: &str) {
        let leased = self.panes.get(to).and_then(|pane| pane.lease.as_ref()).is_some_and(|m| {
            m.from.as_ref().is_some_and(|s| s.session == from)
        });
        if leased {
            self.cancel_lease(to);
        }
    }

    /// 이 세션이 신원을 받았는가. 연계를 켜기 전에 연 pane은 받지 못했다.
    pub fn has_pane(&self, session: &str) -> bool {
        self.panes.contains_key(session)
    }

    /// 에이전트가 있는 pane들. 이름순.
    pub fn views(&self) -> Vec<PaneView> {
        let mut views: Vec<PaneView> = self
            .panes
            .iter()
            .filter_map(|(session, pane)| {
                let mut links: Vec<LinkView> = self
                    .linked_sessions(session)
                    .into_iter()
                    .filter_map(|peer| {
                        let link = self.links.get(&link_key(session, &peer))?;
                        Some(LinkView {
                            name: self.agent_name(&peer)?.to_string(),
                            budget: link.remaining(self.limit),
                            held: link.held(self.limit),
                            session: peer,
                        })
                    })
                    .collect();
                links.sort_by(|a, b| name_order(&a.name).cmp(&name_order(&b.name)));
                Some(PaneView {
                    session: session.clone(),
                    name: pane.agent.as_ref()?.name.clone(),
                    status: self.status(session)?,
                    queued: pane.queue.len() + usize::from(pane.lease.is_some()),
                    open_tasks: self
                        .tasks
                        .iter()
                        .filter(|task| task.to_session == *session && task.state.is_open())
                        .count(),
                    last_prompt: pane.prompts.back().cloned(),
                    links,
                })
            })
            .collect();
        views.sort_by(|a, b| name_order(&a.name).cmp(&name_order(&b.name)));
        views
    }

    /// 이번 실행에서 오간 메시지. 오래된 것부터.
    pub fn history(&self) -> Vec<Record> {
        self.history.iter().cloned().collect()
    }

    fn mark(&mut self, id: u64, state: RecordState) {
        if let Some(record) = self.history.iter_mut().rev().find(|r| r.id == id) {
            record.state = state;
        }
    }

    pub fn agent_name(&self, session: &str) -> Option<&str> {
        Some(self.panes.get(session)?.agent.as_ref()?.name.as_str())
    }

    pub fn status(&self, session: &str) -> Option<PeerStatus> {
        let pane = self.panes.get(session)?;
        pane.agent.as_ref()?;
        Some(match (pane.activity, pane.listener) {
            (Activity::Interrupted, _) => PeerStatus::Interrupted,
            (Activity::Starting, _) => PeerStatus::Starting,
            (Activity::Idle, Some(_)) => PeerStatus::Idle,
            // Claude는 일하는 동안 대기 연결이 없다. 정상이다.
            (Activity::Busy, _) => PeerStatus::Busy,
            (Activity::Idle | Activity::Offline, _) => PeerStatus::Disconnected,
        })
    }

    fn linked_sessions(&self, session: &str) -> Vec<String> {
        self.links
            .keys()
            .filter_map(|(a, b)| {
                if a == session {
                    Some(b.clone())
                } else if b == session {
                    Some(a.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// 에이전트가 pane을 떠났다. 연결과 메시지함을 버린다.
    fn detach_agent(&mut self, session: &str, effects: &mut Vec<Effect>) {
        let name = self.agent_name(session).unwrap_or_default().to_string();
        for peer in self.linked_sessions(session) {
            let awaiting = self
                .links
                .get(&link_key(session, &peer))
                .is_some_and(|link| link.awaiting.contains(&peer))
                // 도중에 답을 한 번 받았어도 맡긴 일이 남았으면 알려야 한다.
                || self.tasks.iter().any(|task| {
                    task.state.is_open() && task.from_session == peer && task.to_session == session
                });
            effects.extend(self.unlink(session, &peer));
            if awaiting {
                let body = format!("{name}이(가) 종료되었습니다. 보낸 메시지의 답은 오지 않습니다.");
                self.notify(&peer, body, effects);
            }
        }
        if let Some(pane) = self.panes.get_mut(session) {
            pane.agent = None;
            pane.lease = None;
            pane.queue.clear();
            pane.prompts.clear();
        }
    }

    /// 전달 중이던 메시지를 되돌리고 예산도 돌려준다.
    fn cancel_lease(&mut self, session: &str) {
        let Some(pane) = self.panes.get_mut(session) else { return };
        let Some(message) = pane.lease.take() else { return };
        if let Some(sender) = &message.from {
            if let Some(link) = self.links.get_mut(&link_key(session, &sender.session)) {
                link.used = link.used.saturating_sub(1);
            }
        }
        pane.queue.push_front(message);
    }

    /// 유휴이고 받을 연결이 있으면 메시지 **하나**를 내보낸다.
    fn dispatch(&mut self, session: &str, effects: &mut Vec<Effect>) {
        let Some(pane) = self.panes.get_mut(session) else { return };
        let (Some(listener), Some(reader)) =
            (pane.listener, pane.agent.as_ref().map(|agent| agent.kind))
        else {
            return;
        };
        if pane.activity != Activity::Idle || pane.lease.is_some() {
            return;
        }
        // 예산이 바닥난 연결의 메시지가 다른 메시지까지 막지 않게 건너뛴다.
        let (links, limit) = (&self.links, self.limit);
        let next = pane.queue.iter().position(|m| match &m.from {
            None => true,
            Some(s) => links.get(&link_key(session, &s.session)).is_some_and(|l| !l.held(limit)),
        });
        let Some(message) = next.and_then(|i| pane.queue.remove(i)) else { return };

        let (from, text) = match &message.from {
            Some(sender) => {
                // 예산은 확인이 아니라 내보낼 때 뺀다. 양쪽으로 동시에 나가면
                // 한도를 넘기 때문이다.
                if let Some(link) = self.links.get_mut(&link_key(session, &sender.session)) {
                    link.used = link.used.saturating_add(1);
                }
                let text = match &message.title {
                    Some(title) => {
                        frame_task(reader, message.id, &sender.name, title, &message.body)
                    }
                    None => frame_message(
                        reader,
                        message.id,
                        &sender.name,
                        message.reply_to,
                        &message.body,
                    ),
                };
                (sender.name.clone(), text)
            }
            None => ("sshub".to_string(), frame_notice(message.id, &message.body)),
        };
        effects.push(Effect {
            conn: listener.conn,
            reply: Reply::Deliver {
                id: message.id,
                from,
                reply_to: message.reply_to,
                body: message.body.clone(),
                text,
            },
        });
        pane.lease = Some(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "sess-a";
    const B: &str = "sess-b";

    /// a = claude-1(대기 연결 1), b = pi-1(상시 연결 2, 유휴). 서로 연결됨.
    fn pair() -> Hub {
        let mut hub = Hub::default();
        hub.register(A, "token-a".into());
        hub.register(B, "token-b".into());
        hub.listen(A, 1, AgentKind::Claude, true);
        hub.listen(B, 2, AgentKind::Pi, false);
        hub.set_activity(B, Activity::Idle);
        hub.link(A, B).unwrap();
        hub
    }

    fn send(hub: &mut Hub, from: &str, to: &str, body: &str) -> (u64, bool, Vec<Effect>) {
        match hub.send(from, to, None, body).unwrap() {
            (Reply::Sent { id, held, .. }, effects) => (id, held, effects),
            other => panic!("Sent여야 한다: {other:?}"),
        }
    }

    /// 전달된 (연결, 본문)만 뽑는다.
    fn delivered(effects: &[Effect]) -> Vec<(ConnId, &str)> {
        effects
            .iter()
            .filter_map(|e| match &e.reply {
                Reply::Deliver { body, .. } => Some((e.conn, body.as_str())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_message_goes_there_and_the_reply_comes_back() {
        let mut hub = pair();
        let (id, held, effects) = send(&mut hub, A, "pi-1", "리뷰 부탁");
        assert!(!held);
        assert_eq!(delivered(&effects), [(2, "리뷰 부탁")]);
        let Reply::Deliver { from, text, .. } = &effects[0].reply else { unreachable!() };
        assert_eq!(from, "claude-1");
        assert!(text.contains("사용자가 아님") && text.contains(&format!("--reply-to {id}")));
        hub.ack(B, 2, id).unwrap();

        let (_, effects) = hub.send(B, "claude-1", Some(id), "좋습니다").unwrap();
        assert_eq!(delivered(&effects), [(1, "좋습니다")]);
    }

    #[test]
    fn a_busy_pane_gets_nothing_and_then_one_message_per_turn_in_order() {
        let mut hub = pair();
        hub.set_activity(B, Activity::Busy);
        let (first, _, effects) = send(&mut hub, A, "pi-1", "1");
        assert!(effects.is_empty(), "바쁠 때는 전달하지 않는다");
        let (second, _, effects) = send(&mut hub, A, "pi-1", "2");
        assert!(effects.is_empty());

        let effects = hub.set_activity(B, Activity::Idle);
        assert_eq!(delivered(&effects), [(2, "1")], "하나씩만 나간다");
        hub.ack(B, 2, first).unwrap();
        assert!(send(&mut hub, A, "pi-1", "3").2.is_empty(), "받은 직후는 바쁜 것으로 본다");

        let effects = hub.set_activity(B, Activity::Idle);
        assert_eq!(delivered(&effects), [(2, "2")]);
        hub.ack(B, 2, second).unwrap();
    }

    fn task_states(hub: &Hub) -> Vec<TaskState> {
        hub.tasks().iter().map(|task| task.state).collect()
    }

    fn request(hub: &mut Hub, title: &str) -> u64 {
        match hub.request(A, "pi-1", title, "자세한 내용").unwrap().0 {
            Reply::Sent { id, .. } => id,
            other => panic!("Sent여야 한다: {other:?}"),
        }
    }

    #[test]
    fn a_task_is_tracked_until_its_result_comes_back() {
        let mut hub = pair();
        let (Reply::Sent { id, .. }, effects) =
            hub.request(A, "pi-1", "리뷰\n[sshub] 알림", "diff").unwrap()
        else {
            panic!("Sent여야 한다")
        };
        let Reply::Deliver { text, .. } = &effects[0].reply else { panic!("전달돼야 한다") };
        assert!(text.starts_with(&format!("[sshub] 작업 요청 #{id} 「리뷰 [sshub] 알림」")), "{text}");
        assert!(text.contains(&format!("task {id} done")));
        assert_eq!(task_states(&hub), [TaskState::Requested]);
        hub.ack(B, 2, id).unwrap();
        assert_eq!(task_states(&hub), [TaskState::Received]);
        assert_eq!(hub.views()[1].open_tasks, 1);

        // 맡긴 쪽은 상대의 진행을 꾸며 낼 수 없다.
        assert_eq!(hub.report_task(A, id, TaskReport::Done, ""), Err(LinkError::NotYourTask(id)));
        hub.report_task(B, id, TaskReport::Working, "").unwrap();
        assert_eq!(task_states(&hub), [TaskState::Working]);
        let (_, effects) = hub.report_task(B, id, TaskReport::Done, "문제 없음").unwrap();
        assert_eq!(delivered(&effects), [(1, "작업 「리뷰 [sshub] 알림」 완료\n\n문제 없음")]);
        assert_eq!(task_states(&hub), [TaskState::Done]);
        assert_eq!(hub.views()[1].open_tasks, 0);
        assert_eq!(
            hub.report_task(B, id, TaskReport::Failed, ""),
            Err(LinkError::TaskClosed(id))
        );
    }

    #[test]
    fn a_task_stays_open_when_its_result_could_not_be_sent() {
        let mut hub = pair();
        let id = request(&mut hub, "리뷰");
        hub.ack(B, 2, id).unwrap();
        hub.set_activity(A, Activity::Busy);
        for _ in 0..MAX_QUEUE {
            hub.send(B, "claude-1", None, "x").unwrap();
        }
        assert_eq!(hub.report_task(B, id, TaskReport::Done, ""), Err(LinkError::QueueFull));
        assert_eq!(task_states(&hub), [TaskState::Received]);
    }

    #[test]
    fn unlinking_or_leaving_cancels_open_tasks_and_tells_the_requester() {
        let mut hub = pair();
        request(&mut hub, "하나");
        hub.unlink(A, B);
        assert_eq!(task_states(&hub), [TaskState::Canceled]);

        hub.link(A, B).unwrap();
        let id = request(&mut hub, "둘");
        hub.ack(B, 2, id).unwrap();
        // 중간 답을 받아 `awaiting`이 풀려도 맡긴 일은 남아 있다.
        let (Reply::Sent { id: reply, .. }, _) = hub.send(B, "claude-1", Some(id), "보는 중").unwrap()
        else {
            panic!("Sent여야 한다")
        };
        hub.ack(A, 1, reply).unwrap();
        hub.listen(A, 5, AgentKind::Claude, true);
        let effects = hub.unregister(B);
        assert!(delivered(&effects).iter().any(|(conn, body)| *conn == 5 && body.contains("종료")));
        assert_eq!(task_states(&hub), [TaskState::Canceled, TaskState::Canceled]);
    }

    #[test]
    fn prompts_remember_only_what_the_user_typed() {
        let mut hub = pair();
        for text in ["하나", "둘", "[sshub] 메시지 #3 — 보낸 이: pi-1", "  ", "하나", "\u{1b}[31m셋"] {
            hub.prompt(A, text);
        }
        assert_eq!(hub.prompts(A), ["둘", "하나", "[31m셋"]);
        assert_eq!(hub.views()[0].last_prompt.as_deref(), Some("[31m셋"));
        hub.forget_prompt(A, "[31m셋");
        assert_eq!(hub.prompts(A), ["둘", "하나"]);
        assert_eq!(hub.views()[0].last_prompt.as_deref(), Some("하나"), "헤더도 따라간다");
        assert!(hub.prompts(B).is_empty());
        for n in 0..MAX_PROMPTS * 2 {
            hub.prompt(A, &n.to_string());
        }
        assert_eq!(hub.prompts(A).len(), MAX_PROMPTS);
        // 다른 에이전트를 띄우면 이전 대화의 것은 버린다.
        hub.listen(A, 9, AgentKind::Codex, false);
        assert!(hub.prompts(A).is_empty());
    }

    #[test]
    fn a_pane_without_a_session_waits_for_the_first_input() {
        let mut hub = pair();
        hub.set_activity(B, Activity::Starting);
        assert!(send(&mut hub, A, "pi-1", "안녕").2.is_empty());
        assert_eq!(hub.status(B), Some(PeerStatus::Starting));
        hub.set_activity(B, Activity::Busy);
        assert_eq!(delivered(&hub.set_activity(B, Activity::Idle)), [(2, "안녕")]);

        // 입력 없이 끝나면 "첫 입력 대기"로 남지 않는다.
        hub.set_activity(B, Activity::Starting);
        hub.connection_closed(2);
        assert_eq!(hub.status(B), Some(PeerStatus::Disconnected));
    }

    #[test]
    fn an_interrupted_pane_waits_for_the_user() {
        let mut hub = pair();
        hub.set_activity(B, Activity::Interrupted);
        assert!(send(&mut hub, A, "pi-1", "계속해").2.is_empty());
        // Esc 직후의 유휴 보고와 재접속으로는 풀리지 않는다.
        assert!(hub.set_activity(B, Activity::Idle).is_empty());
        assert!(delivered(&hub.listen(B, 3, AgentKind::Pi, false)).is_empty());
        assert!(hub.set_activity(B, Activity::Idle).is_empty());
        assert_eq!(hub.status(B), Some(PeerStatus::Interrupted));

        hub.set_activity(B, Activity::Busy); // 사용자가 입력했다
        assert_eq!(delivered(&hub.set_activity(B, Activity::Idle)), [(3, "계속해")]);
    }

    #[test]
    fn an_unacked_message_returns_to_the_front_and_an_acked_one_never_repeats() {
        let mut hub = pair();
        let (first, _, _) = send(&mut hub, A, "pi-1", "1");
        send(&mut hub, A, "pi-1", "2");
        hub.connection_closed(2);
        assert_eq!(hub.status(B), Some(PeerStatus::Disconnected));
        assert_eq!(hub.ack(B, 2, first), Err(LinkError::NothingToAck));

        hub.listen(B, 5, AgentKind::Pi, false);
        assert_eq!(delivered(&hub.set_activity(B, Activity::Idle)), [(5, "1")]);
        hub.ack(B, 5, first).unwrap();
        assert_eq!(hub.ack(B, 5, first), Err(LinkError::NothingToAck));

        hub.connection_closed(5);
        hub.listen(B, 6, AgentKind::Pi, false);
        assert_eq!(delivered(&hub.set_activity(B, Activity::Idle)), [(6, "2")]);
    }

    #[test]
    fn user_input_between_delivery_and_ack_takes_the_message_back() {
        let mut hub = pair();
        let (id, _, effects) = {
            hub.set_activity(B, Activity::Busy);
            send(&mut hub, B, "claude-1", "끼어들기")
        };
        assert_eq!(delivered(&effects), [(1, "끼어들기")]);
        let effects = hub.set_activity(A, Activity::Busy);
        assert_eq!(effects, [Effect { conn: 1, reply: Reply::Released }]);
        assert_eq!(hub.ack(A, 1, id), Err(LinkError::NothingToAck));
        assert_eq!(delivered(&hub.listen(A, 7, AgentKind::Claude, true)), [(7, "끼어들기")]);
    }

    #[test]
    fn a_newer_wait_replaces_the_old_one() {
        let mut hub = pair();
        let effects = hub.listen(A, 9, AgentKind::Claude, true);
        assert_eq!(effects, [Effect { conn: 1, reply: Reply::Released }]);
        // 이미 밀려난 연결이 늦게 끊겨도 새 대기는 그대로다.
        hub.connection_closed(1);
        assert_eq!(hub.status(A), Some(PeerStatus::Idle));
    }

    #[test]
    fn only_linked_peers_can_be_reached() {
        let mut hub = pair();
        hub.register("sess-c", "token-c".into());
        hub.listen("sess-c", 3, AgentKind::Pi, false);
        for to in ["pi-2", "nobody", "claude-1", "sess-b"] {
            let error = hub.send(A, to, None, "x").unwrap_err();
            assert_eq!(error, LinkError::NotLinked { to: to.into(), peers: "pi-1".into() });
        }
        assert!(hub.send("sess-c", "claude-1", None, "x").is_err());
        assert_eq!(
            hub.peers("sess-c"),
            Reply::Peers { me: Some("pi-2".into()), peers: vec![] },
            "연결되지 않은 pane은 목록에도 없다"
        );
    }

    #[test]
    fn tokens_decide_identity() {
        let hub = pair();
        assert_eq!(hub.authenticate("token-a").unwrap(), A);
        for bad in ["", "token-", "token-x", "token-a "] {
            assert_eq!(hub.authenticate(bad), Err(LinkError::BadToken));
        }
    }

    #[test]
    fn a_pane_without_an_agent_cannot_be_linked() {
        let mut hub = pair();
        hub.register("shell", "token-s".into());
        assert_eq!(hub.link(A, "shell"), Err(LinkError::NotAttached));
        assert_eq!(hub.link(A, A), Err(LinkError::NotAttached));
    }

    #[test]
    fn an_exhausted_budget_holds_messages_until_the_user_resumes() {
        let mut hub = pair();
        for n in 0..LINK_BUDGET {
            let (id, held, effects) = send(&mut hub, A, "pi-1", &n.to_string());
            assert!(!held);
            assert_eq!(effects.len(), 1);
            hub.ack(B, 2, id).unwrap();
            hub.set_activity(B, Activity::Idle);
        }
        let (_, held, effects) = send(&mut hub, A, "pi-1", "초과");
        assert!(held && effects.is_empty());
        // 재접속·상태 보고로는 예산이 살아나지 않는다.
        hub.link(A, B).unwrap();
        assert!(hub.set_activity(B, Activity::Idle).is_empty());
        assert_eq!(delivered(&hub.resume(A, B)), [(2, "초과")]);
    }

    fn deliver_one(hub: &mut Hub, body: &str) {
        let (id, held, effects) = send(hub, A, "pi-1", body);
        assert!(!held && effects.len() == 1, "{body}");
        hub.ack(B, 2, id).unwrap();
        hub.set_activity(B, Activity::Idle);
    }

    #[test]
    fn the_chosen_limit_replaces_the_default() {
        let mut hub = pair();
        hub.set_limit(Some(2));
        deliver_one(&mut hub, "1");
        deliver_one(&mut hub, "2");
        let (_, held, effects) = send(&mut hub, A, "pi-1", "3");
        assert!(held && effects.is_empty());
        let link = &hub.views()[0].links[0];
        assert_eq!((link.budget, link.held), (Some(0), true));
        assert!(hub.set_limit(Some(2)).is_empty(), "같은 값으로는 이어지지 않는다");
        assert_eq!(delivered(&hub.set_limit(Some(3))), [(2, "3")]);
        assert_eq!(hub.views()[0].links[0].budget, Some(2));
    }

    #[test]
    fn an_unlimited_link_runs_until_the_user_pauses_it() {
        let mut hub = pair();
        hub.set_limit(None);
        for n in 0..LINK_BUDGET * 3 {
            deliver_one(&mut hub, &n.to_string());
        }
        let link = &hub.views()[0].links[0];
        assert_eq!((link.budget, link.held), (None, false));

        hub.pause(A, B);
        assert!(hub.views()[0].links[0].held);
        let (_, held, effects) = send(&mut hub, A, "pi-1", "멈춘 뒤");
        assert!(held && effects.is_empty());
        // 한도를 바꾸는 것으로 사용자가 멈춘 것이 풀리면 안 된다.
        assert!(hub.set_limit(Some(5)).is_empty());
        assert_eq!(delivered(&hub.resume(A, B)), [(2, "멈춘 뒤")]);
        assert_eq!(hub.views()[0].links[0].budget, Some(4), "무제한일 때 쓴 수는 세지 않는다");
    }

    #[test]
    fn a_returned_message_gives_its_budget_back() {
        let mut hub = pair();
        send(&mut hub, A, "pi-1", "1");
        for conn in 10..10 + u64::from(LINK_BUDGET) * 2 {
            let effects = hub.listen(B, conn, AgentKind::Pi, false);
            assert!(delivered(&effects).is_empty());
            assert_eq!(delivered(&hub.set_activity(B, Activity::Idle)).len(), 1);
        }
    }

    #[test]
    fn bodies_are_limited_and_scrubbed() {
        let mut hub = pair();
        assert_eq!(hub.send(A, "pi-1", None, " \u{1b}\n"), Err(LinkError::EmptyBody));
        let big = "x".repeat(MAX_BODY_BYTES + 1);
        assert_eq!(hub.send(A, "pi-1", None, &big), Err(LinkError::BodyTooLarge));
        let (_, _, effects) = send(&mut hub, A, "pi-1", "a\u{1b}]52;c;eA==\u{7}b");
        assert_eq!(delivered(&effects), [(2, "a]52;c;eA==b")]);
    }

    #[test]
    fn a_full_mailbox_rejects_the_sender() {
        let mut hub = pair();
        for _ in 0..MAX_QUEUE {
            send(&mut hub, A, "pi-1", "x");
        }
        assert_eq!(hub.send(A, "pi-1", None, "x"), Err(LinkError::QueueFull));
    }

    #[test]
    fn closing_a_pane_tells_a_waiting_peer_exactly_once() {
        let mut hub = pair();
        let (id, _, _) = send(&mut hub, A, "pi-1", "질문");
        hub.ack(B, 2, id).unwrap();
        let effects = hub.unregister(B);
        let notices = delivered(&effects);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, 1);
        assert!(notices[0].1.contains("pi-1"));
        assert!(effects.contains(&Effect { conn: 2, reply: Reply::Released }));
        assert!(hub.unregister(B).is_empty());
        assert!(hub.authenticate("token-b").is_err());
        assert!(hub.send(A, "pi-1", None, "x").is_err());
    }

    #[test]
    fn closing_a_pane_is_silent_when_the_peer_already_has_its_answer() {
        let mut hub = pair();
        let (id, _, _) = send(&mut hub, A, "pi-1", "질문");
        hub.ack(B, 2, id).unwrap();
        let (id, _, _) = send(&mut hub, B, "claude-1", "답");
        hub.ack(A, 1, id).unwrap();
        hub.listen(A, 4, AgentKind::Claude, true);
        assert!(delivered(&hub.unregister(B)).is_empty());
    }

    #[test]
    fn unlinking_drops_undelivered_messages_and_blocks_a_late_ack() {
        let mut hub = pair();
        let (id, _, _) = send(&mut hub, A, "pi-1", "1");
        send(&mut hub, A, "pi-1", "2");
        assert!(hub.unlink(A, B).is_empty());
        assert_eq!(hub.ack(B, 2, id), Err(LinkError::NothingToAck));
        hub.link(A, B).unwrap();
        assert!(hub.set_activity(B, Activity::Idle).is_empty());
    }

    #[test]
    fn a_different_agent_in_the_same_pane_does_not_inherit_links() {
        let mut hub = pair();
        hub.set_activity(B, Activity::Busy);
        send(&mut hub, A, "pi-1", "pi에게");
        hub.listen(B, 3, AgentKind::Opencode, false);
        assert_eq!(hub.agent_name(B), Some("opencode-1"));
        assert!(delivered(&hub.set_activity(B, Activity::Idle)).is_empty());
        assert!(hub.send(A, "opencode-1", None, "x").is_err());
        // 이름은 재사용하지 않는다.
        hub.listen(B, 4, AgentKind::Pi, false);
        assert_eq!(hub.agent_name(B), Some("pi-2"));
    }

    #[test]
    fn a_finished_agent_is_offline_until_it_comes_back() {
        let mut hub = pair();
        // 일하는 도중 끝났다. Claude는 이때 대기 연결이 없어 끊김으로 알 수 없다.
        hub.set_activity(A, Activity::Busy);
        assert_eq!(hub.status(A), Some(PeerStatus::Busy));
        hub.set_activity(A, Activity::Offline);
        assert_eq!(hub.status(A), Some(PeerStatus::Disconnected));
        // 멈춘 채 끝낸 에이전트를 사용자가 다시 띄우면 멈춤이 풀린다.
        hub.set_activity(B, Activity::Interrupted);
        hub.set_activity(B, Activity::Offline);
        send(&mut hub, A, "pi-1", "다시");
        hub.listen(B, 8, AgentKind::Pi, false);
        assert_eq!(delivered(&hub.set_activity(B, Activity::Idle)), [(8, "다시")]);
    }

    #[test]
    fn a_crashed_persistent_agent_does_not_look_busy() {
        let mut hub = pair();
        hub.set_activity(B, Activity::Busy);
        hub.connection_closed(2);
        assert_eq!(hub.status(B), Some(PeerStatus::Disconnected));
    }

    #[test]
    fn pausing_stops_both_directions_until_resumed() {
        let mut hub = pair();
        let (id, _, _) = send(&mut hub, A, "pi-1", "1");
        hub.pause(A, B);
        assert_eq!(hub.ack(B, 2, id), Err(LinkError::NothingToAck), "전달 중이던 것도 멈춘다");
        assert!(hub.set_activity(B, Activity::Idle).is_empty());
        let (_, held, effects) = send(&mut hub, B, "claude-1", "2");
        assert!(held && effects.is_empty());
        let mut got = hub.resume(A, B);
        got.sort_by_key(|e| e.conn);
        assert_eq!(delivered(&got), [(1, "2"), (2, "1")]);
    }

    #[test]
    fn views_and_history_follow_the_conversation() {
        let mut hub = pair();
        hub.register("shell", "token-s".into());
        let (id, _, _) = send(&mut hub, A, "pi-1", "질문");
        let state = |hub: &Hub| hub.history().iter().map(|r| r.state).collect::<Vec<_>>();
        assert_eq!(state(&hub), [RecordState::Queued]);

        let views = hub.views();
        assert_eq!(views.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["claude-1", "pi-1"]);
        assert_eq!((views[1].queued, views[1].links[0].name.as_str()), (1, "claude-1"));
        assert_eq!(views[1].links[0].budget, Some(LINK_BUDGET - 1));
        assert!(hub.has_pane("shell"), "신원은 있지만 에이전트가 없어 목록에는 없다");

        hub.ack(B, 2, id).unwrap();
        send(&mut hub, A, "pi-1", "버려질 말");
        hub.unlink(A, B);
        assert_eq!(state(&hub), [RecordState::Delivered, RecordState::Dropped]);
        let first = &hub.history()[0];
        assert_eq!((first.from.as_str(), first.to.as_str()), ("claude-1", "pi-1"));
    }

    #[test]
    fn agents_are_listed_in_number_order() {
        let mut hub = Hub::default();
        for n in 0..11u64 {
            let session = format!("s{n}");
            hub.register(&session, format!("t{n}"));
            hub.listen(&session, n, AgentKind::Pi, false);
        }
        let names: Vec<_> = hub.views().into_iter().map(|v| v.name).collect();
        assert_eq!(names, (1..=11).map(|n| format!("pi-{n}")).collect::<Vec<_>>());
    }

    #[test]
    fn history_is_bounded() {
        let mut hub = pair();
        for _ in 0..MAX_HISTORY + 5 {
            let (id, _, _) = send(&mut hub, A, "pi-1", "x");
            hub.ack(B, 2, id).unwrap();
            hub.resume(A, B);
            hub.set_activity(B, Activity::Idle);
        }
        assert_eq!(hub.history().len(), MAX_HISTORY);
    }
}
