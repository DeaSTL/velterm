//! Non-blocking desktop notifications via `notify-send` when an agent hits `Waiting`, `Finished`, or `Errored`.

use velterm_core::model::SessionStatus;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

fn build_notify_args(
    session_name: &str,
    status: SessionStatus,
    summary: &str,
) -> Option<Vec<String>> {
    let (urgency, title) = match status {
        SessionStatus::Waiting => ("normal", format!("velterm · {session_name} needs input")),
        SessionStatus::Finished => ("low", format!("velterm · {session_name} finished")),
        SessionStatus::Errored => ("critical", format!("velterm · {session_name} errored")),
        _ => return None,
    };
    let body = if summary.trim().is_empty() {
        status.as_str().to_owned()
    } else {
        summary.to_owned()
    };
    Some(vec![
        "-a".to_owned(),
        "velterm".to_owned(),
        "-u".to_owned(),
        urgency.to_owned(),
        "-i".to_owned(),
        "utilities-terminal".to_owned(),
        "--".to_owned(),
        title,
        body,
    ])
}

#[cfg(target_os = "macos")]
fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

pub fn notify_status(session_name: &str, status: SessionStatus, summary: &str) {
    let Some(args) = build_notify_args(session_name, status, summary) else {
        return;
    };

    // Spawn and reap asynchronously with timeout so the daemon never blocks AND never leaks zombies.
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        #[cfg(target_os = "macos")]
        let child = {
            let title = escape_applescript(&args[7]);
            let body = escape_applescript(&args[8]);
            let script = format!("display notification \"{body}\" with title \"{title}\"");
            Command::new("osascript")
                .args(["-e", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        };
        #[cfg(not(target_os = "macos"))]
        let child = Command::new("notify-send")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();

        let Ok(mut child) = child else {
            return;
        };

        if tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_notify_args_maps_notifiable_statuses_and_urgencies() {
        let waiting = build_notify_args("agent-1", SessionStatus::Waiting, "Approve tool?")
            .expect("Waiting should notify");
        assert_eq!(
            waiting,
            vec![
                "-a",
                "velterm",
                "-u",
                "normal",
                "-i",
                "utilities-terminal",
                "--",
                "velterm · agent-1 needs input",
                "Approve tool?",
            ]
        );

        let finished = build_notify_args("agent-1", SessionStatus::Finished, "All tests passed")
            .expect("Finished should notify");
        assert_eq!(finished[3], "low");
        assert_eq!(finished[7], "velterm · agent-1 finished");
        assert_eq!(finished[8], "All tests passed");

        let errored = build_notify_args("agent-1", SessionStatus::Errored, "build failed")
            .expect("Errored should notify");
        assert_eq!(errored[3], "critical");
        assert_eq!(errored[7], "velterm · agent-1 errored");
        assert_eq!(errored[8], "build failed");
    }

    #[test]
    fn build_notify_args_ignores_non_notifiable_statuses() {
        for status in [
            SessionStatus::Starting,
            SessionStatus::Working,
            SessionStatus::Idle,
            SessionStatus::Dead,
        ] {
            assert!(
                build_notify_args("agent-1", status, "some summary").is_none(),
                "status {status:?} should not produce a notification"
            );
        }
    }

    #[test]
    fn build_notify_args_falls_back_to_status_when_summary_blank() {
        let empty = build_notify_args("worker", SessionStatus::Waiting, "")
            .expect("Waiting should notify");
        assert_eq!(empty.last().map(String::as_str), Some("waiting"));

        let whitespace = build_notify_args("worker", SessionStatus::Finished, "   \t\n ")
            .expect("Finished should notify");
        assert_eq!(whitespace.last().map(String::as_str), Some("finished"));
    }

    #[test]
    fn build_notify_args_guards_dash_prefixed_arguments_with_double_dash() {
        let args = build_notify_args("--evil", SessionStatus::Errored, "-t 99999")
            .expect("Errored should notify");
        let sep_idx = args
            .iter()
            .position(|a| a == "--")
            .expect("missing -- option terminator");
        assert_eq!(sep_idx, 6);
        assert_eq!(args[sep_idx + 1], "velterm · --evil errored");
        assert_eq!(args[sep_idx + 2], "-t 99999");
    }

    #[test]
    fn notify_status_outside_tokio_runtime_is_noop() {
        // Must safely return without spawning `notify-send` or panicking when no runtime is active.
        notify_status("no-runtime", SessionStatus::Waiting, "hello");
        notify_status("no-runtime", SessionStatus::Working, "ignored");
    }
}
