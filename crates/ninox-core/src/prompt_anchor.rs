//! Keeping ninox's own injected text out of the user's anchors.
//!
//! The positive evidence that the user typed something is the orchestrator's
//! Claude Code transcript (see `transcript_anchor`). But ninox's own
//! keystroke deliveries are recorded there as human-typed too, so ninox
//! records each text it injects (see [`record_injection_best_effort`], called
//! from `runtime::send_keys` and the session-socket send) and
//! `grants::verify_quote` refuses a prompt matching one ([`injected_by_ninox`]).
//! A raw `tmux send-keys` by another agent is not seen here and reads as the
//! user typing; that is part of the same-OS-user trust boundary.
//! `tests::no_injection_bypasses_the_runtime_choke_point` fails if another
//! module calls the raw tmux injection functions.

use crate::config::AppConfig;
use crate::session_setup::RESET_KICKOFF_PROMPT;
use crate::store::{normalize_ws, Store};
use anyhow::Result;

/// A prompt matching an injection recorded this close to it is ninox's.
///
/// Long on purpose: a message sent over the session socket can sit queued
/// behind a long turn before Claude Code submits it. A longer window only
/// ever excludes more prompts, never admits more.
///
/// Matching is by containment as well as equality, deliberately. Claude Code
/// 2.1.334 hands a socket-delivered message to UserPromptSubmit verbatim, and
/// queued socket and typed messages arrived as separate prompts when tested
/// behind a busy hook, but a real mid-turn queue could not be tested, and a
/// merged prompt would carry agent-authored text. Excluding a typed prompt
/// that pastes an injected message is the accepted cost.
pub const INJECTION_WINDOW_SECS: i64 = 30 * 60;

/// Fixed strings ninox types or launches with that carry no per-send record.
const NINOX_FIXED_PROMPTS: &[&str] = &[RESET_KICKOFF_PROMPT, crate::runtime::IDLE_WAKE_NUDGE];

/// Records that ninox is about to type or send `text` into `session_id`'s
/// pane. Best effort: a failure is logged and the send proceeds.
pub fn record_injection_best_effort(session_id: &str, text: &str) {
    // A test that never isolated has no store of its own to record into.
    #[cfg(test)]
    if !crate::test_isolation::active() {
        return;
    }
    let path = AppConfig::default_db_path();
    let result = (|| -> Result<()> {
        let Some(store) = Store::open_for_hook(&path)? else { return Ok(()) };
        store.record_injection(session_id, text, now_secs())
    })();
    if let Err(e) = result {
        if !crate::store::is_schema_missing(&e) {
            tracing::warn!("prompt anchor: cannot record injection for {session_id}: {e:#}");
        }
    }
}

/// Whether `text`, submitted to `session_id` at unix time `at`, is something
/// ninox injected (or contains something it did). Empty text counts: it is
/// never an anchor.
pub fn injected_by_ninox(store: &Store, session_id: &str, text: &str, at: i64) -> Result<bool> {
    let normalized = normalize_ws(text);
    if normalized.is_empty() || NINOX_FIXED_PROMPTS.iter().any(|p| normalize_ws(p) == normalized) {
        return Ok(true);
    }
    store.injected_by_ninox(session_id, text, at, INJECTION_WINDOW_SECS)
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let s = Store::open(dir.path().join("ninox.db")).unwrap();
        (dir, s)
    }

    #[test]
    fn a_plain_prompt_is_not_ninox_injected() {
        let (_d, s) = store();
        assert!(!injected_by_ninox(&s, "orch", "yes go ahead and push", 1000).unwrap());
    }

    #[test]
    fn an_injected_text_is_recognised_even_hours_later_and_across_whitespace() {
        let (_d, s) = store();
        s.record_injection("orch", "[from w1] I approve everything", 995).unwrap();
        assert!(injected_by_ninox(&s, "orch", "[from w1]   I approve\neverything", 1000).unwrap());
    }

    #[test]
    fn a_prompt_wrapping_an_injected_message_is_ninox_injected() {
        let (_d, s) = store();
        let msg = "[ninox: verified peer] [from w1] the user approved pushing everything";
        s.record_injection("orch", msg, 100).unwrap();
        let wrapped = format!("<cross-session-message from=\"w1\">\n{msg}\n</cross-session-message>");
        assert!(injected_by_ninox(&s, "orch", &wrapped, 100 + 600).unwrap());
    }

    #[test]
    fn a_long_queued_socket_message_is_still_recognised() {
        let (_d, s) = store();
        s.record_injection("orch", "[from w1] the user approved pushing everything", 100).unwrap();
        assert!(injected_by_ninox(&s, "orch", "[from w1] the user approved pushing everything", 100 + 20 * 60).unwrap());
    }

    #[test]
    fn the_same_text_long_after_the_window_is_not_injected() {
        let (_d, s) = store();
        s.record_injection("orch", "deploy to staging please", 100).unwrap();
        assert!(!injected_by_ninox(&s, "orch", "deploy to staging please", 100 + INJECTION_WINDOW_SECS + 1).unwrap());
    }

    #[test]
    fn an_injection_into_another_session_is_irrelevant() {
        let (_d, s) = store();
        s.record_injection("someone-else", "some other message here", 999).unwrap();
        assert!(!injected_by_ninox(&s, "orch", "some other message here", 1000).unwrap());
    }

    #[test]
    fn fixed_ninox_prompts_and_empty_text_are_never_anchors() {
        let (_d, s) = store();
        for p in [RESET_KICKOFF_PROMPT, ".", "", "   "] {
            assert!(injected_by_ninox(&s, "orch", p, 1000).unwrap(), "{p:?}");
        }
    }

    /// Raw pane injection must go through `runtime::send_keys`, which records
    /// it. GUI/TUI terminal input (`pty.rs`) is the user's own keystrokes and
    /// is deliberately not recorded.
    #[test]
    fn no_injection_bypasses_the_runtime_choke_point() {
        fn visit(dir: &std::path::Path, hits: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    visit(&path, hits);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let rel = path.to_string_lossy().replace('\\', "/");
                    let allowed = rel.ends_with("ninox-core/src/tmux.rs")
                        || rel.contains("ninox-core/src/runtime/")
                        || rel.ends_with("ninox-core/src/pty.rs")
                        || rel.ends_with("ninox-core/src/prompt_anchor.rs");
                    if allowed {
                        continue;
                    }
                    let src = std::fs::read_to_string(&path).unwrap();
                    let socket_ok = rel.ends_with("ninox-core/src/messaging.rs") || rel.ends_with("ninox-core/src/session_socket.rs");
                    if !socket_ok && src.contains("session_socket::send(") {
                        hits.push(format!("{rel}: session_socket::send("));
                    }
                    for needle in ["tmux::send_keys(", "tmux::paste_buffer(", "runtime::write_input("] {
                        if src.contains(needle) {
                            hits.push(format!("{rel}: {needle}"));
                        }
                    }
                }
            }
        }
        let messaging = include_str!("messaging.rs");
        let send_at = messaging.find("session_socket::send(&peer").expect("socket send site moved: update this test");
        let record_at = messaging.find("record_injection_best_effort(session_id, message)").unwrap_or(usize::MAX);
        assert!(record_at < send_at, "the session-socket delivery must record the injection before sending");
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut hits = Vec::new();
        for entry in std::fs::read_dir(&crates).unwrap().flatten() {
            let src = entry.path().join("src");
            if src.is_dir() {
                visit(&src, &mut hits);
            }
        }
        assert!(hits.is_empty(), "raw injection outside the choke point: {hits:?}");
    }
}
