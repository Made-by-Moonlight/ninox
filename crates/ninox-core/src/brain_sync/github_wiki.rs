//! `RemoteStore` backed by a persistent local clone of a GitHub wiki repo.
//!
//! Auth: no token is passed to `git` explicitly. Every shelled-out `git`
//! invocation elsewhere in this codebase is purely local (worktree/commit/
//! branch/status/checkout — never a `clone`/`fetch`/`push` against a GitHub
//! remote), so there is no existing convention to reuse; this relies on the
//! ambient git credential configuration already on the host (SSH agent, a
//! stored HTTPS credential, or `gh`'s git credential helper from `gh auth
//! login`) exactly as a human running `git push` from the same machine would.

use crate::brain_sync::{
    config::SyncToml,
    manifest::sha256_hex,
    store::{GetResponse, PutOutcome, RemoteStore},
    wiki_mirror::{has_block, splice_block, strip_block, Mirror, EMPTY_BLOCK, MirrorMarker, MARKER_FILE},
};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::Mutex};

/// Bounded retries for a `put` (entry) push rejected as non-fast-forward,
/// mirroring `BrainSync::sync`'s own `MAX_ATTEMPTS` convention (mod.rs).
const MAX_PUSH_ATTEMPTS: u32 = 5;

/// Skip re-`fetch`ing the clone if the last fetch was more recent than
/// this — `pull_if_stale`/`sync` call `get` once per manifest check plus
/// once per pulled entry, and refetching the (small) wiki repo for every
/// one of those within a single sync pass is wasted network chatter.
const FETCH_DEBOUNCE: Duration = Duration::from_secs(1);

/// A lock with no readable owner pid (written by an older build) older than
/// this is assumed to belong to a crashed process and is reclaimed.
const LOCK_STALE_AFTER: Duration = Duration::from_secs(5 * 60);
/// How long to wait for a live holder before giving up.
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const OWNER_FILE: &str = "owner";
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub struct GithubWikiRemoteStore {
    clone_url: String,
    clone_dir: PathBuf,
    /// Cheap same-process serialization; the cross-process lock acquired
    /// inside each trait method (see `acquire_process_lock`) is what
    /// actually protects `clone_dir` itself, since two separate `ninox`
    /// processes resolve to the identical deterministic cache path for the
    /// same catalogue (`clone_dir_for`) and would otherwise race on the
    /// same working tree with no coordination at all.
    lock: Mutex<()>,
    last_fetch: Mutex<Option<Instant>>,
    /// Test-only seam: a one-shot future awaited right before `git push`,
    /// so a test can simulate another writer landing a commit on `origin`
    /// in the exact window that makes a push rejection possible — see
    /// `write_commit_push_inner`.
    #[cfg(test)]
    race_hook: Mutex<Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>>,
}

/// Released by removing the lock directory on drop. A plain `mkdir` is
/// atomic on every platform this backend targets, so this needs no new
/// crate dependency the way a real `flock` binding would.
struct ProcessLockGuard {
    path: PathBuf,
}

impl Drop for ProcessLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn lock_owner_pid(lock_dir: &Path) -> Option<i32> {
    std::fs::read_to_string(lock_dir.join(OWNER_FILE)).ok()?.trim().parse().ok().filter(|pid| *pid > 0)
}

/// True only when the recorded owner pid is confirmed gone; an unreadable
/// owner or an inconclusive probe counts as alive. Pid reuse can make a dead
/// owner look alive, which only delays reclaim to the timeout error.
fn lock_owner_is_dead(lock_dir: &Path) -> bool {
    let Some(pid) = lock_owner_pid(lock_dir) else { return false };
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only probes for existence.
        unsafe { libc::kill(pid, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

enum PushOutcome {
    Pushed,
    Rejected,
}

impl GithubWikiRemoteStore {
    /// `cfg.remote` is `https://github.com/{owner}/{repo}/wiki`.
    pub async fn from_config(cfg: &SyncToml) -> Result<Self> {
        let (owner, repo) = parse_wiki_remote(&cfg.remote)?;
        Self::for_clone_url(wiki_clone_url(&owner, &repo), clone_dir_for(&owner, &repo)).await
    }

    /// Test seam: `from_config` resolves the real GitHub clone URL and
    /// cache-dir path, then delegates here. Tests call this directly with a
    /// local bare-repo fixture's `file://` (or plain path) URL.
    pub async fn for_clone_url(clone_url: String, clone_dir: PathBuf) -> Result<Self> {
        let store = Self {
            clone_url,
            clone_dir,
            lock: Mutex::new(()),
            last_fetch: Mutex::new(None),
            #[cfg(test)]
            race_hook: Mutex::new(None),
        };
        {
            let _process_guard = store.acquire_process_lock().await?;
            store.ensure_cloned().await?;
        }
        Ok(store)
    }

    fn lock_dir(&self) -> PathBuf {
        self.clone_dir.with_file_name(format!(
            "{}.lock",
            self.clone_dir.file_name().and_then(|n| n.to_str()).unwrap_or("brain-wiki")
        ))
    }

    /// Cross-process mutual exclusion over `clone_dir`: blocks (polling)
    /// until no other process holds the lock, and gives up after
    /// `LOCK_WAIT_TIMEOUT` of real contention.
    ///
    /// The lock dir records its owner's pid in `OWNER_FILE`. A lock whose
    /// owner is dead is reclaimed at once; a lock whose owner is alive is
    /// never stolen, however old (a long sync legitimately holds it). Only a
    /// lock with no readable owner (older ninox builds) falls back to the
    /// `LOCK_STALE_AFTER` mtime heuristic.
    async fn acquire_process_lock(&self) -> Result<ProcessLockGuard> {
        self.acquire_process_lock_within(LOCK_WAIT_TIMEOUT).await
    }

    async fn acquire_process_lock_within(&self, timeout: Duration) -> Result<ProcessLockGuard> {
        let lock_dir = self.lock_dir();
        if let Some(parent) = lock_dir.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| format!("create {parent:?}"))?;
        }
        let deadline = Instant::now() + timeout;
        loop {
            match tokio::fs::create_dir(&lock_dir).await {
                Ok(()) => {
                    let _ = tokio::fs::write(lock_dir.join(OWNER_FILE), std::process::id().to_string()).await;
                    return Ok(ProcessLockGuard { path: lock_dir });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let owner = lock_owner_pid(&lock_dir);
                    let age = tokio::fs::metadata(&lock_dir).await.ok().and_then(|m| m.modified().ok()).and_then(|m| m.elapsed().ok());
                    let stale = match owner {
                        Some(_) => lock_owner_is_dead(&lock_dir),
                        None => age.is_some_and(|age| age > LOCK_STALE_AFTER),
                    };
                    if stale {
                        let _ = tokio::fs::remove_dir_all(&lock_dir).await;
                        continue;
                    }
                    if Instant::now() >= deadline {
                        let holder = match owner {
                            Some(pid) => format!("process {pid}, which is still running"),
                            None => "another ninox process".to_string(),
                        };
                        let old = age.filter(|a| *a > LOCK_STALE_AFTER).map(|a| format!(", lock age {}s", a.as_secs())).unwrap_or_default();
                        tracing::warn!("github-wiki clone lock {lock_dir:?} held by {holder}{old}");
                        bail!(
                            "timed out waiting {timeout:?} for the github-wiki local-clone lock at {lock_dir:?} \
                             (held by {holder}{old}); if that process is not a ninox sync, remove the lock directory"
                        );
                    }
                    tokio::time::sleep(LOCK_POLL_INTERVAL).await;
                }
                Err(e) => return Err(e).with_context(|| format!("create lock dir {lock_dir:?}")),
            }
        }
    }

    #[cfg(test)]
    async fn set_race_hook(&self, hook: impl std::future::Future<Output = ()> + Send + 'static) {
        *self.race_hook.lock().await = Some(Box::pin(hook));
    }

    #[cfg(test)]
    async fn test_before_push(&self) {
        let hook = self.race_hook.lock().await.take();
        if let Some(hook) = hook {
            hook.await;
        }
    }

    async fn ensure_cloned(&self) -> Result<()> {
        if self.clone_dir.join(".git").exists() {
            return Ok(());
        }
        if let Some(parent) = self.clone_dir.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| format!("create {parent:?}"))?;
        }
        let out = Command::new("git")
            .args(["clone", "--quiet", &self.clone_url])
            .arg(&self.clone_dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .await
            .context("spawn git clone")?;
        if out.status.success() {
            return Ok(());
        }
        // The wiki has never had a page created (or the fixture bare repo is
        // empty and unreachable by `clone` the normal way): initialize a
        // fresh local repo instead of failing. The first `put`/`put_if_match`
        // creates the wiki on its first push.
        tracing::warn!(
            "github wiki clone of {} failed ({}); initializing a fresh local repo instead",
            self.clone_url,
            String::from_utf8_lossy(&out.stderr).trim(),
        );
        tokio::fs::create_dir_all(&self.clone_dir).await?;
        run_git(&self.clone_dir, &["init", "--quiet", "--initial-branch", "master"]).await?;
        run_git(&self.clone_dir, &["remote", "add", "origin", &self.clone_url]).await?;
        Ok(())
    }

    /// `git symbolic-ref --short HEAD` — works even for an unborn branch
    /// (no commits yet), since it reflects the ref name, not its history.
    async fn branch(&self) -> Result<String> {
        let out = run_git(&self.clone_dir, &["symbolic-ref", "--short", "HEAD"]).await?;
        Ok(String::from_utf8(out.stdout).context("non-utf8 branch name")?.trim().to_string())
    }

    /// `-c user.name=.../-c user.email=...` overrides for whichever of
    /// those `git commit` needs — only when the ambient git config (this
    /// clone's own, or the host's global/system config) doesn't already
    /// supply it. A host actually used to author real wiki pages will have
    /// a real git identity configured already (the same one a human
    /// pushing from it would get); this only kicks in on a bare host with
    /// no identity configured at all, e.g. a CI runner, where `git commit`
    /// would otherwise fail outright with "Please tell me who you are".
    async fn commit_identity_fallback(&self) -> Vec<String> {
        let configured = |key: &'static str| {
            let dir = self.clone_dir.clone();
            async move { git_output(&dir, &["config", key]).await.is_ok_and(|o| o.status.success()) }
        };
        let mut overrides = Vec::new();
        if !configured("user.name").await {
            overrides.extend(["-c".to_string(), "user.name=ninox".to_string()]);
        }
        if !configured("user.email").await {
            overrides.extend(["-c".to_string(), "user.email=ninox@localhost".to_string()]);
        }
        overrides
    }

    async fn fetch(&self) -> Result<()> {
        self.ensure_cloned().await?;
        let mut last = self.last_fetch.lock().await;
        if let Some(t) = *last {
            if t.elapsed() < FETCH_DEBOUNCE {
                return Ok(());
            }
        }
        let branch = self.branch().await?;
        let out = git_output(&self.clone_dir, &["fetch", "--quiet", "origin", &branch]).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
            // Two "there's nothing there yet" cases that aren't failures:
            // the remote branch doesn't exist (wiki has commits but not on
            // this branch — shouldn't normally happen, but harmless), or the
            // whole remote repo doesn't exist yet (brand-new wiki that has
            // never been pushed to, including this backend's own local
            // `git init` fallback in `ensure_cloned`).
            let remote_has_nothing_yet = stderr.contains("couldn't find remote ref")
                || stderr.contains("does not appear to be a git repository")
                || stderr.contains("repository not found")
                || stderr.contains("could not read from remote repository");
            if !remote_has_nothing_yet {
                bail!("git fetch {} {branch} failed: {stderr}", self.clone_url);
            }
        }
        *last = Some(Instant::now());
        Ok(())
    }

    /// Read `key`'s bytes from the fetched remote-tracking branch, without
    /// touching the working tree (so a concurrent write-in-progress on this
    /// same instance — serialized by `self.lock` anyway — can't interact
    /// with a read).
    async fn show_remote_file(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.fetch().await?;
        let branch = self.branch().await?;
        let spec = format!("origin/{branch}:{key}");
        let out = git_output(&self.clone_dir, &["show", &spec]).await?;
        if out.status.success() {
            return Ok(Some(out.stdout));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("does not exist")
            || stderr.contains("unknown revision")
            || stderr.contains("bad revision")
            || stderr.contains("fatal: invalid object name")
        {
            Ok(None)
        } else {
            Err(anyhow!("git show {spec} failed: {stderr}"))
        }
    }

    /// Fetch, then bring the working tree to `origin/<branch>` (or an empty
    /// orphan branch when the wiki has no commits yet). Returns the branch.
    async fn checkout_origin_branch(&self) -> Result<String> {
        self.fetch().await?;
        let branch = self.branch().await?;
        let has_remote_branch =
            run_git(&self.clone_dir, &["rev-parse", "--verify", "--quiet", &format!("origin/{branch}")]).await.is_ok();
        if has_remote_branch {
            run_git(&self.clone_dir, &["checkout", "-B", &branch, &format!("origin/{branch}")])
                .await
                .context("checkout tracking branch")?;
        } else {
            // Nothing pushed yet: start from an empty orphan branch so the
            // first commit initializes the wiki.
            run_git(&self.clone_dir, &["checkout", "--orphan", &branch]).await.context("checkout orphan branch")?;
            let _ = run_git(&self.clone_dir, &["rm", "-rf", "--quiet", "--ignore-unmatch", "."]).await;
        }
        Ok(branch)
    }

    /// Bring the working tree to `origin/<branch>` (or an orphan branch if
    /// the wiki has no commits yet), write `key`, and commit+push. Returns
    /// `Rejected` on a non-fast-forward push instead of erroring, so callers
    /// can decide how to react (retry vs. treat as a CAS conflict).
    async fn write_commit_push(&self, key: &str, bytes: &[u8]) -> Result<PushOutcome> {
        #[cfg(not(test))]
        let before_push = async {};
        #[cfg(test)]
        let before_push = self.test_before_push();
        self.write_commit_push_inner(key, bytes, before_push).await
    }

    /// Does the real work; `before_push` is awaited once the commit is
    /// ready locally but before `git push` runs, so a test can simulate
    /// another writer landing a commit on `origin` in that exact window —
    /// the only way a non-fast-forward rejection can genuinely happen,
    /// since every attempt starts by resetting to the latest `origin/
    /// <branch>` it can see.
    async fn write_commit_push_inner(
        &self,
        key: &str,
        bytes: &[u8],
        before_push: impl std::future::Future<Output = ()>,
    ) -> Result<PushOutcome> {
        let branch = self.checkout_origin_branch().await?;

        let path = self.clone_dir.join(key);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| format!("create {parent:?}"))?;
        }
        tokio::fs::write(&path, bytes).await.with_context(|| format!("write {path:?}"))?;
        run_git(&self.clone_dir, &["add", "--", key]).await?;

        // `git commit` with nothing staged exits 1 and reports "nothing to
        // commit" on stdout, so ask the index instead of parsing output.
        let unchanged = git_output(&self.clone_dir, &["diff", "--cached", "--quiet"]).await?;
        match unchanged.status.code() {
            Some(0) => return Ok(PushOutcome::Pushed),
            Some(1) => {}
            _ => bail!("git diff --cached failed: {}", combined_output(&unchanged)),
        }

        let commit = git_command(&self.clone_dir)
            .args(self.commit_identity_fallback().await)
            .args(["commit", "--quiet", "-m", &format!("brain: put {key}")])
            .output()
            .await
            .context("spawn git commit")?;
        if !commit.status.success() {
            bail!("git commit failed ({}): {}", commit.status, combined_output(&commit));
        }

        before_push.await;

        let push = git_output(&self.clone_dir, &["push", "--quiet", "origin", &format!("HEAD:{branch}")]).await?;
        if push.status.success() {
            return Ok(PushOutcome::Pushed);
        }
        let stderr = String::from_utf8_lossy(&push.stderr);
        if stderr.contains("[rejected]") || stderr.contains("non-fast-forward") || stderr.contains("fetch first") {
            return Ok(PushOutcome::Rejected);
        }
        bail!("git push failed: {stderr}")
    }
}

fn parse_wiki_remote(remote: &str) -> Result<(String, String)> {
    super::config::github_wiki_owner_repo(remote)
        .context("not a https://github.com/{owner}/{repo}/wiki URL")
}

fn wiki_clone_url(owner: &str, repo: &str) -> String {
    format!("https://github.com/{owner}/{repo}.wiki.git")
}

fn clone_dir_for(owner: &str, repo: &str) -> PathBuf {
    dirs::cache_dir().unwrap_or_else(|| PathBuf::from(".")).join("ninox").join("brain-wiki").join(format!("{owner}-{repo}"))
}

/// `git -C <dir>`, with `GIT_TERMINAL_PROMPT=0` so a host with no usable
/// credentials fails fast instead of hanging on an interactive username/
/// password prompt — the ambient-credential auth model (see the module
/// doc comment) must fail, not block, when there's nothing to find.
fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

/// Runs `git -C <dir> <args>` and returns its output regardless of exit
/// status, for call sites that need to inspect stderr themselves (a
/// missing ref, an empty remote, a rejected push are all expected,
/// non-error outcomes here, not failures).
async fn git_output(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    git_command(dir).args(args).output().await.with_context(|| format!("spawn git {args:?}"))
}

/// stderr then stdout, trimmed; never empty, since git writes some failures
/// (e.g. "nothing to commit") to stdout.
fn combined_output(out: &std::process::Output) -> String {
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stderr).trim(), String::from_utf8_lossy(&out.stdout).trim());
    let text = text.trim();
    if text.is_empty() { "(git produced no output)".to_string() } else { text.to_string() }
}

/// Same as `git_output`, but bails on a non-zero exit — for call sites
/// where every failure is a real error.
async fn run_git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let out = git_output(dir, args).await?;
    if !out.status.success() {
        bail!("git {args:?} failed: {}", combined_output(&out));
    }
    Ok(out)
}

#[async_trait]
impl RemoteStore for GithubWikiRemoteStore {
    async fn get(&self, key: &str, if_none_match: Option<&str>) -> Result<GetResponse> {
        let _guard = self.lock.lock().await;
        let _process_guard = self.acquire_process_lock().await?;
        match self.show_remote_file(key).await? {
            None => Ok(GetResponse::NotFound),
            Some(bytes) => {
                let etag = sha256_hex(&bytes);
                if if_none_match == Some(etag.as_str()) {
                    Ok(GetResponse::NotModified)
                } else {
                    Ok(GetResponse::Found { bytes, etag })
                }
            }
        }
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<String> {
        let _guard = self.lock.lock().await;
        let _process_guard = self.acquire_process_lock().await?;
        let etag = sha256_hex(&bytes);
        // Each `write_commit_push` attempt starts by resetting the working
        // tree to the latest `origin/<branch>` before recreating the commit,
        // so simply retrying it *is* "fetch + rebase": since entry keys are
        // immutable and content-addressed, redoing the same write+commit on
        // top of fresh origin state always produces the same resulting tree
        // a literal `git rebase` of the rejected commit would have, with no
        // possibility of a real conflict (spec: entries can't collide).
        for attempt in 0..MAX_PUSH_ATTEMPTS {
            match self.write_commit_push(key, &bytes).await? {
                PushOutcome::Pushed => return Ok(etag),
                PushOutcome::Rejected => {
                    tracing::warn!("github wiki push rejected for {key} (attempt {}), retrying", attempt + 1);
                    // Force the next attempt's `fetch()` to actually hit the
                    // network: `FETCH_DEBOUNCE` exists to avoid refetching
                    // once per entry within a single sync pass, but it must
                    // never suppress the one fetch this retry structurally
                    // depends on to see the commit that caused the
                    // rejection — otherwise every retry resets to the same
                    // stale state and loses the race identically.
                    *self.last_fetch.lock().await = None;
                }
            }
        }
        bail!("github wiki push for {key} kept losing the race after {MAX_PUSH_ATTEMPTS} attempts")
    }

    async fn put_if_match(&self, key: &str, bytes: Vec<u8>, expected_etag: Option<&str>) -> Result<PutOutcome> {
        let _guard = self.lock.lock().await;
        let _process_guard = self.acquire_process_lock().await?;
        let current = self.show_remote_file(key).await?;
        let current_etag = current.as_ref().map(|b| sha256_hex(b));
        let matches = match (expected_etag, current_etag.as_deref()) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some(_), None) => false,
            (Some(e), Some(c)) => e == c,
        };
        if !matches {
            return Ok(PutOutcome::PreconditionFailed);
        }
        match self.write_commit_push(key, &bytes).await? {
            PushOutcome::Pushed => Ok(PutOutcome::Ok { etag: sha256_hex(&bytes) }),
            // A race landed between our pre-check and the push: defense in
            // depth, same outcome as the pre-check catching it. The engine's
            // own `sync()` CAS loop retries from a fresh read.
            PushOutcome::Rejected => Ok(PutOutcome::PreconditionFailed),
        }
    }
    async fn mirror_is_current(&self, fingerprint: &str) -> Result<bool> {
        let _guard = self.lock.lock().await;
        let _process_guard = self.acquire_process_lock().await?;
        // Decide on the remote's real state, not one cached within the fetch debounce.
        *self.last_fetch.lock().await = None;
        let marker = match self.show_remote_file(MARKER_FILE).await? {
            Some(bytes) => serde_json::from_slice::<MirrorMarker>(&bytes).unwrap_or_default(),
            None => MirrorMarker::default(),
        };
        if marker.disabled {
            return Ok(true);
        }
        if marker.fingerprint != fingerprint {
            return Ok(false);
        }
        let sidebar = self.show_remote_file("_Sidebar.md").await?;
        Ok(marker.pages.is_empty() || sidebar.is_some_and(|b| has_block(&String::from_utf8_lossy(&b))))
    }

    async fn publish_mirror(&self, mirror: &Mirror) -> Result<()> {
        let _guard = self.lock.lock().await;
        let _process_guard = self.acquire_process_lock().await?;
        for attempt in 0..MAX_PUSH_ATTEMPTS {
            match self.write_mirror_commit_push(mirror).await? {
                PushOutcome::Pushed => return Ok(()),
                PushOutcome::Rejected => {
                    tracing::warn!("github wiki mirror push rejected (attempt {}), retrying", attempt + 1);
                    *self.last_fetch.lock().await = None;
                }
            }
        }
        bail!("github wiki mirror push kept losing the race after {MAX_PUSH_ATTEMPTS} attempts")
    }
}

impl GithubWikiRemoteStore {
    /// Write every generated page into the working tree at `origin/<branch>`,
    /// drop pages a previous run generated that no longer exist, splice the
    /// index block into `_Sidebar.md`/`Home.md` without touching human text,
    /// then commit and push. A tree that comes out identical commits nothing.
    async fn write_mirror_commit_push(&self, mirror: &Mirror) -> Result<PushOutcome> {
        let branch = self.checkout_origin_branch().await?;
        let read = |name: &str| std::fs::read_to_string(self.clone_dir.join(name)).ok();
        let old: MirrorMarker = read(MARKER_FILE).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if old.disabled {
            return Ok(PushOutcome::Pushed);
        }

        if mirror.pages.is_empty() && old.pages.is_empty() && old.fingerprint.is_empty() {
            return Ok(PushOutcome::Pushed);
        }

        for stale in old.pages.iter().filter(|p| !mirror.pages.contains_key(*p)) {
            if !super::wiki_mirror::is_generated_page_name(stale) {
                tracing::warn!("github wiki mirror: ignoring unsafe page name {stale:?} in {MARKER_FILE}");
                continue;
            }
            let _ = std::fs::remove_file(self.clone_dir.join(format!("{stale}.md")));
        }
        let mut owned = Vec::new();
        for (name, md) in &mirror.pages {
            let file = format!("{name}.md");
            let existing = read(&file);
            if existing.as_deref() != Some(md.as_str()) {
                if existing.is_some() && !old.pages.contains(name) {
                    tracing::warn!("github wiki mirror: {file} exists and isn't ninox-generated; leaving it alone");
                    continue;
                }
                tokio::fs::write(self.clone_dir.join(&file), md).await.with_context(|| format!("write {file}"))?;
            }
            owned.push(name.clone());
        }

        let sidebar_old = read("_Sidebar.md");
        let home = read("Home.md");
        if mirror.pages.is_empty() {
            // Nothing left to browse: drop the generated block, keep human text.
            if let Some(text) = &sidebar_old {
                tokio::fs::write(self.clone_dir.join("_Sidebar.md"), strip_block(text)).await.context("write _Sidebar.md")?;
            }
            if let Some(text) = home.as_deref().filter(|t| has_block(t)) {
                let md = splice_block(Some(text), EMPTY_BLOCK, "");
                tokio::fs::write(self.clone_dir.join("Home.md"), md).await.context("write Home.md")?;
            }
        } else {
            let sidebar = splice_block(sidebar_old.as_deref(), &mirror.index_block, "[Home](Home)\n\n");
            tokio::fs::write(self.clone_dir.join("_Sidebar.md"), sidebar).await.context("write _Sidebar.md")?;
            if home.as_deref().is_none_or(has_block) {
                let fresh = "# Brain\n\nBrowse the shared brain by folder.\n\n";
                let md = splice_block(home.as_deref(), &mirror.index_block, fresh);
                tokio::fs::write(self.clone_dir.join("Home.md"), md).await.context("write Home.md")?;
            }
        }

        let marker = MirrorMarker { fingerprint: mirror.fingerprint.clone(), pages: owned, disabled: false };
        tokio::fs::write(self.clone_dir.join(MARKER_FILE), serde_json::to_vec_pretty(&marker)?)
            .await
            .context("write mirror marker")?;

        run_git(&self.clone_dir, &["add", "-A"]).await?;
        let unchanged = git_output(&self.clone_dir, &["diff", "--cached", "--quiet"]).await?;
        match unchanged.status.code() {
            Some(0) => return Ok(PushOutcome::Pushed),
            Some(1) => {}
            _ => bail!("git diff --cached failed: {}", combined_output(&unchanged)),
        }
        let commit = git_command(&self.clone_dir)
            .args(self.commit_identity_fallback().await)
            .args(["commit", "--quiet", "-m", "brain: update readable wiki mirror"])
            .output()
            .await
            .context("spawn git commit")?;
        if !commit.status.success() {
            bail!("git commit failed ({}): {}", commit.status, combined_output(&commit));
        }
        let push = git_output(&self.clone_dir, &["push", "--quiet", "origin", &format!("HEAD:{branch}")]).await?;
        if push.status.success() {
            return Ok(PushOutcome::Pushed);
        }
        let stderr = String::from_utf8_lossy(&push.stderr);
        if stderr.contains("[rejected]") || stderr.contains("non-fast-forward") || stderr.contains("fetch first") {
            return Ok(PushOutcome::Rejected);
        }
        bail!("git push failed: {stderr}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn init_bare_wiki_fixture(dir: &Path) {
        tokio::fs::create_dir_all(dir).await.unwrap();
        run_git(dir, &["init", "--quiet", "--bare", "--initial-branch", "master"]).await.unwrap();
    }

    fn clone_url_for(bare_dir: &Path) -> String {
        bare_dir.to_string_lossy().into_owned()
    }

    /// Minimal, independent "another writer" push straight to `bare_dir`,
    /// used to simulate a racing writer landing a commit on `origin` from
    /// outside the store under test.
    async fn push_directly(bare_dir: &Path, key: &str, bytes: &[u8]) {
        let scratch = tempdir().unwrap();
        let clone_dir = scratch.path().join("racer");
        let bare_url = bare_dir.to_string_lossy().into_owned();
        let clone = Command::new("git").args(["clone", "--quiet", &bare_url]).arg(&clone_dir).output().await.unwrap();
        if !clone.status.success() {
            tokio::fs::create_dir_all(&clone_dir).await.unwrap();
            run_git(&clone_dir, &["init", "--quiet", "--initial-branch", "master"]).await.unwrap();
            run_git(&clone_dir, &["remote", "add", "origin", &bare_url]).await.unwrap();
        }
        let branch_out = run_git(&clone_dir, &["symbolic-ref", "--short", "HEAD"]).await.unwrap();
        let branch = String::from_utf8(branch_out.stdout).unwrap().trim().to_string();
        let path = clone_dir.join(key);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.unwrap();
        }
        tokio::fs::write(&path, bytes).await.unwrap();
        run_git(&clone_dir, &["add", "--", key]).await.unwrap();
        run_git(&clone_dir, &["-c", "user.email=racer@example.com", "-c", "user.name=Racer", "commit", "--quiet", "-m", "racer commit"])
            .await
            .unwrap();
        run_git(&clone_dir, &["push", "--quiet", "origin", &format!("HEAD:{branch}")]).await.unwrap();
    }

    #[tokio::test]
    async fn parse_wiki_remote_extracts_owner_and_repo() {
        assert_eq!(parse_wiki_remote("https://github.com/org/repo/wiki").unwrap(), ("org".into(), "repo".into()));
        assert_eq!(parse_wiki_remote("https://github.com/org/repo/wiki/").unwrap(), ("org".into(), "repo".into()));
        assert_eq!(parse_wiki_remote("https://u:t@github.com/org/repo.wiki.git").unwrap(), ("org".into(), "repo".into()));
        assert!(parse_wiki_remote("https://github.com/org/repo").is_err());
        assert!(parse_wiki_remote("s3://bucket/prefix").is_err());
    }

    #[test]
    fn wiki_clone_url_builds_the_dot_wiki_dot_git_url() {
        assert_eq!(wiki_clone_url("org", "repo"), "https://github.com/org/repo.wiki.git");
    }

    #[test]
    fn clone_dir_for_namespaces_by_owner_and_repo() {
        let dir = clone_dir_for("org", "repo");
        assert!(dir.ends_with("ninox/brain-wiki/org-repo"), "{dir:?}");
    }

    #[tokio::test]
    async fn from_config_clones_existing_bare_repo() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let clone_dir = tempdir().unwrap().path().join("clone");

        let store = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), clone_dir.clone()).await.unwrap();
        assert!(clone_dir.join(".git").exists());
        assert_eq!(store.branch().await.unwrap(), "master");
    }

    #[tokio::test]
    async fn from_config_initializes_when_remote_is_unreachable() {
        let clone_dir = tempdir().unwrap().path().join("clone");
        let nonexistent = tempdir().unwrap().path().join("nope.wiki.git");

        let store = GithubWikiRemoteStore::for_clone_url(nonexistent.to_string_lossy().into_owned(), clone_dir.clone())
            .await
            .unwrap();
        assert!(clone_dir.join(".git").exists());
        // get on a never-initialized repo must behave like an empty store,
        // not error.
        assert!(matches!(store.get("manifest.json", None).await.unwrap(), GetResponse::NotFound));
    }

    #[tokio::test]
    async fn get_missing_is_not_found() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let store =
            GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("clone"))
                .await
                .unwrap();
        assert!(matches!(store.get("nope.md", None).await.unwrap(), GetResponse::NotFound));
    }

    #[tokio::test]
    async fn put_then_get_round_trips_with_etag() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let store =
            GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("clone"))
                .await
                .unwrap();

        let etag = store.put("entries/a.md@deadbeef", b"# A".to_vec()).await.unwrap();
        match store.get("entries/a.md@deadbeef", None).await.unwrap() {
            GetResponse::Found { bytes, etag: e } => {
                assert_eq!(bytes, b"# A");
                assert_eq!(e, etag);
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn conditional_get_returns_not_modified_on_matching_etag() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let store =
            GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("clone"))
                .await
                .unwrap();

        let etag = store.put("manifest.json", b"{}".to_vec()).await.unwrap();
        assert!(matches!(store.get("manifest.json", Some(&etag)).await.unwrap(), GetResponse::NotModified));
        assert!(matches!(store.get("manifest.json", Some("stale")).await.unwrap(), GetResponse::Found { .. }));
    }

    #[tokio::test]
    async fn put_if_match_enforces_cas() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let store =
            GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("clone"))
                .await
                .unwrap();

        let PutOutcome::Ok { etag: e1 } = store.put_if_match("manifest.json", b"v1".to_vec(), None).await.unwrap() else {
            panic!("create-only put should succeed on absent key");
        };
        assert!(matches!(
            store.put_if_match("manifest.json", b"v2".to_vec(), None).await.unwrap(),
            PutOutcome::PreconditionFailed
        ));
        let PutOutcome::Ok { etag: e2 } =
            store.put_if_match("manifest.json", b"v2".to_vec(), Some(&e1)).await.unwrap()
        else {
            panic!("matching-etag put should succeed");
        };
        assert_ne!(e1, e2);
        assert!(matches!(
            store.put_if_match("manifest.json", b"v3".to_vec(), Some(&e1)).await.unwrap(),
            PutOutcome::PreconditionFailed
        ));
    }

    #[tokio::test]
    async fn two_writers_racing_on_the_manifest_the_loser_gets_precondition_failed() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let alice =
            GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("alice"))
                .await
                .unwrap();
        let bob = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("bob"))
            .await
            .unwrap();

        let PutOutcome::Ok { etag } = alice.put_if_match("manifest.json", b"{\"generation\":1}".to_vec(), None).await.unwrap()
        else {
            panic!("alice's create-only put should succeed");
        };

        // Bob still thinks the manifest is absent (stale view) and races
        // Alice: he must lose, not corrupt or silently overwrite.
        assert!(matches!(
            bob.put_if_match("manifest.json", b"{\"generation\":1,\"bob\":true}".to_vec(), None).await.unwrap(),
            PutOutcome::PreconditionFailed
        ));

        // Bob catches up, retries with the real etag, and succeeds.
        let outcome = bob.put_if_match("manifest.json", b"{\"generation\":2}".to_vec(), Some(&etag)).await.unwrap();
        assert!(matches!(outcome, PutOutcome::Ok { .. }));
    }

    #[tokio::test]
    async fn two_writers_pushing_different_entries_concurrently_both_land() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let alice =
            GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("alice"))
                .await
                .unwrap();
        let bob = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("bob"))
            .await
            .unwrap();

        // Alice pushes first, moving the remote branch forward; Bob's clone
        // is now behind when he pushes his own, distinct, immutable entry —
        // his push must be rejected and transparently retried via
        // fetch+rebase rather than erroring or dropping data.
        alice.put("entries/a.md@aaaaaaaa", b"# A".to_vec()).await.unwrap();
        bob.put("entries/b.md@bbbbbbbb", b"# B".to_vec()).await.unwrap();

        let fresh = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("fresh"))
            .await
            .unwrap();
        assert!(matches!(fresh.get("entries/a.md@aaaaaaaa", None).await.unwrap(), GetResponse::Found { .. }));
        assert!(matches!(fresh.get("entries/b.md@bbbbbbbb", None).await.unwrap(), GetResponse::Found { .. }));
    }

    /// Deterministically forces the exact race `put`'s retry loop exists
    /// for: a race hook lands another writer's commit on `origin` in the
    /// narrow window between bob's own fetch (inside `write_commit_push`)
    /// and his push, so his first push attempt is rejected as
    /// non-fast-forward. `put` must retry (fetch the racer's commit, redo
    /// the write on top of it, push again) and succeed, losing neither
    /// entry — not surface an error or silently drop bob's write.
    #[tokio::test]
    async fn put_retries_and_succeeds_after_a_push_is_rejected_by_a_racing_writer() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let bob = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("bob"))
            .await
            .unwrap();

        let bare_path = bare.path().to_path_buf();
        bob.set_race_hook(async move {
            push_directly(&bare_path, "entries/a.md@aaaaaaaa", b"# A").await;
        })
        .await;

        let etag = bob.put("entries/b.md@bbbbbbbb", b"# B".to_vec()).await.unwrap();

        let fresh = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("fresh"))
            .await
            .unwrap();
        match fresh.get("entries/b.md@bbbbbbbb", None).await.unwrap() {
            GetResponse::Found { bytes, etag: e } => {
                assert_eq!(bytes, b"# B");
                assert_eq!(e, etag);
            }
            other => panic!("expected Found, got {other:?}"),
        }
        assert!(
            matches!(fresh.get("entries/a.md@aaaaaaaa", None).await.unwrap(), GetResponse::Found { .. }),
            "the racing writer's own commit must survive the rebase-retry too"
        );
    }

    /// Two `GithubWikiRemoteStore` instances sharing the identical
    /// `clone_dir` — exactly what `clone_dir_for`'s deterministic cache
    /// path produces for two separate `ninox` processes syncing the same
    /// catalogue — must not corrupt each other's writes by racing on the
    /// same on-disk working tree. The cross-process lock (`acquire_process_
    /// lock`) is what's actually exercised here: without it, two `put`s
    /// run concurrently via the *same* shared directory would interleave
    /// `checkout`/`write`/`commit`/`push` steps non-atomically.
    #[tokio::test]
    async fn two_stores_sharing_the_same_clone_dir_do_not_corrupt_each_other() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let shared_clone_dir = tempdir().unwrap().path().join("shared-clone");

        let a = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), shared_clone_dir.clone()).await.unwrap();
        let b = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), shared_clone_dir.clone()).await.unwrap();

        let (ra, rb) = tokio::join!(a.put("entries/a.md@aaaaaaaa", b"# A".to_vec()), b.put("entries/b.md@bbbbbbbb", b"# B".to_vec()));
        ra.unwrap();
        rb.unwrap();

        let fresh = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("fresh"))
            .await
            .unwrap();
        assert!(matches!(fresh.get("entries/a.md@aaaaaaaa", None).await.unwrap(), GetResponse::Found { .. }));
        assert!(matches!(fresh.get("entries/b.md@bbbbbbbb", None).await.unwrap(), GetResponse::Found { .. }));
    }

    /// `put_if_match`'s pre-check read and its write-time `fetch()` can both
    /// land inside `FETCH_DEBOUNCE` and see stale local state if a racing
    /// writer's push happens in between. That staleness is harmless: the
    /// *actual* `git push` is checked by git for fast-forward against the
    /// real remote tip, not against our possibly-stale local tracking ref,
    /// so a conflicting race is still caught (as a push rejection →
    /// `PreconditionFailed`) even when every local read along the way was
    /// stale. This pins that down directly rather than relying on that
    /// reasoning: bob primes a fresh fetch, a racer pushes right after
    /// (within the debounce window), and bob's `put_if_match` — whose own
    /// reads never see the racer's commit — must still fail closed rather
    /// than silently overwriting it.
    #[tokio::test]
    async fn put_if_match_still_rejects_a_race_even_when_every_local_read_was_debounce_stale() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let bob = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("bob"))
            .await
            .unwrap();

        // Primes bob's `last_fetch` and establishes "v1" as the canonical
        // manifest both locally and on the real remote.
        let PutOutcome::Ok { etag: v1_etag } =
            bob.put_if_match("manifest.json", b"v1".to_vec(), None).await.unwrap()
        else {
            panic!("create-only put should succeed on absent key");
        };

        // Immediately (well inside FETCH_DEBOUNCE) another writer pushes a
        // conflicting "v2" directly to the real remote, invisible to any of
        // bob's debounced local reads.
        push_directly(bare.path(), "manifest.json", b"v2").await;

        // bob still thinks the manifest is "v1" (that's exactly what his
        // `expected_etag` reflects) and every read he does next will be
        // debounce-stale too — but the real remote has already moved to
        // "v2", and the push itself must still catch that.
        let outcome = bob.put_if_match("manifest.json", b"v3".to_vec(), Some(&v1_etag)).await.unwrap();
        assert!(matches!(outcome, PutOutcome::PreconditionFailed), "must fail closed, not silently overwrite v2");

        // The real remote content must be exactly the racer's "v2" — never
        // bob's "v3", and still intact (not corrupted into something else).
        let fresh = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), tempdir().unwrap().path().join("fresh"))
            .await
            .unwrap();
        match fresh.get("manifest.json", None).await.unwrap() {
            GetResponse::Found { bytes, .. } => assert_eq!(bytes, b"v2"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rules_file_round_trips_between_two_brains_through_the_wiki() {
        use crate::brain_sync::{BrainSync, SyncToml};
        use std::sync::Arc;

        let scratch = tempdir().unwrap();
        let bare = scratch.path().join("wiki.git");
        init_bare_wiki_fixture(&bare).await;
        let cfg = || SyncToml { remote: "wiki://x/y".into(), endpoint: None, region: None, cache_ttl_secs: 0, wiki_pages: true };
        let store = |name: &str| {
            let url = clone_url_for(&bare);
            let dir = scratch.path().join(name);
            async move { Arc::new(GithubWikiRemoteStore::for_clone_url(url, dir).await.unwrap()) }
        };

        let alice = scratch.path().join("alice-brain");
        std::fs::create_dir_all(&alice).unwrap();
        crate::brain_rules::write_brain_rules(&alice, "Team knowledge only").unwrap();
        std::fs::create_dir_all(alice.join("repos")).unwrap();
        std::fs::write(alice.join("repos/a.md"), "# A").unwrap();
        BrainSync::new(alice.clone(), cfg(), store("clone-alice").await).sync().await.unwrap();

        let bob = scratch.path().join("bob-brain");
        std::fs::create_dir_all(&bob).unwrap();
        BrainSync::new(bob.clone(), cfg(), store("clone-bob").await).sync().await.unwrap();

        assert_eq!(crate::brain_rules::read_brain_rules(&bob).as_deref(), Some("Team knowledge only"));
        assert!(bob.join("repos/a.md").exists());
        let idx = crate::BrainIndex::open(&bob).unwrap();
        assert_eq!(idx.rebuild(None).unwrap().indexed, 1, "synced _rules.md stays out of the index");
    }

    /// An interrupted first sync leaves entries on the wiki; the next sync
    /// re-`put`s them from a clone whose tree already matches, so `git commit`
    /// has nothing to commit (reported on stdout, not stderr) and must be
    /// treated as already pushed.
    #[tokio::test]
    async fn put_of_content_already_on_the_remote_succeeds() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let scratch = tempdir().unwrap();

        let first = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), scratch.path().join("first")).await.unwrap();
        first.put("entries/a.md@aaaaaaaa", b"# A".to_vec()).await.unwrap();

        let resumed = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), scratch.path().join("resumed")).await.unwrap();
        let etag = resumed.put("entries/a.md@aaaaaaaa", b"# A".to_vec()).await.unwrap();
        assert_eq!(etag, sha256_hex(b"# A"));
        resumed.put("entries/b.md@bbbbbbbb", b"# B".to_vec()).await.unwrap();

        let fresh = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), scratch.path().join("fresh")).await.unwrap();
        assert!(matches!(fresh.get("entries/b.md@bbbbbbbb", None).await.unwrap(), GetResponse::Found { .. }));
    }

    #[tokio::test]
    async fn put_if_match_of_identical_content_already_on_the_remote_succeeds() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let scratch = tempdir().unwrap();
        let first = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), scratch.path().join("first")).await.unwrap();
        let etag = first.put("manifest.json", b"{}".to_vec()).await.unwrap();

        let other = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), scratch.path().join("other")).await.unwrap();
        let out = other.put_if_match("manifest.json", b"{}".to_vec(), Some(&etag)).await.unwrap();
        assert!(matches!(out, PutOutcome::Ok { .. }));
    }

    fn dead_pid() -> i32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        pid
    }

    fn make_lock(clone_dir: &Path, owner: Option<&str>) -> PathBuf {
        let lock = clone_dir.with_file_name(format!("{}.lock", clone_dir.file_name().unwrap().to_str().unwrap()));
        std::fs::create_dir_all(&lock).unwrap();
        if let Some(owner) = owner {
            std::fs::write(lock.join("owner"), owner).unwrap();
        }
        lock
    }

    #[tokio::test]
    async fn lock_left_by_a_dead_process_is_reclaimed_immediately() {
        let bare = tempdir().unwrap();
        init_bare_wiki_fixture(bare.path()).await;
        let scratch = tempdir().unwrap();
        let clone_dir = scratch.path().join("clone");
        let lock = make_lock(&clone_dir, Some(&dead_pid().to_string()));

        let started = Instant::now();
        let store = GithubWikiRemoteStore::for_clone_url(clone_url_for(bare.path()), clone_dir).await.unwrap();
        store.put("entries/a.md@aaaaaaaa", b"# A".to_vec()).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
        assert!(!lock.exists(), "lock must be released after the operation");
    }

    #[test]
    fn lock_owner_liveness_is_judged_by_pid() {
        let scratch = tempdir().unwrap();
        let live = make_lock(&scratch.path().join("live"), Some(&std::process::id().to_string()));
        assert!(!lock_owner_is_dead(&live));
        assert_eq!(lock_owner_pid(&live), Some(std::process::id() as i32));

        let dead = make_lock(&scratch.path().join("dead"), Some(&dead_pid().to_string()));
        assert!(lock_owner_is_dead(&dead));

        let no_owner = make_lock(&scratch.path().join("legacy"), None);
        assert!(!lock_owner_is_dead(&no_owner));
        let garbage = make_lock(&scratch.path().join("garbage"), Some("not-a-pid"));
        assert!(!lock_owner_is_dead(&garbage));
    }

    #[tokio::test]
    async fn live_owner_lock_is_not_stolen_even_when_old() {
        let scratch = tempdir().unwrap();
        let clone_dir = scratch.path().join("clone");
        let store = GithubWikiRemoteStore {
            clone_url: String::new(),
            clone_dir: clone_dir.clone(),
            lock: Mutex::new(()),
            last_fetch: Mutex::new(None),
            race_hook: Mutex::new(None),
        };
        let lock = make_lock(&clone_dir, Some(&std::process::id().to_string()));
        let err = store.acquire_process_lock_within(Duration::from_millis(300)).await.err().expect("live owner must block").to_string();
        assert!(err.contains(&std::process::id().to_string()), "{err}");
        assert!(err.contains(lock.to_str().unwrap()), "{err}");
        assert!(lock.exists());
    }
}

#[cfg(test)]
mod mirror_e2e {
    use super::*;
    use crate::brain_sync::{wiki_mirror, BrainSync};
    use std::sync::Arc;
    use tempfile::{tempdir, TempDir};

    struct Fixture {
        scratch: TempDir,
        bare: PathBuf,
    }

    impl Fixture {
        async fn new() -> Self {
            let scratch = tempdir().unwrap();
            let bare = scratch.path().join("wiki.git");
            tokio::fs::create_dir_all(&bare).await.unwrap();
            run_git(&bare, &["init", "--quiet", "--bare", "--initial-branch", "master"]).await.unwrap();
            Fixture { scratch, bare }
        }

        fn cfg(wiki_pages: bool) -> SyncToml {
            SyncToml {
                remote: "https://github.com/x/y/wiki".into(),
                endpoint: None,
                region: None,
                cache_ttl_secs: 0,
                wiki_pages,
            }
        }

        /// A brain dir wired to the bare repo through its own clone.
        async fn client(&self, name: &str, wiki_pages: bool) -> (PathBuf, BrainSync) {
            let brain = self.scratch.path().join(format!("{name}-brain"));
            std::fs::create_dir_all(&brain).unwrap();
            let store = GithubWikiRemoteStore::for_clone_url(
                self.bare.to_string_lossy().into_owned(),
                self.scratch.path().join(format!("{name}-clone")),
            )
            .await
            .unwrap();
            (brain.clone(), BrainSync::new(brain, Self::cfg(wiki_pages), Arc::new(store)))
        }

        async fn show(&self, path: &str) -> Option<String> {
            let out = git_output(&self.bare, &["show", &format!("HEAD:{path}")]).await.unwrap();
            out.status.success().then(|| String::from_utf8(out.stdout).unwrap())
        }

        async fn commits(&self) -> usize {
            let out = git_output(&self.bare, &["rev-list", "--count", "HEAD"]).await.unwrap();
            if !out.status.success() {
                return 0;
            }
            String::from_utf8(out.stdout).unwrap().trim().parse().unwrap()
        }

        /// Land a commit straight on the remote, as a human editing the wiki would.
        async fn human_commit(&self, files: &[(&str, &str)]) {
            let dir = self.scratch.path().join("human");
            let url = self.bare.to_string_lossy().into_owned();
            if !dir.exists() {
                run_git(self.scratch.path(), &["clone", "--quiet", &url, "human"]).await.unwrap();
            }
            if self.commits().await > 0 {
                run_git(&dir, &["pull", "--quiet", "origin", "master"]).await.unwrap();
            }
            for (name, text) in files {
                std::fs::write(dir.join(name), text).unwrap();
            }
            run_git(&dir, &["add", "-A"]).await.unwrap();
            run_git(&dir, &["-c", "user.name=h", "-c", "user.email=h@x", "commit", "--quiet", "-m", "human edit"]).await.unwrap();
            run_git(&dir, &["push", "--quiet", "origin", "HEAD:master"]).await.unwrap();
        }
    }

    fn write(brain: &Path, rel: &str, text: &str) {
        let p = brain.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[tokio::test]
    async fn first_sync_publishes_pages_indexes_sidebar_home_and_marker() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "decisions/pick-x.md", "---\nname: pick-x\n---\n# Pick X\nbody\n");
        write(&brain, "repos/ninox.md", "# Ninox\n");
        crate::brain_rules::write_brain_rules(&brain, "Team only").unwrap();
        sync.sync().await.unwrap();

        assert!(fx.show("Decisions--pick-x.md").await.unwrap().contains("body"));
        assert!(fx.show("Index-Decisions.md").await.unwrap().contains("[Pick X](Decisions--pick-x)"));
        assert!(fx.show("Root--_rules.md").await.unwrap().contains("Team only"));
        let sidebar = fx.show("_Sidebar.md").await.unwrap();
        assert!(sidebar.starts_with("[Home](Home)") && sidebar.contains("- [Repos](Index-Repos) (1)"), "{sidebar}");
        assert!(fx.show("Home.md").await.unwrap().contains("Index-Decisions"));
        let marker: wiki_mirror::MirrorMarker = serde_json::from_str(&fx.show(wiki_mirror::MARKER_FILE).await.unwrap()).unwrap();
        assert!(marker.pages.contains(&"Index-Repos".to_string()));
    }

    #[tokio::test]
    async fn unchanged_resync_makes_no_commit_and_a_title_change_makes_one() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# Alpha\n");
        sync.sync().await.unwrap();
        let after_first = fx.commits().await;
        sync.sync().await.unwrap();
        sync.sync().await.unwrap();
        assert_eq!(fx.commits().await, after_first, "idle syncs must not commit");

        write(&brain, "repos/a.md", "# Renamed\n");
        sync.sync().await.unwrap();
        assert!(fx.commits().await > after_first);
        assert!(fx.show("Index-Repos.md").await.unwrap().contains("[Renamed](Repos--a)"));
    }

    #[tokio::test]
    async fn another_client_with_the_same_state_does_not_recommit() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (brain, a) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        a.sync().await.unwrap();
        let n = fx.commits().await;
        let (_b_brain, b) = fx.client("b", true).await;
        b.sync().await.unwrap();
        assert_eq!(fx.commits().await, n);
    }

    #[tokio::test]
    async fn human_sidebar_and_home_text_survive_and_the_block_is_replaced_in_place() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        fx.human_commit(&[("_Sidebar.md", "* [Intro](Home#intro)\n* see _rules.md\n"), ("Home.md", "# Our brain\n\nhand-written\n")]).await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        sync.sync().await.unwrap();

        let sidebar = fx.show("_Sidebar.md").await.unwrap();
        assert!(sidebar.starts_with("* [Intro](Home#intro)\n* see _rules.md"), "{sidebar}");
        assert_eq!(sidebar.matches(wiki_mirror::BLOCK_START).count(), 1);
        assert_eq!(fx.show("Home.md").await.unwrap(), "# Our brain\n\nhand-written\n", "existing Home is never touched");

        write(&brain, "decisions/d.md", "# D\n");
        sync.sync().await.unwrap();
        let sidebar = fx.show("_Sidebar.md").await.unwrap();
        assert_eq!(sidebar.matches(wiki_mirror::BLOCK_START).count(), 1);
        assert!(sidebar.contains("Index-Decisions") && sidebar.starts_with("* [Intro]"));
    }

    #[tokio::test]
    async fn deleted_entries_drop_their_page_and_a_removed_block_is_restored() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        write(&brain, "repos/b.md", "# B\n");
        sync.sync().await.unwrap();
        std::fs::remove_file(brain.join("repos/b.md")).unwrap();
        sync.sync().await.unwrap();
        assert!(fx.show("Repos--b.md").await.is_none());
        assert!(fx.show("Repos--a.md").await.is_some());

        fx.human_commit(&[("_Sidebar.md", "wiped by a human\n")]).await;
        sync.sync().await.unwrap();
        let sidebar = fx.show("_Sidebar.md").await.unwrap();
        assert!(sidebar.contains("wiped by a human") && sidebar.contains(wiki_mirror::BLOCK_START));
    }

    #[tokio::test]
    async fn pull_side_never_brings_generated_files_into_a_local_brain() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (alice, a) = fx.client("a", true).await;
        write(&alice, "repos/a.md", "# A\n");
        crate::brain_rules::write_brain_rules(&alice, "rules").unwrap();
        a.sync().await.unwrap();

        let (bob, b) = fx.client("b", true).await;
        b.sync().await.unwrap();
        b.pull_if_stale().await.unwrap();
        let mut files: Vec<String> = walk(&bob);
        files.retain(|f| !f.starts_with('.'));
        files.sort();
        assert_eq!(files, vec!["_rules.md".to_string(), "repos/a.md".to_string()], "only real entries");
        let idx = crate::BrainIndex::open(&bob).unwrap();
        assert_eq!(idx.rebuild(None).unwrap().indexed, 1);
    }

    #[tokio::test]
    async fn skipped_human_pages_are_never_adopted_by_a_later_republish() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        fx.human_commit(&[("Index-Repos.md", "my own page\n")]).await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        sync.sync().await.unwrap();
        write(&brain, "repos/b.md", "# B\n");
        sync.sync().await.unwrap();
        assert_eq!(fx.show("Index-Repos.md").await.unwrap(), "my own page\n");
        let marker: wiki_mirror::MirrorMarker = serde_json::from_str(&fx.show(wiki_mirror::MARKER_FILE).await.unwrap()).unwrap();
        assert!(!marker.pages.contains(&"Index-Repos".to_string()));

        std::fs::remove_file(brain.join("repos/a.md")).unwrap();
        std::fs::remove_file(brain.join("repos/b.md")).unwrap();
        sync.sync().await.unwrap();
        assert_eq!(fx.show("Index-Repos.md").await.unwrap(), "my own page\n", "not deleted when the name drops out");
    }

    #[tokio::test]
    async fn clearing_the_brain_clears_the_mirror_but_keeps_human_text() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        fx.human_commit(&[("_Sidebar.md", "* human link\n")]).await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        sync.sync().await.unwrap();
        assert!(fx.show("Repos--a.md").await.is_some());

        std::fs::remove_file(brain.join("repos/a.md")).unwrap();
        sync.sync().await.unwrap();
        assert!(fx.show("Repos--a.md").await.is_none() && fx.show("Index-Repos.md").await.is_none());
        let sidebar = fx.show("_Sidebar.md").await.unwrap();
        assert_eq!(sidebar.trim(), "* human link", "{sidebar}");
        let n = fx.commits().await;
        sync.sync().await.unwrap();
        assert_eq!(fx.commits().await, n, "no churn once cleared");

        write(&brain, "repos/b.md", "# B\n");
        sync.sync().await.unwrap();
        assert!(fx.show("Home.md").await.unwrap().contains("Index-Repos"), "ninox-created Home gets its index back");
        assert!(fx.show("_Sidebar.md").await.unwrap().contains("Index-Repos"));
    }

    #[tokio::test]
    async fn an_empty_never_mirrored_wiki_gets_no_generated_files() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (_brain, sync) = fx.client("a", true).await;
        sync.sync().await.unwrap();
        assert!(fx.show("_Sidebar.md").await.is_none() && fx.show("Home.md").await.is_none());
    }

    /// A copy of the real layout: a wiki that already holds synced entries
    /// (`entries/*.md@hash` + `manifest.json`) and a hand-written `_Sidebar.md`
    /// and `Home.md`, including CRLF, non-ASCII text and no trailing newline.
    #[tokio::test]
    async fn existing_real_layout_keeps_human_text_byte_for_byte_and_resyncs_without_commits() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (seed_brain, seed) = fx.client("seed", false).await;
        write(&seed_brain, "decisions/pick-x-2026-01-01.md", "---\nname: pick-x\n---\n# Pick X\nsee [[ninox]]\n");
        write(&seed_brain, "repos/ninox.md", "# Ninox\n");
        write(&seed_brain, "hazards/disk full.md", "no frontmatter\n");
        crate::brain_rules::write_brain_rules(&seed_brain, "Team only").unwrap();
        seed.sync().await.unwrap();
        let seeded = fx.commits().await;
        assert!(fx.show("manifest.json").await.is_some());
        assert!(fx.show("_Sidebar.md").await.is_none(), "seeding with the mirror off wrote nothing readable");

        let sidebar = "* [Overview](Home#overview)\r\n* [On-call runbook](Runbook) \u{2014} caf\u{e9}\r\n* mentions _rules.md";
        let home = "# Team brain\n\nHand-written intro \u{1F989}\n\n## Overview\nkeep me\n\n";
        fx.human_commit(&[("_Sidebar.md", sidebar), ("Home.md", home)]).await;
        let before_mirror = fx.commits().await;
        assert!(before_mirror > seeded);

        let (brain, sync) = fx.client("mirror", true).await;
        sync.sync().await.unwrap();

        let after = fx.show("_Sidebar.md").await.unwrap();
        assert!(after.starts_with(sidebar), "human sidebar bytes changed:\n{after:?}");
        assert_eq!(after[sidebar.len()..].matches(wiki_mirror::BLOCK_START).count(), 1);
        assert_eq!(fx.show("Home.md").await.unwrap(), home, "existing Home.md is byte-identical");
        for page in ["Decisions--pick-x-2026-01-01", "Repos--ninox", "Hazards--disk-full", "Root--_rules", "Index-Decisions", "Index-Hazards", "Index-Repos", "Index-Root"] {
            assert!(fx.show(&format!("{page}.md")).await.is_some(), "missing {page}");
        }
        assert!(after.contains("- [Decisions](Index-Decisions) (1)"), "{after}");
        assert!(fx.show("Index-Hazards.md").await.unwrap().contains("[disk full](Hazards--disk-full)"));
        assert!(fx.show("Decisions--pick-x-2026-01-01.md").await.unwrap().contains("see [ninox](Repos--ninox)"));
        let objects = git_output(&fx.bare, &["ls-tree", "-r", "--name-only", "HEAD"]).await.unwrap();
        let tree = String::from_utf8(objects.stdout).unwrap();
        assert!(tree.lines().any(|l| l.starts_with("entries/repos/ninox.md@")), "entry objects untouched:\n{tree}");
        assert_eq!(std::fs::read_dir(&brain).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("Index-")).count(), 0);

        let published = fx.commits().await;
        sync.sync().await.unwrap();
        sync.sync().await.unwrap();
        let (_other, other_sync) = fx.client("other", true).await;
        other_sync.sync().await.unwrap();
        assert_eq!(fx.commits().await, published, "idle syncs, from any client, make no commit");
        assert!(fx.show("_Sidebar.md").await.unwrap().starts_with(sidebar));
    }

    fn walk(dir: &Path) -> Vec<String> {
        fn go(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    go(root, &p, out)
                } else {
                    out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
                }
            }
        }
        let mut out = Vec::new();
        go(dir, dir, &mut out);
        out
    }

    #[tokio::test]
    async fn opt_out_and_the_wiki_side_disabled_marker_both_stop_publishing() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (brain, off) = fx.client("a", false).await;
        write(&brain, "repos/a.md", "# A\n");
        off.sync().await.unwrap();
        assert!(fx.show("_Sidebar.md").await.is_none() && fx.show("Index-Repos.md").await.is_none());

        fx.human_commit(&[(wiki_mirror::MARKER_FILE, "{\"disabled\": true}")]).await;
        let (brain2, on) = fx.client("b", true).await;
        write(&brain2, "repos/b.md", "# B\n");
        on.sync().await.unwrap();
        assert!(fx.show("_Sidebar.md").await.is_none(), "disabled marker wins over the local default");
    }

    #[tokio::test]
    async fn a_human_page_with_a_generated_name_is_not_overwritten() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        fx.human_commit(&[("Index-Repos.md", "my own page\n")]).await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        sync.sync().await.unwrap();
        assert_eq!(fx.show("Index-Repos.md").await.unwrap(), "my own page\n");
        assert!(fx.show("Repos--a.md").await.is_some());
    }

    #[tokio::test]
    async fn a_marker_with_path_like_names_deletes_nothing_outside_the_clone() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let victim = fx.scratch.path().join("victim.md");
        std::fs::write(&victim, "keep me\n").unwrap();
        let abs = fx.scratch.path().join("abs-victim");
        std::fs::write(abs.with_extension("md"), "keep me too\n").unwrap();
        let marker = serde_json::json!({
            "fingerprint": "old",
            "pages": ["../victim", abs.to_string_lossy(), "Index-Gone"],
        });
        fx.human_commit(&[(wiki_mirror::MARKER_FILE, &marker.to_string()), ("Index-Gone.md", "stale\n")]).await;
        let (brain, sync) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        sync.sync().await.unwrap();
        assert!(victim.exists(), "'..' marker name unlinked a file outside the clone");
        assert!(abs.with_extension("md").exists(), "absolute marker name unlinked a file outside the clone");
        assert!(fx.show("Index-Gone.md").await.is_none(), "well-formed stale pages are still removed");
    }

    #[tokio::test]
    async fn a_mirror_failure_never_fails_the_sync() {
        let _iso = crate::test_isolation::isolate();
        let fx = Fixture::new().await;
        let (brain, _unused) = fx.client("a", true).await;
        write(&brain, "repos/a.md", "# A\n");
        let store = GithubWikiRemoteStore::for_clone_url(
            fx.bare.to_string_lossy().into_owned(),
            fx.scratch.path().join("a-clone"),
        )
        .await
        .unwrap();
        struct FailMirror(GithubWikiRemoteStore);
        #[async_trait]
        impl RemoteStore for FailMirror {
            async fn get(&self, k: &str, i: Option<&str>) -> Result<GetResponse> {
                self.0.get(k, i).await
            }
            async fn put(&self, k: &str, b: Vec<u8>) -> Result<String> {
                self.0.put(k, b).await
            }
            async fn put_if_match(&self, k: &str, b: Vec<u8>, e: Option<&str>) -> Result<PutOutcome> {
                self.0.put_if_match(k, b, e).await
            }
            async fn mirror_is_current(&self, _: &str) -> Result<bool> {
                Ok(false)
            }
            async fn publish_mirror(&self, _: &Mirror) -> Result<()> {
                bail!("boom")
            }
        }
        let failing = BrainSync::new(brain.clone(), Fixture::cfg(true), Arc::new(FailMirror(store)));
        let report = failing.sync().await.expect("sync must succeed even when the mirror fails");
        assert_eq!(report.pushed, 1);
    }
}
