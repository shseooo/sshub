//! 에이전트 연계 화면 경로: 배지 → 기록 패널, 메뉴 → 확인 → 연결.
//!
//! 에이전트는 소켓에 직접 붙는 가짜다. 임시 디렉터리만 쓴다.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use gpui::{px, size, Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use sshub::session_registry::{registry, SessionRegistry};
use sshub::terminal_workspace::TerminalWorkspace;
use sshub_core::agent_link::PeerStatus;
use sshub_splits::{SessionId, SplitDirection};

/// 끊으면 에이전트가 떠난 것이 되므로 테스트가 끝날 때까지 쥐고 있는다.
struct Agent {
    stream: BufReader<UnixStream>,
    token: String,
}

impl Agent {
    fn call(&mut self, op: &str, cx: &mut VisualTestContext) {
        writeln!(self.stream.get_mut(), r#"{{"v":1,"token":"{}",{op}}}"#, self.token).unwrap();
        self.stream.read_line(&mut String::new()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        cx.run_until_parked();
    }
}

struct Fixture {
    window: WindowHandle<TerminalWorkspace>,
    registry: Entity<SessionRegistry>,
    /// 화면 순서(좌→우)의 pane 둘.
    panes: Vec<SessionId>,
    _dir: tempfile::TempDir,
}

fn setup(cx: &mut TestAppContext) -> (Fixture, VisualTestContext) {
    let dir = tempfile::tempdir().expect("임시 디렉터리");
    let paths = sshub_core::AppPaths::in_dir(dir.path().to_path_buf());
    let ctl = dir.path().join("sshub-ctl");
    std::fs::write(&ctl, "").unwrap();
    let registry = cx.update(|cx| {
        sshub::state::init_with_paths(paths.clone(), cx);
        sshub::theme::init(cx);
        sshub::ui::init(cx);
        sshub::keymap::register_all(cx, &sshub_core::settings::default_shortcuts());
        sshub::session_registry::init(&paths, cx);
        registry(cx)
    });
    registry.update(cx, |reg, cx| reg.start_agents(&paths, ctl, cx)).unwrap();
    let window = cx.add_window(|window, cx| TerminalWorkspace::new(window, cx));
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    window
        .update(&mut vcx, |ws, window, cx| ws.split(SplitDirection::Row, window, cx))
        .unwrap();
    vcx.run_until_parked();
    let panes = window
        .update(&mut vcx, |ws, _, _| ws.pane_bounds().into_iter().map(|(id, _)| id).collect())
        .unwrap();
    (Fixture { window, registry, panes, _dir: dir }, vcx)
}

impl Fixture {
    fn attach(&self, pane: usize, kind: &str, cx: &mut VisualTestContext) -> Agent {
        self.attach_session(self.panes[pane].clone(), kind, cx)
    }

    fn attach_session(&self, session: SessionId, kind: &str, cx: &mut VisualTestContext) -> Agent {
        let (token, socket) = self.registry.update(cx, |reg, _| {
            let server = reg.agent_broker().unwrap().server();
            (server.register(session.as_str()), server.socket_path().to_path_buf())
        });
        let mut stream = BufReader::new(UnixStream::connect(socket).unwrap());
        stream.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let request = format!(r#"{{"v":1,"op":"wait","token":"{token}","agent":"{kind}"}}"#);
        writeln!(stream.get_mut(), "{request}").unwrap();
        stream.read_line(&mut String::new()).unwrap();
        // 변경 신호는 응답보다 조금 늦게 다른 스레드에서 온다.
        std::thread::sleep(Duration::from_millis(50));
        cx.run_until_parked();
        Agent { stream, token }
    }

    /// `pane` 헤더에 있는 요소의 선택자.
    fn header(&self, pane: usize, prefix: &str) -> &'static str {
        format!("{prefix}-{}", self.panes[pane].as_str()).leak()
    }

    fn log_open(&self, cx: &mut VisualTestContext) -> bool {
        self.window.update(cx, |ws, _, _| ws.agent_log_open()).unwrap()
    }
}

#[gpui::test]
fn clicking_the_badge_opens_the_message_log_and_escape_closes_it(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let badge = fixture.header(0, "agent-badge");
    assert!(vcx.debug_bounds(badge).is_none(), "에이전트가 없으면 배지도 없다");

    let _agent = fixture.attach(0, "claude", &mut vcx);
    click(badge, &mut vcx);
    assert!(fixture.log_open(&mut vcx), "소켓에서 온 변화로 배지가 나타나야 한다");

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!fixture.log_open(&mut vcx));
    let status = fixture.registry.update(&mut vcx, |reg, _| {
        reg.agent_broker().unwrap().server().views()[0].status
    });
    assert_eq!(status, PeerStatus::Idle);
}

fn click(selector: &'static str, vcx: &mut VisualTestContext) {
    let bounds = vcx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}가 보여야 한다"));
    vcx.simulate_click(bounds.center(), Modifiers::none());
    vcx.run_until_parked();
}

#[gpui::test]
fn the_popup_links_pauses_and_unlinks_without_closing(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let _agents = [fixture.attach(0, "claude", &mut vcx), fixture.attach(1, "pi", &mut vcx)];
    // 연결마다 멈췄는지.
    let links = |vcx: &mut VisualTestContext| {
        fixture.registry.update(vcx, |reg, _| {
            let views = reg.agent_broker().unwrap().server().views();
            views[0].links.iter().map(|link| link.held).collect::<Vec<_>>()
        })
    };
    let open = |vcx: &mut VisualTestContext| {
        fixture.window.update(vcx, |ws, _, _| ws.agent_links_open()).unwrap()
    };
    click(fixture.header(0, "agent-links"), &mut vcx);
    click("agent-connect-pi-1", &mut vcx);
    assert!(links(&mut vcx).is_empty(), "고르기만 해서는 연결되지 않는다");
    click("agent-link-confirm", &mut vcx);
    assert_eq!(links(&mut vcx), [false]);
    click("agent-hold-pi-1", &mut vcx);
    assert_eq!(links(&mut vcx), [true]);
    click("agent-hold-pi-1", &mut vcx);
    assert_eq!(links(&mut vcx), [false]);
    click("agent-unlink-pi-1", &mut vcx);
    assert!(links(&mut vcx).is_empty());
    // `debug_bounds`는 사라진 요소도 기억하므로 눌러서 확인한다.
    click("agent-connect-pi-1", &mut vcx);
    click("agent-link-confirm", &mut vcx);
    assert_eq!(links(&mut vcx), [false], "다시 연결할 수 있다");
    assert!(open(&mut vcx));

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!open(&mut vcx));

    click(fixture.header(0, "agent-links"), &mut vcx);
    click("agent-links-log", &mut vcx);
    assert!(fixture.log_open(&mut vcx) && !open(&mut vcx));
}

#[gpui::test]
fn the_popup_stays_on_screen_with_many_agents(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    vcx.simulate_resize(size(px(760.), px(480.)));
    let mut agents = vec![fixture.attach(0, "claude", &mut vcx)];
    for n in 0..15 {
        agents.push(fixture.attach_session(SessionId::new(format!("other-{n}")), "pi", &mut vcx));
    }
    let me = fixture.panes[0].clone();
    fixture.registry.update(&mut vcx, |reg, _| {
        let server = reg.agent_broker().unwrap().server();
        for n in 3..8 {
            server.link(me.as_str(), &format!("other-{n}")).unwrap();
        }
    });
    click(fixture.header(0, "agent-links"), &mut vcx);
    let popup = vcx.debug_bounds("agent-links-popup").unwrap();
    assert!(popup.top() >= px(0.) && popup.bottom() <= px(480.), "{popup:?}");
    assert!(popup.left() >= px(0.) && popup.right() <= px(760.), "{popup:?}");
    let first = vcx.debug_bounds("agent-hold-pi-4").unwrap();
    let second = vcx.debug_bounds("agent-hold-pi-5").unwrap();
    assert!(second.top() > first.bottom(), "상자가 눌려 겹치면 안 된다");
    for button in [first, vcx.debug_bounds("agent-unlink-pi-4").unwrap()] {
        assert!(button.right() < popup.right() && button.left() > popup.left(), "{button:?}");
    }

    // 맨 아래 상대를 고르면 그 밑에 펼쳐지는 버튼까지 보여야 한다.
    let at = popup.center();
    vcx.simulate_event(gpui::ScrollWheelEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-5000.))),
        ..Default::default()
    });
    vcx.run_until_parked();
    let last = vcx.debug_bounds("agent-connect-pi-15").unwrap();
    assert!(last.bottom() < popup.bottom(), "끝까지 내렸다: {last:?} {popup:?}");
    click("agent-connect-pi-15", &mut vcx);
    let popup = vcx.debug_bounds("agent-links-popup").unwrap();
    let confirm = vcx.debug_bounds("agent-link-confirm").unwrap();
    assert!(confirm.bottom() <= popup.bottom() - px(12.), "{confirm:?} {popup:?}");
    click("agent-link-confirm", &mut vcx);
    let linked = fixture.registry.update(&mut vcx, |reg, _| {
        reg.agent_broker().unwrap().server().views()[0].links.len()
    });
    assert_eq!(linked, 6);
}

/// 상대가 몇이든 — 펼치면서 비로소 넘치는 경우까지 — 확인 버튼이 바로 보여야 한다.
#[gpui::test]
fn choosing_the_last_agent_shows_its_buttons(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    vcx.simulate_resize(size(px(760.), px(480.)));
    let mut agents = vec![fixture.attach(0, "claude", &mut vcx)];
    for n in 1..=10 {
        agents.push(fixture.attach_session(SessionId::new(format!("other-{n}")), "pi", &mut vcx));
        click(fixture.header(0, "agent-links"), &mut vcx);
        let popup = vcx.debug_bounds("agent-links-popup").unwrap();
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: popup.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-5000.))),
            ..Default::default()
        });
        vcx.run_until_parked();
        click(format!("agent-connect-pi-{n}").leak(), &mut vcx);
        let popup = vcx.debug_bounds("agent-links-popup").unwrap();
        let confirm = vcx.debug_bounds("agent-link-confirm").unwrap();
        assert!(
            confirm.top() > popup.top() && confirm.bottom() <= popup.bottom() - px(12.),
            "{n}: {confirm:?} {popup:?}"
        );
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
    }
}

#[gpui::test]
fn the_last_prompt_opens_a_list_to_copy_from(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    vcx.simulate_resize(size(px(760.), px(480.)));
    let mut agent = fixture.attach(0, "claude", &mut vcx);
    let line = fixture.header(0, "agent-prompt");
    assert!(vcx.debug_bounds(line).is_none(), "친 말이 없으면 자리를 차지하지 않는다");
    for n in 0..20 {
        let text = format!("{n}번째 지시 {}", "길게 ".repeat(60));
        agent.call(&format!(r#""op":"prompt","text":"{text}""#), &mut vcx);
    }
    agent.call(r#""op":"prompt","text":"첫 줄\n둘째 줄""#, &mut vcx);
    let open =
        |vcx: &mut VisualTestContext| fixture.window.update(vcx, |ws, _, _| ws.prompts_open()).unwrap();

    // 긴 프롬프트가 다른 단추를 헤더 밖으로 밀어내면 안 된다.
    let pane = fixture.window.update(&mut vcx, |ws, _, _| ws.pane_bounds()[0].1).unwrap();
    let links = vcx.debug_bounds(fixture.header(0, "agent-links")).unwrap();
    assert!(links.right() <= pane.right(), "{links:?} {pane:?}");

    click(line, &mut vcx);
    assert!(open(&mut vcx));
    let popup = vcx.debug_bounds("agent-prompts-popup").unwrap();
    assert!(popup.top() >= px(0.) && popup.bottom() <= px(480.), "{popup:?}");
    assert!(popup.left() >= px(0.) && popup.right() <= px(760.), "{popup:?}");
    let (first, second) =
        (vcx.debug_bounds("agent-prompt-row-0").unwrap(), vcx.debug_bounds("agent-prompt-row-1").unwrap());
    assert!(second.top() >= first.bottom() && first.right() < popup.right(), "{first:?} {second:?}");

    click("agent-prompt-copy-0", &mut vcx);
    assert!(!open(&mut vcx));
    let copied = vcx.update(|_, cx| cx.read_from_clipboard()).and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("첫 줄\n둘째 줄"));

    click(line, &mut vcx);
    let prompts = |vcx: &mut VisualTestContext| {
        fixture.registry.update(vcx, |reg, _| {
            reg.agent_broker().unwrap().server().prompts(fixture.panes[0].as_str())
        })
    };
    let trash = vcx.debug_bounds("agent-prompt-delete-0").unwrap();
    assert!(trash.right() < popup.right(), "{trash:?}");
    assert_eq!(prompts(&mut vcx).len(), 21);
    click("agent-prompt-delete-0", &mut vcx);
    click("agent-prompt-delete-0", &mut vcx);
    let left = prompts(&mut vcx);
    assert_eq!(left.len(), 19);
    assert!(left.last().unwrap().starts_with("18번째"), "최신 것부터 지웠다");
    assert!(open(&mut vcx), "이어서 지울 수 있게 열어 둔다");
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!open(&mut vcx));
}

#[gpui::test]
fn every_installed_agent_has_a_start_icon_inside_the_header(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    fixture
        .window
        .update(&mut vcx, |ws, _, cx| {
            ws.set_installed_agents(vec![
                ("claude", "Claude Code"),
                ("pi", "pi"),
                ("opencode", "opencode"),
                ("codex", "Codex"),
            ]);
            cx.notify();
        })
        .unwrap();
    vcx.run_until_parked();
    let pane = fixture.window.update(&mut vcx, |ws, _, _| ws.pane_bounds()[0].1).unwrap();
    for icon in ["agent-start-claude", "agent-start-pi", "agent-start-opencode", "agent-start-codex"] {
        let bounds = vcx.debug_bounds(fixture.header(0, icon)).expect(icon);
        assert!(pane.contains(&bounds.origin) && pane.contains(&bounds.bottom_right()), "{icon}");
    }
}

#[gpui::test]
fn the_delivery_limit_from_settings_reaches_open_links(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let _a = fixture.attach(0, "claude", &mut vcx);
    let _b = fixture.attach(1, "pi", &mut vcx);
    let (a, b) = (fixture.panes[0].clone(), fixture.panes[1].clone());
    fixture.registry.update(&mut vcx, |reg, _| {
        reg.agent_broker().unwrap().server().link(a.as_str(), b.as_str()).unwrap();
    });
    for (limit, budget) in [(20, Some(20)), (0, None)] {
        vcx.update(|_, cx| {
            sshub::state::app_state(cx)
                .update(cx, |state, cx| state.update_settings(|s| s.agent_link_limit = limit, cx));
            sshub::agent_broker::apply_limit(cx);
        });
        let views =
            fixture.registry.update(&mut vcx, |reg, _| reg.agent_broker().unwrap().server().views());
        assert_eq!((views[0].links[0].budget, views[0].links[0].held), (budget, false));
    }
}
