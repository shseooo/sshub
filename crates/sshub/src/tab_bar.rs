//! 탭 스트립 (DESIGN-terminal.md §5).
//!
//! 표시 이름은 `tab_title`(= `tab.name ?? 첫 leaf.label`) 규칙을 따른다.
//! 드래그 의미는 소스에 따라 다르다:
//! - 탭 → 탭바: 순서 변경 (`reorder_tabs`)
//! - 탭 → pane: 탭 병합 (`merge_tab`)
//! - pane → 탭바: 분리해 새 탭 (`detach_pane`)
//! - pane → pane: 이동 (`move_pane`)

use std::collections::HashSet;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    canvas, div, px, AnyElement, App, AppContext as _, Bounds, CursorStyle, Entity, InteractiveElement, IntoElement,
    ClickEvent, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, Window,
};
use sshub_splits::{tab_title, TabId, TerminalTab};

use crate::assets::SvgIcon;
use crate::split_view::{element_id, ActiveTabDrag, DragGhost, GeometryRef, PaneDrag, TabDrag};
use crate::theme::Theme;
use crate::ui::tooltip::TextTooltip;
use crate::ui::{icon_button, TextInput};

pub const TAB_BAR_HEIGHT: f32 = 30.0;
/// 삽입 위치 캐럿의 두께.
const CARET_WIDTH: f32 = 2.0;

pub type TabCallback = Box<dyn Fn(TabId, &mut Window, &mut App)>;
pub type BarCallback = Box<dyn Fn(&mut Window, &mut App)>;
pub type BarPointCallback = Box<dyn Fn(Point<Pixels>, &mut Window, &mut App)>;
pub type TabDropCallback = Box<dyn Fn(TabDrag, &mut Window, &mut App)>;
pub type PaneDropCallback = Box<dyn Fn(PaneDrag, &mut Window, &mut App)>;
/// 우클릭 — 포인터의 **창 좌표**를 그대로 넘긴다(컨텍스트 메뉴가 거기 뜬다).
pub type TabMenuCallback = Box<dyn Fn(TabId, Point<Pixels>, &mut Window, &mut App)>;
/// 드래그가 탭바 위를 지나간다 — 창 좌표 x, 탭바 밖이면 `None`.
pub type BarDragCallback = Box<dyn Fn(Option<Pixels>, &mut Window, &mut App)>;

pub struct TabBarHandlers {
    pub select: TabCallback,
    pub close: TabCallback,
    /// 더블클릭 — 인라인 이름 변경 시작.
    pub rename: TabCallback,
    /// 우클릭 — 탭 컨텍스트 메뉴. **활성 탭을 바꾸지 않는다**.
    pub context_menu: TabMenuCallback,
    pub new_tab: BarCallback,
    /// 분할 레이아웃 저장·불러오기 — 누른 자리(창 좌표)에 팝업이 뜬다.
    pub layouts: BarPointCallback,
    /// 드래그 시작 — 커서를 따라다닐 미리보기를 띄운다(`crate::drag_ghost`).
    pub drag_start: TabCallback,
    /// 드래그가 탭바 위를 지날 때 — 삽입 표시(캐럿)의 위치를 정한다.
    pub drag_over_bar: BarDragCallback,
    /// 드롭 지점은 워크스페이스가 현재 마우스 위치에서 삽입 경계로 환산한다.
    pub drop_tab: TabDropCallback,
    pub drop_pane: PaneDropCallback,
}

pub struct TabBarCtx<'a> {
    pub tabs: &'a [TerminalTab],
    pub active: Option<&'a TabId>,
    pub broadcast: &'a HashSet<TabId>,
    /// 이름을 편집 중인 탭과 그 입력 위젯.
    pub renaming: Option<(&'a TabId, &'a Entity<TextInput>)>,
    pub geometry: GeometryRef,
    /// 지금 놓으면 탭이 들어갈 자리 (0..=len). 그 경계에 캐럿을 그린다.
    pub insert_at: Option<usize>,
    pub layouts_tooltip: SharedString,
    pub handlers: Rc<TabBarHandlers>,
    pub theme: &'a Theme,
}

/// 드롭 x좌표 → 삽입 경계(0..=len). 탭의 왼쪽 절반이면 그 앞, 오른쪽 절반이면
/// 그 뒤. `reorder_tabs`/`insert_at_index`가 기대하는 **원본 배열 기준** 경계다.
pub fn drop_boundary(tabs: &[(TabId, Bounds<Pixels>)], x: Pixels) -> usize {
    for (index, (_, bounds)) in tabs.iter().enumerate() {
        if f32::from(x) < f32::from(bounds.center().x) {
            return index;
        }
    }
    tabs.len()
}

pub fn render_tab_bar(ctx: &TabBarCtx<'_>) -> AnyElement {
    let theme = ctx.theme;
    let mut strip = div()
        .id("tab-bar")
        .flex()
        .flex_row()
        .items_center()
        .h(px(TAB_BAR_HEIGHT))
        .flex_1()
        .min_w(px(0.0))
        .bg(theme.surface)
        .border_b_1()
        .border_color(theme.border)
        .overflow_hidden();

    for (index, tab) in ctx.tabs.iter().enumerate() {
        if ctx.insert_at == Some(index) {
            strip = strip.child(insert_caret(theme));
        }
        strip = strip.child(render_tab(tab, ctx));
    }
    // 맨 뒤에 놓는 경우 — 마지막 탭 **뒤**에 선다.
    if ctx.insert_at == Some(ctx.tabs.len()) {
        strip = strip.child(insert_caret(theme));
    }

    let new_tab = ctx.handlers.clone();
    strip = strip.child(
        div()
            .id("tab-bar-new")
            .flex_shrink_0()
            .px_2()
            .py_1()
            .text_sm()
            .text_color(theme.text_muted)
            .cursor(CursorStyle::PointingHand)
            .hover(|s| s.text_color(theme.text))
            .child("+")
            .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                (new_tab.new_tab)(window, cx);
            }),
    );

    // 탭 사이 빈 공간도 드롭 대상 — 끝으로 옮기거나 분리할 때 쓴다.
    let drop_tab = ctx.handlers.clone();
    let drop_pane = ctx.handlers.clone();
    let over_tab = ctx.handlers.clone();
    let over_pane = ctx.handlers.clone();
    let strip = strip
        .child(div().flex_grow().h_full())
        // `on_drag_move`는 히트박스와 무관하게 **모든** 이동에서 불린다.
        // 그래서 탭바 위인지는 여기서 직접 판정한다 — 벗어나면 `None`을 보내
        // 캐럿을 지운다(pane 위로 갔을 때 미리보기가 둘이 되지 않게).
        .on_drag_move::<TabDrag>(move |event, window, cx| {
            let at = event.bounds.contains(&event.event.position);
            (over_tab.drag_over_bar)(at.then_some(event.event.position.x), window, cx);
        })
        .on_drag_move::<PaneDrag>(move |event, window, cx| {
            let at = event.bounds.contains(&event.event.position);
            (over_pane.drag_over_bar)(at.then_some(event.event.position.x), window, cx);
        })
        .on_drop::<TabDrag>(move |drag, window, cx| {
            (drop_tab.drop_tab)(drag.clone(), window, cx);
        })
        .on_drop::<PaneDrag>(move |drag, window, cx| {
            (drop_pane.drop_pane)(drag.clone(), window, cx);
        });

    // 탭 스트립 밖에 둔다 — 안에 두면 탭이 많을 때 잘려서 누를 수 없다.
    let layouts = ctx.handlers.clone();
    let layouts = div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(TAB_BAR_HEIGHT))
        .px_1()
        .bg(theme.surface)
        .border_b_1()
        .border_color(theme.border)
        .child(
            icon_button(
                "tab-bar-layouts",
                SvgIcon::Layout,
                theme.text_muted,
                ctx.layouts_tooltip.clone(),
                theme,
            )
            .debug_selector(|| "tab-bar-layouts".into())
            .on_click(move |event, window, cx| (layouts.layouts)(event.position(), window, cx)),
        );
    div().flex().flex_row().w_full().flex_shrink_0().child(strip).child(layouts).into_any_element()
}

/// 삽입 위치 캐럿.
///
/// 폭을 좌우 음수 마진으로 상쇄해 **레이아웃을 밀지 않는다** — 캐럿이 움직일
/// 때마다 탭이 2px씩 흔들리면 어디에 놓이는지가 오히려 읽기 어려워진다.
fn insert_caret(theme: &Theme) -> AnyElement {
    div()
        .w(px(CARET_WIDTH))
        .mx(px(-CARET_WIDTH / 2.0))
        .h_full()
        .flex_shrink_0()
        .bg(theme.accent)
        .into_any_element()
}

fn render_tab(tab: &TerminalTab, ctx: &TabBarCtx<'_>) -> AnyElement {
    let theme = ctx.theme;
    let active = ctx.active == Some(&tab.id);
    let broadcasting = ctx.broadcast.contains(&tab.id);
    let title = SharedString::from(tab_title(tab).to_string());

    let geometry = ctx.geometry.clone();
    let record_id = tab.id.clone();
    let record = canvas(
        move |bounds, _window, _cx| {
            let mut geometry = geometry.borrow_mut();
            geometry.tabs.retain(|(id, _)| *id != record_id);
            geometry.tabs.push((record_id.clone(), bounds));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full();

    let renaming = ctx
        .renaming
        .filter(|(id, _)| *id == &tab.id)
        .map(|(_, input)| input.clone());

    let label: AnyElement = match renaming {
        Some(input) => div().w(px(120.0)).child(input).into_any_element(),
        // `truncate` = overflow-hidden + nowrap + ellipsis. nowrap이 없으면 긴
        // 이름이 두 줄로 접혀 탭 높이를 밀어낸다(실제 증상).
        None => div()
            .max_w(px(180.0))
            .truncate()
            .text_sm()
            .text_color(if active { theme.text } else { theme.text_muted })
            .child(title.clone())
            .into_any_element(),
    };

    let handlers = ctx.handlers.clone();
    let select_id = tab.id.clone();
    let rename_id = tab.id.clone();
    let close_handlers = ctx.handlers.clone();
    let close_id = tab.id.clone();
    let menu_handlers = ctx.handlers.clone();
    let menu_id = tab.id.clone();
    let drop_tab = ctx.handlers.clone();
    let drop_pane = ctx.handlers.clone();
    let drag_start = ctx.handlers.clone();
    let ghost = title.clone();

    let tooltip_title = title.clone();
    let mut root = div()
        .id(element_id("tab", tab.id.as_str()))
        // 이름이 잘렸을 때 전체를 볼 수 있게 — gpui가 500ms 호버 지연을 준다.
        .tooltip(move |_window, cx| TextTooltip::view(tooltip_title.clone(), cx))
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .px_2()
        .h_full()
        .border_r_1()
        .border_color(theme.border)
        .cursor(CursorStyle::PointingHand)
        .when(active, |el| el.bg(theme.selected))
        .child(record)
        .child(label)
        // 선택은 **클릭**(버튼 뗌) 시점에 한다. 누르자마자 활성화하면 탭을 끌어
        // 다른 탭의 pane에 떨어뜨릴 때 이미 그 탭이 활성이라 "자기 자신에게
        // 병합"이 되어 아무 일도 일어나지 않는다. gpui는 드래그가 시작되면
        // pending mouse-down을 가져가므로 드래그 중에는 클릭이 발생하지 않는다.
        .on_click(move |event: &ClickEvent, window, cx| {
            let double = matches!(event, ClickEvent::Mouse(m) if m.down.click_count >= 2);
            if double {
                (handlers.rename)(rename_id.clone(), window, cx);
            } else {
                (handlers.select)(select_id.clone(), window, cx);
            }
        })
        // 우클릭은 선택을 건드리지 않는다 — 활성 탭을 바꾸면 "다른 탭 닫기"의
        // 대상이 눈으로 본 탭과 달라 보이고, 마우스 다운 시점 선택은 드래그도
        // 망가뜨린다(위 on_click 주석 참고).
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                (menu_handlers.context_menu)(menu_id.clone(), event.position, window, cx);
            },
        )
        .on_drag(
            TabDrag {
                tab_id: tab.id.clone(),
            },
            move |payload: &TabDrag, _offset, window, cx| {
                // 창 밖/다른 창으로의 드롭은 `on_drop`을 타지 않는다. 창 셸이
                // mouse-up에서 페이로드를 다시 볼 수 있게 여기서 남겨 둔다.
                cx.set_global(ActiveTabDrag(payload.tab_id.clone()));
                (drag_start.drag_start)(payload.tab_id.clone(), window, cx);
                let label = ghost.clone();
                cx.new(|_| DragGhost { label })
            },
        )
        .on_drop::<TabDrag>(move |drag, window, cx| {
            (drop_tab.drop_tab)(drag.clone(), window, cx);
        })
        .on_drop::<PaneDrag>(move |drag, window, cx| {
            (drop_pane.drop_pane)(drag.clone(), window, cx);
        });

    if broadcasting {
        // 브로드캐스트 배지 (§6) — 문자열을 늘리지 않기 위해 글리프만 쓴다.
        root = root.child(
            div()
                .text_xs()
                .text_color(theme.accent)
                .child("⇉"),
        );
    }

    root.child(
        div()
            .id(element_id("tab-close", tab.id.as_str()))
            .px_1()
            .text_xs()
            .text_color(theme.text_disabled)
            .hover(|s| s.text_color(theme.danger))
            .child("×")
            .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                // 닫기 클릭이 탭 선택까지 일으키면 방금 닫은 탭이 잠깐 활성화된다.
                cx.stop_propagation();
                (close_handlers.close)(close_id.clone(), window, cx);
            }),
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    fn tab_bounds(ids: &[&str]) -> Vec<(TabId, Bounds<Pixels>)> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| {
                (
                    TabId::new(*id),
                    Bounds::new(
                        point(px(i as f32 * 100.0), px(0.0)),
                        size(px(100.0), px(30.0)),
                    ),
                )
            })
            .collect()
    }

    #[test]
    fn drop_boundary_splits_each_tab_at_its_midpoint() {
        let tabs = tab_bounds(&["a", "b", "c"]);
        assert_eq!(drop_boundary(&tabs, px(10.0)), 0, "첫 탭 왼쪽 절반 → 맨 앞");
        assert_eq!(drop_boundary(&tabs, px(60.0)), 1, "첫 탭 오른쪽 절반 → a 뒤");
        assert_eq!(drop_boundary(&tabs, px(140.0)), 1, "두 번째 탭 왼쪽 절반");
        assert_eq!(drop_boundary(&tabs, px(160.0)), 2);
        assert_eq!(drop_boundary(&tabs, px(999.0)), 3, "빈 공간 → 맨 뒤");
        assert_eq!(drop_boundary(&[], px(10.0)), 0);
    }
}
