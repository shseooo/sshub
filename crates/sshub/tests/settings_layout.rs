//! 설정 카드의 설명이 카드 안에 머무는지. 넓은 창에서 카드 높이를 창 전체 폭
//! 기준으로 재는 바람에, 두 줄로 접힌 설명이 테두리 밖으로 나간 적이 있다.

use gpui::{px, size, TestAppContext, VisualTestContext};
use sshub::views::settings_page::SettingsView;

#[gpui::test]
fn card_contents_stay_inside_at_any_window_width(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("임시 디렉터리");
    let paths = sshub_core::AppPaths::in_dir(dir.path().to_path_buf());
    cx.update(|cx| {
        sshub::state::init_with_paths(paths.clone(), cx);
        sshub::theme::init(cx);
        sshub::ui::init(cx);
        sshub::session_registry::init(&paths, cx);
    });
    let window = cx.add_window(|window, cx| SettingsView::new(window, cx));
    let mut vcx = VisualTestContext::from_window(window.into(), cx);

    for width in [560., 760., 900., 1400., 2400.] {
        vcx.simulate_resize(size(px(width), px(3000.)));
        vcx.run_until_parked();
        let card = vcx.debug_bounds("agent-link-card").expect("카드");
        let desc = vcx.debug_bounds("agent-link-desc").expect("설명");
        // 카드 안쪽 여백 14px.
        assert!(
            desc.bottom() + px(14.) <= card.bottom() && desc.right() + px(14.) <= card.right(),
            "창 폭 {width}: 설명 {desc:?}이 카드 {card:?} 밖으로 나갔다"
        );
        // 긴 설명이 오른쪽 선택 상자를 밀어내거나 찌그러뜨리면 안 된다.
        let limit = vcx.debug_bounds("agent-link-limit").expect("건수 선택");
        assert!(
            limit.right() + px(14.) <= card.right()
                && limit.bottom() + px(14.) <= card.bottom()
                && limit.size.width == px(176.),
            "창 폭 {width}: 건수 선택 {limit:?}이 카드 {card:?}에 맞지 않는다"
        );
    }
}
