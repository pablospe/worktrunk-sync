//! `--push` never drops commits someone else pushed to a stack branch.
//!
//! Regression for a real incident: a maintainer pushed a commit onto a PR
//! branch, `wt sync -upP` fetched (so the lease matched the new tip) and then
//! force-pushed the stale local branch over it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@test.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@test.com")
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {args:?}: {e}"));
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn commit_file(dir: &Path, name: &str) {
    std::fs::write(dir.join(name), name).unwrap();
    git(dir, &["add", name]);
    git(dir, &["commit", "-q", "-m", name]);
}

fn run(dir: &Path, args: &[&str]) -> (Output, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_wt-sync"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        // wt-sync rebases, and CI has no git identity configured.
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@test.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@test.com")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("failed to run wt-sync");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output, text)
}

fn wt_sync(dir: &Path, args: &[&str]) -> String {
    let (output, text) = run(dir, args);
    assert!(output.status.success(), "wt-sync {args:?} failed:\n{text}");
    text
}

struct Setup {
    root: PathBuf,
    repo: PathBuf,
    /// Worktree of `pr`, a stack branch pushed to origin.
    pr: PathBuf,
    /// Another clone, standing in for a maintainer editing the PR branch.
    maintainer: PathBuf,
}

impl Setup {
    fn origin(&self) -> PathBuf {
        self.root.join("origin.git")
    }

    fn remote_pr(&self) -> String {
        git(&self.origin(), &["rev-parse", "pr"])
    }

    /// The maintainer pushes one commit onto `pr`; returns its SHA.
    fn maintainer_pushes(&self) -> String {
        git(&self.maintainer, &["fetch", "-q", "origin"]);
        git(
            &self.maintainer,
            &["checkout", "-q", "-B", "pr", "origin/pr"],
        );
        commit_file(&self.maintainer, "maintainer.txt");
        git(&self.maintainer, &["push", "-q", "origin", "pr"]);
        git(&self.maintainer, &["rev-parse", "HEAD"])
    }
}

/// main → pr → child, all pushed to origin and up to date.
fn setup(root: &Path) -> Setup {
    git(root, &["init", "-q", "--bare", "origin.git"]);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    commit_file(&repo, "initial.txt");
    git(&repo, &["remote", "add", "origin", "../origin.git"]);
    git(&repo, &["push", "-q", "-u", "origin", "main"]);

    let pr = root.join("wt-pr");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "pr", &pr.to_string_lossy()],
    );
    commit_file(&pr, "pr.txt");
    git(&pr, &["push", "-q", "-u", "origin", "pr"]);

    let child = root.join("wt-child");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "child",
            &child.to_string_lossy(),
            "pr",
        ],
    );
    commit_file(&child, "child.txt");
    git(&child, &["push", "-q", "-u", "origin", "child"]);

    let maintainer = root.join("maintainer");
    git(
        root,
        &["clone", "-q", "origin.git", &maintainer.to_string_lossy()],
    );
    Setup {
        root: root.to_path_buf(),
        repo,
        pr,
        maintainer,
    }
}

fn is_ancestor(dir: &Path, ancestor: &str, of: &str) -> bool {
    Command::new("git")
        .args(["merge-base", "--is-ancestor", ancestor, of])
        .current_dir(dir)
        .status()
        .unwrap()
        .success()
}

#[test]
fn fetch_then_push_keeps_a_commit_pushed_by_someone_else() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let theirs = s.maintainer_pushes();

    // A dry run doesn't fetch, so fetch first, as the real run will.
    git(&s.repo, &["fetch", "-q", "origin"]);
    let plan = wt_sync(&s.pr, &["-p", "-n", "-v"]);
    assert!(
        !plan.contains("push --force-with-lease origin pr"),
        "{plan}"
    );
    assert!(plan.contains("Not pushing pr"), "{plan}");

    let out = wt_sync(&s.pr, &["-f", "-p"]);
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was dropped:\n{out}"
    );
    assert!(out.contains("Not pushing pr"), "{out}");
    assert!(!out.contains("Pushed pr"), "{out}");
}

#[test]
fn pull_fast_forwards_a_stack_branch_that_is_behind_its_remote() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let theirs = s.maintainer_pushes();

    let out = wt_sync(&s.pr, &["-u", "-p"]);
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was dropped:\n{out}"
    );
    // pr picked up the commit, and child was rebased onto it.
    assert_eq!(git(&s.repo, &["rev-parse", "pr"]), theirs, "{out}");
    assert!(s.pr.join("maintainer.txt").exists(), "{out}");
    assert!(is_ancestor(&s.repo, &theirs, "child"), "{out}");
    assert!(out.contains("Fast-forwarded pr"), "{out}");
    // child was rewritten on top of it, so its push goes out.
    assert_eq!(
        git(&s.origin(), &["rev-parse", "child"]),
        git(&s.repo, &["rev-parse", "child"])
    );
}

#[test]
fn diverged_stack_branch_is_not_pushed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let theirs = s.maintainer_pushes();
    commit_file(&s.pr, "mine.txt");

    let out = wt_sync(&s.pr, &["-u", "-p"]);
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was dropped:\n{out}"
    );
    assert!(out.contains("Not pushing pr"), "{out}");
    assert!(out.contains("diverged"), "{out}");
}

#[test]
fn push_only_keeps_a_commit_pushed_by_someone_else() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let theirs = s.maintainer_pushes();
    git(&s.repo, &["fetch", "-q", "origin"]);

    let out = wt_sync(&s.pr, &["--push-only"]);
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was dropped:\n{out}"
    );
    assert!(out.contains("Not pushing pr"), "{out}");
}

#[test]
fn rebased_branch_is_still_force_pushed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    commit_file(&s.repo, "main2.txt");
    git(&s.repo, &["push", "-q", "origin", "main"]);

    let out = wt_sync(&s.pr, &["-p"]);
    assert!(out.contains("Rebased pr onto main"), "{out}");
    assert!(out.contains("Pushed pr"), "{out}");
    assert!(out.contains("Pushed child"), "{out}");
    assert_eq!(s.remote_pr(), git(&s.repo, &["rev-parse", "pr"]));
}

#[test]
fn branch_already_on_its_remote_is_not_pushed_again() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    commit_file(&s.pr, "pr2.txt");

    let out = wt_sync(&s.pr, &["-p"]);
    assert!(out.contains("Pushed pr"), "{out}");
    // child was rebased onto the new pr, so it is pushed too; main is the
    // root and never pushed. A second run has nothing left to push.
    let again = wt_sync(&s.pr, &["-p"]);
    assert!(!again.contains("Pushed"), "{again}");
    assert!(!again.contains("Pushing"), "{again}");
}

#[test]
fn dry_run_shows_the_fast_forward_instead_of_the_push() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    s.maintainer_pushes();
    git(&s.repo, &["fetch", "-q", "origin"]);
    let before = git(&s.repo, &["rev-parse", "pr"]);

    let plan = wt_sync(&s.pr, &["-u", "-p", "-n", "-v"]);
    assert!(
        plan.contains("Would fast-forward pr to origin/pr"),
        "{plan}"
    );
    assert!(!plan.contains("push pr"), "{plan}");
    assert!(!plan.contains("Not pushing pr"), "{plan}");
    assert_eq!(
        git(&s.repo, &["rev-parse", "pr"]),
        before,
        "dry run moved pr"
    );
}

#[test]
fn commit_dropped_locally_is_not_pulled_back() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // pr's own last commit, pushed, then dropped on purpose: origin/pr is a
    // tip pr once had, so this is a rewrite to push, not someone else's work.
    commit_file(&s.pr, "oops.txt");
    git(&s.pr, &["push", "-q", "origin", "pr"]);
    git(&s.pr, &["reset", "-q", "--hard", "HEAD~1"]);
    let mine = git(&s.repo, &["rev-parse", "pr"]);

    let out = wt_sync(&s.pr, &["-u", "-p"]);
    assert!(!out.contains("Fast-forwarded pr"), "{out}");
    assert_eq!(git(&s.repo, &["rev-parse", "pr"]), mine, "{out}");
    assert_eq!(s.remote_pr(), mine, "{out}");
}
