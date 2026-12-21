//! # domain::error
//!
//! Application-wide error type `AppError` and `Result<T>` alias.
//!
//! `AppError` is implemented via `thiserror::Error` derive. Each variant explicitly names
//! its origin (command, IPC, configuration, Wayland, etc.).
//! `exit_code()` maps error variants to UNIX exit codes.

use std::path::PathBuf;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum AppError {
    #[error("Command not found or failed to spawn: {0}: {1}")]
    CommandNotFound(String, #[source] std::io::Error),

    #[error("Command {0} failed with {1}")]
    CommandFailed(String, std::process::ExitStatus),

    #[error(
        "Screenshot saved to {}, but failed to copy to clipboard: {source}",
        path.display()
    )]
    ClipboardCopy {
        path: PathBuf,
        #[source]
        source: Box<AppError>,
    },

    #[error("Hyprland IPC error ({0}): {1}")]
    HyprlandIpc(String, #[source] std::io::Error),

    #[error("Hyprland IPC environment variable {0} error: {1}")]
    HyprlandEnvVar(&'static str, #[source] std::env::VarError),

    #[error("Hyprland IPC protocol error: {0}")]
    HyprlandProtocol(String),

    #[error("Compositor IPC error ({0}): {1}")]
    CompositorIpc(String, #[source] std::io::Error),

    #[error("Compositor environment variable {0} error: {1}")]
    CompositorEnvVar(&'static str, #[source] std::env::VarError),

    #[error("Compositor protocol error: {0}")]
    CompositorProtocol(String),

    #[error("Unsupported or undetected compositor: {0}")]
    UnsupportedCompositor(String),

    #[error("JSON parse error in {0}: {1}")]
    JsonParse(String, #[source] serde_json::Error),

    #[error("Invalid configuration: {0}")]
    Config(String),

    #[error("Failed to load or parse TOML config: {0}")]
    TomlParse(#[from] toml::de::Error),

    #[error("User cancelled operation")]
    UserCancelled,

    #[error("Slurp returned empty geometry")]
    EmptyGeometry,

    #[error("No focused monitor found")]
    NoFocusedMonitor,

    #[error("Invalid window address '{address}': expected {expected}")]
    InvalidWindowAddress {
        address: String,
        expected: &'static str,
    },

    #[error("No visible window found with address '{0}'")]
    WindowNotVisible(String),

    #[error("Image processing error: {0}")]
    Image(#[from] image::ImageError),

    #[error("Iced Layershell error: {0}")]
    LayerShell(String),

    #[error("Wayland error: {0}")]
    Wayland(String),

    #[error("Screencopy failed: {0}")]
    Screencopy(String),

    #[error("File system error on path {0}: {1}")]
    FileSystem(PathBuf, #[source] std::io::Error),

    #[error("Generic I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Freeze is already running")]
    FreezeLockBusy,

    #[error("Other error: {0}")]
    Other(String),
}

impl AppError {
    pub fn exit_code(&self) -> i32 {
        match self {
            AppError::CommandNotFound(_, _) => 127,
            AppError::ClipboardCopy { source, .. } => source.exit_code(),
            AppError::UserCancelled => 130,
            AppError::Config(_) | AppError::TomlParse(_) => 2,
            AppError::FreezeLockBusy => 3,
            AppError::EmptyGeometry => 1,
            _ => 1,
        }
    }
}

pub type Result<T> = std::result::Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn test_error_exit_codes() {
        // Command not found -> 127
        let err = AppError::CommandNotFound(
            "test".to_string(),
            io::Error::new(io::ErrorKind::NotFound, "not found"),
        );
        assert_eq!(err.exit_code(), 127);

        // User cancelled -> 130
        let err = AppError::UserCancelled;
        assert_eq!(err.exit_code(), 130);

        // Config error -> 2
        let err = AppError::Config("test".to_string());
        assert_eq!(err.exit_code(), 2);

        // Empty geometry -> 1
        let err = AppError::EmptyGeometry;
        assert_eq!(err.exit_code(), 1);

        // Freeze lock busy -> 3
        let err = AppError::FreezeLockBusy;
        assert_eq!(err.exit_code(), 3);

        // Generic IO -> 1
        let err = AppError::Io(io::Error::other("io error"));
        assert_eq!(err.exit_code(), 1);
    }

    #[test]
    fn test_clipboard_copy_error_preserves_exit_code_and_reports_saved_path() {
        let path = PathBuf::from("/tmp/screenshot.png");

        let missing = AppError::ClipboardCopy {
            path: path.clone(),
            source: Box::new(AppError::CommandNotFound(
                "wl-copy".to_string(),
                io::Error::new(io::ErrorKind::NotFound, "not found"),
            )),
        };
        assert_eq!(missing.exit_code(), 127);
        let msg = missing.to_string();
        assert!(msg.contains("/tmp/screenshot.png"));
        assert!(msg.contains("Screenshot saved"));
        assert!(msg.contains("failed to copy to clipboard"));
        assert!(msg.contains("wl-copy"));

        let fs_err = AppError::ClipboardCopy {
            path,
            source: Box::new(AppError::FileSystem(
                PathBuf::from("/tmp/screenshot.png"),
                io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
            )),
        };
        assert_eq!(fs_err.exit_code(), 1);
    }
}
