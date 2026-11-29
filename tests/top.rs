//! `cedegrid top` against a fake local agent (003 T028, contracts/cli.md): `--json` passes one
//! snapshot through, `--follow` one per line, plain output carries no escape bytes, and a viewer
//! that finds no agent says so and never starts one.
#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// 2025-11-29 10:00:00 UTC.
const OBSERVED: u64 = 1_764_410_400_000;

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

    fn top(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cedegrid"));
        command
            .arg("top")
            .args(args)
            .env("HOME", self.0.path())
            .env("XDG_RUNTIME_DIR", self.runtime())
            .env_remove("NO_COLOR")
            .current_dir(self.0.path())
            .stdin(Stdio::null());
        command
    }

    fn output(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = self.top(args);
        command.envs(env.iter().copied());
        command.output().unwrap()
    }
}

/// Serves one connection in a 0700 directory: sends the request it reads to the returned
/// receiver, answers with `replies`, one per line, then, when `hold`, keeps the connection open
/// until the viewer leaves.
fn fake_agent(home: &Home, replies: Vec<String>, hold: bool) -> mpsc::Receiver<Value> {
    home.make_socket_dir(0o700);
    serve(home, replies, hold)
}

fn serve(home: &Home, replies: Vec<String>, hold: bool) -> mpsc::Receiver<Value> {
    let listener = UnixListener::bind(home.socket()).unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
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
        for reply in replies {
            if writer.write_all(format!("{reply}\n").as_bytes()).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if hold {
            let mut rest = Vec::new();
            let _ = reader.read_to_end(&mut rest);
        }
    });
    receiver
}

/// One snapshot as the agent sends it, numbered by its interval.
fn snapshot(interval: u64) -> String {
    json!({
        "observed_at_unix_ms": OBSERVED + interval * 1000,
        "control_level": "tracked",
        "control_reason": "the user's service manager does not delegate the cpu controller",
        "host": {
            "cpu_capacity_millicores": 16000,
            "cpu_busy_millicores": 3250,
            "ram_total_mib": 64000,
            "ram_available_mib": 51966,
            "gpus": []
        },
        "runs": [{
            "run_id": "run-0001",
            "state": "running",
            "modes": {"cpu": "yield_first", "ram": "yield_first"},
            "usage": {"cpu_millicores": 2500, "ram_mib": 1024, "gpu_memory_mib": {}},
            "usage_unknown": null,
            "steps": [{"resource": "cpu", "step": "cap", "code": "external_growth", "target": 1500}],
            "granted_cores": [0, 1],
            "flags": [{"kind": "starved", "since_unix_ms": OBSERVED - 60_000}],
            "interval": interval
        }],
        "reasons": [{"code": "external_growth", "text": "External demand grew into what own work holds."}]
    })
    .to_string()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Lines of a child's stdout as they come, so a test can stop reading after a few.
fn lines(child: &mut std::process::Child) -> mpsc::Receiver<String> {
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { return };
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    receiver
}

#[test]
fn json_prints_exactly_the_one_snapshot() {
    let home = Home::new();
    let requests = fake_agent(&home, vec![snapshot(1)], false);
    let output = home.output(&["--json"], &[]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), format!("{}\n", snapshot(1)));
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
    let request = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(request, json!({"op": "top", "follow": false}));
}

#[test]
fn json_follow_prints_one_snapshot_per_line() {
    let home = Home::new();
    let replies: Vec<String> = (1..=3).map(snapshot).collect();
    let requests = fake_agent(&home, replies.clone(), true);
    let mut child = home
        .top(&["--json", "--follow"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let received = lines(&mut child);
    for reply in &replies[..2] {
        let line = received.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(&line, reply);
        let value: Value = serde_json::from_str(&line).unwrap();
        assert!(value.is_object());
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let request = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(request, json!({"op": "top", "follow": true}));
}

#[test]
fn plain_follow_prints_one_snapshot_per_interval() {
    let home = Home::new();
    let requests = fake_agent(&home, (1..=3).map(snapshot).collect(), true);
    let mut child = home
        .top(&["--follow"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let received = lines(&mut child);
    let mut titles = 0;
    while titles < 2 {
        let line = received.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(!line.contains('\u{1b}'), "{line:?}");
        titles += usize::from(line == "cedegrid top");
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let request = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(request, json!({"op": "top", "follow": true}));
}

#[test]
fn plain_output_has_the_run_row_and_no_escape_bytes() {
    for env in [&[][..], &[("NO_COLOR", "1")][..]] {
        let home = Home::new();
        let _requests = fake_agent(&home, vec![snapshot(1)], false);
        let output = home.output(&[], env);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        assert!(!output.stdout.contains(&0x1b), "{:?}", text(&output.stdout));
        let stdout = text(&output.stdout);
        assert!(stdout.starts_with("cedegrid top\n"), "{stdout}");
        assert!(!stdout.contains('\u{b7}'), "{stdout}");
        let row = stdout
            .lines()
            .find(|line| line.starts_with("run-0001"))
            .unwrap_or_else(|| panic!("no run row in:\n{stdout}"));
        for cell in [
            "running",
            "Tracked",
            "Yield First",
            "2.50 cores",
            "1024 MiB",
            "0-1",
            "cap to 1.50 cores",
            "external_growth",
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
            stdout.contains("run-0001  starved for 1 min 1 s"),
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
        let output = home.output(&["--json"], &[]);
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
    let _requests = fake_agent(&home, vec![refusal.clone()], false);
    let output = home.output(&["--json"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
    assert_eq!(text(&output.stderr), format!("{refusal}\n"));

    let home = Home::new();
    let _requests = fake_agent(&home, vec![refusal], false);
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
    let requests = serve(&home, vec![snapshot(1)], false);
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
    assert!(requests.recv_timeout(Duration::from_millis(500)).is_err());
}
