//! 에이전트 연계 화면 경로: 배지 → 기록 패널, 메뉴 → 확인 → 연결.
//!
//! 에이전트는 소켓에 직접 붙는 가짜다. 임시 디렉터리만 쓴다.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use gpui::{point, px, Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use sshub::session_registry::{registry, SessionRegistry};
use sshub::terminal_workspace::TerminalWorkspace;
use sshub_core::agent_link::PeerStatus;
use sshub_splits::{SessionId, SplitDirection};

struct Agent {
    stream: BufReader<UnixStream>,
    token: String,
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
        let session = self.panes[pane].clone();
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

    fn log_open(&self, cx: &mut VisualTestContext) -> bool {
        self.window.update(cx, |ws, _, _| ws.agent_log_open()).unwrap()
    }
}

#[gpui::test]
fn clicking_the_badge_opens_the_message_log_and_escape_closes_it(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let bounds = fixture.window.update(&mut vcx, |ws, _, _| ws.pane_bounds()[0].1).unwrap();
    // 헤더 오른쪽 끝의 손잡이(⠿) 바로 왼쪽.
    let badge = point(bounds.right() - px(50.), bounds.top() + px(12.));

    vcx.simulate_click(badge, Modifiers::none());
    vcx.run_until_parked();
    assert!(!fixture.log_open(&mut vcx), "에이전트가 없으면 배지도 없다");

    let _agent = fixture.attach(0, "claude", &mut vcx);
    vcx.simulate_click(badge, Modifiers::none());
    vcx.run_until_parked();
    assert!(fixture.log_open(&mut vcx), "소켓에서 온 변화로 배지가 나타나야 한다");

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!fixture.log_open(&mut vcx));
    let status = fixture.registry.update(&mut vcx, |reg, _| {
        reg.agent_broker().unwrap().server().views()[0].status
    });
    assert_eq!(status, PeerStatus::Idle);
}

#[gpui::test]
fn linking_goes_through_the_menu_and_needs_confirmation(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let _agents = [fixture.attach(0, "claude", &mut vcx), fixture.attach(1, "pi", &mut vcx)];
    let links = |vcx: &mut VisualTestContext| {
        fixture.registry.update(vcx, |reg, _| {
            reg.agent_broker().unwrap().server().views()[0].links.len()
        })
    };
    for (answer, expected) in [("escape", 0), ("enter", 1)] {
        let session = fixture.panes[0].clone();
        fixture
            .window
            .update(&mut vcx, |ws, window, cx| {
                ws.open_agent_link_menu(session, point(px(20.), px(60.)), window, cx)
            })
            .unwrap();
        vcx.run_until_parked();
        // 첫 줄은 자기 이름(비활성)이라 첫 선택지는 "pi-1 연결"이다.
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        assert_eq!(links(&mut vcx), 0, "고르기만 해서는 연결되지 않는다");
        vcx.simulate_keystrokes(answer);
        vcx.run_until_parked();
        assert_eq!(links(&mut vcx), expected, "{answer}");
    }
}

#[gpui::test]
fn a_held_message_is_delivered_or_rejected_from_the_log(cx: &mut TestAppContext) {
    let (fixture, mut vcx) = setup(cx);
    let mut claude = fixture.attach(0, "claude", &mut vcx);
    let mut pi = fixture.attach(1, "pi", &mut vcx);
    let (a, b) = (fixture.panes[0].clone(), fixture.panes[1].clone());
    let socket = fixture.registry.update(&mut vcx, |reg, _| {
        let server = reg.agent_broker().unwrap().server();
        server.link(a.as_str(), b.as_str()).unwrap();
        server.socket_path().to_path_buf()
    });

    // 메뉴: 이름(비활성) → 일시 정지 → 매번 확인
    fixture
        .window
        .update(&mut vcx, |ws, window, cx| {
            ws.open_agent_link_menu(a.clone(), point(px(20.), px(60.)), window, cx)
        })
        .unwrap();
    vcx.run_until_parked();
    vcx.simulate_keystrokes("down down enter");
    vcx.run_until_parked();

    let send = |body: &str| {
        let mut stream = BufReader::new(UnixStream::connect(&socket).unwrap());
        let token = &claude.token;
        let request =
            format!(r#"{{"v":1,"op":"send","token":"{token}","to":"pi-1","body":"{body}"}}"#);
        writeln!(stream.get_mut(), "{request}").unwrap();
        let mut reply = String::new();
        stream.read_line(&mut reply).unwrap();
        assert!(reply.contains(r#""confirm":true"#), "{reply}");
    };
    send("거절할 말");
    send("전달할 말");

    fixture.window.update(&mut vcx, |ws, window, cx| ws.open_agent_log(window, cx)).unwrap();
    for selector in ["agent-approve-2", "agent-reject-1"] {
        vcx.run_until_parked();
        let button = vcx.debug_bounds(selector).expect("확인 버튼이 보여야 한다");
        vcx.simulate_click(button.center(), Modifiers::none());
    }
    let read = |agent: &mut Agent| {
        let mut line = String::new();
        agent.stream.read_line(&mut line).unwrap();
        line
    };
    let line = read(&mut pi);
    assert!(line.contains("전달할 말") && !line.contains("거절할 말"), "{line}");
    let line = read(&mut claude);
    assert!(line.contains("거절했습니다"), "{line}");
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
