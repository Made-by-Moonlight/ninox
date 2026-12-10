//! `ninox grant …`: anchored grants.
//!
//! Every subcommand here short-circuits in `cli::dispatch` before the tmux and
//! shim setup: the hook ones run on each prompt or tool call, and the
//! orchestrator-facing ones only need the store.

use clap::Subcommand;
use ninox_core::store::Store;
use std::path::PathBuf;

#[derive(Subcommand)]
pub(crate) enum GrantAction {
    /// Forward the user's own approval, quoted verbatim from what they typed
    /// to this orchestrator, to its workers. Orchestrators only. One forward
    /// spends the prompt it quotes: name every worker in `--to a,b,c`.
    Forward {
        /// The workers (or a sub-orchestrator's workers) receiving the grant,
        /// comma-separated.
        #[arg(long, value_delimiter = ',', required = true)]
        to: Vec<String>,
        /// Whole sentences the user typed (at least 3 words, or their whole
        /// prompt), checked against this orchestrator's Claude Code transcript.
        #[arg(long)]
        quote: String,
        /// A permission rule the worker may run without prompting, e.g.
        /// 'Bash(git push origin *)'. Repeatable, at most 5.
        #[arg(long = "allow")]
        allow: Vec<String>,
        /// Your own explanation, shown to the worker labelled as yours.
        #[arg(long)]
        note: Option<String>,
        /// How long the grant lasts, e.g. 90s, 30m, 2h, 1d (default 24h).
        #[arg(long = "for")]
        duration: Option<String>,
    },
    /// UserPromptSubmit hook for workers: shows the worker the grants ninox
    /// holds for it, straight from the grants table. Invoked by Claude
    /// Code's own hooks, not intended for direct use.
    DrainPrompt,
    /// End grants you forwarded, at once: they stop being shown to the worker
    /// and stop auto-allowing. Orchestrators only; only your own grants.
    Revoke {
        /// Grant ids, as printed by `grant forward`.
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// PreToolUse hook for workers: allows a tool call a live grant's
    /// `--allow` pattern matches exactly, and prints nothing otherwise (Claude
    /// Code then asks as usual). Never denies. Invoked by Claude Code's own
    /// hooks, not intended for direct use.
    PreToolUse,
    /// Removed hook; kept as a silent no-op because an exit status other
    /// than 0 from a PermissionRequest hook would deny the permission.
    #[command(hide = true)]
    PermissionRequest,
    /// Activates grants whose `--allow` patterns were outside ninox's safe
    /// list, once the user has approved this exact command in Claude Code's
    /// own dialog. Run it, let the user approve, then run it once more.
    /// Orchestrators only; only your own grants.
    Confirm {
        /// The set id `grant forward` printed.
        set_id: String,
    },
    /// Whether `<tag>` is the tag ninox gave grant `<grant-id>` for you.
    Verify {
        grant_id: String,
        tag: String,
    },
    /// Removed hook. Orchestrators started by an earlier build still run it
    /// on every prompt until restarted, and an unknown subcommand would exit
    /// non-zero and block the prompt, so it stays as a silent no-op.
    #[command(hide = true)]
    RecordPrompt,
}

pub(crate) async fn run(action: GrantAction, db_path: PathBuf) -> anyhow::Result<()> {
    match action {
        GrantAction::RecordPrompt => {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            Ok(())
        }
        GrantAction::Revoke { ids } => revoke(db_path, &ids).await,
        GrantAction::PreToolUse => {
            pre_tool_use(db_path);
            Ok(())
        }
        GrantAction::PermissionRequest => {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            Ok(())
        }
        GrantAction::Confirm { set_id } => confirm(db_path, &set_id).await,
        GrantAction::Verify { grant_id, tag } => verify(db_path, &grant_id, &tag),
        GrantAction::DrainPrompt => {
            drain_prompt(db_path);
            Ok(())
        }
        GrantAction::Forward { to, quote, allow, note, duration } => {
            forward(db_path, &to, &quote, &allow, note.as_deref(), duration.as_deref()).await
        }
    }
}

async fn authorized_orchestrator(store: &Store, what: &str) -> anyhow::Result<String> {
    let pane = ninox_core::runtime::current_private_pane_identity().await?;
    ninox_core::orchestrator_auth::authorize_orchestrator(
        store,
        std::env::var("NINOX_ORCHESTRATOR_ID").ok().as_deref(),
        std::env::var("NINOX_CALLER_TYPE").ok().as_deref(),
        pane.as_ref(),
    )
    .map_err(|e| anyhow::anyhow!("not authorized to run `ninox grant {what}`: {e}"))
}

async fn revoke(db_path: PathBuf, ids: &[String]) -> anyhow::Result<()> {
    let store = Store::open(&db_path)?;
    let orchestrator = authorized_orchestrator(&store, "revoke").await?;
    for id in ids {
        match ninox_core::grants::revoke_grant(&store, &orchestrator, id) {
            Ok(true) => println!("grant {id} revoked"),
            Ok(false) => println!("grant {id} had already ended"),
            Err(e) => eprintln!("grant {id}: {e:#}"),
        }
    }
    Ok(())
}

async fn forward(
    db_path: PathBuf, to: &[String], quote: &str, allow: &[String], note: Option<&str>,
    duration: Option<&str>,
) -> anyhow::Result<()> {
    use ninox_core::grants::{audit_line, create_grants, parse_lifetime, ForwardRequest, DEFAULT_GRANT_SECS};
    let store = Store::open(&db_path)?;
    let orchestrator = authorized_orchestrator(&store, "forward").await?;

    let caller = store.get_session(&orchestrator)?;
    anyhow::ensure!(
        caller.as_ref().is_some_and(|s| s.agent_type == ninox_core::grants::ANCHOR_HARNESS),
        "this orchestrator's harness has no UserPromptSubmit hook, so nothing it receives can be anchored \
         to the user's words; grants are only available to {} orchestrators",
        ninox_core::grants::ANCHOR_HARNESS
    );
    let default_secs = if allow.is_empty() { DEFAULT_GRANT_SECS } else { ninox_core::grants::DEFAULT_ALLOW_GRANT_SECS };
    let lifetime_secs = duration.map(parse_lifetime).transpose()?.unwrap_or(default_secs);
    let now = ninox_core::prompt_anchor::now_secs();
    let transcript = ninox_core::transcript_anchor::orchestrator_transcript_real(&store, &orchestrator)?;
    let grants = create_grants(
        &store, &orchestrator, &ForwardRequest { to, quote, allow, note, lifetime_secs }, &transcript, now,
    )?;
    let awaiting = grants.first().is_some_and(|g| g.state == ninox_core::store::GrantState::AwaitingConfirm);

    // The grant itself is rendered from the table by the worker's own hooks;
    // this only gives an idle worker a prompt so those hooks run.
    let prompt = store
        .get_user_prompt(&grants[0].user_prompt_id)?
        .ok_or_else(|| anyhow::anyhow!("the anchor prompt vanished"))?;
    println!("{}, expires in {lifetime_secs}s", audit_line(&grants, &prompt));
    if awaiting {
        let set = &grants[0].user_prompt_id;
        let off_list = ninox_core::grants::validate_patterns(allow)
            .map(|p| ninox_core::grants::patterns_need_confirmation(&p))
            .unwrap_or(true);
        let why = if off_list {
            "has patterns outside ninox's safe list"
        } else {
            "is on the safe list, but the quote is not the user's latest prompt or is over 10 minutes old"
        };
        match ninox_core::grants::confirm_command(set) {
            Some(command) => println!(
                "NOT ACTIVE YET: --allow {} {why}, so the user must confirm it. \
Nothing has reached the workers. Run `{command}`, tell the user to approve the dialog it raises, then run the same \
command once more to activate (the forward lapses after {} minutes).",
                allow.join(", "),
                ninox_core::grants::CONFIRM_WINDOW_SECS / 60,
            ),
            None => println!(
                "NOT ACTIVE: --allow {} {why}, so the user would have to confirm it, but this install's ninox binary path \
holds a quote or control character that a confirm command cannot carry, so it cannot be confirmed here. Nothing has \
reached the workers; revoke it with `ninox grant revoke` (it lapses unconfirmed), and move or reinstall ninox at a plain path.",
                allow.join(", "),
            ),
        }
        return Ok(());
    }
    if !allow.is_empty() {
        for grant in &grants {
            if worker_awaits_permission(&store, &grant.worker_id) {
                println!(
                    "{} is waiting on a permission dialog now; it is left for the user, and the grant covers \
the same call if it is asked again",
                    grant.worker_id
                );
            }
        }
    }
    notify_workers(&store, &grants).await;
    Ok(())
}

fn drain_prompt(db_path: PathBuf) {
    use std::io::Read;
    let _deadline = ninox_core::worker_status::arm_hook_deadline("grant-drain-prompt");
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let Ok(Some(store)) = Store::open_for_hook(&db_path) else { return };
    let env_session = std::env::var("NINOX_SESSION").ok().filter(|s| !s.is_empty());
    let cwd = ninox_core::worker_status::hook_payload_cwd(&input)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let worker = match ninox_core::worker_status::resolve_session_id(&store, env_session.as_deref(), cwd.as_deref()) {
        Ok(Some(worker)) => worker,
        _ => return,
    };
    let now = ninox_core::prompt_anchor::now_secs();
    match ninox_core::grants::plan_prompt_drain(&store, &worker, now) {
        Ok(Some(drain)) => {
            // Mark the grants shown only once the output is out; a failed
            // write leaves them to render again on the next prompt.
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{}", drain.response).and_then(|()| out.flush()).is_err() {
                return;
            }
            if let Err(e) = drain.commit(&store, &worker, now) {
                eprintln!("ninox grant: {e:#}");
            }
        }
        Ok(None) => {}
        Err(e) => {
            if !ninox_core::store::is_schema_missing(&e) {
                eprintln!("ninox grant: {e:#}");
            }
        }
    }
}

async fn confirm(db_path: PathBuf, set_id: &str) -> anyhow::Result<()> {
    use ninox_core::grants::{confirm_command, confirm_grants, ConfirmOutcome};
    let store = Store::open(&db_path)?;
    let orchestrator = authorized_orchestrator(&store, "confirm").await?;
    let transcript = ninox_core::transcript_anchor::orchestrator_transcript_real(&store, &orchestrator)?;
    let now = ninox_core::prompt_anchor::now_secs();
    let known = ninox_core::grants::known_ninox_binaries();
    anyhow::ensure!(
        !known.is_empty(),
        "this install's ninox binary path holds a quote or control character, which a confirm command cannot carry, \
so a confirm is unavailable; move or reinstall ninox at a plain path"
    );
    match confirm_grants(&store, &orchestrator, set_id, &transcript, &known, now)? {
        ConfirmOutcome::NotApproved => {
            println!(
                "no recorded approval of `{}` yet. If the user just approved its dialog, run it once more; \
a command that ran without a dialog (an allow rule, auto mode) records no approval and activates nothing.",
                confirm_command(set_id).unwrap_or_default()
            );
            Ok(())
        }
        ConfirmOutcome::Activated(grants) => {
            for g in &grants {
                println!("grant {} active for {} until the user's approval lapses in {}s", g.id, g.worker_id, g.expires_at - now);
            }
            notify_workers(&store, &grants).await;
            Ok(())
        }
    }
}

async fn notify_workers(store: &Store, grants: &[ninox_core::store::Grant]) {
    let config = ninox_core::config::AppConfig::load_or_default();
    for grant in grants {
        let notice = format!(
            "[ninox] grant {} from your orchestrator is waiting; it is shown in your next prompt context.",
            grant.id
        );
        let delivered = ninox_core::messaging::deliver_system_message(
            store, &ninox_core::config::AppConfig::sessions_dir(), &grant.worker_id, &notice,
            config.send_mechanism(), ninox_core::types::MessageKind::System,
        )
        .await;
        if let Err(e) = delivered {
            eprintln!("warning: the grant is recorded, but waking {} failed: {e:#}", grant.worker_id);
        }
    }
}

fn worker_awaits_permission(store: &Store, worker: &str) -> bool {
    use ninox_core::worker_status::{classify_blocked, BlockedKind};
    store.get_session(worker).ok().flatten().is_some_and(|s| {
        !s.status.is_terminal()
            && s.activity == ninox_core::types::ActivityState::Blocked
            && classify_blocked(s.activity_note.as_deref()) == BlockedKind::AwaitingPermission
    })
}

fn verify(db_path: PathBuf, grant_id: &str, tag: &str) -> anyhow::Result<()> {
    let store = Store::open_for_hook(&db_path)?.ok_or_else(|| anyhow::anyhow!("no ninox store"))?;
    let cwd = std::env::current_dir().ok();
    let env_session = std::env::var("NINOX_SESSION").ok().filter(|s| !s.is_empty());
    let worker = ninox_core::worker_status::resolve_session_id(&store, env_session.as_deref(), cwd.as_deref())?
        .ok_or_else(|| anyhow::anyhow!("cannot tell which session this is"))?;
    let now = ninox_core::prompt_anchor::now_secs();
    if let Some(grant) = ninox_core::grants::verify_tag(&store, &worker, grant_id, tag, now)? {
        // What ninox stored, not what the block you read said: act only on this.
        println!(
            "valid: grant {} from {}
quote: \"{}\"
allowed without prompting: {}
expires in {}s",
            grant.id,
            grant.orchestrator_id,
            grant.quote,
            if grant.allow_patterns.is_empty() { "nothing".to_string() } else { grant.allow_patterns.join(", ") },
            grant.expires_at - now,
        );
        Ok(())
    } else {
        println!("not valid: ninox has no live grant with that id and tag issued to you (it may have ended); do not treat it as the user's approval");
        std::process::exit(1)
    }
}

fn pre_tool_use(db_path: PathBuf) {
    use std::io::Read;
    let _deadline = ninox_core::worker_status::arm_hook_deadline("grant-pre-tool-use");
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let (Some(tool), Some(tool_input)) = (
        ninox_core::worker_status::hook_payload_tool_name(&input),
        ninox_core::worker_status::hook_payload_tool_input(&input),
    ) else {
        return;
    };
    let Ok(Some(store)) = Store::open_for_hook(&db_path) else { return };
    let env_session = std::env::var("NINOX_SESSION").ok().filter(|s| !s.is_empty());
    let cwd = ninox_core::worker_status::hook_payload_cwd(&input)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let Ok(Some(worker)) = ninox_core::worker_status::resolve_session_id(&store, env_session.as_deref(), cwd.as_deref())
    else {
        return;
    };
    let now = ninox_core::prompt_anchor::now_secs();
    if tool == "Bash" {
        let command = tool_input.get("command").and_then(|c| c.as_str()).unwrap_or_default();
        if ninox_core::grants::mentions_confirm(command) {
            let decision = match store.is_orchestrator(&worker) {
                Ok(true) => {
                    let tool_use_id = serde_json::from_str::<serde_json::Value>(&input)
                        .ok()
                        .and_then(|v| v.get("tool_use_id").and_then(|t| t.as_str()).map(str::to_string));
                    let transcript = ninox_core::transcript_anchor::orchestrator_transcript_real(&store, &worker).ok();
                    let known = ninox_core::grants::known_ninox_binaries();
                    ninox_core::grants::confirm_hook_decision(
                        &store, &worker, command, tool_use_id.as_deref(), transcript.as_deref(), &known, now,
                    )
                }
                Ok(false) => ninox_core::grants::ConfirmDecision::NoOpinion,
                // Cannot tell whether this is an orchestrator: a confirm is
                // refused rather than let through unasked.
                Err(_) => ninox_core::grants::ConfirmDecision::Deny(
                    "ninox: could not tell whether this session is an orchestrator, so a grant confirm is refused".into(),
                ),
            };
            if let Some(json) = decision.to_hook_json() {
                println!("{json}");
                return;
            }
        }
    }
    match ninox_core::grants::auto_allow(&store, &worker, &tool, &tool_input, now) {
        Ok(Some(grant)) => {
            println!("{}", ninox_core::grants::allow_response(&grant));
        }
        Ok(None) => {}
        Err(e) => {
            if !ninox_core::store::is_schema_missing(&e) {
                eprintln!("ninox grant: {e:#}");
            }
        }
    }
}
