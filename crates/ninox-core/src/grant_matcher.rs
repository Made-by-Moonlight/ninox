//! Fail-closed matching of a tool call against a grant's `--allow` pattern
//! (the subset `grants::validate_patterns` accepts). Anything this module
//! cannot positively establish as a match is a non-match: the caller then
//! simply does not auto-allow and Claude Code asks as usual.

use crate::grants::Pattern;
use std::path::{Component, Path, PathBuf};

/// Whether `tool` called with `input` is exactly what `pattern` allows for a
/// worker whose workspace is `workspace`.
pub fn matches(pattern: &Pattern, tool: &str, input: &serde_json::Value, workspace: &Path) -> bool {
    if pattern.tool != tool {
        return false;
    }
    // A call that asks to run outside the sandbox is never covered by a
    // pattern the user approved for the sandboxed shape of that command.
    if input.get("dangerouslyDisableSandbox").is_some_and(|v| v.as_bool() != Some(false)) {
        return false;
    }
    match tool {
        "Bash" => input.get("command").and_then(|c| c.as_str()).is_some_and(|c| bash_matches(&pattern.arg, c)),
        "Edit" | "Write" | "Read" => input
            .get("file_path")
            .and_then(|p| p.as_str())
            .is_some_and(|p| path_matches(&pattern.arg, p, workspace)),
        _ => false,
    }
}

/// Words of a simple shell command, or `None` if it is anything but one
/// plain command: operators, redirections, substitutions, expansions,
/// unquoted globs, escapes and line breaks all refuse. Quoted text is kept
/// as one word with the quotes removed, so a separator inside quotes is data.
pub(crate) fn simple_words(cmd: &str) -> Option<Vec<String>> {
    #[derive(PartialEq)]
    enum Q {
        None,
        Single,
        Double,
    }
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut q = Q::None;
    for c in cmd.chars() {
        if c.is_control() && c != '\t' {
            return None;
        }
        match q {
            Q::Single => {
                if c == '\'' {
                    q = Q::None;
                } else {
                    cur.push(c);
                }
            }
            Q::Double => match c {
                '"' => q = Q::None,
                '$' | '`' | '\\' | '!' => return None,
                _ => cur.push(c),
            },
            Q::None => match c {
                '\'' => {
                    q = Q::Single;
                    in_word = true;
                }
                '"' => {
                    q = Q::Double;
                    in_word = true;
                }
                ' ' | '\t' => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}' | '`' | '$' | '\\' | '*' | '?' | '[' | ']' | '~'
                | '#' | '!' => return None,
                _ => {
                    cur.push(c);
                    in_word = true;
                }
            },
        }
    }
    if q != Q::None {
        return None;
    }
    if in_word {
        words.push(cur);
    }
    Some(words)
}

/// A branch, remote or path word: no leading dash, `+` or `:` (which would
/// make it an option, a forced refspec or a remote-helper URL), no `..`.
fn plain_word(w: &str) -> bool {
    let mut chars = w.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
        && w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-' | '@'))
        && !w.split('/').any(|seg| seg == "..")
}

/// A remote name (never a URL: no `/`, `:` or `@`).
fn plain_remote(w: &str) -> bool {
    plain_word(w) && !w.contains(['/', '@']) && !w.starts_with('.')
}

struct GitSub {
    name: &'static str,
    /// Flags that take no value.
    flags: &'static [&'static str],
    /// Flags whose next word is a value (free text, as in a commit message).
    value_flags: &'static [&'static str],
    /// Words after the flags must be plain branch/path words.
    positionals: bool,
    /// The first positional is a literal remote name.
    remote_first: bool,
}

/// The git subcommands a grant may allow, each with exactly the options it
/// accepts. Anything else, including every abbreviation of a long option, is
/// refused: git accepts `--dele` for `--delete` and `--rece` for
/// `--receive-pack`, so a denylist of option names cannot be complete.
const GIT: &[GitSub] = &[
    GitSub { name: "push", flags: &["-u", "--set-upstream"], value_flags: &[], positionals: true, remote_first: true },
    GitSub { name: "fetch", flags: &[], value_flags: &[], positionals: true, remote_first: true },
    GitSub { name: "add", flags: &["-A"], value_flags: &[], positionals: true, remote_first: false },
    GitSub { name: "commit", flags: &["-a", "-s"], value_flags: &["-m"], positionals: false, remote_first: false },
    GitSub { name: "status", flags: &["-s", "-b"], value_flags: &[], positionals: false, remote_first: false },
    GitSub { name: "diff", flags: &["--stat", "--name-only", "--cached"], value_flags: &[], positionals: true, remote_first: false },
    GitSub { name: "log", flags: &["--oneline", "--stat"], value_flags: &[], positionals: true, remote_first: false },
    GitSub { name: "switch", flags: &[], value_flags: &[], positionals: true, remote_first: false },
];

/// Whether `words` (a whole command starting with `git`) is a command the
/// allowlist accepts. Used for the literal part of a pattern and for the
/// command, so a pattern can only ever name allowed shapes.
pub(crate) fn git_command_ok(words: &[String]) -> bool {
    let Some(sub) = words.get(1).and_then(|n| GIT.iter().find(|g| g.name == n)) else { return false };
    let mut it = words[2..].iter().peekable();
    let mut seen_positional = false;
    while let Some(w) = it.next() {
        if sub.value_flags.contains(&w.as_str()) {
            match it.next() {
                Some(v) if !v.starts_with('-') || sub.name == "commit" => {}
                _ => return false,
            }
        } else if sub.flags.contains(&w.as_str()) {
        } else if sub.positionals && !w.starts_with('-') {
            let ok = if sub.remote_first && !seen_positional { plain_remote(w) } else { plain_word(w) };
            if !ok {
                return false;
            }
            seen_positional = true;
        } else {
            return false;
        }
    }
    !sub.remote_first || seen_positional
}

/// Whether a pattern's literal git words (and its trailing `*`, if any) can
/// only ever match allowed commands: the star is tried as one plain word, and
/// a subcommand that needs a remote must name it literally.
pub(crate) fn git_pattern_ok(lit: &[&str], star: bool) -> bool {
    let owned: Vec<String> = lit.iter().map(|w| w.to_string()).collect();
    let mut probe = owned.clone();
    if star {
        probe.push("x".into());
    }
    let Some(sub) = owned.get(1).and_then(|n| GIT.iter().find(|g| g.name == n)) else { return false };
    git_command_ok(&probe) && (!sub.remote_first || git_command_ok(&owned))
}

/// Branches whose push is a release or a shared-line update: never safe-listed.
fn protected_branch(b: &str) -> bool {
    let b = b.to_ascii_lowercase();
    // `heads/main` and `remotes/origin/main` name the same refs as `main`.
    let first = b.split('/').next().unwrap_or_default();
    matches!(b.as_str(), "main" | "master" | "v1" | "head")
        || b.starts_with("release/")
        || matches!(first, "refs" | "heads" | "tags" | "remotes")
}

/// The Bash patterns that forward without the user confirming them (the rest
/// need `ninox grant confirm`). Each is an already-validated pattern:
/// - `git status|diff|log|fetch ...`, `git push <literal remote> <literal branch>`
///   with no options and no star, never to main, master, v1, release/* or HEAD;
/// - `cargo test|build|clippy|fmt` with plain words and these options only.
pub(crate) fn is_safe_bash(arg: &str) -> bool {
    const CARGO_OPTIONS: &[&str] = &[
        "--workspace", "--all-targets", "--release", "--lib", "--bins", "--tests", "--check", "--all", "--no-run",
        "-p", "--package",
    ];
    let words: Vec<&str> = arg.split_whitespace().collect();
    let star = words.last() == Some(&"*");
    let lit: Vec<&str> = words.iter().copied().take_while(|w| *w != "*").collect();
    if lit.len() + usize::from(star) != words.len() {
        return false;
    }
    match (lit.first().copied(), lit.get(1).copied()) {
        (Some("git"), Some("status" | "diff" | "log" | "fetch")) => git_pattern_ok(&lit, star),
        (Some("git"), Some("push")) => {
            let branch = lit.get(3).copied();
            !star
                && lit.len() == 4
                && plain_remote(lit[2])
                && branch.is_some_and(|b| plain_word(b) && !protected_branch(b))
                && git_pattern_ok(&lit, false)
        }
        (Some("cargo"), Some("test" | "build" | "clippy" | "fmt")) => {
            lit[2..].iter().all(|w| CARGO_OPTIONS.contains(w) || plain_word(w))
        }
        _ => false,
    }
}

fn bash_matches(pattern_arg: &str, command: &str) -> bool {
    let Some(words) = simple_words(command) else { return false };
    let pat: Vec<&str> = pattern_arg.split_whitespace().collect();
    let (literal, trailing_star) = match pat.split_last() {
        Some((&"*", rest)) => (rest, true),
        _ => (pat.as_slice(), false),
    };
    if words.len() < literal.len() || !literal.iter().zip(&words).all(|(p, w)| p == w) {
        return false;
    }
    if !trailing_star && words.len() != literal.len() {
        return false;
    }
    let rest = &words[literal.len()..];
    if words.first().is_some_and(|w| w.rsplit('/').next() == Some("git")) {
        return git_command_ok(&words);
    }
    // Anything the star covers is a plain word. An option there could be any
    // program's `--config`, `--output=` or `--exec`, and no list of those is
    // complete; an option the user means to allow is written in the pattern.
    // `::` is allowed here (a test path `a::tests::b`); git keeps stricter words
    // because `ext::` is a remote-helper URL there.
    rest.iter().all(|w| w.split("::").all(plain_word))
}

/// Lexically normalises `path` against `workspace`, refusing `..`.
fn resolve(path: &str, workspace: &Path) -> Option<PathBuf> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let p = Path::new(path);
    let joined = if p.is_absolute() { p.to_path_buf() } else { workspace.join(p) };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::ParentDir => return None,
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    Some(out)
}

fn path_matches(pattern_arg: &str, path: &str, workspace: &Path) -> bool {
    // Claude Code's file tools always pass absolute paths; a relative one
    // (`~/x` becoming `<workspace>/~/x`) is not what the model meant to write.
    if !Path::new(path).is_absolute() {
        return false;
    }
    let Ok(ws) = std::fs::canonicalize(workspace) else { return false };
    let Some(target) = resolve(path, &ws).or_else(|| resolve(path, workspace)) else { return false };
    // A symlink as the final component, or one that points nowhere anywhere in
    // the path, is never followed: a dangling link has no real location to
    // judge, and writing through it creates the file outside the workspace.
    let mut walked = PathBuf::new();
    for comp in target.components() {
        walked.push(comp);
        if std::fs::symlink_metadata(&walked).is_ok_and(|m| m.file_type().is_symlink())
            && (walked == target || std::fs::canonicalize(&walked).is_err())
        {
            return false;
        }
    }
    // Symlinks: judge the real location of the deepest existing ancestor.
    let mut existing = target.as_path();
    let mut tail = Vec::new();
    let real_base = loop {
        match std::fs::canonicalize(existing) {
            Ok(r) => break r,
            Err(_) => {
                let Some(name) = existing.file_name() else { return false };
                tail.push(name.to_os_string());
                let Some(parent) = existing.parent() else { return false };
                existing = parent;
            }
        }
    };
    let mut real = real_base;
    for name in tail.iter().rev() {
        real.push(name);
    }
    let Ok(rel) = real.strip_prefix(&ws) else { return false };
    let segs: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    if segs.is_empty() || segs.iter().any(|s| s.starts_with('.')) {
        return false;
    }
    let pat_abs = if pattern_arg.starts_with('/') {
        match Path::new(pattern_arg).strip_prefix(&ws) {
            Ok(r) => r.to_string_lossy().into_owned(),
            Err(_) => match Path::new(pattern_arg).strip_prefix(workspace) {
                Ok(r) => r.to_string_lossy().into_owned(),
                Err(_) => return false,
            },
        }
    } else {
        pattern_arg.trim_start_matches("./").to_string()
    };
    let pat_segs: Vec<&str> = pat_abs.split('/').filter(|s| !s.is_empty()).collect();
    glob_segments(&pat_segs, &segs.iter().map(String::as_str).collect::<Vec<_>>())
}

fn glob_segments(pat: &[&str], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| glob_segments(rest, &path[skip..])),
        Some((p, rest)) => path.split_first().is_some_and(|(s, tail)| segment_glob(p, s) && glob_segments(rest, tail)),
    }
}

/// `*` within one path segment.
fn segment_glob(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = s.chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some(('*', rest)) => (0..=t.len()).any(|i| go(rest, &t[i..])),
            Some((c, rest)) => t.split_first().is_some_and(|(x, tail)| x == c && go(rest, tail)),
        }
    }
    go(&p, &t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pat(tool: &str, arg: &str) -> Pattern {
        Pattern { tool: tool.into(), arg: arg.into() }
    }
    fn bash(p: &str, cmd: &str) -> bool {
        matches(&pat("Bash", p), "Bash", &json!({"command": cmd}), Path::new("/nonexistent"))
    }

    #[test]
    fn git_push_origin_branch_matches() {
        assert!(bash("git push origin *", "git push origin feature/x"));
        assert!(bash("git push origin *", "git push origin feature/x --set-upstream"));
        assert!(bash("git push origin main", "git push origin main"));
        assert!(!bash("git push origin main", "git push origin main extra"));
        assert!(!bash("git push origin *", "git pull origin main"));
        assert!(!bash("git push origin *", "git push upstream main"));
    }

    #[test]
    fn near_miss_git_push_force_does_not_match() {
        for cmd in [
            "git push origin main --force",
            "git push origin main -f",
            "git push origin main -fu",
            "git push origin main --force-with-lease",
            "git push origin main --force-with-lease=main",
            "git push origin --delete main",
            "git push origin :main",
            "git push origin +main",
            "git push origin main --no-verify",
            "git push origin main --receive-pack=evil",
            "git push origin main --mirror",
            "git push origin main -c core.sshCommand=x",
            "git push origin --dele main",
            "git push origin --delet main",
            "git push origin --rece=/tmp/evil main",
            "git push --rece=true origin main",
            "git push origin main --no-ver",
            "git push origin main --force-w",
            "git push origin --exec=x main",
            "git push origin HEAD:main",
            "git push origin main:other",
            "git push ext::sh main",
            "git push origin main -uf",
            "git push https://evil.example/r.git main",
            "git push git@evil.example:r.git main",
            "git push ../other main",
            "/usr/bin/git push origin main --dele",
            "git -C /tmp push origin main",
            "git --exec-path=/tmp push origin main",
        ] {
            assert!(!bash("git push origin *", cmd), "{cmd}");
        }
    }

    #[test]
    fn only_listed_git_subcommands_and_options_match() {
        assert!(bash("git commit -m *", "git commit -m 'a message'"));
        assert!(!bash("git commit -m *", "git commit -a -m 'a message'"), "-a is not part of the pattern literal");
        assert!(bash("git add *", "git add src/lib.rs docs/a.md"));
        assert!(!bash("git add *", "git add ../x"));
        assert!(!bash("git add *", "git add --chmod=+x f"));
        assert!(bash("git status *", "git status -s"));
        assert!(!bash("git diff *", "git diff --output=/tmp/x"));
        assert!(!bash("git grep *", "git grep -O sh pat"));
        assert!(!bash("git reset *", "git reset --hard"));
        assert!(!bash("git clean *", "git clean -fd"));
        assert!(!bash("git fetch *", "git fetch --upload-pack=evil origin"));
        assert!(bash("git fetch *", "git fetch origin"));
    }

    #[test]
    fn a_call_that_disables_the_sandbox_is_never_matched() {
        let p = pat("Bash", "git push origin *");
        let ws = Path::new("/nonexistent");
        assert!(matches(&p, "Bash", &json!({"command": "git push origin x", "dangerouslyDisableSandbox": false}), ws));
        for v in [json!(true), json!("false"), json!(1), json!(null)] {
            let input = json!({"command": "git push origin x", "dangerouslyDisableSandbox": v});
            assert!(!matches(&p, "Bash", &input, ws), "{v}");
        }
    }

    #[test]
    fn compound_commands_never_match() {
        for suffix in [
            "; rm -rf x", " && echo hi", " || echo hi", " | tee f", " > out", " < in", " $(id)", " `id`", "\nrm -rf x",
            " & sleep 1", " $HOME", " ${HOME}", " \\", " (x)", " *", " ~", " {a,b}",
        ] {
            let cmd = format!("git push origin main{suffix}");
            assert!(!bash("git push origin *", &cmd), "{cmd:?}");
        }
    }

    #[test]
    fn quoted_separator_is_not_compound() {
        assert!(bash("git commit -m *", "git commit -m 'fix: a; b && c'"));
        assert!(bash("git commit -m *", "git commit -m \"a | b\""));
        assert!(!bash("git commit -m *", "git commit -m \"a $(id)\""));
        assert!(!bash("git commit -m *", "git commit -m \"a `id`\""));
        assert!(!bash("git commit -m *", "git commit -m 'unterminated"));
    }

    #[test]
    fn options_and_odd_words_in_the_star_part_never_match_for_any_program() {
        assert!(bash("cargo test *", "cargo test ninox-core"));
        assert!(bash("cargo test -p ninox-core *", "cargo test -p ninox-core grants"));
        assert!(bash("cargo test -p ninox-core *", "cargo test -p ninox-core grants::tests::a_case"));
        assert!(!bash("cargo test *", "cargo test a:b"));
        for bad in ["::x", "x::", "a::::b", "::", "a:::b"] {
            assert!(!bash("cargo test *", &format!("cargo test {bad}")), "{bad}");
        }
        for cmd in [
            "cargo test --config build.rustc-wrapper=evil",
            "cargo test --release",
            "kubectl get pods --kubeconfig=/tmp/evil",
            "cargo test a=b",
            "cargo test $x",
            "cargo test 'two words'",
            "cargo test ../x",
            "cargo test ~/x",
        ] {
            let pattern = if cmd.starts_with("kubectl") { "kubectl get pods *" } else { "cargo test *" };
            assert!(!bash(pattern, cmd), "{cmd}");
        }
    }

    #[test]
    fn unparseable_input_does_not_match() {
        let p = pat("Bash", "git push origin *");
        let ws = Path::new("/nonexistent");
        for input in [json!({}), json!({"command": 5}), json!({"command": null}), json!("git push origin x"), json!([])] {
            assert!(!matches(&p, "Bash", &input, ws), "{input}");
        }
        assert!(!matches(&p, "Edit", &json!({"command": "git push origin x"}), ws));
        assert!(!matches(&pat("Edit", "docs/**"), "Edit", &json!({"file_path": 5}), ws));
        assert!(!matches(&p, "Bash\u{0}", &json!({"command": "git push origin x"}), ws));
    }

    fn ws() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("docs/sub")).unwrap();
        std::fs::create_dir_all(d.path().join(".git/hooks")).unwrap();
        std::fs::create_dir_all(d.path().join(".claude")).unwrap();
        d
    }
    fn edit(p: &str, path: &str, w: &Path) -> bool {
        matches(&pat("Edit", p), "Edit", &json!({"file_path": path}), w)
    }

    #[test]
    fn path_globs_match_inside_the_workspace() {
        let d = ws();
        let w = d.path();
        let abs = |s: &str| w.join(s).to_string_lossy().into_owned();
        assert!(edit("docs/**", &abs("docs/a.md"), w));
        assert!(edit("docs/**", &abs("docs/sub/deep/b.md"), w));
        assert!(edit("docs/*", &abs("docs/a.md"), w));
        assert!(!edit("docs/*", &abs("docs/sub/b.md"), w));
        assert!(!edit("docs/**", "docs/relative.md", w), "a relative path is not what the file tools pass");
        assert!(edit("src/*.rs", &abs("src/lib.rs"), w));
        assert!(!edit("src/*.rs", &abs("src/lib.py"), w));
        assert!(edit(&abs("docs/**"), &abs("docs/a.md"), w));
    }

    #[test]
    fn path_traversal_does_not_match() {
        let d = ws();
        let w = d.path();
        for p in ["docs/../../etc/passwd", "../outside.md", "/etc/passwd", "docs/../.git/config", ""] {
            assert!(!edit("docs/**", p, w), "{p}");
            assert!(!edit("**", p, w), "{p}");
        }
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), w.join("docs/link")).unwrap();
        assert!(!edit("docs/**", &w.join("docs/link/x.md").to_string_lossy(), w), "a symlink out of the workspace");
    }

    #[test]
    fn symlinks_are_never_written_through() {
        let d = ws();
        let w = d.path();
        let outside = tempfile::tempdir().unwrap();
        let new_outside = outside.path().join("new.md");
        std::os::unix::fs::symlink(&new_outside, w.join("docs/dangling.md")).unwrap();
        assert!(!edit("docs/**", &w.join("docs/dangling.md").to_string_lossy(), w), "a dangling link creates its target outside");
        std::os::unix::fs::symlink(outside.path().join("nodir"), w.join("docs/dangdir")).unwrap();
        assert!(!edit("docs/**", &w.join("docs/dangdir/x.md").to_string_lossy(), w), "a dangling directory link");
        std::fs::write(w.join("docs/real.md"), "x").unwrap();
        std::os::unix::fs::symlink(w.join("docs/real.md"), w.join("docs/alias.md")).unwrap();
        assert!(!edit("docs/**", &w.join("docs/alias.md").to_string_lossy(), w), "even a link that stays inside");
        assert!(edit("docs/**", &w.join("docs/real.md").to_string_lossy(), w));
        assert!(!edit("**", "~/x.md", w) && !edit("docs/**", "~/docs/x.md", w), "a tilde path is relative");
    }

    #[test]
    fn hidden_paths_never_match_even_under_a_double_star() {
        let d = ws();
        let w = d.path();
        for p in [".git/hooks/pre-commit", ".claude/settings.json", "docs/.env", ".ssh/id_rsa", "docs/.hidden/x"] {
            assert!(!edit("**", p, w), "{p}");
            assert!(!edit("docs/**", &w.join(p).to_string_lossy(), w), "{p}");
        }
    }

    #[test]
    fn a_missing_workspace_matches_nothing() {
        assert!(!edit("docs/**", "docs/a.md", Path::new("/definitely/not/here")));
    }

    #[test]
    fn the_safe_list_is_exactly_the_listed_shapes() {
        for ok in [
            "git status", "git diff --stat *", "git log --oneline *", "git fetch origin", "git fetch origin *",
            "git push origin feature/x", "git push origin docs/x-1", "cargo test *", "cargo build --release", "cargo clippy --workspace --all-targets",
            "cargo fmt --check", "cargo test -p ninox-core *",
        ] {
            assert!(is_safe_bash(ok), "{ok}");
        }
        for no in [
            "git push origin *", "git push -u origin *", "git push origin", "git push *", "git push origin main",
            "git push origin master", "git push origin v1", "git push origin V1", "git push origin HEAD", "git push origin release/1.2",
            "git push origin Release/x", "git push origin refs/heads/x", "git push origin heads/main", "git push origin heads/x",
            "git push origin tags/v1", "git push origin remotes/origin/main", "git push origin Heads/Main", "git push origin HEAD:main", "git push origin a:b", "git push origin a b", "git push https://x/y.git main",
            "git push origin --force", "git commit -m *", "git add -A", "git switch *", "cargo run", "cargo test --config x",
            "cargo test --manifest-path x", "cargo install x", "cargo test -- --nocapture", "cargo", "git", "kubectl get pods",
            "npm audit", "git status --porcelain=x", "cargo test *x",
        ] {
            assert!(!is_safe_bash(no), "{no}");
        }
    }
}
