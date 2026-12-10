//! Probe, plan and bootstrap steps behind `ninox remote add`. Everything
//! that decides *what* to do (probe parsing, plan building, artifact
//! selection) is pure and unit-tested; the `run_*` functions at the bottom
//! are thin ssh wrappers over `remote`'s transport. Nothing here reads,
//! copies or prints credentials: Claude login state is reduced to a bool on
//! the remote itself.

use crate::config::{AppConfig, RemoteServiceKind, UpdateChannel};
use crate::remote::{self, shell_quote};
use anyhow::{bail, ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Remote shell snippet printing `key=value` lines — see [`parse_probe`].
/// Login state is derived on the remote from `claude auth status`'s
/// `loggedIn` field and only a 0/1 leaves the machine.
pub const PROBE_SCRIPT: &str = r#"
echo "uname=$(uname -s) $(uname -m)"
if [ -r /etc/os-release ]; then . /etc/os-release; echo "distro=${ID:-}"; fi
for pm in apt-get dnf yum apk zypper pacman brew; do
  if command -v $pm >/dev/null 2>&1; then echo "pkg=$pm"; break; fi
done
echo "uid=$(id -u)"
if sudo -n true >/dev/null 2>&1; then echo "sudo=1"; else echo "sudo=0"; fi
if systemctl --user show-environment >/dev/null 2>&1; then echo "systemd_user=1"; else echo "systemd_user=0"; fi
for t in tmux git curl python3 jq cc cmake pkg-config; do
  n=$(echo $t | tr - _)
  if command -v $t >/dev/null 2>&1; then echo "have_$n=1"; else echo "have_$n=0"; fi
done
if pkg-config --exists openssl >/dev/null 2>&1; then echo "have_openssl=1"; else echo "have_openssl=0"; fi
if command -v claude >/dev/null 2>&1; then
  echo "claude=1"
  if claude auth status 2>/dev/null | grep -Eq '"loggedIn"[[:space:]]*:[[:space:]]*true'; then echo "claude_login=1"; else echo "claude_login=0"; fi
else
  echo "claude=0"
  echo "claude_login=0"
fi
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PkgManager {
    Apt,
    Dnf,
    Yum,
    Apk,
    Zypper,
    Pacman,
    Brew,
}

impl PkgManager {
    fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "apt-get" => Self::Apt,
            "dnf" => Self::Dnf,
            "yum" => Self::Yum,
            "apk" => Self::Apk,
            "zypper" => Self::Zypper,
            "pacman" => Self::Pacman,
            "brew" => Self::Brew,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Apt => "apt-get",
            Self::Dnf => "dnf",
            Self::Yum => "yum",
            Self::Apk => "apk",
            Self::Zypper => "zypper",
            Self::Pacman => "pacman",
            Self::Brew => "brew",
        }
    }

    fn install_prefix(self) -> &'static str {
        match self {
            Self::Apt => "DEBIAN_FRONTEND=noninteractive apt-get install -y",
            Self::Dnf => "dnf install -y",
            Self::Yum => "yum install -y",
            Self::Apk => "apk add --no-cache",
            Self::Zypper => "zypper --non-interactive install",
            Self::Pacman => "pacman -S --noconfirm --needed",
            Self::Brew => "brew install",
        }
    }
}

/// A tool the bootstrap may need on the remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dep {
    Tmux,
    Git,
    Curl,
    Python3,
    Jq,
    Compiler,
}

impl Dep {
    fn label(self) -> &'static str {
        match self {
            Self::Tmux => "tmux",
            Self::Git => "git",
            Self::Curl => "curl",
            Self::Python3 => "python3",
            Self::Jq => "jq",
            Self::Compiler => "build tools (C compiler, cmake, pkg-config, OpenSSL headers)",
        }
    }

    fn package(self, pm: PkgManager) -> &'static str {
        match (self, pm) {
            (Self::Tmux, _) => "tmux",
            (Self::Git, _) => "git",
            (Self::Curl, _) => "curl",
            (Self::Python3, _) => "python3",
            (Self::Jq, _) => "jq",
            (Self::Compiler, PkgManager::Apt) => "build-essential cmake pkg-config libssl-dev",
            (Self::Compiler, PkgManager::Dnf | PkgManager::Yum) => {
                "gcc gcc-c++ make cmake pkgconf-pkg-config openssl-devel"
            }
            (Self::Compiler, PkgManager::Apk) => "build-base cmake pkgconf openssl-dev",
            (Self::Compiler, PkgManager::Zypper) => "gcc gcc-c++ make cmake pkg-config libopenssl-devel",
            (Self::Compiler, PkgManager::Pacman) => "base-devel cmake openssl",
            (Self::Compiler, PkgManager::Brew) => "cmake pkg-config openssl",
        }
    }
}

/// What the probe learned about the remote machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProbe {
    pub os: String,
    pub arch: String,
    pub distro: Option<String>,
    pub pkg_manager: Option<PkgManager>,
    pub is_root: bool,
    pub passwordless_sudo: bool,
    pub systemd_user: bool,
    pub has_tmux: bool,
    pub has_git: bool,
    pub has_curl: bool,
    pub has_python3: bool,
    pub has_jq: bool,
    /// C compiler, cmake, pkg-config and OpenSSL headers — what a source
    /// build needs.
    pub has_build_tools: bool,
    pub claude_installed: bool,
    pub claude_logged_in: bool,
    pub ninox_version: Option<String>,
}

impl RemoteProbe {
    /// Whether package installs can run non-interactively as this user.
    pub fn can_install_packages(&self) -> bool {
        self.pkg_manager.is_some() && (self.is_root || self.passwordless_sudo)
    }

    fn has(&self, dep: Dep) -> bool {
        match dep {
            Dep::Tmux => self.has_tmux,
            Dep::Git => self.has_git,
            Dep::Curl => self.has_curl,
            Dep::Python3 => self.has_python3,
            Dep::Jq => self.has_jq,
            Dep::Compiler => self.has_build_tools,
        }
    }
}

/// Parses [`PROBE_SCRIPT`]'s output. `ninox_version` is filled in by the
/// caller (it needs the ninox-specific `--version` probe).
pub fn parse_probe(stdout: &str) -> Result<RemoteProbe> {
    let kv: std::collections::HashMap<&str, &str> =
        stdout.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim(), v.trim())).collect();
    let uname = kv.get("uname").context("probe output had no `uname` line")?;
    let mut parts = uname.split_whitespace();
    let (os, arch) = match (parts.next(), parts.next()) {
        (Some(o), Some(a)) => (remote::normalize_os(o), remote::normalize_arch(a)),
        _ => bail!("couldn't parse the remote `uname` output {uname:?}"),
    };
    let flag = |k: &str| kv.get(k) == Some(&"1");
    Ok(RemoteProbe {
        os,
        arch,
        distro: kv.get("distro").filter(|d| !d.is_empty()).map(|d| d.to_string()),
        pkg_manager: kv.get("pkg").and_then(|p| PkgManager::parse(p)),
        is_root: kv.get("uid") == Some(&"0"),
        passwordless_sudo: flag("sudo"),
        systemd_user: flag("systemd_user"),
        has_tmux: flag("have_tmux"),
        has_git: flag("have_git"),
        has_curl: flag("have_curl"),
        has_python3: flag("have_python3"),
        has_jq: flag("have_jq"),
        has_build_tools: flag("have_cc") && flag("have_cmake") && flag("have_pkg_config") && flag("have_openssl"),
        claude_installed: flag("claude"),
        claude_logged_in: flag("claude_login"),
        ninox_version: None,
    })
}

/// A published prebuilt tarball that matches a platform and version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub package: &'static str,
    pub triple: &'static str,
    pub asset: String,
    pub channel: UpdateChannel,
}

/// The update channel a build's own version belongs to: alpha builds only
/// exist in the alpha package.
pub fn channel_for_version(version: &str) -> UpdateChannel {
    if semver::Version::parse(version).is_ok_and(|v| !v.pre.is_empty()) {
        UpdateChannel::Alpha
    } else {
        UpdateChannel::Stable
    }
}

/// The prebuilt artifact for `(os, arch)` at exactly `version`, or `None`
/// when CodeArtifact never publishes that platform.
pub fn select_artifact(os: &str, arch: &str, version: &str) -> Option<Artifact> {
    use crate::lifecycle::binary_update as bu;
    let triple = bu::target_triple(os, arch)?;
    let channel = channel_for_version(version);
    let package = bu::generic_package(os, channel)?;
    Some(Artifact { package, triple, asset: bu::tarball_asset(version, triple), channel })
}

/// Whether the remote's reported version is the local one, exactly.
pub fn version_matches(remote_version: Option<&str>, local_version: &str) -> bool {
    remote_version == Some(local_version)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryPlan {
    AlreadyCurrent,
    CopyLocal,
    /// Download the platform's artifact on this machine and copy it over;
    /// build from source on the remote if that isn't possible.
    Prebuilt(Artifact),
    SourceBuild,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub binary: BinaryPlan,
    pub deps: Vec<Dep>,
    pub package_manager: Option<PkgManager>,
    pub runtime_backend: &'static str,
    pub service: RemoteServiceKind,
    pub needs_login: bool,
    /// Reasons the plan can't be carried out; non-empty means stop.
    pub blockers: Vec<String>,
}

pub struct PlanContext<'a> {
    pub local_os: &'a str,
    pub local_arch: &'a str,
    pub local_version: &'a str,
    pub local_backend: crate::runtime::Backend,
}

/// Remote-config values copied from the local config: an allowlist of
/// non-secret settings that must match across machines.
pub fn runtime_backend_value(backend: crate::runtime::Backend) -> &'static str {
    match backend {
        crate::runtime::Backend::Tmux => "tmux",
        _ => "ptyd",
    }
}

pub fn build_plan(probe: &RemoteProbe, ctx: &PlanContext) -> Plan {
    let mut blockers = Vec::new();
    if probe.os != "linux" && probe.os != "macos" {
        blockers.push(format!("unsupported remote OS {:?} (need linux or macos)", probe.os));
    }

    let binary = if version_matches(probe.ninox_version.as_deref(), ctx.local_version) {
        BinaryPlan::AlreadyCurrent
    } else if (probe.os.as_str(), probe.arch.as_str()) == (ctx.local_os, ctx.local_arch) {
        BinaryPlan::CopyLocal
    } else {
        match select_artifact(&probe.os, &probe.arch, ctx.local_version) {
            Some(a) => BinaryPlan::Prebuilt(a),
            None => BinaryPlan::SourceBuild,
        }
    };

    let mut wanted = vec![Dep::Tmux, Dep::Git];
    // A prebuilt may be unavailable at run time and fall through to a
    // source build, so its toolchain prerequisites are planned for too.
    if matches!(binary, BinaryPlan::Prebuilt(_) | BinaryPlan::SourceBuild) {
        wanted.extend([Dep::Curl, Dep::Python3, Dep::Jq, Dep::Compiler]);
    }
    let deps: Vec<Dep> = wanted.into_iter().filter(|d| !probe.has(*d)).collect();
    if !deps.is_empty() && !probe.can_install_packages() {
        let names: Vec<_> = deps.iter().map(|d| d.label()).collect();
        let why = if probe.pkg_manager.is_none() {
            "no supported package manager found"
        } else {
            "no root or passwordless sudo"
        };
        blockers.push(format!("missing {} and {why} — install them on the remote and re-run", names.join(", ")));
    }

    Plan {
        binary,
        deps,
        package_manager: probe.pkg_manager,
        runtime_backend: runtime_backend_value(ctx.local_backend),
        service: if probe.systemd_user { RemoteServiceKind::Systemd } else { RemoteServiceKind::Launcher },
        needs_login: !probe.claude_logged_in,
        blockers,
    }
}

fn probe_summary(p: &RemoteProbe) -> String {
    let yn = |b: bool| if b { "yes" } else { "no" };
    let claude = match (p.claude_installed, p.claude_logged_in) {
        (false, _) => "not installed",
        (true, false) => "installed, logged out",
        (true, true) => "installed, logged in",
    };
    let missing: Vec<&str> = [("tmux", p.has_tmux), ("git", p.has_git), ("curl", p.has_curl), ("python3", p.has_python3), ("jq", p.has_jq)]
        .into_iter()
        .filter(|(_, ok)| !ok)
        .map(|(n, _)| n)
        .collect();
    format!(
        "root={} sudo={} systemd-user={} missing=[{}] claude={} ninox={}",
        yn(p.is_root),
        yn(p.passwordless_sudo),
        yn(p.systemd_user),
        missing.join(","),
        claude,
        p.ninox_version.as_deref().unwrap_or("none"),
    )
}

/// One line per change `remote add` is about to make on `host`.
pub fn render_plan(host: &str, probe: &RemoteProbe, plan: &Plan, local_version: &str) -> String {
    let mut out = format!(
        "{host}: {}/{}{}\n",
        probe.os,
        probe.arch,
        probe.distro.as_deref().map(|d| format!(" ({d})")).unwrap_or_default()
    );
    out.push_str(&format!("  probe: {}\n", probe_summary(probe)));
    out.push_str("Changes on the remote:\n");
    match &plan.binary {
        BinaryPlan::AlreadyCurrent => out.push_str(&format!("  - ninox {local_version} already installed\n")),
        BinaryPlan::CopyLocal => {
            out.push_str(&format!("  - copy this machine's ninox {local_version} to ~/.local/bin/ninox\n"))
        }
        BinaryPlan::Prebuilt(a) => out.push_str(&format!(
            "  - download {} ({}) here and copy it to ~/.local/bin/ninox; \
             if unavailable, build from source on the remote (slow: installs rustup and compiles)\n",
            a.asset, a.package
        )),
        BinaryPlan::SourceBuild => out.push_str(&format!(
            "  - build ninox {local_version} from source on the remote (slow: installs rustup and compiles), \
             install to ~/.local/bin/ninox\n"
        )),
    }
    if !plan.deps.is_empty() {
        let names: Vec<_> = plan.deps.iter().map(|d| d.label()).collect();
        let pm = plan.package_manager.map(|p| p.name()).unwrap_or("?");
        out.push_str(&format!("  - install {} via {pm}{}\n", names.join(", "), if probe.is_root { "" } else { " (sudo)" }));
    }
    out.push_str(&format!("  - set the remote's `[runtime] backend = \"{}\"` (no credentials are copied)\n", plan.runtime_backend));
    match plan.service {
        RemoteServiceKind::Systemd => out.push_str("  - run `ninox service install` (systemd user unit starts the engine)\n"),
        RemoteServiceKind::Launcher => {
            out.push_str("  - no systemd user session: keep the engine running in a supervised tmux session instead\n")
        }
    }
    out.push_str("  - enable remote machines locally and track a remote orchestrator\n");
    if plan.needs_login {
        out.push_str("  - Claude is not logged in on the remote: you'll log in there once setup finishes\n");
    }
    for b in &plan.blockers {
        out.push_str(&format!("  ! {b}\n"));
    }
    out
}

/// The remote command installing `deps` with `pm`, using sudo unless root.
pub fn install_deps_command(pm: PkgManager, deps: &[Dep], is_root: bool) -> String {
    let pkgs: Vec<&str> = deps.iter().map(|d| d.package(pm)).collect();
    let sudo = if is_root || pm == PkgManager::Brew { "" } else { "sudo -n " };
    let refresh = match pm {
        PkgManager::Apt => format!("{sudo}apt-get update -qq && "),
        _ => String::new(),
    };
    format!("{refresh}{sudo}{} {}", pm.install_prefix(), pkgs.join(" "))
}

/// The remote script building ninox from an archive extracted at `src_dir`
/// (relative to `$HOME`) and installing it to `~/.local/bin/ninox`. Alpha
/// versions are stamped the same way CI does (`stamp-alpha-version.sh`).
pub fn source_build_script(src_dir: &str, version: &str, tmp_name: &str) -> String {
    let stamp = if channel_for_version(version) == UpdateChannel::Alpha {
        format!("scripts/stamp-alpha-version.sh {} && ", shell_quote(version))
    } else {
        String::new()
    };
    let install = remote::stage_and_install_script("target/release/ninox-tui", tmp_name);
    format!(
        "set -e; \
         if ! command -v cargo >/dev/null 2>&1 && [ ! -x \"$HOME/.cargo/bin/cargo\" ]; then \
           curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none; \
         fi; \
         . \"$HOME/.cargo/env\" 2>/dev/null || true; \
         cd \"$HOME/{src_dir}\" && {stamp}cargo build --release -p ninox-tui && {install}"
    )
}

/// `existing` (the remote's config.toml, if any) with the allowlisted
/// `[runtime] backend` set, every other setting left as it was. Never
/// touches credentials: nothing but this one key is ever written.
pub fn merge_remote_config(existing: Option<&str>, plan: &Plan) -> Result<String> {
    let mut doc: toml::Table = match existing.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => text.parse().context("the remote's config.toml doesn't parse; leaving it alone")?,
        None => toml::Table::new(),
    };
    let runtime = doc.entry("runtime").or_insert_with(|| toml::Value::Table(toml::Table::new()));
    runtime
        .as_table_mut()
        .context("the remote's `runtime` setting isn't a table")?
        .insert("backend".into(), toml::Value::String(plan.runtime_backend.into()));
    Ok(toml::to_string(&doc)?)
}

/// Where the remote ninox reads its config, relative to `$HOME`.
pub fn remote_config_rel_path(os: &str) -> &'static str {
    if os == "macos" {
        "Library/Application Support/ninox/config.toml"
    } else {
        ".config/ninox/config.toml"
    }
}

/// Writes the merged config. `ninox config set` is orchestrator-only, so
/// the file is read and written directly over ssh.
pub fn write_remote_config(target: &str, control_path: &Path, probe: &RemoteProbe, plan: &Plan) -> Result<()> {
    let rel = remote_config_rel_path(&probe.os);
    let read = remote::run_remote_shell(target, control_path, &format!("cat \"$HOME/{rel}\" 2>/dev/null || true"))?;
    let existing = String::from_utf8_lossy(&read.stdout).into_owned();
    let merged = merge_remote_config(Some(&existing), plan)?;
    let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or(".");
    let write = format!("mkdir -p \"$HOME/{dir}\" && cat > \"$HOME/{rel}\"");
    use std::io::Write;
    let mut child = Command::new("ssh")
        .arg("-S")
        .arg(control_path)
        .args(["-o", "BatchMode=yes", "--"])
        .arg(target)
        .arg(format!("sh -lc {}", shell_quote(&write)))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run ssh")?;
    child.stdin.take().context("no stdin")?.write_all(merged.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "writing the remote config failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// Starts (idempotently) a tmux session on the remote that runs the
/// headless engine in a restart loop. The engine spawns ptyd itself.
pub fn launcher_start_command() -> String {
    "tmux -L ninox-engine has-session -t ninox-engine 2>/dev/null || \\
     tmux -L ninox-engine new-session -d -s ninox-engine \
     'while true; do \"$HOME/.local/bin/ninox\" --headless >> \"$HOME/.local/state/ninox/engine.log\" 2>&1; sleep 5; done'"
        .to_string()
}

/// Kills any engine and its launcher session so the next start execs the
/// installed binary. ptyd is a separate process and keeps its panes.
pub fn launcher_restart_command() -> String {
    format!(
        "tmux -L ninox-engine kill-session -t ninox-engine 2>/dev/null; pkill -f '[n]inox --headless' 2>/dev/null; \
         sleep 1; mkdir -p \"$HOME/.local/state/ninox\" && {}",
        launcher_start_command()
    )
}

/// Makes sure the engine is running under the recorded service: a launcher
/// is only created if missing; `restart` also re-execs a live engine.
pub fn restart_engine(target: &str, control_path: &Path, kind: RemoteServiceKind, restart: bool) -> Result<()> {
    let cmd = match kind {
        RemoteServiceKind::Systemd => return remote::restart_remote_engine_service(target, control_path),
        RemoteServiceKind::Launcher if restart => launcher_restart_command(),
        RemoteServiceKind::Launcher => {
            format!("mkdir -p \"$HOME/.local/state/ninox\" && {}", launcher_start_command())
        }
    };
    let out = remote::run_remote_shell(target, control_path, &cmd)?;
    ensure!(out.status.success(), "couldn't start the engine on {target}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// What a connected remote needs, from [`CHECK_SCRIPT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteState {
    Healthy,
    EngineDown,
    /// Something that takes an install to fix.
    NeedsRepair(String),
}

pub const CHECK_SCRIPT: &str = r#"
if [ -x "$HOME/.local/bin/ninox" ]; then echo "binary=1"; else echo "binary=0"; fi
for t in tmux git; do
  if command -v $t >/dev/null 2>&1; then echo "have_$t=1"; else echo "have_$t=0"; fi
done
if ! command -v pgrep >/dev/null 2>&1; then echo "engine=unknown"
elif pgrep -f '[n]inox --headless' >/dev/null 2>&1; then echo "engine=1"
else echo "engine=0"; fi
"#;

pub fn classify_remote(stdout: &str) -> RemoteState {
    let kv: std::collections::HashMap<&str, &str> =
        stdout.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim(), v.trim())).collect();
    let on = |k: &str| kv.get(k) == Some(&"1");
    let missing: Vec<&str> = [("binary", "the ninox binary"), ("have_tmux", "tmux"), ("have_git", "git")]
        .iter()
        .filter(|(k, _)| !on(k))
        .map(|(_, label)| *label)
        .collect();
    if !missing.is_empty() {
        return RemoteState::NeedsRepair(format!("missing {}", missing.join(", ")));
    }
    // Without pgrep the engine can't be observed, and restarting a healthy one every pass is worse than missing a dead one.
    if kv.get("engine") == Some(&"0") { RemoteState::EngineDown } else { RemoteState::Healthy }
}

pub fn check_remote(target: &str, control_path: &Path) -> Result<RemoteState> {
    let out = remote::run_remote_shell(target, control_path, CHECK_SCRIPT)?;
    ensure!(out.status.success(), "checking {target} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(classify_remote(&String::from_utf8_lossy(&out.stdout)))
}

/// What the background reconciler does for a remote in `state`: restarts
/// are automatic, anything needing an install is surfaced instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconcile {
    Nothing,
    Restart(RemoteServiceKind),
    NeedsRepair(String),
}

pub fn reconcile_action(state: &RemoteState, recorded: Option<RemoteServiceKind>) -> Reconcile {
    match (state, recorded) {
        (RemoteState::Healthy, _) => Reconcile::Nothing,
        (RemoteState::EngineDown, Some(kind)) => Reconcile::Restart(kind),
        (RemoteState::EngineDown, None) => Reconcile::NeedsRepair("engine is down and no service is recorded".into()),
        (RemoteState::NeedsRepair(why), _) => Reconcile::NeedsRepair(why.clone()),
    }
}

/// Finds a local checkout containing `commit`: `override_path` first, then
/// the current directory's repository.
pub fn resolve_source_checkout(override_path: Option<&Path>, commit: &str) -> Result<PathBuf> {
    let candidates: Vec<PathBuf> = match override_path {
        Some(p) => vec![p.to_path_buf()],
        None => vec![std::env::current_dir()?],
    };
    ensure!(commit != "unknown", "this binary doesn't record the commit it was built from, so it can't be rebuilt from source");
    for dir in &candidates {
        let has_commit = Command::new("git")
            .args(["-C"])
            .arg(dir)
            .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if has_commit {
            return Ok(dir.clone());
        }
    }
    bail!(
        "no local checkout containing commit {commit} found (looked in {}); pass --source <checkout>",
        candidates.iter().map(|c| c.display().to_string()).collect::<Vec<_>>().join(", ")
    )
}

// ---------------------------------------------------------------------------
// ssh wrappers
// ---------------------------------------------------------------------------

pub fn run_probe(target: &str, control_path: &Path) -> Result<RemoteProbe> {
    let out = remote::run_remote_shell(target, control_path, PROBE_SCRIPT)?;
    ensure!(out.status.success(), "probing {target} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    let mut probe = parse_probe(&String::from_utf8_lossy(&out.stdout))?;
    probe.ninox_version = remote::probe_remote_version(target, control_path)?;
    Ok(probe)
}

pub fn install_deps(target: &str, control_path: &Path, probe: &RemoteProbe, deps: &[Dep]) -> Result<()> {
    let pm = probe.pkg_manager.context("no package manager to install dependencies with")?;
    let out = remote::run_remote_shell(target, control_path, &install_deps_command(pm, deps, probe.is_root))?;
    ensure!(out.status.success(), "installing dependencies on {target} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// Builds ninox on `target` from `git archive <commit>` of `checkout`.
pub fn build_on_remote(
    target: &str,
    control_path: &Path,
    checkout: &Path,
    commit: &str,
    version: &str,
) -> Result<()> {
    let src_dir = format!(".cache/ninox-src/{commit}");
    let prep = format!("rm -rf \"$HOME/{src_dir}\" && mkdir -p \"$HOME/{src_dir}\"");
    let out = remote::run_remote_shell(target, control_path, &prep)?;
    ensure!(out.status.success(), "couldn't create the build directory on {target}");

    let mut archive = Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["archive", "--format=tar", commit])
        .stdout(Stdio::piped())
        .spawn()
        .context("failed to run git archive")?;
    let extract = Command::new("ssh")
        .arg("-S")
        .arg(control_path)
        .args(["-o", "BatchMode=yes", "--"])
        .arg(target)
        .arg(format!("sh -lc {}", shell_quote(&format!("tar -x -C \"$HOME/{src_dir}\""))))
        .stdin(archive.stdout.take().context("git archive had no stdout")?)
        .output()
        .context("failed to stream the source archive")?;
    ensure!(archive.wait()?.success(), "git archive {commit} failed in {}", checkout.display());
    ensure!(extract.status.success(), "extracting the source on {target} failed: {}", String::from_utf8_lossy(&extract.stderr).trim());

    let script = source_build_script(&src_dir, version, &remote::install_tmp_name());
    let build = remote::run_remote_shell(target, control_path, &script)?;
    ensure!(build.status.success(), "building ninox on {target} failed: {}", String::from_utf8_lossy(&build.stderr).trim());
    Ok(())
}

/// Claude's login state on the remote, re-checked without printing anything.
pub fn claude_logged_in(target: &str, control_path: &Path) -> bool {
    remote::run_remote_shell(target, control_path, PROBE_SCRIPT)
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_probe(&String::from_utf8_lossy(&o.stdout)).ok())
        .is_some_and(|p| p.claude_logged_in)
}

/// The interactive login: inherits this terminal so the user completes the
/// browser/device step themselves. Nothing is read back.
pub fn run_claude_login(target: &str, control_path: &Path) -> Result<bool> {
    let status = Command::new("ssh")
        .arg("-t")
        .arg("-S")
        .arg(control_path)
        .arg("--")
        .arg(target)
        .arg("sh -lc 'export PATH=\"$HOME/.local/bin:$PATH\"; claude auth login'")
        .status()
        .context("failed to run ssh")?;
    Ok(status.success())
}

/// The exact command to finish login by hand.
pub fn login_command(target: &str) -> String {
    format!("ssh -t {target} claude auth login")
}

pub fn local_backend(cfg: &AppConfig) -> crate::runtime::Backend {
    cfg.runtime.backend
}

#[cfg(test)]
mod tests {
    #[test]
    fn config_merge_sets_only_the_backend_and_keeps_the_rest() {
        let plan = build_plan(&probe(), &ctx("linux", "x86_64", "1.2.0"));
        let fresh = merge_remote_config(None, &plan).unwrap();
        assert_eq!(fresh.parse::<toml::Table>().unwrap()["runtime"]["backend"].as_str(), Some("ptyd"));
        let merged = merge_remote_config(Some("[runtime]\nbackend = \"tmux\"\n[tui]\nfoo = 1\n"), &plan).unwrap();
        let t: toml::Table = merged.parse().unwrap();
        assert_eq!(t["runtime"]["backend"].as_str(), Some("ptyd"));
        assert_eq!(t["tui"]["foo"].as_integer(), Some(1));
        assert!(merge_remote_config(Some("not = [toml"), &plan).is_err());
    }

    #[test]
    fn config_path_follows_the_remote_os() {
        assert_eq!(remote_config_rel_path("linux"), ".config/ninox/config.toml");
        assert!(remote_config_rel_path("macos").starts_with("Library/"));
    }

    use super::*;
    use crate::runtime::Backend;

    const LINUX_PROBE: &str = "uname=Linux x86_64\ndistro=ubuntu\npkg=apt-get\nuid=1000\nsudo=1\nsystemd_user=0\n\
        have_tmux=0\nhave_git=1\nhave_curl=1\nhave_python3=1\nhave_jq=0\nhave_cc=1\nhave_cmake=0\nhave_pkg_config=0\nhave_openssl=0\nclaude=1\nclaude_login=0\n";

    fn probe() -> RemoteProbe {
        parse_probe(LINUX_PROBE).unwrap()
    }

    fn ctx(os: &'static str, arch: &'static str, version: &'static str) -> PlanContext<'static> {
        PlanContext { local_os: os, local_arch: arch, local_version: version, local_backend: Backend::Ptyd }
    }

    #[test]
    fn parses_a_linux_probe() {
        let p = probe();
        assert_eq!((p.os.as_str(), p.arch.as_str()), ("linux", "x86_64"));
        assert_eq!(p.distro.as_deref(), Some("ubuntu"));
        assert_eq!(p.pkg_manager, Some(PkgManager::Apt));
        assert!(p.passwordless_sudo && !p.is_root && !p.systemd_user);
        assert!(!p.has_tmux && p.has_git);
        assert!(p.claude_installed && !p.claude_logged_in);
    }

    #[test]
    fn normalizes_arm64_and_ignores_unknown_lines() {
        let p = parse_probe("noise\nuname=Darwin arm64\nuid=0\n").unwrap();
        assert_eq!((p.os.as_str(), p.arch.as_str()), ("macos", "aarch64"));
        assert!(p.is_root && p.pkg_manager.is_none());
    }

    #[test]
    fn rejects_a_probe_without_uname() {
        assert!(parse_probe("sudo=1\n").is_err());
        assert!(parse_probe("uname=Linux\n").is_err());
    }

    #[test]
    fn artifact_selection_follows_os_arch_and_channel() {
        let a = select_artifact("linux", "x86_64", "1.2.0-alpha.31").unwrap();
        assert_eq!(a.package, "ninox-linux-alpha");
        assert_eq!(a.channel, UpdateChannel::Alpha);
        assert!(a.asset.contains("1.2.0-alpha.31") && a.asset.contains(a.triple));
        let s = select_artifact("linux", "x86_64", "1.2.0").unwrap();
        assert_eq!(s.channel, UpdateChannel::Stable);
        assert_ne!(s.package, a.package);
        assert!(select_artifact("freebsd", "x86_64", "1.2.0").is_none());
    }

    #[test]
    fn version_match_is_exact() {
        assert!(version_matches(Some("1.2.0"), "1.2.0"));
        assert!(!version_matches(Some("1.2.0-alpha.1"), "1.2.0"));
        assert!(!version_matches(None, "1.2.0"));
    }

    #[test]
    fn cross_platform_plan_prefers_the_prebuilt_and_adds_build_deps() {
        let plan = build_plan(&probe(), &ctx("macos", "aarch64", "1.2.0-alpha.31"));
        assert!(matches!(plan.binary, BinaryPlan::Prebuilt(_)));
        assert!(plan.deps.contains(&Dep::Tmux) && plan.deps.contains(&Dep::Compiler) && plan.deps.contains(&Dep::Jq));
        assert!(!plan.deps.contains(&Dep::Git));
        assert!(plan.blockers.is_empty());
        assert_eq!(plan.service, RemoteServiceKind::Launcher);
        assert!(plan.needs_login);
    }

    #[test]
    fn same_platform_copies_the_local_binary_and_only_needs_tmux() {
        let plan = build_plan(&probe(), &ctx("linux", "x86_64", "1.2.0"));
        assert_eq!(plan.binary, BinaryPlan::CopyLocal);
        assert_eq!(plan.deps, vec![Dep::Tmux]);
    }

    #[test]
    fn matching_version_skips_the_binary() {
        let mut p = probe();
        p.ninox_version = Some("1.2.0".into());
        assert_eq!(build_plan(&p, &ctx("macos", "aarch64", "1.2.0")).binary, BinaryPlan::AlreadyCurrent);
    }

    #[test]
    fn unsupported_arch_falls_back_to_source_build() {
        let mut p = probe();
        p.arch = "riscv64".into();
        assert_eq!(build_plan(&p, &ctx("macos", "aarch64", "1.2.0")).binary, BinaryPlan::SourceBuild);
    }

    #[test]
    fn missing_deps_without_sudo_block_the_plan() {
        let mut p = probe();
        p.passwordless_sudo = false;
        let plan = build_plan(&p, &ctx("linux", "x86_64", "1.2.0"));
        assert_eq!(plan.blockers.len(), 1);
        assert!(plan.blockers[0].contains("tmux") && plan.blockers[0].contains("sudo"));
        p.is_root = true;
        assert!(build_plan(&p, &ctx("linux", "x86_64", "1.2.0")).blockers.is_empty());
    }

    #[test]
    fn systemd_hosts_get_the_service_step_and_logged_in_hosts_skip_login() {
        let mut p = probe();
        p.systemd_user = true;
        p.claude_logged_in = true;
        let plan = build_plan(&p, &ctx("linux", "x86_64", "1.2.0"));
        assert_eq!(plan.service, RemoteServiceKind::Systemd);
        assert!(!plan.needs_login);
    }

    #[test]
    fn local_tmux_backend_is_carried_and_everything_else_is_ptyd() {
        assert_eq!(runtime_backend_value(Backend::Tmux), "tmux");
        assert_eq!(runtime_backend_value(Backend::Ptyd), "ptyd");
        assert_eq!(runtime_backend_value(Backend::Remote), "ptyd");
    }

    #[test]
    fn deps_command_uses_sudo_unless_root() {
        let cmd = install_deps_command(PkgManager::Apt, &[Dep::Tmux, Dep::Compiler], false);
        assert!(cmd.starts_with("sudo -n apt-get update -qq && sudo -n DEBIAN_FRONTEND"), "{cmd}");
        assert!(cmd.ends_with("tmux build-essential cmake pkg-config libssl-dev"), "{cmd}");
        assert!(!install_deps_command(PkgManager::Apk, &[Dep::Tmux], true).contains("sudo"));
    }

    #[test]
    fn source_build_stamps_only_alpha_versions() {
        let alpha = source_build_script(".cache/s", "1.2.0-alpha.31", ".t");
        assert!(alpha.contains("stamp-alpha-version.sh '1.2.0-alpha.31'"));
        assert!(alpha.contains("cargo build --release -p ninox-tui"));
        assert!(!source_build_script(".cache/s", "1.2.0", ".t").contains("stamp-alpha"));
    }

    #[test]
    fn rendered_plan_lists_changes_blockers_and_login() {
        let mut p = probe();
        p.passwordless_sudo = false;
        let plan = build_plan(&p, &ctx("linux", "x86_64", "1.2.0"));
        let text = render_plan("box", &p, &plan, "1.2.0");
        assert!(text.contains("copy this machine's ninox 1.2.0"));
        assert!(text.contains("runtime] backend = \"ptyd\""));
        assert!(text.contains("! missing tmux"));
        assert!(text.contains("not logged in"));
        assert!(text.contains("probe: root="));
        assert!(text.contains("sudo=no"));
    }

    #[test]
    fn classify_checks_installs_before_the_engine() {
        let ok = "binary=1\nhave_tmux=1\nhave_git=1\nengine=1\n";
        assert_eq!(classify_remote(ok), RemoteState::Healthy);
        assert_eq!(classify_remote(&ok.replace("engine=1", "engine=0")), RemoteState::EngineDown);
        let replaced_pod = "binary=1\nhave_tmux=0\nhave_git=0\nengine=0\n";
        assert_eq!(classify_remote(replaced_pod), RemoteState::NeedsRepair("missing tmux, git".into()));
        assert!(matches!(classify_remote("binary=0\n"), RemoteState::NeedsRepair(_)));
        let no_pgrep = "binary=1\nhave_tmux=1\nhave_git=1\nengine=unknown\n";
        assert_eq!(classify_remote(no_pgrep), RemoteState::Healthy, "an unobservable engine must not be restarted");
    }

    #[test]
    fn reconcile_restarts_only_with_a_recorded_service() {
        use RemoteServiceKind::*;
        assert_eq!(reconcile_action(&RemoteState::Healthy, None), Reconcile::Nothing);
        assert_eq!(reconcile_action(&RemoteState::EngineDown, Some(Launcher)), Reconcile::Restart(Launcher));
        assert!(matches!(reconcile_action(&RemoteState::EngineDown, None), Reconcile::NeedsRepair(_)));
        let need = RemoteState::NeedsRepair("missing tmux".into());
        assert_eq!(reconcile_action(&need, Some(Systemd)), Reconcile::NeedsRepair("missing tmux".into()));
    }

    #[test]
    fn launcher_restart_kills_the_session_and_engine_before_starting() {
        let c = launcher_restart_command();
        assert!(c.find("kill-session").unwrap() < c.find("new-session").unwrap());
        assert!(c.contains("pkill -f '[n]inox --headless'"));
    }

    #[test]
    fn engine_checks_cannot_match_their_own_command_line() {
        assert!(CHECK_SCRIPT.contains("pgrep -f '[n]inox --headless'"));
    }

    #[test]
    fn launcher_is_idempotent_and_supervised() {
        let c = launcher_start_command();
        assert!(c.contains("has-session -t ninox-engine") && c.contains("||"));
        assert!(c.contains("while true") && c.contains("--headless") && c.contains("sleep 5"));
    }

    #[test]
    fn login_command_is_exact() {
        assert_eq!(login_command("me@box"), "ssh -t me@box claude auth login");
    }
}
