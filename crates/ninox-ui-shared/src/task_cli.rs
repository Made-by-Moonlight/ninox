//! `ninox task ...` and `ninox pool ...`: thin clients over the pool's HTTP
//! API (`ninox_core::pool::client`). They never open the store.

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use ninox_core::pool::{client::PoolClient, refs, NewChild, NewTask, Task, TaskState};
use ninox_core::store::PoolOrchestrator;
use std::path::{Path, PathBuf};

#[derive(Subcommand, Debug)]
pub enum TaskAction {
    /// Register a task in the pool (dedupes on --ref)
    Add {
        /// Task title; may be omitted for a `github:` --ref (fetched via `gh`)
        title: Option<String>,
        /// Source reference: `local:<plan>/<slug>` or `github:<org>/<repo>#<n>`
        #[arg(long = "ref")]
        reference: Option<String>,
        #[arg(long)]
        context: Option<String>,
        #[arg(long)]
        context_file: Option<PathBuf>,
        /// Acceptance criterion (repeatable)
        #[arg(long = "accept")]
        accept: Vec<String>,
        /// Task id this one waits for (repeatable)
        #[arg(long = "dep")]
        deps: Vec<String>,
        /// Repository the task works in (default: current directory)
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// List tasks
    List {
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one task
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Import a plan file: each `## ` section becomes a task
    Import {
        file: PathBuf,
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Plan name used in refs (default: the file stem)
        #[arg(long)]
        name: Option<String>,
    },
    /// Put a blocked task back in the pool
    Unblock { id: String },
    /// Worker: my work is committed on the task branch; hand it to evaluation
    Done {
        #[arg(long)]
        summary: Option<String>,
    },
    /// Worker: this task is too big; replace it with subtasks
    Split {
        /// `title | context | criterion; criterion | 0,1` (repeatable; the
        /// last field lists indices of earlier-listed children this one waits for)
        #[arg(long = "child", required = true)]
        children: Vec<String>,
    },
    /// Worker: I cannot proceed; needs a human or the orchestrator
    Block {
        #[arg(long)]
        reason: String,
    },
    /// Worker: give the task back to the pool
    Release {
        #[arg(long)]
        note: Option<String>,
    },
    /// Worker: renew my lease
    Heartbeat,
    /// Evaluator: pass or fail the task I was asked to check
    Verdict {
        #[arg(long, conflicts_with = "fail")]
        pass: bool,
        #[arg(long)]
        fail: bool,
        #[arg(long, default_value = "")]
        note: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum PoolAction {
    /// Make this orchestrator a pool-mode orchestrator for a repository
    Attach {
        #[arg(long)]
        repo: PathBuf,
        /// Local branch finished tasks merge into (never pushed)
        #[arg(long)]
        integration_branch: Option<String>,
        /// Branch the integration branch is cut from when missing
        #[arg(long)]
        base_branch: Option<String>,
        #[arg(long)]
        queue_cap: Option<u32>,
        /// Defaults to the calling orchestrator ($NINOX_ORCHESTRATOR_ID / $NINOX_SESSION)
        #[arg(long)]
        orchestrator: Option<String>,
    },
}

/// A parsed `--child` value.
pub fn parse_child(s: &str) -> Result<NewChild> {
    let parts: Vec<&str> = s.split('|').map(str::trim).collect();
    let title = parts.first().copied().unwrap_or("");
    if title.is_empty() {
        bail!("--child needs a title: 'title | context | criterion; criterion | 0,1'");
    }
    let acceptance = parts
        .get(2)
        .map(|a| a.split(';').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    let deps_on = match parts.get(3) {
        Some(d) if !d.is_empty() => d
            .split(',')
            .map(|i| i.trim().parse::<usize>().map_err(|_| anyhow!("bad dependency index '{i}' in --child")))
            .collect::<Result<_>>()?,
        _ => Vec::new(),
    };
    Ok(NewChild { title: title.into(), context: parts.get(1).copied().unwrap_or("").into(), acceptance, deps_on })
}

fn caller_session() -> Result<String> {
    std::env::var("NINOX_SESSION")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("this command runs inside a pool session ($NINOX_SESSION is not set)"))
}

/// The task the calling session holds, and the holder string its lease carries.
async fn my_task(client: &PoolClient, session: &str) -> Result<(Task, String)> {
    for state in [TaskState::Working, TaskState::Evaluating] {
        for t in client.list_tasks(Some(state)).await? {
            if let Some(holder) = t.lease_holder.clone() {
                if holder.split_once(':').is_some_and(|(_, s)| s == session) {
                    return Ok((t, holder));
                }
            }
        }
    }
    bail!("session {session} holds no pool task")
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().context("running git")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `ninox task done` precondition: the work is committed and on top of the integration branch.
pub fn check_ready_for_evaluation(dir: &Path, integration_branch: &str) -> Result<()> {
    // Ninox seeds its own `.claude/` settings and skills in the worktree; they are not the task's work.
    let dirty: Vec<String> = git(dir, &["status", "--porcelain"])?
        .lines()
        .filter(|l| !l.get(3..).unwrap_or("").starts_with(".claude/"))
        .map(str::to_string)
        .collect();
    if !dirty.is_empty() {
        bail!("uncommitted changes ({}): commit your work on the task branch before `ninox task done`", dirty.join("; "));
    }
    let ahead: u32 = git(dir, &["rev-list", "--count", &format!("{integration_branch}..HEAD")])?.parse().unwrap_or(0);
    if ahead == 0 {
        bail!("no commits ahead of {integration_branch}: commit your work before `ninox task done`");
    }
    Ok(())
}

pub fn format_task_line(t: &Task) -> String {
    let flag = if t.stalled { " [stalled]" } else { "" };
    format!(
        "{:<11} {:<20} {}{}{}",
        t.id,
        t.state.as_str(),
        t.title,
        t.owner.as_deref().map(|o| format!("  (owner {o})")).unwrap_or_default(),
        flag,
    )
}

fn format_task(t: &Task) -> String {
    let mut s = format!("{}\nid:       {}\nstate:    {}\nattempt:  {}\nrepo:     {}\n", t.title, t.id, t.state.as_str(), t.attempt, t.repo);
    if let Some(r) = &t.ref_ {
        s += &format!("ref:      {r}\n");
    }
    if !t.deps.is_empty() {
        s += &format!("deps:     {}\n", t.deps.join(", "));
    }
    if let Some(p) = &t.parent {
        s += &format!("parent:   {p} (depth {})\n", t.split_depth);
    }
    if let Some(n) = &t.note {
        s += &format!("note:     {n}\n");
    }
    if !t.acceptance.is_empty() {
        s += "acceptance:\n";
        for a in &t.acceptance {
            s += &format!("  - {a}\n");
        }
    }
    if !t.context.is_empty() {
        s += &format!("\n{}\n", t.context);
    }
    s
}

/// Hands the calling worker's task to evaluation after checking its work is committed.
pub async fn finish_worker(client: &PoolClient, session: &str, dir: &Path, summary: Option<&str>) -> Result<String> {
    let (task, holder) = my_task(client, session).await?;
    if holder.starts_with("eval:") {
        bail!("you are the Evaluator for {}: give your verdict with `ninox task verdict --pass|--fail`", task.id);
    }
    let integration = client
        .orchestrators()
        .await?
        .into_iter()
        .find(|o| Some(o.orchestrator_id.as_str()) == task.owner.as_deref())
        .map(|o| o.integration_branch)
        .ok_or_else(|| anyhow!("task {} has no pool orchestrator", task.id))?;
    check_ready_for_evaluation(dir, &integration)?;
    let t = client.transition(&task.id, &holder, TaskState::Evaluating, summary).await?;
    Ok(format!("{} handed to evaluation; this session will be ended", t.id))
}

/// `ninox complete` inside a pool session means `ninox task done`. `Ok(None)`
/// when the session holds no pool task (the normal completion path applies).
pub async fn pool_complete(client: &PoolClient, session: &str, dir: &Path, summary: &str) -> Result<Option<String>> {
    if !ninox_core::pool::is_pool_session_id(session) {
        return Ok(None);
    }
    match my_task(client, session).await {
        Ok(_) => finish_worker(client, session, dir, Some(summary)).await.map(Some),
        Err(_) => Ok(None),
    }
}

pub async fn run_task(action: TaskAction, port: u16) -> Result<String> {
    let client = PoolClient::local(port);
    match action {
        TaskAction::Add { title, reference, context, context_file, accept, deps, repo } => {
            let context = match (context, context_file) {
                (Some(c), _) => c,
                (None, Some(f)) => std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?,
                (None, None) => String::new(),
            };
            let mut new = NewTask {
                ref_: reference,
                title: title.unwrap_or_default(),
                context,
                acceptance: accept,
                deps,
                repo: absolute(repo)?,
                ..Default::default()
            };
            refs::resolve_into(&mut new, &refs::GithubIssueResolver)?;
            if new.title.trim().is_empty() {
                bail!("a title is required (or a github: --ref to fetch one)");
            }
            let t = client.add_task(&new).await?;
            Ok(format!("{} {}  {}", t.id, t.state.as_str(), t.title))
        }
        TaskAction::List { state, json } => {
            let state = state
                .as_deref()
                .map(|s| TaskState::parse(s).ok_or_else(|| anyhow!("unknown state '{s}'")))
                .transpose()?;
            let tasks = client.list_tasks(state).await?;
            if json {
                return Ok(serde_json::to_string_pretty(&tasks)?);
            }
            if tasks.is_empty() {
                return Ok("no tasks".into());
            }
            Ok(tasks.iter().map(format_task_line).collect::<Vec<_>>().join("\n"))
        }
        TaskAction::Show { id, json } => {
            let t = client.get_task(&id).await?;
            if json { Ok(serde_json::to_string_pretty(&t)?) } else { Ok(format_task(&t)) }
        }
        TaskAction::Import { file, repo, name } => {
            let md = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let name = name.unwrap_or_else(|| file.file_stem().and_then(|s| s.to_str()).unwrap_or("plan").to_string());
            let r = client.import_plan(&name, &absolute(repo)?, &md).await?;
            let mut out = format!("imported {}: {} created, {} already known", name, r.created.len(), r.existing.len());
            for t in r.created.iter().chain(r.existing.iter()) {
                out += &format!("\n{}", format_task_line(t));
            }
            Ok(out)
        }
        TaskAction::Unblock { id } => {
            let t = client.transition(&id, "user:cli", TaskState::Ready, Some("unblocked")).await?;
            Ok(format!("{} is {}", t.id, t.state.as_str()))
        }
        TaskAction::Done { summary } => {
            finish_worker(&client, &caller_session()?, &std::env::current_dir()?, summary.as_deref()).await
        }
        TaskAction::Split { children } => {
            let session = caller_session()?;
            let (task, holder) = my_task(&client, &session).await?;
            let kids: Vec<NewChild> = children.iter().map(|c| parse_child(c)).collect::<Result<_>>()?;
            let made = client.split(&task.id, &holder, &kids).await?;
            Ok(format!("{} split into {} subtasks; this session will be ended", task.id, made.len()))
        }
        TaskAction::Block { reason } => {
            let (task, holder) = my_task(&client, &caller_session()?).await?;
            let t = client.transition(&task.id, &holder, TaskState::Blocked, Some(&reason)).await?;
            Ok(format!("{} blocked: {reason}", t.id))
        }
        TaskAction::Release { note } => {
            let (task, holder) = my_task(&client, &caller_session()?).await?;
            let t = client.release(&task.id, &holder, note.as_deref()).await?;
            Ok(format!("{} released to the pool", t.id))
        }
        TaskAction::Heartbeat => {
            let (task, holder) = my_task(&client, &caller_session()?).await?;
            client.heartbeat(&task.id, &holder).await?;
            Ok(format!("lease on {} renewed", task.id))
        }
        TaskAction::Verdict { pass, fail, note } => {
            if pass == fail {
                bail!("give exactly one of --pass or --fail");
            }
            let (task, holder) = my_task(&client, &caller_session()?).await?;
            let t = client.verdict(&task.id, &holder, pass, &note).await?;
            Ok(format!("{} -> {}", t.id, t.state.as_str()))
        }
    }
}

pub async fn run_pool(action: PoolAction, port: u16) -> Result<String> {
    match action {
        PoolAction::Attach { repo, integration_branch, base_branch, queue_cap, orchestrator } => {
            let id = orchestrator
                .or_else(|| std::env::var("NINOX_ORCHESTRATOR_ID").ok().filter(|s| !s.is_empty()))
                .or_else(|| std::env::var("NINOX_SESSION").ok().filter(|s| !s.is_empty()))
                .ok_or_else(|| anyhow!("run this from an orchestrator session or pass --orchestrator"))?;
            let repo = absolute(Some(repo))?;
            let o = PoolOrchestrator {
                orchestrator_id: id,
                repo,
                integration_branch: integration_branch.unwrap_or_default(),
                base_branch: base_branch.unwrap_or_default(),
                queue_cap: queue_cap.unwrap_or(0),
            };
            let o = PoolClient::local(port).register_orchestrator(&o).await?;
            Ok(format!(
                "{} is a pool orchestrator for {} (integration branch {}, queue cap {})",
                o.orchestrator_id, o.repo, o.integration_branch, o.queue_cap
            ))
        }
    }
}

fn absolute(p: Option<PathBuf>) -> Result<String> {
    let p = match p {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    let p = if p.is_absolute() { p } else { std::env::current_dir()?.join(p) };
    Ok(p.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_flag_parses_all_fields() {
        let c = parse_child("Write parser | handle commas | compiles; has tests | 0, 1").unwrap();
        assert_eq!(c.title, "Write parser");
        assert_eq!(c.context, "handle commas");
        assert_eq!(c.acceptance, ["compiles", "has tests"]);
        assert_eq!(c.deps_on, [0, 1]);
        let bare = parse_child("Just a title").unwrap();
        assert_eq!((bare.context.as_str(), bare.acceptance.len(), bare.deps_on.len()), ("", 0, 0));
        assert!(parse_child(" | ctx").is_err());
        assert!(parse_child("t | c | a | x").is_err());
    }

    fn repo_with_branch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().to_path_buf();
        for args in [
            vec!["init", "-q", "-b", "integ"],
            vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base"],
            vec!["checkout", "-q", "-b", "pool/t-1"],
        ] {
            git(&p, &args).unwrap();
        }
        (dir, p)
    }

    #[test]
    fn done_requires_commits_ahead_and_a_clean_tree() {
        let (_d, p) = repo_with_branch();
        let err = check_ready_for_evaluation(&p, "integ").unwrap_err().to_string();
        assert!(err.contains("no commits ahead"), "{err}");
        std::fs::write(p.join("a.txt"), "x").unwrap();
        let err = check_ready_for_evaluation(&p, "integ").unwrap_err().to_string();
        assert!(err.contains("uncommitted"), "{err}");
        git(&p, &["add", "."]).unwrap();
        git(&p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "work"]).unwrap();
        check_ready_for_evaluation(&p, "integ").unwrap();
    }

    async fn loopback() -> (ninox_core::test_isolation::Isolation, std::sync::Arc<ninox_core::events::Engine>, PoolClient) {
        let iso = ninox_core::test_isolation::isolate();
        let engine = ninox_core::events::Engine::new(std::sync::Arc::new(ninox_core::Store::open(Path::new(":memory:")).unwrap()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().nest("/api/v1/pool", ninox_server::routes::pool::pool_router(engine.clone()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (iso, engine, PoolClient::local(port))
    }

    /// A task `working` under `session:<sid>`, owned by orchestrator "o" whose integration branch is `integ`.
    fn working_task(engine: &ninox_core::events::Engine, repo: &Path, sid: &str) -> String {
        use ninox_core::store::{ClaimKind, PoolOrchestrator};
        let s = &engine.store;
        s.pool_register_orchestrator(&PoolOrchestrator {
            orchestrator_id: "o".into(), repo: repo.to_string_lossy().into(), integration_branch: "integ".into(),
            base_branch: "integ".into(), queue_cap: 3,
        }).unwrap();
        let (t, _) = s.pool_add_task(&NewTask { title: "t".into(), repo: repo.to_string_lossy().into(), ..Default::default() }, 1).unwrap();
        s.pool_claim("orch:o", &ClaimKind::TopLevel { owner: "o".into(), repo: repo.to_string_lossy().into() }, 1, 2, 120_000).unwrap();
        s.pool_claim(&format!("session:{sid}"), &ClaimKind::Subtask { task_id: t.id.clone() }, 1, 3, 120_000).unwrap();
        t.id
    }

    #[tokio::test]
    async fn complete_in_a_pool_session_maps_to_task_done_without_the_normal_bookkeeping() {
        let (_iso, engine, client) = loopback().await;
        let (_d, p) = repo_with_branch();
        let sid = "pool-t-1a2b3c4d-a0-ff00";
        let id = working_task(&engine, &p, sid);
        // no commits yet: refused, task untouched
        let err = pool_complete(&client, sid, &p, "done").await.unwrap_err().to_string();
        assert!(err.contains("no commits ahead"), "{err}");
        assert_eq!(engine.store.pool_get_task(&id).unwrap().unwrap().state, TaskState::Working);
        std::fs::write(p.join("a.txt"), "x").unwrap();
        std::fs::create_dir_all(p.join(".claude")).unwrap();
        std::fs::write(p.join(".claude/settings.local.json"), "{}").unwrap();
        git(&p, &["add", "a.txt"]).unwrap();
        git(&p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "work"]).unwrap();
        let msg = pool_complete(&client, sid, &p, "did it").await.unwrap().expect("handled as task done");
        assert!(msg.contains("handed to evaluation"));
        let t = engine.store.pool_get_task(&id).unwrap().unwrap();
        assert_eq!((t.state, t.note.as_deref()), (TaskState::Evaluating, Some("did it")));
        assert!(engine.store.get_session(sid).unwrap().is_none(), "no session row written: no completion outcome recorded");
    }

    #[tokio::test]
    async fn complete_outside_the_pool_falls_through_to_the_normal_path() {
        let (_iso, _engine, client) = loopback().await;
        let (_d, p) = repo_with_branch();
        assert_eq!(pool_complete(&client, "worker-1", &p, "x").await.unwrap(), None);
        assert_eq!(pool_complete(&client, "pool-t-1a2b3c4d-a0-ff00", &p, "x").await.unwrap(), None, "pool-named but holds no task");
    }

    #[tokio::test]
    async fn an_evaluator_cannot_use_done_or_complete() {
        use ninox_core::pool::TaskState;
        let (_iso, engine, client) = loopback().await;
        let (_d, p) = repo_with_branch();
        let id = working_task(&engine, &p, "pool-t-1a2b3c4d-a0-ff00");
        engine.store.pool_transition(&id, None, TaskState::Evaluating, None, 5, 3).unwrap();
        let ev = "pool-t-1a2b3c4d-eval-a0-ee00";
        engine.store.pool_assign_evaluator(&id, ev, 6, 120_000).unwrap();
        let err = finish_worker(&client, ev, &p, None).await.unwrap_err().to_string();
        assert!(err.contains("Evaluator") && err.contains("verdict"), "{err}");
    }

    #[test]
    fn clap_parses_task_and_pool_commands() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(subcommand)]
            a: TaskAction,
        }
        let t = T::try_parse_from(["x", "add", "Do it", "--ref", "local:p/a", "--accept", "works", "--dep", "t-1"]).unwrap();
        assert!(matches!(t.a, TaskAction::Add { ref title, ref deps, .. } if title.as_deref() == Some("Do it") && deps == &["t-1"]));
        assert!(T::try_parse_from(["x", "verdict", "--pass", "--fail"]).is_err());
        assert!(T::try_parse_from(["x", "split"]).is_err());
        assert!(T::try_parse_from(["x", "list", "--state", "ready", "--json"]).is_ok());
    }
}
