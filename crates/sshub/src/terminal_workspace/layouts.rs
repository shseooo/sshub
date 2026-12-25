//! 분할 레이아웃 저장·불러오기 팝업 (docs/DESIGN-terminal.md §15).
//!
//! `terminal_workspace`의 **자식 모듈**이라 부모 타입의 비공개 필드에 그대로
//! 접근한다. 저장된 목록의 원본은 `Settings::saved_layouts`다.

use gpui::{
    anchored, deferred, div, prelude::*, px, relative, AnyElement, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable as _, KeyDownEvent, MouseDownEvent, PathPromptOptions, Pixels, Point, SharedString,
    Subscription, WeakEntity, Window,
};
use serde::Deserialize as _;
use sshub_core::favorite_paths::{local_folder, normalize_path, shorten_home};
use sshub_splits::{
    clean_name, leaves, tab_title, unique_name, PaneNode, SavedSplit, SessionId, SplitDirection,
    SplitId, TabId, TerminalTab,
};

use super::{new_id, TerminalWorkspace};
use crate::assets::SvgIcon;
use crate::i18n::{tr, tr_with, Lang, TrKey};
use crate::session_registry::home_dir;
use crate::split_view::element_id;
use crate::state::AppState;
use crate::theme::{theme, Theme};
use crate::ui::{icon_button, text_input, Button, InputEvent, TextInput};

/// 저장된 레이아웃들. 읽을 수 없는 항목은 건너뛰되 파일에서 지우지는 않는다 —
/// 더 새 버전이 쓴 것일 수 있다.
fn saved_splits(state: &AppState) -> Vec<SavedSplit> {
    state
        .settings
        .saved_layouts
        .iter()
        .filter_map(|value| SavedSplit::deserialize(value).ok())
        .collect()
}

fn has_name(value: &serde_json::Value, name: &str) -> bool {
    value.get("name").and_then(|n| n.as_str()) == Some(name)
}

impl TerminalWorkspace {
    /// `tab`을 저장하거나 저장해 둔 것을 여는 팝업.
    pub fn open_layouts(
        &mut self,
        tab: TabId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_index(&tab) else { return };
        let saved = saved_splits(self.state.read(cx));
        let taken = |name: &str| saved.iter().any(|s| s.name == name);
        // 사용자가 이름을 붙인 탭은 그 이름 그대로 — 불러온 탭을 고쳐서 다시
        // 저장하는 길이다. 자동 이름("로컬 터미널")은 서로 겹치므로 번호를 붙인다.
        let name = match &self.tabs[index].name {
            Some(name) => name.clone(),
            None => unique_name(tab_title(&self.tabs[index]), taken),
        };
        let folder = self.focused_pane.clone().and_then(|session| {
            self.registry.update(cx, |reg, cx| reg.local_cwd(&session, cx))
        });
        let (workspace, state, lang) = (cx.entity().downgrade(), self.state.clone(), self.lang);
        let popup =
            cx.new(|cx| Layouts::new(workspace, state, lang, tab, name, folder, at, window, cx));
        self.layouts_sub = Some(cx.subscribe_in(
            &popup,
            window,
            |this: &mut Self, popup, _: &DismissEvent, window, cx| {
                if this.layouts.as_ref() != Some(popup) {
                    return;
                }
                this.layouts = None;
                this.focus_active_pane(window, cx);
                cx.notify();
            },
        ));
        window.focus(&popup.read(cx).input.read(cx).focus_handle(cx));
        self.layouts = Some(popup);
        cx.notify();
    }

    /// 탭의 분할 상태를 저장한다. 같은 이름이 있으면 그 자리에 덮어쓴다.
    pub fn save_split(&mut self, tab: &TabId, name: &str, cx: &mut Context<Self>) -> bool {
        let (Some(index), Some(name)) = (self.tab_index(tab), clean_name(name)) else {
            return false;
        };
        let root = self.tabs[index].root.clone();
        let registry = self.registry.clone();
        let saved = SavedSplit::capture(name.clone(), &root, |leaf| {
            registry.update(cx, |reg, cx| reg.local_cwd(&leaf.session_id, cx))
        });
        let Ok(value) = serde_json::to_value(&saved) else { return false };
        self.state.update(cx, |state, cx| {
            state.update_settings(
                |s| match s.saved_layouts.iter_mut().find(|v| has_name(v, &name)) {
                    Some(old) => *old = value,
                    None => s.saved_layouts.push(value),
                },
                cx,
            )
        });
        true
    }

    /// 저장한 레이아웃을 **새 탭**으로 연다. 지금 탭을 갈아 끼우면 그 안에서 돌던
    /// 셸과 에이전트가 죽는다.
    ///
    /// 로컬 pane은 모두 `folder`에서 시작한다 — 같은 배치를 여러 프로젝트에서 쓴다.
    /// 지금 pane이 원격이라 기준 폴더가 없으면 저장할 때의 폴더에서 연다.
    pub fn open_split(
        &mut self,
        name: &str,
        folder: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = saved_splits(self.state.read(cx)).into_iter().find(|s| s.name == name);
        let Some(saved) = saved else { return };
        let (root, mut cwds) = saved
            .instantiate(&mut || SessionId::new(new_id()), &mut || SplitId::new(new_id()));
        if let Some(folder) = folder {
            cwds = leaves(&root)
                .iter()
                .filter(|leaf| leaf.server_id.is_none())
                .map(|leaf| (leaf.session_id.clone(), folder.to_string()))
                .collect();
        }
        self.registry.update(cx, |reg, _| {
            for (session, cwd) in &cwds {
                reg.set_start_cwd(session, cwd);
            }
        });
        let tab = TerminalTab { id: TabId::new(new_id()), root, name: Some(saved.name) };
        self.layouts = None;
        self.active_tab = Some(tab.id.clone());
        self.focused_pane = leaves(&tab.root).first().map(|l| l.session_id.clone());
        self.tabs.push(tab);
        self.sync_sessions(window, cx);
        self.focus_active_pane(window, cx);
        self.persist_layout(cx);
        cx.notify();
    }

    /// 저장·불러오기 팝업이 열려 있는가 (테스트용).
    pub fn layouts_open(&self) -> bool {
        self.layouts.is_some()
    }
}

pub struct Layouts {
    workspace: WeakEntity<TerminalWorkspace>,
    state: Entity<AppState>,
    lang: Lang,
    tab: TabId,
    /// 로컬 pane들을 열 폴더. 처음에는 쓰던 pane의 폴더, 비우면 저장할 때의 폴더.
    folder: Entity<TextInput>,
    /// 적은 폴더가 없어서 열지 못했다.
    folder_missing: bool,
    position: Point<Pixels>,
    input: Entity<TextInput>,
    /// 지우려고 눌러서 확인을 기다리는 레이아웃의 이름.
    deleting: Option<String>,
    focus_handle: FocusHandle,
    _subscriptions: [Subscription; 3],
}

impl EventEmitter<DismissEvent> for Layouts {}

impl Layouts {
    #[allow(clippy::too_many_arguments)]
    fn new(
        workspace: WeakEntity<TerminalWorkspace>,
        state: Entity<AppState>,
        lang: Lang,
        tab: TabId,
        name: String,
        folder: Option<String>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextInput::new(window, cx)
                .with_placeholder(tr(lang, TrKey::TermLayoutName))
                .with_text(name)
                .with_all_selected()
        });
        let folder = cx.new(|cx| {
            TextInput::new(window, cx)
                .with_placeholder(tr(lang, TrKey::TermLayoutFolderEmpty))
                .with_text(folder.map(|f| shorten_home(&f, &home_dir())).unwrap_or_default())
        });
        let subscriptions = [
            cx.subscribe(&folder, |this: &mut Self, _, event, cx| {
                if matches!(event, InputEvent::Changed) {
                    this.folder_missing = false;
                    cx.notify();
                }
            }),
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&input, |this: &mut Self, _, event, cx| match event {
                InputEvent::Submitted => this.save(cx),
                InputEvent::Changed => cx.notify(),
                InputEvent::Blurred => {}
            }),
        ];
        Self {
            workspace,
            state,
            lang,
            tab,
            folder,
            folder_missing: false,
            position,
            input,
            deleting: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let name = self.input.read(cx).text().to_string();
        let tab = self.tab.clone();
        self.deleting = None;
        // 닫지 않는다 — 목록에 나타나는 것이 저장됐다는 표시다.
        self.workspace.update(cx, |ws, cx| ws.save_split(&tab, &name, cx)).ok();
    }

    fn open(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.folder.read(cx).text().clone();
        let folder = if typed.trim().is_empty() {
            None
        } else {
            // 그대로 열면 셸이 홈에서 떠서 잘못 적은 줄 모른다.
            let Some(folder) = local_folder(&typed, &home_dir()).filter(|path| path.is_dir()) else {
                self.folder_missing = true;
                cx.notify();
                return;
            };
            Some(folder.to_string_lossy().into_owned())
        };
        self.workspace
            .update(cx, |ws, cx| ws.open_split(name, folder.as_deref(), window, cx))
            .ok();
    }

    fn browse(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr(self.lang, TrKey::CommonSelect).into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else { return };
            let Some(path) = paths.first().and_then(|path| normalize_path(&path.to_string_lossy()))
            else {
                return;
            };
            this.update(cx, |this, cx| {
                this.folder_missing = false;
                this.folder.update(cx, |input, cx| input.set_text(shorten_home(&path, &home_dir()), cx));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn delete(&mut self, name: &str, cx: &mut Context<Self>) {
        self.deleting = None;
        self.state.update(cx, |state, cx| {
            state.update_settings(|s| s.saved_layouts.retain(|v| !has_name(v, name)), cx)
        });
    }

    fn card(&self, saved: &SavedSplit, show_folders: bool, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.lang;
        let name = saved.name.clone();
        let deleting = self.deleting.as_ref() == Some(&name);
        let (open, trash, confirm) = (name.clone(), name.clone(), name.clone());
        let selector = name.clone();
        let hover = t.hover;
        let row = div()
            .id(element_id("layout-open", &name))
            .debug_selector(move || format!("layout-open-{selector}"))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(6.))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open(&open, window, cx);
            }))
            .child(
                div().flex_none().w(px(40.)).h(px(26.)).flex().child(preview(&saved.root, t)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .child(div().truncate().text_size(px(13.)).text_color(t.text).child(name.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(t.text_muted)
                            .child(summary(lang, saved, show_folders)),
                    ),
            )
            .child(
                icon_button(
                    element_id("layout-delete", &name),
                    SvgIcon::Trash,
                    t.text_muted,
                    tr(lang, TrKey::CommonDelete),
                    t,
                )
                .debug_selector(move || format!("layout-delete-{name}"))
                .on_click(cx.listener(move |this, _, _window, cx| {
                    // 상자를 누른 것으로 번지면 지우려다 열게 된다.
                    cx.stop_propagation();
                    let asking = this.deleting.as_ref() == Some(&trash);
                    this.deleting = (!asking).then(|| trash.clone());
                    cx.notify();
                })),
            );
        div()
            .rounded(px(6.))
            .border_1()
            .border_color(t.border_subtle)
            .bg(t.surface)
            .child(row)
            .when(deleting, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .px(px(10.))
                        .pb(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(11.))
                                .text_color(t.text_muted)
                                .child(tr(lang, TrKey::TermLayoutDeleteConfirm)),
                        )
                        .child(
                            Button::new("layout-delete-cancel", tr(lang, TrKey::CommonCancel)).on_click(
                                cx.listener(|this, _, _window, cx| {
                                    this.deleting = None;
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            div().debug_selector(|| "layout-delete-confirm".into()).child(
                                Button::new("layout-delete-confirm", tr(lang, TrKey::CommonDelete))
                                    .danger()
                                    .on_click(cx.listener(move |this, _, _window, cx| {
                                        this.delete(&confirm, cx);
                                    })),
                            ),
                        ),
                )
            })
            .into_any_element()
    }
}

/// 분할 모양을 그대로 줄인 그림.
fn preview(node: &PaneNode, t: &Theme) -> AnyElement {
    match node {
        PaneNode::Leaf(leaf) => div()
            .size_full()
            .rounded(px(2.))
            .bg(if leaf.server_id.is_some() { t.accent } else { t.text_disabled })
            .into_any_element(),
        PaneNode::Split(split) => {
            let row = split.direction == SplitDirection::Row;
            let children = split.children.iter().enumerate().map(|(i, child)| {
                let share = split.sizes.get(i).copied().unwrap_or(0.0) / 100.0;
                let cell = div().flex_shrink().min_w(px(0.)).min_h(px(0.)).child(preview(child, t));
                if row { cell.h_full().w(relative(share)) } else { cell.w_full().h(relative(share)) }
            });
            let el = div().size_full().flex().gap(px(2.));
            let el = if row { el.flex_row() } else { el.flex_col() };
            el.children(children).into_any_element()
        }
    }
}

fn folder_name(path: &str) -> Option<&str> {
    path.trim_end_matches('/').rsplit('/').next().filter(|name| !name.is_empty())
}

/// "pane 3개 · connectunnel, web1 - me@host". 저장된 폴더에서 열 때만 폴더를 보인다.
fn summary(lang: Lang, saved: &SavedSplit, show_folders: bool) -> SharedString {
    let panes = leaves(&saved.root);
    let mut places: Vec<&str> = Vec::new();
    for (i, leaf) in panes.iter().enumerate() {
        let folder = saved
            .cwds
            .get(i)
            .and_then(|cwd| cwd.as_deref())
            .and_then(folder_name)
            .filter(|_| show_folders);
        let place = folder.unwrap_or(&leaf.label);
        if !places.contains(&place) {
            places.push(place);
        }
    }
    let count = tr_with(lang, TrKey::TermLayoutPanes, &[("n", &panes.len().to_string())]);
    format!("{count} · {}", places.join(", ")).into()
}

impl Render for Layouts {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let lang = self.lang;
        let saved = saved_splits(self.state.read(cx));
        let name = clean_name(self.input.read(cx).text());
        let exists = name.as_ref().is_some_and(|name| saved.iter().any(|s| s.name == *name));
        let action = if exists { TrKey::TermLayoutOverwrite } else { TrKey::CommonSave };

        let heading = |text: String| div().text_size(px(11.)).text_color(t.text_muted).child(text);
        let show_folders = self.folder.read(cx).text().trim().is_empty();
        let mut cards: Vec<AnyElement> =
            saved.iter().map(|split| self.card(split, show_folders, &t, cx)).collect();
        if cards.is_empty() {
            cards.push(
                div()
                    .text_size(px(12.))
                    .text_color(t.text_muted)
                    .child(tr(lang, TrKey::TermLayoutsEmpty))
                    .into_any_element(),
            );
        }

        let popup = div()
            .id("layouts")
            .debug_selector(|| "layouts-popup".into())
            .track_focus(&self.focus_handle)
            .occlude()
            // 입력창의 Esc는 포커스만 뺀다. 여기서는 팝업을 닫아야 한다.
            .capture_action(cx.listener(|_, _: &text_input::Escape, _window, cx| {
                cx.stop_propagation();
                cx.emit(DismissEvent);
            }))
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
            .child(heading(tr(lang, TrKey::TermLayoutSaveCurrent).into()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_1().min_w(px(0.)).child(self.input.clone()))
                    .child(
                        div().flex_none().debug_selector(|| "layout-save".into()).child(
                            Button::new("layout-save", tr(lang, action))
                                .primary()
                                .disabled(name.is_none())
                                .on_click(cx.listener(|this, _, _window, cx| this.save(cx))),
                        ),
                    ),
            )
            .child(heading(format!("{} {}", tr(lang, TrKey::TermLayoutsSaved), saved.len())).pt(px(4.)))
            .when(!saved.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(heading(tr(lang, TrKey::TermLayoutFolder).into()).flex_1().min_w(px(0.)))
                        .child(
                            div().flex_none().debug_selector(|| "layout-browse".into()).child(
                                Button::new("layout-browse", tr(lang, TrKey::SettingsFavoritePathBrowse))
                                    .on_click(cx.listener(|this, _, _window, cx| this.browse(cx))),
                            ),
                        ),
                )
                // 경로는 길어서 한 줄을 통째로 쓴다.
                .child(div().debug_selector(|| "layout-folder".into()).child(self.folder.clone()))
                .when(self.folder_missing, |el| {
                    el.child(
                        div()
                            .debug_selector(|| "layout-folder-missing".into())
                            .text_size(px(11.))
                            .text_color(t.danger)
                            .child(tr(lang, TrKey::TermLayoutFolderMissing)),
                    )
                })
            })
            .child(
                div()
                    .id("layouts-body")
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .max_h(px(200.))
                    .overflow_y_scroll()
                    .children(cards.into_iter().map(|card| div().flex_none().child(card))),
            );

        div().child(
            deferred(
                anchored().position(self.position).snap_to_window_with_margin(px(8.)).child(popup),
            )
            .with_priority(2),
        )
    }
}
