use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use serde_json::{Value, json};

use crate::{
    model::{LimitWindow, UsageSnapshot},
    native,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const RETRY_INTERVAL: Duration = Duration::from_secs(8);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(12);
const WEEKLY_WINDOW_MINUTES: u64 = 6 * 24 * 60;

pub fn start_worker() {
    thread::Builder::new()
        .name("codex-usage-reader".to_string())
        .spawn(worker_loop)
        .expect("start Codex usage reader");
}

fn worker_loop() {
    loop {
        while !native::codex_is_active() {
            thread::sleep(Duration::from_millis(500));
        }

        native::update_snapshot(UsageSnapshot::connecting());
        let result = discover_desktop_cli().and_then(|executable| run_session(&executable));
        if let Err(error) = result {
            eprintln!("Codex usage reader: {error:#}");
            if native::codex_is_active() {
                native::update_snapshot(UsageSnapshot::retrying());
            }
        }

        let deadline = Instant::now() + RETRY_INTERVAL;
        while native::codex_is_active() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(250));
        }
    }
}

fn run_session(executable: &Path) -> Result<()> {
    let mut child = spawn_app_server(executable)?;
    let result = communicate(&mut child);
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn spawn_app_server(executable: &Path) -> Result<Child> {
    Command::new(executable)
        .args(app_server_args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("launch {} app-server", executable.display()))
}

fn app_server_args() -> [&'static str; 5] {
    ["-s", "read-only", "-a", "never", "app-server"]
}

fn communicate(child: &mut Child) -> Result<()> {
    let mut stdin = child.stdin.take().context("app-server stdin unavailable")?;
    let stdout = child
        .stdout
        .take()
        .context("app-server stdout unavailable")?;
    let (sender, receiver) = mpsc::channel::<String>();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) => {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    send_request(
        &mut stdin,
        1,
        "initialize",
        json!({
            "clientInfo": {
                "name": "weekly-usage-bar",
                "title": "Weekly Usage Bar",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )?;
    wait_for_response(&receiver, 1, RESPONSE_TIMEOUT)?;

    let mut request_id = 2_u64;
    send_request(
        &mut stdin,
        request_id,
        "account/rateLimits/read",
        Value::Null,
    )?;
    let response = wait_for_response(&receiver, request_id, RESPONSE_TIMEOUT)?;
    native::update_snapshot(parse_snapshot(&response)?);
    let mut last_refresh = Instant::now();

    loop {
        if !native::codex_is_active() {
            return Ok(());
        }

        let should_refresh = match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(line) => {
                let value: Value =
                    serde_json::from_str(&line).context("invalid app-server JSON")?;
                value.get("method").and_then(Value::as_str) == Some("account/rateLimits/updated")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("app-server output closed");
            }
        };

        if should_refresh || last_refresh.elapsed() >= REFRESH_INTERVAL {
            request_id += 1;
            send_request(
                &mut stdin,
                request_id,
                "account/rateLimits/read",
                Value::Null,
            )?;
            let response = wait_for_response(&receiver, request_id, RESPONSE_TIMEOUT)?;
            native::update_snapshot(parse_snapshot(&response)?);
            last_refresh = Instant::now();
        }
    }
}

fn send_request(stdin: &mut impl Write, id: u64, method: &str, params: Value) -> Result<()> {
    serde_json::to_writer(
        &mut *stdin,
        &json!({"id": id, "method": method, "params": params}),
    )?;
    stdin.write_all(b"\n")?;
    stdin.flush()?;
    Ok(())
}

fn wait_for_response(
    receiver: &mpsc::Receiver<String>,
    id: u64,
    timeout: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = receiver
            .recv_timeout(remaining)
            .context("app-server response timed out")?;
        let value: Value = serde_json::from_str(&line).context("invalid app-server JSON")?;
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        if let Some(error) = value.get("error") {
            bail!("app-server error: {error}");
        }
        return Ok(value);
    }
}

fn parse_snapshot(response: &Value) -> Result<UsageSnapshot> {
    let limits = response
        .pointer("/result/rateLimits")
        .context("missing result.rateLimits")?;
    let (primary, weekly) = classify_windows(
        parse_window(limits.get("primary")),
        parse_window(limits.get("secondary")),
    );
    if primary.is_none() && weekly.is_none() {
        bail!("Codex returned no active quota windows");
    }
    let available_reset_credits = response
        .pointer("/result/rateLimitResetCredits/availableCount")
        .and_then(Value::as_u64);
    Ok(UsageSnapshot {
        primary,
        weekly,
        available_reset_credits,
        status: None,
        sampled_at: Some(Local::now()),
    })
}

fn classify_windows(
    primary: Option<LimitWindow>,
    secondary: Option<LimitWindow>,
) -> (Option<LimitWindow>, Option<LimitWindow>) {
    let mut windows = [primary, secondary]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let weekly_index = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| window.duration_minutes >= WEEKLY_WINDOW_MINUTES)
        .max_by_key(|(_, window)| window.duration_minutes)
        .map(|(index, _)| index);
    let weekly = weekly_index.map(|index| windows.remove(index));
    let primary = windows
        .into_iter()
        .min_by_key(|window| window.duration_minutes);
    (primary, weekly)
}

fn parse_window(value: Option<&Value>) -> Option<LimitWindow> {
    let value = value?;
    if !value.is_object() {
        return None;
    }
    let used = value
        .get("usedPercent")
        .and_then(number_as_f64)
        .unwrap_or(0.0)
        .clamp(0.0, 100.0);
    let duration = value
        .get("windowDurationMins")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reset = value
        .get("resetsAt")
        .and_then(Value::as_i64)
        .and_then(|timestamp| Local.timestamp_opt(timestamp, 0).single());

    Some(LimitWindow {
        duration_minutes: duration,
        remaining_percent: (100.0 - used).round().clamp(0.0, 100.0) as u8,
        resets_at: reset,
    })
}

fn number_as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_u64().map(|value| value as f64))
}

fn discover_desktop_cli() -> Result<PathBuf> {
    if let Some(source) = native::codex_desktop_cli_source() {
        let package_name = source
            .ancestors()
            .nth(3)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("OpenAI.Codex");
        if let Some(cached) = cache_desktop_cli(&source, package_name)? {
            return Ok(cached);
        }
    }

    let program_files = env::var_os("ProgramFiles").context("ProgramFiles is unavailable")?;
    let windows_apps = PathBuf::from(program_files).join("WindowsApps");
    let mut packages = fs::read_dir(&windows_apps)
        .with_context(|| format!("read {}", windows_apps.display()))?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("OpenAI.Codex_")
        })
        .collect::<Vec<_>>();
    packages.sort_by_key(|entry| std::cmp::Reverse(entry.file_name()));

    for package in packages {
        let source = package.path().join("app/resources/codex.exe");
        if !source.is_file() {
            continue;
        }
        if let Some(cached) = cache_desktop_cli(&source, &package.file_name().to_string_lossy())? {
            return Ok(cached);
        }
    }
    bail!("OpenAI Codex Desktop CLI was not found")
}

fn cache_desktop_cli(source: &Path, package_name: &str) -> Result<Option<PathBuf>> {
    let local_app_data = env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unavailable")?;
    let root = PathBuf::from(local_app_data)
        .join("WeeklyUsageBar")
        .join("desktop-cli");
    let directory = root.join(package_name);
    let destination = directory.join("codex.exe");
    let source_len = fs::metadata(source)?.len();
    if fs::metadata(&destination).is_ok_and(|metadata| metadata.len() == source_len) {
        prune_other_desktop_clis(&root, package_name);
        return Ok(Some(destination));
    }

    fs::create_dir_all(&directory)?;
    let temporary = directory.join("codex.exe.tmp");
    let _ = fs::remove_file(&temporary);
    fs::copy(source, &temporary).with_context(|| format!("cache {}", source.display()))?;
    if fs::rename(&temporary, &destination).is_err() {
        let _ = fs::remove_file(&destination);
        fs::rename(&temporary, &destination)?;
    }
    prune_other_desktop_clis(&root, package_name);
    Ok(Some(destination))
}

/// Removes copies cached for older Codex packages. Best effort: a copy that is
/// still running stays locked and is retried on the next launch.
fn prune_other_desktop_clis(root: &Path, keep: &str) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let is_codex_copy = name.to_string_lossy().starts_with("OpenAI.Codex");
        if name == keep || !is_codex_copy || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let _ = fs::remove_dir_all(entry.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remaining_percent_and_labels() {
        let response = json!({
            "result": {
                "rateLimits": {
                    "primary": {
                        "usedPercent": 22,
                        "windowDurationMins": 300,
                        "resetsAt": 1_800_000_000
                    },
                    "secondary": {
                        "usedPercent": 6,
                        "windowDurationMins": 10080,
                        "resetsAt": 1_800_500_000
                    }
                },
                "rateLimitResetCredits": {
                    "availableCount": 2
                }
            }
        });
        let parsed = parse_snapshot(&response).expect("snapshot");
        assert_eq!(parsed.primary.as_ref().unwrap().remaining_percent, 78);
        assert_eq!(parsed.primary.as_ref().unwrap().duration_minutes, 300);
        assert_eq!(parsed.weekly.as_ref().unwrap().remaining_percent, 94);
        assert_eq!(parsed.weekly.as_ref().unwrap().duration_minutes, 10_080);
        assert_eq!(parsed.available_reset_credits, Some(2));
    }

    #[test]
    fn weekly_window_can_be_primary_without_a_secondary_window() {
        let response = json!({
            "result": {
                "rateLimits": {
                    "primary": {
                        "usedPercent": 37,
                        "windowDurationMins": 10080,
                        "resetsAt": 1_800_500_000
                    },
                    "secondary": null
                },
                "rateLimitResetCredits": {
                    "availableCount": 3
                }
            }
        });
        let parsed = parse_snapshot(&response).expect("snapshot");
        assert!(parsed.primary.is_none());
        assert_eq!(parsed.weekly.as_ref().unwrap().remaining_percent, 63);
        assert_eq!(parsed.weekly.as_ref().unwrap().duration_minutes, 10_080);
        assert_eq!(parsed.available_reset_credits, Some(3));
    }

    #[test]
    fn launches_current_codex_without_the_removed_untrusted_policy() {
        let args = app_server_args();
        assert_eq!(args, ["-s", "read-only", "-a", "never", "app-server"]);
        assert!(!args.contains(&"untrusted"));
    }

    #[test]
    fn prunes_only_other_codex_copies() {
        let root = env::temp_dir().join(format!("wub-prune-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for name in ["OpenAI.Codex_1_x64", "OpenAI.Codex_2_x64", "unrelated"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("codex.exe"), b"x").unwrap();
        }
        fs::write(root.join("OpenAI.Codex_note.txt"), b"x").unwrap();

        prune_other_desktop_clis(&root, "OpenAI.Codex_2_x64");

        assert!(!root.join("OpenAI.Codex_1_x64").exists());
        assert!(root.join("OpenAI.Codex_2_x64").join("codex.exe").is_file());
        assert!(root.join("unrelated").is_dir());
        assert!(root.join("OpenAI.Codex_note.txt").is_file());
        fs::remove_dir_all(&root).unwrap();
    }
}
