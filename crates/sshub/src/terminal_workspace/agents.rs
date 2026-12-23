//! 에이전트 연계 화면 — 연결 메뉴, pane 배지, 메시지 기록 (docs/DESIGN-agent-link.md §8).
//!
//! `terminal_workspace`의 **자식 모듈**이라 부모 타입의 비공개 필드에 그대로
//! 접근한다. 상태의 원본은 중계기다. 여기서는 그때그때 읽어 그리기만 한다.

use std::collections::HashMap;

use gpui::{
    div, prelude::*, px, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Hsla, KeyDownEvent, Pixels, Point, SharedString, Subscription, Window,
};
use sshub_core::agent_link::{
    format_clock, AgentLinkServer, LinkView, PaneView, PeerStatus, Record, RecordState,
};
use sshub_splits::SessionId;

use super::TerminalWorkspace;
use crate::i18n::{tr, tr_with, Lang, TrKey};
use crate::session_registry::SessionRegistry;
use crate::split_view::AgentBadge;
use crate::theme::{theme, Theme};
use crate::ui::{Button, ConfirmDialog, ContextMenuItem};

/// 기록에 보여 줄 본문 길이. 그 이상은 화면을 채우기만 한다.
const LOG_BODY_CHARS: usize = 4000;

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
                color: status_color(theme, view.status),
                attention: view.pending > 0,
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
    if view.pending > 0 {
        let n = view.pending.to_string();
        text.push_str(&format!(" · {}", tr_with(lang, TrKey::TermAgentPending, &[("n", &n)])));
    }
    text
}

/// 연결 하나(두 세션)에 하는 일.
type LinkAction = fn(&AgentLinkServer, &str, &str);

fn confirm_on(server: &AgentLinkServer, a: &str, b: &str) {
    server.set_confirm(a, b, true);
}

fn confirm_off(server: &AgentLinkServer, a: &str, b: &str) {
    server.set_confirm(a, b, false);
}

/// 연결 메뉴의 내용. 왜 연결할 수 없는지도 항목으로 알려 준다 — 메뉴가 비거나
/// 안 뜨면 고장으로 보인다.
#[derive(Debug, PartialEq, Eq)]
enum LinkMenu {
    Off,
    OldPane,
    NoAgent,
    Agent { me: PaneView, linked: Vec<LinkView>, others: Vec<PaneView> },
}

/// 연계는 켜져 있지만 켜기 전에 연 pane인가. 여기서 띄운 에이전트는 연결되지 않는다.
pub(super) fn opened_before_linking(server: Option<&AgentLinkServer>, session: &str) -> bool {
    server.is_some_and(|server| !server.has_pane(session))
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
    let linked = me.links.clone();
    others.retain(|view| {
        view.status != PeerStatus::Disconnected && linked.iter().all(|l| l.session != view.session)
    });
    LinkMenu::Agent { me, linked, others }
}

impl TerminalWorkspace {
    /// pane 메뉴의 "에이전트 연결…".
    pub fn open_agent_link_menu(
        &mut self,
        session: SessionId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lang = self.lang;
        let this = cx.entity().downgrade();
        let note = |key| ContextMenuItem::entry(tr(lang, key), |_, _| {}).disabled(true);
        let menu = link_menu(
            self.registry.read(cx).agent_broker().map(|broker| broker.server()),
            session.as_str(),
        );

        let mut items = Vec::new();
        match menu {
            LinkMenu::Off => items.push(note(TrKey::TermAgentLinkOff)),
            LinkMenu::OldPane => items.push(note(TrKey::TermAgentLinkOldPane)),
            LinkMenu::NoAgent => items.push(note(TrKey::TermAgentLinkNoAgent)),
            LinkMenu::Agent { me, linked, others } => {
                items.push(
                    ContextMenuItem::entry(me.name.clone(), |_, _| {})
                        .hint(Some(status_label(lang, me.status).into()))
                        .disabled(true),
                );
                if linked.is_empty() && others.is_empty() {
                    items.push(note(TrKey::TermAgentLinkNoPeers));
                }
                for peer in linked {
                    let label = |key| tr_with(lang, key, &[("name", &peer.name)]);
                    let mut actions: Vec<(TrKey, LinkAction)> = Vec::new();
                    if peer.confirm {
                        actions.push((TrKey::TermAgentLinkAuto, confirm_off));
                    } else {
                        actions.push(if peer.held {
                            (TrKey::TermAgentLinkResume, AgentLinkServer::resume)
                        } else {
                            (TrKey::TermAgentLinkPause, AgentLinkServer::pause)
                        });
                        actions.push((TrKey::TermAgentLinkAsk, confirm_on));
                    }
                    actions.push((TrKey::TermAgentLinkDisconnect, AgentLinkServer::unlink));
                    for (key, action) in actions {
                        let (registry, me) = (self.registry.clone(), me.session.clone());
                        let peer = peer.session.clone();
                        items.push(ContextMenuItem::entry(label(key), move |_window, cx| {
                            if let Some(broker) = registry.read(cx).agent_broker() {
                                action(broker.server(), &me, &peer);
                            }
                        }));
                    }
                }
                for peer in others {
                    let (this, me) = (this.clone(), me.clone());
                    let label = tr_with(lang, TrKey::TermAgentLinkConnect, &[("name", &peer.name)]);
                    let hint = status_label(lang, peer.status);
                    items.push(
                        ContextMenuItem::entry(label, move |window, cx| {
                            this.update(cx, |this, cx| this.confirm_agent_link(&me, &peer, window, cx))
                                .ok();
                        })
                        .hint(Some(hint.into())),
                    );
                }
            }
        }
        if self.registry.read(cx).agent_broker().is_some() {
            items.push(ContextMenuItem::separator());
            items.push(ContextMenuItem::entry(tr(lang, TrKey::TermAgentLinkLog), move |window, cx| {
                this.update(cx, |this, cx| this.open_agent_log(window, cx)).ok();
            }));
        }
        self.open_menu(at, items, window, cx);
    }

    /// 연결하면 한 에이전트가 다른 에이전트의 권한을 빌릴 수 있다. 그것을 알리고
    /// 맺는다.
    fn confirm_agent_link(
        &mut self,
        a: &PaneView,
        b: &PaneView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lang = self.lang;
        let this = cx.entity().downgrade();
        let message =
            tr_with(lang, TrKey::TermAgentLinkConfirm, &[("a", &a.name), ("b", &b.name)]);
        let (a, b) = (a.session.clone(), b.session.clone());
        let dialog = cx.new(|cx| {
            ConfirmDialog::new(
                tr(lang, TrKey::TermAgentLink).trim_end_matches('…'),
                message,
                tr(lang, TrKey::TermAgentLinkConfirmAction),
                tr(lang, TrKey::CommonCancel),
                cx,
            )
            .on_result(move |confirmed, window, cx| {
                this.update(cx, |this, cx| {
                    this.confirm = None;
                    if confirmed {
                        if let Some(broker) = this.registry.read(cx).agent_broker() {
                            // 확인하는 사이 한쪽이 끝났으면 맺을 상대가 없다.
                            let _ = broker.server().link(&a, &b);
                        }
                    }
                    this.focus_active_pane(window, cx);
                    cx.notify();
                })
                .ok();
            })
        });
        dialog.read(cx).focus(window);
        self.confirm = Some(dialog);
        cx.notify();
    }

    pub fn open_agent_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let lang = self.lang;
        let paused = !link.confirm && link.held;
        // 확인 모드에서는 승인 없이 나가는 것이 없으므로 일시 정지가 필요 없다.
        let (note, actions): (String, Vec<(TrKey, LinkAction)>) = if link.confirm {
            let note = tr(lang, TrKey::AgentLogConfirm).to_string();
            (note, vec![(TrKey::AgentLogAuto, confirm_off)])
        } else if paused {
            let note = tr(lang, TrKey::AgentLogPaused).to_string();
            let resume = (TrKey::AgentLogResume, AgentLinkServer::resume as LinkAction);
            (note, vec![(TrKey::AgentLogAsk, confirm_on), resume])
        } else {
            let note = match link.budget {
                Some(left) => tr_with(lang, TrKey::AgentLogBudget, &[("n", &left.to_string())]),
                None => tr(lang, TrKey::AgentLogUnlimited).to_string(),
            };
            let pause = (TrKey::AgentLogPause, AgentLinkServer::pause as LinkAction);
            (note, vec![(TrKey::AgentLogAsk, confirm_on), pause])
        };
        let buttons = actions.into_iter().enumerate().map(|(i, (key, action))| {
            let (registry, a, b) = (self.registry.clone(), pane.session.clone(), link.session.clone());
            let button = Button::new(("agent-link-action", ix * 2 + i), tr(lang, key));
            let button = if key == TrKey::AgentLogResume { button.primary() } else { button };
            button.on_click(move |_, _window, cx| {
                if let Some(broker) = registry.read(cx).agent_broker() {
                    action(broker.server(), &a, &b);
                }
            })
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
                    .text_color(if paused { t.warning } else { t.text_muted })
                    .child(note),
            )
            .children(buttons)
    }

    fn render_record(&self, record: &Record, t: &Theme) -> impl IntoElement {
        let (state, color) = match record.state {
            RecordState::Pending => (TrKey::AgentLogPending, t.warning),
            RecordState::Queued => (TrKey::AgentLogQueued, t.text_muted),
            RecordState::Delivered => (TrKey::AgentLogDelivered, t.text_disabled),
            RecordState::Dropped => (TrKey::AgentLogDropped, t.danger),
            RecordState::Rejected => (TrKey::AgentLogRejected, t.danger),
        };
        let pending = record.state == RecordState::Pending;
        // 승인할 글은 자르지 않는다 — 보지 못한 내용을 승인하게 된다.
        let body = clip(&record.body, if pending { usize::MAX } else { LOG_BODY_CHARS });
        let decide = |key, selector: &'static str, action: fn(&AgentLinkServer, u64)| {
            let (registry, id) = (self.registry.clone(), record.id);
            let button = Button::new((selector, id as usize), tr(self.lang, key));
            let button = if key == TrKey::AgentLogApprove { button.primary() } else { button };
            div().debug_selector(|| format!("{selector}-{id}")).child(button.on_click(
                move |_, _window, cx| {
                    if let Some(broker) = registry.read(cx).agent_broker() {
                        action(broker.server(), id);
                    }
                },
            ))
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
                    .child(body),
            )
            .when(pending, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(decide(TrKey::AgentLogApprove, "agent-approve", AgentLinkServer::approve))
                        .child(decide(TrKey::AgentLogReject, "agent-reject", AgentLinkServer::reject)),
                )
            })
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
        let (views, history) = match self.registry.read(cx).agent_broker() {
            Some(broker) => (broker.server().views(), broker.server().history()),
            None => (Vec::new(), Vec::new()),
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
            .when(links.is_empty(), |el| el.child(muted(TrKey::AgentLogNoLinks)))
            .children(links)
            .child(
                div()
                    .id("agent-log-records")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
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
        assert_eq!(linked.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["pi-1"]);
        assert_eq!(others.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["pi-2"]);
    }

    #[test]
    fn badges_show_waiting_messages_only_when_there_are_any() {
        let mut view = PaneView {
            session: "a".into(),
            name: "pi-1".into(),
            status: PeerStatus::Busy,
            queued: 0,
            pending: 0,
            links: vec![],
        };
        assert_eq!(badge_text(Lang::Ko, &view), "pi-1 · 작업 중");
        view.queued = 2;
        assert_eq!(badge_text(Lang::Ko, &view), "pi-1 · 작업 중 · ✉ 2");
        view.pending = 1;
        assert_eq!(badge_text(Lang::Ko, &view), "pi-1 · 작업 중 · ✉ 2 · 확인 필요 1");
    }

    #[test]
    fn long_bodies_are_clipped_between_characters() {
        assert_eq!(clip("한글", 2).as_ref(), "한글");
        assert_eq!(clip("한글이다", 2).as_ref(), "한글…");
    }
}
