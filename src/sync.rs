//! `wt sync` — rebase stacked worktree branches in dependency order.
//!
//! Detects the branch dependency tree from git's commit graph using one
//! `rev-list --parents` dump (pairwise git only over the memory budget, or
//! for criss-cross pairs), then rebases each branch onto its parent in topological
//! order. All rebases use `--onto` with a stored fork-point, which correctly
//! handles parent branches that have been rewritten (rebased, amended, or
//! force-pushed). Integrated (merged) branches are detected and their children
//! reparented.
//!
//! Two files are persisted to `.git/wt/`:
//! - `stack` — the dependency tree (git-machete compatible format), used for
//!   parent tracking and non-default branch integration detection.
//! - `stack-forkpoints` — each branch's parent SHA at last sync, used as the
//!   `--onto` base. Without this, rebasing after a parent rewrite would replay
//!   the parent's old commits and cause conflicts.
//!
//! Key behaviors:
//! - No configuration needed — dependencies are inferred from git history
//! - Stack file is auto-created and updated on every sync
//! - By default, syncs only the current stack
//! - `--all` syncs every worktree branch
//! - `--dry-run` previews the plan without executing
//! - `--push-only` pushes the stack as-is, without fetching or rebasing
//! - `--pull` fetches and fast-forwards the root branch to its upstream first,
//!   and stack branches that are behind their own remote branch
//! - Pushes never drop commits the branch never had (someone else's push)
//! - Stops on first conflict; user resolves and re-runs

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use color_print::cformat;

use worktrunk::git::{
    remove_worktree_with_cleanup, BranchDeletionMode, InProgressOperation, RemoveOptions,
    Repository,
};
use worktrunk::styling::{
    eprintln, error_message, hint_message, progress_message, success_message, warning_message,
};

use crate::gh_stack::{self, Catalog};
use crate::remote_state::{
    branch_remotes, commits, content_in, remote_state, BranchRemote, PushDest, Relation,
};

/// A branch whose work is already in its target (removed with `--prune`).
#[derive(Debug)]
struct IntegratedBranch {
    branch: String,
    path: PathBuf,
    /// Also integrated into the target's upstream. Only then is the remote
    /// branch deleted: a merge that exists only locally hasn't reached the
    /// remote yet, and deleting the branch there could close its open PR.
    merged_upstream: bool,
    /// The branch it was found merged into.
    target: String,
    /// The target's upstream as a full ref, empty when there is none.
    target_upstream: String,
}

/// A node in the dependency tree.
#[derive(Debug)]
struct TreeNode {
    branch: String,
    path: PathBuf,
    parent: Option<String>,
    /// If this branch was reparented because its original parent was integrated,
    /// this holds the original parent branch name (for `rebase --onto`).
    original_parent: Option<String>,
    children: Vec<String>,
}

/// The full dependency tree for sync operations.
#[derive(Debug)]
struct DependencyTree {
    /// The root branch (default branch).
    root: String,
    /// All nodes indexed by branch name.
    nodes: HashMap<String, TreeNode>,
    /// Branches whose parent was declared in gh-stack.
    gh_stack: HashSet<String>,
}

impl DependencyTree {
    /// Return branches in topological order (parent before children), excluding the root.
    fn topological_order(&self) -> Vec<&str> {
        let mut order = Vec::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(self.root.as_str());

        while let Some(branch) = queue.pop_front() {
            if let Some(node) = self.nodes.get(branch) {
                for child in &node.children {
                    order.push(child.as_str());
                    queue.push_back(child);
                }
            }
        }
        order
    }

    /// Get all branches in the stack containing the given branch.
    fn stack_containing(&self, branch: &str) -> Vec<&str> {
        // Find the branch in our nodes first (ensures we return self-lifetime refs)
        let Some(start_node) = self.nodes.get(branch) else {
            return vec![];
        };

        // Walk up to find the top of the stack (direct child of root).
        // Track visited nodes to detect cycles (safety net against dependency
        // detection bugs that produce circular parent chains).
        let mut current_key = start_node.branch.as_str();
        let mut visited = std::collections::HashSet::new();
        visited.insert(current_key);
        loop {
            let Some(node) = self.nodes.get(current_key) else {
                return vec![];
            };
            match &node.parent {
                Some(p) if p == &self.root => break,
                Some(p) => {
                    current_key = match self.nodes.get(p.as_str()) {
                        Some(n) => {
                            let key = n.branch.as_str();
                            if !visited.insert(key) {
                                // Cycle detected — treat branch as direct child of root
                                break;
                            }
                            key
                        }
                        None => break,
                    };
                }
                None => break, // current is the root
            }
        }

        if current_key == self.root {
            // Branch is a direct child of root or the root itself — return all
            return self.topological_order();
        }

        // `current_key` is the top of the stack (direct child of root).
        // Collect all descendants.
        let mut stack: Vec<&str> = Vec::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(current_key);
        while let Some(b) = queue.pop_front() {
            stack.push(b);
            if let Some(node) = self.nodes.get(b) {
                for child in &node.children {
                    queue.push_back(child.as_str());
                }
            }
        }
        stack
    }
}

/// Options for the sync command.
pub struct SyncOptions {
    pub fetch: bool,
    /// Fast-forward root branches to their upstream before building the tree.
    pub pull: bool,
    pub all: bool,
    pub push: bool,
    /// Push the selected branches as-is, skipping fetch and rebase.
    pub push_only: bool,
    /// Also push branches without an upstream, with `git push -u`.
    pub publish: bool,
    pub prune: bool,
    pub force: bool,
    pub verbose: bool,
    pub dry_run: bool,
    /// Use gh-stack's declared parents: `None` = when installed and used in
    /// this clone, `Some(true)` = required, `Some(false)` = ignore gh-stack.
    pub gh_stack: Option<bool>,
    /// Instead of syncing, register the stacks with gh-stack.
    pub gh_stack_init: Option<GhStackInit>,
}

/// What `--gh-stack-init` does with the `gh stack init` commands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GhStackInit {
    /// Print them.
    Print,
    /// Run them (only prints with `--dry-run`).
    Run,
}

/// Stack file name within the wt data directory.
const STACK_FILE: &str = "stack";

/// Fork-points file: records each branch's parent SHA after a successful sync.
/// Used for `--onto` rebasing when a parent branch has been rewritten.
const FORK_POINTS_FILE: &str = "stack-forkpoints";

/// Load fork-points from `.git/wt/stack-forkpoints`.
/// Returns a map of branch_name -> parent_sha_at_last_sync.
fn load_fork_points(repo: &Repository) -> HashMap<String, String> {
    let path = repo.wt_dir().join(FORK_POINTS_FILE);
    let Ok(content) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    content
        .lines()
        .filter_map(|line| {
            let (branch, sha) = line.split_once('=')?;
            Some((branch.trim().to_string(), sha.trim().to_string()))
        })
        .collect()
}

/// Save fork-points to `.git/wt/stack-forkpoints`.
/// Records each branch's parent tip SHA so the next sync can use `--onto`.
fn save_fork_points(
    repo: &Repository,
    fork_points: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let path = repo.wt_dir().join(FORK_POINTS_FILE);
    let mut lines: Vec<String> = fork_points
        .iter()
        .map(|(branch, sha)| format!("{branch}={sha}"))
        .collect();
    lines.sort();
    std::fs::write(&path, lines.join("\n") + "\n").context("Failed to write fork-points file")?;
    Ok(())
}

/// Pick the `--onto` base for rebasing `branch` onto `parent`, and a short
/// reason for the choice (shown with `-v`).
///
/// A reparented branch always uses its integrated original parent. Otherwise
/// the stored fork-point (the parent tip at last sync) competes with the
/// current merge-base:
///
/// - stored ⊑ merge-base: the branch was rebased by hand onto a newer parent
///   commit since the last sync. The stored value is stale; replaying from it
///   would re-apply commits the parent already has. Use the merge-base.
/// - merge-base ⊑ stored: the parent was rebased, so the merge-base slid back
///   to an older ancestor. The stored fork-point is the only thing that knows
///   where the branch's own commits start. Use it.
/// - stored not in the branch's history, or unrelated to the merge-base:
///   warn and fall back to the merge-base.
fn choose_rebase_base(
    repo: &Repository,
    branch: &str,
    parent: &str,
    original_parent: Option<&str>,
    stored_fp: Option<&str>,
    merge_base: &str,
) -> (String, String) {
    if let Some(orig) = original_parent {
        return (
            orig.to_string(),
            format!("using {orig}: reparented from integrated branch"),
        );
    }
    let is_ancestor = |a: &str, b: &str| {
        repo.run_command_check(&["merge-base", "--is-ancestor", a, b])
            .unwrap_or(false)
    };
    let Some(fp) = stored_fp else {
        // Nothing stored yet: ask the parent's reflog, like `git rebase
        // --fork-point`. When the parent was amended or rebased after the
        // branch was started on it, its old tip is newer than the merge-base
        // and keeps the old version of its commits out of the rebase.
        let reflog_fp = repo
            .run_command(&["merge-base", "--fork-point", parent, branch])
            .ok()
            .map(|out| out.trim().to_string())
            .filter(|fp| !fp.is_empty() && fp != merge_base && is_ancestor(merge_base, fp));
        if let Some(fp) = reflog_fp {
            return (
                fp,
                format!(
                    "using {parent}'s reflog: it was rewritten after {branch} was started on it"
                ),
            );
        }
        return (
            merge_base.to_string(),
            "using merge-base: no stored fork-point".to_string(),
        );
    };
    if !is_ancestor(fp, branch) {
        eprintln!(
            "{}",
            warning_message(cformat!(
                "Stored fork-point for <bold>{branch}</> is not in its history; using merge-base"
            ))
        );
        return (
            merge_base.to_string(),
            "using merge-base: stored fork-point is not in the branch's history".to_string(),
        );
    }
    if fp == merge_base {
        return (
            merge_base.to_string(),
            "using stored fork-point (same as merge-base)".to_string(),
        );
    }
    if is_ancestor(fp, merge_base) {
        return (
            merge_base.to_string(),
            format!("using merge-base: stored fork-point is stale ({branch} was rebased onto a newer {parent})"),
        );
    }
    if is_ancestor(merge_base, fp) {
        return (
            fp.to_string(),
            format!("using stored fork-point: {parent} was rebased since last sync"),
        );
    }
    eprintln!(
        "{}",
        warning_message(cformat!(
            "Stored fork-point for <bold>{branch}</> is unrelated to its merge-base with <bold>{parent}</>; using merge-base"
        ))
    );
    (
        merge_base.to_string(),
        "using merge-base: stored fork-point is unrelated to the merge-base".to_string(),
    )
}

/// Parse a stack file (git-machete compatible format) into a parent map.
///
/// The full git-machete format is indentation-based, one branch per line,
/// with the root (default branch) at the top:
/// ```text
/// main
///     pr1
///         pr2
///             pr3
///     other-pr
/// ```
///
/// Note: `format_stack_file` omits the root branch when writing, so files
/// produced by worktrunk start at the first child level. Both formats are
/// accepted when reading.
///
/// Returns a map of branch -> parent. The root branch (first line, no indent)
/// is expected to match the default branch and is not included in the map.
fn parse_stack_file(
    content: &str,
    default_branch: &str,
) -> anyhow::Result<HashMap<String, String>> {
    let mut parent_map: HashMap<String, String> = HashMap::new();
    // Stack of (indent_level, branch_name)
    let mut stack: Vec<(usize, String)> = Vec::new();

    for raw_line in content.lines() {
        // Skip empty lines and comments
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // Strip annotations after the branch name (machete supports "branch  annotation")
        let Some(branch) = trimmed.split_whitespace().next() else {
            continue;
        };

        // Determine indent level (tabs counted individually, spaces by raw count)
        let indent = if raw_line.starts_with('\t') {
            raw_line.len() - raw_line.trim_start_matches('\t').len()
        } else {
            // Count raw leading whitespace chars — works with consistent spacing
            raw_line.len() - raw_line.trim_start().len()
        };

        // Pop stack back to find the parent at this indent level
        while let Some(&(level, _)) = stack.last() {
            if level >= indent {
                stack.pop();
            } else {
                break;
            }
        }

        let parent = stack
            .last()
            .map(|(_, b)| b.clone())
            .unwrap_or_else(|| default_branch.to_string());

        // The root entry (default branch itself) is not added to the map
        if branch != default_branch {
            parent_map.insert(branch.to_string(), parent);
        }

        stack.push((indent, branch.to_string()));
    }

    Ok(parent_map)
}

/// Format the dependency tree as a stack file (git-machete compatible format).
fn format_stack_file(tree: &DependencyTree) -> String {
    let mut output = String::new();
    format_stack_node(tree, &tree.root, 0, &mut output);
    output
}

fn format_stack_node(tree: &DependencyTree, branch: &str, depth: usize, output: &mut String) {
    // Don't write the root (default branch) — it's implicit
    if depth > 0 {
        for _ in 0..depth - 1 {
            output.push('\t');
        }
        output.push_str(branch);
        output.push('\n');
    }

    if let Some(node) = tree.nodes.get(branch) {
        for child in &node.children {
            format_stack_node(tree, child, depth + 1, output);
        }
    }
}

fn write_stack_file(repo: &Repository, tree: &DependencyTree) -> anyhow::Result<()> {
    let stack_file_path = repo.wt_dir().join(STACK_FILE);
    let content = format_stack_file(tree);
    std::fs::create_dir_all(repo.wt_dir()).context("Failed to create .git/wt directory")?;
    std::fs::write(&stack_file_path, &content).context("Failed to write stack file")?;
    Ok(())
}

/// Whether `branch` contains any of `parent`'s own commits (those not on
/// `root`). A parent with no commits beyond `root` counts as built on.
///
/// Used to flag a declared parent the history disagrees with: the branch was
/// never stacked on it. A branch merely behind its parent still builds on it.
fn builds_on(repo: &Repository, branch: &str, parent: &str, root: &str) -> anyhow::Result<bool> {
    if repo.count_commits(root, parent)? == 0 {
        return Ok(true);
    }
    let (Some(with_parent), Some(with_root)) = (
        repo.merge_base(branch, parent)?,
        repo.merge_base(branch, root)?,
    ) else {
        return Ok(false);
    };
    // The branch shares nothing with the parent beyond what it shares with
    // the root: none of the parent's own commits are in it.
    Ok(!repo.is_ancestor_by_sha(&with_parent, &with_root)?)
}

/// Build the dependency tree from worktree branches.
///
/// For each branch B, finds the closest parent P where merge_base(P, B) is
/// nearest to B's tip (fewest commits ahead). Integrated branches are excluded
/// and their children reparented.
///
/// Branches listed in the stack file (`.git/wt/stack`) keep their recorded
/// parent; the rest are placed by merge-base inference. Parents declared in
/// gh-stack (`gh_stack_parents`) override both.
fn build_dependency_tree(
    repo: &Repository,
    gh_stack_parents: Option<&HashMap<String, String>>,
    unfetched: &HashSet<String>,
) -> anyhow::Result<(DependencyTree, Vec<IntegratedBranch>)> {
    let default_branch = repo
        .default_branch()
        .context("Cannot determine default branch")?;

    let worktrees = repo.list_worktrees()?;

    // Collect branches with worktrees, filtering detached/bare
    let mut branches: Vec<(String, PathBuf)> = Vec::new();
    for wt in worktrees {
        if wt.bare || wt.detached {
            continue;
        }
        if let Some(ref branch) = wt.branch {
            branches.push((branch.clone(), wt.path.clone()));
        }
    }

    // Ensure default branch is included (may be the main worktree)
    let has_default = branches.iter().any(|(b, _)| b == &default_branch);
    if !has_default {
        bail!(
            "Default branch '{}' has no worktree. Cannot build dependency tree.",
            default_branch
        );
    }

    // Check for integrated branches.
    //
    // Without a stack file, we only check against the default branch (main).
    // With a stack file, we also check against each branch's explicit parent,
    // which detects merges between non-default branches (e.g., PR2 squash-merged
    // into PR1).
    //
    // `integration_reason` resolves the target's upstream itself, so passing the
    // local default branch also catches branches merged only on the remote.
    let snapshot = repo.capture_refs()?;

    // branch -> (worktree path, target it was found integrated into)
    let mut integrated: HashMap<String, (PathBuf, String)> = HashMap::new();

    // Set of locally-known branch names (for validating stack file references)
    let local_branches: std::collections::HashSet<&str> =
        branches.iter().map(|(b, _)| b.as_str()).collect();

    // Parse stack file once (used for parent detection, integration checks, and reparenting)
    let stack_file_path = repo.wt_dir().join(STACK_FILE);
    let mut explicit_parents: HashMap<String, String> = if stack_file_path.exists() {
        let content =
            std::fs::read_to_string(&stack_file_path).context("Failed to read stack file")?;
        parse_stack_file(&content, &default_branch)?
    } else {
        HashMap::new()
    };

    // Parents declared in gh-stack beat the stack file and inference, but only
    // for worktree branches, and only when the declared parent is one too.
    let mut gh_stack_branches: HashSet<String> = HashSet::new();
    for (branch, parent) in gh_stack_parents.into_iter().flatten() {
        if !local_branches.contains(branch.as_str()) {
            continue;
        }
        if !local_branches.contains(parent.as_str()) {
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "gh-stack declares <bold>{}</> as the parent of <bold>{}</>, but it has no worktree. Ignoring it.",
                    parent,
                    branch,
                ))
            );
            continue;
        }
        if parent != &default_branch && !builds_on(repo, branch, parent, &default_branch)? {
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "gh-stack declares <bold>{}</> as the parent of <bold>{}</>, but <bold>{}</> has none of its commits. Rebasing onto it anyway.",
                    parent,
                    branch,
                    branch,
                ))
            );
        }
        explicit_parents.insert(branch.clone(), parent.clone());
        gh_stack_branches.insert(branch.clone());
    }
    let has_stack_file = !explicit_parents.is_empty();

    // Phase 1: Check integration against default branch (always)
    for (branch, path) in &branches {
        if branch == &default_branch {
            continue;
        }
        let (_, reason) = repo.integration_reason(&snapshot, branch, &default_branch)?;
        if reason.is_some() {
            integrated.insert(branch.clone(), (path.clone(), default_branch.clone()));
        }
    }

    // Phase 2: With stack file, also check integration against each branch's
    // explicit parent. This catches merges between stacked branches (e.g.,
    // PR2 squash-merged into PR1).
    if has_stack_file {
        for (branch, path) in &branches {
            if branch == &default_branch || integrated.contains_key(branch) {
                continue;
            }
            if let Some(parent) = explicit_parents.get(branch) {
                if parent != &default_branch && local_branches.contains(parent.as_str()) {
                    let (_, reason) = repo.integration_reason(&snapshot, branch, parent)?;
                    if reason.is_some() {
                        integrated.insert(branch.clone(), (path.clone(), parent.clone()));
                    }
                }
            }
        }
    }

    // A branch merged locally whose remote branch got commits that aren't
    // merged (a maintainer's follow-up) isn't done. Keep it in the stack, so
    // the remote check pulls or holds it, instead of pruning it and rebasing
    // its children past those commits.
    let remotes = branch_remotes(repo);
    integrated.retain(|branch, (_, target)| {
        let why = match unmerged_remote_commits(repo, &remotes, branch, target, &default_branch, unfetched) {
            Ok(false) => return true,
            Ok(true) => "its remote branch has commits that aren't, pushed from somewhere else".to_string(),
            Err(e) => format!("its remote branch couldn't be checked ({e})"),
        };
        eprintln!(
            "{}",
            warning_message(cformat!(
                "<bold>{branch}</> is merged into <bold>{target}</>, but {why}. Keeping it in the stack."
            ))
        );
        false
    });

    // Determine parent for each branch. Branches listed in the stack file keep
    // their recorded parent; branches missing from it (no stack file yet, or
    // created after the last sync) get one inferred from the commit graph.
    let mut parent_map: HashMap<String, (String, Option<String>)> = HashMap::new();

    for (branch, _) in &branches {
        if branch == &default_branch || integrated.contains_key(branch) {
            continue;
        }
        if let Some(parent) = explicit_parents.get(branch) {
            let parent = Some(parent)
                .filter(|p| local_branches.contains(p.as_str()))
                .cloned()
                .unwrap_or_else(|| default_branch.clone());
            parent_map.insert(branch.clone(), (parent, None));
        }
    }

    let needs_inference = branches.iter().any(|(b, _)| {
        b != &default_branch && !integrated.contains_key(b) && !explicit_parents.contains_key(b)
    });
    if needs_inference {
        // Limitation: after syncing + adding a mid-stack commit, the parent
        // branch becomes "diverged" and may lose to the default branch (a
        // true ancestor). The auto-saved stack file (`.git/wt/stack`) avoids
        // this by preserving explicit parent relationships across syncs.
        //
        // Listed branches are skipped (their parent is already known) but stay
        // candidates, so a new branch stacked on one of them still finds it.
        let branch_names: Vec<&str> = branches.iter().map(|(b, _)| b.as_str()).collect();
        let skip: std::collections::HashSet<&str> = integrated
            .keys()
            .map(String::as_str)
            .chain(
                branch_names
                    .iter()
                    .copied()
                    .filter(|b| explicit_parents.contains_key(*b)),
            )
            .collect();
        let inferred = crate::parent_infer::infer_parents(
            repo,
            &branch_names,
            &default_branch,
            &skip,
            crate::parent_infer::MemoryBudget::default(),
        )?;
        for warning in inferred.equidistant {
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "Branch <bold>{}</> has equidistant parents: {}. Picked <bold>{}</>.",
                    warning.branch,
                    warning.candidates.join(", "),
                    warning.picked,
                ))
            );
        }
        for (branch, parent) in inferred.parents {
            parent_map.insert(branch, (parent, None));
        }
    }

    // Reparent children of integrated branches.
    //
    // If branch X's parent was integrated, walk up the tree to find the first
    // non-integrated ancestor. With a stack file, this uses the explicit parent
    // chain (e.g., pr2 integrated into pr1 → pr3 reparents to pr1). Without a
    // stack file, falls back to the default branch.
    for (parent, original_parent) in parent_map.values_mut() {
        if integrated.contains_key(parent.as_str()) {
            let old_parent = parent.clone();
            // Walk up the tree to find the first non-integrated ancestor.
            let mut new_parent = explicit_parents
                .get(parent.as_str())
                .filter(|p| local_branches.contains(p.as_str()))
                .cloned()
                .unwrap_or_else(|| default_branch.clone());
            // Keep walking if that ancestor is also integrated.
            // Track visited to prevent infinite loops from cycles in the stack file.
            let mut visited = std::collections::HashSet::new();
            while integrated.contains_key(new_parent.as_str()) {
                if !visited.insert(new_parent.clone()) {
                    new_parent = default_branch.clone();
                    break;
                }
                new_parent = explicit_parents
                    .get(new_parent.as_str())
                    .filter(|p| local_branches.contains(p.as_str()))
                    .cloned()
                    .unwrap_or_else(|| default_branch.clone());
            }
            *parent = new_parent;
            *original_parent = Some(old_parent);
        }
    }

    // Build the tree structure
    let mut nodes: HashMap<String, TreeNode> = HashMap::new();

    // Add root node
    let root_path = branches
        .iter()
        .find(|(b, _)| b == &default_branch)
        .map(|(_, p)| p.clone())
        .unwrap_or_default();

    nodes.insert(
        default_branch.clone(),
        TreeNode {
            branch: default_branch.clone(),
            path: root_path,
            parent: None,
            original_parent: None,
            children: Vec::new(),
        },
    );

    // Add all other nodes (skip integrated branches)
    for (branch, path) in &branches {
        if branch == &default_branch || integrated.contains_key(branch) {
            continue;
        }
        let (parent, orig_parent) = parent_map
            .get(branch)
            .cloned()
            .unwrap_or((default_branch.clone(), None));

        nodes.insert(
            branch.clone(),
            TreeNode {
                branch: branch.clone(),
                path: path.clone(),
                parent: Some(parent.clone()),
                original_parent: orig_parent,
                children: Vec::new(),
            },
        );
    }

    for why in attach_unreachable(&mut nodes, &default_branch) {
        eprintln!("{}", warning_message(why));
    }

    // Wire up children
    let branches_with_parents: Vec<(String, String)> = nodes
        .iter()
        .filter_map(|(b, n)| n.parent.as_ref().map(|p| (b.clone(), p.clone())))
        .collect();

    for (branch, parent) in branches_with_parents {
        if let Some(parent_node) = nodes.get_mut(&parent) {
            parent_node.children.push(branch);
        }
    }

    // Sort children for deterministic order
    for node in nodes.values_mut() {
        node.children.sort();
    }

    let mut integrated_list = Vec::with_capacity(integrated.len());
    for (branch, (path, target)) in integrated {
        let merged_upstream = match snapshot.upstream_of(&target) {
            Some(upstream) => repo
                .integration_reason(&snapshot, &branch, upstream)?
                .1
                .is_some(),
            None => false,
        };
        integrated_list.push(IntegratedBranch {
            branch,
            path,
            merged_upstream,
            target_upstream: remotes
                .get(&target)
                .map(|r| r.upstream_ref.clone())
                .unwrap_or_default(),
            target,
        });
    }

    Ok((
        DependencyTree {
            root: default_branch,
            nodes,
            gh_stack: gh_stack_branches,
        },
        integrated_list,
    ))
}

/// A fast-forward of the root branch that `--pull` would perform (dry-run).
/// Put every branch whose parent chain never reaches `root` directly on
/// `root`, and say why. Such a branch would otherwise drop out of the tree
/// and be silently skipped by rebase, push and prune.
///
/// Two ways to get there: a loop (two branches that diverged from an old
/// `main` at the same point can each look like the other's closest parent),
/// or a parent that isn't in the tree. Every branch in a loop goes on `root`:
/// none of them contains the others, so none is a better parent.
fn attach_unreachable(nodes: &mut HashMap<String, TreeNode>, root: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut names: Vec<String> = nodes.keys().filter(|b| *b != root).cloned().collect();
    names.sort();
    for start in names {
        let mut path: Vec<String> = Vec::new();
        let mut current = start;
        while let Some(parent) = nodes.get(&current).and_then(|n| n.parent.clone()) {
            if parent == root {
                break;
            }
            if let Some(pos) = path.iter().position(|b| *b == parent) {
                let mut members: Vec<String> = path[pos..].to_vec();
                members.push(current.clone());
                members.sort();
                members.dedup();
                for member in &members {
                    if let Some(node) = nodes.get_mut(member) {
                        node.parent = Some(root.to_string());
                    }
                }
                warnings.push(format!(
                    "{} each look like the other's parent, which can't both be true; putting them on {root}",
                    members.join(" and ")
                ));
                break;
            }
            if !nodes.contains_key(&parent) {
                if let Some(node) = nodes.get_mut(&current) {
                    node.parent = Some(root.to_string());
                }
                warnings.push(format!(
                    "{current}'s parent {parent} is not in the tree; putting {current} on {root}"
                ));
                break;
            }
            path.push(current);
            current = parent;
        }
    }
    warnings
}

struct PendingFastForward {
    upstream: String,
    /// Worktree where the root is checked out.
    worktree: PathBuf,
}

/// Worktree that has `branch` checked out, if any.
fn worktree_for_branch(repo: &Repository, branch: &str) -> anyhow::Result<Option<PathBuf>> {
    Ok(repo
        .list_worktrees()?
        .iter()
        .find(|wt| !wt.bare && !wt.detached && wt.branch.as_deref() == Some(branch))
        .map(|wt| wt.path.clone()))
}

/// Compare the root branch with its upstream and, with `--pull`, fast-forward it.
///
/// Runs after the fetch and before the dependency tree is built, so the
/// integration checks, `--prune` and every rebase see the updated root.
/// Stacked branches are never touched here.
///
/// Never fails the run: a root that can't be fast-forwarded (diverged, dirty
/// worktree, no upstream) gets a warning and the sync continues on the local
/// ref as it always has. Without `--pull`, a root that is behind its upstream
/// still gets a warning, so a rebase onto a stale `main` is no longer silent.
///
/// Returns the fast-forward that a dry run would perform, for the plan.
fn update_root(
    repo: &Repository,
    root: &str,
    worktree: &Path,
    opts: &SyncOptions,
) -> anyhow::Result<Option<PendingFastForward>> {
    let Some(upstream) = repo.branch(root).upstream()? else {
        if opts.pull {
            eprintln!(
                "{}",
                warning_message(cformat!("<bold>{root}</> has no upstream; nothing to pull"))
            );
        }
        return Ok(None);
    };

    let local_sha = repo.run_command(&["rev-parse", "--verify", &format!("refs/heads/{root}")])?;
    let local_sha = local_sha.trim();
    let upstream_sha =
        repo.run_command(&["rev-parse", "--verify", &format!("{upstream}^{{commit}}")])?;
    let upstream_sha = upstream_sha.trim();

    if local_sha == upstream_sha {
        if opts.pull {
            eprintln!(
                "{}",
                success_message(cformat!(
                    "<bold>{root}</> is up to date with <bold>{upstream}</>"
                ))
            );
        }
        return Ok(None);
    }

    // Only a root whose tip is an ancestor of its upstream can be
    // fast-forwarded. Ahead-only roots have nothing to pull.
    if !repo.is_ancestor_by_sha(local_sha, upstream_sha)? {
        if !repo.is_ancestor_by_sha(upstream_sha, local_sha)? {
            let ahead = repo.count_commits(upstream_sha, local_sha)?;
            let behind = repo.count_commits(local_sha, upstream_sha)?;
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "<bold>{root}</> has diverged from <bold>{upstream}</> ({ahead} ahead, {behind} behind); not fast-forwarding. Merge or rebase it manually."
                ))
            );
        }
        return Ok(None);
    }

    let behind = repo.count_commits(local_sha, upstream_sha)?;
    let commits = if behind == 1 { "commit" } else { "commits" };

    if !opts.pull {
        eprintln!(
            "{}",
            warning_message(cformat!(
                "<bold>{root}</> is {behind} {commits} behind <bold>{upstream}</>; run with --pull to update it"
            ))
        );
        return Ok(None);
    }

    let short_old = repo.run_command(&["rev-parse", "--short", local_sha])?;
    let short_new = repo.run_command(&["rev-parse", "--short", upstream_sha])?;
    let range = format!("{}..{}", short_old.trim(), short_new.trim());

    if opts.dry_run {
        eprintln!(
            "{}",
            progress_message(cformat!(
                "Would fast-forward <bold>{root}</> {range} ({behind} {commits})"
            ))
        );
        eprintln!(
            "{}",
            hint_message(
                "Dry run skips the fetch, so this is based on the current remote-tracking refs and may be stale."
            )
        );
        return Ok(Some(PendingFastForward {
            upstream,
            worktree: worktree.to_path_buf(),
        }));
    }

    match fast_forward_worktree(repo, &upstream, worktree) {
        Ok(()) => eprintln!(
            "{}",
            success_message(cformat!(
                "Fast-forwarded <bold>{root}</> {range} ({behind} {commits})"
            ))
        ),
        Err(e) => {
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "Could not fast-forward <bold>{root}</> to <bold>{upstream}</>: {e}"
                ))
            );
            eprintln!(
                "{}",
                hint_message(cformat!(
                    "Continuing with the local <bold>{root}</>, which is {behind} {commits} behind."
                ))
            );
        }
    }
    Ok(None)
}

/// A stack branch whose remote branch has commits it never had.
struct StackRemote<'a> {
    branch: &'a str,
    dest: PushDest,
    worktree: PathBuf,
    /// `Behind` or `Diverged`; `Err` when the comparison itself failed.
    relation: Result<Relation, String>,
}

/// Stack branches someone else pushed to, typically a maintainer editing a
/// PR. Compared with the branch's push destination, the same ref `--push`
/// would overwrite.
fn stack_remote_changes<'a>(
    repo: &Repository,
    tree: &DependencyTree,
    branches: &[&'a str],
    unfetched: &HashSet<String>,
) -> Vec<StackRemote<'a>> {
    let remotes = branch_remotes(repo);
    let root = root_tips(repo, &tree.root);
    let root: Vec<&str> = root.iter().map(String::as_str).collect();
    let mut changes = Vec::new();
    for &branch in branches {
        let Some(node) = tree.nodes.get(branch) else {
            continue;
        };
        let Some(info) = remotes.get(branch) else {
            continue;
        };
        let Some(dest) = info.push.as_ref() else {
            // Pushed somewhere that can't be checked: don't build on it.
            if let (Some(problem), Some(remote)) =
                (&info.push_problem, info.upstream.split('/').next())
            {
                changes.push(StackRemote {
                    branch,
                    dest: PushDest {
                        remote: remote.to_string(),
                        remote_branch: branch.to_string(),
                        tracking: info.upstream_ref.clone(),
                    },
                    worktree: node.path.clone(),
                    relation: Err(problem.clone()),
                });
            }
            continue;
        };
        // Not this branch's own remote branch: the push step refuses it, and
        // it's no stand-in for "what others pushed to this branch".
        if shared_destination(&remotes, branch, &tree.root).is_some() {
            continue;
        }
        let relation = if unfetched.contains(&dest.remote) {
            Err(format!(
                "fetching {} failed, so what's there is unknown",
                dest.remote
            ))
        } else {
            match remote_state(repo, branch, &dest.tracking, &[], &root) {
                Ok(None) => continue,
                Ok(Some(state)) => match state.relation {
                    r @ (Relation::Behind(_) | Relation::Diverged(_)) => Ok(r),
                    _ => continue,
                },
                // Can't tell, so don't build on it.
                Err(e) => Err(e.to_string()),
            }
        };
        changes.push(StackRemote {
            branch,
            dest: dest.clone(),
            worktree: node.path.clone(),
            relation,
        });
    }
    changes
}

/// What happens to stack branches someone else pushed to.
struct StackPulls<'a, 'b> {
    /// Behind only, and `--pull` given: fast-forward them.
    to_pull: Vec<&'b StackRemote<'a>>,
    /// Skipped with the branches on them: not rebased, not pushed.
    held: HashSet<&'a str>,
}

/// Decide what happens to stack branches someone else pushed to, before
/// anything is rebased onto them.
///
/// Rebasing such a branch would build on a stale tip and turn "behind" into
/// "diverged", and its children would be rebased and pushed on top of that.
/// So with `--pull` a branch that is only behind is fast-forwarded (returned
/// here, applied by [`pull_stack_branches`]). Any other is held back: it and
/// the branches on it are skipped, not rebased, not pushed.
fn plan_stack_pulls<'a, 'b>(
    repo: &Repository,
    changes: &'b [StackRemote<'a>],
    opts: &SyncOptions,
) -> StackPulls<'a, 'b> {
    let mut to_pull = Vec::new();
    let mut held = HashSet::new();
    for change in changes {
        let StackRemote {
            branch, relation, ..
        } = change;
        let tracking = change.dest.short();
        let skip = match relation {
            Err(e) => format!("couldn't compare it with <bold>{tracking}</>: {e}"),
            Ok(Relation::Behind(n)) if opts.pull => {
                if !opts.dry_run {
                    to_pull.push(change);
                    continue;
                }
                // The real run's merge would refuse these; say so now.
                match fast_forward_blocker(repo, change) {
                    Some(why) => {
                        format!("couldn't fast-forward it to <bold>{tracking}</>: {why}")
                    }
                    None => {
                        eprintln!(
                            "{}",
                            progress_message(cformat!(
                                "Would fast-forward <bold>{branch}</> to <bold>{tracking}</> ({})",
                                commits(*n)
                            ))
                        );
                        to_pull.push(change);
                        continue;
                    }
                }
            }
            Ok(Relation::Behind(n)) => format!(
                "<bold>{tracking}</> has {} it never had, pushed from somewhere else. Run with --pull to fast-forward it first.",
                commits(*n)
            ),
            Ok(Relation::Diverged(n)) => format!(
                "it has diverged from <bold>{tracking}</>, which has {} it never had (pushed from somewhere else, or your reflog no longer remembers them). Combine them with <bold>{branch}</> by hand, then run wt sync.",
                commits(*n)
            ),
            Ok(_) => continue,
        };
        held.insert(*branch);
        eprintln!(
            "{}",
            warning_message(cformat!("Skipping <bold>{branch}</>: {skip}"))
        );
    }
    StackPulls { to_pull, held }
}

/// Why `git merge --ff-only` would refuse to fast-forward this worktree, as
/// far as can be told without trying: an operation in progress, uncommitted
/// changes, or an untracked or ignored file where the remote adds one.
fn fast_forward_blocker(repo: &Repository, change: &StackRemote) -> Option<String> {
    let wt = repo.worktree_at(&change.worktree);
    if let Ok(Some(op)) = wt.operation_in_progress() {
        let op: &'static str = op.into();
        return Some(format!("its worktree has a {op} in progress"));
    }
    let status = wt
        .run_command(&["status", "--porcelain", "-uno"])
        .unwrap_or_default();
    if !status.trim().is_empty() {
        return Some(format!(
            "its worktree {} has uncommitted changes",
            change.worktree.display()
        ));
    }
    let local = format!("refs/heads/{}", change.branch);
    let added = repo
        .run_command(&[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=A",
            &local,
            &change.dest.tracking,
        ])
        .unwrap_or_default();
    // A new path is in the way if it, or a directory on its way, is taken by
    // something the branch doesn't track: an untracked or ignored file.
    for path in added.split('\0').filter(|p| !p.is_empty()) {
        let parts: Vec<&str> = path.split('/').collect();
        let mut prefix = PathBuf::new();
        for (i, part) in parts.iter().enumerate() {
            prefix.push(part);
            let Ok(meta) = std::fs::symlink_metadata(change.worktree.join(&prefix)) else {
                break; // nothing there
            };
            if i + 1 < parts.len() && meta.is_dir() {
                continue; // a directory on the way: fine
            }
            let taken = prefix.to_string_lossy();
            let tracked = repo
                .run_command(&[
                    "ls-tree",
                    "--full-tree",
                    "--name-only",
                    &local,
                    "--",
                    &taken,
                ])
                .map_or(true, |out| !out.trim().is_empty());
            if !tracked {
                return Some(format!(
                    "{taken} exists in its worktree and the remote adds {path}"
                ));
            }
            break;
        }
    }
    None
}

/// Fast-forward the stack branches [`plan_stack_pulls`] picked. One that
/// can't be (say its worktree has a merge in progress) is held back too.
fn pull_stack_branches(repo: &Repository, stack: &mut StackPulls) {
    let StackPulls { to_pull, held } = stack;
    for change in to_pull.iter() {
        let StackRemote {
            branch,
            dest,
            worktree,
            relation,
        } = change;
        let tracking = dest.short();
        let n = match relation {
            Ok(Relation::Behind(n)) => *n,
            _ => 0,
        };
        match fast_forward_worktree(repo, &dest.tracking, worktree) {
            Ok(()) => eprintln!(
                "{}",
                success_message(cformat!(
                    "Fast-forwarded <bold>{branch}</> to <bold>{tracking}</> ({})",
                    commits(n)
                ))
            ),
            Err(e) => {
                held.insert(*branch);
                eprintln!(
                    "{}",
                    warning_message(cformat!(
                        "Skipping <bold>{branch}</>: couldn't fast-forward it to <bold>{tracking}</>: {e}"
                    ))
                );
            }
        }
    }
}

/// Fast-forward the branch checked out in `worktree` to `target`.
///
/// Goes through `git merge --ff-only` in that worktree so the index and
/// working tree follow the branch. That is only safe in a clean worktree with
/// no operation in progress; otherwise the branch is left alone. Ignored
/// files the merge would overwrite (a local config the remote starts
/// tracking) make it fail instead. The caller has already proven this is a
/// fast-forward.
fn fast_forward_worktree(repo: &Repository, target: &str, worktree: &Path) -> anyhow::Result<()> {
    let wt = repo.worktree_at(worktree);
    if let Some(op) = wt.operation_in_progress()? {
        let op: &'static str = op.into();
        bail!("its worktree has a {op} in progress");
    }
    let status = wt.run_command(&["status", "--porcelain", "-uno"])?;
    if !status.trim().is_empty() {
        bail!(
            "its worktree {} has uncommitted changes",
            worktree.display()
        );
    }
    wt.run_command(&["merge", "--ff-only", "--no-overwrite-ignore", target])
        .context("git merge --ff-only failed")?;
    Ok(())
}

/// Execute the sync operation.
/// Parents declared in gh-stack, when they apply to this run.
///
/// Refuses to run while a gh-stack rebase or modify is paused, since its
/// branches are mid-rewrite. The catalog is checked before gh-stack's
/// installation, so repos that never used gh-stack pay for one `stat`.
fn gh_stack_parents(
    repo: &Repository,
    opts: &SyncOptions,
) -> anyhow::Result<Option<HashMap<String, String>>> {
    if opts.gh_stack == Some(false) {
        return Ok(None);
    }
    if opts.gh_stack == Some(true) && !gh_stack::is_installed() {
        bail!("gh-stack is not installed: gh extension install github/gh-stack");
    }
    let common_dir = repo.git_common_dir();
    if let Some(op) = gh_stack::paused_operation(common_dir) {
        bail!(
            "A gh-stack {op} is paused. Finish it with `gh stack {op} --continue` or `gh stack {op} --abort` first, or pass --no-gh-stack."
        );
    }
    match gh_stack::read_catalog(common_dir) {
        Catalog::Absent => Ok(None),
        Catalog::Unsupported(why) => {
            if opts.verbose {
                eprintln!("{}", hint_message(format!("Ignoring gh-stack: {why}")));
            }
            Ok(None)
        }
        Catalog::Parents(parents) => {
            if opts.gh_stack.is_none() && !gh_stack::is_installed() {
                if opts.verbose {
                    eprintln!(
                        "{}",
                        hint_message("Ignoring gh-stack's stacks: gh-stack is not installed")
                    );
                }
                return Ok(None);
            }
            Ok(Some(parents))
        }
    }
}

/// Split the selected part of the tree into stacks gh-stack can hold: one per
/// child of the root, kept only when it is a straight line with no branch
/// already in gh-stack. Returns the chains (bottom to top) and why each
/// skipped stack was skipped.
fn gh_stack_chains(
    tree: &DependencyTree,
    selected: &[&str],
    registered: &HashSet<String>,
) -> (Vec<Vec<String>>, Vec<String>) {
    let mut chains = Vec::new();
    let mut skipped = Vec::new();
    let Some(root) = tree.nodes.get(&tree.root) else {
        return (chains, skipped);
    };
    for bottom in root
        .children
        .iter()
        .filter(|b| selected.contains(&b.as_str()))
    {
        let mut chain = vec![bottom.clone()];
        let mut fan_out = None;
        loop {
            let top = chain.last().unwrap();
            let children = tree.nodes.get(top).map_or(&[][..], |n| &n.children[..]);
            match children {
                [] => break,
                [child] => chain.push(child.clone()),
                _ => {
                    fan_out = Some(format!(
                        "{top} has {} branches on top of it ({}), and gh-stack stacks are a straight line",
                        children.len(),
                        children.join(", ")
                    ));
                    break;
                }
            }
        }
        if let Some(why) = fan_out {
            skipped.push(format!("Skipping the stack starting at {bottom}: {why}"));
        } else if let Some(known) = chain.iter().find(|b| registered.contains(*b)) {
            skipped.push(format!(
                "Skipping the stack starting at {bottom}: {known} is already in a gh-stack stack"
            ));
        } else {
            chains.push(chain);
        }
    }
    (chains, skipped)
}

/// `--gh-stack-init`: print (or run) `gh stack init` for each stack.
fn register_with_gh_stack(
    repo: &Repository,
    tree: &DependencyTree,
    selected: &[&str],
    root_worktree: &Path,
    mode: GhStackInit,
    dry_run: bool,
) -> anyhow::Result<()> {
    let registered = gh_stack::registered_branches(repo.git_common_dir())?;
    let (chains, skipped) = gh_stack_chains(tree, selected, &registered);
    for why in &skipped {
        eprintln!("{}", warning_message(why));
    }
    if chains.is_empty() {
        eprintln!(
            "{}",
            success_message("No stacks to register with gh-stack.")
        );
        return Ok(());
    }
    let run = mode == GhStackInit::Run && !dry_run;
    if run && !gh_stack::is_installed() {
        bail!("gh-stack is not installed: gh extension install github/gh-stack");
    }
    for chain in &chains {
        if run {
            gh_stack::init(root_worktree, &tree.root, chain)?;
        } else {
            println!("gh stack init --base {} {}", tree.root, chain.join(" "));
        }
    }
    if !run {
        eprintln!(
            "{}",
            hint_message("Run these to register the stacks, or pass --gh-stack-init=run")
        );
    }
    Ok(())
}

pub fn handle_sync(opts: SyncOptions) -> anyhow::Result<()> {
    let repo = Repository::current()?;

    // The root must be checked out somewhere: the dependency tree needs its
    // worktree, and `--pull` fast-forwards through it. Check up front so a
    // run that is going to fail does so before fetching or moving any ref.
    let default_branch = repo
        .default_branch()
        .context("Cannot determine default branch")?;
    let Some(root_worktree) = worktree_for_branch(&repo, &default_branch)? else {
        bail!("Default branch '{default_branch}' has no worktree. Cannot build dependency tree.");
    };

    // Before anything moves: gh-stack may be paused mid-rebase, and its
    // declared parents feed the tree below.
    let gh_stack_parents = gh_stack_parents(&repo, &opts)?;

    // Fetch from remote if requested (skip in dry-run)
    let mut unfetched = HashSet::new();
    if opts.fetch && !opts.dry_run {
        eprintln!("{}", progress_message(cformat!("Fetching from remote...")));
        unfetched = fetch(&repo, &default_branch)?;
        eprintln!("{}", success_message("Fetch complete"));
    }

    // Fast-forward (or at least check) the root branch before planning, so
    // the tree is built against the root the remote actually has.
    let pending_ff = update_root(&repo, &default_branch, &root_worktree, &opts)?;

    // Build dependency tree
    let (tree, integrated) = build_dependency_tree(&repo, gh_stack_parents.as_ref(), &unfetched)?;

    // Determine which branches to sync
    let current_wt = repo.current_worktree();
    let current_branch = current_wt.branch()?;

    let branches_to_sync: Vec<&str> = if !opts.all {
        let Some(ref current) = current_branch else {
            bail!("Current worktree has no branch. Use --all to sync all branches.");
        };
        let stack = tree.stack_containing(current);
        if current == &tree.root {
            announce_every_stack(&tree);
        }
        if stack.is_empty() {
            eprintln!(
                "{}",
                success_message(cformat!(
                    "Branch <bold>{current}</> is not part of any stack. Nothing to sync."
                ))
            );
            return Ok(());
        }
        stack
    } else {
        tree.topological_order()
    };

    if let Some(mode) = opts.gh_stack_init {
        return register_with_gh_stack(
            &repo,
            &tree,
            &branches_to_sync,
            &root_worktree,
            mode,
            opts.dry_run,
        );
    }

    if branches_to_sync.is_empty() && (!opts.prune || integrated.is_empty()) {
        let msg = if opts.push_only {
            "No branches to push."
        } else {
            "All branches are up to date."
        };
        eprintln!("{}", success_message(msg));
        return Ok(());
    }

    // Stack branches someone else pushed to: fast-forward them (--pull) or
    // hold them back, before anything is rebased onto them. --push-only
    // pushes as-is, and its push check alone keeps their commits.
    let stack_changes = if opts.push_only {
        Vec::new()
    } else {
        stack_remote_changes(&repo, &tree, &branches_to_sync, &unfetched)
    };
    let mut stack = plan_stack_pulls(&repo, &stack_changes, &opts);

    // Dry-run mode: show plan and exit
    if opts.dry_run {
        let dirty = if opts.push_only {
            Vec::new() // --push-only doesn't rebase, so doesn't need clean trees
        } else {
            dirty_worktrees(&repo, &tree, &branches_to_sync)?
        };
        if !dirty.is_empty() {
            eprintln!(
                "{}",
                warning_message(format!(
                    "The real run would stop before rebasing: uncommitted changes in {}. Commit or stash them first.",
                    dirty.join(", ")
                ))
            );
        }
        print_sync_plan(
            &repo,
            &tree,
            &branches_to_sync,
            &integrated,
            pending_ff.as_ref(),
            &stack,
            &opts,
        );
        return Ok(());
    }

    // Push-only mode: no rebase, so no worktree safety checks or state updates
    if opts.push_only {
        let outcome = push_branches(
            &repo,
            &tree,
            &branches_to_sync,
            opts.publish,
            &PushContext::default(),
        );
        if outcome.attempted == 0 && outcome.held == 0 && outcome.blocked == 0 {
            eprintln!("{}", success_message("Nothing to push."));
        }
        if let Some(problem) = push_problem(&outcome) {
            bail!("{problem}");
        }
        return Ok(());
    }

    // Pre-check: ensure all participating worktrees have no tracked changes.
    // Untracked files are safe — git rebase doesn't touch them.
    let dirty_branches = dirty_worktrees(&repo, &tree, &branches_to_sync)?;

    if !dirty_branches.is_empty() {
        let list = dirty_branches
            .iter()
            .map(|b| format!("  - {b}"))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(anyhow::anyhow!(
            "{list}\n\nCommit or stash changes before running `wt sync`."
        ))
        .context("worktrees have uncommitted changes");
    }

    // Also check for any in-progress rebases
    for &branch in &branches_to_sync {
        if let Some(node) = tree.nodes.get(branch) {
            let wt = repo.worktree_at(&node.path);
            if wt.operation_in_progress()? == Some(InProgressOperation::Rebase) {
                return Err(anyhow::anyhow!(
                    "Resolve it with `git rebase --continue` or `git rebase --abort` first."
                ))
                .context(format!("branch '{branch}' has a rebase in progress"));
            }
        }
    }

    // Persist the dependency tree to the stack file after all safety checks
    // pass. This ensures parent-based integration detection works (e.g., PR2
    // merged into PR1) and keeps the file in sync after integrated branches
    // are removed.
    write_stack_file(&repo, &tree)?;

    // Only now, with every worktree checked, move the stack branches --pull
    // fast-forwards.
    pull_stack_branches(&repo, &mut stack);

    // Tips before any rebase: the push check's proof that a rebased branch
    // had its old remote tip, even with reflogs off.
    let tips_before = branch_tips(&repo);

    // Load fork-points from the previous sync. These record each branch's
    // parent tip SHA, enabling `--onto` rebasing when a parent branch has
    // been rewritten (e.g., force-pushed or rebased itself).
    let mut fork_points = load_fork_points(&repo);

    // Execute rebases in topological order
    let mut rebased_count = 0;
    let mut skipped_count = 0;
    // Branches left alone because they (or a branch below them) would
    // conflict, or have commits on their remote branch they never had. Not
    // rebased, not pushed, fork-points untouched.
    let mut conflicted: HashSet<&str> = stack.held;

    for &branch in &branches_to_sync {
        let Some(node) = tree.nodes.get(branch) else {
            continue;
        };
        let Some(ref parent) = node.parent else {
            continue; // root node
        };
        if conflicted.contains(branch) {
            continue; // held back above, with a warning
        }
        if conflicted.contains(parent.as_str()) {
            conflicted.insert(branch);
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "Skipping <bold>{branch}</>: its parent <bold>{parent}</> was skipped"
                ))
            );
            continue;
        }

        let wt = repo.worktree_at(&node.path);

        // Check if already up-to-date
        let Some(mb) = repo.merge_base(parent, branch)? else {
            continue;
        };
        let parent_sha = repo.run_command(&["rev-parse", parent])?.trim().to_string();

        if mb == parent_sha {
            skipped_count += 1;
            fork_points.insert(branch.to_string(), parent_sha);
            eprintln!(
                "{}",
                success_message(cformat!(
                    "<bold>{branch}</> is up to date with <bold>{parent}</>"
                ))
            );
            continue;
        }

        let (rebase_base, reason) = choose_rebase_base(
            &repo,
            branch,
            parent,
            node.original_parent.as_deref(),
            fork_points.get(branch).map(String::as_str),
            &mb,
        );
        if opts.verbose {
            eprintln!("{}", hint_message(reason));
        }

        let merges = merge_commits(&repo, &rebase_base, parent, branch);
        if merges > 0 {
            conflicted.insert(branch);
            eprintln!(
                "{}",
                warning_message(merge_skip_reason(branch, parent, merges))
            );
            continue;
        }
        if let Some(files) = would_conflict(&repo, &rebase_base, parent, branch) {
            conflicted.insert(branch);
            eprintln!(
                "{}",
                warning_message(conflict_skip_reason(branch, parent, &files))
            );
            continue;
        }

        eprintln!(
            "{}",
            progress_message(cformat!(
                "Rebasing <bold>{branch}</> onto <bold>{parent}</>{}...",
                if let Some(orig) = &node.original_parent {
                    cformat!(" (was on integrated <bold>{orig}</>)")
                } else {
                    String::new()
                }
            ))
        );

        let result = wt.run_command(&["rebase", "--onto", parent, &rebase_base, branch]);
        if let Err(e) = result {
            if wt.operation_in_progress()? == Some(InProgressOperation::Rebase) {
                eprintln!(
                    "{}",
                    error_message(cformat!(
                        "Rebase conflict while rebasing <bold>{branch}</> onto <bold>{parent}</>"
                    ))
                );
                eprintln!(
                    "{}",
                    hint_message(cformat!(
                        "Resolve conflicts in {}, then run:\n  cd {}\n  git rebase --continue\n  wt sync",
                        node.path.display(),
                        node.path.display(),
                    ))
                );
                // Save fork-points for branches processed so far
                save_fork_points(&repo, &fork_points)?;
                std::process::exit(1);
            }
            return Err(e.context(format!("Failed to rebase {branch} onto {parent}")));
        }

        // Record the parent's current tip as the fork-point for next sync
        fork_points.insert(branch.to_string(), parent_sha.clone());

        rebased_count += 1;
        eprintln!(
            "{}",
            success_message(cformat!("Rebased <bold>{branch}</> onto <bold>{parent}</>"))
        );
    }

    // Summary
    if rebased_count == 0 && skipped_count > 0 {
        eprintln!("{}", success_message("All branches are up to date."));
    } else if rebased_count > 0 {
        eprintln!(
            "{}",
            success_message(cformat!(
                "Sync complete: {} rebased, {} already up to date.",
                rebased_count,
                skipped_count,
            ))
        );
    }

    // Push all branches with an upstream, except the ones left un-rebased.
    let mut push_outcome = None;
    if opts.push {
        let to_push: Vec<&str> = branches_to_sync
            .iter()
            .copied()
            .filter(|b| !conflicted.contains(b))
            .collect();
        let ctx = PushContext {
            tips_before,
            ..PushContext::default()
        };
        push_outcome = Some(push_branches(&repo, &tree, &to_push, opts.publish, &ctx));
    }

    // Prune integrated worktrees
    let mut prune_skipped: Vec<&str> = Vec::new();
    if opts.prune && !integrated.is_empty() {
        // Fresh snapshot: the rebase/push phases above may have moved refs.
        let snapshot = repo.capture_refs()?;
        let remotes = branch_remotes(&repo);
        eprintln!();
        for integrated_branch in &integrated {
            let IntegratedBranch {
                branch,
                path,
                merged_upstream,
                target,
                ..
            } = integrated_branch;
            // Decided before this run rebased and pushed; check again, in
            // case that moved the target (a reset parent, say, pushed).
            if repo
                .integration_reason(&snapshot, branch, target)?
                .1
                .is_none()
            {
                prune_skipped.push(branch.as_str());
                eprintln!(
                    "{}",
                    warning_message(cformat!(
                        "Not removing <bold>{branch}</>: it isn't merged into <bold>{target}</> any more"
                    ))
                );
                continue;
            }
            let has_upstream = repo.branch(branch).upstream().ok().flatten().is_some();
            // Still merged upstream after this run's pushes? A pushed reset
            // of the target can take the merge back out.
            let merged_upstream = *merged_upstream
                && snapshot.upstream_of(target).is_some_and(|upstream| {
                    repo.integration_reason(&snapshot, branch, upstream)
                        .is_ok_and(|(_, reason)| reason.is_some())
                });
            let mut keep_note = None;
            let delete = if has_upstream && merged_upstream {
                match remote_prune(
                    &repo,
                    &remotes,
                    integrated_branch,
                    &tree.root,
                    &unfetched,
                    false,
                ) {
                    RemotePrune::Delete(delete) => Some(delete),
                    RemotePrune::Keep(note) => {
                        keep_note = Some(note);
                        None
                    }
                    RemotePrune::Nothing => None,
                    RemotePrune::Skip(why) => {
                        prune_skipped.push(branch.as_str());
                        eprintln!("{}", warning_message(why));
                        continue;
                    }
                }
            } else {
                None
            };
            eprintln!(
                "{}",
                progress_message(cformat!(
                    "Removing integrated worktree <bold>{branch}</>..."
                ))
            );

            let output = remove_worktree_with_cleanup(
                &repo,
                &snapshot,
                path,
                RemoveOptions {
                    branch: Some(branch.clone()),
                    // We've already decided these branches are integrated, so skip
                    // the re-check and force-delete.
                    deletion_mode: BranchDeletionMode::ForceDelete,
                    target_branch: None,
                    force_worktree: opts.force,
                },
            );
            let output = match output {
                Ok(o) => o,
                Err(e) => {
                    eprintln!(
                        "{}",
                        error_message(cformat!(
                            "Failed to remove worktree for <bold>{branch}</>: {e}"
                        ))
                    );
                    eprintln!(
                        "{}",
                        hint_message(cformat!(
                            "Clean up the worktree manually, then run: git worktree remove {}",
                            path.to_string_lossy()
                        ))
                    );
                    continue;
                }
            };

            // Fast-path rename leaves the old directory in trash; delete it.
            if let Some(staged) = &output.staged_path {
                let _ = std::fs::remove_dir_all(staged);
            }

            // Surface any `branch -D` failure (worktree removal still succeeded).
            if let Some(Err(e)) = output.branch_result {
                eprintln!(
                    "{}",
                    warning_message(cformat!(
                        "Failed to delete local branch <bold>{branch}</>: {e}"
                    ))
                );
            }

            // Remote delete is still the caller's responsibility.
            if let Some(delete) = &delete {
                let args = delete.args();
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                if let Err(e) = repo.run_command(&args) {
                    if remote_branch_gone(&repo, delete) {
                        // Deleted on the server already (GitHub does on
                        // merge); our tracking ref was just stale.
                        let _ = repo.run_command(&[
                            "update-ref",
                            "-d",
                            &format!("refs/remotes/{}/{}", delete.remote, delete.remote_branch),
                        ]);
                    } else {
                        prune_skipped.push(branch.as_str());
                        eprintln!(
                            "{}",
                            warning_message(cformat!(
                                "Failed to delete remote branch <bold>{branch}</>: {e}"
                            ))
                        );
                    }
                }
            } else if let Some(note) = keep_note {
                eprintln!("{}", hint_message(note));
            } else if has_upstream && !merged_upstream {
                eprintln!(
                    "{}",
                    warning_message(cformat!(
                        "Kept remote branch <bold>{branch}</>: its merge hasn't reached the remote yet"
                    ))
                );
            }

            eprintln!(
                "{}",
                success_message(cformat!("Removed integrated worktree <bold>{branch}</>"))
            );
        }
    }

    // Persist fork-points for next sync
    save_fork_points(&repo, &fork_points)?;

    // Non-zero, so `wt sync && ...` stops here like it does on a conflict.
    let mut problems = Vec::new();
    if !conflicted.is_empty() {
        let mut names: Vec<&str> = conflicted.into_iter().collect();
        names.sort();
        problems.push(format!(
            "{} not rebased (conflicts, merge commits or remote changes): {}",
            if names.len() == 1 {
                "1 branch"
            } else {
                "branches"
            },
            names.join(", ")
        ));
    }
    if let Some(problem) = push_outcome.as_ref().and_then(push_problem) {
        problems.push(problem);
    }
    if !prune_skipped.is_empty() {
        problems.push(format!("not fully pruned: {}", prune_skipped.join(", ")));
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("; "));
    }

    Ok(())
}

/// Deleting a pruned branch's remote branch.
struct RemoteDelete {
    remote: String,
    remote_branch: String,
    /// The remote tip that was checked; the delete fails if it moved since.
    expected: String,
}

impl RemoteDelete {
    fn args(&self) -> Vec<String> {
        // The lease and the deleted ref name the same full ref, so a tag of
        // the same name is never what gets deleted.
        vec![
            "push".to_string(),
            format!(
                "--force-with-lease=refs/heads/{}:{}",
                self.remote_branch, self.expected
            ),
            self.remote.clone(),
            format!(":refs/heads/{}", self.remote_branch),
        ]
    }
}

/// What pruning does with an integrated branch's remote branch.
enum RemotePrune {
    Delete(RemoteDelete),
    /// Remove the worktree and local branch, leave the remote branch.
    Keep(String),
    /// Don't prune the branch at all.
    Skip(String),
    /// No remote branch to delete.
    Nothing,
}

/// How to delete an integrated branch's remote branch, if it is safe to.
///
/// Only the branch's own remote branch is deleted: its push destination,
/// under the same name, tracked by no other local branch, and fetched, so
/// its tip can be checked and pinned in the lease. Anything else (a branch
/// pushed under another name could be pushing to `release`) is kept.
///
/// The branch being merged says nothing about its remote branch: a
/// maintainer may have pushed a follow-up commit to it. Unless that commit
/// is in the target's upstream too, the branch is not pruned.
fn remote_prune(
    repo: &Repository,
    remotes: &HashMap<String, BranchRemote>,
    integrated: &IntegratedBranch,
    root: &str,
    unfetched: &HashSet<String>,
    dry_run: bool,
) -> RemotePrune {
    let branch = integrated.branch.as_str();
    let Some(dest) = remotes.get(branch).and_then(|r| r.push.as_ref()) else {
        return RemotePrune::Keep(format!(
            "Keeping {branch}'s remote branch: git has no single place it pushes {branch}, so it can't be told apart from someone else's."
        ));
    };
    let short = dest.short();
    if dest.remote_branch != branch {
        return RemotePrune::Keep(format!(
            "Keeping {short}: it isn't named {branch}, so it may not be {branch}'s own."
        ));
    }
    if let Some(other) = shared_destination(remotes, branch, root) {
        return RemotePrune::Keep(format!("Keeping {short}: {other} uses it too."));
    }
    if unfetched.contains(&dest.remote) {
        return RemotePrune::Skip(format!(
            "Not removing {branch}: fetching {} failed, so what's on {short} is unknown.",
            dest.remote
        ));
    }
    let state = match remote_state(repo, branch, &dest.tracking, &[], &[]) {
        Err(e) => {
            return RemotePrune::Skip(format!(
                "Not removing {branch}: couldn't compare it with {short}: {e}"
            ))
        }
        // No remote-tracking ref: deleted on the server (and pruned by the
        // fetch), or never fetched. Either way nothing to delete safely.
        Ok(None) => return RemotePrune::Nothing,
        Ok(Some(state)) => state,
    };
    // Same or Ahead: everything there is in the branch, which is merged
    // upstream. Anything else (even a rewrite the branch once had) must be
    // merged upstream itself before the only server copy goes.
    let contained = matches!(state.relation, Relation::Same | Relation::Ahead);
    let in_upstream = || {
        !integrated.target_upstream.is_empty()
            && content_in(repo, &state.remote_sha, &integrated.target_upstream)
    };
    if !contained && !in_upstream() {
        let in_local = content_in(
            repo,
            &state.remote_sha,
            &format!("refs/heads/{}", integrated.target),
        );
        if in_local {
            return RemotePrune::Keep(format!(
                "Keeping {short}: some of it is only in your local {}, not on the remote yet.",
                integrated.target
            ));
        }
        return RemotePrune::Skip(format!(
            "Not removing {branch}: it is merged, but {short} has commits that aren't, pushed from somewhere else. Check them, then delete it by hand."
        ));
    }
    // The merge was judged against the target's remote-tracking ref, which
    // can be stale (the server deleted or reset it, and the fetch didn't
    // prune). Before deleting the branch's only server copy, confirm the
    // server still has the target where we think it is.
    // A dry run doesn't touch the network; the real run checks.
    if !dry_run && !integrated.target_upstream.is_empty() {
        let target_remote = remotes
            .get(&integrated.target)
            .map(|r| r.upstream_remote.as_str())
            .unwrap_or_default();
        let confirmed = integrated
            .target_upstream
            .strip_prefix(&format!("refs/remotes/{target_remote}/"))
            .is_some_and(|name| {
                let local = repo
                    .run_command(&[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &integrated.target_upstream,
                    ])
                    .unwrap_or_default();
                let server = repo
                    .run_command(&[
                        "ls-remote",
                        "--heads",
                        target_remote,
                        &format!("refs/heads/{name}"),
                    ])
                    .unwrap_or_default();
                let server = server.split_whitespace().next().unwrap_or_default();
                !server.is_empty() && server == local.trim()
            });
        if !confirmed {
            return RemotePrune::Keep(format!(
                "Keeping {short}: the server's copy of {}'s upstream isn't where the last fetch left it, so the merge can't be confirmed there.",
                integrated.target
            ));
        }
    }
    RemotePrune::Delete(RemoteDelete {
        remote: dest.remote.clone(),
        remote_branch: dest.remote_branch.clone(),
        expected: state.remote_sha,
    })
}

/// Whether the server no longer has the branch a delete was for.
fn remote_branch_gone(repo: &Repository, delete: &RemoteDelete) -> bool {
    repo.run_command(&[
        "ls-remote",
        "--heads",
        &delete.remote,
        &format!("refs/heads/{}", delete.remote_branch),
    ])
    .is_ok_and(|out| out.trim().is_empty())
}

/// Another local branch that uses `branch`'s push destination, if any: one
/// pushing there too, or the root pushing or pulling from there. Then it
/// isn't `branch`'s own remote branch, and pushing (or deleting) it would
/// touch someone else's work, `main` included.
fn shared_destination(
    remotes: &HashMap<String, BranchRemote>,
    branch: &str,
    root: &str,
) -> Option<String> {
    let dest = remotes.get(branch)?.push.as_ref()?;
    // Even when local `main` tracks nothing, the server's `main` is its.
    if dest.remote_branch == root {
        return Some(root.to_string());
    }
    remotes
        .iter()
        .filter(|(other, _)| other.as_str() != branch)
        .find(|(other, r)| {
            r.push.as_ref().is_some_and(|p| p.tracking == dest.tracking)
                || (other.as_str() == root && r.upstream_ref == dest.tracking)
        })
        .map(|(other, _)| other.clone())
}

/// Whether `branch`'s remote branch has commits merged into neither
/// `target` nor its upstream: then the branch isn't done. `Err` when that
/// can't be told, which counts as not done.
fn unmerged_remote_commits(
    repo: &Repository,
    remotes: &HashMap<String, BranchRemote>,
    branch: &str,
    target: &str,
    root: &str,
    unfetched: &HashSet<String>,
) -> Result<bool, String> {
    let Some(info) = remotes.get(branch) else {
        return Ok(false);
    };
    let target_info = remotes.get(target);
    // The merge was judged partly against the target's upstream: that has
    // to be fresh, and can't be this branch itself.
    if let Some(t) = target_info {
        if unfetched.contains(&t.upstream_remote) {
            return Err(format!("fetching {} failed", t.upstream_remote));
        }
        if t.upstream_ref == format!("refs/heads/{branch}") {
            return Err(format!("{target} tracks {branch} itself"));
        }
    }
    if let Some(problem) = &info.push_problem {
        return Err(problem.clone());
    }
    let Some(dest) = info.push.as_ref() else {
        return Ok(false);
    };
    if unfetched.contains(&dest.remote) {
        return Err(format!("fetching {} failed", dest.remote));
    }
    // Not the branch's own remote branch (`main`'s, say): nothing of the
    // branch's to keep there, and prune leaves it alone.
    if shared_destination(remotes, branch, root).is_some() {
        return Ok(false);
    }
    // The target's upstream being this branch's own remote branch would
    // make the branch the proof of its own merge.
    let target_upstream = target_info.map(|r| r.upstream_ref.as_str());
    if target_upstream.is_some_and(|u| u == dest.tracking) {
        return Err(format!(
            "{target} tracks {}, its own remote branch",
            dest.short()
        ));
    }
    let state = match remote_state(repo, branch, &dest.tracking, &[], &[]) {
        Ok(Some(state)) => state,
        Ok(None) => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    if matches!(state.relation, Relation::Same | Relation::Ahead) {
        return Ok(false);
    }
    let upstream = remotes
        .get(target)
        .map(|r| r.upstream_ref.as_str())
        .unwrap_or_default();
    let merged = content_in(repo, &state.remote_sha, &format!("refs/heads/{target}"))
        || (!upstream.is_empty() && content_in(repo, &state.remote_sha, upstream));
    Ok(!merged)
}

/// The root branch's local and upstream tips. Commits there are nobody's
/// lost work, so they don't count against a remote branch.
fn root_tips(repo: &Repository, root: &str) -> Vec<String> {
    [format!("refs/heads/{root}"), format!("{root}@{{upstream}}")]
        .iter()
        .filter_map(|rev| {
            repo.run_command(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{rev}^{{commit}}"),
            ])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        })
        .collect()
}

/// Branches whose worktree has uncommitted changes to tracked files.
/// Untracked files are fine: a rebase doesn't touch them.
fn dirty_worktrees<'a>(
    repo: &Repository,
    tree: &DependencyTree,
    branches: &[&'a str],
) -> anyhow::Result<Vec<&'a str>> {
    let mut dirty = Vec::new();
    for &branch in branches {
        if let Some(node) = tree.nodes.get(branch) {
            let wt = repo.worktree_at(&node.path);
            let stdout = wt.run_command(&["status", "--porcelain", "-uno"])?;
            if !stdout.trim().is_empty() {
                dirty.push(branch);
            }
        }
    }
    Ok(dirty)
}

/// Why the push step should fail the run, if it should.
fn push_problem(outcome: &PushOutcome) -> Option<String> {
    let mut parts = Vec::new();
    if outcome.failed > 0 {
        parts.push(format!(
            "{} of {} pushes failed",
            outcome.failed, outcome.attempted
        ));
    }
    let branches = |n: usize| {
        if n == 1 {
            "1 branch".to_string()
        } else {
            format!("{n} branches")
        }
    };
    if outcome.held > 0 {
        parts.push(format!(
            "{} not pushed to keep commits on the remote",
            branches(outcome.held)
        ));
    }
    if outcome.blocked > 0 {
        parts.push(format!(
            "{} not pushed because a branch below failed to",
            branches(outcome.blocked)
        ));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Tip of every local branch.
fn branch_tips(repo: &Repository) -> HashMap<String, String> {
    repo.run_command(&[
        "for-each-ref",
        "--format=%(refname:strip=2)%00%(objectname)",
        "refs/heads",
    ])
    .unwrap_or_default()
    .lines()
    .filter_map(|line| line.split_once('\0'))
    .map(|(branch, sha)| (branch.to_string(), sha.to_string()))
    .collect()
}

/// Remotes to fetch: the ones worktree branches pull from or push to, that
/// are configured remotes (not `.` or a URL). `None` to fetch git's default.
///
/// A bare `git fetch` only fetches the current branch's remote. In a fork
/// that is often `upstream` (where `main` comes from), while the stack
/// branches live on `origin`, so a maintainer's push there would go unseen.
fn fetch_remotes(repo: &Repository) -> Option<Vec<String>> {
    let configured = repo.run_command(&["remote"]).unwrap_or_default();
    let configured: HashSet<&str> = configured.lines().map(str::trim).collect();
    let in_worktrees: Vec<String> = repo
        .list_worktrees()
        .map(|wts| wts.iter().filter_map(|wt| wt.branch.clone()).collect())
        .unwrap_or_default();
    let remotes: std::collections::BTreeSet<String> = branch_remotes_named(repo)
        .into_iter()
        .filter(|(branch, _, _)| in_worktrees.contains(branch))
        .flat_map(|(_, upstream, push)| [upstream, push])
        .filter(|r| configured.contains(r.as_str()))
        .collect();
    (!remotes.is_empty()).then(|| remotes.into_iter().collect())
}

/// Each local branch's upstream and push remote names (empty when none).
fn branch_remotes_named(repo: &Repository) -> Vec<(String, String, String)> {
    repo.run_command(&[
        "for-each-ref",
        "--format=%(refname:strip=2)%00%(upstream:remotename)%00%(push:remotename)",
        "refs/heads",
    ])
    .unwrap_or_default()
    .lines()
    .filter_map(|line| {
        let mut fields = line.split('\0').map(str::to_owned);
        Some((fields.next()?, fields.next()?, fields.next()?))
    })
    .collect()
}

/// The fetch commands `fetch` runs, for the dry run.
fn fetch_commands(repo: &Repository) -> Vec<String> {
    match fetch_remotes(repo) {
        Some(remotes) => remotes.iter().map(|r| format!("git fetch {r}")).collect(),
        None => vec!["git fetch".to_string()],
    }
}

/// Fetch every remote the worktree branches use, one at a time, so one
/// unreachable remote (a colleague's fork that's offline) doesn't stop the
/// rest. Only the remote the root pulls from is required: without it
/// there's nothing to sync onto.
///
/// Returns the remotes that couldn't be fetched: their remote-tracking refs
/// are stale, so the stack check holds the branches pushed there.
fn fetch(repo: &Repository, root: &str) -> anyhow::Result<HashSet<String>> {
    let mut failed = HashSet::new();
    let Some(remotes) = fetch_remotes(repo) else {
        repo.run_command(&["fetch"]).context("git fetch failed")?;
        return Ok(failed);
    };
    let root_remote = branch_remotes_named(repo)
        .into_iter()
        .find(|(branch, _, _)| branch == root)
        .map(|(_, upstream, _)| upstream)
        .filter(|r| !r.is_empty());
    for remote in &remotes {
        if let Err(e) = repo.run_command(&["fetch", remote]) {
            if root_remote.as_deref() == Some(remote.as_str()) {
                return Err(e.context(format!("git fetch {remote} failed")));
            }
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "Could not fetch <bold>{remote}</>: {e}. Branches pushed there are skipped."
                ))
            );
            failed.insert(remote.clone());
        }
    }
    Ok(failed)
}

/// Branches that have an upstream, paired with the remote to push them to.
/// Run from the default branch, "the current stack" is every stack, which is
/// a lot to do implicitly (with `-P` it also removes worktrees). Say so.
fn announce_every_stack(tree: &DependencyTree) {
    let Some(root) = tree.nodes.get(&tree.root) else {
        return;
    };
    if root.children.len() < 2 {
        return;
    }
    eprintln!(
        "{}",
        hint_message(format!(
            "On {}, so syncing all {} stacks: {}. Run from a stack's worktree to sync only that one.",
            tree.root,
            root.children.len(),
            root.children.join(", ")
        ))
    );
}

/// Files that would conflict if `branch` (from `base`) were replayed onto
/// `parent`, from `git merge-tree`, which touches no worktree. `None` when the
/// result is clean, or when the check can't run (git older than 2.40): the
/// rebase itself still stops on a real conflict.
///
/// A rebase replays commit by commit and this checks the end result, so in
/// rare cases one conflicts and the other doesn't; it is a guard, not a proof.
fn would_conflict(
    repo: &Repository,
    base: &str,
    parent: &str,
    branch: &str,
) -> Option<Vec<String>> {
    let output = std::process::Command::new("git")
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "--merge-base",
            base,
            parent,
            branch,
        ])
        .current_dir(repo.repo_path().ok()?)
        .output()
        .ok()?;
    // Exit 1 means conflicts; 0 is clean; anything else is an error.
    if output.status.code() != Some(1) {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files: Vec<String> = stdout
        .lines()
        .skip(1) // the tree OID
        .take_while(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    files.dedup();
    Some(files)
}

/// Merge commits a rebase of `branch` from `base` onto `onto` would flatten.
/// A plain rebase drops merges and replays the merged commits one by one, so
/// an integration branch built from hand-resolved merges loses its
/// resolutions and conflicts again; such a branch is skipped instead.
///
/// A merge whose merged-in side is already in `onto` (catching up by merging
/// `main` into a feature branch) doesn't count: the rebase drops those
/// commits as already upstream and loses nothing.
fn merge_commits(repo: &Repository, base: &str, onto: &str, branch: &str) -> usize {
    let range = format!("{base}..{branch}");
    let Ok(out) = repo.run_command(&["rev-list", "--merges", "--parents", &range]) else {
        return 0;
    };
    out.lines()
        .filter(|line| {
            line.split_whitespace().skip(2).any(|merged| {
                !repo
                    .run_command_check(&["merge-base", "--is-ancestor", merged, onto])
                    .unwrap_or(false)
            })
        })
        .count()
}

fn merge_skip_reason(branch: &str, parent: &str, merges: usize) -> String {
    let commits = if merges == 1 {
        "a merge commit".to_string()
    } else {
        format!("{merges} merge commits")
    };
    format!(
        "Skipping {branch}: it has {commits}, which a rebase would flatten. Rebase it by hand (`git rebase --rebase-merges {parent}` in its worktree), then run wt sync."
    )
}

/// Why a branch is left out of this run's rebases.
fn conflict_skip_reason(branch: &str, parent: &str, files: &[String]) -> String {
    let shown: Vec<&str> = files.iter().take(3).map(String::as_str).collect();
    let more = files.len().saturating_sub(shown.len());
    let list = if more > 0 {
        format!("{} and {more} more", shown.join(", "))
    } else {
        shown.join(", ")
    };
    format!(
        "Skipping {branch}: rebasing it onto {parent} would conflict in {list}. Rebase it by hand (`git rebase {parent}` in its worktree), then run wt sync."
    )
}

/// Where one branch is pushed, and how.
struct PushTarget {
    branch: String,
    remote: String,
    /// Branch name on the remote (differs only with `push.default=upstream`).
    remote_branch: String,
    mode: PushMode,
}

enum PushMode {
    /// No upstream yet (`--publish`): `git push -u`, leased on the remote
    /// branch being absent, or (pushed before without `-u`) on the tip it
    /// was checked at.
    Publish { expected: Option<String> },
    /// The remote tip is an ancestor: a plain push, which git refuses if the
    /// remote moved meanwhile.
    FastForward,
    /// A rewrite of commits the branch had: force, but only over the exact
    /// remote tip that was checked.
    Replace { expected: String },
    /// No remote-tracking ref (the remote branch was deleted): force, but
    /// only if the remote branch still doesn't exist.
    Create,
}

impl PushTarget {
    /// Fully qualified on both sides: a bare `pr` would let a configured
    /// `remote.<name>.push` refspec pick the destination, and that one can
    /// carry its own `+` that ignores the lease.
    fn refspec(&self) -> String {
        format!(
            "refs/heads/{}:refs/heads/{}",
            self.branch, self.remote_branch
        )
    }

    fn args(&self) -> Vec<String> {
        let lease = |expected: &str| {
            format!(
                "--force-with-lease=refs/heads/{}:{expected}",
                self.remote_branch
            )
        };
        let mut args = vec!["push".to_string()];
        match &self.mode {
            // `-u` alone would fast-forward a remote branch that already
            // exists under that name; the lease insists it doesn't.
            // Checked to be ours: push and set upstream in one go.
            PushMode::Publish {
                expected: Some(expected),
            } => {
                args.push("-u".to_string());
                args.push(lease(expected));
            }
            // Not fetched: the lease insists it's absent, but a branch
            // already at this very commit counts as "up to date" and `-u`
            // would adopt it. So no `-u`; the upstream is set only when the
            // porcelain output says the branch was created.
            PushMode::Publish { expected: None } => {
                args.push("--porcelain".to_string());
                args.push(lease(""));
            }
            PushMode::FastForward => {}
            PushMode::Replace { expected } => args.push(lease(expected)),
            PushMode::Create => args.push(lease("")),
        }
        args.push(self.remote.clone());
        args.push(self.refspec());
        args
    }
}

/// What the push step would do, and what it holds back.
#[derive(Default)]
struct PushPlan {
    targets: Vec<PushTarget>,
    /// One line per branch left alone, for the output.
    notes: Vec<String>,
    /// Branches not pushed because their remote branch has commits they
    /// never had, or couldn't be checked. Makes the run exit non-zero.
    held: usize,
}

/// Facts about the run that change what a push will find.
#[derive(Default)]
struct PushContext {
    /// Branch tips from before this run rebased them: proof the branch had
    /// its old remote tip, even with reflogs off.
    tips_before: HashMap<String, String>,
    /// Dry run: branches `--pull` would fast-forward to their remote branch.
    pulled: HashSet<String>,
    /// Dry run: branches the run would rebase, so their tip will differ
    /// from the remote's even if it matches now.
    rewritten: HashSet<String>,
}

/// The nearest branch below `branch` in the stack that is in `set`, if any.
/// Walks all the way down: a branch in between that needs no push doesn't
/// make one built on a held branch safe to publish.
fn held_below<'t>(tree: &'t DependencyTree, branch: &str, set: &HashSet<&str>) -> Option<&'t str> {
    let mut parent = tree.nodes.get(branch).and_then(|n| n.parent.as_deref());
    while let Some(p) = parent.filter(|p| *p != tree.root) {
        if set.contains(p) {
            return Some(p);
        }
        parent = tree.nodes.get(p).and_then(|n| n.parent.as_deref());
    }
    None
}

/// Branches to push, how, and a note for each branch that is left alone.
///
/// The destination is git's own `@{push}`, so `wt sync -p` pushes where
/// `git push` would, and refuses where it would. A branch tracking another
/// branch (say `upstream/main`) has no push destination under
/// `push.default=simple` and is skipped, not force-pushed to its upstream's
/// remote.
///
/// A branch is never force-pushed over commits it never had (see
/// [`remote_state`]): someone else pushed those, typically a maintainer
/// editing a PR. A branch that already matches its remote branch is skipped.
///
/// A branch without an upstream is published only with `--publish`, to
/// [`publish_remote`]; otherwise the note lists it so it isn't mistaken for
/// pushed.
fn push_targets(
    repo: &Repository,
    tree: &DependencyTree,
    branches: &[&str],
    publish: bool,
    ctx: &PushContext,
) -> PushPlan {
    // Every local branch, not only `branches`: a new branch's remote comes
    // from its parent, which may not be pushed in this run.
    let remotes = branch_remotes(repo);
    let root = root_tips(repo, &tree.root);
    let mut plan = PushPlan::default();
    let mut unpublished = Vec::new();
    // Held back here, so the branches on them are too: pushing a child built
    // on a parent the remote doesn't have would publish a stale stack.
    let mut held: HashSet<&str> = HashSet::new();
    for &branch in branches {
        let Some(info) = remotes.get(branch) else {
            continue;
        };
        if let Some(below) = held_below(tree, branch, &held) {
            held.insert(branch);
            plan.held += 1;
            plan.notes.push(format!(
                "Not pushing {branch}: {below}, below it in the stack, isn't pushed."
            ));
            continue;
        }
        if info.upstream.is_empty() {
            if !publish {
                unpublished.push(branch);
                continue;
            }
            match publish_remote(repo, tree, branch, &remotes) {
                Some(remote) => {
                    // The new remote branch must not be one already in use,
                    // `main` or another branch's: `push -u` would advance it.
                    let taken = branch == tree.root
                        || remotes.values().any(|r| {
                            r.push
                                .as_ref()
                                .is_some_and(|d| d.remote == remote && d.remote_branch == branch)
                        });
                    // Pushed before without `-u`, the remote branch exists:
                    // check it like any other push before setting upstream.
                    let tracking = format!("refs/remotes/{remote}/{branch}");
                    let state = if taken {
                        None
                    } else {
                        Some(remote_state(repo, branch, &tracking, &[], &[]))
                    };
                    let expected = match state {
                        None => {
                            held.insert(branch);
                            plan.held += 1;
                            plan.notes.push(format!(
                                "Not publishing {branch}: {remote}/{branch} is already another branch's. Publish it under another name with `git push -u {remote} {branch}:<name>`."
                            ));
                            continue;
                        }
                        Some(Err(e)) => {
                            held.insert(branch);
                            plan.held += 1;
                            plan.notes.push(format!(
                                "Not publishing {branch}: couldn't compare it with {remote}/{branch}: {e}"
                            ));
                            continue;
                        }
                        Some(Ok(None)) => None,
                        Some(Ok(Some(state))) => match state.relation {
                            Relation::Behind(n) | Relation::Diverged(n) => {
                                held.insert(branch);
                                plan.held += 1;
                                plan.notes.push(behind_note(
                                    branch,
                                    &format!("{remote}/{branch}"),
                                    &state.relation,
                                    n,
                                ));
                                continue;
                            }
                            // Only proof the remote branch is this one's: it
                            // holds an older commit of the branch's own. One at
                            // the very same commit, or sitting on `main`'s
                            // commits, could be anyone's.
                            Relation::Same => {
                                held.insert(branch);
                                plan.held += 1;
                                plan.notes.push(format!(
                                    "Not publishing {branch}: {remote}/{branch} already exists at the same commit, so it may be someone else's. If it's yours, run `git branch -u {remote}/{branch} {branch}`."
                                ));
                                continue;
                            }
                            _ if root.iter().any(|tip| {
                                repo.is_ancestor_by_sha(&state.remote_sha, tip)
                                    .unwrap_or(true)
                            }) =>
                            {
                                held.insert(branch);
                                plan.held += 1;
                                plan.notes.push(format!(
                                    "Not publishing {branch}: {remote}/{branch} already exists with none of {branch}'s commits, so it may be someone else's. Publish under another name with `git push -u {remote} {branch}:<name>`."
                                ));
                                continue;
                            }
                            Relation::Ahead => Some(state.remote_sha),
                            // A rewrite of it (even by this run's rebase) is
                            // no proof it was ours: never force on publish.
                            _ => {
                                held.insert(branch);
                                plan.held += 1;
                                plan.notes.push(format!(
                                    "Not publishing {branch}: {remote}/{branch} already exists and {branch} has been rewritten since, so publishing would replace it. If it's yours, push it with `git push -u --force-with-lease {remote} {branch}`."
                                ));
                                continue;
                            }
                        },
                    };
                    plan.targets.push(PushTarget {
                        branch: branch.to_string(),
                        remote,
                        remote_branch: branch.to_string(),
                        mode: PushMode::Publish { expected },
                    });
                }
                None => plan.notes.push(format!(
                    "Not publishing {branch}: no remote to publish it to. Add one with `git remote add origin <url>`."
                )),
            }
            continue;
        }
        let Some(dest) = &info.push else {
            if let Some(problem) = &info.push_problem {
                held.insert(branch);
                plan.held += 1;
                plan.notes.push(format!(
                    "Not pushing {branch}: {problem}, so it's unclear which server branch is its own."
                ));
                continue;
            }
            plan.notes.push(format!(
                "Not pushing {branch}: it tracks {}, so git has no single place to push it. Push it once with `git push -u <remote> {branch}` to choose one.",
                info.upstream
            ));
            continue;
        };
        if let Some(other) = shared_destination(&remotes, branch, &tree.root) {
            held.insert(branch);
            plan.held += 1;
            plan.notes.push(format!(
                "Not pushing {branch}: {} is used by {other} too, so it isn't {branch}'s own. Give {branch} its own with `git push -u <remote> {branch}`.",
                dest.short()
            ));
            continue;
        }
        let own: Vec<&str> = ctx
            .tips_before
            .get(branch)
            .map(String::as_str)
            .into_iter()
            .collect();
        let root: Vec<&str> = root.iter().map(String::as_str).collect();
        let mode = match remote_state(repo, branch, &dest.tracking, &own, &root) {
            Err(e) => {
                held.insert(branch);
                plan.held += 1;
                plan.notes.push(format!(
                    "Not pushing {branch}: couldn't compare it with {}: {e}",
                    dest.short()
                ));
                continue;
            }
            Ok(None) => PushMode::Create,
            Ok(Some(state)) => {
                let relation = if ctx.pulled.contains(branch) {
                    Relation::Same
                } else {
                    state.relation
                };
                let rewritten = ctx.rewritten.contains(branch);
                match relation {
                    Relation::Same if !rewritten => continue,
                    Relation::Ahead if !rewritten => PushMode::FastForward,
                    Relation::Same | Relation::Ahead | Relation::Rewritten => PushMode::Replace {
                        expected: state.remote_sha,
                    },
                    Relation::Behind(n) | Relation::Diverged(n) => {
                        held.insert(branch);
                        plan.held += 1;
                        plan.notes
                            .push(behind_note(branch, &dest.short(), &relation, n));
                        continue;
                    }
                }
            }
        };
        plan.targets.push(PushTarget {
            branch: branch.to_string(),
            remote: dest.remote.clone(),
            remote_branch: dest.remote_branch.clone(),
            mode,
        });
    }
    if !unpublished.is_empty() {
        let (these, them) = if unpublished.len() == 1 {
            ("it has", "it")
        } else {
            ("they have", "them")
        };
        plan.notes.push(format!(
            "Not pushing {}: {these} no upstream yet. Publish {them} with `wt sync --publish`.",
            unpublished.join(", ")
        ));
    }
    plan
}

/// Why a branch whose remote branch has commits it never had is left alone.
fn behind_note(branch: &str, tracking: &str, relation: &Relation, n: usize) -> String {
    match relation {
        Relation::Behind(_) => format!(
            "Not pushing {branch}: {tracking} has {} it never had, pushed from somewhere else. Run `wt sync --pull` to fast-forward {branch} to it.",
            commits(n)
        ),
        _ => format!(
            "Not pushing {branch}: it has diverged from {tracking}, which has {} {branch} never had (pushed from somewhere else, or your reflog no longer remembers them). Combine them with {branch} by hand, then run wt sync.",
            commits(n)
        ),
    }
}

/// The remote a branch without an upstream is published to.
///
/// The nearest ancestor in the stack that is pushed somewhere decides, so a
/// new branch follows the stack it sits on. The root doesn't count: in a fork
/// it usually tracks the original repo, which is not where your branches go.
/// Failing that: `remote.pushDefault`, then `origin`, then the only remote.
fn publish_remote(
    repo: &Repository,
    tree: &DependencyTree,
    branch: &str,
    remotes: &HashMap<String, BranchRemote>,
) -> Option<String> {
    let configured = repo.run_command(&["remote"]).unwrap_or_default();
    let configured: Vec<&str> = configured.lines().map(str::trim).collect();
    let mut parent = tree.nodes.get(branch).and_then(|n| n.parent.as_deref());
    while let Some(p) = parent.filter(|p| *p != tree.root) {
        // A parent git pushes to a real remote. One with no push
        // destination at all (tracking `upstream/main` under `simple`) says
        // nothing about where its children go.
        // An explicit pushRemote (differing from where it pulls) counts too.
        if let Some(r) = remotes.get(p).filter(|r| {
            (r.push.is_some() || r.push_problem.is_some() || r.push_remote != r.upstream_remote)
                // A configured remote, not `.` or a URL (`gh pr checkout`
                // sets a fork's URL as pushRemote).
                && configured.contains(&r.push_remote.as_str())
        }) {
            return Some(r.push_remote.clone());
        }
        parent = tree.nodes.get(p).and_then(|n| n.parent.as_deref());
    }
    if let Ok(remote) = repo.run_command(&["config", "remote.pushDefault"]) {
        let remote = remote.trim();
        if !remote.is_empty() {
            return Some(remote.to_string());
        }
    }
    let remotes = repo.run_command(&["remote"]).unwrap_or_default();
    let remotes: Vec<&str> = remotes.lines().map(str::trim).collect();
    if remotes.contains(&"origin") {
        return Some("origin".to_string());
    }
    match remotes[..] {
        [only] => Some(only.to_string()),
        _ => None,
    }
}

/// Outcome of the push step.
struct PushOutcome {
    attempted: usize,
    failed: usize,
    /// Not pushed so commits on the remote aren't lost (see [`push_targets`]).
    held: usize,
    /// Not pushed because a branch below them failed to push.
    blocked: usize,
}

fn push_branches(
    repo: &Repository,
    tree: &DependencyTree,
    branches: &[&str],
    publish: bool,
    ctx: &PushContext,
) -> PushOutcome {
    let plan = push_targets(repo, tree, branches, publish, ctx);
    let mut failed = 0;
    if !plan.targets.is_empty() || !plan.notes.is_empty() {
        eprintln!();
    }
    for why in &plan.notes {
        eprintln!("{}", warning_message(why));
    }
    let mut attempted = 0;
    let mut blocked = 0;
    let mut held = plan.held;
    let mut not_pushed: HashSet<&str> = HashSet::new();
    for target in &plan.targets {
        let PushTarget { branch, remote, .. } = target;
        if let Some(below) = held_below(tree, branch, &not_pushed) {
            not_pushed.insert(branch);
            blocked += 1;
            eprintln!(
                "{}",
                warning_message(cformat!(
                    "Not pushing <bold>{branch}</>: <bold>{below}</>, below it in the stack, failed to push"
                ))
            );
            continue;
        }
        attempted += 1;
        let publishing = matches!(target.mode, PushMode::Publish { .. });
        let verb = if publishing { "Publishing" } else { "Pushing" };
        eprintln!(
            "{}",
            progress_message(cformat!("{verb} <bold>{branch}</> to {remote}..."))
        );
        let args = target.args();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match repo.run_command(&args) {
            Ok(out) => {
                if let PushMode::Publish { expected: None } = target.mode {
                    let created = out.lines().any(|line| line.starts_with('*'));
                    if !created {
                        held += 1;
                        not_pushed.insert(branch);
                        eprintln!(
                            "{}",
                            warning_message(cformat!(
                                "Not publishing <bold>{branch}</>: {remote}/{branch} already exists at the same commit, so it may be someone else's. If it's yours, run `git branch -u {remote}/{branch} {branch}`."
                            ))
                        );
                        continue;
                    }
                    let upstream = format!("{remote}/{}", target.remote_branch);
                    let _ = repo.run_command(&["branch", "--set-upstream-to", &upstream, branch]);
                }
                let done = if publishing { "Published" } else { "Pushed" };
                eprintln!("{}", success_message(cformat!("{done} <bold>{branch}</>")));
            }
            Err(e) => {
                failed += 1;
                not_pushed.insert(branch);
                eprintln!(
                    "{}",
                    error_message(cformat!("Failed to push <bold>{branch}</>: {e}"))
                );
            }
        }
    }
    PushOutcome {
        attempted,
        failed,
        held,
        blocked,
    }
}

/// Print the sync plan (dry-run mode).
fn print_sync_plan(
    repo: &Repository,
    tree: &DependencyTree,
    branches: &[&str],
    integrated: &[IntegratedBranch],
    pending_ff: Option<&PendingFastForward>,
    stack: &StackPulls,
    opts: &SyncOptions,
) {
    let StackPulls { to_pull, held } = stack;
    if opts.verbose && (opts.fetch || !to_pull.is_empty()) {
        eprintln!("Fetch:");
        if opts.fetch {
            for command in fetch_commands(repo) {
                eprintln!("    $ {command}");
            }
        }
        if let Some(PendingFastForward { upstream, worktree }) = pending_ff {
            eprintln!(
                "    $ git -C {} merge --ff-only --no-overwrite-ignore {upstream}",
                worktree.to_string_lossy()
            );
        }
        for change in to_pull {
            eprintln!(
                "    $ git -C {} merge --ff-only --no-overwrite-ignore {}",
                change.worktree.to_string_lossy(),
                change.dest.tracking
            );
        }
        eprintln!();
    }
    // Where the real run's --pull leaves each stack branch it fast-forwards.
    let pulled: HashMap<&str, &str> = to_pull
        .iter()
        .map(|c| (c.branch, c.dest.tracking.as_str()))
        .collect();

    eprintln!("Dependency tree:");
    print_tree_node(tree, &tree.root, "", true, true);

    eprintln!();
    eprintln!("Planned operations:");

    if opts.push_only {
        let plan = push_targets(repo, tree, branches, opts.publish, &PushContext::default());
        if plan.targets.is_empty() && plan.notes.is_empty() {
            eprintln!("  (none)");
        }
        print_push_plan(&plan, opts.verbose);
        return;
    }

    let fork_points = load_fork_points(repo);
    let mut printed = false;
    let mut has_rebases = false;
    let mut conflicted: HashSet<&str> = held.clone();
    // Branches the real run moves: rebased ones and everything above them.
    let mut moving: HashSet<&str> = HashSet::new();
    for &branch in branches {
        let Some(node) = tree.nodes.get(branch) else {
            continue;
        };
        let Some(ref parent) = node.parent else {
            continue;
        };
        if conflicted.contains(branch) {
            continue; // held back, with a warning above
        }
        if conflicted.contains(parent.as_str()) {
            conflicted.insert(branch);
            eprintln!("  Skipping {branch}: its parent {parent} would be skipped");
            printed = true;
            continue;
        }
        let parent_moves = moving.contains(parent.as_str());

        // Same up-to-date check as the real run, against the parent's current
        // tip. With a pending `--pull` fast-forward the real run moves the root
        // first, so plan the root's children against the upstream tip it would
        // move to rather than the stale local ref.
        // Same for stack branches --pull fast-forwards: plan from the remote
        // tip they move to.
        let parent_rev: &str = match pending_ff {
            Some(ff) if parent == &tree.root => ff.upstream.as_str(),
            _ => pulled.get(parent.as_str()).copied().unwrap_or(parent),
        };
        let branch_rev: &str = pulled.get(branch).copied().unwrap_or(branch);
        let Ok(Some(mb)) = repo.merge_base(parent_rev, branch_rev) else {
            continue;
        };
        let parent_sha = repo
            .run_command(&["rev-parse", parent_rev])
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        // Shown as up to date against the parent's current tip, but the real
        // run rebases it once the parent has moved, so merges count here too.
        if parent_moves {
            moving.insert(branch);
            let merges = merge_commits(repo, &mb, parent_rev, branch_rev);
            if merges > 0 {
                conflicted.insert(branch);
                eprintln!("  {}", merge_skip_reason(branch, parent, merges));
                printed = true;
                continue;
            }
        }
        if mb == parent_sha {
            eprintln!("  {branch} is up to date with {parent}");
            printed = true;
            continue;
        }
        moving.insert(branch);

        let (base, reason) = choose_rebase_base(
            repo,
            branch,
            parent,
            node.original_parent.as_deref(),
            fork_points.get(branch).map(String::as_str),
            &mb,
        );
        let merges = merge_commits(repo, &base, parent_rev, branch_rev);
        if merges > 0 {
            conflicted.insert(branch);
            eprintln!("  {}", merge_skip_reason(branch, parent, merges));
            printed = true;
            continue;
        }
        if let Some(files) = would_conflict(repo, &base, parent_rev, branch_rev) {
            conflicted.insert(branch);
            eprintln!("  {}", conflict_skip_reason(branch, parent, &files));
            printed = true;
            continue;
        }
        if let Some(ref orig_parent) = node.original_parent {
            eprintln!(
                "  rebase {branch} onto {parent}  (reparented from integrated {orig_parent})"
            );
        } else {
            eprintln!("  rebase {branch} onto {parent}");
        }
        if opts.verbose {
            eprintln!("    $ git rebase --onto {parent} {base} {branch}");
            eprintln!("    # {reason}");
        }
        printed = true;
        has_rebases = true;
    }
    if !printed {
        eprintln!("  (none)");
    } else if has_rebases {
        eprintln!();
        eprintln!(
            "Note: branches whose parent is rebased earlier in the same run are shown against the parent's current tip; the real run recomputes them after the parent moves."
        );
    }

    // Pushes and removals are listed even without --verbose: a preview that
    // leaves out what gets deleted is not a preview. --verbose adds commands.
    if opts.push {
        let to_push: Vec<&str> = branches
            .iter()
            .copied()
            .filter(|b| !conflicted.contains(b))
            .collect();
        // Plan against the tips the real run will push: fast-forwarded
        // branches match their remote, rebased ones don't.
        let ctx = PushContext {
            pulled: pulled.keys().map(|b| b.to_string()).collect(),
            rewritten: moving.iter().map(|b| b.to_string()).collect(),
            ..PushContext::default()
        };
        let plan = push_targets(repo, tree, &to_push, opts.publish, &ctx);
        if !plan.targets.is_empty() || !plan.notes.is_empty() {
            eprintln!();
            eprintln!("Push:");
            print_push_plan(&plan, opts.verbose);
        }
    }
    if opts.prune && !integrated.is_empty() {
        eprintln!();
        eprintln!("Prune (integrated branches):");
        let remotes = branch_remotes(repo);
        for integrated_branch in integrated {
            let IntegratedBranch {
                branch,
                path,
                merged_upstream,
                ..
            } = integrated_branch;
            let has_upstream = repo.branch(branch).upstream().ok().flatten().is_some();
            let mut keep_note = None;
            let delete = if has_upstream && *merged_upstream {
                match remote_prune(
                    repo,
                    &remotes,
                    integrated_branch,
                    &tree.root,
                    &HashSet::new(),
                    true,
                ) {
                    RemotePrune::Delete(delete) => Some(delete),
                    RemotePrune::Keep(note) => {
                        keep_note = Some(note);
                        None
                    }
                    RemotePrune::Nothing => None,
                    RemotePrune::Skip(why) => {
                        eprintln!("  {why}");
                        continue;
                    }
                }
            } else {
                None
            };
            let prune_remote = repo
                .branch(branch)
                .push_remote()
                .unwrap_or_else(|| "origin".to_string());
            let remote_note = match &delete {
                Some(delete) => format!(", and {}/{}", delete.remote, delete.remote_branch),
                None => String::new(),
            };
            eprintln!(
                "  remove {branch}: worktree {}{remote_note}",
                path.to_string_lossy()
            );
            if opts.verbose {
                let force_flag = if opts.force { " --force" } else { "" };
                eprintln!(
                    "    $ git worktree remove{force_flag} {}",
                    path.to_string_lossy()
                );
                eprintln!("    $ git branch -D {branch}");
                if let Some(delete) = &delete {
                    eprintln!("    $ git {}", delete.args().join(" "));
                } else if has_upstream && !*merged_upstream && keep_note.is_none() {
                    eprintln!("    # keep {prune_remote}/{branch}: merge not on the remote yet");
                }
            }
            if let Some(note) = keep_note {
                eprintln!("    {note}");
            }
        }
    }
    if opts.fetch {
        eprintln!();
        eprintln!(
            "{}",
            hint_message(
                "Dry run: nothing was fetched, so branches merged on the remote since your last fetch are not shown. The real run fetches first and may prune more."
            )
        );
    }
}

fn print_push_plan(plan: &PushPlan, verbose: bool) {
    for target in &plan.targets {
        let verb = if matches!(target.mode, PushMode::Publish { .. }) {
            "publish"
        } else {
            "push"
        };
        eprintln!("  {verb} {} to {}", target.branch, target.remote);
        if verbose {
            eprintln!("    $ git {}", target.args().join(" "));
        }
    }
    for why in &plan.notes {
        eprintln!("  {why}");
    }
}

/// Print a tree node with indentation.
fn print_tree_node(
    tree: &DependencyTree,
    branch: &str,
    prefix: &str,
    is_last: bool,
    is_root: bool,
) {
    let source = if tree.gh_stack.contains(branch) {
        " (gh-stack)"
    } else {
        ""
    };
    if is_root {
        eprintln!("{branch}");
    } else if is_last {
        eprintln!("{prefix}└── {branch}{source}");
    } else {
        eprintln!("{prefix}├── {branch}{source}");
    }

    let Some(node) = tree.nodes.get(branch) else {
        return;
    };

    let child_prefix = if is_root {
        String::new()
    } else if is_last {
        format!("{prefix}    ")
    } else {
        format!("{prefix}│   ")
    };

    for (i, child) in node.children.iter().enumerate() {
        let is_last_child = i == node.children.len() - 1;
        print_tree_node(tree, child, &child_prefix, is_last_child, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_topological_order_linear() {
        let mut nodes = HashMap::new();
        nodes.insert(
            "main".to_string(),
            TreeNode {
                branch: "main".to_string(),
                path: PathBuf::new(),
                parent: None,
                original_parent: None,
                children: vec!["pr1".to_string()],
            },
        );
        nodes.insert(
            "pr1".to_string(),
            TreeNode {
                branch: "pr1".to_string(),
                path: PathBuf::new(),
                parent: Some("main".to_string()),
                original_parent: None,
                children: vec!["pr2".to_string()],
            },
        );
        nodes.insert(
            "pr2".to_string(),
            TreeNode {
                branch: "pr2".to_string(),
                path: PathBuf::new(),
                parent: Some("pr1".to_string()),
                original_parent: None,
                children: vec!["pr3".to_string()],
            },
        );
        nodes.insert(
            "pr3".to_string(),
            TreeNode {
                branch: "pr3".to_string(),
                path: PathBuf::new(),
                parent: Some("pr2".to_string()),
                original_parent: None,
                children: vec![],
            },
        );

        let tree = DependencyTree {
            root: "main".to_string(),
            nodes,
            gh_stack: HashSet::new(),
        };

        assert_eq!(tree.topological_order(), vec!["pr1", "pr2", "pr3"]);
    }

    #[test]
    fn test_topological_order_fan_out() {
        let mut nodes = HashMap::new();
        nodes.insert(
            "main".to_string(),
            TreeNode {
                branch: "main".to_string(),
                path: PathBuf::new(),
                parent: None,
                original_parent: None,
                children: vec!["feature-a".to_string(), "feature-b".to_string()],
            },
        );
        nodes.insert(
            "feature-a".to_string(),
            TreeNode {
                branch: "feature-a".to_string(),
                path: PathBuf::new(),
                parent: Some("main".to_string()),
                original_parent: None,
                children: vec![],
            },
        );
        nodes.insert(
            "feature-b".to_string(),
            TreeNode {
                branch: "feature-b".to_string(),
                path: PathBuf::new(),
                parent: Some("main".to_string()),
                original_parent: None,
                children: vec![],
            },
        );

        let tree = DependencyTree {
            root: "main".to_string(),
            nodes,
            gh_stack: HashSet::new(),
        };

        let order = tree.topological_order();
        assert_eq!(order.len(), 2);
        // Both should appear, order is children sorted alphabetically
        assert!(order.contains(&"feature-a"));
        assert!(order.contains(&"feature-b"));
    }

    #[test]
    fn test_stack_containing_middle_branch() {
        let mut nodes = HashMap::new();
        nodes.insert(
            "main".to_string(),
            TreeNode {
                branch: "main".to_string(),
                path: PathBuf::new(),
                parent: None,
                original_parent: None,
                children: vec!["pr1".to_string(), "feature-x".to_string()],
            },
        );
        nodes.insert(
            "pr1".to_string(),
            TreeNode {
                branch: "pr1".to_string(),
                path: PathBuf::new(),
                parent: Some("main".to_string()),
                original_parent: None,
                children: vec!["pr2".to_string()],
            },
        );
        nodes.insert(
            "pr2".to_string(),
            TreeNode {
                branch: "pr2".to_string(),
                path: PathBuf::new(),
                parent: Some("pr1".to_string()),
                original_parent: None,
                children: vec!["pr3".to_string()],
            },
        );
        nodes.insert(
            "pr3".to_string(),
            TreeNode {
                branch: "pr3".to_string(),
                path: PathBuf::new(),
                parent: Some("pr2".to_string()),
                original_parent: None,
                children: vec![],
            },
        );
        nodes.insert(
            "feature-x".to_string(),
            TreeNode {
                branch: "feature-x".to_string(),
                path: PathBuf::new(),
                parent: Some("main".to_string()),
                original_parent: None,
                children: vec![],
            },
        );

        let tree = DependencyTree {
            root: "main".to_string(),
            nodes,
            gh_stack: HashSet::new(),
        };

        // When on pr2, should get pr1, pr2, pr3 (the pr1 stack) but not feature-x
        let stack = tree.stack_containing("pr2");
        assert!(stack.contains(&"pr1"));
        assert!(stack.contains(&"pr2"));
        assert!(stack.contains(&"pr3"));
        assert!(!stack.contains(&"feature-x"));
        assert!(!stack.contains(&"main"));
    }

    // =========================================================================
    // Stack file parser tests
    // =========================================================================

    #[test]
    fn test_parse_stack_file_with_root() {
        let content = "main\n\tpr1\n\t\tpr2\n\tother\n";
        let map = parse_stack_file(content, "main").unwrap();
        assert_eq!(map.get("pr1").unwrap(), "main");
        assert_eq!(map.get("pr2").unwrap(), "pr1");
        assert_eq!(map.get("other").unwrap(), "main");
        assert!(!map.contains_key("main"));
    }

    #[test]
    fn test_parse_stack_file_without_root() {
        // Format produced by worktrunk's format_stack_file (omits root)
        let content = "pr1\n\tpr2\n\t\tpr3\n";
        let map = parse_stack_file(content, "main").unwrap();
        assert_eq!(map.get("pr1").unwrap(), "main");
        assert_eq!(map.get("pr2").unwrap(), "pr1");
        assert_eq!(map.get("pr3").unwrap(), "pr2");
    }

    #[test]
    fn test_parse_stack_file_space_indentation() {
        let content = "main\n    pr1\n        pr2\n";
        let map = parse_stack_file(content, "main").unwrap();
        assert_eq!(map.get("pr1").unwrap(), "main");
        assert_eq!(map.get("pr2").unwrap(), "pr1");
    }

    #[test]
    fn test_parse_stack_file_comments_and_blank_lines() {
        let content = "# This is a comment\nmain\n\n\tpr1\n# Another comment\n\t\tpr2\n\n";
        let map = parse_stack_file(content, "main").unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("pr1").unwrap(), "main");
        assert_eq!(map.get("pr2").unwrap(), "pr1");
    }

    #[test]
    fn test_parse_stack_file_annotations_stripped() {
        // git-machete supports "branch  annotation text" after the branch name
        let content = "main\n\tpr1  PR #1 - some feature\n\t\tpr2  PR #2\n";
        let map = parse_stack_file(content, "main").unwrap();
        assert_eq!(map.get("pr1").unwrap(), "main");
        assert_eq!(map.get("pr2").unwrap(), "pr1");
        assert!(!map.contains_key("pr1  PR #1 - some feature"));
    }

    #[test]
    fn test_parse_stack_file_siblings() {
        let content = "main\n\tpr1\n\tpr2\n\tpr3\n";
        let map = parse_stack_file(content, "main").unwrap();
        assert_eq!(map.get("pr1").unwrap(), "main");
        assert_eq!(map.get("pr2").unwrap(), "main");
        assert_eq!(map.get("pr3").unwrap(), "main");
    }

    #[test]
    fn test_parse_stack_file_empty() {
        let map = parse_stack_file("", "main").unwrap();
        assert!(map.is_empty());
    }

    // =========================================================================
    // Stack file round-trip tests
    // =========================================================================

    fn make_tree(branches: &[(&str, Option<&str>, &[&str])]) -> DependencyTree {
        let mut nodes = HashMap::new();
        for &(name, parent, children) in branches {
            nodes.insert(
                name.to_string(),
                TreeNode {
                    branch: name.to_string(),
                    path: PathBuf::new(),
                    parent: parent.map(|p| p.to_string()),
                    original_parent: None,
                    children: children.iter().map(|c| c.to_string()).collect(),
                },
            );
        }
        DependencyTree {
            root: branches[0].0.to_string(),
            nodes,
            gh_stack: HashSet::new(),
        }
    }

    #[test]
    fn test_format_stack_file_omits_root() {
        let tree = make_tree(&[("main", None, &["pr1"]), ("pr1", Some("main"), &[])]);
        let output = format_stack_file(&tree);
        assert!(!output.contains("main"));
        assert!(output.contains("pr1"));
    }

    #[test]
    fn test_round_trip_linear_stack() {
        let tree = make_tree(&[
            ("main", None, &["pr1"]),
            ("pr1", Some("main"), &["pr2"]),
            ("pr2", Some("pr1"), &["pr3"]),
            ("pr3", Some("pr2"), &[]),
        ]);
        let output = format_stack_file(&tree);
        let map = parse_stack_file(&output, "main").unwrap();
        assert_eq!(map.get("pr1").unwrap(), "main");
        assert_eq!(map.get("pr2").unwrap(), "pr1");
        assert_eq!(map.get("pr3").unwrap(), "pr2");
    }

    #[test]
    fn test_round_trip_branching_stack() {
        let tree = make_tree(&[
            ("main", None, &["feature-a", "feature-b"]),
            ("feature-a", Some("main"), &["sub-a"]),
            ("sub-a", Some("feature-a"), &[]),
            ("feature-b", Some("main"), &[]),
        ]);
        let output = format_stack_file(&tree);
        let map = parse_stack_file(&output, "main").unwrap();
        assert_eq!(map.get("feature-a").unwrap(), "main");
        assert_eq!(map.get("sub-a").unwrap(), "feature-a");
        assert_eq!(map.get("feature-b").unwrap(), "main");
    }

    // =========================================================================
    // stack_containing edge cases
    // =========================================================================

    #[test]
    fn test_stack_containing_unknown_branch() {
        let tree = make_tree(&[("main", None, &["pr1"]), ("pr1", Some("main"), &[])]);
        assert!(tree.stack_containing("nonexistent").is_empty());
    }

    #[test]
    fn test_stack_containing_root_returns_all() {
        let tree = make_tree(&[
            ("main", None, &["pr1", "pr2"]),
            ("pr1", Some("main"), &[]),
            ("pr2", Some("main"), &[]),
        ]);
        let stack = tree.stack_containing("main");
        // Root returns all via topological_order
        assert!(stack.contains(&"pr1"));
        assert!(stack.contains(&"pr2"));
    }

    // =========================================================================
    // Fork-points round-trip
    // =========================================================================

    #[test]
    fn test_fork_points_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let wt_dir = dir.path().join(".git/wt");
        std::fs::create_dir_all(&wt_dir).unwrap();

        // Create a minimal repo-like structure for load/save
        let path = wt_dir.join(FORK_POINTS_FILE);

        let mut points = HashMap::new();
        points.insert("pr1".to_string(), "abc123".to_string());
        points.insert("pr2".to_string(), "def456".to_string());

        // Write directly
        let mut lines: Vec<String> = points.iter().map(|(b, s)| format!("{b}={s}")).collect();
        lines.sort();
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        // Read back
        let content = std::fs::read_to_string(&path).unwrap();
        let loaded: HashMap<String, String> = content
            .lines()
            .filter_map(|line| {
                let (branch, sha) = line.split_once('=')?;
                Some((branch.trim().to_string(), sha.trim().to_string()))
            })
            .collect();

        assert_eq!(loaded.get("pr1").unwrap(), "abc123");
        assert_eq!(loaded.get("pr2").unwrap(), "def456");
    }

    #[test]
    fn test_gh_stack_chains() {
        // main -> a -> b, main -> c -> {d, e}, main -> f
        let tree = make_tree(&[
            ("main", None, &["a", "c", "f"]),
            ("a", Some("main"), &["b"]),
            ("b", Some("a"), &[]),
            ("c", Some("main"), &["d", "e"]),
            ("d", Some("c"), &[]),
            ("e", Some("c"), &[]),
            ("f", Some("main"), &[]),
        ]);
        let all = tree.topological_order();

        let (chains, skipped) = gh_stack_chains(&tree, &all, &HashSet::new());
        assert_eq!(chains, vec![vec!["a", "b"], vec!["f"]]);
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("starting at c: c has 2 branches"));

        let registered = HashSet::from(["b".to_string()]);
        let (chains, skipped) = gh_stack_chains(&tree, &all, &registered);
        assert_eq!(chains, vec![vec!["f"]]);
        assert!(skipped[0].contains("b is already in a gh-stack stack"));

        // Only the selected stack is considered.
        let (chains, skipped) =
            gh_stack_chains(&tree, &tree.stack_containing("b"), &HashSet::new());
        assert_eq!(chains, vec![vec!["a", "b"]]);
        assert!(skipped.is_empty());
    }

    #[test]
    fn test_attach_unreachable_breaks_loops_and_orphans() {
        // x <-> y loop, z on y, orphan o whose parent is gone.
        let mut tree = make_tree(&[
            ("main", None, &[]),
            ("a", Some("main"), &[]),
            ("x", Some("y"), &[]),
            ("y", Some("x"), &[]),
            ("z", Some("y"), &[]),
            ("o", Some("gone"), &[]),
        ]);
        let warnings = attach_unreachable(&mut tree.nodes, "main");
        let parent = |b: &str| tree.nodes[b].parent.clone().unwrap();
        assert_eq!(parent("x"), "main");
        assert_eq!(parent("y"), "main");
        assert_eq!(parent("z"), "y");
        assert_eq!(parent("o"), "main");
        assert_eq!(parent("a"), "main");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.starts_with("x and y each look")));
        assert!(warnings.iter().any(|w| w.contains("o's parent gone")));
    }
}
