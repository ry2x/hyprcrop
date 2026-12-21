use std::path::PathBuf;

use clap::{Parser, Subcommand};
use hyprcrop::commands::capture;
use hyprcrop::domain::config::Config;
use hyprcrop::domain::error::{AppError, Result};
use hyprcrop::platform::system::{clipboard, lock, notify};
use hyprcrop::ui::freeze;

#[derive(Parser)]
#[command(
    name = "hyprcrop",
    about = "Wayland screenshot tool for Hyprland and MangoWM",
    version
)]
struct Cli {
    /// Path to a custom config file (defaults to ~/.config/hyprcrop/config.toml)
    #[arg(long, short, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Select a region with slurp and capture it
    Crop,
    /// Capture the active window or a visible window by its address
    Window {
        /// Hyprland hexadecimal address (0x...) or MangoWM decimal client ID
        address: Option<String>,
    },
    /// Capture the focused monitor
    Monitor,
    /// Capture all monitors
    All,
    /// Freeze screen and select region interactively
    Freeze,
    /// Write a default config.toml to ~/.config/hyprcrop/config.toml (or --config path)
    GenerateConfig {
        /// Overwrite the file if it already exists
        #[arg(long)]
        force: bool,
    },
}

fn run(cli: &Cli, cfg: &Config) -> Result<()> {
    // Create save directory during initialization
    std::fs::create_dir_all(&cfg.save_path)
        .map_err(|e| AppError::FileSystem(cfg.save_path.clone(), e))?;

    match cli.command {
        Commands::Crop => finish(capture::capture_crop(cfg)?, cfg)?,
        Commands::Window { ref address } => {
            finish(
                capture::capture_window_selection(cfg, address.as_deref())?,
                cfg,
            )?;
        }
        Commands::Monitor => finish(capture::capture_monitor(cfg)?, cfg)?,
        Commands::All => finish(capture::capture_all(cfg)?, cfg)?,
        Commands::Freeze => {
            let path = {
                let _lock = lock::FreezeLock::acquire()?;
                freeze::run_freeze(cfg)?
            };
            finish(path, cfg)?
        }
        Commands::GenerateConfig { .. } => unreachable!(),
    }

    Ok(())
}

fn generate_config(custom_path: Option<&std::path::Path>, force: bool) -> Result<()> {
    let path = custom_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(Config::default_config_path);

    if path.exists() && !force {
        return Err(AppError::Config(format!(
            "config file already exists: {}\nUse --force to overwrite",
            path.display()
        )));
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AppError::FileSystem(parent.to_path_buf(), e))?;
    }

    let content = Config::generate_default_toml()?;
    std::fs::write(&path, &content).map_err(|e| AppError::FileSystem(path.clone(), e))?;

    println!("config written to: {}", path.display());
    Ok(())
}

fn finish(path: std::path::PathBuf, cfg: &Config) -> Result<()> {
    let copy_result = clipboard::copy_to_clipboard(&path);
    println!("{}", path.display());
    copy_result.map_err(|source| AppError::ClipboardCopy {
        path: path.clone(),
        source: Box::new(source),
    })?;
    notify::notify_success(&path, &cfg.notifications);
    Ok(())
}

fn report_error(error: &AppError, cfg: &Config) -> i32 {
    if let AppError::UserCancelled = error {
        return error.exit_code();
    }

    eprintln!("error: {error}");
    match error {
        AppError::ClipboardCopy { path, source } => {
            notify::notify_clipboard_error(path, &source.to_string(), &cfg.notifications);
        }
        _ => notify::notify_error(&error.to_string(), &cfg.notifications),
    }
    error.exit_code()
}

fn main() {
    let cli = Cli::parse();

    if let Commands::GenerateConfig { force } = cli.command {
        if let Err(e) = generate_config(cli.config.as_deref(), force) {
            eprintln!("error: {}", e);
            std::process::exit(e.exit_code());
        }
        return;
    }

    let cfg = match &cli.config {
        Some(path) => match Config::load_from(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: failed to load config '{}': {}", path.display(), e);
                std::process::exit(e.exit_code());
            }
        },
        None => match Config::load() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: failed to load config: {}", e);
                std::process::exit(e.exit_code());
            }
        },
    };

    if let Err(e) = run(&cli, &cfg) {
        std::process::exit(report_error(&e, &cfg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_accepts_an_optional_address() {
        let cli = Cli::try_parse_from(["hyprcrop", "window"]).unwrap();
        assert!(matches!(cli.command, Commands::Window { address: None }));

        let cli = Cli::try_parse_from(["hyprcrop", "window", "0x123456"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Window { address: Some(address) } if address == "0x123456"
        ));
    }

    #[test]
    fn finish_reports_the_saved_png_and_clipboard_status() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        // Run finish in a child so PATH and the process exit code are isolated.
        const CHILD: &str = "HYPRCROP_TEST_FINISH_PATH";
        if let Some(path) = std::env::var_os(CHILD) {
            let mut cfg = Config::default();
            cfg.notifications.enabled = false;
            if let Err(e) = finish(path.into(), &cfg) {
                std::process::exit(report_error(&e, &cfg));
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("saved image.png");
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 175, 255]));
        image.save(&png).unwrap();
        let bytes = fs::read(&png).unwrap();
        let helper = dir.path().join("wl-copy");

        for (helper_status, expected) in [(None, 127), (Some(42), 1), (Some(0), 0)] {
            if let Some(status) = helper_status {
                let script = format!(
                    "#!/bin/sh\n\
                     [ \"$*\" = '--type image/png' ] || exit 2\n\
                     PATH=\"$TEST_PATH\" cat > copied-{status}.png || exit 3\n\
                     exit {status}\n"
                );
                fs::write(&helper, script).unwrap();
                fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::finish_reports_the_saved_png_and_clipboard_status",
                    "--nocapture",
                    "--quiet",
                ])
                .current_dir(dir.path())
                .env("TEST_PATH", std::env::var_os("PATH").unwrap())
                .env("PATH", dir.path())
                .env(CHILD, &png)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(expected), "{stderr}");
            assert_eq!(
                stdout
                    .lines()
                    .filter(|line| *line == png.to_string_lossy())
                    .count(),
                1,
                "{stdout}"
            );
            assert_eq!(image::open(&png).unwrap().into_rgba8(), image);
            if let Some(status) = helper_status {
                assert_eq!(
                    fs::read(dir.path().join(format!("copied-{status}.png"))).unwrap(),
                    bytes
                );
            }
            if expected == 0 {
                assert!(stderr.is_empty(), "{stderr}");
            } else {
                assert!(
                    stderr.contains(&format!("Screenshot saved to {}", png.display())),
                    "{stderr}"
                );
                assert!(
                    stderr.contains("failed to copy to clipboard") && stderr.contains("wl-copy"),
                    "{stderr}"
                );
            }
        }
    }
}
