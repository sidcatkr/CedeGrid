//! 003 FR-040, T037, T115, research R2: `cedegrid run` at each control level, each test through
//! a local agent of its own in a private home.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const FORCE_TRACKED: &str = "CEDEGRID_TEST_FORCE_TRACKED";

/// A private home for one test's local agent: its socket, configuration and state.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config").join("cedegrid");
        std::fs::create_dir_all(&config).unwrap();
        // The agent ends a second after its last run, so the test can wait for it, and the RAM
        // floor fits a small test host, so a run is admitted there.
        std::fs::write(
            config.join("cedegrid.toml"),
            "config_version = 1\n\n[local]\nidle_exit_s = 1\n\n[ram]\nreserve_mib = 1024\nreserve_percent = 0\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        Self { dir }
    }

    fn runtime(&self) -> PathBuf {
        self.dir.path().join("run")
    }

    fn socket(&self) -> PathBuf {
        self.runtime().join("cedegrid").join("agent.sock")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cedegrid"));
        command
            .args(args)
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_RUNTIME_DIR", self.runtime())
            .stdin(Stdio::null());
        command
    }

    /// Runs the command to its end within 60 s; one that takes longer fails the test with the
    /// agent's log.
    fn output(&self, mut command: Command) -> Output {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= end {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!(
                    "cedegrid did not finish within 60 s; the agent's log:\n{}",
                    std::fs::read_to_string(self.runtime().join("cedegrid").join("agent.log"))
                        .unwrap_or_default()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        child.wait_with_output().unwrap()
    }

    fn tracked(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        command.env(FORCE_TRACKED, "1");
        self.output(command)
    }

    /// Whether no agent answers on this home's socket within `limit`.
    fn agent_gone_within(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while std::os::unix::net::UnixStream::connect(self.socket()).is_ok() {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }

    fn wait_for_agent_exit(&self) {
        assert!(
            self.agent_gone_within(Duration::from_secs(30)),
            "the local agent did not exit"
        );
    }
}

impl Drop for Home {
    /// The agent ends before its directories go; runs a failed test left behind are stopped.
    fn drop(&mut self) {
        if self.agent_gone_within(Duration::from_secs(15)) {
            return;
        }
        let runs = self
            .command(&["ps", "--json"])
            .output()
            .ok()
            .and_then(|ps| serde_json::from_slice::<serde_json::Value>(&ps.stdout).ok());
        for run in runs
            .iter()
            .flat_map(|runs| runs["runs"].as_array())
            .flatten()
        {
            if let Some(id) = run["run_id"].as_str() {
                // Cleanup after a failure: a stop that fails leaves only the wait below.
                let _ = self.command(&["stop", "--force", id]).output();
            }
        }
        self.agent_gone_within(Duration::from_secs(15));
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A Tracked run says in one line that it is tracked rather than contained, and why (US6
/// scenario 2).
#[test]
fn a_tracked_run_says_so_in_one_line() {
    let home = Home::new();
    let output = home.tracked(&["run", "--", "true"]);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let notices: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("tracked, not contained"))
        .collect();
    assert_eq!(notices.len(), 1, "{stderr}");
    assert!(
        notices[0].starts_with("cedegrid: run run-")
            && notices[0].ends_with("because CEDEGRID_TEST_FORCE_TRACKED=1 forces Tracked"),
        "{stderr}"
    );
    assert!(!stderr.contains('\u{b7}'), "{stderr}");
    // The start line says where the run went and leaves the why to the notice.
    assert!(
        stderr.contains("started through this account's local agent\n"),
        "{stderr}"
    );
    // --json prints no text line, and names the level in its object.
    let output = home.tracked(&["run", "--json", "--", "true"]);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("tracked, not contained"), "{stderr}");
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["control_level"], "tracked", "{reply}");
}

/// `--require-containment` refuses a Tracked run before it starts, with exit 3 (US6 scenario 3).
#[test]
fn require_containment_refuses_a_tracked_run_with_exit_3() {
    let home = Home::new();
    let marker = home.dir.path().join("ran");
    let script = format!("touch '{}'", marker.display());
    let output = home.tracked(&["run", "--require-containment", "--", "sh", "-c", &script]);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.starts_with("cedegrid: ERR_CEDEGRID_CONTAINMENT_REQUIRED: ")
            && stderr.contains("tracked, not contained")
            && stderr.contains("CEDEGRID_TEST_FORCE_TRACKED=1 forces Tracked"),
        "{stderr}"
    );
    let output = home.tracked(&[
        "run",
        "--json",
        "--require-containment",
        "--",
        "sh",
        "-c",
        &script,
    ]);
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(
        error["error"]["code"], "ERR_CEDEGRID_CONTAINMENT_REQUIRED",
        "{error}"
    );
    // Nothing was submitted, so nothing ran.
    let ps = home.tracked(&["ps", "--json"]);
    let runs: serde_json::Value = serde_json::from_slice(&ps.stdout).unwrap();
    assert_eq!(runs["runs"], serde_json::json!([]), "{runs}");
    home.wait_for_agent_exit();
    assert!(!marker.exists());
}

/// At Full, a run lands in a cgroup of the user's service manager, in the agent's delegated
/// scope, and the cgroup backend's CPU setting is in force there (T037, research R2). Skipped
/// where the user's manager does not answer or does not delegate cpu and memory.
#[cfg(target_os = "linux")]
#[test]
fn a_full_run_lands_in_the_managers_scope_under_the_backends_cpu_weight() {
    use cedegrid::control_level::{ControlLevel, detect_in};
    let home = Home::new();
    // The test's runtime directory is private, so the user's bus is named directly.
    let bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").or_else(|| {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(|dir| format!("unix:path={}/bus", dir.to_string_lossy()).into())
    });
    let Some(bus) = bus else {
        eprintln!("skipped: no user bus address (DBUS_SESSION_BUS_ADDRESS or XDG_RUNTIME_DIR)");
        return;
    };
    let answers = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus)
            .env("XDG_RUNTIME_DIR", home.runtime())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    if !answers(
        "systemctl",
        &["--user", "--no-pager", "show", "--property=Version"],
    ) {
        eprintln!("skipped: systemctl --user does not answer");
        return;
    }
    // The agent's own probe, in the environment the agent gets.
    if !answers(
        "systemd-run",
        &[
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--property=Delegate=yes",
            "--",
            "true",
        ],
    ) {
        eprintln!("skipped: systemd-run cannot start a delegated user scope");
        return;
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let detected = detect_in(std::path::Path::new("/sys/fs/cgroup"), uid, true);
    if detected.level != ControlLevel::Full {
        eprintln!("skipped: {}", detected.reason);
        return;
    }
    let script = r#"own=$(sed -n 's/^0:://p' /proc/self/cgroup); echo "$own"; cat "/sys/fs/cgroup$own/cpu.weight""#;
    let mut command = home.command(&["run", "--require-containment", "--", "sh", "-c", script]);
    command
        .env("DBUS_SESSION_BUS_ADDRESS", &bus)
        .env_remove(FORCE_TRACKED);
    let output = home.output(command);
    let stderr = text(&output.stderr);
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stderr}{stdout}");
    assert!(stderr.contains("(Full: "), "{stderr}");
    assert!(!stderr.contains("tracked, not contained"), "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    let manager = format!("/user.slice/user-{uid}.slice/user@{uid}.service/");
    let (scope, leaf) = lines[0].rsplit_once("/jobs/").expect(lines[0]);
    assert!(
        scope.starts_with(&manager)
            && scope
                .rsplit('/')
                .next()
                .is_some_and(|unit| unit.starts_with("cedegrid-agent-") && unit.ends_with(".scope")),
        "{stdout}"
    );
    assert!(
        leaf.starts_with("cedegrid-") && !leaf.contains('/'),
        "{stdout}"
    );
    // The backend's launch setting, read back in the run's own leaf.
    assert_eq!(lines[1], "10", "{stdout}");
    // Once the agent ends, its scope is empty and the manager removes it.
    home.wait_for_agent_exit();
    let dir = std::path::Path::new("/sys/fs/cgroup").join(scope.trim_start_matches('/'));
    let end = Instant::now() + Duration::from_secs(10);
    while dir.exists() {
        assert!(Instant::now() < end, "{} stayed", dir.display());
        std::thread::sleep(Duration::from_millis(100));
    }
}
