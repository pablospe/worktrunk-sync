//! Where each branch pushes, and whether its remote branch holds commits the
//! local branch never had.
//!
//! A stack branch's remote branch can move without us: a maintainer editing
//! a PR pushes straight to it. Force-pushing the local branch then would drop
//! their commits, and `--force-with-lease` alone doesn't stop that once a
//! fetch has updated the remote-tracking ref. So before pushing (or rebasing,
//! or deleting the remote branch) we classify the remote tip against
//! everything the local branch ever pointed at.

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{bail, Context};
use worktrunk::git::Repository;

/// Where a branch is pushed: git's own `@{push}`.
#[derive(Debug, Clone)]
pub struct PushDest {
    pub remote: String,
    /// Branch name on the remote (differs only with `push.default=upstream`).
    pub remote_branch: String,
    /// Full remote-tracking ref, `refs/remotes/<remote>/<remote_branch>`.
    pub tracking: String,
}

impl PushDest {
    /// `origin/pr`, for messages.
    pub fn short(&self) -> String {
        format!("{}/{}", self.remote, self.remote_branch)
    }
}

/// A local branch's upstream and push destination.
#[derive(Debug, Clone)]
pub struct BranchRemote {
    /// Short upstream name (`origin/main`), empty when there is none.
    pub upstream: String,
    /// Full upstream ref (`refs/remotes/origin/main`), empty when none.
    pub upstream_ref: String,
    /// The remote the upstream comes from (`.` for a local branch).
    pub upstream_remote: String,
    /// The remote git pushes this branch to (`%(push:remotename)`), even
    /// when the server branch can't be pinned down: a new branch stacked on
    /// this one is published there.
    pub push_remote: String,
    /// `None` without an upstream, or when git has no single place to push
    /// (a branch tracking another branch under `push.default=simple`), or
    /// when the remote-tracking ref can't be mapped back to exactly one
    /// server branch (then `push_problem` says why).
    pub push: Option<PushDest>,
    pub push_problem: Option<String>,
}

/// Upstream and push destination of every local branch, in one git call.
pub fn branch_remotes(repo: &Repository) -> HashMap<String, BranchRemote> {
    let output = repo
        .run_command(&[
            "for-each-ref",
            "--format=%(refname:strip=2)%00%(upstream:short)%00%(upstream)%00%(upstream:remotename)%00%(push)%00%(push:remotename)",
            "refs/heads",
        ])
        .unwrap_or_default();
    let refspecs = fetch_refspecs(repo);
    let mut found = HashMap::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split('\0').collect();
        let [branch, upstream, upstream_ref, upstream_remote, push, remote] = fields[..] else {
            continue;
        };
        let (mut dest, mut problem) = (None, None);
        if !upstream.is_empty() && !remote.is_empty() && push.starts_with("refs/remotes/") {
            let sources = server_branches(refspecs.get(remote).map_or(&[][..], |r| &r[..]), push);
            match sources.as_slice() {
                [source] => match source.strip_prefix("refs/heads/") {
                    Some(remote_branch) => {
                        dest = Some(PushDest {
                            remote: remote.to_string(),
                            remote_branch: remote_branch.to_string(),
                            tracking: push.to_string(),
                        })
                    }
                    None => {
                        problem = Some(format!(
                        "{remote}'s fetch refspecs map {push} from {source}, which isn't a branch"
                    ))
                    }
                },
                _ => {
                    problem = Some(format!(
                        "{remote}'s fetch refspecs don't map {push} to exactly one of its branches"
                    ))
                }
            }
        }
        found.insert(
            branch.to_string(),
            BranchRemote {
                upstream: upstream.to_string(),
                upstream_ref: upstream_ref.to_string(),
                upstream_remote: upstream_remote.to_string(),
                push_remote: remote.to_string(),
                push: dest,
                push_problem: problem,
            },
        );
    }
    found
}

/// Each remote's fetch refspecs as `(source, destination)`, negative ones
/// left out.
fn fetch_refspecs(repo: &Repository) -> HashMap<String, Vec<(String, String)>> {
    let mut refspecs: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let config = repo
        .run_command(&["config", "--get-regexp", r"^remote\..*\.fetch$"])
        .unwrap_or_default();
    for line in config.lines() {
        let Some((key, refspec)) = line.split_once(' ') else {
            continue;
        };
        let Some(name) = key
            .strip_prefix("remote.")
            .and_then(|k| k.strip_suffix(".fetch"))
        else {
            continue;
        };
        let refspec = refspec.trim().trim_start_matches('+');
        if refspec.starts_with('^') {
            continue;
        }
        if let Some((src, dst)) = refspec.split_once(':') {
            refspecs
                .entry(name.to_string())
                .or_default()
                .push((src.to_string(), dst.to_string()));
        }
    }
    refspecs
}

/// The server refs `refspecs` fetch into the remote-tracking ref `tracking`.
///
/// Only when that is exactly one server branch does `tracking` stand for
/// it; with a custom mapping, `refs/remotes/origin/topic` may well be the
/// server's `release`, and pushing or deleting `topic` would hit the wrong
/// branch.
fn server_branches(refspecs: &[(String, String)], tracking: &str) -> Vec<String> {
    let mut sources: Vec<String> = refspecs
        .iter()
        .filter_map(|(src, dst)| match dst.split_once('*') {
            Some((prefix, suffix)) => {
                let middle = tracking.strip_prefix(prefix)?.strip_suffix(suffix)?;
                Some(src.replacen('*', middle, 1))
            }
            None => (dst == tracking).then(|| src.clone()),
        })
        .collect();
    sources.sort();
    sources.dedup();
    sources
}

/// How a local branch relates to its remote-tracking branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relation {
    Same,
    /// The remote tip is an ancestor: a plain push fast-forwards it.
    Ahead,
    /// The branch was rewritten (rebased, amended, reset) from a tip it once
    /// had: every remote commit is one the branch had. Safe to force-push.
    Rewritten,
    /// Strictly behind, with this many commits the branch never had.
    Behind(usize),
    /// Both sides have commits; the remote has this many the branch never
    /// had. Someone else pushed; a force-push would drop their work.
    Diverged(usize),
}

#[derive(Debug, Clone)]
pub struct RemoteState {
    /// The remote-tracking tip that was classified; pin it in the push lease.
    pub remote_sha: String,
    pub relation: Relation,
}

/// Compare `branch` with the remote-tracking ref `tracking` (a full ref).
/// `Ok(None)` when the remote-tracking ref doesn't exist.
///
/// "Never had" is judged against the branch's own history only: its reflog,
/// plus `own_tips`, tips this run saw it at (so a rebase it just did counts
/// even with reflogs off). `uncounted` (the root's tips) only keeps commits
/// already on `main` out of the count shown to the user; it never proves a
/// rewrite, or a branch that pushes to `main` could overwrite it.
pub fn remote_state(
    repo: &Repository,
    branch: &str,
    tracking: &str,
    own_tips: &[&str],
    uncounted: &[&str],
) -> anyhow::Result<Option<RemoteState>> {
    let Some(remote) = resolve(repo, tracking) else {
        return Ok(None);
    };
    let local = resolve(repo, &format!("refs/heads/{branch}"))
        .with_context(|| format!("branch {branch} not found"))?;
    let relation = if local == remote {
        Relation::Same
    } else if repo.is_ancestor_by_sha(&remote, &local)? {
        Relation::Ahead
    } else {
        let mut had = reflog(repo, branch);
        had.push(local.clone());
        had.extend(own_tips.iter().map(|t| t.to_string()));
        if count_unreachable(repo, &remote, &had)? == 0 {
            Relation::Rewritten
        } else {
            had.extend(uncounted.iter().map(|t| t.to_string()));
            let n = count_unreachable(repo, &remote, &had)?.max(1);
            if repo.is_ancestor_by_sha(&local, &remote)? {
                Relation::Behind(n)
            } else {
                Relation::Diverged(n)
            }
        }
    };
    Ok(Some(RemoteState {
        remote_sha: remote,
        relation,
    }))
}

fn resolve(repo: &Repository, rev: &str) -> Option<String> {
    repo.run_command(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{rev}^{{commit}}"),
    ])
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// Every commit `branch` has pointed at.
///
/// Read from the reflog file itself, which records each update's old and
/// new value: the oldest surviving entry's old value is a tip too, and
/// `rev-list --walk-reflogs` leaves it out. Bare SHAs, whatever the user's
/// log config (`reflog show` honors `log.showSignature`). Repos without a
/// reflog file (the reftable backend) fall back to `--walk-reflogs`.
fn reflog(repo: &Repository, branch: &str) -> Vec<String> {
    let file = repo
        .run_command(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .ok()
        .map(|dir| {
            std::path::PathBuf::from(dir.trim())
                .join("logs/refs/heads")
                .join(branch)
        })
        .and_then(|path| std::fs::read_to_string(path).ok());
    let shas: Vec<String> = match file {
        Some(log) => log
            .lines()
            .flat_map(|line| line.split_whitespace().take(2))
            .map(str::to_owned)
            .collect(),
        None => repo
            .run_command(&[
                "rev-list",
                "--walk-reflogs",
                &format!("refs/heads/{branch}"),
            ])
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
    };
    shas.into_iter()
        .map(|s| s.trim().to_string())
        // A branch's creation has an all-zero old value.
        .filter(|s| !s.is_empty() && s.bytes().any(|b| b != b'0'))
        .collect()
}

/// Commits reachable from `tip` but from none of `from`.
///
/// The list goes through stdin: a long-lived branch's reflog can hold
/// thousands of entries, more than a command line takes.
fn count_unreachable(repo: &Repository, tip: &str, from: &[String]) -> anyhow::Result<usize> {
    let mut child = Command::new("git")
        // Old reflog entries can name commits gc has since dropped.
        .args(["rev-list", "--count", "--ignore-missing", "--stdin"])
        .current_dir(repo.repo_path()?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run git rev-list")?;
    let mut input = format!("{tip}\n");
    for sha in from {
        input.push('^');
        input.push_str(sha);
        input.push('\n');
    }
    // If git dies early (a bad line), the write fails with a broken pipe;
    // its stderr below says why, so report that instead.
    let written = child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes());
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    written.context("failed to write to git rev-list")?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .context("unexpected git rev-list output")
}

/// Whether merging `tip` into `target` would change nothing: everything on
/// `tip` is already in `target`, even under other SHAs (a squash merge, or
/// a "merge main into the PR" commit that was itself merged).
pub fn content_in(repo: &Repository, tip: &str, target: &str) -> bool {
    let Ok(path) = repo.repo_path() else {
        return false;
    };
    let Ok(output) = Command::new("git")
        .args(["merge-tree", "--write-tree", "--no-messages", target, tip])
        .current_dir(path)
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false; // conflicts, or an error: not provably in
    }
    let merged = String::from_utf8_lossy(&output.stdout);
    let merged = merged.lines().next().unwrap_or_default().trim();
    repo.run_command(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{target}^{{tree}}"),
    ])
    .is_ok_and(|tree| tree.trim() == merged)
}

/// "1 commit", "3 commits".
pub fn commits(n: usize) -> String {
    if n == 1 {
        "1 commit".to_string()
    } else {
        format!("{n} commits")
    }
}

#[cfg(test)]
mod tests {
    use super::server_branches;

    fn specs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(s, d)| (s.to_string(), d.to_string()))
            .collect()
    }

    #[test]
    fn standard_refspec_maps_a_branch() {
        let r = specs(&[("refs/heads/*", "refs/remotes/origin/*")]);
        assert_eq!(
            server_branches(&r, "refs/remotes/origin/pr"),
            ["refs/heads/pr"]
        );
    }

    #[test]
    fn extra_refspecs_elsewhere_change_nothing() {
        let r = specs(&[
            ("refs/heads/*", "refs/remotes/origin/*"),
            ("refs/pull/*/head", "refs/remotes/origin/pr/*"),
        ]);
        assert_eq!(
            server_branches(&r, "refs/remotes/origin/feat"),
            ["refs/heads/feat"]
        );
        // ...but a branch named like a PR ref is ambiguous.
        assert_eq!(server_branches(&r, "refs/remotes/origin/pr/7").len(), 2);
    }

    #[test]
    fn single_branch_clone_maps_only_its_branch() {
        let r = specs(&[("refs/heads/main", "refs/remotes/origin/main")]);
        assert_eq!(
            server_branches(&r, "refs/remotes/origin/main"),
            ["refs/heads/main"]
        );
        assert!(server_branches(&r, "refs/remotes/origin/pr").is_empty());
    }

    #[test]
    fn custom_mapping_onto_the_same_ref_is_ambiguous() {
        let r = specs(&[
            ("refs/heads/*", "refs/remotes/origin/*"),
            ("refs/heads/release", "refs/remotes/origin/topic"),
        ]);
        assert_eq!(server_branches(&r, "refs/remotes/origin/topic").len(), 2);
    }

    #[test]
    fn renamed_mapping_names_the_server_branch() {
        let r = specs(&[("refs/heads/*", "refs/remotes/origin/heads/*")]);
        assert_eq!(
            server_branches(&r, "refs/remotes/origin/heads/pr"),
            ["refs/heads/pr"]
        );
    }
}
