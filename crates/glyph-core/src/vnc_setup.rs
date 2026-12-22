//! One-click VNC for Linux servers.
//!
//! [`probe`] finds out what a server has: its system, package manager, desktops,
//! and whether a VNC server is installed, works and has an update. [`plan`] turns
//! that into what can be offered: showing the screen that is already there
//! (x11vnc), or a separate desktop of its own (TigerVNC's Xvnc), each with the
//! installs and updates it needs. Nothing is installed or updated here unless the
//! caller runs a [`Step`], which the desktop app does only after the user agreed.
//!
//! A started VNC server listens on 127.0.0.1 only, so it is reached through the
//! SSH connection, and asks for a password Glyph made for this start. It stops by
//! itself: x11vnc when the viewer disconnects (or nobody connects for two
//! minutes), Xvnc ten minutes after the last viewer left.

use crate::ssh::{ExecOptions, SshSession};
use anyhow::{anyhow, bail, Result};
use rand::{rngs::SysRng, TryRng};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Runs on the server as the SSH user; prints `key=value` lines. Reads only.
pub const PROBE_SCRIPT: &str = r#"
say() { printf '%s=%s\n' "$1" "$2"; }
say kernel "$(uname -s)"
say uid "$(id -u)"
say user "$(id -un)"
if [ -r /etc/os-release ]; then
  . /etc/os-release
  say os_id "${ID:-}"
  say os_like "${ID_LIKE:-}"
  say os_name "${PRETTY_NAME:-}"
fi
if [ "$(id -u)" != 0 ]; then
  if command -v sudo >/dev/null 2>&1 && sudo -n true >/dev/null 2>&1; then say sudo yes; else say sudo no; fi
fi
PM=
for pm in apt-get dnf pacman zypper; do
  if command -v "$pm" >/dev/null 2>&1; then PM=$pm; say pm "$pm"; break; fi
done
tool() {
  if command -v "$2" >/dev/null 2>&1; then
    if "$2" -version </dev/null >/dev/null 2>&1; then say "$1" runs; else say "$1" broken; fi
  else
    say "$1" missing
  fi
}
tool x11vnc x11vnc
tool xvnc Xvnc
if command -v loginctl >/dev/null 2>&1; then
  for s in $(loginctl list-sessions --no-legend 2>/dev/null | awk '{print $1}'); do
    say session "$(loginctl show-session "$s" -p Name -p Type -p Display -p Class -p Active -p Remote -p Desktop 2>/dev/null | tr '\n' '|')"
  done
fi
for x in /tmp/.X11-unix/X*; do
  [ -S "$x" ] && say xdisplay ":${x##*X}"
done
for f in /usr/share/xsessions/*.desktop; do
  [ -f "$f" ] || continue
  say xsession "$(sed -n 's/^Name=//p' "$f" | head -n 1)|$(sed -n 's/^Exec=//p' "$f" | head -n 1)"
done
for f in /usr/share/wayland-sessions/*.desktop; do
  [ -f "$f" ] && say wsession "$(sed -n 's/^Name=//p' "$f" | head -n 1)"
done
getent passwd 2>/dev/null | awk -F: '$3 >= 1000 && $3 < 60000 && $7 !~ /(nologin|false)$/ { print "login_user=" $1 "|" $6 }'
# Update checks read what the package manager has cached (the install step refreshes
# it), never wait for an answer, and give up after 20 seconds (a lock held by
# another update, a key to confirm).
T=
command -v timeout >/dev/null 2>&1 && T="timeout 20"
case "$PM" in
  apt-get) $T apt list --upgradable </dev/null 2>/dev/null | awk -F/ '/^(x11vnc|tigervnc-standalone-server)\//{ print "upgradable=" $1 }' ;;
  dnf) $T dnf -q -C check-update x11vnc tigervnc-server-minimal </dev/null 2>/dev/null | awk 'NF == 3 { sub(/\..*/, "", $1); print "upgradable=" $1 }' ;;
  pacman)
    say pending "$($T pacman -Qu </dev/null 2>/dev/null | grep -vc '\[ignored\]')"
    $T pacman -Qu x11vnc tigervnc </dev/null 2>/dev/null | awk '{ print "upgradable=" $1 }' ;;
  zypper) $T zypper -n -q --no-refresh list-updates </dev/null 2>/dev/null | awk -F'|' 'NF > 4 { gsub(/ /, "", $3); if ($3 == "x11vnc" || $3 == "xorg-x11-Xvnc") print "upgradable=" $3 }' ;;
esac
# Running, not a zombie nobody has collected yet.
alive() { st=$(sed -n 's/^State:[[:space:]]*//p' "/proc/$1/status" 2>/dev/null); [ -n "$st" ] && [ "${st%% *}" != Z ]; }
for d in /tmp/glyph-vnc.*; do
  [ -r "$d/info" ] || continue
  pid=$(sed -n 's/^pid=//p' "$d/info")
  [ -n "$pid" ] && alive "$pid" && say running "dir=$d|$(tr '\n' '|' < "$d/info")"
done
true
"#;

/// The package manager a server uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Apt,
    Dnf,
    Pacman,
    Zypper,
}

impl PackageManager {
    fn from_command(name: &str) -> Option<Self> {
        match name {
            "apt-get" => Some(Self::Apt),
            "dnf" => Some(Self::Dnf),
            "pacman" => Some(Self::Pacman),
            "zypper" => Some(Self::Zypper),
            _ => None,
        }
    }
}

/// Whether a program is there and starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolState {
    #[default]
    Missing,
    /// Installed but does not start, usually because it was built for newer
    /// libraries than the system has.
    Broken,
    Runs,
}

/// A login session that has a graphical display.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GuiSession {
    pub user: String,
    /// `x11`, `wayland`, `tty`, ...
    pub kind: String,
    pub display: String,
    /// `greeter` for a login screen, `user` for a signed-in desktop.
    pub class: String,
    pub active: bool,
    pub remote: bool,
    pub desktop: String,
}

/// A desktop that can run on X11, from `/usr/share/xsessions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XSession {
    pub name: String,
    pub exec: String,
}

/// A VNC server Glyph started earlier that is still running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub dir: String,
    pub mode: String,
    pub port: u16,
    pub user: String,
}

/// What [`PROBE_SCRIPT`] found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Probe {
    pub kernel: String,
    pub is_root: bool,
    pub user: String,
    pub os_id: String,
    pub os_like: Vec<String>,
    pub os_name: String,
    /// The SSH user may run commands as root without a password prompt.
    pub sudo: bool,
    pub pm: Option<PackageManager>,
    pub x11vnc: ToolState,
    pub xvnc: ToolState,
    pub sessions: Vec<GuiSession>,
    pub x_displays: Vec<String>,
    pub xsessions: Vec<XSession>,
    pub wayland_sessions: Vec<String>,
    /// Regular accounts: name and home folder.
    pub login_users: Vec<(String, String)>,
    /// Packages Glyph uses that have an update, as far as the server knows.
    pub upgradable: Vec<String>,
    /// Arch-like systems: updates waiting for the whole system. Installing a single
    /// package then risks a broken mix of old and new libraries.
    pub pending_system_updates: Option<u32>,
    pub running: Vec<Running>,
}

/// Reads the output of [`PROBE_SCRIPT`]. Unknown lines are ignored.
pub fn parse_probe(text: &str) -> Probe {
    let mut p = Probe::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "kernel" => p.kernel = value.to_string(),
            "uid" => p.is_root = value == "0",
            "user" => p.user = value.to_string(),
            "os_id" => p.os_id = value.to_string(),
            "os_like" => p.os_like = value.split_whitespace().map(str::to_string).collect(),
            "os_name" => p.os_name = value.to_string(),
            "sudo" => p.sudo = value == "yes",
            "pm" => p.pm = PackageManager::from_command(value),
            "x11vnc" => p.x11vnc = tool_state(value),
            "xvnc" => p.xvnc = tool_state(value),
            "session" => {
                let f = fields(value);
                let get = |k: &str| f.iter().find(|(a, _)| a == k).map(|(_, b)| b.clone());
                p.sessions.push(GuiSession {
                    user: get("Name").unwrap_or_default(),
                    kind: get("Type").unwrap_or_default(),
                    display: get("Display").unwrap_or_default(),
                    class: get("Class").unwrap_or_default(),
                    active: get("Active").as_deref() == Some("yes"),
                    remote: get("Remote").as_deref() == Some("yes"),
                    desktop: get("Desktop").unwrap_or_default(),
                });
            }
            "xdisplay" => p.x_displays.push(value.to_string()),
            "xsession" => {
                if let Some((name, exec)) = value.split_once('|') {
                    if !exec.trim().is_empty() {
                        p.xsessions.push(XSession {
                            name: name.trim().to_string(),
                            exec: exec.trim().to_string(),
                        });
                    }
                }
            }
            "wsession" => p.wayland_sessions.push(value.to_string()),
            "login_user" => {
                if let Some((name, home)) = value.split_once('|') {
                    p.login_users.push((name.to_string(), home.to_string()));
                }
            }
            "upgradable" => p.upgradable.push(value.to_string()),
            "pending" => p.pending_system_updates = value.parse().ok(),
            "running" => {
                let f = fields(value);
                let get = |k: &str| f.iter().find(|(a, _)| a == k).map(|(_, b)| b.clone());
                if let (Some(dir), Some(port)) =
                    (get("dir"), get("port").and_then(|v| v.parse().ok()))
                {
                    p.running.push(Running {
                        dir,
                        mode: get("mode").unwrap_or_default(),
                        port,
                        user: get("user").unwrap_or_default(),
                    });
                }
            }
            _ => {}
        }
    }
    p
}

fn tool_state(value: &str) -> ToolState {
    match value {
        "runs" => ToolState::Runs,
        "broken" => ToolState::Broken,
        _ => ToolState::Missing,
    }
}

/// `a=1|b=2|` as pairs.
fn fields(value: &str) -> Vec<(String, String)> {
    value
        .split('|')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// How the remote desktop is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// The screen that is already there (a login screen or an X11 desktop), shared
    /// with x11vnc. Someone at the computer sees the same.
    ShareScreen { display: String },
    /// A desktop of its own, in memory, for `user`. Nothing shows on the computer's
    /// screen.
    Separate {
        user: String,
        home: String,
        desktop: XSession,
    },
}

/// What a step does, for the wording of the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Install,
    Update,
    /// Updates every package on the system (Arch-like systems).
    SystemUpgrade,
}

/// A command Glyph would run as root after the user agreed. `command` is what the
/// user is shown and exactly what runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub kind: StepKind,
    pub title: String,
    pub command: String,
}

/// One way to show the server's desktop, with the steps it needs first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub mode: Mode,
    pub title: String,
    pub detail: String,
    /// Needed before it can start.
    pub install: Vec<Step>,
    /// Can be skipped: an update for what is already installed.
    pub update: Vec<Step>,
    /// Something to know before choosing it.
    pub warning: Option<String>,
}

/// Everything the user can choose from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub system: String,
    pub offers: Vec<Offer>,
    /// Why nothing can be offered, if so.
    pub blocked: Option<String>,
    /// Why one kind of offer is missing, to show next to the others.
    pub notes: Vec<String>,
    /// The SSH user is not root, so root steps run through `sudo -n`.
    pub use_sudo: bool,
}

/// Packages that provide a program or desktop, per package manager.
fn packages(pm: PackageManager, what: &str, rhel_like: bool) -> &'static str {
    match (pm, what) {
        (PackageManager::Apt, "x11vnc") => "x11vnc",
        (PackageManager::Apt, "xvnc") => "tigervnc-standalone-server",
        (PackageManager::Apt, "desktop") => "xfce4 dbus-x11",
        (PackageManager::Dnf, "x11vnc") => "x11vnc",
        (PackageManager::Dnf, "xvnc") => "tigervnc-server-minimal",
        (PackageManager::Dnf, "desktop") if rhel_like => "@xfce",
        (PackageManager::Dnf, "desktop") => "@xfce-desktop-environment",
        (PackageManager::Pacman, "x11vnc") => "x11vnc",
        (PackageManager::Pacman, "xvnc") => "tigervnc",
        (PackageManager::Pacman, "desktop") => "xfce4",
        (PackageManager::Zypper, "x11vnc") => "x11vnc",
        (PackageManager::Zypper, "xvnc") => "xorg-x11-Xvnc",
        (PackageManager::Zypper, "desktop") => "-t pattern xfce",
        _ => "",
    }
}

/// The package that [`Probe::upgradable`] reports for a program.
fn update_name(pm: PackageManager, what: &str) -> &'static str {
    packages(pm, what, false)
}

fn install_command(pm: PackageManager, pkgs: &str, needs_epel: bool) -> String {
    match pm {
        PackageManager::Apt => format!(
            "export DEBIAN_FRONTEND=noninteractive && apt-get update && apt-get install -y {pkgs}"
        ),
        PackageManager::Dnf if needs_epel => {
            format!("dnf install -y epel-release && dnf install -y {pkgs}")
        }
        PackageManager::Dnf => format!("dnf install -y {pkgs}"),
        // Arch-like systems are upgraded as a whole. Installing one package without
        // a full upgrade can bring a build for newer libraries than the system has
        // (it then does not start), or fail when the package lists are old.
        PackageManager::Pacman => format!("pacman -Syu --needed --noconfirm {pkgs}"),
        PackageManager::Zypper => format!("zypper --non-interactive install {pkgs}"),
    }
}

fn update_command(p: &Probe, pm: PackageManager, pkgs: &str) -> (StepKind, String) {
    match pm {
        PackageManager::Apt => (
            StepKind::Update,
            format!(
                "export DEBIAN_FRONTEND=noninteractive && apt-get update && apt-get install -y --only-upgrade {pkgs}"
            ),
        ),
        PackageManager::Dnf => (StepKind::Update, format!("dnf upgrade -y {pkgs}")),
        PackageManager::Pacman => {
            let _ = p;
            (StepKind::SystemUpgrade, "pacman -Syu --noconfirm".to_string())
        }
        PackageManager::Zypper => (
            StepKind::Update,
            format!("zypper --non-interactive update {pkgs}"),
        ),
    }
}

/// The step that makes `what` usable, if it is missing or broken.
fn install_step(p: &Probe, pm: PackageManager, what: &str, state: ToolState) -> Option<Step> {
    let rhel_like = p.os_like.iter().any(|l| l == "rhel" || l == "centos") && p.os_id != "fedora";
    let pkgs = packages(pm, what, rhel_like);
    let label = match what {
        "x11vnc" => "x11vnc",
        "xvnc" => "TigerVNC (Xvnc)",
        _ => "the Xfce desktop",
    };
    let needs_epel = rhel_like && what != "xvnc";
    match state {
        ToolState::Runs => None,
        ToolState::Missing => {
            let command = install_command(pm, pkgs, needs_epel);
            let system = pm == PackageManager::Pacman;
            Some(Step {
                kind: if system {
                    StepKind::SystemUpgrade
                } else {
                    StepKind::Install
                },
                title: if system {
                    match p.pending_system_updates {
                        Some(n) if n > 0 => format!(
                            "Update the whole system ({n} updates waiting) and install {label}"
                        ),
                        _ => format!("Update the whole system and install {label}"),
                    }
                } else {
                    format!("Install {label}")
                },
                command,
            })
        }
        // Installed but does not start: on Arch-like systems the cure is a full
        // upgrade; elsewhere reinstalling brings matching libraries.
        ToolState::Broken => Some(match pm {
            PackageManager::Pacman => Step {
                kind: StepKind::SystemUpgrade,
                title: format!(
                    "Update the whole system, so that {label} matches its libraries again"
                ),
                command: "pacman -Syu --noconfirm".to_string(),
            },
            _ => Step {
                kind: StepKind::Install,
                title: format!("Reinstall {label}, which does not start"),
                command: match pm {
                    PackageManager::Apt => format!(
                        "export DEBIAN_FRONTEND=noninteractive && apt-get update && apt-get install -y --reinstall {pkgs}"
                    ),
                    PackageManager::Dnf => format!("dnf reinstall -y {pkgs}"),
                    PackageManager::Zypper => {
                        format!("zypper --non-interactive install -f {pkgs}")
                    }
                    PackageManager::Pacman => unreachable!(),
                },
            },
        }),
    }
}

fn update_step(p: &Probe, pm: PackageManager, what: &str, state: ToolState) -> Option<Step> {
    let name = update_name(pm, what);
    if state != ToolState::Runs || !p.upgradable.iter().any(|u| u == name) {
        return None;
    }
    let (kind, command) = update_command(p, pm, name);
    let label = if what == "x11vnc" {
        "x11vnc"
    } else {
        "TigerVNC (Xvnc)"
    };
    Some(Step {
        kind,
        title: if kind == StepKind::SystemUpgrade {
            format!("Update the whole system, which includes a newer {label}")
        } else {
            format!("Update {label} to its newest version")
        },
        command,
    })
}

/// What can be offered for a probed server.
pub fn plan(p: &Probe) -> Plan {
    let system = if p.os_name.is_empty() {
        p.kernel.clone()
    } else {
        p.os_name.clone()
    };
    let mut plan = Plan {
        system,
        offers: Vec::new(),
        blocked: None,
        notes: Vec::new(),
        use_sudo: !p.is_root,
    };
    if p.kernel != "Linux" {
        plan.blocked = Some(format!(
            "Start VNC works on Linux servers. This server runs {}. Start a VNC server there yourself, then use Connect VNC.",
            if p.kernel.is_empty() { "an unknown system" } else { &p.kernel }
        ));
        return plan;
    }
    if !p.is_root && !p.sudo {
        plan.blocked = Some(format!(
            "Glyph needs to run commands as root, and {} cannot use sudo without a password. Sign in as root, or allow sudo without a password for this user, then try again.",
            if p.user.is_empty() { "this user" } else { &p.user }
        ));
        return plan;
    }
    let Some(pm) = p.pm else {
        plan.blocked = Some(
            "No supported package manager (apt, dnf, pacman or zypper) was found, so Glyph cannot install a VNC server here.".into(),
        );
        return plan;
    };

    // 1. The screen that is already there: an X11 display with a login screen or a
    //    signed-in desktop. A signed-in desktop comes first.
    let mut x11: Vec<&GuiSession> = p
        .sessions
        .iter()
        .filter(|s| s.kind == "x11" && s.display.starts_with(':') && !s.remote)
        .collect();
    x11.sort_by_key(|s| (s.class != "user", !s.active));
    if let Some(s) = x11.first() {
        let greeter = s.class == "greeter";
        let mut offer = Offer {
            mode: Mode::ShareScreen {
                display: s.display.clone(),
            },
            title: if greeter {
                "Show the login screen".into()
            } else {
                format!("Show {}'s desktop", s.user)
            },
            detail: format!(
                "Shares display {} with x11vnc. Anyone at the computer sees the same screen.",
                s.display
            ),
            install: Vec::new(),
            update: Vec::new(),
            warning: None,
        };
        offer
            .install
            .extend(install_step(p, pm, "x11vnc", p.x11vnc));
        offer.update.extend(update_step(p, pm, "x11vnc", p.x11vnc));
        if greeter && !p.wayland_sessions.is_empty() && p.xsessions.is_empty() {
            offer.warning = Some(
                "After you sign in, this desktop runs on Wayland, which x11vnc cannot show. The connection then ends; use a separate desktop instead.".into(),
            );
        }
        plan.offers.push(offer);
    } else if p.sessions.iter().any(|s| s.kind == "wayland") {
        plan.notes.push(
            "The desktop on the screen uses Wayland, which a VNC server cannot share without someone at the computer approving it.".into(),
        );
    }

    // 2. A desktop of its own, for a regular account.
    let user = if p.is_root {
        p.login_users.first().cloned()
    } else {
        p.login_users.iter().find(|(n, _)| *n == p.user).cloned()
    };
    match user {
        None => plan.notes.push(
            "A separate desktop needs a regular user account to run as; this server has none."
                .into(),
        ),
        Some((user, home)) => {
            // A desktop that can run on X11, or Xfce installed for the purpose.
            let desktop = p.xsessions.first().cloned();
            let mut offer = Offer {
                mode: Mode::Separate {
                    user: user.clone(),
                    home,
                    desktop: desktop.clone().unwrap_or(XSession {
                        name: "Xfce Session".into(),
                        exec: "startxfce4".into(),
                    }),
                },
                title: format!("Open a separate desktop for {user}"),
                detail: format!(
                    "Starts {} in its own display with TigerVNC. Nothing shows on the computer's screen. It closes 10 minutes after you disconnect.",
                    desktop.as_ref().map_or("Xfce", |d| d.name.as_str())
                ),
                install: Vec::new(),
                update: Vec::new(),
                warning: None,
            };
            offer.install.extend(install_step(p, pm, "xvnc", p.xvnc));
            if desktop.is_none() {
                offer
                    .install
                    .extend(install_step(p, pm, "desktop", ToolState::Missing));
            }
            offer.update.extend(update_step(p, pm, "xvnc", p.xvnc));
            if p.sessions
                .iter()
                .any(|s| s.user == user && s.class == "user")
            {
                offer.warning = Some(format!(
                    "{user} is also signed in on the computer itself. Some desktops do not cope with two sessions of the same user at once."
                ));
            }
            plan.offers.push(offer);
        }
    }

    // Two pacman steps that both upgrade the whole system are one step.
    for offer in &mut plan.offers {
        merge_pacman_steps(&mut offer.install);
    }
    if plan.offers.is_empty() {
        plan.blocked = Some(plan.notes.join(" "));
    }
    plan
}

fn merge_pacman_steps(steps: &mut Vec<Step>) {
    let pacman: Vec<&Step> = steps
        .iter()
        .filter(|s| s.command.starts_with("pacman -S"))
        .collect();
    if pacman.len() < 2 {
        return;
    }
    let mut pkgs: Vec<String> = Vec::new();
    for s in &pacman {
        for word in s.command.split_whitespace().skip(1) {
            if !word.starts_with('-') && !pkgs.iter().any(|p| p == word) {
                pkgs.push(word.to_string());
            }
        }
    }
    // Every pacman step is a full upgrade; one is enough.
    let merged = Step {
        kind: StepKind::SystemUpgrade,
        title: "Update the whole system and install what is needed".into(),
        command: format!("pacman -Syu --needed --noconfirm {}", pkgs.join(" ")),
    };
    steps.retain(|s| !s.command.starts_with("pacman -S"));
    steps.insert(0, merged);
}

/// `'text'` for `sh`, safe for any text.
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Runs a script with `sh`, as root: through `sudo -n` for a non-root SSH user.
fn as_root(script: &str, use_sudo: bool) -> String {
    if use_sudo {
        format!("sudo -n sh -c {}", sh_quote(script))
    } else {
        format!("sh -c {}", sh_quote(script))
    }
}

/// Finds a free port 5900-5999. `alive` treats a zombie (a process that ended but was
/// not collected, as under a container's minimal init) as stopped.
const FREE_PORT: &str = r#"
alive() { st=$(sed -n 's/^State:[[:space:]]*//p' "/proc/$1/status" 2>/dev/null); [ -n "$st" ] && [ "${st%% *}" != Z ]; }
in_use() {
  hex=$(printf '%04X' "$1")
  awk -v h=":$hex" '$4 == "0A" && substr($2, length($2) - 4) == h { found = 1 } END { exit !found }' /proc/net/tcp /proc/net/tcp6 2>/dev/null
}
P=
for p in $(seq 5900 5999); do
  if ! in_use "$p"; then P=$p; break; fi
done
[ -n "$P" ] || { echo "error=No free port between 5900 and 5999"; exit 1; }
"#;

/// Removes the folders of servers that stopped by themselves, password files included.
const CLEAN_STALE: &str = r#"
for old in /tmp/glyph-vnc.*; do
  [ -O "$old" ] || continue
  op=$(sed -n 's/^pid=//p' "$old/info" 2>/dev/null)
  if [ -z "$op" ] || ! alive "$op"; then rm -rf "$old"; fi
done
"#;

/// The X server's own access file for a display, from its `-auth` argument. x11vnc's
/// `-auth guess` needs `netstat`, which many systems no longer have.
const XAUTH: &str = r#"
xauth_of() {
  n=${1#:}
  n=${n%%.*}
  xp=$(ss -xlpn 2>/dev/null | awk -v s="/tmp/.X11-unix/X$n" '$5 == s && match($0, /pid=[0-9]+/) { print substr($0, RSTART + 4, RLENGTH - 4); exit }')
  [ -n "$xp" ] || xp=$(pgrep -o -x Xorg 2>/dev/null)
  [ -n "$xp" ] && [ -r "/proc/$xp/cmdline" ] && tr '\0' '\n' < "/proc/$xp/cmdline" | awk 'prev == "-auth" { print; exit } { prev = $0 }'
}
"#;

const WAIT_FOR_PORT: &str = r#"
i=0
while ! in_use "$P"; do
  i=$((i + 1))
  if [ "$i" -gt 30 ] || ! alive "$pid"; then
    echo "error=The VNC server did not start."
    tail -n 15 "$D/log" 2>/dev/null | sed 's/^/log=/'
    exit 1
  fi
  sleep 0.5
done
"#;

/// Waits in the background for the VNC server to exit, however that happens, then
/// stops what was left running on a separate desktop's display and removes the folder
/// with the password file. Only this user's processes are touched (`-O`, `Uid:`).
/// An `ssh-agent` the desktop started hides its environment, so its pid is noted from
/// the desktop's `SSH_AGENT_PID` while the session runs. Started as
/// `setsid sh -c "$W" glyph-vnc-watch <dir> <pid> <display or empty>`.
const WATCH: &str = r#"W='d=$1; pid=$2; disp=$3; agents=
alive() { st=$(sed -n "s/^State:[[:space:]]*//p" "/proc/$1/status" 2>/dev/null); [ -n "$st" ] && [ "${st%% *}" != Z ]; }
mine() {
  for e in /proc/[0-9]*/environ; do
    [ -O "$e" ] || continue
    v=$(tr "\000" "\n" < "$e" 2>/dev/null) || continue
    printf "%s\n" "$v" | grep -qx "DISPLAY=$disp" || continue
    p=${e%/environ}
    echo "${p#/proc/} $(printf "%s\n" "$v" | sed -n "s/^SSH_AGENT_PID=//p")"
  done
}
while alive "$pid"; do
  if [ -n "$disp" ]; then
    for a in $(mine | awk "NF > 1 { print \$2 }"); do
      case " $agents " in *" $a "*) ;; *) agents="$agents $a" ;; esac
    done
  fi
  sleep 5
done
if [ -n "$disp" ]; then
  for p in $(mine | awk "{ print \$1 }"); do kill "$p" 2>/dev/null; done
  me=$(id -u)
  for a in $agents; do
    [ "$(cat "/proc/$a/comm" 2>/dev/null)" = ssh-agent ] || continue
    [ "$(awk "/^Uid:/ { print \$2 }" "/proc/$a/status" 2>/dev/null)" = "$me" ] && kill "$a" 2>/dev/null
  done
fi
rm -rf "$d"'
"#;

fn octal(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("\\{b:03o}")).collect()
}

/// The script that starts a VNC server for `mode`. `password_file` is the 8-byte
/// file `vncpasswd` would write for the password. Prints `started=<dir>|<port>`.
pub fn start_script(mode: &Mode, password_file: &[u8; 8]) -> String {
    let setup = format!(
        "{FREE_PORT}{CLEAN_STALE}D=$(mktemp -d /tmp/glyph-vnc.XXXXXX) || exit 1\nchmod 700 \"$D\"\nprintf '{}' > \"$D/pw\"\nchmod 600 \"$D/pw\"\n",
        octal(password_file)
    );
    match mode {
        Mode::ShareScreen { display } => format!(
            "{setup}{XAUTH}A=$(xauth_of {d})\nsetsid x11vnc -display {d} -auth \"${{A:-guess}}\" -localhost -rfbport \"$P\" -rfbauth \"$D/pw\" -once -timeout 120 -noxdamage -o \"$D/log\" </dev/null >/dev/null 2>&1 &\npid=$!\nprintf 'mode=share\\nport=%s\\npid=%s\\ndisplay=%s\\nuser=%s\\n' \"$P\" \"$pid\" {d} \"$(id -un)\" > \"$D/info\"\n{WAIT_FOR_PORT}{WATCH}setsid sh -c \"$W\" glyph-vnc-watch \"$D\" \"$pid\" '' </dev/null >/dev/null 2>&1 &\necho \"started=$D|$P\"\n",
            d = sh_quote(display),
        ),
        Mode::Separate {
            user,
            home,
            desktop,
        } => {
            let inner = format!(
                r#"{setup}N=
for n in $(seq 10 99); do
  if [ ! -e "/tmp/.X11-unix/X$n" ] && [ ! -e "/tmp/.X$n-lock" ]; then N=$n; break; fi
done
[ -n "$N" ] || {{ echo "error=No free X display"; exit 1; }}
setsid Xvnc ":$N" -localhost -rfbport "$P" -rfbauth "$D/pw" -SecurityTypes VncAuth -geometry 1600x900 -depth 24 -MaxDisconnectionTime 600 -AlwaysShared </dev/null >"$D/log" 2>&1 &
pid=$!
printf 'mode=separate\nport=%s\npid=%s\ndisplay=:%s\nuser=%s\n' "$P" "$pid" "$N" "$(id -un)" > "$D/info"
{WAIT_FOR_PORT}cd "$HOME" 2>/dev/null || cd /
run=dbus-run-session
command -v dbus-run-session >/dev/null 2>&1 || run=
unset DBUS_SESSION_BUS_ADDRESS XAUTHORITY SESSION_MANAGER WAYLAND_DISPLAY
R="/run/user/$(id -u)"
if [ ! -d "$R" ] || [ ! -O "$R" ]; then R="$D/run"; mkdir -m 700 "$R"; fi
export XDG_RUNTIME_DIR="$R"
{WATCH}setsid sh -c "$W" glyph-vnc-watch "$D" "$pid" ":$N" </dev/null >/dev/null 2>&1 &
DISPLAY=":$N" XDG_SESSION_TYPE=x11 setsid $run sh -c {exec} </dev/null >"$D/session.log" 2>&1 &
echo "started=$D|$P"
"#,
                exec = sh_quote(&desktop.exec),
            );
            format!(
                "if [ \"$(id -un)\" = {u} ]; then sh -c {s}; else runuser -u {u} -- env -i HOME={h} USER={u} LOGNAME={u} SHELL=/bin/sh PATH=\"$PATH\" LANG=\"${{LANG:-C.UTF-8}}\" sh -c {s}; fi",
                u = sh_quote(user),
                h = sh_quote(home),
                s = sh_quote(&inner),
            )
        }
    }
}

/// Where the started server listens, and the folder that holds its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub dir: String,
    pub port: u16,
}

/// Reads the output of a [`start_script`].
pub fn parse_started(text: &str) -> Result<Started> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("started=") {
            if let Some((dir, port)) = rest.split_once('|') {
                if let Ok(port) = port.trim().parse() {
                    return Ok(Started {
                        dir: dir.trim().to_string(),
                        port,
                    });
                }
            }
        }
    }
    let error = text
        .lines()
        .find_map(|l| l.strip_prefix("error="))
        .unwrap_or("The VNC server did not start.");
    let log: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("log="))
        .collect();
    if log.is_empty() {
        bail!("{error}")
    }
    bail!("{error}\n{}", log.join("\n"))
}

fn is_state_dir(dir: &str) -> bool {
    dir.strip_prefix("/tmp/glyph-vnc.")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Stops a VNC server Glyph started and removes its folder.
pub fn stop_script(dir: &str) -> Option<String> {
    if !is_state_dir(dir) {
        return None;
    }
    let d = sh_quote(dir);
    Some(format!(
        "pid=$(sed -n 's/^pid=//p' {d}/info 2>/dev/null); [ -n \"$pid\" ] && kill \"$pid\" 2>/dev/null; sleep 1; rm -rf {d}"
    ))
}

/// A one-time password for a server Glyph starts. VNC authentication uses at most 8
/// characters; 64 possible characters, so every byte maps without bias.
pub fn new_password() -> Result<String> {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 8];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| anyhow!("OS RNG failure: {e}"))?;
    Ok(bytes
        .iter()
        .map(|b| CHARS[usize::from(*b) % CHARS.len()] as char)
        .collect())
}

/// Finds out what the server has.
pub async fn probe(session: &SshSession) -> Result<Probe> {
    let out = session
        .exec_with(
            &format!("sh -c {}", sh_quote(PROBE_SCRIPT)),
            ExecOptions::internal().with_timeout(Some(Duration::from_secs(90))),
        )
        .await?;
    if out.stdout.trim().is_empty() {
        bail!(
            "Could not find out what this server has: {}",
            out.failure_message()
        );
    }
    Ok(parse_probe(&out.stdout))
}

/// How long an install or update may take.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Runs a step as root. It runs detached on the server, so a dropped connection does
/// not interrupt a package manager half-way; `on_output` gets the last lines while
/// it runs. Cancelling stops waiting, not the step.
pub async fn run_step(
    session: &SshSession,
    step: &Step,
    use_sudo: bool,
    cancel: CancellationToken,
    on_output: impl Fn(String),
) -> Result<()> {
    let start = format!(
        "D=$(mktemp -d /tmp/glyph-step.XXXXXX) || exit 1\nchmod 700 \"$D\"\nprintf '%s\\n' {} > \"$D/cmd\"\nsetsid sh -c '( sh \"$1/cmd\" ) > \"$1/out\" 2>&1; echo $? > \"$1/status\"' sh \"$D\" </dev/null >/dev/null 2>&1 &\necho \"$D\"\n",
        sh_quote(&step.command)
    );
    let out = session
        .exec_with(&as_root(&start, use_sudo), ExecOptions::internal())
        .await?
        .into_checked("Starting the step")?;
    let dir = out.stdout.trim().to_string();
    if !dir.starts_with("/tmp/glyph-step.") || dir.contains('\'') {
        bail!("The server did not start the step: {}", out.stdout.trim());
    }
    let d = sh_quote(&dir);
    let started = std::time::Instant::now();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => bail!("Stopped waiting; the step keeps running on the server"),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let poll = session
            .exec_with(
                &as_root(
                    &format!("cat {d}/status 2>/dev/null; echo ---; tail -n 6 {d}/out 2>/dev/null"),
                    use_sudo,
                ),
                ExecOptions::internal(),
            )
            .await?;
        let (status, tail) = poll.stdout.split_once("---").unwrap_or(("", &poll.stdout));
        on_output(tail.trim().to_string());
        if let Ok(code) = status.trim().parse::<i32>() {
            let full = session
                .exec_with(
                    &as_root(&format!("tail -n 25 {d}/out; rm -rf {d}"), use_sudo),
                    ExecOptions::internal(),
                )
                .await
                .map(|o| o.stdout)
                .unwrap_or_default();
            if code == 0 {
                return Ok(());
            }
            bail!(
                "{} failed (exit status {code}):\n{}",
                step.title,
                full.trim()
            );
        }
        if started.elapsed() > STEP_TIMEOUT {
            bail!(
                "{} is still running after an hour; Glyph stopped waiting",
                step.title
            );
        }
    }
}

/// Starts a VNC server for `mode`.
pub async fn start(
    session: &SshSession,
    mode: &Mode,
    use_sudo: bool,
    password_file: &[u8; 8],
) -> Result<Started> {
    let script = start_script(mode, password_file);
    // Sharing a login screen needs root; a separate desktop is started by root
    // for the user when the SSH user is root, or by the user themself.
    let command = match mode {
        Mode::ShareScreen { .. } => as_root(&script, use_sudo),
        Mode::Separate { .. } => format!("sh -c {}", sh_quote(&script)),
    };
    let out = session
        .exec_with(
            &command,
            ExecOptions::internal().with_timeout(Some(Duration::from_secs(60))),
        )
        .await?;
    parse_started(&format!("{}\n{}", out.stdout, out.stderr))
}

/// Reads the password file of a running server, to connect to it again.
pub async fn read_password_file(
    session: &SshSession,
    dir: &str,
    use_sudo: bool,
) -> Result<[u8; 8]> {
    if !is_state_dir(dir) {
        bail!("Not a Glyph VNC folder: {dir}");
    }
    let out = session
        .exec_with(
            &as_root(&format!("od -An -tx1 {}/pw", sh_quote(dir)), use_sudo),
            ExecOptions::internal(),
        )
        .await?
        .into_checked("Reading the VNC password")?;
    let bytes: Vec<u8> = out
        .stdout
        .split_whitespace()
        .filter_map(|h| u8::from_str_radix(h, 16).ok())
        .collect();
    bytes
        .try_into()
        .map_err(|_| anyhow!("The VNC password file is not 8 bytes long"))
}

/// Stops a VNC server Glyph started.
pub async fn stop(session: &SshSession, dir: &str, use_sudo: bool) -> Result<()> {
    let script = stop_script(dir).ok_or_else(|| anyhow!("Not a Glyph VNC folder: {dir}"))?;
    session
        .exec_with(&as_root(&script, use_sudo), ExecOptions::internal())
        .await?
        .into_checked("Stopping the VNC server")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Home Lan style: Manjaro, nobody signed in, SDDM's login screen on X11,
    /// Plasma only for Wayland, nothing installed, updates waiting.
    const MANJARO_LOGIN_SCREEN: &str = "kernel=Linux\nuid=0\nuser=root\nos_id=manjaro\nos_like=arch\nos_name=Manjaro Linux\npm=pacman\nx11vnc=missing\nxvnc=missing\nsession=Name=sddm|Type=x11|Display=:0|Class=greeter|Active=yes|Remote=no|Desktop=|\nsession=Name=root|Type=tty|Display=|Class=user|Active=yes|Remote=yes|Desktop=|\nxdisplay=:0\nwsession=Plasma (Wayland)\nlogin_user=toha|/home/toha\npending=3\n";

    #[test]
    fn a_login_screen_on_arch_offers_both_ways_with_a_full_upgrade() {
        let p = parse_probe(MANJARO_LOGIN_SCREEN);
        assert!(p.is_root && p.pm == Some(PackageManager::Pacman));
        assert_eq!(p.pending_system_updates, Some(3));
        let plan = plan(&p);
        assert!(plan.blocked.is_none());
        assert_eq!(plan.offers.len(), 2);

        let share = &plan.offers[0];
        assert_eq!(
            share.mode,
            Mode::ShareScreen {
                display: ":0".into()
            }
        );
        assert_eq!(share.title, "Show the login screen");
        assert_eq!(share.install.len(), 1);
        assert_eq!(share.install[0].kind, StepKind::SystemUpgrade);
        assert_eq!(
            share.install[0].command,
            "pacman -Syu --needed --noconfirm x11vnc"
        );
        assert!(share.warning.as_deref().unwrap().contains("Wayland"));

        let separate = &plan.offers[1];
        assert!(
            matches!(&separate.mode, Mode::Separate { user, desktop, .. }
            if user == "toha" && desktop.exec == "startxfce4")
        );
        // TigerVNC and Xfce in one full upgrade, not two.
        assert_eq!(separate.install.len(), 1);
        assert_eq!(
            separate.install[0].command,
            "pacman -Syu --needed --noconfirm tigervnc xfce4"
        );
    }

    #[test]
    fn arch_installs_always_come_with_a_full_upgrade() {
        // "Nothing waiting" only means nothing since the last sync of the package
        // lists, so a plain `pacman -S` could still bring mismatched libraries.
        let p = parse_probe(&MANJARO_LOGIN_SCREEN.replace("pending=3", "pending=0"));
        let plan = plan(&p);
        let step = &plan.offers[0].install[0];
        assert_eq!(step.command, "pacman -Syu --needed --noconfirm x11vnc");
        assert_eq!(step.kind, StepKind::SystemUpgrade);
        assert_eq!(step.title, "Update the whole system and install x11vnc");
        let waiting = plan_title(MANJARO_LOGIN_SCREEN);
        assert_eq!(
            waiting,
            "Update the whole system (3 updates waiting) and install x11vnc"
        );
    }

    fn plan_title(probe: &str) -> String {
        plan(&parse_probe(probe)).offers[0].install[0].title.clone()
    }

    #[test]
    fn a_vnc_server_that_does_not_start_is_repaired_and_updates_are_offered() {
        let text = MANJARO_LOGIN_SCREEN
            .replace("x11vnc=missing", "x11vnc=broken")
            .replace("pending=3", "pending=0");
        let p1 = plan(&parse_probe(&text));
        assert_eq!(p1.offers[0].install[0].command, "pacman -Syu --noconfirm");

        let ubuntu = "kernel=Linux\nuid=1000\nuser=ana\nsudo=yes\nos_id=ubuntu\nos_like=debian\nos_name=Ubuntu 24.04\npm=apt-get\nx11vnc=runs\nxvnc=runs\nsession=Name=ana|Type=x11|Display=:0|Class=user|Active=yes|Remote=no|Desktop=xfce|\nxsession=Xfce Session|startxfce4\nlogin_user=ana|/home/ana\nupgradable=x11vnc\n";
        let plan = plan(&parse_probe(ubuntu));
        assert!(plan.use_sudo);
        let share = &plan.offers[0];
        assert_eq!(share.title, "Show ana's desktop");
        assert!(share.install.is_empty());
        assert_eq!(share.update[0].kind, StepKind::Update);
        assert!(share.update[0]
            .command
            .ends_with("apt-get install -y --only-upgrade x11vnc"));
        // ana is signed in, so a second desktop of hers comes with a warning.
        assert!(plan.offers[1].warning.is_some());
        assert!(plan.offers[1].update.is_empty());
    }

    #[test]
    fn rhel_like_systems_get_epel_for_x11vnc_and_xfce() {
        let alma = "kernel=Linux\nuid=0\nuser=root\nos_id=almalinux\nos_like=rhel centos fedora\nos_name=AlmaLinux 9\npm=dnf\nx11vnc=missing\nxvnc=missing\nsession=Name=root|Type=x11|Display=:0|Class=user|Active=yes|Remote=no|Desktop=|\nlogin_user=dev|/home/dev\n";
        let plan = plan(&parse_probe(alma));
        assert_eq!(
            plan.offers[0].install[0].command,
            "dnf install -y epel-release && dnf install -y x11vnc"
        );
        let separate: Vec<&str> = plan.offers[1]
            .install
            .iter()
            .map(|s| s.command.as_str())
            .collect();
        assert_eq!(
            separate,
            [
                "dnf install -y tigervnc-server-minimal",
                "dnf install -y epel-release && dnf install -y @xfce"
            ]
        );
    }

    #[test]
    fn servers_glyph_cannot_set_up_say_why() {
        let mac = plan(&parse_probe("kernel=Darwin\nuid=501\nuser=me\nsudo=no\n"));
        assert!(mac.blocked.unwrap().contains("runs Darwin"));

        let no_sudo = plan(&parse_probe(
            "kernel=Linux\nuid=1000\nuser=ana\nsudo=no\npm=apt-get\n",
        ));
        assert!(no_sudo.blocked.unwrap().contains("ana cannot use sudo"));

        // Headless, root only: no screen to share and nobody to run a desktop as.
        let headless = plan(&parse_probe(
            "kernel=Linux\nuid=0\nuser=root\npm=apt-get\nx11vnc=missing\nxvnc=missing\n",
        ));
        assert!(headless.offers.is_empty());
        assert!(headless.blocked.unwrap().contains("regular user account"));
    }

    #[test]
    fn running_servers_and_odd_lines_are_read() {
        let p = parse_probe(
            "garbage\nrunning=dir=/tmp/glyph-vnc.Ab12|mode=share|port=5901|pid=42|display=:0|user=root|\nrunning=dir=/tmp/glyph-vnc.x|port=nope|\n",
        );
        assert_eq!(
            p.running,
            [Running {
                dir: "/tmp/glyph-vnc.Ab12".into(),
                mode: "share".into(),
                port: 5901,
                user: "root".into()
            }]
        );
    }

    #[test]
    fn scripts_quote_what_comes_from_the_server() {
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        let mode = Mode::Separate {
            user: "o'neil".into(),
            home: "/home/o'neil".into(),
            desktop: XSession {
                name: "X".into(),
                exec: "start; rm -rf /'".into(),
            },
        };
        let s = start_script(&mode, &[0, 1, 2, 3, 4, 5, 6, 0o377]);
        assert!(s.contains("runuser -u 'o'\\''neil'"));
        assert!(s.contains("\\000\\001\\002\\003\\004\\005\\006\\377"));
        assert!(!s.contains("start; rm -rf /'\n"));

        let share = start_script(
            &Mode::ShareScreen {
                display: ":0".into(),
            },
            &[0; 8],
        );
        assert!(
            share.contains("-localhost") && share.contains("-rfbauth") && share.contains("-once")
        );
    }

    #[test]
    fn only_glyph_folders_are_stopped() {
        assert!(stop_script("/tmp/glyph-vnc.Ab12").is_some());
        for bad in [
            "/tmp/glyph-vnc.",
            "/tmp/glyph-vnc.a/../x",
            "/",
            "/tmp/glyph-vnc.a b",
        ] {
            assert!(stop_script(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn one_time_passwords_are_eight_varied_characters() {
        let a = new_password().unwrap();
        let b = new_password().unwrap();
        assert_eq!(a.len(), 8);
        assert!(a
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
        assert_ne!(a, b);
    }

    /// The probe in a real shell (CI's Linux and macOS runners): it finishes, and
    /// what it prints is read.
    #[cfg(unix)]
    #[test]
    fn the_probe_runs_in_a_real_shell() {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(PROBE_SCRIPT)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success());
        let p = parse_probe(&String::from_utf8_lossy(&out.stdout));
        assert!(!p.kernel.is_empty() && !p.user.is_empty());
        if cfg!(target_os = "macos") {
            assert!(plan(&p).blocked.unwrap().contains("Linux"));
        }
    }

    /// Every script Glyph sends is valid `sh`, whatever the names contain.
    #[cfg(unix)]
    #[test]
    fn generated_scripts_are_valid_shell() {
        let desktop = XSession {
            name: "Xfce Session".into(),
            exec: "startxfce4 --with 'quotes' $HOME".into(),
        };
        let scripts = [
            start_script(
                &Mode::ShareScreen {
                    display: ":0".into(),
                },
                &[0o047, 0, 1, 2, 3, 4, 5, 0o377],
            ),
            start_script(
                &Mode::Separate {
                    user: "o'neil".into(),
                    home: "/home/o'neil".into(),
                    desktop,
                },
                &[9; 8],
            ),
            stop_script("/tmp/glyph-vnc.AbC123").unwrap(),
            PROBE_SCRIPT.to_string(),
        ];
        for script in scripts {
            let out = std::process::Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&out.stderr),
                script
            );
        }
    }

    #[test]
    fn start_output_is_read() {
        assert_eq!(
            parse_started("started=/tmp/glyph-vnc.Q1|5903\n").unwrap(),
            Started {
                dir: "/tmp/glyph-vnc.Q1".into(),
                port: 5903
            }
        );
        let err = parse_started("error=The VNC server did not start.\nlog=libssl.so.4: missing\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not start") && err.contains("libssl"));
    }
}
