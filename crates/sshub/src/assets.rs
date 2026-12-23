//! 바이너리에 내장한 SVG 아이콘.
//!
//! gpui는 SVG를 알파 마스크로만 쓴다 — 파일의 색은 무시되고 그릴 때 준 색이
//! 입혀진다. 그래서 테마를 그대로 따른다.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvgIcon {
    Claude,
    Pi,
    Opencode,
    Codex,
    Copy,
    Link,
    Unlink,
    Pause,
    Play,
    Messages,
    Layout,
    Trash,
}

impl SvgIcon {
    const ALL: [SvgIcon; 12] = [
        SvgIcon::Claude,
        SvgIcon::Pi,
        SvgIcon::Opencode,
        SvgIcon::Codex,
        SvgIcon::Copy,
        SvgIcon::Link,
        SvgIcon::Unlink,
        SvgIcon::Pause,
        SvgIcon::Play,
        SvgIcon::Messages,
        SvgIcon::Layout,
        SvgIcon::Trash,
    ];

    /// `SessionAgent::id`에 해당하는 아이콘.
    pub fn for_agent(id: &str) -> Option<SvgIcon> {
        match id {
            "claude" => Some(SvgIcon::Claude),
            "pi" => Some(SvgIcon::Pi),
            "opencode" => Some(SvgIcon::Opencode),
            "codex" => Some(SvgIcon::Codex),
            _ => None,
        }
    }

    pub fn path(self) -> &'static str {
        self.asset().0
    }

    fn asset(self) -> (&'static str, &'static [u8]) {
        macro_rules! asset {
            ($name:literal) => {
                (concat!("icons/", $name), include_bytes!(concat!("../assets/icons/", $name)))
            };
        }
        match self {
            SvgIcon::Claude => asset!("claude.svg"),
            SvgIcon::Pi => asset!("pi.svg"),
            SvgIcon::Opencode => asset!("opencode.svg"),
            SvgIcon::Codex => asset!("codex.svg"),
            SvgIcon::Copy => asset!("copy.svg"),
            SvgIcon::Link => asset!("link.svg"),
            SvgIcon::Unlink => asset!("unlink.svg"),
            SvgIcon::Pause => asset!("pause.svg"),
            SvgIcon::Play => asset!("play.svg"),
            SvgIcon::Messages => asset!("messages.svg"),
            SvgIcon::Layout => asset!("layout.svg"),
            SvgIcon::Trash => asset!("trash.svg"),
        }
    }
}

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let asset = SvgIcon::ALL.into_iter().map(SvgIcon::asset).find(|(p, _)| *p == path);
        Ok(asset.map(|(_, bytes)| Cow::Borrowed(bytes)))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(SvgIcon::ALL.into_iter().map(|icon| icon.path().into()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_agent_has_an_icon_that_loads() {
        for agent in sshub_core::agent_sessions::registry() {
            let icon = SvgIcon::for_agent(agent.id()).expect(agent.id());
            assert!(Assets.load(icon.path()).unwrap().is_some());
        }
        for icon in SvgIcon::ALL {
            assert!(Assets.load(icon.path()).unwrap().unwrap().starts_with(b"<svg"));
        }
    }
}
