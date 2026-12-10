use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Parser;
use opentrack_proton_bridge::wine_install::{self, InstallStatus};

/// Steam/Proton & Wine prefix auto-discovery and OpenTrack bridge DLL installer.
#[derive(Debug, Parser)]
#[command(name = "opentrack-proton-bridge", version, about)]
struct Cli {
    /// Target Wine/Proton prefix directory (e.g. `.../compatdata/223750/pfx`).
    /// Without `--install` or `--uninstall`, inspects the prefix without modifying it.
    #[arg(long, conflicts_with = "app_id")]
    prefix: Option<PathBuf>,

    /// Target Steam App ID (e.g. `223750` for DCS World).
    /// Without `--install` or `--uninstall`, inspects the game's prefix without modifying it.
    #[arg(long)]
    app_id: Option<String>,

    /// Install `NPClient64.dll`, `FreeTrackClient64.dll`, and registry keys into the target prefix.
    #[arg(long, conflicts_with = "uninstall")]
    install: bool,

    /// Optional path to a custom `NPClient64.dll` (uses the embedded DLL if omitted).
    #[arg(long, requires = "install")]
    dll: Option<PathBuf>,

    /// Optional path to a TrackIR Enhanced key CSV (`np_keys.csv` or OpenTrack gamelist CSV).
    #[arg(long, requires = "install")]
    keys: Option<PathBuf>,

    /// Overwrite an existing TrackIR/FreeTrack installation in `user.reg`.
    #[arg(long, requires = "install")]
    force: bool,

    /// Uninstall `NPClient64.dll`, `FreeTrackClient64.dll`, and registry keys from the target prefix.
    #[arg(long)]
    uninstall: bool,

    /// Restore previous TrackIR/FreeTrack registry entries from `user.reg.opentrack-proton-bridge.bak` during `--uninstall`.
    #[arg(long, requires = "uninstall")]
    restore: bool,
}

fn status_badges(use_color: bool) -> (&'static str, &'static str, &'static str) {
    if use_color {
        (
            "\x1b[32m[x]\x1b[0m",
            "\x1b[33m[!]\x1b[0m",
            "\x1b[2m[ ]\x1b[0m",
        )
    } else {
        ("[x]", "[!]", "[ ]")
    }
}

fn print_auto_keys_status() {
    match wine_install::find_auto_keys_path(None) {
        Some(keys_path) => println!(
            "TrackIR Enhanced key table: {} (auto-installed when needed)",
            keys_path.display()
        ),
        None => println!(
            "TrackIR Enhanced key table: not found (optional; pass `--keys <PATH>` if a game requires TrackIR encryption)"
        ),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let use_color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let (ok_badge, other_badge, empty_badge) = status_badges(use_color);

    let (target_prefix, target_label, target_flag) = match (cli.prefix, cli.app_id) {
        (Some(p), _) => {
            let flag = format!("--prefix {}", p.display());
            let label = p.display().to_string();
            (p, label, flag)
        }
        (None, Some(id)) => {
            let mut matches: Vec<_> = wine_install::discover_steam_prefixes()
                .into_iter()
                .filter(|g| g.app_id == id)
                .collect();
            match matches.len() {
                0 => bail!("Steam App ID `{id}` not found in any Steam library"),
                1 => {
                    let g = matches.remove(0);
                    let flag = format!("--app-id {}", g.app_id);
                    let label = format!(
                        "{:<8} {} ({})",
                        g.app_id,
                        g.game_name,
                        g.prefix_path.display()
                    );
                    (g.prefix_path, label, flag)
                }
                _ => {
                    let paths = matches
                        .iter()
                        .map(|g| format!("  - {} ({})", g.game_name, g.prefix_path.display()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    bail!(
                        "multiple Proton prefixes found for Steam App ID `{id}`:\n{paths}\nPass `--prefix <PATH>` to select the intended prefix."
                    );
                }
            }
        }
        (None, None) => {
            if cli.install || cli.uninstall {
                bail!(
                    "`--prefix` or `--app-id` is required when using `--install` or `--uninstall`"
                );
            }
            let found = wine_install::discover_steam_prefixes();
            if found.is_empty() {
                println!(
                    "No Steam/Proton prefixes found. Pass `--prefix /path/to/pfx` for Lutris/Bottles/custom Wine."
                );
            } else {
                println!("Discovered Steam/Proton prefixes:");
                for g in &found {
                    match &g.status {
                        InstallStatus::Installed => {
                            println!(
                                "  {ok_badge} {:<8} {} ({})",
                                g.app_id,
                                g.game_name,
                                g.prefix_path.display()
                            );
                        }
                        InstallStatus::OtherInstalled(existing) => {
                            if use_color {
                                println!(
                                    "  {other_badge} {:<8} {} ({}) \x1b[33m[existing: {existing}]\x1b[0m",
                                    g.app_id,
                                    g.game_name,
                                    g.prefix_path.display()
                                );
                            } else {
                                println!(
                                    "  {other_badge} {:<8} {} ({}) [existing: {existing}]",
                                    g.app_id,
                                    g.game_name,
                                    g.prefix_path.display()
                                );
                            }
                        }
                        InstallStatus::NotInstalled => {
                            println!(
                                "  {empty_badge} {:<8} {} ({})",
                                g.app_id,
                                g.game_name,
                                g.prefix_path.display()
                            );
                        }
                    }
                }
                println!(
                    "\nLegend: {ok_badge} installed  {other_badge} another tracker  {empty_badge} not installed"
                );
                println!(
                    "Install to a game: `opentrack-proton-bridge --app-id <APP_ID> --install` or `--prefix <PATH> --install`"
                );
            }
            print_auto_keys_status();
            return Ok(());
        }
    };

    if !cli.install && !cli.uninstall {
        if !target_prefix.join("drive_c").is_dir() || !target_prefix.join("user.reg").is_file() {
            bail!(
                "prefix `{}` does not contain a `drive_c` directory or `user.reg`",
                target_prefix.display()
            );
        }
        let status = wine_install::prefix_install_status(&target_prefix);
        let keys_in_prefix = target_prefix.join("drive_c/opentrack-proton-bridge/np_keys.csv");
        let backup_paths = wine_install::backup_other_paths(&target_prefix);

        match &status {
            InstallStatus::Installed => {
                println!("{ok_badge} {target_label} — installed");
            }
            InstallStatus::OtherInstalled(existing) => {
                if use_color {
                    println!(
                        "{other_badge} {target_label} — \x1b[33manother tracker configured ({existing})\x1b[0m"
                    );
                } else {
                    println!(
                        "{other_badge} {target_label} — another tracker configured ({existing})"
                    );
                }
            }
            InstallStatus::NotInstalled => {
                println!("{empty_badge} {target_label} — not installed");
            }
        }

        if keys_in_prefix.is_file() {
            println!("Prefix key table: {}", keys_in_prefix.display());
        } else {
            print_auto_keys_status();
        }

        if let Some(ref prev) = backup_paths {
            println!("Backup: user.reg.opentrack-proton-bridge.bak (previous: {prev})");
        }

        match status {
            InstallStatus::NotInstalled => {
                println!("To install: `opentrack-proton-bridge {target_flag} --install`");
            }
            InstallStatus::OtherInstalled(_) => {
                println!("To overwrite: `opentrack-proton-bridge {target_flag} --install --force`");
            }
            InstallStatus::Installed => {
                if backup_paths.is_some() {
                    println!(
                        "To uninstall: `opentrack-proton-bridge {target_flag} --uninstall` (add `--restore` to restore previous tracker)"
                    );
                } else {
                    println!("To uninstall: `opentrack-proton-bridge {target_flag} --uninstall`");
                }
            }
        }
        return Ok(());
    }

    if cli.uninstall {
        let prev_status = wine_install::prefix_install_status(&target_prefix);
        let should_restore = if matches!(prev_status, InstallStatus::OtherInstalled(_)) {
            false
        } else if let Some(backup_paths) = wine_install::backup_other_paths(&target_prefix) {
            if cli.restore {
                true
            } else if io::stdin().is_terminal() {
                print!(
                    "Previous TrackIR/FreeTrack configuration found in backup ({backup_paths}). Restore it? [y/N]: "
                );
                io::stdout().flush()?;
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
            } else {
                false
            }
        } else {
            false
        };

        let restored =
            wine_install::uninstall_from_prefix_with_restore(&target_prefix, should_restore)
                .with_context(|| {
                    format!("failed to uninstall from `{}`", target_prefix.display())
                })?;

        if let InstallStatus::OtherInstalled(existing) = prev_status {
            println!(
                "Cleaned up any opentrack-proton-bridge files in {}; left existing TrackIR/FreeTrack registry entries ({}) untouched.",
                target_prefix.display(),
                existing.other_only()
            );
            if cli.restore {
                println!(
                    "Note: `--restore` skipped because another TrackIR/FreeTrack client is already active in user.reg."
                );
            }
        } else if restored {
            println!(
                "Removed bridge DLLs and restored previous TrackIR/FreeTrack registry entries in {}",
                target_prefix.display()
            );
        } else {
            println!(
                "Removed bridge DLLs, key table, and user.reg entries from {}",
                target_prefix.display()
            );
            if cli.restore {
                println!(
                    "Note: No previous TrackIR/FreeTrack configuration was found in backup to restore."
                );
            }
        }
        return Ok(());
    }

    if let Some(ref keys_path) = cli.keys
        && !keys_path.is_file()
    {
        bail!("key table file not found at `{}`", keys_path.display());
    }

    let target_keys_path = target_prefix.join("drive_c/opentrack-proton-bridge/np_keys.csv");
    let had_keys_before = target_keys_path.exists();

    let source_label = if let Some(ref dll_path) = cli.dll {
        wine_install::install_to_prefix(&target_prefix, dll_path, cli.force)
            .with_context(|| format!("failed to install into `{}`", target_prefix.display()))?;
        dll_path.display().to_string()
    } else {
        wine_install::install_bytes_to_prefix(
            &target_prefix,
            wine_install::EMBEDDED_DLL_BYTES,
            cli.force,
        )
        .with_context(|| format!("failed to install into `{}`", target_prefix.display()))?;
        "embedded NPClient64.dll".to_owned()
    };

    if let Some(ref keys_path) = cli.keys {
        wine_install::install_keys_to_prefix(&target_prefix, keys_path).with_context(|| {
            format!(
                "failed to install key table `{}` into `{}`",
                keys_path.display(),
                target_prefix.display()
            )
        })?;
        println!(
            "Installed key table {} -> {}",
            keys_path.display(),
            target_keys_path.display()
        );
    } else if !had_keys_before && target_keys_path.exists() {
        if let Some(src) = wine_install::find_auto_keys_path(cli.dll.as_deref()) {
            println!(
                "Auto-installed key table ({}) -> {}",
                src.display(),
                target_keys_path.display()
            );
        } else {
            println!(
                "Auto-installed local key table -> {}",
                target_keys_path.display()
            );
        }
    }

    println!(
        "Installed {source_label} -> {}/drive_c/opentrack-proton-bridge/{{NPClient64.dll,FreeTrackClient64.dll}} and patched user.reg!",
        target_prefix.display()
    );
    println!(
        "Note: If the game was running while patching, close it and re-run so wineserver does not overwrite user.reg."
    );
    Ok(())
}
