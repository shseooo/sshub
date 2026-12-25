//! 에이전트 연계 화면 — pane 배지, 연결 팝업, 메시지 기록 (docs/DESIGN-agent-link.md §8).
//!
//! `terminal_workspace`의 **자식 모듈**이라 부모 타입의 비공개 필드에 그대로
//! 접근한다. 상태의 원본은 중계기다. 여기서는 그때그때 읽어 그리기만 한다.

use std::collections::HashMap;

use gpui::{
    anchored, deferred, div, prelude::*, px, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Hsla, KeyDownEvent, MouseDownEvent, Pixels, Point, SharedString, ScrollHandle, Subscription, Window,
};
use sshub_core::agent_link::{
    format_clock, AgentLinkServer, LinkView, PaneView, PeerStatus, Record, RecordState, Task,
    TaskState,
};
use sshub_core::agent_sessions::title_line;
use sshub_splits::SessionId;

use super::TerminalWorkspace;
use crate::assets::SvgIcon;
use crate::i18n::{tr, tr_with, Lang, TrKey};
use crate::session_registry::SessionRegistry;
use crate::split_view::{element_id, AgentBadge, AgentLauncher};
use crate::theme::{theme, Theme};
use crate::ui::{icon_button, Button};

/// 기록에 보여 줄 본문 길이. 그 이상은 화면을 채우기만 한다.
const LOG_BODY_CHARS: usize = 4000;
/// 기록 패널에 보여 줄 끝난 작업 수. 끝나지 않은 것은 모두 보인다.
const CLOSED_TASKS: usize = 5;
/// 헤더에 넘길 프롬프트 길이. 실제로는 폭에 맞춰 잘린다.
const PROMPT_CHARS: usize = 160;

fn status_label(lang: Lang, status: PeerStatus) -> &'static str {
    tr(
        lang,
        match status {
            PeerStatus::Starting => TrKey::TermAgentStarting,
            PeerStatus::Idle => TrKey::TermAgentIdle,
            PeerStatus::Busy => TrKey::TermAgentBusy,
            PeerStatus::Interrupted => TrKey::TermAgentInterrupted,
            PeerStatus::Disconnected => TrKey::TermAgentDisconnected,
        },
    )
}

fn status_color(theme: &Theme, status: PeerStatus) -> Hsla {
    match status {
        PeerStatus::Idle => theme.success,
        PeerStatus::Busy => theme.accent,
        PeerStatus::Interrupted => theme.warning,
        PeerStatus::Starting | PeerStatus::Disconnected => theme.text_disabled,
    }
}

/// pane 헤더에 붙일 배지들.
pub(super) fn badges(
    registry: &Entity<SessionRegistry>,
    lang: Lang,
    theme: &Theme,
    cx: &App,
) -> HashMap<SessionId, AgentBadge> {
    let Some(broker) = registry.read(cx).agent_broker() else { return HashMap::new() };
    broker
        .server()
        .views()
        .into_iter()
        .map(|view| {
            let badge = AgentBadge {
                text: badge_text(lang, &view).into(),
                prompt: view.last_prompt.as_deref().map(|p| title_line(p, PROMPT_CHARS).into()),
                color: status_color(theme, view.status),
                running: view.status != PeerStatus::Disconnected,
                links: view.links.len(),
                held: view.links.iter().any(|link| link.held),
            };
            (SessionId::new(view.session), badge)
        })
        .collect()
}

fn badge_text(lang: Lang, view: &PaneView) -> String {
    let mut text = format!("{} · {}", view.name, status_label(lang, view.status));
    if view.queued > 0 {
        text.push_str(&format!(" · ✉ {}", view.queued));
    }
    if view.open_tasks > 0 {
        let n = view.open_tasks.to_string();
        text.push_str(&format!(" · {}", tr_with(lang, TrKey::TermAgentTasks, &[("n", &n)])));
    }
    text
}

/// pane 헤더의 시작 아이콘들.
pub(super) fn launchers(installed: &[(&'static str, &'static str)], lang: Lang) -> Vec<AgentLauncher> {
    installed
        .iter()
        .filter_map(|(id, name)| {
            Some(AgentLauncher {
                id,
                icon: SvgIcon::for_agent(id)?,
                tooltip: tr_with(lang, TrKey::TermAgentStart, &[("name", name)]).into(),
            })
        })
        .collect()
}

/// "에이전트 연결" — 메뉴 항목과 달리 줄임표가 없다.
pub(super) fn link_title(lang: Lang) -> &'static str {
    tr(lang, TrKey::TermAgentLink).trim_end_matches('…')
}

/// 연결 팝업의 내용. 왜 연결할 수 없는지도 알려 준다 — 팝업이 비거나
/// 안 뜨면 고장으로 보인다.
#[derive(Debug, PartialEq, Eq)]
enum LinkMenu {
    Off,
    OldPane,
    NoAgent,
    Agent { me: PaneView, linked: Vec<(LinkView, PeerStatus)>, others: Vec<PaneView> },
}

/// 연계는 켜져 있지만 켜기 전에 연 pane인가. 여기서 띄운 에이전트는 연결되지 않는다.
pub(super) fn opened_before_linking(server: Option<&AgentLinkServer>, session: &str) -> bool {
    server.is_some_and(|server| !server.has_pane(session))
}

/// 이 pane에 에이전트가 떠 있는가. 연계 없이 띄운 것은 알 수 없다.
pub(super) fn agent_running(server: Option<&AgentLinkServer>, session: &str) -> bool {
    server.is_some_and(|server| {
        server
            .views()
            .iter()
            .any(|view| view.session == session && view.status != PeerStatus::Disconnected)
    })
}

/// 기록 패널에 보여 줄 작업 — 끝나지 않은 것이 먼저, 그 안에서는 최신이 먼저.
fn visible_tasks(tasks: Vec<Task>) -> Vec<Task> {
    let (mut open, closed): (Vec<Task>, Vec<Task>) =
        tasks.into_iter().rev().partition(|task| task.state.is_open());
    open.extend(closed.into_iter().take(CLOSED_TASKS));
    open
}

fn link_menu(server: Option<&AgentLinkServer>, session: &str) -> LinkMenu {
    let Some(server) = server else { return LinkMenu::Off };
    if !server.has_pane(session) {
        return LinkMenu::OldPane;
    }
    let mut others = server.views();
    let Some(index) = others.iter().position(|view| view.session == session) else {
        return LinkMenu::NoAgent;
    };
    let me = others.remove(index);
    let mut linked = Vec::new();
    for link in &me.links {
        if let Some(peer) = others.iter().position(|view| view.session == link.session) {
            linked.push((link.clone(), others.remove(peer).status));
        }
    }
    others.retain(|view| view.status != PeerStatus::Disconnected);
    LinkMenu::Agent { me, linked, others }
}

impl TerminalWorkspace {
    /// 에이전트 연결 팝업 — pane 헤더의 연결 아이콘과 pane 메뉴에서 연다.
    pub fn open_agent_links(
        &mut self,
        session: SessionId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (registry, lang) = (self.registry.clone(), self.lang);
        let this = cx.entity().downgrade();
        let links = cx.new(|cx| AgentLinks {
            _changes: cx.observe(&registry, |_, _, cx| cx.notify()),
            registry,
            session,
            lang,
            position: at,
            connecting: None,
            reveal: None,
            scroll: ScrollHandle::new(),
            open_log: Box::new(move |window, cx| {
                this.update(cx, |this, cx| this.open_agent_log(window, cx)).ok();
            }),
            focus_handle: cx.focus_handle(),
        });
        self.agent_links_sub = Some(cx.subscribe_in(
            &links,
            window,
            |this: &mut Self, links, _: &DismissEvent, window, cx| {
                // 다른 pane의 아이콘을 누르면 새 팝업이 이미 자리를 차지했을 수 있다.
                if this.agent_links.as_ref() != Some(links) {
                    return;
                }
                this.agent_links = None;
                if this.agent_log.is_none() {
                    this.focus_active_pane(window, cx);
                }
                cx.notify();
            },
        ));
        window.focus(&links.read(cx).focus_handle);
        self.agent_links = Some(links);
        cx.notify();
    }

    pub fn open_agent_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_links = None;
        let (registry, lang) = (self.registry.clone(), self.lang);
        let log = cx.new(|cx| AgentLog::new(registry, lang, cx));
        self.agent_log_sub = Some(cx.subscribe_in(
            &log,
            window,
            |this: &mut Self, _, _: &DismissEvent, window, cx| this.close_agent_log(window, cx),
        ));
        window.focus(&log.read(cx).focus_handle);
        self.agent_log = Some(log);
        cx.notify();
    }

    pub(super) fn close_agent_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_log = None;
        self.focus_active_pane(window, cx);
        cx.notify();
    }

    /// 메시지 기록이 열려 있는가 (테스트용).
    pub fn agent_log_open(&self) -> bool {
        self.agent_log.is_some()
    }

    /// 연결 팝업이 열려 있는가 (테스트용).
    pub fn agent_links_open(&self) -> bool {
        self.agent_links.is_some()
    }

    /// 이 컴퓨터에 무엇이 설치됐는지와 무관하게 헤더를 시험하기 위한 것 (테스트용).
    pub fn set_installed_agents(&mut self, agents: Vec<(&'static str, &'static str)>) {
        self.installed_agents = agents;
    }
}

/// 이 pane의 에이전트와 다른 에이전트들의 연결을 한 곳에서 맺고 관리한다.
///
/// 상대마다 상자 하나를 두고, 이미 연결된 쪽과 아닌 쪽을 나눠 보인다. 버튼을 눌러도
/// 닫히지 않는다 — 여럿을 이어서 연결하는 일이 많다.
pub struct AgentLinks {
    registry: Entity<SessionRegistry>,
    session: SessionId,
    lang: Lang,
    position: Point<Pixels>,
    /// 연결하려고 눌러서 권한 안내를 보고 있는 상대의 세션.
    connecting: Option<String>,
    /// 방금 펼친 상대. 다음에 그릴 때 그 상자가 다 보이게 스크롤한다.
    reveal: Option<String>,
    scroll: ScrollHandle,
    open_log: Box<dyn Fn(&mut Window, &mut App)>,
    focus_handle: FocusHandle,
    _changes: Subscription,
}

impl EventEmitter<DismissEvent> for AgentLinks {}

impl AgentLinks {
    fn with_server(&self, cx: &App, action: impl FnOnce(&AgentLinkServer, &str)) {
        if let Some(broker) = self.registry.read(cx).agent_broker() {
            action(broker.server(), self.session.as_str());
        }
    }

    /// 상대 하나의 상자: 상태 점, 이름과 설명, 오른쪽에 버튼들.
    fn card(
        &self,
        name: &str,
        status: PeerStatus,
        note: Option<(String, Hsla)>,
        buttons: Vec<gpui::AnyElement>,
        t: &Theme,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(6.))
            .border_1()
            .border_color(t.border_subtle)
            .bg(t.surface)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_none().size(px(7.)).rounded_full().bg(status_color(t, status)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(t.text)
                                            .child(name.to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(t.text_muted)
                                            .child(status_label(self.lang, status)),
                                    ),
                            )
                            .children(note.map(|(text, color)| {
                                div().text_size(px(11.)).text_color(color).child(text)
                            })),
                    )
                    .children(buttons),
            )
    }

    fn linked_card(&self, link: LinkView, status: PeerStatus, t: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let lang = self.lang;
        let color = if link.held { t.warning } else { t.text_muted };
        let note = (link_note(lang, &link), color);
        let (icon, key, action): (_, _, LinkAction) = if link.held {
            (SvgIcon::Play, TrKey::AgentLogResume, AgentLinkServer::resume)
        } else {
            (SvgIcon::Pause, TrKey::AgentLogPause, AgentLinkServer::pause)
        };
        let button = |id: &str, icon, color, key, action: LinkAction, cx: &mut Context<Self>| {
            let (peer, name) = (link.session.clone(), link.name.clone());
            icon_button(element_id(id, &link.session), icon, color, tr(lang, key), t)
                .debug_selector(|| format!("{id}-{name}"))
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.with_server(cx, |server, me| action(server, me, &peer));
                }))
                .into_any_element()
        };
        let buttons = vec![
            button("agent-hold", icon, color, key, action, cx),
            button(
                "agent-unlink",
                SvgIcon::Unlink,
                t.text_muted,
                TrKey::TermAgentLinkDisconnect,
                AgentLinkServer::unlink,
                cx,
            ),
        ];
        self.card(&link.name, status, Some(note), buttons, t)
    }

    /// 연결하면 한 에이전트가 다른 에이전트의 권한을 빌릴 수 있다. 상자 안에서
    /// 그것을 알리고, 한 번 더 눌러야 맺는다.
    fn other_card(&self, me: &str, peer: PaneView, t: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let lang = self.lang;
        let session = peer.session.clone();
        let button = icon_button(
            element_id("agent-connect", &peer.session),
            SvgIcon::Link,
            t.text_muted,
            tr(lang, TrKey::TermAgentLinkConfirmAction),
            t,
        )
        .debug_selector(|| format!("agent-connect-{}", peer.name))
        .on_click(cx.listener(move |this, _, _window, cx| {
            let open = this.connecting.as_ref() == Some(&session);
            this.connecting = (!open).then(|| session.clone());
            this.reveal = this.connecting.clone();
            cx.notify();
        }))
        .into_any_element();

        let confirming = self.connecting.as_ref() == Some(&peer.session);
        let warning = tr_with(lang, TrKey::TermAgentLinkConfirm, &[("a", me), ("b", &peer.name)]);
        let session = peer.session.clone();
        self.card(&peer.name, peer.status, None, vec![button], t).when(confirming, |el| {
            el.child(div().text_size(px(11.)).text_color(t.text_muted).child(warning)).child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(6.))
                    .child(
                        Button::new("agent-link-cancel", tr(lang, TrKey::CommonCancel)).on_click(
                            cx.listener(|this, _, _window, cx| {
                                this.connecting = None;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        div().debug_selector(|| "agent-link-confirm".into()).child(
                            Button::new(
                                "agent-link-confirm",
                                tr(lang, TrKey::TermAgentLinkConfirmAction),
                            )
                            .primary()
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.connecting = None;
                                this.with_server(cx, |server, me| {
                                    // 보는 사이 한쪽이 끝났으면 맺을 상대가 없다.
                                    let _ = server.link(me, &session);
                                });
                                cx.notify();
                            })),
                        ),
                    ),
            )
        })
    }
}

impl Render for AgentLinks {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let lang = self.lang;
        let server = self.registry.read(cx).agent_broker().map(|broker| broker.server());
        let on = server.is_some();
        let menu = link_menu(server, self.session.as_str());

        let muted = |text: String| div().text_size(px(12.)).text_color(t.text_muted).child(text);
        let heading = |key, count: usize| {
            div()
                .pt(px(4.))
                .text_size(px(11.))
                .text_color(t.text_muted)
                .child(format!("{} {count}", tr(lang, key)))
        };
        let mut title = link_title(lang).to_string();
        let mut body: Vec<gpui::AnyElement> = Vec::new();
        let reveal = self.reveal.take();
        match menu {
            LinkMenu::Off => body.push(muted(tr(lang, TrKey::TermAgentLinkOff).into()).into_any_element()),
            LinkMenu::OldPane => {
                body.push(muted(tr(lang, TrKey::TermAgentLinkOldPane).into()).into_any_element())
            }
            LinkMenu::NoAgent => {
                body.push(muted(tr(lang, TrKey::TermAgentLinkNoAgent).into()).into_any_element())
            }
            LinkMenu::Agent { me, linked, others } => {
                title = format!("{title} — {}", me.name);
                body.push(heading(TrKey::TermAgentLinksLinked, linked.len()).into_any_element());
                if linked.is_empty() {
                    body.push(muted(tr(lang, TrKey::AgentLogNoLinks).into()).into_any_element());
                }
                for (link, status) in linked {
                    body.push(self.linked_card(link, status, &t, cx).into_any_element());
                }
                body.push(heading(TrKey::TermAgentLinksOthers, others.len()).into_any_element());
                if others.is_empty() {
                    body.push(muted(tr(lang, TrKey::TermAgentLinkNoPeers).into()).into_any_element());
                }
                for peer in others {
                    // 목록 끝의 상자를 펼치면 버튼이 보이는 곳 밖에 생긴다.
                    if reveal.as_ref() == Some(&peer.session) {
                        self.scroll.scroll_to_item(body.len());
                    }
                    body.push(self.other_card(&me.name, peer, &t, cx).into_any_element());
                }
            }
        }

        let popup = div()
            .id("agent-links")
            .debug_selector(|| "agent-links-popup".into())
            .track_focus(&self.focus_handle)
            .occlude()
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.emit(DismissEvent);
                }
            }))
            .on_mouse_down_out(cx.listener(|_, _: &MouseDownEvent, _window, cx| cx.emit(DismissEvent)))
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(px(340.))
            .p(px(12.))
            .rounded(px(8.))
            .border_1()
            .border_color(t.border)
            .bg(t.elevated)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div().flex_1().min_w(px(0.)).text_size(px(13.)).text_color(t.text).child(title),
                    )
                    .when(on, |el| {
                        el.child(
                            icon_button(
                                "agent-links-log",
                                SvgIcon::Messages,
                                t.text_muted,
                                tr(lang, TrKey::TermAgentLinkLog),
                                &t,
                            )
                            .debug_selector(|| "agent-links-log".into())
                            .on_click(cx.listener(|this, _, window, cx| (this.open_log)(window, cx))),
                        )
                    }),
            )
            .child(
                div()
                    .id("agent-links-body")
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .max_h(px(400.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    // 상자가 많으면 줄어들어 겹치지 않고 스크롤돼야 한다.
                    .children(body.into_iter().map(|row| div().flex_none().child(row))),
            );

        div().child(
            deferred(
                anchored().position(self.position).snap_to_window_with_margin(px(8.)).child(popup),
            )
            .with_priority(2),
        )
    }
}

/// 연결 하나(두 세션)에 하는 일.
type LinkAction = fn(&AgentLinkServer, &str, &str);

fn link_note(lang: Lang, link: &LinkView) -> String {
    match link.budget {
        _ if link.held => tr(lang, TrKey::AgentLogPaused).to_string(),
        Some(left) => tr_with(lang, TrKey::AgentLogBudget, &[("n", &left.to_string())]),
        None => tr(lang, TrKey::AgentLogUnlimited).to_string(),
    }
}

/// 연결 목록과 이번 실행에서 오간 메시지.
///
/// 에이전트 화면에는 받은 본문이 보이지 않을 수 있어서(Claude Code) 사용자가
/// 무엇이 오갔는지 확인할 유일한 곳이다.
pub struct AgentLog {
    registry: Entity<SessionRegistry>,
    lang: Lang,
    focus_handle: FocusHandle,
    _changes: Subscription,
}

impl EventEmitter<DismissEvent> for AgentLog {}

impl Focusable for AgentLog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AgentLog {
    fn new(registry: Entity<SessionRegistry>, lang: Lang, cx: &mut Context<Self>) -> Self {
        let changes = cx.observe(&registry, |_, _, cx| cx.notify());
        Self { registry, lang, focus_handle: cx.focus_handle(), _changes: changes }
    }

    fn render_link(&self, ix: usize, pane: &PaneView, link: &LinkView, t: &Theme) -> impl IntoElement {
        let (key, action): (_, LinkAction) = if link.held {
            (TrKey::AgentLogResume, AgentLinkServer::resume)
        } else {
            (TrKey::AgentLogPause, AgentLinkServer::pause)
        };
        let (registry, a, b) = (self.registry.clone(), pane.session.clone(), link.session.clone());
        let button = Button::new(("agent-link-action", ix), tr(self.lang, key));
        let button = if link.held { button.primary() } else { button };
        let button = button.on_click(move |_, _window, cx| {
            if let Some(broker) = registry.read(cx).agent_broker() {
                action(broker.server(), &a, &b);
            }
        });
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(13.))
                    .text_color(t.text)
                    .child(format!("{} ↔ {}", pane.name, link.name)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .text_color(if link.held { t.warning } else { t.text_muted })
                    .child(link_note(self.lang, link)),
            )
            .child(button)
    }

    fn render_task(&self, task: &Task, t: &Theme) -> impl IntoElement {
        let (state, color) = match task.state {
            TaskState::Requested => (TrKey::AgentTaskRequested, t.text_muted),
            TaskState::Received => (TrKey::AgentTaskReceived, t.text_muted),
            TaskState::Working => (TrKey::AgentTaskWorking, t.accent),
            TaskState::Done => (TrKey::AgentTaskDone, t.success),
            TaskState::Failed => (TrKey::AgentTaskFailed, t.danger),
            TaskState::Canceled => (TrKey::AgentTaskCanceled, t.warning),
        };
        let mut time = format_clock(task.at);
        if !task.state.is_open() {
            time = format!("{time} – {}", format_clock(task.updated_at));
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .py(px(3.))
            .text_size(px(11.))
            .text_color(t.text_muted)
            .child(
                div()
                    .flex_none()
                    .w(px(64.))
                    .text_color(color)
                    .child(tr(self.lang, state)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(13.))
                    .text_color(t.text)
                    .child(format!("#{} {}", task.id, task.title)),
            )
            .child(div().flex_none().child(format!("{} → {}", task.from, task.to)))
            .child(div().flex_none().child(time))
    }

    fn render_record(&self, record: &Record, t: &Theme) -> impl IntoElement {
        let (state, color) = match record.state {
            RecordState::Queued => (TrKey::AgentLogQueued, t.text_muted),
            RecordState::Delivered => (TrKey::AgentLogDelivered, t.text_disabled),
            RecordState::Dropped => (TrKey::AgentLogDropped, t.danger),
        };
        let reply = record.reply_to.map(|id| format!(" ↩ #{id}")).unwrap_or_default();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .py(px(8.))
            .border_t_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child(format_clock(record.at))
                    .child(format!("#{}{reply}  {} → {}", record.id, record.from, record.to))
                    .child(div().text_color(color).child(tr(self.lang, state))),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(13.))
                    .text_color(t.text)
                    .child(clip(&record.body, LOG_BODY_CHARS)),
            )
    }
}

fn clip(text: &str, max_chars: usize) -> SharedString {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]).into(),
        None => text.to_string().into(),
    }
}

impl Render for AgentLog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let lang = self.lang;
        let (views, history, tasks) = match self.registry.read(cx).agent_broker() {
            Some(broker) => {
                (broker.server().views(), broker.server().history(), broker.server().tasks())
            }
            None => (Vec::new(), Vec::new(), Vec::new()),
        };
        let tasks: Vec<_> =
            visible_tasks(tasks).iter().map(|task| self.render_task(task, &t)).collect();
        let heading = |key| {
            div().pt(px(10.)).pb(px(4.)).text_size(px(11.)).text_color(t.text_muted).child(tr(lang, key))
        };
        // 연결은 양쪽 pane에서 한 번씩 보인다 — 한 번만 그린다.
        let links: Vec<_> = views
            .iter()
            .flat_map(|pane| pane.links.iter().map(move |link| (pane, link)))
            .filter(|(pane, link)| pane.session < link.session)
            .enumerate()
            .map(|(ix, (pane, link))| self.render_link(ix, pane, link, &t).into_any_element())
            .collect();
        // 최신이 위. 열자마자 방금 오간 말이 보여야 한다.
        let records: Vec<_> = history.iter().rev().map(|r| self.render_record(r, &t)).collect();
        let muted = |key| div().text_size(px(12.)).text_color(t.text_muted).child(tr(lang, key));

        div()
            .track_focus(&self.focus_handle)
            .occlude()
            // 오버레이의 배경 클릭으로 새어 나가 닫히지 않게 삼킨다.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.emit(DismissEvent);
                }
            }))
            .flex()
            .flex_col()
            .gap(px(12.))
            .w(px(620.))
            .max_w_full()
            .h(px(520.))
            .max_h_full()
            .p(px(20.))
            .rounded(px(10.))
            .border_1()
            .border_color(t.border)
            .bg(t.elevated)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(15.))
                            .text_color(t.text)
                            .child(tr(lang, TrKey::AgentLogTitle)),
                    )
                    .child(
                        Button::new("agent-log-close", tr(lang, TrKey::AgentLogClose))
                            .on_click(cx.listener(|_, _, _window, cx| cx.emit(DismissEvent))),
                    ),
            )
            .child(muted(TrKey::AgentLogDesc))
            .child(
                div()
                    // 연결과 작업이 많아도 메시지까지 내려가 볼 수 있게 함께 스크롤한다.
                    .id("agent-log-records")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .when(links.is_empty(), |el| el.child(muted(TrKey::AgentLogNoLinks)))
                    .children(links.into_iter().map(|link| div().pb(px(6.)).child(link)))
                    .when(!tasks.is_empty(), |el| {
                        el.child(heading(TrKey::AgentLogTasks))
                            .children(tasks)
                            .child(heading(TrKey::AgentLogMessages))
                    })
                    .when(records.is_empty(), |el| el.child(muted(TrKey::AgentLogEmpty)))
                    .children(records),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    fn attach(server: &AgentLinkServer, session: &str, agent: &str) -> BufReader<UnixStream> {
        let token = server.register(session);
        let mut stream = BufReader::new(UnixStream::connect(server.socket_path()).unwrap());
        let request = format!(r#"{{"v":1,"op":"wait","token":"{token}","agent":"{agent}"}}"#);
        writeln!(stream.get_mut(), "{request}").unwrap();
        stream.read_line(&mut String::new()).unwrap();
        stream
    }

    #[test]
    fn the_link_menu_explains_why_there_is_nothing_to_link() {
        assert_eq!(link_menu(None, "a"), LinkMenu::Off);
        let dir = tempfile::tempdir().unwrap();
        let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
        assert_eq!(link_menu(Some(&server), "a"), LinkMenu::OldPane);
        assert!(opened_before_linking(Some(&server), "a"));
        assert!(!opened_before_linking(None, "a"), "연계를 안 쓰면 알릴 것이 없다");
        server.register("a");
        assert_eq!(link_menu(Some(&server), "a"), LinkMenu::NoAgent);
        assert!(!opened_before_linking(Some(&server), "a"));
    }

    #[test]
    fn the_link_menu_separates_linked_agents_from_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
        let _a = attach(&server, "a", "claude");
        let _b = attach(&server, "b", "pi");
        let _c = attach(&server, "c", "pi");
        server.link("a", "b").unwrap();
        let LinkMenu::Agent { me, linked, others } = link_menu(Some(&server), "a") else {
            panic!("에이전트가 있는 pane이다");
        };
        assert_eq!(me.name, "claude-1");
        assert_eq!(linked.iter().map(|(l, _)| l.name.as_str()).collect::<Vec<_>>(), ["pi-1"]);
        assert_eq!(others.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["pi-2"]);
    }

    #[test]
    fn badges_show_waiting_messages_only_when_there_are_any() {
        let mut view = PaneView {
            session: "a".into(),
            name: "pi-1".into(),
            status: PeerStatus::Busy,
            queued: 0,
            open_tasks: 0,
            last_prompt: None,
            links: vec![],
        };
        assert_eq!(badge_text(Lang::Ko, &view), "pi-1 · 작업 중");
        view.queued = 2;
        assert_eq!(badge_text(Lang::Ko, &view), "pi-1 · 작업 중 · ✉ 2");
        view.open_tasks = 1;
        assert_eq!(badge_text(Lang::Ko, &view), "pi-1 · 작업 중 · ✉ 2 · 맡은 일 1");
    }

    #[test]
    fn unfinished_tasks_come_first_and_old_finished_ones_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let server = AgentLinkServer::start(dir.path(), Box::new(|| {})).unwrap();
        // 연결은 토큰의 주인으로 확인되므로 하나로 여러 요청을 보낼 수 있다.
        let open = |session: &str, agent: &str| {
            let token = server.register(session);
            let mut stream = BufReader::new(UnixStream::connect(server.socket_path()).unwrap());
            let mut call = move |op: String| {
                writeln!(stream.get_mut(), r#"{{"v":1,"token":"{token}",{op}}}"#).unwrap();
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                line
            };
            call(format!(r#""op":"listen","agent":"{agent}""#));
            call
        };
        let mut a = open("a", "claude");
        let mut b = open("b", "pi");
        server.link("a", "b").unwrap();
        for n in 1..=CLOSED_TASKS + 3 {
            let sent = a(format!(r#""op":"request","to":"pi-1","title":"t{n}","body":"b""#));
            assert!(sent.contains("sent"), "{sent}");
            // 처음 하나만 끝내지 않는다.
            if n > 1 {
                let done = b(format!(r#""op":"task","id":{},"state":"done","body":"""#, 2 * n - 2));
                assert!(done.contains("sent"), "{done}");
            }
        }
        let shown: Vec<String> =
            visible_tasks(server.tasks()).into_iter().map(|task| task.title).collect();
        assert_eq!(shown, ["t1", "t8", "t7", "t6", "t5", "t4"]);
    }

    #[test]
    fn long_bodies_are_clipped_between_characters() {
        assert_eq!(clip("한글", 2).as_ref(), "한글");
        assert_eq!(clip("한글이다", 2).as_ref(), "한글…");
    }
}
