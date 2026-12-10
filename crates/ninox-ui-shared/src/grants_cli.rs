//! `ninox grants`: what the user's approvals were forwarded for, and what
//! they auto-allowed. Reads only; the view is `ninox_core::grants_view`.

use clap::Subcommand;
use ninox_core::grants_view::{self, GrantScope};
use ninox_core::store::Store;
use std::path::PathBuf;

#[derive(Subcommand)]
pub(crate) enum GrantsSub {
    /// One grant in full: the user's whole message, the question it answered
    /// and every call it auto-allowed.
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

pub(crate) async fn run(
    db_path: PathBuf, sub: Option<GrantsSub>, orchestrator: Option<String>, all: bool, json: bool,
) -> anyhow::Result<()> {
    let store = Store::open(&db_path)?;
    let pane = ninox_core::runtime::current_private_pane_identity().await?.map(|p| p.physical_tmux_name);
    let caller = ninox_core::orchestrator_auth::resolve_live_caller_session_id(&store, pane.as_deref());
    if caller.is_none() {
        use std::io::IsTerminal;
        let agent_env = ["NINOX_SESSION", "NINOX_CALLER_TYPE", "NINOX_PANE_ID", "NINOX_ORCHESTRATOR_ID"]
            .iter()
            .any(|k| std::env::var_os(k).is_some());
        anyhow::ensure!(
            grants_view::unscoped_view_allowed(
                std::io::stdin().is_terminal(),
                std::io::stdout().is_terminal(),
                agent_env
            ),
            "could not tell which session is calling, and this is not an interactive terminal; \
             run `ninox grants` from the session you want to inspect, or from your own terminal"
        );
    }
    let scope = grants_view::scope_for_caller(&store, caller.as_deref(), orchestrator.as_deref(), all)?;
    let now = ninox_core::prompt_anchor::now_secs();
    print!("{}", render(&store, &scope, sub, json, now)?);
    Ok(())
}

pub(crate) fn render(
    store: &Store, scope: &GrantScope, sub: Option<GrantsSub>, json: bool, now: i64,
) -> anyhow::Result<String> {
    match sub {
        Some(GrantsSub::Show { id, json: show_json }) => {
            let detail = grants_view::grant_detail(store, &id, scope, now)?
                .ok_or_else(|| anyhow::anyhow!("no grant {id} in your scope"))?;
            Ok(if json || show_json {
                format!("{}\n", serde_json::to_string_pretty(&detail)?)
            } else {
                grants_view::format_detail(&detail, now)
            })
        }
        None => {
            let rows = grants_view::grant_rows(store, scope, now)?;
            Ok(if json {
                format!("{}\n", serde_json::to_string_pretty(&rows)?)
            } else {
                grants_view::format_rows(&rows, now)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("ninox.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn an_empty_store_lists_nothing_and_json_is_an_empty_array() {
        let (_d, s) = empty_store();
        assert_eq!(render(&s, &GrantScope::All, None, false, 100).unwrap(), "no grants\n");
        assert_eq!(render(&s, &GrantScope::All, None, true, 100).unwrap().trim(), "[]");
    }

    #[test]
    fn show_of_an_unknown_or_out_of_scope_id_is_an_error() {
        let (_d, s) = empty_store();
        let err = render(&s, &GrantScope::All, Some(GrantsSub::Show { id: "nope".into(), json: false }), false, 100)
            .unwrap_err();
        assert!(err.to_string().contains("no grant nope in your scope"), "{err}");
    }
}
