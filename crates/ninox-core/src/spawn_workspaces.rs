//! Workspace folders the spawn dialogs offer: the `[spawn]` presets plus the
//! folders recent sessions ran in. Shared by the desktop and terminal apps so
//! both list the same choices in the same order.
//!
//! Every folder offered passes [`custom_workspace::resolve`], so a choice can
//! never be one the spawn itself would reject.

use std::path::{Path, PathBuf};

use crate::config::{AppConfig, SpawnConfig};
use crate::custom_workspace;
use crate::types::Session;

/// How many recent folders a dialog shows after the presets.
pub const RECENT_LIMIT: usize = 5;

/// What a spawn dialog offers, every path already validated and unique.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnChoices {
    /// Presets in config order, as `~`-compacted paths.
    pub presets: Vec<String>,
    /// Most-recent-first folders not already a preset.
    pub recents: Vec<String>,
    /// The preset to prefill for a standalone session.
    pub default: Option<String>,
    /// Config entries that were dropped, each with the reason.
    pub issues: Vec<String>,
}

/// `path` with the home directory written as `~`.
pub fn compact_home(path: &Path) -> String {
    let home = dirs::home_dir().and_then(|h| h.canonicalize().ok());
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// The repository folder a worker worktree (`<repo>/.claude/worktrees/<id>`)
/// belongs to; any other path comes back unchanged.
pub fn repo_of_worktree(path: &Path) -> PathBuf {
    let comps: Vec<_> = path.components().collect();
    let hit = comps.windows(3).position(|w| {
        w[0].as_os_str() == ".claude" && w[1].as_os_str() == "worktrees"
    });
    match hit {
        Some(i) if i > 0 => comps[..i].iter().collect(),
        _ => path.to_path_buf(),
    }
}

fn resolve_entry(input: &str, orchestrator_root: &Path) -> anyhow::Result<PathBuf> {
    let input = input.trim();
    anyhow::ensure!(!input.is_empty(), "enter a folder");
    custom_workspace::resolve(input, orchestrator_root)
}

impl SpawnConfig {
    /// Adds a preset after validating it. Returns the stored form.
    pub fn add_workspace(&mut self, input: &str, orchestrator_root: &Path) -> anyhow::Result<String> {
        let dir = resolve_entry(input, orchestrator_root)?;
        let stored = compact_home(&dir);
        let taken = self
            .workspaces
            .iter()
            .any(|w| resolve_entry(w, orchestrator_root).is_ok_and(|d| d == dir));
        anyhow::ensure!(!taken, "{stored} is already a preset");
        self.workspaces.push(stored.clone());
        Ok(stored)
    }

    /// Removes a preset (matched as written); drops the default with it.
    pub fn remove_workspace(&mut self, stored: &str) {
        self.workspaces.retain(|w| w != stored);
        if self.default_workspace.as_deref() == Some(stored) {
            self.default_workspace = None;
        }
    }

    /// Makes `stored` the default, or clears it with `None`. It must already
    /// be a preset.
    pub fn set_default_workspace(&mut self, stored: Option<&str>) -> anyhow::Result<()> {
        if let Some(s) = stored {
            anyhow::ensure!(self.workspaces.iter().any(|w| w == s), "{s} is not a preset");
        }
        self.default_workspace = stored.map(str::to_string);
        Ok(())
    }
}

/// Presets plus up to `limit` recent folders from `sessions`.
///
/// Recent folders come from each session's recorded workspace, newest
/// session first. A worker worktree counts as the repository it was cut
/// from, and a folder that is gone, too broad, or inside ninox's own
/// orchestrator root is skipped.
pub fn choices<'a>(
    config: &AppConfig,
    sessions: impl IntoIterator<Item = &'a Session>,
    limit: usize,
) -> SpawnChoices {
    let root_cell = std::cell::OnceCell::new();
    let root = || root_cell.get_or_init(|| config.resolved_orchestrator_root()).clone();
    let mut out = SpawnChoices::default();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut default_dir = None;

    let default_entry = config.spawn.default_workspace.as_deref();
    for entry in &config.spawn.workspaces {
        match resolve_entry(entry, &root()) {
            Ok(dir) if seen.contains(&dir) => out.issues.push(format!("{entry}: listed twice")),
            Ok(dir) => {
                if default_entry == Some(entry.as_str()) {
                    default_dir = Some(compact_home(&dir));
                }
                out.presets.push(compact_home(&dir));
                seen.push(dir);
            }
            Err(e) => out.issues.push(format!("{entry}: {e}")),
        }
    }
    out.default = default_dir;
    if let Some(d) = default_entry {
        if out.default.is_none() && config.spawn.workspaces.iter().any(|w| w == d) {
            // Entry exists but was dropped above; its issue already says why.
        } else if out.default.is_none() {
            out.issues.push(format!("default {d}: not one of the presets"));
        }
    }

    let mut ordered: Vec<&Session> = sessions.into_iter().collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    for s in ordered {
        if out.recents.len() >= limit {
            break;
        }
        let Some(path) = s.workspace_path.as_deref() else { continue };
        let repo = repo_of_worktree(Path::new(path));
        let Ok(dir) = custom_workspace::resolve(&repo.to_string_lossy(), &root()) else { continue };
        if seen.contains(&dir) {
            continue;
        }
        out.recents.push(compact_home(&dir));
        seen.push(dir);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_isolation::isolate;
    use tempfile::TempDir;

    fn dir(parent: &Path, name: &str) -> PathBuf {
        let d = parent.join(name);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn session(started_at: i64, workspace: Option<&Path>) -> Session {
        serde_json::from_value(serde_json::json!({
            "id": format!("s{started_at}"), "orchestrator_id": null, "name": "n", "repo": "",
            "status": "terminated", "agent_type": "claude-code", "cost_usd": 0.0,
            "started_at": started_at, "pr_number": null, "pr_id": null,
            "workspace_path": workspace.map(|p| p.to_string_lossy().into_owned()), "pid": null,
        }))
        .unwrap()
    }

    fn cfg(tmp: &TempDir) -> AppConfig {
        AppConfig { orchestrator_root: Some(tmp.path().join("orch")), ..AppConfig::default() }
    }

    #[test]
    fn repo_of_worktree_strips_the_worktree_suffix() {
        assert_eq!(
            repo_of_worktree(Path::new("/w/repo/.claude/worktrees/feat-x")),
            PathBuf::from("/w/repo")
        );
        assert_eq!(
            repo_of_worktree(Path::new("/w/repo/.claude/worktrees/feat-x/crates/a")),
            PathBuf::from("/w/repo")
        );
        assert_eq!(repo_of_worktree(Path::new("/w/repo")), PathBuf::from("/w/repo"));
    }

    #[test]
    fn add_validates_dedupes_and_remove_clears_the_default() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("orch");
        let a = dir(tmp.path(), "a");
        let mut sc = SpawnConfig::default();

        assert!(sc.add_workspace("  ", &root).is_err());
        assert!(sc.add_workspace(tmp.path().join("missing").to_str().unwrap(), &root).is_err());
        let stored = sc.add_workspace(a.to_str().unwrap(), &root).unwrap();
        assert!(sc.add_workspace(a.to_str().unwrap(), &root).unwrap_err().to_string().contains("already"));
        assert!(sc.set_default_workspace(Some("/nope")).is_err());
        sc.set_default_workspace(Some(&stored)).unwrap();
        assert_eq!(sc.default_workspace.as_deref(), Some(stored.as_str()));

        sc.remove_workspace(&stored);
        assert!(sc.workspaces.is_empty());
        assert_eq!(sc.default_workspace, None);
    }

    #[test]
    fn add_refuses_a_folder_inside_the_orchestrator_root() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let root = dir(tmp.path(), "orch");
        let inside = dir(&root, "x");
        assert!(SpawnConfig::default().add_workspace(inside.to_str().unwrap(), &root).is_err());
    }

    #[test]
    fn choices_keep_preset_order_and_flag_the_default() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let (a, b) = (dir(tmp.path(), "a"), dir(tmp.path(), "b"));
        let mut c = cfg(&tmp);
        c.spawn.workspaces = vec![b.display().to_string(), a.display().to_string()];
        c.spawn.default_workspace = Some(a.display().to_string());
        let got = choices(&c, [], RECENT_LIMIT);
        assert_eq!(got.presets, vec![compact_home(&b), compact_home(&a)]);
        assert_eq!(got.default, Some(compact_home(&a)));
        assert!(got.issues.is_empty());
    }

    #[test]
    fn choices_drop_missing_and_duplicate_presets_with_a_reason() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let a = dir(tmp.path(), "a");
        let gone = tmp.path().join("gone");
        let mut c = cfg(&tmp);
        c.spawn.workspaces = vec![a.display().to_string(), a.display().to_string(), gone.display().to_string()];
        c.spawn.default_workspace = Some(gone.display().to_string());
        let got = choices(&c, [], RECENT_LIMIT);
        assert_eq!(got.presets, vec![compact_home(&a)]);
        assert_eq!(got.default, None);
        assert_eq!(got.issues.len(), 2);
        assert!(got.issues[0].contains("twice"));
        assert!(got.issues[1].contains("does not exist"));
    }

    #[test]
    fn a_default_that_is_not_a_preset_is_reported_and_ignored() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let (a, b) = (dir(tmp.path(), "a"), dir(tmp.path(), "b"));
        let mut c = cfg(&tmp);
        c.spawn.workspaces = vec![a.display().to_string()];
        c.spawn.default_workspace = Some(b.display().to_string());
        let got = choices(&c, [], RECENT_LIMIT);
        assert_eq!(got.default, None);
        assert!(got.issues[0].contains("not one of the presets"));
    }

    #[test]
    fn recents_are_newest_first_deduped_and_exclude_presets() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let (p, a, b) = (dir(tmp.path(), "p"), dir(tmp.path(), "a"), dir(tmp.path(), "b"));
        let mut c = cfg(&tmp);
        c.spawn.workspaces = vec![p.display().to_string()];
        let sessions = [
            session(1, Some(&a)),
            session(5, Some(&b)),
            session(3, Some(&a)),
            session(9, Some(&p)),
            session(7, None),
        ];
        let got = choices(&c, &sessions, RECENT_LIMIT);
        assert_eq!(got.recents, vec![compact_home(&b), compact_home(&a)]);
    }

    #[test]
    fn recents_collapse_worker_worktrees_into_their_repo() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let repo = dir(tmp.path(), "repo");
        let wt1 = dir(&repo.join(".claude/worktrees"), "feat-1");
        let wt2 = dir(&repo.join(".claude/worktrees"), "feat-2");
        let sessions = [session(1, Some(&wt1)), session(2, Some(&wt2)), session(3, Some(&repo))];
        let got = choices(&cfg(&tmp), &sessions, RECENT_LIMIT);
        assert_eq!(got.recents, vec![compact_home(&repo)]);
    }

    #[test]
    fn recents_skip_missing_orchestrator_root_and_honour_the_limit() {
        let _iso = isolate();
        let tmp = TempDir::new().unwrap();
        let c = cfg(&tmp);
        let inside = dir(&tmp.path().join("orch"), "o1");
        let gone = tmp.path().join("gone");
        let dirs_: Vec<PathBuf> = (0..4).map(|i| dir(tmp.path(), &format!("d{i}"))).collect();
        let mut sessions = vec![session(100, Some(&inside)), session(99, Some(&gone))];
        sessions.extend(dirs_.iter().enumerate().map(|(i, d)| session(i as i64, Some(d))));
        let got = choices(&c, &sessions, 3);
        assert_eq!(got.recents, vec![compact_home(&dirs_[3]), compact_home(&dirs_[2]), compact_home(&dirs_[1])]);
    }

    #[test]
    fn spawn_table_round_trips_and_is_omitted_when_empty() {
        let mut c = AppConfig::default();
        assert!(!toml::to_string(&c).unwrap().contains("[spawn]"));
        c.spawn.workspaces = vec!["~/proj/a".into()];
        c.spawn.default_workspace = Some("~/proj/a".into());
        let text = toml::to_string(&c).unwrap();
        let back: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.spawn, c.spawn);
        let parsed: AppConfig = toml::from_str("[spawn]\nworkspaces = [\"~/x\"]\n").unwrap();
        assert_eq!(parsed.spawn.default_workspace, None);
    }
}
