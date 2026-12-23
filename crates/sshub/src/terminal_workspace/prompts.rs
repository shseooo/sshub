//! 지난 프롬프트 팝업 (docs/DESIGN-agent-link.md §8).
//!
//! 원본은 중계기가 메모리에 갖고 있다. 에이전트의 세션 파일은 읽지 않는다 — 파일만
//! 봐서는 어느 pane의 대화인지 알 수 없다.

use gpui::{
    anchored, deferred, div, prelude::*, px, App, ClipboardItem, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, KeyDownEvent, MouseDownEvent, Pixels, Point, Subscription, WeakEntity,
    Window,
};
use sshub_splits::SessionId;

use super::agents::agent_running;
use super::TerminalWorkspace;
use crate::assets::SvgIcon;
use crate::i18n::{tr, Lang, TrKey};
use crate::session_registry::SessionRegistry;
use crate::theme::theme;
use crate::ui::icon_button;

/// 목록에서 한 항목이 차지할 줄 수. 전체는 복사하거나 다시 넣어서 본다.
const PREVIEW_LINES: usize = 3;
const PREVIEW_CHARS: usize = 300;

impl TerminalWorkspace {
    /// 이 pane의 에이전트에 친 말. 최신이 먼저.
    pub(super) fn prompts_of(&self, session: &SessionId, cx: &App) -> Vec<String> {
        let mut prompts = match self.registry.read(cx).agent_broker() {
            Some(broker) => broker.server().prompts(session.as_str()),
            None => Vec::new(),
        };
        prompts.reverse();
        prompts
    }

    pub fn open_prompts(
        &mut self,
        session: SessionId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (workspace, registry, lang) = (cx.entity().downgrade(), self.registry.clone(), self.lang);
        let popup = cx.new(|cx| Prompts {
            _changes: cx.observe(&registry, |_, _, cx| cx.notify()),
            workspace,
            registry,
            session,
            lang,
            position: at,
            focus_handle: cx.focus_handle(),
        });
        self.prompts_sub = Some(cx.subscribe_in(
            &popup,
            window,
            |this: &mut Self, popup, _: &DismissEvent, window, cx| {
                if this.prompts.as_ref() != Some(popup) {
                    return;
                }
                this.prompts = None;
                this.focus_active_pane(window, cx);
                cx.notify();
            },
        ));
        window.focus(&popup.read(cx).focus_handle);
        self.prompts = Some(popup);
        cx.notify();
    }

    /// 지난 프롬프트 팝업이 열려 있는가 (테스트용).
    pub fn prompts_open(&self) -> bool {
        self.prompts.is_some()
    }
}

pub struct Prompts {
    workspace: WeakEntity<TerminalWorkspace>,
    registry: Entity<SessionRegistry>,
    session: SessionId,
    lang: Lang,
    position: Point<Pixels>,
    focus_handle: FocusHandle,
    _changes: Subscription,
}

impl EventEmitter<DismissEvent> for Prompts {}

impl Prompts {
    /// 입력창에 넣기만 하고 보내지 않는다. 고쳐서 보낼지는 사용자가 정한다.
    fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        // 목록을 보는 사이 에이전트가 끝났으면 셸에 들어간다.
        let server = self.registry.read(cx).agent_broker().map(|broker| broker.server());
        if agent_running(server, self.session.as_str()) {
            if let Some(terminal) = self.registry.read(cx).get(&self.session) {
                terminal.update(cx, |terminal, _| terminal.insert_text(text));
            }
        }
        cx.emit(DismissEvent);
    }
}

fn preview(text: &str) -> String {
    let lines: Vec<&str> =
        text.lines().map(str::trim).filter(|l| !l.is_empty()).take(PREVIEW_LINES + 1).collect();
    let mut preview: String = lines.join("\n").chars().take(PREVIEW_CHARS).collect();
    if preview.len() < text.trim().len() && lines.len() <= PREVIEW_LINES {
        preview.push('…');
    }
    preview
}

impl Render for Prompts {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let lang = self.lang;
        let server = self.registry.read(cx).agent_broker().map(|broker| broker.server());
        let running = agent_running(server, self.session.as_str());
        let prompts = match self.workspace.upgrade() {
            Some(workspace) => workspace.read(cx).prompts_of(&self.session, cx),
            None => Vec::new(),
        };
        let hint = match (prompts.is_empty(), running) {
            (true, _) => TrKey::TermAgentPromptsEmpty,
            (false, true) => TrKey::TermAgentPromptsHint,
            (false, false) => TrKey::TermAgentPromptsEnded,
        };

        let rows = prompts.into_iter().enumerate().map(|(ix, text)| {
            let (shown, copied, removed) = (preview(&text), text.clone(), text.clone());
            let hover = t.hover;
            div()
                .id(("agent-prompt-row", ix))
                .debug_selector(move || format!("agent-prompt-row-{ix}"))
                .flex_none()
                .flex()
                .flex_row()
                .gap(px(8.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(t.border_subtle)
                .bg(t.surface)
                .when(running, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(move |this, _, _window, cx| this.insert(&text, cx)))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(12.))
                        .text_color(t.text)
                        .line_clamp(PREVIEW_LINES)
                        .child(shown),
                )
                .child(
                    icon_button(
                        ("agent-prompt-copy", ix),
                        SvgIcon::Copy,
                        t.text_muted,
                        tr(lang, TrKey::TermCopy),
                        &t,
                    )
                    .debug_selector(move || format!("agent-prompt-copy-{ix}"))
                    .on_click(cx.listener(move |_, _, _window, cx| {
                        // 상자를 누른 것으로 번지면 복사하려다 입력창에 넣게 된다.
                        cx.stop_propagation();
                        cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                        cx.emit(DismissEvent);
                    })),
                )
                .child(
                    icon_button(
                        ("agent-prompt-delete", ix),
                        SvgIcon::Trash,
                        t.text_muted,
                        tr(lang, TrKey::CommonDelete),
                        &t,
                    )
                    .debug_selector(move || format!("agent-prompt-delete-{ix}"))
                    // 여럿을 이어서 지울 수 있게 닫지 않는다. 이 목록에서만 빠지고
                    // 대화에는 남으므로 확인을 묻지 않는다.
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        cx.stop_propagation();
                        if let Some(broker) = this.registry.read(cx).agent_broker() {
                            broker.server().forget_prompt(this.session.as_str(), &removed);
                        }
                        cx.notify();
                    })),
                )
        });
        let rows: Vec<_> = rows.collect();

        let popup = div()
            .id("agent-prompts")
            .debug_selector(|| "agent-prompts-popup".into())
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
            .w(px(420.))
            .p(px(12.))
            .rounded(px(8.))
            .border_1()
            .border_color(t.border)
            .bg(t.elevated)
            .child(div().text_size(px(11.)).text_color(t.text_muted).child(tr(lang, hint)))
            .child(
                div()
                    .id("agent-prompts-body")
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .max_h(px(380.))
                    .overflow_y_scroll()
                    .children(rows),
            );

        div().child(
            deferred(
                anchored().position(self.position).snap_to_window_with_margin(px(8.)).child(popup),
            )
            .with_priority(2),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_say_when_something_was_left_out() {
        assert_eq!(preview("한 줄"), "한 줄");
        assert_eq!(preview("a\n\n  b\n"), "a\nb…");
        assert!(preview(&"가".repeat(PREVIEW_CHARS * 2)).ends_with('…'));
    }
}
