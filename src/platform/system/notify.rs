use notify_rust::{Notification, Timeout};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use crate::domain::config::Notifications;

pub fn notify_success(path: &Path, config: &Notifications) {
    notify_saved(path, None, config);
}

pub fn notify_clipboard_error(path: &Path, clipboard_error: &str, config: &Notifications) {
    notify_saved(path, Some(clipboard_error), config);
}

fn saved_message(
    path: &str,
    clipboard_error: Option<&str>,
    config: &Notifications,
) -> (String, String) {
    let mut summary = config.success_summary.replace("{path}", path);
    let mut body = config.success_body.replace("{path}", path);
    if let Some(error) = clipboard_error {
        if summary.trim().is_empty() {
            summary = "Screenshot saved".to_owned();
        }
        summary.push_str(" (clipboard copy failed)");
        // Custom success templates may omit the path, which is needed to recover the file.
        if !config.success_body.contains("{path}") && !config.success_summary.contains("{path}") {
            body = format!("{path}\n{body}");
        }
        body = if body.trim().is_empty() {
            error.to_owned()
        } else {
            format!("{}\n{error}", body.trim_end())
        };
    }
    (summary, body)
}

fn notify_saved(path: &Path, clipboard_error: Option<&str>, config: &Notifications) {
    if !config.enabled {
        return;
    }

    let path_str = path.display().to_string();
    let (summary, body) = saved_message(&path_str, clipboard_error, config);
    let success_action = config.success_action.clone();
    let listen_for_action = config.success_timeout > 0;

    let mut notification = Notification::new();
    notification
        .appname("hyprcrop")
        .icon(&path_str)
        .summary(&summary)
        .body(&body)
        .timeout(Timeout::Never);

    if listen_for_action {
        notification.action("default", "Open");
    }

    let handle = match notification.show() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[hyprcrop] warning: failed to send notification: {e}");
            return;
        }
    };

    if !listen_for_action {
        return;
    }

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        handle.wait_for_action(|action| {
            if action == "default" {
                let parts = match shell_words::split(&success_action) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!(
                            "[hyprcrop] error: failed to parse action command '{}': {e}",
                            success_action
                        );
                        return;
                    }
                };

                let Some((cmd, args)) = parts.split_first() else {
                    return;
                };

                let has_path_placeholder = parts.iter().any(|p| p.contains("{path}"));
                let cmd = cmd.replace("{path}", &path_str);
                let substituted: Vec<String> = args
                    .iter()
                    .map(|a| a.replace("{path}", &path_str))
                    .collect();

                let mut command = Command::new(&cmd);
                command.args(&substituted);
                if !has_path_placeholder {
                    command.arg(&path_str);
                }

                if let Err(e) = command.spawn() {
                    eprintln!(
                        "[hyprcrop] error: failed to execute action '{}': {e}",
                        success_action
                    );
                }
            }
        });
        let _ = tx.send(());
    });

    let _ = rx.recv_timeout(Duration::from_millis(config.success_timeout.into()));
}

pub fn notify_error(msg: &str, config: &Notifications) {
    if !config.enabled {
        return;
    }

    if let Err(e) = Notification::new()
        .appname("hyprcrop")
        .icon("dialog-error")
        .urgency(notify_rust::Urgency::Critical)
        .summary(&config.error_summary.replace("{error}", msg))
        .body(&config.error_body.replace("{error}", msg))
        .timeout(Timeout::Never)
        .show()
    {
        eprintln!("[hyprcrop] warning: failed to send notification: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_failure_notification_reports_the_saved_file_and_cause() {
        let defaults = Notifications::default();
        let path = "/tmp/test.png";
        let (summary, body) = saved_message(path, Some("wl-copy failed"), &defaults);
        assert_eq!(summary, "Screenshot saved (clipboard copy failed)");
        assert_eq!(body, "/tmp/test.png\nwl-copy failed");

        let custom = Notifications {
            success_summary: "Captured".to_string(),
            success_body: "Done".to_string(),
            ..defaults
        };
        let (summary, body) = saved_message(path, Some("wl-copy missing"), &custom);
        assert_eq!(summary, "Captured (clipboard copy failed)");
        assert_eq!(body, "/tmp/test.png\nDone\nwl-copy missing");

        let summary_only = Notifications {
            success_summary: "Saved {path}".to_string(),
            success_body: String::new(),
            ..custom
        };
        let (summary, body) = saved_message(path, Some("wl-copy failed"), &summary_only);
        assert_eq!(summary, "Saved /tmp/test.png (clipboard copy failed)");
        assert_eq!(body, "wl-copy failed");
    }
}
