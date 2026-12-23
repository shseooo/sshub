//! 최소 아이콘 세트 — 유니코드 글리프([`Icon`])와, 글리프로 표현할 수 없는
//! 것을 위한 SVG 버튼([`icon_button`]).
use crate::assets::SvgIcon;
use crate::theme::{theme, Theme};
use crate::ui::tooltip::TextTooltip;
use gpui::{
    div, prelude::*, px, svg, App, Div, ElementId, Hsla, IntoElement, MouseButton, RenderOnce,
    SharedString, Stateful, Window,
};

/// 그림만 있는 작은 버튼. 뜻은 툴팁으로 알린다.
///
/// 누름을 여기서 멈춘다 — pane 헤더처럼 끌 수 있는 곳에 놓이면 누를 때 끌기가
/// 시작되기 때문이다.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: SvgIcon,
    color: Hsla,
    tooltip: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    let (tooltip, hover) = (tooltip.into(), theme.hover);
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(px(2.))
        .h(px(18.))
        .min_w(px(20.))
        .px(px(3.))
        .rounded(px(4.))
        .text_size(px(11.))
        .text_color(color)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .tooltip(move |_window, cx| TextTooltip::view(tooltip.clone(), cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(svg().path(icon.path()).size(px(13.)).flex_none().text_color(color))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Check,
    ChevronDown,
    ChevronRight,
    Close,
    Plus,
    Trash,
    Pencil,
    Search,
    Info,
    Success,
    Error,
    Warning,
    Copy,
    Eye,
    EyeOff,
    Server,
    Key,
    Terminal,
    Settings,
    Spinner,
}

impl Icon {
    pub fn glyph(self) -> &'static str {
        match self {
            Icon::Check => "✓",
            Icon::ChevronDown => "⌄",
            Icon::ChevronRight => "›",
            Icon::Close => "✕",
            Icon::Plus => "+",
            Icon::Trash => "🗑",
            Icon::Pencil => "✎",
            Icon::Search => "⌕",
            Icon::Info => "ⓘ",
            Icon::Success => "✓",
            Icon::Error => "⚠",
            Icon::Warning => "⚠",
            Icon::Copy => "⧉",
            Icon::Eye => "👁",
            Icon::EyeOff => "⦸",
            Icon::Server => "▤",
            Icon::Key => "⚿",
            Icon::Terminal => "❯",
            Icon::Settings => "⚙",
            Icon::Spinner => "◐",
        }
    }
}

impl From<Icon> for SharedString {
    fn from(icon: Icon) -> Self {
        SharedString::new_static(icon.glyph())
    }
}

/// 색을 지정하지 않으면 `text_muted`.
#[derive(IntoElement)]
pub struct IconEl {
    icon: Icon,
    size: gpui::Pixels,
    color: Option<Hsla>,
}

pub fn icon(icon: Icon) -> IconEl {
    IconEl {
        icon,
        size: px(13.),
        color: None,
    }
}

impl IconEl {
    pub fn size(mut self, size: gpui::Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for IconEl {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or_else(|| theme(cx).text_muted);
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .text_size(self.size)
            .text_color(color)
            .child(self.icon.glyph())
    }
}
