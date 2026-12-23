//! 이름을 붙여 저장한 분할 레이아웃.
//!
//! 창 복원용 레이아웃과 달리 **세션 id를 담지 않는다**. 같은 레이아웃을 여러 번
//! 열 수 있으므로, id를 남기면 두 탭이 한 터미널을 공유하게 된다.

use serde::{Deserialize, Serialize};

use crate::{leaves, reconnect_all, revive_ids, PaneNode, SessionId, SplitId, TerminalLeaf};

/// 목록과 탭에 보일 이름의 최대 글자 수.
const MAX_NAME_CHARS: usize = 60;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedSplit {
    pub name: String,
    pub root: PaneNode,
    /// [`leaves`] 순서의 작업 폴더. 서버 pane이거나 알 수 없으면 `None`.
    #[serde(default)]
    pub cwds: Vec<Option<String>>,
}

impl SavedSplit {
    pub fn capture(
        name: String,
        root: &PaneNode,
        mut cwd_of: impl FnMut(&TerminalLeaf) -> Option<String>,
    ) -> Self {
        let cwds = leaves(root)
            .into_iter()
            .map(|leaf| if leaf.server_id.is_none() { cwd_of(leaf) } else { None })
            .collect();
        Self { name, root: reconnect_all(root.clone(), &mut SessionId::default), cwds }
    }

    /// 새 세션 id를 발급한 트리와, 세션마다 셸을 시작할 폴더.
    pub fn instantiate(
        &self,
        gen_session: &mut impl FnMut() -> SessionId,
        gen_split: &mut impl FnMut() -> SplitId,
    ) -> (PaneNode, Vec<(SessionId, String)>) {
        // 손으로 고친 파일에 세션 id가 들어 있어도 쓰지 않는다.
        let mut root = reconnect_all(self.root.clone(), gen_session);
        revive_ids(&mut root, gen_session, gen_split);
        let cwds = leaves(&root)
            .into_iter()
            .zip(&self.cwds)
            .filter_map(|(leaf, cwd)| Some((leaf.session_id.clone(), cwd.clone()?)))
            .collect();
        (root, cwds)
    }
}

/// 입력한 이름을 다듬는다. 남는 글자가 없으면 `None`.
pub fn clean_name(name: &str) -> Option<String> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name: String = name.trim().chars().take(MAX_NAME_CHARS).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// 이미 있는 이름이면 뒤에 번호를 붙인다.
pub fn unique_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut name = base.to_string();
    let mut n = 2;
    while taken(&name) {
        name = format!("{base} {n}");
        n += 1;
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SplitDirection, TerminalSplit};

    fn tree() -> PaneNode {
        let leaf = |id: &str, server| PaneNode::Leaf(TerminalLeaf::new(id, server, format!("label-{id}")));
        PaneNode::Split(TerminalSplit {
            id: SplitId::new("outer"),
            direction: SplitDirection::Row,
            sizes: vec![30.0, 70.0],
            children: vec![
                leaf("a", None),
                PaneNode::Split(TerminalSplit {
                    id: SplitId::new("inner"),
                    direction: SplitDirection::Column,
                    sizes: vec![50.0, 50.0],
                    children: vec![leaf("b", Some(7)), leaf("c", None)],
                }),
            ],
        })
    }

    fn open(saved: &SavedSplit, prefix: &str) -> (PaneNode, Vec<(SessionId, String)>) {
        let (mut s, mut p) = (0, 0);
        saved.instantiate(
            &mut || {
                s += 1;
                SessionId::new(format!("{prefix}{s}"))
            },
            &mut || {
                p += 1;
                SplitId::new(format!("{prefix}p{p}"))
            },
        )
    }

    #[test]
    fn a_saved_split_survives_json_and_reopens_with_fresh_sessions() {
        let saved = SavedSplit::capture("작업".into(), &tree(), |leaf| {
            Some(format!("/work/{}", leaf.session_id))
        });
        let json = serde_json::to_string(&saved).unwrap();
        let saved: SavedSplit = serde_json::from_str(&json).unwrap();

        let (root, cwds) = open(&saved, "n");
        let panes: Vec<_> = leaves(&root)
            .into_iter()
            .map(|l| (l.session_id.as_str(), l.server_id, l.label.as_str()))
            .collect();
        assert_eq!(
            panes,
            [("n1", None, "label-a"), ("n2", Some(7), "label-b"), ("n3", None, "label-c")]
        );
        assert_eq!(
            cwds,
            [(SessionId::new("n1"), "/work/a".into()), (SessionId::new("n3"), "/work/c".into())],
            "폴더는 자기 pane에 붙고, 서버 pane에는 로컬 폴더가 없다"
        );
        let PaneNode::Split(outer) = &root else { panic!("분할이어야 한다") };
        assert_eq!((outer.direction, &outer.sizes[..]), (SplitDirection::Row, &[30.0, 70.0][..]));
        assert_eq!(outer.id, SplitId::new("np1"), "없으면 경계를 끌 수 없다");
    }

    #[test]
    fn session_ids_are_neither_stored_nor_trusted() {
        let mut saved = SavedSplit::capture("x".into(), &tree(), |_| None);
        assert!(leaves(&saved.root).iter().all(|l| l.session_id.is_empty()));
        saved.root = tree();
        let (first, _) = open(&saved, "n");
        let (second, _) = open(&saved, "m");
        let ids = |root: &PaneNode| {
            leaves(root).iter().map(|l| l.session_id.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(ids(&first), ["n1", "n2", "n3"]);
        assert_eq!(ids(&second), ["m1", "m2", "m3"]);
    }

    #[test]
    fn names_are_cleaned_and_numbered() {
        assert_eq!(clean_name("  리뷰\n\u{1b}용 ").as_deref(), Some("리뷰용"));
        assert_eq!(clean_name(" \t\n"), None);
        assert_eq!(clean_name(&"가".repeat(100)).unwrap().chars().count(), MAX_NAME_CHARS);
        let taken = ["로컬", "로컬 2"];
        assert_eq!(unique_name("로컬", |n| taken.contains(&n)), "로컬 3");
        assert_eq!(unique_name("새것", |n| taken.contains(&n)), "새것");
    }
}
