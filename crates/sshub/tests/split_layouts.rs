//! 분할 레이아웃 저장·불러오기 팝업의 경로. 임시 디렉터리만 쓴다.

use std::time::Duration;

use gpui::{px, size, Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use sshub::session_registry::{registry, SessionRegistry};
use sshub::state::{app_state, AppState};
use sshub::terminal_workspace::TerminalWorkspace;
use sshub_splits::{leaves, SessionId, SplitDirection};

struct Fixture {
    window: WindowHandle<TerminalWorkspace>,
    registry: Entity<SessionRegistry>,
    state: Entity<AppState>,
    dir: tempfile::TempDir,
}

fn setup(cx: &mut TestAppContext) -> (Fixture, VisualTestContext) {
    let dir = tempfile::tempdir().expect("임시 디렉터리");
    let paths = sshub_core::AppPaths::in_dir(dir.path().to_path_buf());
    let (registry, state) = cx.update(|cx| {
        sshub::state::init_with_paths(paths.clone(), cx);
        sshub::theme::init(cx);
        sshub::ui::init(cx);
        sshub::keymap::register_all(cx, &sshub_core::settings::default_shortcuts());
        sshub::session_registry::init(&paths, cx);
        (registry(cx), app_state(cx))
    });
    let window = cx.add_window(|window, cx| TerminalWorkspace::new(window, cx));
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    window
        .update(&mut vcx, |ws, window, cx| ws.split(SplitDirection::Row, window, cx))
        .unwrap();
    vcx.run_until_parked();
    (Fixture { window, registry, state, dir }, vcx)
}

impl Fixture {
    /// 탭마다 그 안의 세션 id들.
    fn tabs(&self, cx: &mut VisualTestContext) -> Vec<Vec<SessionId>> {
        self.window
            .update(cx, |ws, _, _| {
                ws.tabs()
                    .iter()
                    .map(|t| leaves(&t.root).iter().map(|l| l.session_id.clone()).collect())
                    .collect()
            })
            .unwrap()
    }

    fn open(&self, cx: &mut VisualTestContext) -> bool {
        self.window.update(cx, |ws, _, _| ws.layouts_open()).unwrap()
    }

    /// 디스크에 저장된 이름들.
    fn names(&self) -> Vec<String> {
        let path = self.dir.path().join("sshub_settings.json");
        sshub_core::settings::Settings::load(&path)
            .saved_layouts
            .iter()
            .map(|v| v["name"].as_str().unwrap().to_string())
            .collect()
    }
}

fn click(selector: &'static str, vcx: &mut VisualTestContext) {
    let bounds = vcx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}가 보여야 한다"));
    vcx.simulate_click(bounds.center(), Modifiers::none());
    vcx.run_until_parked();
}

#[gpui::test]
fn a_saved_split_opens_as_a_new_tab_without_touching_running_panes(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let before = fixture.tabs(&mut vcx);

    click("tab-bar-layouts", &mut vcx);
    vcx.simulate_input("work");
    click("layout-save", &mut vcx);
    assert_eq!(fixture.names(), ["work"], "처음에 이름이 선택돼 있어 바로 바꿔 쓴다");
    assert!(fixture.open(&mut vcx), "저장된 것이 목록에 보여야 한다");

    click("layout-open-work", &mut vcx);
    assert!(!fixture.open(&mut vcx));
    let after = fixture.tabs(&mut vcx);
    assert_eq!(after.len(), 2);
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1].len(), 2);
    assert!(after[1].iter().all(|id| !before[0].contains(id)), "세션을 공유하면 안 된다");
    fixture.registry.update(&mut vcx, |reg, _| {
        assert!(after.iter().flatten().all(|id| reg.is_live(id)));
    });
}

#[gpui::test]
fn panes_start_in_their_saved_folders(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let folder = fixture.dir.path().canonicalize().unwrap().join("my work");
    std::fs::create_dir(&folder).unwrap();
    let leaf = |label: &str| serde_json::json!({"type":"leaf","sessionId":"","serverId":null,"label":label});
    let layout = serde_json::json!({
        "name": "둘",
        "root": {"type":"split","direction":"column","sizes":[40.0,60.0],"children":[leaf("a"),leaf("b")]},
        "cwds": [folder.to_str(), "/없는/폴더"],
    });
    fixture.state.update(&mut vcx, |state, cx| {
        state.update_settings(|s| s.saved_layouts = vec![serde_json::json!({"새": "형식"}), layout], cx)
    });

    click("tab-bar-layouts", &mut vcx);
    click("layout-open-둘", &mut vcx);
    let opened = fixture.tabs(&mut vcx).pop().unwrap();
    // 셸이 떠서 폴더를 읽을 수 있을 때까지 기다린다.
    std::thread::sleep(Duration::from_millis(300));
    let cwds = opened
        .iter()
        .map(|id| fixture.registry.update(&mut vcx, |reg, cx| reg.local_cwd(id, cx)))
        .collect::<Vec<_>>();
    assert_eq!(cwds[0].as_deref(), folder.to_str());
    assert_eq!(cwds[1], std::env::var("HOME").ok(), "사라진 폴더는 홈에서 연다");

    // 불러온 탭을 다시 저장하면 폴더까지 같은 이름에 덮어쓴다.
    click("tab-bar-layouts", &mut vcx);
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    fixture.state.update(&mut vcx, |state, _| {
        let saved = &state.settings.saved_layouts;
        assert_eq!(saved.len(), 2, "읽을 수 없는 항목도 남겨 둔다");
        assert_eq!(saved[1]["name"], "둘");
        assert_eq!(saved[1]["cwds"][0], folder.to_str().unwrap());
        assert_eq!(saved[1]["root"]["children"][0]["sessionId"], "");
    });
}

#[gpui::test]
fn unnamed_tabs_do_not_overwrite_each_other(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    for _ in 0..2 {
        click("tab-bar-layouts", &mut vcx);
        vcx.simulate_keystrokes("enter escape");
        vcx.run_until_parked();
        assert!(!fixture.open(&mut vcx), "입력창에서 Esc를 눌러도 닫힌다");
    }
    let names = fixture.names();
    assert_eq!(names.len(), 2);
    assert_eq!(names[1], format!("{} 2", names[0]));
}

#[gpui::test]
fn deleting_asks_first_and_does_not_open(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    click("tab-bar-layouts", &mut vcx);
    vcx.simulate_input("old");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();

    click("layout-delete-old", &mut vcx);
    assert_eq!(fixture.names(), ["old"]);
    click("layout-delete-confirm", &mut vcx);
    assert!(fixture.names().is_empty());
    assert_eq!(fixture.tabs(&mut vcx).len(), 1);
    assert!(fixture.open(&mut vcx));
}

#[gpui::test]
fn the_tab_menu_leaves_the_keyboard_in_the_name_field(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let tab = fixture.window.update(&mut vcx, |ws, _, _| ws.tab_bounds()[0].1).unwrap();
    vcx.simulate_mouse_down(tab.center(), gpui::MouseButton::Right, Modifiers::none());
    vcx.run_until_parked();
    // 탭이 하나면 "탭 닫기" 다음으로 고를 수 있는 항목이 이것이다.
    vcx.simulate_keystrokes("down down enter");
    vcx.run_until_parked();
    assert!(fixture.open(&mut vcx));
    vcx.simulate_input("typed");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(fixture.names(), ["typed"]);
}

#[gpui::test]
fn the_button_and_popup_stay_on_screen_when_crowded(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    vcx.simulate_resize(size(px(760.), px(480.)));
    fixture
        .window
        .update(&mut vcx, |ws, window, cx| {
            for _ in 0..11 {
                ws.new_tab(window, cx);
            }
            let tab = ws.tabs()[0].id.clone();
            for n in 0..15 {
                assert!(ws.save_split(&tab, &format!("{n} {}", "긴 이름 ".repeat(12)), cx));
            }
        })
        .unwrap();
    vcx.run_until_parked();
    let button = vcx.debug_bounds("tab-bar-layouts").unwrap();
    assert!(button.right() <= px(760.), "{button:?}");
    click("tab-bar-layouts", &mut vcx);
    let popup = vcx.debug_bounds("layouts-popup").unwrap();
    assert!(popup.top() >= px(0.) && popup.bottom() <= px(480.), "{popup:?}");
    assert!(popup.left() >= px(0.) && popup.right() <= px(760.), "{popup:?}");
    let name = sshub_splits::clean_name(&format!("0 {}", "긴 이름 ".repeat(12))).unwrap();
    let trash = vcx.debug_bounds(format!("layout-delete-{name}").leak()).unwrap();
    assert!(trash.right() < popup.right(), "긴 이름이 버튼을 밀어내면 안 된다: {trash:?}");
}
