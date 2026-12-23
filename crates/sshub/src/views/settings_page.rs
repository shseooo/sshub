//! 설정 (Electron `src/pages/Settings.tsx`).
//!
//! export/import는 전부 `AppState::spawn_core` 경유 — scrypt와 파일 I/O가
//! 초 단위로 걸릴 수 있다.
//!
//! Phase 3에서 "SSH Config Sync" 두 버튼을 걷어냈다. config가 곧 스토어라
//! 동기화할 상대가 없다 — 남는 것은 원본 파일이 어디인지 보여 주고, 방금
//! 바깥에서 고친 내용을 즉시 반영하는 "다시 읽기" 하나다.
//!
//! 폐기된 것(DESIGN-ui.md §4): CRT 배경 톤 프리셋. 어센트는 새 테마의
//! 프리셋 4종 + 커스텀 hex로 유지한다.
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use gpui::{
    div, prelude::*, px, App, Context, Entity, EventEmitter, IntoElement, PathPromptOptions,
    SharedString, Subscription, Window,
};
use sshub_core::backup::{self, ExportOptions};
use sshub_core::favorite_paths;
use sshub_core::settings::Settings;
use sshub_core::CoreError;

use crate::agent_broker;
use crate::i18n::{tr, tr_with, Lang, TrKey};
use crate::keymap;
use crate::state::{app_state, AppState, StateEvent};
use crate::theme::{theme, Theme, ACCENT_PRESETS};
use crate::ui::icon::{icon, Icon};
use crate::ui::select::SelectOption;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{Button, Checkbox, FormField, Select, SelectEvent};
use crate::views::{current_lang, ViewEvent};

const FONT_SIZE_MIN: f32 = 10.0;
const FONT_SIZE_MAX: f32 = 24.0;
/// 슬라이더 상한은 테마와 한 값을 공유한다 — 여기만 늘리면 테마가 다시 잘라
/// 내서 "올려도 안 변하는" 구간이 생긴다.
use crate::theme::TRANSLUCENCY_MAX;

/// `#rrggbb` / `rrggbb` → 0xRRGGBB.
pub fn parse_hex_color(value: &str) -> Option<u32> {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

/// 액션 이름 → 라벨 키.
fn shortcut_label(action: &str) -> TrKey {
    match action {
        "closePane" => TrKey::ShortcutClosePane,
        "splitRight" => TrKey::ShortcutSplitRight,
        "splitDown" => TrKey::ShortcutSplitDown,
        "broadcast" => TrKey::ShortcutBroadcast,
        "fontIncrease" => TrKey::ShortcutFontIncrease,
        "fontDecrease" => TrKey::ShortcutFontDecrease,
        "focusLeft" => TrKey::ShortcutFocusLeft,
        "focusRight" => TrKey::ShortcutFocusRight,
        "focusUp" => TrKey::ShortcutFocusUp,
        "focusDown" => TrKey::ShortcutFocusDown,
        _ => TrKey::ShortcutNewTab,
    }
}

/// 수식어만 눌린 키스트로크는 리바인딩 대상이 아니다 (원본 `isModifierOnly`).
fn is_modifier_only(key: &str) -> bool {
    matches!(key, "cmd" | "ctrl" | "alt" | "shift" | "fn" | "function" | "super" | "win")
}

/// 터미널 폰트 목록을 만든다. 첫 항목은 값이 빈 문자열 = "기본(내장 폰트)".
///
/// gpui 0.2.2의 `all_font_names()`는 패밀리 이름만 주고 고정폭 여부 같은
/// 메타데이터는 노출하지 않는다. 그래서 진짜 monospace 판별은 포기하고,
/// 터미널에 쓸 일이 없는 것이 확실한 두 부류만 걷어낸다 — `.`로 시작하는
/// 시스템 내부 폰트(`.SFNS`·`.AppleSystemUIFont`)와 이모지 폰트.
///
/// 내장 폰트는 등록되어 있어 목록에도 잡히므로, 같은 이름이 두 번 보이지
/// 않도록 뒤쪽 목록에서는 뺀다 (맨 앞 "기본" 항목이 그 역할을 한다).
fn font_family_options(raw: Vec<String>) -> Vec<SelectOption> {
    let mut families: Vec<String> = raw
        .into_iter()
        .filter(|name| {
            let name = name.trim();
            !name.is_empty()
                && !name.starts_with('.')
                && !name.contains("Emoji")
                && name != crate::fonts::EMBEDDED_FAMILY
        })
        .collect();
    families.sort_unstable();
    families.dedup();

    let mut options = Vec::with_capacity(families.len() + 1);
    options.push(SelectOption::new("", crate::fonts::EMBEDDED_FAMILY));
    options.extend(families.into_iter().map(|f| SelectOption::new(f.clone(), f)));
    options
}

/// Select 값 → 설정값. 빈 값은 "기본"이라 `None`으로 저장한다 —
/// 그래야 `resolve_family`가 내장 폰트를 고르고, 구버전 `sshub.json`과도
/// 같은 의미를 유지한다.
fn font_family_setting(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 설정값을 전역 테마에 반영한다 — 어센트·반투명·터미널 색을 즉시 적용.
fn apply_theme(settings: &Settings, cx: &mut App) {
    let accent = parse_hex_color(&settings.appearance.accent).unwrap_or(0x74ade8);
    let term_fg = settings
        .appearance
        .terminal
        .foreground
        .as_deref()
        .and_then(parse_hex_color);
    let term_bg = settings
        .appearance
        .terminal
        .background
        .as_deref()
        .and_then(parse_hex_color);
    cx.set_global(Theme::with_overrides(
        accent,
        settings.appearance.translucency,
        term_fg,
        term_bg,
        settings.appearance.terminal.font_size,
        crate::fonts::resolve_family(
            settings.appearance.terminal.font_family.as_deref(),
            true,
        ).into(),
    ));
    // 전역 테마를 바꿔도 다른 창은 자기 이벤트가 없으면 다시 그리지 않는다.
    // 반투명은 `Workspace::render`에서 플랫폼 창에 적용되므로, 열려 있는 창을
    // 전부 깨워야 설정이 그 자리에서 모든 창에 먹는다.
    cx.refresh_windows();
}

/// 인라인 메시지가 속한 카드. 슬롯이 하나뿐이면 내보내기 결과가 SSH Config
/// 카드에 뜨는 식으로 엉뚱한 자리에 표시된다.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MessageSlot {
    Config,
    Backup,
    AgentLink,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PassphraseMode {
    Export,
    Import,
}

pub struct SettingsView {
    state: Entity<AppState>,
    start_page: Entity<Select>,
    language: Entity<Select>,
    term_font: Entity<Select>,
    agent_link_limit: Entity<Select>,
    accent_input: Entity<TextInput>,
    /// 즐겨찾기 경로 입력란. Enter 또는 "추가"로 목록에 넣는다.
    favorite_input: Entity<TextInput>,
    passphrase: Entity<TextInput>,
    /// 카드 하단 인라인 메시지 (원본과 동일하게 단일 슬롯).
    message: Option<(MessageSlot, String)>,

    /// 내보내기 선택 모달 — `Some(encrypted)`.
    export_select: Option<bool>,
    selected_servers: HashSet<i64>,
    selected_keys: HashSet<i64>,
    include_shortcuts: bool,
    passphrase_modal: Option<(PassphraseMode, PathBuf)>,
    /// 리바인딩 대기 중인 액션 이름.
    capturing: Option<String>,
    /// 캡처 중에만 살아 있는 키 인터셉터. Drop되면 캡처가 끝난다.
    capture_sub: Option<Subscription>,
    /// 충돌한 상대 액션 (캡처 중 표시).
    conflict: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ViewEvent> for SettingsView {}

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = app_state(cx);
        let lang = current_lang(cx);
        let settings = state.read(cx).settings.clone();

        let start_options: Vec<SelectOption> = sshub_core::settings::START_PAGES
            .iter()
            .map(|page| {
                let label = match *page {
                    "terminal" => TrKey::NavTerminal,
                    "keys" => TrKey::NavKeys,
                    "settings" => TrKey::NavSettings,
                    // START_PAGES의 첫 항목이자 기본값 — 알 수 없는 값도 여기로.
                    _ => TrKey::NavServers,
                };
                SelectOption::new(*page, tr(lang, label))
            })
            .collect();
        let start_ix = start_options
            .iter()
            .position(|o| o.value.as_ref() == settings.start_page)
            .unwrap_or(0);
        let start_page = cx.new(|cx| {
            Select::new("start-page", start_options, cx).with_selected_ix(Some(start_ix))
        });

        // 언어 라벨은 번역하지 않는다 — 각 언어의 고유 표기.
        let language_options = vec![
            SelectOption::new("ko", "한국어"),
            SelectOption::new("en", "English"),
            SelectOption::new("ja", "日本語"),
        ];
        let language_ix = settings
            .language
            .as_deref()
            .and_then(|code| language_options.iter().position(|o| o.value.as_ref() == code))
            .unwrap_or_else(|| match Lang::detect() {
                Lang::Ko => 0,
                Lang::En => 1,
                Lang::Ja => 2,
            });
        let language = cx.new(|cx| {
            Select::new("language", language_options, cx).with_selected_ix(Some(language_ix))
        });

        // 설정에 남아 있지만 지금 시스템에 없는 패밀리도 목록에 넣는다 —
        // 그래야 현재 값이 "—"로 비어 보이지 않는다.
        let current_family = settings
            .appearance
            .terminal
            .font_family
            .clone()
            .unwrap_or_default();
        let mut raw_families = cx.text_system().all_font_names();
        if !current_family.trim().is_empty() {
            raw_families.push(current_family.clone());
        }
        let term_font = cx.new(|cx| {
            Select::new("term-font", font_family_options(raw_families), cx)
                .with_selected_value(&current_family)
        });

        let limit_options = sshub_core::settings::AGENT_LINK_LIMITS
            .iter()
            .map(|limit| {
                let label = match limit {
                    0 => tr(lang, TrKey::SettingsAgentLinkUnlimited).to_string(),
                    n => tr_with(lang, TrKey::SettingsAgentLinkCount, &[("n", &n.to_string())]),
                };
                SelectOption::new(limit.to_string(), label)
            })
            .collect();
        let agent_link_limit = cx.new(|cx| {
            Select::new("agent-link-limit", limit_options, cx)
                .with_selected_value(&settings.agent_link_limit.to_string())
        });

        let accent_input = cx.new(|cx| {
            TextInput::new(window, cx)
                .with_text(settings.appearance.accent.clone())
                .with_placeholder(tr(lang, TrKey::SettingsCustom))
        });
        let favorite_input = cx.new(|cx| {
            TextInput::new(window, cx)
                .with_placeholder(tr(lang, TrKey::SettingsFavoritePathPlaceholder))
        });
        let passphrase = cx.new(|cx| {
            TextInput::new(window, cx)
                .with_masked(true)
                .with_placeholder(tr(lang, TrKey::SettingsPassphrase))
        });

        let mut subscriptions = Vec::new();
        // 언어를 바꾸면 이 화면 자신의 라벨부터 다시 그려져야 한다 — 관찰하지
        // 않으면 다른 화면만 바뀌고 설정 화면은 옛 언어로 남아, 사용자 눈에는
        // "적용이 안 된" 것으로 보인다.
        subscriptions.push(cx.subscribe(
            &state,
            |_this: &mut Self, _, event: &StateEvent, cx| {
                if matches!(event, StateEvent::SettingsChanged) {
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &start_page,
            |this: &mut Self, select, event: &SelectEvent, cx| {
                let SelectEvent::Changed(ix) = event;
                let Some(value) = select.read(cx).options().get(*ix).map(|o| o.value.to_string())
                else {
                    return;
                };
                this.state.update(cx, |state, cx| {
                    state.update_settings(|s| s.start_page = value.clone(), cx);
                });
            },
        ));
        subscriptions.push(cx.subscribe(
            &language,
            |this: &mut Self, select, event: &SelectEvent, cx| {
                let SelectEvent::Changed(ix) = event;
                let Some(value) = select.read(cx).options().get(*ix).map(|o| o.value.to_string())
                else {
                    return;
                };
                this.state.update(cx, |state, cx| {
                    state.update_settings(|s| s.language = Some(value.clone()), cx);
                });
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe(
            &term_font,
            |this: &mut Self, select, event: &SelectEvent, cx| {
                let SelectEvent::Changed(ix) = event;
                let Some(value) = select.read(cx).options().get(*ix).map(|o| o.value.to_string())
                else {
                    return;
                };
                this.set_term_font_family(&value, cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &agent_link_limit,
            |this: &mut Self, select, event: &SelectEvent, cx| {
                let SelectEvent::Changed(ix) = event;
                let limit = select.read(cx).options().get(*ix).and_then(|o| o.value.parse().ok());
                let Some(limit) = limit else { return };
                this.state.update(cx, |state, cx| {
                    state.update_settings(|s| s.agent_link_limit = limit, cx);
                });
                agent_broker::apply_limit(cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &accent_input,
            |this: &mut Self, input, event: &InputEvent, cx| {
                if !matches!(event, InputEvent::Changed) {
                    return;
                }
                // 유효한 hex일 때만 적용 — 타이핑 중간값으로 테마가 튀지 않게.
                let text = input.read(cx).text().to_string();
                if parse_hex_color(&text).is_some() {
                    this.set_accent(text, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe(
            &favorite_input,
            |this: &mut Self, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Submitted) {
                    this.add_favorite_from_input(cx);
                }
            },
        ));

        Self {
            state,
            start_page,
            language,
            term_font,
            agent_link_limit,
            accent_input,
            favorite_input,
            passphrase,
            message: None,

            export_select: None,
            selected_servers: HashSet::new(),
            selected_keys: HashSet::new(),
            include_shortcuts: true,
            passphrase_modal: None,
            capturing: None,
            capture_sub: None,
            conflict: None,
            _subscriptions: subscriptions,
        }
    }

    fn set_accent(&mut self, accent: String, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.update_settings(|s| s.appearance.accent = accent.clone(), cx);
        });
        let settings = self.state.read(cx).settings.clone();
        apply_theme(&settings, cx);
        cx.notify();
    }

    /// 터미널 폰트 패밀리 변경 — 폰트 크기 스테퍼와 **같은 경로**를 탄다
    /// (설정 저장 → `apply_theme`로 전역 테마 재구성 → notify).
    fn set_term_font_family(&mut self, value: &str, cx: &mut Context<Self>) {
        let family = font_family_setting(value);
        self.state.update(cx, |state, cx| {
            state.update_settings(
                |s| s.appearance.terminal.font_family = family.clone(),
                cx,
            );
        });
        let settings = self.state.read(cx).settings.clone();
        apply_theme(&settings, cx);
        cx.notify();
    }

    fn adjust_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.update_settings(
                |s| {
                    s.appearance.terminal.font_size =
                        (s.appearance.terminal.font_size + delta).clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
                },
                cx,
            );
        });
        let settings = self.state.read(cx).settings.clone();
        apply_theme(&settings, cx);
        cx.notify();
    }

    fn adjust_translucency(&mut self, delta: i16, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.update_settings(
                |s| {
                    let next = i16::from(s.appearance.translucency) + delta;
                    s.appearance.translucency = next.clamp(0, i16::from(TRANSLUCENCY_MAX)) as u8;
                },
                cx,
            );
        });
        let settings = self.state.read(cx).settings.clone();
        apply_theme(&settings, cx);
        cx.notify();
    }

    // -- SSH config ---------------------------------------------------------

    /// 디스크를 다시 본다. 파일은 건드리지 않는다 — 사용자가 방금 저장한
    /// 내용을 앱이 되받아쓰면 그게 곧 손실이다.
    fn reload_config(&mut self, cx: &mut Context<Self>) {
        let changed = self
            .state
            .update(cx, |state, cx| state.refresh_from_disk(cx));
        let lang = current_lang(cx);
        self.message = Some((
            MessageSlot::Config,
            tr(
                lang,
                if changed { TrKey::SettingsReloadDone } else { TrKey::SettingsReloadNoChange },
            )
            .to_string(),
        ));
        cx.notify();
    }

    // -- 내보내기 -----------------------------------------------------------

    fn open_export_select(&mut self, encrypted: bool, cx: &mut Context<Self>) {
        self.message = None;
        let state = self.state.read(cx);
        // 원본과 동일하게 열 때마다 전부 선택된 상태로 초기화한다.
        self.selected_servers = state.servers.iter().map(|s| s.id).collect();
        self.selected_keys = state.keys.iter().map(|k| k.key.id).collect();
        self.include_shortcuts = true;
        self.export_select = Some(encrypted);
        cx.notify();
    }

    fn confirm_export_select(&mut self, cx: &mut Context<Self>) {
        let Some(encrypted) = self.export_select.take() else { return };
        cx.notify();
        let directory = home_dir();
        let suggested = if encrypted { "sshub-export.enc" } else { "sshub-export.json" };
        // NOTE(gpui 0.2.2): 저장 다이얼로그에 확장자 필터 옵션이 없다.
        let receiver = cx.prompt_for_new_path(&directory, Some(suggested));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = receiver.await else { return };
            this.update(cx, |view, cx| {
                if encrypted {
                    view.passphrase
                        .update(cx, |input, cx| input.set_text("", cx));
                    view.passphrase_modal = Some((PassphraseMode::Export, path));
                    cx.notify();
                } else {
                    view.run_export(path, None, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn run_export(&mut self, path: PathBuf, passphrase: Option<String>, cx: &mut Context<Self>) {
        let encrypted = passphrase.is_some();
        let shortcuts: Option<BTreeMap<String, String>> = if self.include_shortcuts {
            Some(self.state.read(cx).settings.shortcuts.clone())
        } else {
            None
        };
        let server_ids: Vec<i64> = self.selected_servers.iter().copied().collect();
        let key_ids: Vec<i64> = self.selected_keys.iter().copied().collect();
        let display = path.display().to_string();
        let task = self.state.update(cx, |state, cx| {
            state.spawn_core(cx, move |core| {
                backup::export_data(
                    &core.store,
                    &core.keys_dir,
                    &path,
                    &ExportOptions {
                        passphrase,
                        shortcuts,
                        server_ids: Some(server_ids),
                        key_ids: Some(key_ids),
                    },
                )
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                let lang = current_lang(cx);
                view.message = Some((MessageSlot::Backup, match result {
                    Ok(()) if encrypted => tr_with(
                        lang,
                        TrKey::SettingsExportEncryptedDone,
                        &[("path", &display)],
                    ),
                    Ok(()) => tr_with(lang, TrKey::SettingsExportDone, &[("path", &display)]),
                    Err(err) => tr_with(
                        lang,
                        TrKey::SettingsExportFail,
                        &[("err", &err.to_string())],
                    ),
                }));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // -- 가져오기 -----------------------------------------------------------

    fn start_import(&mut self, cx: &mut Context<Self>) {
        self.message = None;
        let lang = current_lang(cx);
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr(lang, TrKey::SettingsImportDialogTitle).into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update(cx, |view, cx| view.run_import(path, None, cx)).ok();
        })
        .detach();
    }

    fn run_import(&mut self, path: PathBuf, passphrase: Option<String>, cx: &mut Context<Self>) {
        let retry_path = path.clone();
        let had_passphrase = passphrase.is_some();
        let task = self.state.update(cx, |state, cx| {
            state.spawn_core(cx, move |core| {
                backup::import_data(
                    &mut core.store,
                    &core.keys_dir,
                    &path,
                    passphrase.as_deref(),
                )
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                let lang = current_lang(cx);
                match result {
                    Ok(summary) => {
                        view.message = Some((MessageSlot::Backup, tr_with(
                            lang,
                            TrKey::SettingsImportDone,
                            &[
                                ("sa", &summary.servers_added.to_string()),
                                ("ss", &summary.servers_skipped.to_string()),
                                ("ka", &summary.keys_added.to_string()),
                                ("ks", &summary.keys_skipped.to_string()),
                            ],
                        )));
                        if let Some(shortcuts) = summary.shortcuts {
                            view.replace_shortcuts(shortcuts, cx);
                        }
                    }
                    // "ENCRYPTED" 센티널 — 암호가 필요하다는 뜻이니 물어보고 1회 재시도.
                    // 여기서는 문자열이 아니라 타입으로 판별한다.
                    Err(CoreError::NeedsPassphrase) if !had_passphrase => {
                        view.passphrase
                            .update(cx, |input, cx| input.set_text("", cx));
                        view.passphrase_modal = Some((PassphraseMode::Import, retry_path));
                    }
                    Err(err) => {
                        view.message = Some((MessageSlot::Backup, tr_with(
                            lang,
                            TrKey::SettingsImportFail,
                            &[("err", &err.to_string())],
                        )));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn submit_passphrase(&mut self, cx: &mut Context<Self>) {
        let passphrase = self.passphrase.read(cx).text().to_string();
        if passphrase.is_empty() {
            return;
        }
        let Some((mode, path)) = self.passphrase_modal.take() else { return };
        match mode {
            PassphraseMode::Export => self.run_export(path, Some(passphrase), cx),
            PassphraseMode::Import => self.run_import(path, Some(passphrase), cx),
        }
        self.passphrase.update(cx, |input, cx| input.set_text("", cx));
        cx.notify();
    }

    // -- 단축키 -------------------------------------------------------------

    fn replace_shortcuts(&mut self, shortcuts: BTreeMap<String, String>, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.update_settings(
                |s| {
                    for (action, combo) in &shortcuts {
                        // 백업 번들에는 Electron 시절 표기가 들어 있을 수 있다.
                        let normalized = keymap::canonicalize_combo(combo)
                            .or_else(|| keymap::combo_from_legacy(combo));
                        if let Some(combo) = normalized {
                            if keymap::ACTION_NAMES.contains(&action.as_str()) {
                                s.shortcuts.insert(action.clone(), combo);
                            }
                        }
                    }
                },
                cx,
            );
        });
        self.rebind(cx);
    }

    /// gpui의 `clear_key_bindings`는 위젯 바인딩까지 지우므로 반드시
    /// clear → `ui::init` → `keymap::register_all` 순서로 재등록한다.
    fn rebind(&mut self, cx: &mut Context<Self>) {
        let shortcuts = self.state.read(cx).settings.shortcuts.clone();
        cx.clear_key_bindings();
        crate::ui::init(cx);
        keymap::register_all(cx, &shortcuts);
    }

    /// 단축키 캡처 시작.
    ///
    /// 키를 `on_key_down`으로 받으면 안 된다 — gpui는 **바인딩을 리스너보다 먼저**
    /// 처리하므로(window.rs `dispatch_key_event`), 정작 다시 지정하려는 ⌘T·⌘D
    /// 같은 키는 기존 액션이 먼저 먹어 캡처에 도달하지 못한다.
    /// `intercept_keystrokes`는 그 매칭 앞단에서 가로채므로 어떤 조합이든 받는다.
    /// 이 카드에 표시할 메시지 (다른 카드의 것이면 None).
    /// 입력란의 경로를 목록에 넣는다. 정규화·중복 판정은 코어(`favorite_paths`)가
    /// 하고, 실제로 들어갔을 때만 입력란을 비운다 — 거부된 값은 남겨 두어
    /// 사용자가 고칠 수 있게 한다.
    fn add_favorite_from_input(&mut self, cx: &mut Context<Self>) {
        let raw = self.favorite_input.read(cx).text().to_string();
        if self.add_favorite(&raw, cx) {
            self.favorite_input.update(cx, |input, cx| input.reset(cx));
        }
    }

    fn add_favorite(&mut self, raw: &str, cx: &mut Context<Self>) -> bool {
        let mut added = false;
        self.state.update(cx, |state, cx| {
            state.update_settings(
                |s| added = favorite_paths::add_favorite(&mut s.favorite_paths, raw),
                cx,
            );
        });
        cx.notify();
        added
    }

    fn remove_favorite(&mut self, path: &str, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.update_settings(|s| s.favorite_paths.retain(|p| p != path), cx);
        });
        cx.notify();
    }

    /// 폴더 선택 대화상자로 추가. 여러 개를 골라도 순서대로 전부 넣는다.
    fn browse_favorite_folder(&mut self, cx: &mut Context<Self>) {
        let lang = current_lang(cx);
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some(tr(lang, TrKey::SettingsFavoritePathBrowseTitle).into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else { return };
            this.update(cx, |view, cx| {
                for path in paths {
                    view.add_favorite(&path.display().to_string(), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// 켜지 못하면 설정도 바꾸지 않는다 — 켜진 것처럼 보이는데 동작하지 않는
    /// 상태가 가장 헷갈린다.
    fn set_agent_link(&mut self, on: bool, cx: &mut Context<Self>) {
        let state = app_state(cx);
        let paths = state.read(cx).paths.clone();
        self.message = match agent_broker::set_enabled(on, &paths, cx) {
            Ok(()) => {
                state.update(cx, |state, cx| state.update_settings(|s| s.agent_link = on, cx));
                None
            }
            Err(error) => Some((
                MessageSlot::AgentLink,
                tr_with(
                    current_lang(cx),
                    TrKey::SettingsAgentLinkFailed,
                    &[("error", &error.to_string())],
                ),
            )),
        };
        cx.notify();
    }

    fn message_for(&self, slot: MessageSlot) -> Option<String> {
        self.message
            .as_ref()
            .filter(|(s, _)| *s == slot)
            .map(|(_, text)| text.clone())
    }

    fn start_capture(&mut self, action: &'static str, cx: &mut Context<Self>) {
        self.capturing = Some(action.to_string());
        self.conflict = None;
        let this = cx.entity().downgrade();
        self.capture_sub = Some(cx.intercept_keystrokes(move |event, _window, cx| {
            let keystroke = event.keystroke.clone();
            // 캡처 중에는 어떤 키도 액션으로 흘리지 않는다.
            cx.stop_propagation();
            this.update(cx, |this, cx| {
                this.capture_keystroke(&keystroke.key.clone(), keystroke.unparse(), cx);
            })
            .ok();
        }));
        cx.notify();
    }

    /// 캡처 종료 — 인터셉터를 반드시 놓아 준다. 남겨 두면 앱 전체 키가 먹통이 된다.
    fn end_capture(&mut self) {
        self.capturing = None;
        self.conflict = None;
        self.capture_sub = None;
    }

    fn capture_keystroke(&mut self, key: &str, combo: String, cx: &mut Context<Self>) {
        let Some(action) = self.capturing.clone() else { return };
        if key == "escape" {
            self.end_capture();
            cx.notify();
            return;
        }
        if is_modifier_only(key) {
            return;
        }
        let Some(combo) = keymap::canonicalize_combo(&combo) else { return };
        // 같은 조합이 두 액션에 걸리면 하나가 영영 안 먹는다 — 저장 전에 막는다.
        let conflict = self
            .state
            .read(cx)
            .settings
            .shortcuts
            .iter()
            .find(|(other, existing)| other.as_str() != action && *existing == &combo)
            .map(|(other, _)| other.clone());
        if let Some(other) = conflict {
            self.conflict = Some(other);
            cx.notify();
            return;
        }
        self.state.update(cx, |state, cx| {
            state.update_settings(|s| {
                s.shortcuts.insert(action.clone(), combo.clone());
            }, cx);
        });
        self.end_capture();
        self.rebind(cx);
        cx.notify();
    }
}

/// 카드 하단 인라인 메시지 박스.
fn message_box(message: String, t: &Theme) -> impl IntoElement {
    div()
        .p(px(8.))
        .rounded(px(6.))
        .border_1()
        .border_color(t.border)
        .bg(t.elevated)
        .text_size(px(11.))
        .text_color(t.text)
        .child(message)
}

fn home_dir() -> PathBuf {
    std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/"))
}

// ---------------------------------------------------------------------------
// 렌더
// ---------------------------------------------------------------------------

impl SettingsView {
    fn section(&self, title: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(t.text_muted)
                    .child(title),
            )
            .child(div().flex_1().h(px(1.)).bg(t.border_subtle))
    }

    fn card(&self, cx: &mut Context<Self>) -> gpui::Div {
        let t = theme(cx).clone();
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(14.))
            .rounded(px(8.))
            .border_1()
            .border_color(t.border_subtle)
            .bg(t.surface)
    }

    /// `description`이 `SharedString`인 이유: config 파일 경로처럼 런타임에
    /// 정해지는 값도 이 행으로 보여 준다.
    fn labeled_row(
        &self,
        title: &'static str,
        description: impl Into<SharedString>,
        control: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx).clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    // 글의 최소 폭은 줄바꿈 없는 한 줄 전체다. 0으로 두지 않으면 긴
                    // 설명이 접히지 않고 오른쪽 컨트롤을 카드 밖으로 밀어낸다.
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(12.)).text_color(t.text).child(title))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_muted)
                            .child(description.into()),
                    ),
            )
            .child(div().flex_none().child(control))
    }

    fn stepper(
        &self,
        id: &'static str,
        value: String,
        on_minus: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        on_plus: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx).clone();
        // 위젯 킷에 슬라이더가 없어 스테퍼로 대체한다 (범위는 동일).
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(
                Button::new((id, 0u64), "−")
                    .on_click(cx.listener(move |this, _, _window, cx| on_minus(this, cx))),
            )
            .child(
                div()
                    .w(px(44.))
                    .text_size(px(12.))
                    .text_color(t.text)
                    .child(value),
            )
            .child(
                Button::new((id, 1u64), "+")
                    .on_click(cx.listener(move |this, _, _window, cx| on_plus(this, cx))),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let lang = current_lang(cx);
        let settings = self.state.read(cx).settings.clone();
        let paths = self.state.read(cx).paths.clone();

        // --- SSH Config (접속 정보의 원본) ---
        let config_card = self
            .card(cx)
            .child(self.section("SSH Config", cx))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child(tr(lang, TrKey::SettingsConfigDesc)),
            )
            .child(self.labeled_row(
                tr(lang, TrKey::SettingsConfigPath),
                // 경로를 그대로 보여 준다 — 어느 파일을 열어야 하는지가
                // 이 화면에서 가장 자주 필요한 정보다.
                paths.ssh_config_file.display().to_string(),
                Button::new("reload-config", tr(lang, TrKey::SettingsReload))
                    .on_click(cx.listener(|this, _, _window, cx| this.reload_config(cx))),
                cx,
            ))
            .when_some(self.message_for(MessageSlot::Config), |el, message| {
                el.child(message_box(message, &t))
            });

        // --- Backup ---
        let backup_card = self
            .card(cx)
            .child(self.section("Backup", cx))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child(tr(lang, TrKey::SettingsBackupDesc)),
            )
            .child(self.labeled_row(
                tr(lang, TrKey::CommonExport),
                tr(lang, TrKey::SettingsExportDesc),
                Button::new("export-plain", tr(lang, TrKey::CommonExport)).on_click(cx.listener(
                    |this, _, _window, cx| this.open_export_select(false, cx),
                )),
                cx,
            ))
            .child(self.labeled_row(
                tr(lang, TrKey::SettingsExportWithKeys),
                tr(lang, TrKey::SettingsExportWithKeysDesc),
                Button::new("export-keys", tr(lang, TrKey::SettingsExportWithKeys)).on_click(
                    cx.listener(|this, _, _window, cx| this.open_export_select(true, cx)),
                ),
                cx,
            ))
            .child(self.labeled_row(
                tr(lang, TrKey::CommonImport),
                tr(lang, TrKey::SettingsImportDesc),
                Button::new("import-backup", tr(lang, TrKey::CommonImport))
                    .on_click(cx.listener(|this, _, _window, cx| this.start_import(cx))),
                cx,
            ))
            // 내보내기·가져오기 결과는 이 카드에 뜬다.
            .when_some(self.message_for(MessageSlot::Backup), |el, message| {
                el.child(message_box(message, &t))
            });

        // --- General ---
        let general_card = self
            .card(cx)
            .child(self.section("General", cx))
            .child(self.labeled_row(
                tr(lang, TrKey::SettingsStartMenu),
                tr(lang, TrKey::SettingsStartMenuDesc),
                div().w(px(176.)).child(self.start_page.clone()),
                cx,
            ))
            .child(self.labeled_row(
                tr(lang, TrKey::SettingsLanguage),
                tr(lang, TrKey::SettingsLanguageDesc),
                div().w(px(176.)).child(self.language.clone()),
                cx,
            ));

        // --- Appearance ---
        let current_accent = settings.appearance.accent.to_lowercase();
        // 지연 이터레이터로 두면 cx 빌림이 렌더 끝까지 살아 있어 컴파일되지 않는다.
        let swatches: Vec<_> = ACCENT_PRESETS
            .iter()
            .map(|(name, value)| {
                let hex = format!("#{value:06x}");
                let selected = current_accent == hex;
                div()
                    .id(gpui::SharedString::new_static(name))
                    .size(px(20.))
                    .rounded(px(10.))
                    .border_2()
                    .border_color(if selected { t.text } else { t.border })
                    .bg(gpui::Hsla::from(gpui::rgb(*value)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        let hex = hex.clone();
                        this.accent_input
                            .update(cx, |input, cx| input.set_text(hex.clone(), cx));
                        this.set_accent(hex, cx);
                    }))
            })
            .collect();

        let appearance_card = self
            .card(cx)
            .child(self.section("Appearance", cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(t.text)
                            .child(tr(lang, TrKey::SettingsAccent)),
                    )
                    .children(swatches)
                    .child(div().w(px(96.)).child(self.accent_input.clone())),
            )
            .child(
                // 섹션 제목과 같이 이 파일의 하드코딩 영문 라벨 관습을 따른다
                // (i18n 키를 새로 만들 수 없어 3개 언어 동기화가 불가능).
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(t.text)
                            .child("Terminal font"),
                    )
                    .child(div().w(px(176.)).child(self.term_font.clone())),
            )
            .child(self.labeled_row(
                tr(lang, TrKey::SettingsTermFontSize),
                tr(lang, TrKey::SettingsTermColors),
                self.stepper(
                    "font-size",
                    format!("{}px", settings.appearance.terminal.font_size as i32),
                    |this, cx| this.adjust_font_size(-1.0, cx),
                    |this, cx| this.adjust_font_size(1.0, cx),
                    cx,
                ),
                cx,
            ))
            .child(self.labeled_row(
                tr(lang, TrKey::SettingsUiOpacity),
                tr(lang, TrKey::SettingsPhosphorDesc),
                self.stepper(
                    "translucency",
                    format!("{}%", settings.appearance.translucency),
                    |this, cx| this.adjust_translucency(-5, cx),
                    |this, cx| this.adjust_translucency(5, cx),
                    cx,
                ),
                cx,
            ));

        // --- Shortcuts ---
        let capturing = self.capturing.clone();
        let conflict = self.conflict.clone();
        let shortcut_rows: Vec<_> = keymap::ACTION_NAMES
            .iter()
            .map(|action| {
                let action = *action;
                let combo = settings.shortcuts.get(action).cloned().unwrap_or_default();
                let is_capturing = capturing.as_deref() == Some(action);
                let label = tr(lang, shortcut_label(action));
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(t.text)
                            .child(label),
                    )
                    .when(is_capturing, |el| {
                        el.when_some(conflict.clone(), |el, other| {
                            el.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(t.danger)
                                    .child(tr(lang, shortcut_label(&other))),
                            )
                        })
                    })
                    .child(
                        div()
                            .id(gpui::SharedString::from(format!("shortcut-{action}")))
                            .min_w(px(84.))
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(if is_capturing { t.accent } else { t.border })
                            .bg(if is_capturing { t.accent_wash } else { t.elevated })
                            .text_size(px(12.))
                            .text_color(t.text)
                            .cursor_pointer()
                            .child(if is_capturing {
                                tr(lang, TrKey::SettingsPressKeys).to_string()
                            } else {
                                keymap::display_combo(&combo)
                            })
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.start_capture(action, cx);
                            })),
                    )
            })
            .collect();

        let shortcuts_card = self
            .card(cx)
            .child(self.section("Shortcuts", cx))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child(tr(lang, TrKey::SettingsShortcutsDesc)),
            )
            .children(shortcut_rows);

        // --- Favorite Paths ---
        let favorite_rows: Vec<_> = settings
            .favorite_paths
            .iter()
            .enumerate()
            .map(|(ix, path)| {
                let path_for_remove = path.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(12.))
                            .text_color(t.text)
                            .child(path.clone()),
                    )
                    .child(
                        div()
                            .id(("favorite-remove", ix))
                            .p(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(t.hover))
                            .child(icon(Icon::Trash).color(t.text_disabled))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.remove_favorite(&path_for_remove, cx);
                            })),
                    )
            })
            .collect();
        let favorites_card = self
            .card(cx)
            .child(self.section("Favorite Paths", cx))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child(tr(lang, TrKey::SettingsFavoritePathsDesc)),
            )
            .when(favorite_rows.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_disabled)
                        .child(tr(lang, TrKey::SettingsFavoritePathsEmpty)),
                )
            })
            .children(favorite_rows)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().child(self.favorite_input.clone()))
                    .child(
                        Button::new("favorite-add", tr(lang, TrKey::SettingsFavoritePathAdd))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.add_favorite_from_input(cx);
                            })),
                    )
                    .child(
                        Button::new(
                            "favorite-browse",
                            tr(lang, TrKey::SettingsFavoritePathBrowse),
                        )
                        .on_click(cx.listener(|this, _, _window, cx| {
                            this.browse_favorite_folder(cx);
                        })),
                    ),
            );

        // --- Agent Linking ---
        let agent_link_card = self
            .card(cx)
            .debug_selector(|| "agent-link-card".into())
            .child(self.section("Agent Linking", cx))
            .child(
                Checkbox::new("agent-link", settings.agent_link)
                    .label(tr(lang, TrKey::SettingsAgentLink))
                    .on_toggle(cx.listener(|this, on: &bool, _window, cx| {
                        this.set_agent_link(*on, cx);
                    })),
            )
            .child(
                div()
                    .debug_selector(|| "agent-link-desc".into())
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child(tr(lang, TrKey::SettingsAgentLinkDesc)),
            )
            .child(self.labeled_row(
                tr(lang, TrKey::SettingsAgentLinkLimit),
                tr(lang, TrKey::SettingsAgentLinkLimitDesc),
                div()
                    .debug_selector(|| "agent-link-limit".into())
                    .w(px(176.))
                    .child(self.agent_link_limit.clone()),
                cx,
            ))
            .when_some(self.message_for(MessageSlot::AgentLink), |el, message| {
                el.child(message_box(message, &t))
            });

        // --- System Info (원본과 동일하게 하드코딩 라벨) ---
        let info_line = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_row()
                .gap(px(8.))
                .text_size(px(11.))
                // 라벨 칸은 가장 긴 라벨("version")에 맞춘다. 좁으면 글자가
                // 접혀 "versio / n"처럼 두 줄로 깨진다 — nowrap도 함께 건다.
                .child(
                    div()
                        .w(px(56.))
                        .flex_none()
                        .whitespace_nowrap()
                        .text_color(t.accent)
                        .child(label),
                )
                .child(div().flex_1().text_color(t.text_muted).child(value))
        };
        let info_card = self
            .card(cx)
            .child(self.section("System Info", cx))
            .child(info_line("data", paths.store_file.display().to_string()))
            .child(info_line("keys", paths.keys_dir.display().to_string()))
            // 설정 화면 가장 아래 — 버전은 문제를 알릴 때 가장 먼저 묻는 값이다.
            .child(info_line("version", env!("CARGO_PKG_VERSION").to_string()));

        let content = div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .flex_1()
            .min_w(px(0.))
            .max_w(px(720.))
            .child(config_card)
            .child(backup_card)
            .child(general_card)
            .child(appearance_card)
            .child(shortcuts_card)
            .child(favorites_card)
            .child(agent_link_card)
            .child(info_card);

        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .gap(px(14.))
            .p(px(20.))
            .bg(t.bg)
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(t.text)
                    .child(tr(lang, TrKey::NavSettings)),
            )
            .child(
                div()
                    .id("settings-body")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    // 가로 flex로 감싸 폭(max_w)을 먼저 확정한다. 블록의 자식으로 두면
                    // 높이를 창 전체 폭으로 재서, 넓은 창에서 설명이 카드 밖으로 나간다.
                    .child(div().flex().flex_row().child(content)),
            );

        if let Some(encrypted) = self.export_select {
            root = root.child(self.render_export_select(encrypted, lang, cx));
        }
        if let Some((mode, _)) = self.passphrase_modal.clone() {
            root = root.child(self.render_passphrase_modal(mode, lang, cx));
        }
        root
    }
}

impl SettingsView {
    fn overlay(&self, panel: impl IntoElement, cx: &mut Context<Self>) -> impl IntoElement {
        let backdrop = crate::theme::with_alpha(gpui::black(), 0.45);
        let _ = theme(cx);
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(backdrop)
            .child(panel)
    }

    fn render_export_select(
        &self,
        _encrypted: bool,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx).clone();
        let state = self.state.read(cx);
        let servers = state.servers.clone();
        let keys = state.keys.clone();
        let server_total = servers.len();
        let key_total = keys.len();

        let server_rows: Vec<_> = servers
            .iter()
            .map(|s| {
                let id = s.id;
                let checked = self.selected_servers.contains(&id);
                Checkbox::new(("export-server", id as usize), checked)
                    .label(format!("{}  {}@{}", s.name, s.username, s.host))
                    .on_toggle(cx.listener(move |this, _: &bool, _window, cx| {
                        if !this.selected_servers.remove(&id) {
                            this.selected_servers.insert(id);
                        }
                        cx.notify();
                    }))
            })
            .collect();
        let key_rows: Vec<_> = keys
            .iter()
            .map(|k| {
                let id = k.key.id;
                let checked = self.selected_keys.contains(&id);
                Checkbox::new(("export-key", id as usize), checked)
                    .label(format!("{} ({})", k.key.name, k.key.key_type.as_str()))
                    .on_toggle(cx.listener(move |this, _: &bool, _window, cx| {
                        if !this.selected_keys.remove(&id) {
                            this.selected_keys.insert(id);
                        }
                        cx.notify();
                    }))
            })
            .collect();

        let group_header = |text: String| {
            div()
                .text_size(px(10.))
                .text_color(t.text_muted)
                .child(text)
        };

        let export_disabled = self.selected_servers.is_empty()
            && self.selected_keys.is_empty()
            && !self.include_shortcuts;

        let panel = div()
            .occlude()
            .flex()
            .flex_col()
            .gap(px(10.))
            .w(px(440.))
            .max_h(px(560.))
            .p(px(16.))
            .rounded(px(10.))
            .border_1()
            .border_color(t.border)
            .bg(t.elevated)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(14.))
                            .text_color(t.text)
                            .child(tr(lang, TrKey::SettingsExportSelectTitle)),
                    )
                    .child(
                        div()
                            .id("export-close")
                            .cursor_pointer()
                            .child(icon(Icon::Close))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.export_select = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div().flex().flex_row().justify_end().child(
                    Button::new("export-select-all", tr(lang, TrKey::SettingsSelectAll)).on_click(
                        cx.listener(move |this, _, _window, cx| {
                            // 둘 다 전부 선택된 상태면 해제, 아니면 전부 선택.
                            let all = this.selected_servers.len() == server_total
                                && this.selected_keys.len() == key_total;
                            if all {
                                this.selected_servers.clear();
                                this.selected_keys.clear();
                            } else {
                                let state = this.state.read(cx);
                                this.selected_servers =
                                    state.servers.iter().map(|s| s.id).collect();
                                this.selected_keys =
                                    state.keys.iter().map(|k| k.key.id).collect();
                            }
                            cx.notify();
                        }),
                    ),
                ),
            )
            .child(
                div()
                    .id("export-selection")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(group_header(format!(
                        "{} ({}/{})",
                        tr(lang, TrKey::NavServers),
                        self.selected_servers.len(),
                        server_total
                    )))
                    .children(server_rows)
                    .child(group_header(format!(
                        "SSH Keys ({}/{})",
                        self.selected_keys.len(),
                        key_total
                    )))
                    .children(key_rows),
            )
            .child(
                Checkbox::new("include-shortcuts", self.include_shortcuts)
                    .label(tr(lang, TrKey::SettingsIncludeShortcuts))
                    .on_toggle(cx.listener(|this, checked: &bool, _window, cx| {
                        this.include_shortcuts = *checked;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        Button::new("export-cancel", tr(lang, TrKey::CommonCancel)).on_click(
                            cx.listener(|this, _, _window, cx| {
                                this.export_select = None;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        Button::new("export-confirm", tr(lang, TrKey::CommonExport))
                            .primary()
                            .disabled(export_disabled)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.confirm_export_select(cx)
                            })),
                    ),
            );

        self.overlay(panel, cx)
    }

    fn render_passphrase_modal(
        &self,
        mode: PassphraseMode,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx).clone();
        let hint = match mode {
            PassphraseMode::Export => tr(lang, TrKey::SettingsPassphraseExportHint),
            PassphraseMode::Import => tr(lang, TrKey::SettingsPassphraseImportHint),
        };
        let confirm_label = match mode {
            PassphraseMode::Export => tr(lang, TrKey::CommonExport),
            PassphraseMode::Import => tr(lang, TrKey::SettingsDecrypt),
        };

        let panel = div()
            .occlude()
            .flex()
            .flex_col()
            .gap(px(10.))
            .w(px(360.))
            .p(px(16.))
            .rounded(px(10.))
            .border_1()
            .border_color(t.border)
            .bg(t.elevated)
            .child(
                div()
                    .text_size(px(14.))
                    .text_color(t.text)
                    .child(tr(lang, TrKey::SettingsPassphrase)),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child(hint),
            )
            .child(FormField::bare(self.passphrase.clone()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        Button::new("pph-cancel", tr(lang, TrKey::CommonCancel)).on_click(
                            cx.listener(|this, _, _window, cx| {
                                this.passphrase_modal = None;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        Button::new("pph-confirm", confirm_label)
                            .primary()
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.submit_passphrase(cx)
                            })),
                    ),
            );

        self.overlay(panel, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_with_and_without_hash() {
        assert_eq!(parse_hex_color("#74ade8"), Some(0x74ade8));
        assert_eq!(parse_hex_color("74ade8"), Some(0x74ade8));
        assert_eq!(parse_hex_color("  #A1C181 "), Some(0xa1c181));
    }

    #[test]
    fn rejects_malformed_hex() {
        assert_eq!(parse_hex_color(""), None);
        assert_eq!(parse_hex_color("#fff"), None);
        assert_eq!(parse_hex_color("#gggggg"), None);
        assert_eq!(parse_hex_color("#74ade80"), None);
    }

    #[test]
    fn every_action_has_a_distinct_label() {
        let labels: Vec<TrKey> = keymap::ACTION_NAMES.iter().map(|a| shortcut_label(a)).collect();
        assert_eq!(labels.len(), 11);
        for (i, a) in labels.iter().enumerate() {
            for b in labels.iter().skip(i + 1) {
                assert_ne!(a, b, "단축키 라벨이 중복되면 어떤 행인지 알 수 없다");
            }
        }
    }

    #[test]
    fn font_options_put_the_embedded_family_first_and_scrub_the_rest() {
        let options = font_family_options(vec![
            "Monaco".into(),
            ".SFNS".into(),
            "Menlo".into(),
            "Apple Color Emoji".into(),
            "Menlo".into(),
            ".AppleSystemUIFont".into(),
            crate::fonts::EMBEDDED_FAMILY.into(),
            "  ".into(),
        ]);
        let pairs: Vec<(&str, &str)> = options
            .iter()
            .map(|o| (o.value.as_ref(), o.label.as_ref()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("", crate::fonts::EMBEDDED_FAMILY),
                ("Menlo", "Menlo"),
                ("Monaco", "Monaco"),
            ]
        );
    }

    #[test]
    fn empty_font_value_means_use_the_embedded_default() {
        assert_eq!(font_family_setting(""), None);
        assert_eq!(font_family_setting("   "), None);
        assert_eq!(font_family_setting("Menlo"), Some("Menlo".to_string()));
    }

    #[test]
    fn modifier_only_keys_are_ignored_during_capture() {
        assert!(is_modifier_only("cmd"));
        assert!(is_modifier_only("shift"));
        assert!(!is_modifier_only("t"));
        assert!(!is_modifier_only("escape"));
    }
}
