//! 에이전트를 별도 git worktree에서 띄우는 명령줄.
//!
//! 여럿이 한 폴더에서 일하면 한쪽의 `git add -A`가 다른 쪽이 고치던 파일까지
//! 커밋한다. worktree는 저장소를 함께 쓰면서 작업 폴더와 브랜치만 나눈다.
//!
//! 만들고 지우는 명령은 앱이 몰래 실행하지 않고 pane의 셸에 보낸다. 사용자가
//! 무엇이 생겼는지 볼 수 있고, git의 오류와 훅 출력도 그대로 보인다.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::favorite_paths::{normalize_path, single_quote};

/// 우리가 만든 브랜치의 앞부분. 지워도 되는 worktree인지 가리는 데도 쓴다.
const BRANCH_PREFIX: &str = "sshub/";
const DIR_SUFFIX: &str = "-worktrees";

/// 어떤 폴더가 속한 git 작업 폴더.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// 저장소의 본래 작업 폴더.
    main: PathBuf,
    /// 이 폴더가 속한 작업 폴더. worktree 안이면 `main`과 다르다.
    top: PathBuf,
    /// `top`에서 이 폴더까지의 경로 (`crates/app/`). 맨 위이거나 새 worktree에
    /// 없을 폴더(커밋되지 않은 것)면 비어 있다.
    prefix: PathBuf,
    branch: Option<String>,
}

impl Checkout {
    /// `cwd`가 커밋이 있는 git 저장소 안이 아니면 `None`.
    pub fn find(cwd: &Path) -> Option<Checkout> {
        // 개발 도구가 없는 Mac에서 git을 부르면 설치 창이 뜬다. 메뉴를 열 때마다
        // 부르게 되므로 저장소로 보일 때만 부른다.
        cwd.ancestors().find(|dir| dir.join(".git").exists())?;
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()
                .ok()
                .filter(|out| out.status.success())?;
            String::from_utf8(out.stdout).ok()
        };
        let text = git(&[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--show-prefix",
            "--symbolic-full-name",
            "HEAD",
        ])?;
        let [top, common, prefix, head] = text.lines().collect::<Vec<_>>()[..] else { return None };
        let common = Path::new(common);
        // 서브모듈이나 bare 저장소는 `.git`이 작업 폴더 밑에 있지 않다.
        let main = match common.file_name() {
            Some(name) if name == ".git" => common.parent()?,
            _ => Path::new(top),
        };
        let committed = prefix.is_empty()
            || git(&["cat-file", "-e", &format!("HEAD:{}", prefix.trim_end_matches('/'))]).is_some();
        Some(Checkout {
            main: main.to_path_buf(),
            top: PathBuf::from(top),
            prefix: PathBuf::from(if committed { prefix } else { "" }),
            branch: head.strip_prefix("refs/heads/").map(str::to_string),
        })
    }

    /// 새 worktree를 만들고 그 안에서 `command`를 실행하는 명령줄. `name`은
    /// 폴더와 브랜치 이름이 된다. 지금 커밋에서 갈라지며, 커밋하지 않은 변경은
    /// 따라가지 않는다.
    pub fn start_command(&self, name: &str, command: &str) -> Option<String> {
        let safe = |c: char| c.is_ascii_alphanumeric() || c == '-';
        if name.is_empty() || !name.chars().all(safe) || name.starts_with('-') {
            return None;
        }
        // 저장소 안에 두면 그 저장소의 검색과 `git status`에 섞인다.
        let mut root = self.main.file_name()?.to_os_string();
        root.push(DIR_SUFFIX);
        let path = self.main.parent()?.join(root).join(name);
        let start = quote(&path.join(&self.prefix))?;
        let path = quote(&path)?;
        let branch = single_quote(&format!("{BRANCH_PREFIX}{name}"));
        Some(format!("git worktree add -b {branch} {path} && cd {start} && {command}"))
    }

    /// 우리가 만든 worktree 안이면, 그것을 지우고 본래 폴더로 돌아가는 명령줄.
    /// 커밋하지 않은 변경이나 합치지 않은 커밋이 있으면 git이 거절한다.
    pub fn remove_command(&self) -> Option<String> {
        let branch = self.branch.as_ref().filter(|b| b.starts_with(BRANCH_PREFIX))?;
        let folder = self.top.parent()?.file_name()?.to_str()?;
        if self.top == self.main || !folder.ends_with(DIR_SUFFIX) {
            return None;
        }
        Some(format!(
            "cd {} && git worktree remove {} && git branch -d {}",
            quote(&self.main)?,
            quote(&self.top)?,
            single_quote(branch),
        ))
    }
}

/// 새 worktree의 이름 — `claude-1223-150405`.
pub fn worktree_name(agent: &str) -> String {
    format!("{agent}-{}", chrono::Local::now().format("%m%d-%H%M%S"))
}

fn quote(path: &Path) -> Option<String> {
    normalize_path(path.to_str()?).map(|path| single_quote(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, line: &str) -> std::process::Output {
        Command::new("/bin/sh")
            .args(["-c", line])
            .current_dir(dir)
            // 사용자의 git 설정(서명, 훅)이 시험에 끼어들지 않게 한다.
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap()
    }

    fn ok(dir: &Path, line: &str) -> String {
        let out = sh(dir, line);
        assert!(out.status.success(), "{line}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// 공백과 따옴표가 든 경로의 저장소. `sub/`가 커밋돼 있다.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("it's a repo");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a"), "a").unwrap();
        ok(&root, "git init -q && git add . && git -c user.name=t -c user.email=t@t commit -qm x");
        (dir, root)
    }

    #[test]
    fn an_agent_starts_in_its_own_folder_and_the_folder_can_be_removed() {
        let (_dir, root) = repo();
        let from = Checkout::find(&root).unwrap();
        let top = ok(&root, &from.start_command("pi-1", "pwd").unwrap()).lines().last().unwrap().to_string();
        assert_eq!(Path::new(&top), root.parent().unwrap().join("it's a repo-worktrees/pi-1"));

        // worktree 안에서 또 만들어도 같은 곳에 나란히 생긴다.
        let inside = Checkout::find(Path::new(&top)).unwrap();
        let second = ok(Path::new(&top), &inside.start_command("pi-2", "pwd").unwrap());
        assert!(second.ends_with("it's a repo-worktrees/pi-2"), "{second}");

        let remove = inside.remove_command().unwrap();
        std::fs::write(Path::new(&top).join("new"), "작업 중").unwrap();
        assert!(!sh(Path::new(&top), &remove).status.success(), "커밋 안 한 변경은 지워지면 안 된다");
        assert!(Path::new(&top).join("new").exists());
        std::fs::remove_file(Path::new(&top).join("new")).unwrap();
        ok(Path::new(&top), &remove);
        assert!(!Path::new(&top).exists());
        assert_eq!(ok(&root, "git branch --list 'sshub/pi-1'"), "");
    }

    #[test]
    fn a_subfolder_is_kept_when_the_new_worktree_has_it() {
        let (_dir, root) = repo();
        std::fs::create_dir(root.join("untracked")).unwrap();
        for (folder, end) in [("sub", "/w-sub/sub"), ("untracked", "/w-untracked")] {
            let line = Checkout::find(&root.join(folder))
                .unwrap()
                .start_command(&format!("w-{folder}"), "pwd")
                .unwrap();
            let at = ok(&root.join(folder), &line);
            assert!(at.ends_with(end), "{at}");
        }
    }

    #[test]
    fn the_command_does_not_run_when_the_worktree_could_not_be_made() {
        let (_dir, root) = repo();
        for folder in [root.clone(), root.join("sub")] {
            let line = Checkout::find(&folder).unwrap().start_command("same", "echo RAN").unwrap();
            sh(&folder, &line);
            let again = sh(&folder, &line);
            assert!(!String::from_utf8_lossy(&again.stdout).contains("RAN"), "{line}");
        }
    }

    #[test]
    fn only_our_own_worktrees_can_be_removed() {
        let (dir, root) = repo();
        assert_eq!(Checkout::find(&root).unwrap().remove_command(), None, "본래 폴더");
        ok(&root, "git worktree add -q -b mine ../mine");
        let mine = root.parent().unwrap().join("mine");
        assert_eq!(Checkout::find(&mine).unwrap().remove_command(), None, "사용자가 만든 것");
        assert_eq!(Checkout::find(dir.path()), None, "저장소가 아니다");
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        ok(&empty, "git init -q");
        assert_eq!(Checkout::find(&empty), None, "커밋이 없으면 갈라질 곳이 없다");
        for name in ["", "../x", "a b", "-x", "a/b"] {
            assert_eq!(Checkout::find(&root).unwrap().start_command(name, "pi"), None, "{name:?}");
        }
    }
}
