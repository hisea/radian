//! The operad progress note: `.operad-progress.md` in the root of the work tree.
//!
//! When operad runs radian as a worker and the step nears its time limit, operad asks the
//! model to write a progress note to `.operad-progress.md` in the worktree root and not to
//! commit it; the next attempt reads it from there. The note stays at that path, so a resumed
//! run finds it where the earlier run left it. Left untracked, though, the file can break
//! operad's merge of main into the worktree on a rework, and an "add everything" commit would
//! sweep it into the branch.
//!
//! So `radian exec` and `radian acp`, started at the root of a git work tree, list the note in
//! that work tree's exclude file. The file's location comes from git
//! (`git rev-parse --git-path info/exclude`), never from a path built under `.git` by hand: in
//! a linked worktree git answers with the shared `info/exclude` of the common directory. An
//! excluded file is ignored, so `git status` does not show it, `git add -A` skips it, and
//! git treats it as expendable in a merge. The entry is added once; a resumed run finds it
//! there and writes nothing.
//!
//! A directory that is not the top of a work tree (a subdirectory, or no repository at all) is
//! left alone: the note belongs in the work tree's root, and nothing else in the repository
//! is radian's to change.

use std::path::{Path, PathBuf};

/// The note's file name, in the root of the work tree.
pub const PROGRESS_NOTE: &str = ".operad-progress.md";

/// What [`exclude_progress_note`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteExclusion {
    /// The entry was added to this exclude file.
    Added(PathBuf),
    /// This exclude file already listed the note.
    AlreadyListed(PathBuf),
    /// The workspace is not the root of a git work tree (or git is not available); nothing
    /// was written.
    NotWorkTreeRoot,
}

/// Lists [`PROGRESS_NOTE`] in the exclude file of the work tree whose root is `workspace`.
///
/// # Errors
///
/// Reading or writing the exclude file failed.
pub fn exclude_progress_note(workspace: &Path) -> std::io::Result<NoteExclusion> {
    let Some(top) = git_line(workspace, &["rev-parse", "--show-toplevel"]) else {
        return Ok(NoteExclusion::NotWorkTreeRoot);
    };
    if canonical(Path::new(&top)) != canonical(workspace) {
        return Ok(NoteExclusion::NotWorkTreeRoot);
    }
    let Some(exclude) = git_line(workspace, &["rev-parse", "--git-path", "info/exclude"]) else {
        return Ok(NoteExclusion::NotWorkTreeRoot);
    };
    // `--git-path` answers relative to the directory git ran in, or absolute.
    let exclude = workspace.join(exclude);
    let current = match std::fs::read_to_string(&exclude) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    if current.lines().any(|line| line.trim() == PROGRESS_NOTE) {
        return Ok(NoteExclusion::AlreadyListed(exclude));
    }
    if let Some(parent) = exclude.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let prefix = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)?;
    file.write_all(format!("{prefix}{PROGRESS_NOTE}\n").as_bytes())?;
    Ok(NoteExclusion::Added(exclude))
}

/// One line of `git -C dir` output, or `None` when git fails or is missing. The command comes
/// from the shared host helper (ADR 0039 decision 3), so repository config runs nothing.
fn git_line(dir: &Path, args: &[&str]) -> Option<String> {
    let out = radian_coding::host_git::host_git_command(dir)
        .ok()?
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8(out.stdout).ok()?.trim_end().to_owned();
    (!line.is_empty()).then_some(line)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn scratch(label: &str) -> crate::test_support::TempDir {
        crate::test_support::TempDir::with_label("radian-progress-note", label)
    }

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A repository with one commit on `main`.
    fn repository(root: &Path) {
        git(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(root, &["add", "a.txt"]);
        git(root, &["commit", "-q", "-m", "first"]);
    }

    fn entries(exclude: &Path) -> usize {
        std::fs::read_to_string(exclude)
            .unwrap()
            .lines()
            .filter(|line| line.trim() == PROGRESS_NOTE)
            .count()
    }

    /// The first run in a linked worktree adds the entry to the exclude file git names (the
    /// common directory's), and the note the model then writes stays out of `git status`, out
    /// of `git add -A`, and out of the way of a merge of main.
    #[test]
    fn the_first_run_excludes_the_note_through_git() {
        if !git_available() {
            return;
        }
        let dir = scratch("first");
        let main = dir.join("main");
        std::fs::create_dir_all(&main).unwrap();
        repository(&main);
        let tree = dir.join("tree");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "work",
                tree.to_str().unwrap(),
            ],
        );

        let NoteExclusion::Added(exclude) = exclude_progress_note(&tree).unwrap() else {
            panic!("the first run adds the entry");
        };
        let named = git(&tree, &["rev-parse", "--git-path", "info/exclude"]);
        assert_eq!(canonical(&exclude), canonical(&tree.join(named.trim())));
        assert_eq!(entries(&exclude), 1);

        std::fs::write(tree.join(PROGRESS_NOTE), "done: a; left: b\n").unwrap();
        assert_eq!(git(&tree, &["status", "--porcelain"]), "");
        git(&tree, &["add", "-A"]);
        assert_eq!(git(&tree, &["diff", "--cached", "--name-only"]), "");

        // main moves on; merging it into the worktree, note and all, succeeds.
        std::fs::write(main.join("b.txt"), "b\n").unwrap();
        git(&main, &["add", "b.txt"]);
        git(&main, &["commit", "-q", "-m", "second"]);
        git(&tree, &["merge", "-q", "--no-edit", "main"]);
        assert!(tree.join("b.txt").exists());
        assert_eq!(
            std::fs::read_to_string(tree.join(PROGRESS_NOTE)).unwrap(),
            "done: a; left: b\n"
        );
    }

    /// A resumed run finds the entry already there and writes nothing more, and the note the
    /// earlier run left is still at its path, unchanged.
    #[test]
    fn a_resumed_run_finds_its_note_and_adds_no_second_entry() {
        if !git_available() {
            return;
        }
        let dir = scratch("resumed");
        repository(&dir);
        let NoteExclusion::Added(exclude) = exclude_progress_note(&dir).unwrap() else {
            panic!("the first run adds the entry");
        };
        std::fs::write(dir.join(PROGRESS_NOTE), "left: tests\n").unwrap();

        assert_eq!(
            exclude_progress_note(&dir).unwrap(),
            NoteExclusion::AlreadyListed(exclude.clone())
        );
        assert_eq!(entries(&exclude), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join(PROGRESS_NOTE)).unwrap(),
            "left: tests\n"
        );
        assert_eq!(git(&dir, &["status", "--porcelain"]), "");
    }

    /// An exclude file without a final newline gets one before the entry, so the last
    /// existing pattern is not joined to it.
    #[test]
    fn an_unterminated_exclude_file_keeps_its_last_line() {
        if !git_available() {
            return;
        }
        let dir = scratch("unterminated");
        repository(&dir);
        let named = git(&dir, &["rev-parse", "--git-path", "info/exclude"]);
        let exclude = dir.join(named.trim());
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "scratch/").unwrap();
        exclude_progress_note(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            format!("scratch/\n{PROGRESS_NOTE}\n")
        );
    }

    /// A subdirectory of a work tree, or a directory outside any repository, is left alone.
    #[test]
    fn only_the_root_of_a_work_tree_is_touched() {
        if !git_available() {
            return;
        }
        let dir = scratch("root-only");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        assert_eq!(
            exclude_progress_note(&outside).unwrap(),
            NoteExclusion::NotWorkTreeRoot
        );

        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        repository(&repo);
        assert_eq!(
            exclude_progress_note(&repo.join("sub")).unwrap(),
            NoteExclusion::NotWorkTreeRoot
        );
        let named = git(&repo, &["rev-parse", "--git-path", "info/exclude"]);
        let exclude = repo.join(named.trim());
        let listed = std::fs::read_to_string(&exclude).unwrap_or_default();
        assert!(!listed.contains(PROGRESS_NOTE));
    }
}
