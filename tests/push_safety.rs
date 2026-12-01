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

/// Runs wt-sync and expects it to fail, as it does when it holds a branch back.
fn wt_sync_fails(dir: &Path, args: &[&str]) -> String {
    let (output, text) = run(dir, args);
    assert!(
        !output.status.success(),
        "wt-sync {args:?} succeeded:\n{text}"
    );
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

    fn remote_child(&self) -> String {
        git(&self.origin(), &["rev-parse", "child"])
    }

    fn local(&self, branch: &str) -> String {
        git(&self.repo, &["rev-parse", branch])
    }

    /// The maintainer pushes one commit onto `pr`; returns its SHA.
    fn maintainer_pushes(&self) -> String {
        self.maintainer_pushes_file("maintainer.txt")
    }

    fn maintainer_pushes_file(&self, name: &str) -> String {
        git(&self.maintainer, &["fetch", "-q", "origin"]);
        git(
            &self.maintainer,
            &["checkout", "-q", "-B", "pr", "origin/pr"],
        );
        commit_file(&self.maintainer, name);
        git(&self.maintainer, &["push", "-q", "origin", "pr"]);
        git(&self.maintainer, &["rev-parse", "HEAD"])
    }

    /// A new commit on main, pushed.
    fn main_moves(&self) {
        commit_file(&self.repo, "main2.txt");
        git(&self.repo, &["push", "-q", "origin", "main"]);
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
    let child_before = s.remote_child();

    // A dry run doesn't fetch, so fetch first, as the real run will.
    git(&s.repo, &["fetch", "-q", "origin"]);
    let plan = wt_sync(&s.pr, &["-p", "-n", "-v"]);
    assert!(plan.contains("Skipping pr"), "{plan}");
    assert!(!plan.contains("push pr"), "{plan}");
    assert!(!plan.contains("$ git push"), "{plan}");

    let out = wt_sync_fails(&s.pr, &["-f", "-p"]);
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was dropped:\n{out}"
    );
    assert_eq!(s.remote_child(), child_before, "{out}");
    assert!(out.contains("Skipping pr"), "{out}");
    assert!(!out.contains("Pushed"), "{out}");
}

#[test]
fn behind_branch_is_not_rebased_without_pull() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let theirs = s.maintainer_pushes();
    s.main_moves();
    let (pr_before, child_before) = (s.local("pr"), s.local("child"));

    // Rebasing pr onto the new main would make it diverge from origin/pr,
    // so the --pull the warning suggests could no longer fast-forward it.
    let out = wt_sync_fails(&s.pr, &["-f", "-p"]);
    assert!(out.contains("Run with --pull"), "{out}");
    assert!(
        out.contains("Skipping child: its parent pr was skipped"),
        "{out}"
    );
    assert_eq!(s.local("pr"), pr_before, "{out}");
    assert_eq!(s.local("child"), child_before, "{out}");
    assert_eq!(s.remote_pr(), theirs, "{out}");
    assert_eq!(s.remote_child(), child_before, "{out}");

    // ...and it can.
    let out = wt_sync(&s.pr, &["-u", "-p"]);
    assert!(out.contains("Fast-forwarded pr"), "{out}");
    // pr was fast-forwarded, then rebased: the maintainer's commit is in it,
    // under a new SHA.
    git(&s.repo, &["cat-file", "-e", "pr:maintainer.txt"]);
    assert!(is_ancestor(&s.repo, "main", "pr"), "{out}");
    assert_eq!(s.remote_pr(), s.local("pr"), "{out}");
    assert_eq!(s.remote_child(), s.local("child"), "{out}");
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
    assert_eq!(s.local("pr"), theirs, "{out}");
    assert!(s.pr.join("maintainer.txt").exists(), "{out}");
    assert!(is_ancestor(&s.repo, &theirs, "child"), "{out}");
    assert!(out.contains("Fast-forwarded pr"), "{out}");
    // child was rewritten on top of it, so its push goes out.
    assert_eq!(s.remote_child(), s.local("child"));
}

#[test]
fn diverged_stack_branch_and_its_children_are_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let theirs = s.maintainer_pushes();
    commit_file(&s.pr, "mine.txt");
    let child_before = s.remote_child();

    let out = wt_sync_fails(&s.pr, &["-u", "-p"]);
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was dropped:\n{out}"
    );
    // child would carry pr's unpublished commit without the maintainer's.
    assert_eq!(s.remote_child(), child_before, "{out}");
    assert_eq!(s.local("child"), child_before, "{out}");
    assert!(out.contains("Skipping pr: it has diverged"), "{out}");
}

#[test]
fn push_only_keeps_a_commit_pushed_by_someone_else() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let theirs = s.maintainer_pushes();
    git(&s.repo, &["fetch", "-q", "origin"]);

    let out = wt_sync_fails(&s.pr, &["--push-only"]);
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was dropped:\n{out}"
    );
    assert!(out.contains("Not pushing pr"), "{out}");
    assert!(!out.contains("Nothing to push"), "{out}");
}

#[test]
fn rebased_branch_is_still_force_pushed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    s.main_moves();

    let out = wt_sync(&s.pr, &["-p"]);
    assert!(out.contains("Rebased pr onto main"), "{out}");
    assert!(out.contains("Pushed pr"), "{out}");
    assert!(out.contains("Pushed child"), "{out}");
    assert_eq!(s.remote_pr(), s.local("pr"));
}

#[test]
fn rebased_branch_is_pushed_even_without_a_reflog() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    git(&s.repo, &["reflog", "expire", "--expire=all", "--all"]);
    s.main_moves();

    // This run's own rebase proves pr had its old remote tip.
    let out = wt_sync(&s.pr, &["-p"]);
    assert!(out.contains("Pushed pr"), "{out}");
    assert_eq!(s.remote_pr(), s.local("pr"));
    assert_eq!(s.remote_child(), s.local("child"));
}

#[test]
fn dry_run_lists_the_pushes_of_branches_it_rebases() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    s.main_moves();

    // pr and child match their remote branches now; the rebase changes that.
    let plan = wt_sync(&s.pr, &["-p", "-n"]);
    assert!(plan.contains("push pr to origin"), "{plan}");
    assert!(plan.contains("push child to origin"), "{plan}");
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
    let before = s.local("pr");

    let plan = wt_sync(&s.pr, &["-u", "-p", "-n", "-v"]);
    assert!(
        plan.contains("Would fast-forward pr to origin/pr"),
        "{plan}"
    );
    assert!(
        plan.contains("merge --ff-only --no-overwrite-ignore refs/remotes/origin/pr"),
        "{plan}"
    );
    assert!(!plan.contains("push pr"), "{plan}");
    assert!(!plan.contains("Not pushing pr"), "{plan}");
    // child is planned against where pr will be, as the real run does.
    assert!(plan.contains("rebase child onto pr"), "{plan}");
    assert!(plan.contains("push child to origin"), "{plan}");
    assert_eq!(s.local("pr"), before, "dry run moved pr");
}

#[test]
fn dry_run_matches_the_real_run_when_main_moved_too() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    s.maintainer_pushes();
    s.main_moves();
    git(&s.repo, &["fetch", "-q", "origin"]);

    let plan = wt_sync(&s.pr, &["-u", "-p", "-n"]);
    assert!(plan.contains("rebase pr onto main"), "{plan}");
    assert!(plan.contains("push pr to origin"), "{plan}");
    assert!(plan.contains("push child to origin"), "{plan}");

    let out = wt_sync(&s.pr, &["-u", "-p"]);
    assert!(out.contains("Pushed pr"), "{out}");
    assert!(out.contains("Pushed child"), "{out}");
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
    let mine = s.local("pr");

    let out = wt_sync(&s.pr, &["-u", "-p"]);
    assert!(!out.contains("Fast-forwarded pr"), "{out}");
    assert_eq!(s.local("pr"), mine, "{out}");
    assert_eq!(s.remote_pr(), mine, "{out}");
}

#[test]
fn fast_forward_keeps_an_ignored_local_file() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // A personal config file, ignored locally; the maintainer starts
    // tracking a file of that name.
    let exclude = s.repo.join(".git/info/exclude");
    std::fs::write(&exclude, "local.conf\n").unwrap();
    std::fs::write(s.pr.join("local.conf"), "mine").unwrap();
    s.maintainer_pushes_file("local.conf");

    let out = wt_sync_fails(&s.pr, &["-u"]);
    assert!(out.contains("Skipping pr: couldn't fast-forward"), "{out}");
    assert_eq!(
        std::fs::read_to_string(s.pr.join("local.conf")).unwrap(),
        "mine",
        "{out}"
    );
}

#[test]
fn prune_keeps_a_merged_branch_whose_remote_got_another_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // pr is merged into main; then a maintainer pushes a follow-up to it.
    git(&s.repo, &["merge", "-q", "--ff-only", "pr"]);
    git(&s.repo, &["push", "-q", "origin", "main"]);
    let theirs = s.maintainer_pushes();

    // A dry run doesn't fetch, so fetch first, as the real run will.
    git(&s.repo, &["fetch", "-q", "origin"]);
    // pr isn't done: it stays in the stack, and --pull brings the commit in.
    let plan = wt_sync(&s.repo, &["--all", "-u", "-P", "-n"]);
    assert!(plan.contains("Keeping it in the stack"), "{plan}");
    assert!(!plan.contains("remove pr"), "{plan}");

    let out = wt_sync(&s.repo, &["--all", "-u", "-P"]);
    assert!(out.contains("Keeping it in the stack"), "{out}");
    assert_eq!(
        s.remote_pr(),
        theirs,
        "maintainer's commit was deleted:\n{out}"
    );
    assert!(s.pr.exists(), "{out}");
    assert_eq!(s.local("pr"), theirs, "{out}");
}

#[test]
fn renamed_remote_branch_is_pushed_after_an_amend() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // push.default=upstream: local topic is published as origin/published.
    git(&s.repo, &["config", "push.default", "upstream"]);
    let topic = s.root.join("wt-topic");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            &topic.to_string_lossy(),
            "main",
        ],
    );
    commit_file(&topic, "topic.txt");
    git(&topic, &["push", "-q", "origin", "topic:published"]);
    git(&topic, &["branch", "-q", "-u", "origin/published"]);
    git(&topic, &["commit", "-q", "--amend", "-m", "topic, amended"]);

    let out = wt_sync(&topic, &["--push-only"]);
    assert!(out.contains("Pushed topic"), "{out}");
    assert_eq!(
        git(&s.origin(), &["rev-parse", "published"]),
        git(&s.repo, &["rev-parse", "topic"])
    );
}

#[test]
fn fork_fetch_sees_a_push_to_the_stack_remote() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // A fork: main comes from upstream, the stack lives on origin.
    git(&s.root, &["init", "-q", "--bare", "upstream.git"]);
    git(&s.repo, &["remote", "add", "upstream", "../upstream.git"]);
    git(&s.repo, &["push", "-q", "-u", "upstream", "main"]);
    let theirs = s.maintainer_pushes();

    let out = wt_sync(&s.repo, &["--all", "-u"]);
    assert!(out.contains("Fast-forwarded pr"), "{out}");
    assert_eq!(s.local("pr"), theirs, "{out}");
}

#[test]
fn prune_deletes_a_remote_branch_whose_extra_commit_was_merged_too() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // GitHub's "Update branch": main moves, the maintainer merges it into
    // origin/pr, then squash-merges the PR. Nothing on origin/pr is lost.
    s.main_moves();
    git(&s.maintainer, &["fetch", "-q", "origin"]);
    git(&s.maintainer, &["checkout", "-q", "-B", "pr", "origin/pr"]);
    git(&s.maintainer, &["merge", "-q", "--no-edit", "origin/main"]);
    git(&s.maintainer, &["push", "-q", "origin", "pr"]);
    git(
        &s.maintainer,
        &["checkout", "-q", "-B", "main", "origin/main"],
    );
    git(&s.maintainer, &["merge", "-q", "--squash", "pr"]);
    git(&s.maintainer, &["commit", "-q", "-m", "pr (squashed)"]);
    git(&s.maintainer, &["push", "-q", "origin", "main"]);

    let out = wt_sync(&s.repo, &["--all", "-u", "-P"]);
    assert!(out.contains("Removed integrated worktree pr"), "{out}");
    let heads = git(
        &s.origin(),
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    );
    assert!(
        !heads.lines().any(|h| h == "pr"),
        "origin/pr not deleted:\n{out}"
    );
}

#[test]
fn prune_keeps_a_remote_branch_with_another_name() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // push.default=upstream: topic tracks, and so pushes to, origin/release.
    git(&s.repo, &["config", "push.default", "upstream"]);
    let topic = s.root.join("wt-topic");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            &topic.to_string_lossy(),
            "main",
        ],
    );
    commit_file(&topic, "topic.txt");
    git(&topic, &["push", "-q", "origin", "topic:release"]);
    git(&topic, &["branch", "-q", "-u", "origin/release"]);
    git(&s.repo, &["merge", "-q", "--ff-only", "topic"]);
    git(&s.repo, &["push", "-q", "origin", "main"]);

    let out = wt_sync(&s.repo, &["--all", "-P"]);
    assert!(out.contains("Removed integrated worktree topic"), "{out}");
    assert!(out.contains("Keeping origin/release"), "{out}");
    git(
        &s.origin(),
        &["rev-parse", "--verify", "refs/heads/release"],
    );
}

#[test]
fn prune_keeps_the_remote_branch_when_git_has_no_push_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    git(&s.repo, &["config", "push.default", "nothing"]);
    git(&s.repo, &["merge", "-q", "--ff-only", "pr"]);
    git(&s.repo, &["push", "-q", "origin", "main"]);

    let out = wt_sync(&s.repo, &["--all", "-P"]);
    assert!(out.contains("Removed integrated worktree pr"), "{out}");
    assert!(out.contains("Keeping pr's remote branch"), "{out}");
    git(&s.origin(), &["rev-parse", "--verify", "refs/heads/pr"]);
}

#[test]
fn push_only_does_not_push_a_child_of_a_held_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    s.maintainer_pushes();
    git(&s.repo, &["fetch", "-q", "origin"]);
    commit_file(&s.root.join("wt-child"), "child2.txt");
    let child_before = s.remote_child();

    let out = wt_sync_fails(&s.pr, &["--push-only"]);
    assert!(
        out.contains("Not pushing child: pr, below it in the stack, isn't pushed"),
        "{out}"
    );
    assert_eq!(s.remote_child(), child_before, "{out}");
}

#[test]
fn unreachable_remote_of_another_branch_does_not_stop_the_fetch() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // An old branch, in a worktree, that pushes to a fork that's gone.
    git(&s.repo, &["remote", "add", "gone", "../no-such-remote.git"]);
    let old = s.root.join("wt-old");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "old",
            &old.to_string_lossy(),
            "main",
        ],
    );
    git(&s.repo, &["config", "branch.old.pushRemote", "gone"]);
    let theirs = s.maintainer_pushes();

    let out = wt_sync(&s.pr, &["-u"]);
    assert!(out.contains("Could not fetch gone"), "{out}");
    assert_eq!(s.local("pr"), theirs, "{out}");
}

#[test]
fn dry_run_says_when_a_fast_forward_would_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    std::fs::write(s.repo.join(".git/info/exclude"), "local.conf\n").unwrap();
    std::fs::write(s.pr.join("local.conf"), "mine").unwrap();
    s.maintainer_pushes_file("local.conf");
    git(&s.repo, &["fetch", "-q", "origin"]);

    let plan = wt_sync(&s.pr, &["-u", "-p", "-n"]);
    assert!(
        plan.contains("Skipping pr: couldn't fast-forward"),
        "{plan}"
    );
    assert!(!plan.contains("Would fast-forward pr"), "{plan}");
    assert!(!plan.contains("push child"), "{plan}");
}

#[test]
fn pushes_name_both_refs_in_full() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // A configured push refspec must not pick the destination (or force).
    git(
        &s.repo,
        &["config", "remote.origin.push", "+refs/heads/*:refs/heads/*"],
    );
    s.main_moves();

    let plan = wt_sync(&s.pr, &["-p", "-n", "-v"]);
    assert!(
        plan.contains("origin refs/heads/pr:refs/heads/pr"),
        "{plan}"
    );
    let out = wt_sync(&s.pr, &["-p"]);
    assert!(out.contains("Pushed pr"), "{out}");
    assert_eq!(s.remote_pr(), s.local("pr"));
}

/// Adds a worktree for a new branch `name` off `base`, with one commit.
fn add_branch(s: &Setup, name: &str, base: &str) -> PathBuf {
    let dir = s.root.join(format!("wt-{name}"));
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            name,
            &dir.to_string_lossy(),
            base,
        ],
    );
    commit_file(&dir, &format!("{name}.txt"));
    dir
}

#[test]
fn branch_that_pushes_to_main_never_overwrites_it() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // push.default=upstream, and a branch started from origin/main: git
    // would push it to main itself.
    git(&s.repo, &["config", "push.default", "upstream"]);
    git(&s.repo, &["fetch", "-q", "origin"]);
    let feat = s.root.join("wt-feat");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat",
            &feat.to_string_lossy(),
            "origin/main",
        ],
    );
    commit_file(&feat, "feat.txt");
    // Someone else moves main on the server.
    git(&s.maintainer, &["fetch", "-q", "origin"]);
    git(
        &s.maintainer,
        &["checkout", "-q", "-B", "main", "origin/main"],
    );
    commit_file(&s.maintainer, "theirs-on-main.txt");
    git(&s.maintainer, &["push", "-q", "origin", "main"]);
    let main_on_server = git(&s.origin(), &["rev-parse", "main"]);

    let (_, out) = run(&feat, &["-f", "-p"]);
    assert_eq!(
        git(&s.origin(), &["rev-parse", "main"]),
        main_on_server,
        "{out}"
    );
    assert!(out.contains("Not pushing feat"), "{out}");

    let (_, out) = run(&feat, &["--push-only"]);
    assert_eq!(
        git(&s.origin(), &["rev-parse", "main"]),
        main_on_server,
        "{out}"
    );
}

#[test]
fn branch_that_pushes_to_its_parents_remote_branch_is_not_pushed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    git(&s.repo, &["config", "push.default", "upstream"]);
    // sub tracks, and so would push to, origin/pr: pr's PR branch.
    let sub = s.root.join("wt-sub");
    git(&s.repo, &["fetch", "-q", "origin"]);
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--track",
            "-b",
            "sub",
            &sub.to_string_lossy(),
            "origin/pr",
        ],
    );
    commit_file(&sub, "sub.txt");
    let pr_on_server = s.remote_pr();

    let (_, out) = run(&sub, &["--push-only"]);
    assert!(out.contains("Not pushing sub"), "{out}");
    assert_eq!(s.remote_pr(), pr_on_server, "{out}");
}

#[test]
fn held_branch_blocks_pushes_further_up_even_past_an_unchanged_one() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // main -> pr -> child -> leaf; child stays as on the server.
    let leaf = add_branch(&s, "leaf", "child");
    git(&leaf, &["push", "-q", "-u", "origin", "leaf"]);
    commit_file(&leaf, "leaf2.txt");
    let leaf_on_server = git(&s.origin(), &["rev-parse", "leaf"]);
    s.maintainer_pushes();
    git(&s.repo, &["fetch", "-q", "origin"]);

    let out = wt_sync_fails(&s.pr, &["--push-only"]);
    assert!(out.contains("Not pushing leaf"), "{out}");
    assert_eq!(
        git(&s.origin(), &["rev-parse", "leaf"]),
        leaf_on_server,
        "{out}"
    );
}

#[test]
fn branches_on_a_remote_that_failed_to_fetch_are_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // The stack lives on a fork; main stays on origin.
    git(&s.root, &["init", "-q", "--bare", "fork.git"]);
    git(&s.repo, &["remote", "add", "fork", "../fork.git"]);
    git(&s.pr, &["push", "-q", "-u", "fork", "pr"]);
    git(
        &s.root.join("wt-child"),
        &["push", "-q", "-u", "fork", "child"],
    );
    s.main_moves();
    std::fs::rename(s.root.join("fork.git"), s.root.join("fork-offline.git")).unwrap();
    let pr_before = s.local("pr");

    let out = wt_sync_fails(&s.pr, &["-u"]);
    assert!(out.contains("Could not fetch fork"), "{out}");
    assert!(out.contains("Skipping pr"), "{out}");
    assert_eq!(s.local("pr"), pr_before, "{out}");
}

#[test]
fn amend_after_the_reflog_expired_is_still_pushed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    git(&s.repo, &["reflog", "expire", "--expire=all", "--all"]);
    // The amend's reflog entry records the published tip as its old value.
    git(&s.pr, &["commit", "-q", "--amend", "-m", "pr, amended"]);
    git(
        &s.root.join("wt-child"),
        &["rebase", "-q", "--onto", "pr", "pr@{1}"],
    );

    let out = wt_sync(&s.pr, &["--push-only"]);
    assert!(out.contains("Pushed pr"), "{out}");
    assert_eq!(s.remote_pr(), s.local("pr"));
}

#[test]
fn branch_whose_tracking_ref_maps_two_server_branches_is_not_pushed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let topic = add_branch(&s, "topic", "main");
    git(&topic, &["push", "-q", "-u", "origin", "topic"]);
    // origin/topic may now be the server's release as well as its topic.
    git(
        &s.repo,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/release:refs/remotes/origin/topic",
        ],
    );
    commit_file(&topic, "topic2.txt");
    let topic_on_server = git(&s.origin(), &["rev-parse", "topic"]);

    let out = wt_sync_fails(&topic, &["--push-only"]);
    assert!(out.contains("Not pushing topic"), "{out}");
    assert_eq!(
        git(&s.origin(), &["rev-parse", "topic"]),
        topic_on_server,
        "{out}"
    );
    // Branches whose own mapping is unambiguous are unaffected.
    commit_file(&s.pr, "pr2.txt");
    let (_, out) = run(&s.pr, &["--push-only"]);
    assert!(out.contains("Pushed pr"), "{out}");
}

#[test]
fn prune_rechecks_the_merge_after_the_parent_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // A first sync records pr as child's parent.
    wt_sync(&s.pr, &[]);
    // child is merged into pr and pushed; then pr is reset back, which the
    // sync will push. After that push nothing on the server has child.
    git(&s.pr, &["merge", "-q", "--ff-only", "child"]);
    git(&s.pr, &["push", "-q", "origin", "pr"]);
    git(&s.pr, &["reset", "-q", "--hard", "pr@{1}"]);

    let (_, out) = run(&s.pr, &["-u", "-p", "-P"]);
    assert!(s.root.join("wt-child").exists(), "child was pruned:\n{out}");
    git(&s.repo, &["rev-parse", "--verify", "refs/heads/child"]);
}

#[test]
fn rejected_push_blocks_pushes_further_up_even_past_an_unchanged_one() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // main -> pr -> child -> leaf. pr and leaf have new commits, child
    // doesn't (nothing to push), and the server rejects pr.
    let leaf = add_branch(&s, "leaf", "child");
    git(&leaf, &["push", "-q", "-u", "origin", "leaf"]);
    commit_file(&s.pr, "pr2.txt");
    git(&s.root.join("wt-child"), &["rebase", "-q", "pr"]);
    git(
        &s.root.join("wt-child"),
        &["push", "-q", "-f", "origin", "child"],
    );
    git(&leaf, &["rebase", "-q", "child"]);
    let leaf_on_server = git(&s.origin(), &["rev-parse", "leaf"]);
    let hook = s.origin().join("hooks/pre-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\nwhile read old new ref; do [ \"$ref\" = refs/heads/pr ] && exit 1; done\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = wt_sync_fails(&s.pr, &["--push-only"]);
    assert!(out.contains("Failed to push pr"), "{out}");
    assert!(out.contains("Not pushing leaf"), "{out}");
    assert_eq!(
        git(&s.origin(), &["rev-parse", "leaf"]),
        leaf_on_server,
        "{out}"
    );
}

#[test]
fn extra_fetch_refspecs_for_other_refs_dont_stop_pushes() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // The common "fetch GitHub PRs" refspec, and a negative one.
    git(
        &s.repo,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/pull/*/head:refs/remotes/origin/pull/*",
        ],
    );
    git(
        &s.repo,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "^refs/heads/dependabot/*",
        ],
    );
    commit_file(&s.pr, "pr2.txt");

    let out = wt_sync(&s.pr, &["--push-only"]);
    assert!(out.contains("Pushed pr"), "{out}");
    assert_eq!(s.remote_pr(), s.local("pr"));
}

#[test]
fn single_branch_clone_holds_branches_it_cant_map() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // Only main is fetched: origin/pr no longer stands for the server's pr.
    git(
        &s.repo,
        &[
            "config",
            "--replace-all",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    commit_file(&s.pr, "pr2.txt");
    let pr_on_server = s.remote_pr();

    // git itself then sees no upstream for pr: not pushed.
    let (_, out) = run(&s.pr, &["--push-only"]);
    assert!(out.contains("Not pushing pr"), "{out}");
    assert_eq!(s.remote_pr(), pr_on_server, "{out}");
}

#[test]
fn branch_pushing_to_a_remote_main_is_held_even_if_main_tracks_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    git(&s.repo, &["branch", "--unset-upstream", "main"]);
    git(&s.repo, &["config", "push.default", "upstream"]);
    let feat = s.root.join("wt-feat");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--track",
            "-b",
            "feat",
            &feat.to_string_lossy(),
            "origin/main",
        ],
    );
    commit_file(&feat, "feat.txt");
    let main_on_server = git(&s.origin(), &["rev-parse", "main"]);

    let (_, out) = run(&feat, &["--push-only"]);
    assert!(out.contains("Not pushing feat"), "{out}");
    assert_eq!(
        git(&s.origin(), &["rev-parse", "main"]),
        main_on_server,
        "{out}"
    );
}

#[test]
fn publish_wont_take_a_remote_branch_another_branch_uses() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // pr publishes as origin/release; a new branch is named release.
    git(&s.repo, &["config", "push.default", "upstream"]);
    git(&s.pr, &["push", "-q", "origin", "pr:release"]);
    git(&s.pr, &["branch", "-q", "-u", "origin/release"]);
    let release = add_branch(&s, "release", "pr");
    let _ = release;
    let release_on_server = git(&s.origin(), &["rev-parse", "release"]);

    let (_, out) = run(&s.pr, &["--push-only", "--publish", "--all"]);
    assert!(out.contains("Not publishing release"), "{out}");
    assert_eq!(
        git(&s.origin(), &["rev-parse", "release"]),
        release_on_server,
        "{out}"
    );
}

#[test]
fn merged_branch_on_a_remote_that_failed_to_fetch_is_not_pruned() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // pr lives on a fork that is offline; it looks merged into main.
    git(&s.root, &["init", "-q", "--bare", "fork.git"]);
    git(&s.repo, &["remote", "add", "fork", "../fork.git"]);
    git(&s.pr, &["push", "-q", "-u", "fork", "pr"]);
    git(&s.repo, &["merge", "-q", "--ff-only", "pr"]);
    git(&s.repo, &["push", "-q", "origin", "main"]);
    std::fs::rename(s.root.join("fork.git"), s.root.join("fork-offline.git")).unwrap();

    let out = wt_sync_fails(&s.repo, &["--all", "-u", "-P"]);
    assert!(out.contains("Could not fetch fork"), "{out}");
    assert!(s.pr.exists(), "pr was pruned:\n{out}");
    git(&s.repo, &["rev-parse", "--verify", "refs/heads/pr"]);
}

#[test]
fn push_only_dry_run_doesnt_warn_about_uncommitted_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    commit_file(&s.pr, "pr2.txt");
    std::fs::write(s.pr.join("pr.txt"), "edited").unwrap();

    let plan = wt_sync(&s.pr, &["--push-only", "-n"]);
    assert!(!plan.contains("would stop"), "{plan}");
    assert!(plan.contains("push pr to origin"), "{plan}");
}

#[test]
fn branch_tracking_main_but_pushing_to_its_own_is_pruned_once_merged() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // push.default=current: feat tracks origin/main, pushes to origin/feat.
    git(&s.repo, &["config", "push.default", "current"]);
    git(&s.repo, &["fetch", "-q", "origin"]);
    let feat = s.root.join("wt-feat");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--track",
            "-b",
            "feat",
            &feat.to_string_lossy(),
            "origin/main",
        ],
    );
    commit_file(&feat, "feat.txt");
    git(&feat, &["push", "-q", "origin", "feat"]);
    git(&s.repo, &["merge", "-q", "--ff-only", "feat"]);
    git(&s.repo, &["push", "-q", "origin", "main"]);

    let out = wt_sync(&s.repo, &["--all", "-f", "-p", "-P"]);
    assert!(out.contains("Removed integrated worktree feat"), "{out}");
    assert!(!feat.exists(), "{out}");
    let heads = git(
        &s.origin(),
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    );
    assert!(
        !heads.lines().any(|h| h == "feat"),
        "origin/feat not deleted:\n{out}"
    );
}

#[test]
fn prune_is_fine_when_the_server_already_deleted_the_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // GitHub merges pr and deletes its branch; our fetch doesn't prune, so
    // origin/pr is stale.
    git(&s.repo, &["merge", "-q", "--ff-only", "pr"]);
    git(&s.repo, &["push", "-q", "origin", "main"]);
    git(&s.maintainer, &["push", "-q", "origin", "--delete", "pr"]);

    let out = wt_sync(&s.repo, &["--all", "-u", "-P"]);
    assert!(out.contains("Removed integrated worktree pr"), "{out}");
    assert!(!out.contains("Failed to delete"), "{out}");
    assert!(!s.pr.exists(), "{out}");
}

#[test]
fn publish_wont_fast_forward_an_existing_remote_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // The server has a release branch no local branch pushes to.
    git(&s.repo, &["push", "-q", "origin", "main:release"]);
    let release_on_server = git(&s.origin(), &["rev-parse", "release"]);
    add_branch(&s, "release", "main");

    let (_, out) = run(&s.repo, &["--all", "--push-only", "--publish"]);
    assert_eq!(
        git(&s.origin(), &["rev-parse", "release"]),
        release_on_server,
        "{out}"
    );
}

#[test]
fn publish_sets_upstream_on_a_branch_pushed_before_without_it() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let feat = add_branch(&s, "feat", "main");
    git(&feat, &["push", "-q", "origin", "feat"]);
    commit_file(&feat, "feat2.txt");

    let plan = wt_sync(&feat, &["--publish", "-n"]);
    assert!(plan.contains("publish feat to origin"), "{plan}");
    let out = wt_sync(&feat, &["--publish"]);
    assert!(out.contains("Published feat"), "{out}");
    assert_eq!(git(&s.origin(), &["rev-parse", "feat"]), s.local("feat"));
    assert_eq!(
        git(&s.repo, &["rev-parse", "--abbrev-ref", "feat@{upstream}"]),
        "origin/feat"
    );
}

#[test]
fn publish_holds_a_branch_whose_remote_got_someone_elses_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    let feat = add_branch(&s, "feat", "main");
    git(&feat, &["push", "-q", "origin", "feat"]);
    git(&s.maintainer, &["fetch", "-q", "origin"]);
    git(
        &s.maintainer,
        &["checkout", "-q", "-B", "feat", "origin/feat"],
    );
    commit_file(&s.maintainer, "theirs.txt");
    git(&s.maintainer, &["push", "-q", "origin", "feat"]);
    git(&s.repo, &["fetch", "-q", "origin"]);
    commit_file(&feat, "feat2.txt");
    let theirs = git(&s.origin(), &["rev-parse", "feat"]);

    let out = wt_sync_fails(&feat, &["--publish", "--push-only"]);
    assert!(out.contains("Failed to push feat"), "{out}");
    assert_eq!(git(&s.origin(), &["rev-parse", "feat"]), theirs, "{out}");
}

#[test]
fn publish_wont_adopt_an_unfetched_branch_at_the_same_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // Someone created origin/rc at a commit; we never fetched it, and our
    // new local rc sits at that same commit.
    let rc = add_branch(&s, "rc", "main");
    git(&rc, &["push", "-q", "origin", "rc"]);
    git(&s.repo, &["update-ref", "-d", "refs/remotes/origin/rc"]);

    let (_, out) = run(&rc, &["--push-only", "--publish"]);
    assert!(out.contains("Not publishing rc"), "{out}");
    let upstream = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "rc@{upstream}"])
        .current_dir(&s.repo)
        .output()
        .unwrap();
    assert!(!upstream.status.success(), "rc adopted origin/rc:\n{out}");
}

#[test]
fn publish_follows_a_parents_explicit_push_remote() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // Fork flow under push.default=simple: parent tracks origin/main and
    // pushes to fork via pushRemote.
    git(&s.root, &["init", "-q", "--bare", "fork.git"]);
    git(&s.repo, &["remote", "add", "fork", "../fork.git"]);
    git(&s.repo, &["fetch", "-q", "origin"]);
    let parent = s.root.join("wt-parent");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--track",
            "-b",
            "parent",
            &parent.to_string_lossy(),
            "origin/main",
        ],
    );
    commit_file(&parent, "parent.txt");
    git(&s.repo, &["config", "branch.parent.pushRemote", "fork"]);
    git(&parent, &["push", "-q", "fork", "parent"]);
    add_branch(&s, "kid", "parent");

    let (_, out) = run(&parent, &["--push-only", "--publish"]);
    assert!(out.contains("Published kid"), "{out}");
    git(
        &s.root.join("fork.git"),
        &["rev-parse", "--verify", "refs/heads/kid"],
    );
    let on_origin = Command::new("git")
        .args(["rev-parse", "--verify", "refs/heads/kid"])
        .current_dir(s.origin())
        .output()
        .unwrap();
    assert!(!on_origin.status.success(), "kid went to origin:\n{out}");
}

#[test]
fn prune_keeps_the_remote_branch_when_the_targets_server_branch_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    wt_sync(&s.pr, &[]); // record pr as child's parent
                         // child merged into pr on the server; then the server deletes pr, and
                         // our fetch keeps the stale origin/pr that still shows the merge.
    git(&s.pr, &["merge", "-q", "--ff-only", "child"]);
    git(&s.pr, &["push", "-q", "origin", "pr"]);
    git(&s.pr, &["reset", "-q", "--hard", "pr@{1}"]);
    commit_file(&s.pr, "pr-local.txt");
    git(&s.maintainer, &["push", "-q", "origin", "--delete", "pr"]);
    let child_on_server = s.remote_child();

    let (_, out) = run(&s.repo, &["--all", "-u", "-P"]);
    assert_eq!(
        s.remote_child(),
        child_on_server,
        "origin/child deleted:\n{out}"
    );
}

#[test]
fn publish_never_replaces_an_existing_branch_it_rebased() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // Someone's release branch, one commit on main; we branch from it
    // without tracking, then main moves and the sync rebases ours.
    let theirs_wt = add_branch(&s, "theirs", "main");
    git(&theirs_wt, &["push", "-q", "origin", "theirs:release"]);
    git(&s.repo, &["fetch", "-q", "origin"]);
    let release = s.root.join("wt-release");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--no-track",
            "-b",
            "release",
            &release.to_string_lossy(),
            "origin/release",
        ],
    );
    s.main_moves();
    let release_on_server = git(&s.origin(), &["rev-parse", "release"]);

    let (_, out) = run(&release, &["--publish"]);
    assert_eq!(
        git(&s.origin(), &["rev-parse", "release"]),
        release_on_server,
        "{out}"
    );
}

#[test]
fn publish_ignores_a_parent_push_url_that_isnt_a_remote() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // `gh pr checkout` of a fork's PR: remote and pushRemote are URLs.
    git(&s.root, &["init", "-q", "--bare", "contrib.git"]);
    let url = s.root.join("contrib.git").to_string_lossy().to_string();
    let contrib = add_branch(&s, "contrib", "main");
    git(&contrib, &["push", "-q", &url, "contrib"]);
    git(&s.repo, &["config", "branch.contrib.remote", &url]);
    git(&s.repo, &["config", "branch.contrib.pushRemote", &url]);
    git(
        &s.repo,
        &["config", "branch.contrib.merge", "refs/heads/contrib"],
    );
    add_branch(&s, "fix", "contrib");

    let (_, out) = run(&contrib, &["--push-only", "--publish"]);
    let in_fork = Command::new("git")
        .args(["rev-parse", "--verify", "refs/heads/fix"])
        .current_dir(s.root.join("contrib.git"))
        .output()
        .unwrap();
    assert!(
        !in_fork.status.success(),
        "fix went to the fork URL:\n{out}"
    );
}

#[test]
fn publish_reuses_a_name_whose_old_branch_the_server_deleted() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    // An old fix was pushed, squash-merged and deleted on the server; the
    // stale origin/fix stays, as git fetch doesn't prune by default.
    let old = add_branch(&s, "fix", "main");
    git(&old, &["push", "-q", "-u", "origin", "fix"]);
    git(&s.maintainer, &["push", "-q", "origin", "--delete", "fix"]);
    git(
        &s.repo,
        &["worktree", "remove", "--force", &old.to_string_lossy()],
    );
    git(&s.repo, &["branch", "-q", "-D", "fix"]);
    // A new fix, from main.
    let new = add_branch(&s, "fix", "main");

    let out = wt_sync(&new, &["--publish"]);
    assert!(out.contains("Published fix"), "{out}");
    assert_eq!(git(&s.origin(), &["rev-parse", "fix"]), s.local("fix"));
}
