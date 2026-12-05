use anyhow::{anyhow, Context, Result};
use directories::BaseDirs;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Preferred interface when launching the primary Glyph application entry point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiLaunchMode {
    /// Full Iced Desktop GUI (always the default).
    #[default]
    DesktopGui,
    /// Interactive Ratatui Terminal UI (`glyph-cli tui`).
    TerminalTui,
}

impl UiLaunchMode {
    pub const ALL: &'static [UiLaunchMode] = &[UiLaunchMode::DesktopGui, UiLaunchMode::TerminalTui];

    pub fn as_str(self) -> &'static str {
        match self {
            UiLaunchMode::DesktopGui => "gui",
            UiLaunchMode::TerminalTui => "tui",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            UiLaunchMode::DesktopGui => "Desktop GUI (Default)",
            UiLaunchMode::TerminalTui => "Terminal TUI (glyph-cli)",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tui" | "cli" | "terminal" => UiLaunchMode::TerminalTui,
            _ => UiLaunchMode::DesktopGui,
        }
    }
}

impl std::fmt::Display for UiLaunchMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

pub fn ui_mode_file_path() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("GLYPH_UI_MODE_FILE") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    BaseDirs::new().map(|b| b.home_dir().join(".glyph").join("ui_mode"))
}

pub fn read_ui_launch_mode_from(path: &Path) -> UiLaunchMode {
    match fs::read_to_string(path) {
        Ok(raw) => UiLaunchMode::parse(&raw),
        Err(_) => UiLaunchMode::DesktopGui,
    }
}

pub fn write_ui_launch_mode_to(path: &Path, mode: UiLaunchMode) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed creating {}", parent.display()))?;
    }
    fs::write(path, format!("{}\n", mode.as_str()))
        .with_context(|| format!("Failed writing {}", path.display()))?;
    Ok(())
}

pub fn read_ui_launch_mode() -> UiLaunchMode {
    match ui_mode_file_path() {
        Some(path) => read_ui_launch_mode_from(&path),
        None => UiLaunchMode::DesktopGui,
    }
}

pub fn write_ui_launch_mode(mode: UiLaunchMode) -> Result<PathBuf> {
    let path =
        ui_mode_file_path().ok_or_else(|| anyhow!("Unable to determine ~/.glyph/ui_mode path"))?;
    write_ui_launch_mode_to(&path, mode)?;
    Ok(path)
}

pub fn same_executable(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    if cfg!(windows) || cfg!(target_os = "macos") {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

pub fn default_install_bin_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("GLYPH_INSTALL_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if cfg!(windows) {
        if let Some(base) = BaseDirs::new() {
            return base.data_local_dir().join("Programs").join("Glyph");
        }
    } else if let Some(base) = BaseDirs::new() {
        return base.home_dir().join(".local").join("bin");
    }
    PathBuf::from(".")
}

/// Locates the installed `glyph-cli` binary without ever resolving to `current_exe()`.
pub fn resolve_cli_binary_path() -> Option<PathBuf> {
    let current = std::env::current_exe().ok();
    let mut candidates = Vec::new();

    if let Some(ref exe) = current {
        if let Some(dir) = exe.parent() {
            if cfg!(windows) {
                candidates.push(dir.join("glyph-cli.exe"));
            } else {
                candidates.push(dir.join("glyph-cli"));
            }
        }
    }

    let bin = default_install_bin_dir();
    if cfg!(windows) {
        candidates.push(bin.join("glyph-cli.exe"));
    } else {
        candidates.push(bin.join("glyph-cli"));
    }

    #[cfg(target_os = "macos")]
    candidates.push(PathBuf::from(
        "/Applications/Glyph.app/Contents/MacOS/glyph-cli",
    ));

    candidates.into_iter().find(|p| {
        p.is_file()
            && current
                .as_deref()
                .is_none_or(|cur| !same_executable(p, cur))
    })
}

/// Locates the installed Desktop GUI binary (`Glyph.exe`, `glyph-desktop`, `Glyph.app`) without ever resolving to `current_exe()`.
pub fn resolve_desktop_binary_path() -> Option<PathBuf> {
    let current = std::env::current_exe().ok();
    let mut candidates = Vec::new();

    if let Some(ref exe) = current {
        if let Some(dir) = exe.parent() {
            if cfg!(windows) {
                candidates.push(dir.join("Glyph.exe"));
                candidates.push(dir.join("glyph-desktop.exe"));
            } else if cfg!(target_os = "macos") {
                candidates.push(dir.join("Glyph"));
                candidates.push(dir.join("glyph-desktop"));
            } else {
                candidates.push(dir.join("glyph-desktop"));
                candidates.push(dir.join("Glyph.AppImage"));
            }
        }
    }

    let bin = default_install_bin_dir();
    if cfg!(windows) {
        candidates.push(bin.join("Glyph.exe"));
        candidates.push(bin.join("glyph-desktop.exe"));
    } else {
        candidates.push(bin.join("glyph-desktop"));
        candidates.push(bin.join("Glyph.AppImage"));
    }

    #[cfg(target_os = "macos")]
    candidates.push(PathBuf::from(
        "/Applications/Glyph.app/Contents/MacOS/Glyph",
    ));

    candidates.into_iter().find(|p| {
        p.is_file()
            && current
                .as_deref()
                .is_none_or(|cur| !same_executable(p, cur))
    })
}

/// Spawns `glyph-cli tui` inside a standalone interactive OS terminal window.
pub fn spawn_terminal_tui() -> Result<PathBuf> {
    let cli = resolve_cli_binary_path().ok_or_else(|| {
        anyhow!(
            "Glyph Terminal CLI (`glyph-cli`) was not found next to Glyph. Reinstall or run the terminal installer."
        )
    })?;

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        Command::new(&cli)
            .arg("tui")
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .with_context(|| format!("Failed launching Terminal TUI at {}", cli.display()))?;
        Ok(cli)
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "tell application \"Terminal\"",
                "-e",
                "activate",
                "-e",
                "do script (quoted form of (item 1 of argv)) & \" tui\"",
                "-e",
                "end tell",
                "-e",
                "end run",
                "--",
            ])
            .arg(&cli)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| {
                format!(
                    "Failed launching macOS Terminal for {}",
                    cli.display()
                )
            })?;
        Ok(cli)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(term) = std::env::var("TERMINAL") {
            let trimmed = term.trim();
            if !trimmed.is_empty()
                && Command::new(trimmed)
                    .arg("-e")
                    .arg(&cli)
                    .arg("tui")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
            {
                return Ok(cli);
            }
        }

        let emulators: &[(&str, &[&str])] = &[
            ("x-terminal-emulator", &["-e"]),
            ("gnome-terminal", &["--"]),
            ("konsole", &["-e"]),
            ("xfce4-terminal", &["-x"]),
            ("kitty", &[]),
            ("alacritty", &["-e"]),
            ("wezterm", &["start", "--"]),
            ("xterm", &["-e"]),
        ];

        for (prog, prefix_args) in emulators {
            let mut cmd = Command::new(prog);
            cmd.args(*prefix_args)
                .arg(&cli)
                .arg("tui")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if cmd.spawn().is_ok() {
                return Ok(cli);
            }
        }

        Err(anyhow!(
            "No desktop terminal emulator found to open `{}` — run `{} tui` directly in your terminal.",
            cli.display(),
            cli.display()
        ))
    }
}

/// Spawns the Glyph Desktop GUI (`--gui`), bypassing any `tui` default launch preference.
pub fn spawn_desktop_gui() -> Result<PathBuf> {
    let gui = resolve_desktop_binary_path().ok_or_else(|| {
        anyhow!(
            "Glyph Desktop GUI is not installed yet. Run `glyph-cli desktop install` to install it."
        )
    })?;

    let mut cmd = Command::new(&gui);
    cmd.arg("--gui")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS (0x0000_0008) | CREATE_NEW_PROCESS_GROUP (0x0000_0200)
        cmd.creation_flags(0x0000_0208);
    }

    cmd.spawn()
        .with_context(|| format!("Failed launching Desktop GUI at {}", gui.display()))?;
    Ok(gui)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_launch_mode_roundtrips_and_defaults_to_desktop_gui() {
        let dir = std::env::temp_dir().join(format!("glyph-ui-pref-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("ui_mode");

        assert_eq!(read_ui_launch_mode_from(&file), UiLaunchMode::DesktopGui);

        write_ui_launch_mode_to(&file, UiLaunchMode::TerminalTui).unwrap();
        assert_eq!(read_ui_launch_mode_from(&file), UiLaunchMode::TerminalTui);

        write_ui_launch_mode_to(&file, UiLaunchMode::DesktopGui).unwrap();
        assert_eq!(read_ui_launch_mode_from(&file), UiLaunchMode::DesktopGui);

        fs::write(&file, "unexpected-value\n").unwrap();
        assert_eq!(read_ui_launch_mode_from(&file), UiLaunchMode::DesktopGui);

        let _ = fs::remove_dir_all(&dir);
    }
}
