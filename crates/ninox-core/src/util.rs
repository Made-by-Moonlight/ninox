//! Small helpers shared across modules that would otherwise each reimplement
//! them independently.

/// Truncate `s` to at most `max_chars` *characters* (not bytes — UTF-8 safe),
/// returning it unchanged when already within budget. Shared by every
/// call site that needs to cap a user- or agent-facing string before it rides
/// a hook payload or note field: [`crate::identity::render_reminder`],
/// [`crate::worker_status::format_permission_note`], and
/// [`crate::inbox::drain_batch`].
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() > max_chars {
        s.chars().take(max_chars).collect()
    } else {
        s.to_string()
    }
}

/// Where Homebrew (Apple Silicon, then Intel) puts tools such as `tmux`.
const GUI_EXTRA_PATH_DIRS: &[&str] = &["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"];

/// `current` with each of `extras` appended when not already present, or
/// `None` when nothing needed adding. Appended, not prepended, so an
/// existing entry keeps precedence.
fn path_with_extras(current: Option<&std::ffi::OsStr>, extras: &[&str]) -> Option<std::ffi::OsString> {
    let mut dirs: Vec<std::path::PathBuf> = current.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    let before = dirs.len();
    for extra in extras {
        let extra = std::path::PathBuf::from(extra);
        if !dirs.contains(&extra) {
            dirs.push(extra);
        }
    }
    if dirs.len() == before {
        return None;
    }
    std::env::join_paths(dirs).ok()
}

/// Makes Homebrew's directories resolvable when launched from Finder or the
/// Dock, which give apps a bare `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`)
/// instead of the shell's. Without it `Command::new("tmux")` fails for a
/// double-clicked app that works from a terminal. A no-op off macOS.
///
/// Mutates the process environment, so call it first thing in `main`, before
/// any thread is spawned.
pub fn ensure_gui_path() {
    if !cfg!(target_os = "macos") {
        return;
    }
    if let Some(path) = path_with_extras(std::env::var_os("PATH").as_deref(), GUI_EXTRA_PATH_DIRS) {
        std::env::set_var("PATH", path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_missing_dirs_after_the_existing_ones() {
        let out = path_with_extras(Some("/usr/bin:/bin".as_ref()), &["/opt/homebrew/bin"]).unwrap();
        assert_eq!(out, std::ffi::OsString::from("/usr/bin:/bin:/opt/homebrew/bin"));
    }

    #[test]
    fn skips_dirs_already_present() {
        let out = path_with_extras(Some("/opt/homebrew/bin:/usr/bin".as_ref()), &["/opt/homebrew/bin", "/usr/local/bin"]).unwrap();
        assert_eq!(out, std::ffi::OsString::from("/opt/homebrew/bin:/usr/bin:/usr/local/bin"));
    }

    #[test]
    fn returns_none_when_nothing_to_add() {
        assert!(path_with_extras(Some("/opt/homebrew/bin".as_ref()), &["/opt/homebrew/bin"]).is_none());
    }

    #[test]
    fn handles_an_unset_path() {
        let out = path_with_extras(None, &["/opt/homebrew/bin"]).unwrap();
        assert_eq!(out, std::ffi::OsString::from("/opt/homebrew/bin"));
    }

    #[test]
    fn leaves_a_string_within_budget_unchanged() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello", 5), "hello");
    }

    #[test]
    fn truncates_to_exactly_max_chars() {
        assert_eq!(truncate_chars("hello world", 5), "hello");
    }

    #[test]
    fn counts_characters_not_bytes() {
        let s = "é".repeat(10); // 2 bytes each in UTF-8, 1 char each
        assert_eq!(truncate_chars(&s, 3).chars().count(), 3);
    }
}
