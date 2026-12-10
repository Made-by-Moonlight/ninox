//! The landing controller's mechanics: which queued task lands next, and
//! merging a task branch into the local integration branch. Local-only by
//! construction: nothing in this module talks to a remote.

use super::task::{Task, TaskState};
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Branches that may never be a pool integration branch.
const PROTECTED: &[&str] = &["main", "master", "v1"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandOutcome {
    Merged { sha: String },
    Conflict { files: Vec<String> },
}

/// Oldest `in_merge_queue` task whose deps have all landed. A glue task
/// depends on its children, so it always lands after them.
pub fn next_to_land(queue: &[Task], landed: &HashSet<String>) -> Option<String> {
    queue
        .iter()
        .filter(|t| t.state == TaskState::InMergeQueue && t.deps.iter().all(|d| landed.contains(d)))
        .min_by(|a, b| (a.updated_at, &a.id).cmp(&(b.updated_at, &b.id)))
        .map(|t| t.id.clone())
}

fn git_in(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=ninox-pool", "-c", "user.email=ninox-pool@localhost"])
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))
}

fn git_ok(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git_in(dir, args)?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    git_in(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok_and(|o| o.status.success())
}

/// Creates `branch` from `base` (or the repo's current HEAD when `base` is
/// missing) if absent. Refuses protected names and any branch that has an
/// upstream, since pool landing must stay local.
pub fn ensure_integration_branch(repo: &Path, branch: &str, base: &str) -> Result<()> {
    if PROTECTED.contains(&branch) {
        bail!("'{branch}' cannot be a pool integration branch: landing never touches main/master/v1");
    }
    if branch_exists(repo, branch) {
        let upstream = git_in(repo, &["config", "--get", &format!("branch.{branch}.remote")])?;
        if upstream.status.success() && !upstream.stdout.is_empty() {
            bail!("'{branch}' has an upstream configured; pool landing is local-only, pick a branch with no upstream");
        }
        return Ok(());
    }
    let start = if !base.is_empty() && branch_exists(repo, base) { base.to_string() } else { "HEAD".to_string() };
    git_ok(repo, &["branch", branch, &start])?;
    Ok(())
}

/// Number of commits on `branch` that `integration` does not have.
pub fn commits_ahead(repo: &Path, integration: &str, branch: &str) -> Result<u32> {
    Ok(git_ok(repo, &["rev-list", "--count", &format!("{integration}..{branch}")])?.parse().unwrap_or(0))
}

/// Removes any worktree that has `branch` checked out (so a fresh session
/// can check it out) and prunes dead registrations. The branch itself stays.
pub fn free_branch(repo: &Path, branch: &str) -> Result<()> {
    let _ = git_in(repo, &["worktree", "prune"]);
    let listing = git_ok(repo, &["worktree", "list", "--porcelain"])?;
    let want = format!("branch refs/heads/{branch}");
    let mut path: Option<String> = None;
    for line in listing.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p.to_string());
        } else if line == want {
            if let Some(p) = &path {
                git_ok(repo, &["worktree", "remove", "--force", p])?;
            }
        }
    }
    Ok(())
}

pub fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    free_branch(repo, branch)?;
    if branch_exists(repo, branch) {
        git_ok(repo, &["branch", "-D", branch])?;
    }
    Ok(())
}

/// Where the landing worktree for `repo` lives under `base_dir`.
pub fn landing_dir(base_dir: &Path, repo: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(repo.to_string_lossy().as_bytes());
    base_dir.join(&format!("{:x}", h)[..12])
}

/// Merges `task_branch` into `integration` with `--no-ff`, inside a private
/// worktree at `landing`. A conflict is aborted so `integration` is left
/// exactly as it was. Never pushes.
pub fn land_branch(repo: &Path, landing: &Path, integration: &str, task_branch: &str, message: &str) -> Result<LandOutcome> {
    if PROTECTED.contains(&integration) {
        bail!("refusing to land into '{integration}'");
    }
    let _ = git_in(repo, &["worktree", "prune"]);
    if !landing.join(".git").exists() {
        if let Some(parent) = landing.parent() {
            std::fs::create_dir_all(parent)?;
        }
        git_ok(repo, &["worktree", "add", "--force", &landing.to_string_lossy(), integration])
            .with_context(|| format!("creating the landing worktree for '{integration}' (is it checked out elsewhere?)"))?;
    }
    let _ = git_in(landing, &["merge", "--abort"]);
    git_ok(landing, &["reset", "--hard", "--quiet"])?;
    let head = git_ok(landing, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if head != integration {
        git_ok(landing, &["checkout", "--quiet", integration])?;
    }
    let out = git_in(landing, &["merge", "--no-ff", "-m", message, task_branch])?;
    if out.status.success() {
        return Ok(LandOutcome::Merged { sha: git_ok(landing, &["rev-parse", "HEAD"])? });
    }
    let files: Vec<String> = git_ok(landing, &["diff", "--name-only", "--diff-filter=U"])?
        .lines()
        .map(str::to_string)
        .collect();
    let _ = git_in(landing, &["merge", "--abort"]);
    git_ok(landing, &["reset", "--hard", "--quiet"])?;
    if files.is_empty() {
        bail!("merging {task_branch} into {integration} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(LandOutcome::Conflict { files })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    fn repo() -> Repo {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo");
        std::fs::create_dir_all(&path).unwrap();
        git_ok(&path, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(path.join("base.txt"), "base\n").unwrap();
        git_ok(&path, &["add", "."]).unwrap();
        git_ok(&path, &["commit", "-q", "-m", "base"]).unwrap();
        Repo { _dir: dir, path }
    }

    fn commit_on(repo: &Path, branch: &str, from: &str, file: &str, body: &str) {
        if !branch_exists(repo, branch) {
            git_ok(repo, &["branch", branch, from]).unwrap();
        }
        let wt = repo.parent().unwrap().join(format!("wt-{}", branch.replace('/', "_")));
        if !wt.exists() {
            git_ok(repo, &["worktree", "add", &wt.to_string_lossy(), branch]).unwrap();
        }
        std::fs::write(wt.join(file), body).unwrap();
        git_ok(&wt, &["add", "."]).unwrap();
        git_ok(&wt, &["commit", "-q", "-m", &format!("{branch}: {file}")]).unwrap();
    }

    fn task(id: &str, deps: &[&str], at: i64, state: TaskState) -> Task {
        Task {
            id: id.into(), ref_: None, title: id.into(), context: String::new(), acceptance: vec![], domain: None,
            needs: vec![], deps: deps.iter().map(|s| s.to_string()).collect(), parent: None, split_depth: 0,
            root: id.into(), repo: "/r".into(), state, owner: None, lease_holder: None, lease_expires_at: None,
            session_id: None, attempt: 0, note: None, stalled: false, last_activity_at: 0, created_at: 0, updated_at: at,
        }
    }

    fn files_on(repo: &Path, branch: &str) -> Vec<String> {
        git_ok(repo, &["ls-tree", "-r", "--name-only", branch]).unwrap().lines().map(str::to_string).collect()
    }

    #[test]
    fn lands_independent_branches_in_queue_order() {
        let r = repo();
        ensure_integration_branch(&r.path, "integ", "main").unwrap();
        commit_on(&r.path, "pool/a", "integ", "a.txt", "a");
        commit_on(&r.path, "pool/b", "integ", "b.txt", "b");
        let landing = r.path.parent().unwrap().join("landing");
        let first = land_branch(&r.path, &landing, "integ", "pool/a", "land a").unwrap();
        let second = land_branch(&r.path, &landing, "integ", "pool/b", "land b").unwrap();
        assert!(matches!((&first, &second), (LandOutcome::Merged { .. }, LandOutcome::Merged { .. })));
        let files = files_on(&r.path, "integ");
        assert!(files.contains(&"a.txt".to_string()) && files.contains(&"b.txt".to_string()));
        let log = git_ok(&r.path, &["log", "--format=%s", "--first-parent", "integ"]).unwrap();
        assert_eq!(log.lines().take(2).collect::<Vec<_>>(), ["land b", "land a"]);
        assert_eq!(files_on(&r.path, "main"), ["base.txt"], "main is never touched");
    }

    #[test]
    fn dependent_lands_only_after_its_dep_and_glue_after_children() {
        let landed: HashSet<String> = HashSet::new();
        // dependent queued first (older), dep queued second: the dep goes first
        let q = [task("dependent", &["dep"], 1, TaskState::InMergeQueue), task("dep", &[], 2, TaskState::InMergeQueue)];
        assert_eq!(next_to_land(&q, &landed).as_deref(), Some("dep"));
        let landed: HashSet<String> = ["dep".to_string()].into();
        assert_eq!(next_to_land(&q[..1], &landed).as_deref(), Some("dependent"));
        // glue waits for every child
        let q = [task("glue", &["c1", "c2"], 1, TaskState::InMergeQueue), task("c2", &[], 5, TaskState::InMergeQueue)];
        assert_eq!(next_to_land(&q, &["c1".to_string()].into()).as_deref(), Some("c2"));
        assert_eq!(next_to_land(&q[..1], &["c1".to_string()].into()), None);
        assert_eq!(next_to_land(&q[..1], &["c1".to_string(), "c2".to_string()].into()).as_deref(), Some("glue"));
        assert_eq!(next_to_land(&[task("x", &[], 1, TaskState::Evaluating)], &landed), None);
    }

    #[test]
    fn conflict_aborts_leaves_integration_clean_and_retry_lands_after_resolution() {
        let r = repo();
        ensure_integration_branch(&r.path, "integ", "main").unwrap();
        commit_on(&r.path, "pool/a", "integ", "shared.txt", "from a\n");
        commit_on(&r.path, "pool/b", "integ", "shared.txt", "from b\n");
        let landing = r.path.parent().unwrap().join("landing");
        assert!(matches!(land_branch(&r.path, &landing, "integ", "pool/a", "land a").unwrap(), LandOutcome::Merged { .. }));
        let before = git_ok(&r.path, &["rev-parse", "integ"]).unwrap();
        let out = land_branch(&r.path, &landing, "integ", "pool/b", "land b").unwrap();
        assert_eq!(out, LandOutcome::Conflict { files: vec!["shared.txt".into()] });
        assert_eq!(git_ok(&r.path, &["rev-parse", "integ"]).unwrap(), before, "integration untouched");
        assert_eq!(git_ok(&landing, &["status", "--porcelain"]).unwrap(), "", "no half-merge left behind");
        // a fresh worker resolves on the SAME branch by merging integration into it
        let wt = r.path.parent().unwrap().join("wt-pool_b");
        let merge = git_in(&wt, &["merge", "integ"]).unwrap();
        assert!(!merge.status.success());
        std::fs::write(wt.join("shared.txt"), "from a and b\n").unwrap();
        git_ok(&wt, &["add", "."]).unwrap();
        git_ok(&wt, &["commit", "-q", "-m", "resolve"]).unwrap();
        assert!(matches!(land_branch(&r.path, &landing, "integ", "pool/b", "land b").unwrap(), LandOutcome::Merged { .. }));
        assert_eq!(git_ok(&r.path, &["show", "integ:shared.txt"]).unwrap(), "from a and b");
    }

    #[test]
    fn refuses_protected_and_upstream_integration_branches() {
        let r = repo();
        for name in ["main", "master", "v1"] {
            assert!(ensure_integration_branch(&r.path, name, "main").is_err(), "{name}");
        }
        git_ok(&r.path, &["branch", "tracked"]).unwrap();
        git_ok(&r.path, &["config", "branch.tracked.remote", "origin"]).unwrap();
        assert!(ensure_integration_branch(&r.path, "tracked", "main").unwrap_err().to_string().contains("upstream"));
        let landing = r.path.parent().unwrap().join("landing");
        assert!(land_branch(&r.path, &landing, "main", "x", "m").is_err());
    }

    #[test]
    fn missing_base_falls_back_to_head_and_free_branch_keeps_the_branch() {
        let r = repo();
        ensure_integration_branch(&r.path, "integ", "does-not-exist").unwrap();
        assert!(branch_exists(&r.path, "integ"));
        commit_on(&r.path, "pool/a", "integ", "a.txt", "a");
        assert_eq!(commits_ahead(&r.path, "integ", "pool/a").unwrap(), 1);
        free_branch(&r.path, "pool/a").unwrap();
        assert!(branch_exists(&r.path, "pool/a"));
        assert!(!r.path.parent().unwrap().join("wt-pool_a").exists());
        delete_branch(&r.path, "pool/a").unwrap();
        assert!(!branch_exists(&r.path, "pool/a"));
    }

    #[test]
    fn landing_module_never_pushes() {
        let src = include_str!("landing.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        for needle in ["\"push\"", "git push", "\"fetch\"", "\"pull\""] {
            assert!(!code.contains(needle), "landing.rs must stay local-only, found {needle}");
        }
    }
}
