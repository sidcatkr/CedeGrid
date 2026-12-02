//! `cedegrid top` against a fake local agent (003 T028, contracts/cli.md): `--json` passes one
//! snapshot through, `--follow` asks again each interval and prints one per line, plain output
//! carries no escape bytes, and a viewer that finds no agent says so and never starts one.
#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// 2025-11-29 10:00:00 UTC.
const OBSERVED: u64 = 1_764_410_400_000;
/// The fake agent's monitor interval.
const INTERVAL_MS: u64 = 150;

/// A home of its own for the viewer, with the runtime directory the socket lives in.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn runtime(&self) -> PathBuf {
        self.0.path().join("run")
    }

    fn socket_dir(&self) -> PathBuf {
        self.runtime().join("cedegrid")
    }

    fn socket(&self) -> PathBuf {
        self.socket_dir().join("agent.sock")
    }

    /// The socket's directory with `mode`.
    fn make_socket_dir(&self, mode: u32) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.socket_dir())
            .unwrap();
        std::fs::set_permissions(self.socket_dir(), std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn output(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cedegrid"))
            .arg("top")
            .args(args)
            .env("HOME", self.0.path())
            .env("XDG_RUNTIME_DIR", self.runtime())
            .env_remove("NO_COLOR")
            .envs(env.iter().copied())
            .current_dir(self.0.path())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

/// The agent in a 0700 directory; see `serve`.
fn fake_agent(home: &Home, replies: Vec<String>) -> mpsc::Receiver<Value> {
    home.make_socket_dir(0o700);
    serve(home, replies)
}

/// Answers one connection per reply, in order, with one line each, as the agent does; then
/// stops listening and leaves its socket behind, as an agent that exits does. Each request
/// goes to the returned receiver.
fn serve(home: &Home, replies: Vec<String>) -> mpsc::Receiver<Value> {
    let listener = UnixListener::bind(home.socket()).unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for reply in replies {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                return;
            }
            let _ = sender.send(serde_json::from_str(&line).unwrap_or(Value::Null));
            let mut writer = stream;
            let _ = writer.write_all(format!("{reply}\n").as_bytes());
        }
    });
    receiver
}

/// One snapshot as the agent sends it, numbered by its interval, with or without a run.
fn snapshot(interval: u64, with_run: bool) -> String {
    let runs = if with_run {
        json!([{
            "run_id": "run-1a2b3c4d5e6f708192a3b4c5d6e7f809",
            "state": "running",
            "modes": {"cpu": "yield_first", "ram": "yield_first"},
            "usage": {"cpu_millicores": 2500, "ram_mib": 1024, "gpu_memory_mib": {}},
            "usage_unknown": null,
            "steps": [{"resource": "cpu", "step": "cap", "code": "external_growth", "target": 1500}],
            "granted_cores": [0, 1],
            "flags": [{"kind": "starved", "since_unix_ms": OBSERVED - 60_000}]
        }])
    } else {
        json!([])
    };
    json!({
        "observed_at_unix_ms": OBSERVED + interval * 1000,
        "interval_ms": INTERVAL_MS,
        "control_level": "tracked",
        "control_reason": "the user's service manager does not delegate the cpu controller",
        "host": {
            "cpu_capacity_millicores": 16000,
            "cpu_busy_millicores": 3250,
            "ram_total_mib": 64000,
            "ram_available_mib": 51966,
            "gpus": []
        },
        "runs": runs,
        "reasons": [{"code": "external_growth", "text": "External demand grew into what own work holds."}]
    })
    .to_string()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn requests(receiver: &mpsc::Receiver<Value>) -> Vec<Value> {
    receiver.try_iter().collect()
}

#[test]
fn json_prints_exactly_the_one_snapshot() {
    let home = Home::new();
    let asked = fake_agent(&home, vec![snapshot(1, true)]);
    let output = home.output(&["--json"], &[]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), format!("{}\n", snapshot(1, true)));
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
    assert_eq!(requests(&asked), [json!({"op": "top"})]);
}

#[test]
fn json_follow_asks_each_interval_and_prints_one_snapshot_per_line() {
    let home = Home::new();
    let replies: Vec<String> = (1..=3).map(|n| snapshot(n, true)).collect();
    let asked = fake_agent(&home, replies.clone());
    let started = Instant::now();
    let output = home.output(&["--json", "--follow"], &[]);
    // Three snapshots, two waits of one interval between them.
    assert!(started.elapsed() >= Duration::from_millis(2 * INTERVAL_MS));
    assert_eq!(
        text(&output.stdout),
        replies
            .iter()
            .map(|reply| format!("{reply}\n"))
            .collect::<String>()
    );
    assert_eq!(requests(&asked), vec![json!({"op": "top"}); 3]);
    // The agent stopped answering while it listed a run.
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    let error: Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(error["error"]["code"], "ERR_CEDEGRID_TOP");
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("stopped answering")),
        "{error}"
    );
}

#[test]
fn the_stream_ends_normally_when_the_agent_leaves_with_no_runs() {
    let home = Home::new();
    let replies = vec![snapshot(1, true), snapshot(2, false)];
    let _asked = fake_agent(&home, replies.clone());
    let output = home.output(&["--json", "--follow"], &[]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!("{}\n{}\n", replies[0], replies[1])
    );
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));

    let home = Home::new();
    let _asked = fake_agent(&home, replies);
    let output = home.output(&["--follow"], &[]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stderr),
        "cedegrid: the agent has exited with no runs left\n"
    );
}

#[test]
fn plain_follow_prints_one_snapshot_per_interval() {
    let home = Home::new();
    let asked = fake_agent(&home, (1..=3).map(|n| snapshot(n, true)).collect());
    let output = home.output(&["--follow"], &[]);
    let stdout = text(&output.stdout);
    assert!(!output.stdout.contains(&0x1b), "{stdout:?}");
    assert_eq!(
        stdout
            .lines()
            .filter(|line| *line == "cedegrid top")
            .count(),
        3
    );
    // Snapshots are apart by one blank line.
    assert_eq!(stdout.matches("\n\ncedegrid top\n").count(), 2, "{stdout}");
    assert_eq!(requests(&asked).len(), 3);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stderr),
        "cedegrid: the agent stopped answering while it still listed runs\n"
    );
}

#[test]
fn plain_output_has_the_run_row_and_no_escape_bytes() {
    for env in [&[][..], &[("NO_COLOR", "1")][..]] {
        let home = Home::new();
        let _asked = fake_agent(&home, vec![snapshot(1, true)]);
        let output = home.output(&[], env);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        assert!(!output.stdout.contains(&0x1b), "{:?}", text(&output.stdout));
        let stdout = text(&output.stdout);
        assert!(stdout.starts_with("cedegrid top\n"), "{stdout}");
        assert!(!stdout.contains('\u{b7}'), "{stdout}");
        assert!(
            stdout.contains(
                "Control level  Tracked: the user's service manager does not delegate the cpu controller"
            ),
            "{stdout}"
        );
        let row = stdout
            .lines()
            .find(|line| line.starts_with("run-1a2b3c4d "))
            .unwrap_or_else(|| panic!("no run row in:\n{stdout}"));
        for cell in [
            "running",
            "2.50 cores",
            "1024 MiB",
            "cap to 1.50 cores",
            "external_growth",
            "0-1",
            "Yield First",
        ] {
            assert!(row.contains(cell), "{cell:?} missing in {row:?}");
        }
        assert!(
            stdout.contains("CPU            busy 3.25 of 16.00 cores"),
            "{stdout}"
        );
        assert!(
            stdout.contains("external_growth  External demand grew into what own work holds."),
            "{stdout}"
        );
        assert!(
            stdout.contains("run-1a2b3c4d  starved for 1 min 1 s"),
            "{stdout}"
        );
    }
}

#[test]
fn no_agent_answering_is_said_in_one_line_or_the_error_object() {
    let missing = Home::new();
    // A socket left by an agent that ended answers no connection.
    let stale = Home::new();
    stale.make_socket_dir(0o700);
    drop(UnixListener::bind(stale.socket()).unwrap());
    assert!(stale.socket().exists());
    for home in [&missing, &stale] {
        for args in [&["--json"][..], &["--json", "--follow"][..]] {
            let output = home.output(args, &[]);
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
            let stderr = text(&output.stderr);
            assert_eq!(stderr.lines().count(), 1, "{stderr}");
            let error: Value = serde_json::from_str(&stderr).unwrap();
            assert_eq!(error["error"]["code"], "ERR_CEDEGRID_NO_AGENT");
            assert!(
                error["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("no agent is running")),
                "{error}"
            );
        }

        let output = home.output(&[], &[]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
        let stderr = text(&output.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(
            stderr.starts_with("cedegrid: no agent is running"),
            "{stderr}"
        );
    }
    // A viewer never starts an agent: nothing appeared where one would listen.
    assert!(!missing.socket_dir().exists());
}

#[test]
fn an_agent_refusal_is_passed_through() {
    let refusal = json!({"error": {"code": "ERR_CEDEGRID_LOCAL_REQUEST", "message": "the request could not be read"}}).to_string();
    let home = Home::new();
    let _asked = fake_agent(&home, vec![refusal.clone()]);
    let output = home.output(&["--json"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
    assert_eq!(text(&output.stderr), format!("{refusal}\n"));

    let home = Home::new();
    let _asked = fake_agent(&home, vec![refusal]);
    let output = home.output(&[], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stderr),
        "cedegrid: the request could not be read\n"
    );
}

#[test]
fn a_socket_directory_other_users_can_reach_is_refused_unread() {
    let home = Home::new();
    home.make_socket_dir(0o755);
    let asked = serve(&home, vec![snapshot(1, true)]);
    let output = home.output(&["--json"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
    let error: Value = serde_json::from_str(&text(&output.stderr)).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("open to other users")),
        "{error}"
    );
    assert!(asked.recv_timeout(Duration::from_millis(500)).is_err());
}
