//! `cedegrid run`, `ps`, `logs` and `stop` through this user's local agent (003 T008, T014,
//! T016, T020 and T026). Each test has its own home, so each starts and ends its own agent.
#![cfg(unix)]

use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

/// The longest any one CLI command may take before the test fails instead of hanging.
const LIMIT: Duration = Duration::from_secs(60);

/// The socket below a home when `XDG_RUNTIME_DIR` is unset (contracts/local-agent.md).
const SOCKET: &str = ".local/state/cedegrid/agent.sock";

/// Prints `tick-0` up to `tick-{n-1}` a tenth of a second apart, then `done`, and exits 0.
const TICKER: &str = "import sys, time\n\
for i in range(int(sys.argv[1])):\n    print(f'tick-{i}', flush=True)\n    time.sleep(0.1)\n\
print('done', flush=True)\n";

fn python() -> String {
    std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into())
}

/// A job that runs `TICKER` for `count` ticks. One process, as rootless runs on macOS must be.
fn ticker(count: u32) -> Vec<String> {
    vec![
        python(),
        "-u".into(),
        "-c".into(),
        TICKER.into(),
        count.to_string(),
    ]
}

/// The whole output of `ticker(count)`.
fn ticks(count: u32) -> String {
    (0..count)
        .map(|i| format!("tick-{i}\n"))
        .chain(["done\n".to_owned()])
        .collect()
}

fn tick_count(output: &str) -> usize {
    output
        .lines()
        .filter(|line| line.starts_with("tick-"))
        .count()
}

/// CLI flags followed by a job's argv.
fn with_job<'a>(flags: &[&'a str], job: &'a [String]) -> Vec<&'a str> {
    flags
        .iter()
        .copied()
        .chain(job.iter().map(String::as_str))
        .collect()
}

/// Whether a `ps --json` record shows a run that is over.
fn ended(record: &Value) -> bool {
    matches!(
        record["state"].as_str(),
        Some("stopped" | "failed" | "needs_reconciliation")
    )
}

/// Calls `check` until it gives a value, failing the test after `within`.
fn poll<T>(within: Duration, what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + within;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < end, "{what} within {within:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A CLI process the test started, killed and reaped on drop so that a failing test leaves no
/// viewer behind. Its output is read as it comes.
struct Process {
    child: Child,
    lines: mpsc::Receiver<String>,
    stdout: String,
    stderr: Option<std::thread::JoinHandle<String>>,
}

/// A process that ended, with its whole output.
struct Finished {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Finished {
    fn code(&self) -> Option<i32> {
        self.status.code()
    }

    /// The same, after checking that the command succeeded.
    fn ok(self) -> Self {
        assert!(
            self.status.success(),
            "{}\nstdout: {}\nstderr: {}",
            self.status,
            self.stdout,
            self.stderr
        );
        self
    }
}

impl Process {
    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) if send.send(line).is_err() => return,
                    Ok(_) => {}
                }
            }
        });
        let mut stderr = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            // A read error leaves what was read; the test asserts on that.
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Self {
            child,
            lines,
            stdout: String::new(),
            stderr: Some(stderr),
        }
    }

    /// Waits until the output so far holds `needle`.
    fn wait_for_output(&mut self, needle: &str, within: Duration) {
        let end = Instant::now() + within;
        while !self.stdout.contains(needle) {
            match self
                .lines
                .recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                Ok(line) => self.stdout.push_str(&line),
                Err(_) => panic!(
                    "no {needle:?} in the output within {within:?}: {}",
                    self.stdout
                ),
            }
        }
    }

    fn signal(&self, signal: libc::c_int) {
        let pid = libc::pid_t::try_from(self.child.id()).unwrap();
        // SAFETY: kill has no memory preconditions; the pid is this test's own unreaped child.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    /// Waits for the process to end, failing the test after `within`.
    fn finish(mut self, within: Duration) -> Finished {
        let end = Instant::now() + within;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < end,
                "the command did not end within {within:?}: {}",
                self.stdout
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        loop {
            match self.lines.recv_timeout(Duration::from_secs(10)) {
                Ok(line) => self.stdout.push_str(&line),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("stdout stayed open"),
            }
        }
        Finished {
            status,
            stdout: std::mem::take(&mut self.stdout),
            stderr: self.stderr.take().unwrap().join().unwrap(),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Cleanup only: the process may already have exited and been reaped.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A test's own home under `~/.cache/cedegrid-tests`. On drop it ends the agent that this home
/// started, then removes the home after a passing test; a failing test keeps it as evidence.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME is set"))
            .join(".cache")
            .join("cedegrid-tests");
        fs::create_dir_all(&base).unwrap();
        // A short name: the socket's path must fit a Unix socket address, about 100 bytes on
        // macOS.
        let dir = tempfile::Builder::new()
            .prefix("rc")
            .rand_bytes(5)
            .tempdir_in(&base)
            .unwrap()
            .keep()
            .canonicalize()
            .unwrap();
        let home = Self(dir);
        assert!(
            home.socket().as_os_str().len() < 100,
            "{} is too long for a socket",
            home.socket().display()
        );
        home.write_config("");
        home
    }

    /// The agent's configuration: a small RAM floor, so a host or container with little memory
    /// still admits the tests' small runs, then `extra`.
    fn write_config(&self, extra: &str) {
        fs::create_dir_all(self.config().parent().unwrap()).unwrap();
        fs::write(
            self.config(),
            format!("config_version = 1\n\n[ram]\nreserve_mib = 256\nreserve_percent = 0\n{extra}"),
        )
        .unwrap();
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn socket(&self) -> PathBuf {
        self.0.join(SOCKET)
    }

    fn config(&self) -> PathBuf {
        self.0
            .join(".config")
            .join("cedegrid")
            .join("cedegrid.toml")
    }

    /// `cedegrid` with this home, run from it, and without the XDG directories that would move
    /// the socket or the configuration out of it.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cedegrid"));
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("XDG_CONFIG_HOME");
        command
    }

    fn cedegrid(&self, args: &[&str]) -> Finished {
        Process::spawn(self.command(args)).finish(LIMIT)
    }

    /// The runs `ps --json` lists.
    fn runs(&self) -> Vec<Value> {
        let listed = self.cedegrid(&["ps", "--json"]).ok();
        let reply: Value = serde_json::from_str(&listed.stdout).unwrap();
        reply["runs"].as_array().expect("ps lists runs").clone()
    }

    fn record(&self, id: &str) -> Value {
        let runs = self.runs();
        runs.iter()
            .find(|run| run["run_id"] == id)
            .unwrap_or_else(|| panic!("no run {id} in {runs:?}"))
            .clone()
    }

    /// The ID of the only run.
    fn only_run(&self) -> String {
        let runs = self.runs();
        assert_eq!(runs.len(), 1, "{runs:?}");
        runs[0]["run_id"].as_str().unwrap().to_owned()
    }

    /// Waits until the run is over, and returns its record and how long that took.
    fn wait_ended(&self, id: &str, within: Duration) -> (Value, Duration) {
        let start = Instant::now();
        let record = poll(within, &format!("the end of run {id}"), || {
            Some(self.record(id)).filter(ended)
        });
        (record, start.elapsed())
    }

    /// Starts `job` with `run -d --json` and returns its run ID.
    fn detach(&self, job: &[String]) -> String {
        let started = self
            .cedegrid(&with_job(&["run", "-d", "--json", "--"], job))
            .ok();
        let reply: Value = serde_json::from_str(&started.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}", started.stdout));
        assert!(reply["control_level"].is_string(), "{reply}");
        assert!(reply["control_reason"].is_string(), "{reply}");
        reply["run_id"].as_str().expect("a run ID").to_owned()
    }

    /// Every process whose command line names this home, or None when they cannot be listed.
    fn processes(&self) -> Option<Vec<(libc::pid_t, String)>> {
        let listing = Command::new("ps")
            .args(["-A", "-ww", "-o", "pid=", "-o", "args="])
            .output()
            .ok()
            .filter(|listing| listing.status.success())?;
        let mine = format!("{}/", self.0.display());
        Some(
            String::from_utf8_lossy(&listing.stdout)
                .lines()
                .filter(|line| line.contains(&mine))
                .filter_map(|line| {
                    let (pid, args) = line.trim_start().split_once(' ')?;
                    Some((pid.parse().ok()?, args.to_owned()))
                })
                .collect(),
        )
    }

    /// This home's agents: the only processes the test ever signals.
    fn listed_agents(&self) -> Option<Vec<libc::pid_t>> {
        Some(
            self.processes()?
                .into_iter()
                .filter(|(_, args)| args.contains(" agent --local"))
                .map(|(pid, _)| pid)
                .collect(),
        )
    }

    fn agents(&self) -> Vec<libc::pid_t> {
        self.listed_agents().expect("ps lists processes")
    }

    /// Sends TERM to this home's agents and waits for them to end, then KILL to any left.
    fn stop_agents(&self) {
        for (signal, wait) in [(libc::SIGTERM, 15), (libc::SIGKILL, 5)] {
            let agents = self.listed_agents().unwrap_or_default();
            if agents.is_empty() {
                return;
            }
            for pid in agents {
                // SAFETY: kill has no memory preconditions; the pid was just listed with this
                // home in its command line. One that already ended gives ESRCH.
                unsafe { libc::kill(pid, signal) };
            }
            let end = Instant::now() + Duration::from_secs(wait);
            while Instant::now() < end
                && self
                    .listed_agents()
                    .is_some_and(|agents| !agents.is_empty())
            {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // Runs still live after a failure are ended through the agent, which acts only on
        // their verified processes, so no job outlives the test.
        if self
            .listed_agents()
            .is_some_and(|agents| !agents.is_empty())
        {
            let listed = self
                .command(&["ps", "--json"])
                .stderr(Stdio::null())
                .output()
                .ok()
                .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok());
            let live: Vec<String> = listed
                .iter()
                .flat_map(|reply| reply["runs"].as_array().cloned().unwrap_or_default())
                .filter(|run| !ended(run))
                .filter_map(|run| run["run_id"].as_str().map(str::to_owned))
                .collect();
            for id in &live {
                let _ = self
                    .command(&["stop", "--force", id])
                    .stderr(Stdio::null())
                    .output();
            }
        }
        self.stop_agents();
        // Supervisors exit once their runs are released; wait for them, never signal them.
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end
            && self
                .processes()
                .is_some_and(|processes| !processes.is_empty())
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        if std::thread::panicking() {
            eprintln!("kept {} as evidence", self.0.display());
            return;
        }
        let mut result = fs::remove_dir_all(&self.0);
        for _ in 0..40 {
            if result.is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
            result = fs::remove_dir_all(&self.0);
        }
        if let Err(error) = result {
            eprintln!("left {}: {error}", self.0.display());
        }
    }
}

/// Files below `dir` whose bytes hold `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let needle = needle.as_bytes();
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file()
                && fs::read(entry.path())
                    .unwrap()
                    .windows(needle.len())
                    .any(|window| window == needle)
            {
                found.push(entry.path());
            }
        }
    }
    found
}

/// A value no file holds by chance.
fn marker() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("cgmark{nanos}x")
}

/// T014, SC-001: with no state, `run` starts the agent, shows the job's output and leaves with
/// the job's exit code, and the run is in `ps` within 5 s of the command.
#[test]
fn a_first_run_starts_the_agent_and_returns_the_jobs_exit_code() {
    let home = Home::new();
    // `ps` with no agent lists nothing and starts nothing.
    let listed = home.cedegrid(&["ps", "--json"]).ok();
    assert_eq!(
        serde_json::from_str::<Value>(&listed.stdout).unwrap(),
        serde_json::json!({"runs": []})
    );
    assert!(home.agents().is_empty());
    assert!(!home.path().join(".local").exists());

    let script = "import sys, time\nprint('first output', flush=True)\ntime.sleep(1)\nsys.exit(7)";
    let python = python();
    let started = Instant::now();
    let viewer = Process::spawn(home.command(&["run", "--", &python, "-c", script]));
    let id = poll(Duration::from_secs(5), "the run in ps", || {
        home.runs()
            .first()
            .and_then(|run| run["run_id"].as_str().map(str::to_owned))
    });
    eprintln!("listed in ps after {:?}", started.elapsed());
    let done = viewer.finish(LIMIT);
    assert_eq!(done.code(), Some(7), "{}", done.stderr);
    assert_eq!(done.stdout, "first output\n");
    assert!(
        done.stderr.contains(&format!(
            "run {id} started through this account's local agent"
        )),
        "{}",
        done.stderr
    );
    assert!(
        done.stderr.contains("stopped with exit code 7"),
        "{}",
        done.stderr
    );
    let record = home.record(&id);
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["exit_code"], 7, "{record}");
    assert!(record["signal"].is_null(), "{record}");
    assert_eq!(home.agents().len(), 1);

    let done = home.cedegrid(&["run", "--", &python, "-c", "print('second output')"]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "second output\n");
}

/// T016, FR-009: the working directory, PATH, the venv and conda variables and `--env` values
/// reach the job. A run that reserves no GPU gets an empty `CUDA_VISIBLE_DEVICES`, whatever the
/// caller had, so it sees no device (src/agent/launch.rs).
#[test]
fn the_job_gets_the_callers_directory_and_environment() {
    let home = Home::new();
    let work = home.path().join("work dir");
    fs::create_dir(&work).unwrap();
    let path = format!(
        "{}:{}",
        home.path().join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let script = "import json, os\n\
names = ['PATH', 'HOME', 'VIRTUAL_ENV', 'CONDA_PREFIX', 'CONDA_DEFAULT_ENV', \
'CUDA_VISIBLE_DEVICES', 'RUN_NOTE', 'FROM_SHELL']\n\
print(json.dumps({'cwd': os.getcwd(), 'env': {n: os.environ.get(n) for n in names}}))\n";
    let python = python();
    let done = Process::spawn({
        let mut command = home.command(&[
            "run",
            "--env",
            "RUN_NOTE=a note with = and spaces",
            "--env",
            "FROM_SHELL",
            "--",
            &python,
            "-c",
            script,
        ]);
        command
            .current_dir(&work)
            .env("PATH", &path)
            .env("VIRTUAL_ENV", "/opt/venvs/test")
            .env("CONDA_PREFIX", "/opt/conda/envs/test")
            .env("CONDA_DEFAULT_ENV", "test")
            .env("CUDA_VISIBLE_DEVICES", "0")
            .env("FROM_SHELL", "this shell's value");
        command
    })
    .finish(LIMIT);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    let seen: Value = serde_json::from_str(&done.stdout).unwrap();
    assert_eq!(
        fs::canonicalize(seen["cwd"].as_str().unwrap()).unwrap(),
        work.canonicalize().unwrap()
    );
    let env = &seen["env"];
    assert_eq!(env["PATH"], path.as_str());
    assert_eq!(env["HOME"], home.path().to_str().unwrap());
    assert_eq!(env["VIRTUAL_ENV"], "/opt/venvs/test");
    assert_eq!(env["CONDA_PREFIX"], "/opt/conda/envs/test");
    assert_eq!(env["CONDA_DEFAULT_ENV"], "test");
    assert_eq!(env["CUDA_VISIBLE_DEVICES"], "");
    assert_eq!(env["RUN_NOTE"], "a note with = and spaces");
    assert_eq!(env["FROM_SHELL"], "this shell's value");
}

/// T016, FR-009: no environment value is written to the agent's state, its coordinator's state,
/// its log or `ps --json`. The job prints each value reversed, so its own output shows that the
/// value arrived without holding it.
#[test]
fn no_environment_value_is_written_to_state_logs_or_ps() {
    let home = Home::new();
    let base = marker();
    let [note, venv, conda, cuda] = ["n", "v", "c", "g"].map(|tag| format!("{base}{tag}"));
    let script = "import os\n\
for name in ['RUN_NOTE', 'VIRTUAL_ENV', 'CONDA_PREFIX', 'CUDA_VISIBLE_DEVICES']:\n    \
print(name, os.environ.get(name, '')[::-1])\n";
    let python = python();
    let note_flag = format!("RUN_NOTE={note}");
    let done = Process::spawn({
        let mut command = home.command(&["run", "--env", &note_flag, "--", &python, "-c", script]);
        command
            .env("VIRTUAL_ENV", &venv)
            .env("CONDA_PREFIX", &conda)
            .env("CUDA_VISIBLE_DEVICES", &cuda);
        command
    })
    .finish(LIMIT);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    let reversed = |value: &str| value.chars().rev().collect::<String>();
    assert_eq!(
        done.stdout,
        format!(
            "RUN_NOTE {}\nVIRTUAL_ENV {}\nCONDA_PREFIX {}\nCUDA_VISIBLE_DEVICES \n",
            reversed(&note),
            reversed(&venv),
            reversed(&conda)
        )
    );
    let listed = home.cedegrid(&["ps", "--json"]).ok();
    // The agent writes its log in full as it stops.
    home.stop_agents();
    assert!(home.agents().is_empty());
    let root = home.path().join(".local").join("state").join("cedegrid");
    for dir in ["state", "state-coordinator"] {
        assert!(root.join(dir).is_dir(), "{dir}");
    }
    assert!(root.join("agent.log").is_file());
    assert!(!listed.stdout.contains(&base), "{}", listed.stdout);
    // The state, the coordinator's state beside it, their control directories and the log.
    let stored: Vec<(String, Vec<PathBuf>)> = [&note, &venv, &conda, &cuda]
        .into_iter()
        .map(|value| (value.clone(), files_holding(&root, value)))
        .filter(|(_, files)| !files.is_empty())
        .collect();
    assert!(stored.is_empty(), "values stored: {stored:#?}");
}

/// FR-009: a run gets the environment of the shell it was started from, not that of the shell
/// whose run started the agent.
#[test]
fn a_later_run_gets_its_own_shells_environment() {
    let home = Home::new();
    let script = "import json, os\n\
print(json.dumps({n: os.environ.get(n) for n in ['VIRTUAL_ENV', 'UNNAMED']}))\n";
    let python = python();
    let first = Process::spawn({
        let mut command = home.command(&["run", "--", &python, "-c", script]);
        command
            .env("VIRTUAL_ENV", "/opt/venvs/first")
            .env("UNNAMED", "first shell");
        command
    })
    .finish(LIMIT);
    assert_eq!(first.code(), Some(0), "{}", first.stderr);
    let first: Value = serde_json::from_str(&first.stdout).unwrap();
    assert_eq!(first["VIRTUAL_ENV"], "/opt/venvs/first");
    // UNNAMED is neither named with --env nor among the values `run` passes.
    assert!(
        first["UNNAMED"].is_null(),
        "a value run does not pass reached the job: {first}"
    );
    // The second shell has no venv active.
    let second = Process::spawn({
        let mut command = home.command(&["run", "--", &python, "-c", script]);
        command.env_remove("VIRTUAL_ENV").env_remove("UNNAMED");
        command
    })
    .finish(LIMIT);
    assert_eq!(second.code(), Some(0), "{}", second.stderr);
    let second: Value = serde_json::from_str(&second.stdout).unwrap();
    assert_eq!(
        second,
        serde_json::json!({"VIRTUAL_ENV": null, "UNNAMED": null})
    );
}

/// T008: the socket's directory is private to the user, later runs reuse the agent that is up,
/// and a second agent finds the namespace lock and leaves the first one serving.
#[test]
fn the_socket_is_private_and_later_runs_reuse_the_agent() {
    let home = Home::new();
    let python = python();
    let done = home.cedegrid(&["run", "--", &python, "-c", "print('one')"]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "one\n");
    let socket = home.socket();
    let dir = fs::symlink_metadata(socket.parent().unwrap()).unwrap();
    assert!(dir.file_type().is_dir());
    assert_eq!(dir.mode() & 0o777, 0o700, "mode {:o}", dir.mode());
    // SAFETY: getuid has no preconditions and cannot fail.
    assert_eq!(dir.uid(), unsafe { libc::getuid() });
    assert!(
        fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket()
    );
    let agents = home.agents();
    assert_eq!(agents.len(), 1);

    let done = home.cedegrid(&["run", "--", &python, "-c", "print('two')"]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "two\n");
    assert_eq!(home.agents(), agents);

    let config = home.config();
    let second =
        Process::spawn(home.command(&["--config", config.to_str().unwrap(), "agent", "--local"]))
            .finish(Duration::from_secs(20));
    assert!(!second.status.success(), "a second agent started");
    assert!(
        second.stderr.contains("owns this state directory"),
        "{}",
        second.stderr
    );
    assert_eq!(home.agents(), agents);
    assert_eq!(home.runs().len(), 2);
}

/// T008: a socket directory other users can enter is never used: neither `run` nor the agent
/// itself listens there, and neither changes its mode.
#[test]
fn a_socket_directory_open_to_others_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let dir = home.socket().parent().unwrap().to_path_buf();
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let python = python();
    let done = home.cedegrid(&["run", "--", &python, "-c", "print('never')"]);
    assert_eq!(done.code(), Some(4), "{}", done.stderr);
    assert!(
        done.stderr.contains("open to other users"),
        "{}",
        done.stderr
    );
    assert_eq!(done.stdout, "");

    let config = home.config();
    let agent =
        Process::spawn(home.command(&["--config", config.to_str().unwrap(), "agent", "--local"]))
            .finish(Duration::from_secs(20));
    assert!(!agent.status.success(), "the agent listened");
    assert!(
        agent.stderr.contains("open to other users"),
        "{}",
        agent.stderr
    );
    assert!(home.agents().is_empty());
    assert!(!home.socket().exists());
    let mode = fs::metadata(&dir).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o755, "the mode was changed to {mode:o}");
}

/// T008: runs started at once with no agent up share the one agent that wins the namespace
/// lock; none of them fails because its own agent lost.
#[test]
fn concurrent_first_runs_share_one_agent() {
    let home = Home::new();
    let python = python();
    let scripts: Vec<String> = (0..4).map(|i| format!("print('run {i}')")).collect();
    let viewers: Vec<Process> = scripts
        .iter()
        .map(|script| Process::spawn(home.command(&["run", "--", &python, "-c", script])))
        .collect();
    for (i, viewer) in viewers.into_iter().enumerate() {
        let done = viewer.finish(LIMIT);
        assert_eq!(done.code(), Some(0), "run {i}: {}", done.stderr);
        assert_eq!(done.stdout, format!("run {i}\n"));
    }
    assert_eq!(home.agents().len(), 1);
    assert_eq!(home.runs().len(), 4);
}

/// T008: a local agent with `local.idle_exit_s` stays up while a run lasts longer than that,
/// exits once it has had no run for that long, and removes its socket; the next run starts a
/// new agent.
#[test]
fn a_local_agent_exits_when_idle_and_removes_its_socket() {
    let home = Home::new();
    home.write_config("\n[local]\nidle_exit_s = 2\n");
    let job = ticker(30);
    let mut viewer = Process::spawn(home.command(&with_job(&["run", "--"], &job)));
    viewer.wait_for_output("tick-0\n", LIMIT);
    let agents = home.agents();
    assert_eq!(agents.len(), 1);
    let done = viewer.finish(LIMIT);
    let ended_at = Instant::now();
    // The run took longer than the idle limit, and the agent served it to the end.
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, ticks(30));
    poll(Duration::from_secs(15), "the idle agent's exit", || {
        home.agents().is_empty().then_some(())
    });
    let idle = ended_at.elapsed();
    assert!(
        idle >= Duration::from_secs(1),
        "the agent left {idle:?} after the run"
    );
    assert!(!home.socket().exists(), "the socket is left behind");
    let log = fs::read_to_string(home.socket().with_file_name("agent.log")).unwrap();
    assert!(log.contains("\"event\":\"idle_exit\""), "{log}");

    let python = python();
    let done = home.cedegrid(&["run", "--", &python, "-c", "print('again')"]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "again\n");
    let restarted = home.agents();
    assert_eq!(restarted.len(), 1);
    assert_ne!(restarted, agents);
}

/// T020, T026: `run -d` returns at once while the run goes on, `logs` prints what the run wrote
/// so far, and `logs -f` follows it to its end.
#[test]
fn a_detached_run_keeps_running_and_logs_follow_it() {
    let home = Home::new();
    let job = ticker(50);
    let id = home.detach(&job);
    let state = home.record(&id)["state"].clone();
    assert!(state == "starting" || state == "running", "{state}");
    let partial = poll(Duration::from_secs(20), "the run's first output", || {
        Some(home.cedegrid(&["logs", &id]).ok().stdout).filter(|out| out.contains("tick-0\n"))
    });
    assert!(ticks(50).starts_with(&partial), "{partial}");
    assert!(!partial.contains("done"), "{partial}");
    assert_eq!(home.record(&id)["state"], "running");

    let followed = home.cedegrid(&["logs", "-f", &id]).ok();
    assert_eq!(followed.stdout, ticks(50));
    let record = home.record(&id);
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["exit_code"], 0, "{record}");
    assert!(record["signal"].is_null(), "{record}");
    assert_eq!(home.cedegrid(&["logs", &id]).ok().stdout, ticks(50));
    // The run's log directory keeps its output after it ends (R10, data-model Run.log).
    let log = PathBuf::from(record["log"].as_str().expect("a log directory"));
    assert_eq!(
        fs::read_to_string(log.join("stdout.log")).unwrap(),
        ticks(50)
    );

    // `run --json` names the same kind of directory when the run ends.
    let python = python();
    let done = home
        .cedegrid(&["run", "--json", "--", &python, "-c", "print('logged')"])
        .ok();
    let reply: Value = serde_json::from_str(&done.stdout).unwrap();
    let log = PathBuf::from(reply["log"].as_str().expect("a log directory"));
    assert_eq!(
        fs::read_to_string(log.join("stdout.log")).unwrap(),
        "logged\n"
    );
}

/// T020, FR-015: closing the viewer leaves the run running, and `logs -f` reattaches.
#[test]
fn closing_the_viewer_leaves_the_run_running() {
    let home = Home::new();
    let job = ticker(40);
    let mut viewer = Process::spawn(home.command(&with_job(&["run", "--"], &job)));
    viewer.wait_for_output("tick-0\n", LIMIT);
    let id = home.only_run();
    // A closed terminal hangs up the viewer.
    viewer.signal(libc::SIGHUP);
    let closed = viewer.finish(Duration::from_secs(10));
    assert_eq!(
        closed.status.signal(),
        Some(libc::SIGHUP),
        "{}",
        closed.status
    );
    assert_eq!(home.record(&id)["state"], "running");

    let followed = home.cedegrid(&["logs", "-f", &id]).ok();
    assert_eq!(followed.stdout, ticks(40));
    let record = home.record(&id);
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["exit_code"], 0, "{record}");
}

/// T026, FR-012: `stop` drains first, so the job runs on for the drain timeout (3 s by
/// default), and then ends it with TERM; `ps` shows how it ended.
#[test]
fn stop_drains_then_ends_the_run_with_term() {
    let home = Home::new();
    let job = ticker(300);
    let id = home.detach(&job);
    let before = poll(Duration::from_secs(20), "the run's first output", || {
        Some(tick_count(&home.cedegrid(&["logs", &id]).ok().stdout)).filter(|count| *count > 0)
    });
    let asked = Instant::now();
    let stopped = home.cedegrid(&["stop", &id]).ok();
    assert!(
        stopped.stderr.contains(&format!("stopping run {id}")),
        "{}",
        stopped.stderr
    );
    assert_eq!(home.record(&id)["state"], "draining");
    let (record, _) = home.wait_ended(&id, Duration::from_secs(20));
    let took = asked.elapsed();
    assert!(
        took >= Duration::from_millis(2900),
        "the run ended {took:?} after the stop, before the drain timeout"
    );
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["signal"], libc::SIGTERM, "{record}");
    assert!(record["exit_code"].is_null(), "{record}");
    let output = home.cedegrid(&["logs", &id]).ok().stdout;
    let after = tick_count(&output);
    assert!(
        // The drain lasts 3 s at a tick a tenth of a second; a slow runner still shows a third.
        after >= before + 10,
        "the job printed {before} ticks before the stop and {after} in all"
    );
    assert!(!output.contains("done"), "{output}");
    let table = home.cedegrid(&["ps"]).ok().stdout;
    assert!(
        // The table shows `run-` and 8 hex digits.
        table.lines().any(|line| line.contains(&id[..12])
            && line.contains("stopped")
            && line.contains("signal 15")),
        "{table}"
    );
}

/// T026, FR-012: `stop --force` skips the drain and ends the run at once, and the viewer leaves
/// with 128 plus the signal.
#[test]
fn stop_force_ends_the_run_at_once() {
    let home = Home::new();
    let job = ticker(300);
    let mut viewer = Process::spawn(home.command(&with_job(&["run", "--"], &job)));
    viewer.wait_for_output("tick-0\n", LIMIT);
    let id = home.only_run();
    let asked = Instant::now();
    let stopped = home.cedegrid(&["stop", "--force", &id]).ok();
    assert!(
        stopped.stderr.contains(&format!("ending run {id} now")),
        "{}",
        stopped.stderr
    );
    let (record, _) = home.wait_ended(&id, Duration::from_secs(10));
    let took = asked.elapsed();
    // One monitor interval and the TERM, well inside the 3 s drain a plain stop waits.
    assert!(
        took < Duration::from_secs(2),
        "the forced stop took {took:?}"
    );
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["signal"], libc::SIGTERM, "{record}");
    assert!(record["exit_code"].is_null(), "{record}");
    let done = viewer.finish(Duration::from_secs(10));
    assert_eq!(done.code(), Some(128 + libc::SIGTERM), "{}", done.stderr);
    assert!(
        done.stderr.contains("stopped by signal 15"),
        "{}",
        done.stderr
    );
}

/// T020, FR-015: Ctrl-C once in the viewer drains the run and ends it after the drain timeout;
/// a second Ctrl-C ends it at once.
#[test]
fn ctrl_c_in_the_viewer_drains_and_a_second_one_ends_the_run() {
    let home = Home::new();
    let job = ticker(300);
    let mut viewer = Process::spawn(home.command(&with_job(&["run", "--"], &job)));
    viewer.wait_for_output("tick-0\n", LIMIT);
    let first = home.only_run();
    let pressed = Instant::now();
    viewer.signal(libc::SIGINT);
    poll(Duration::from_secs(5), "the drain", || {
        (home.record(&first)["state"] == "draining").then_some(())
    });
    let (record, _) = home.wait_ended(&first, Duration::from_secs(20));
    let took = pressed.elapsed();
    assert!(
        took >= Duration::from_millis(2900),
        "one Ctrl-C ended the run {took:?} after, before the drain timeout"
    );
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["signal"], libc::SIGTERM, "{record}");
    let done = viewer.finish(Duration::from_secs(10));
    assert_eq!(done.code(), Some(128 + libc::SIGTERM), "{}", done.stderr);
    assert!(
        done.stderr.contains(&format!("stopping run {first}")),
        "{}",
        done.stderr
    );

    let mut viewer = Process::spawn(home.command(&with_job(&["run", "--"], &job)));
    viewer.wait_for_output("tick-0\n", LIMIT);
    let runs = home.runs();
    let second = runs
        .iter()
        .filter_map(|run| run["run_id"].as_str())
        .find(|id| *id != first)
        .expect("a second run")
        .to_owned();
    viewer.signal(libc::SIGINT);
    poll(Duration::from_secs(5), "the drain", || {
        (home.record(&second)["state"] == "draining").then_some(())
    });
    let pressed = Instant::now();
    viewer.signal(libc::SIGINT);
    let (record, _) = home.wait_ended(&second, Duration::from_secs(10));
    let took = pressed.elapsed();
    assert!(
        took < Duration::from_secs(2),
        "the second Ctrl-C ended the run {took:?} after"
    );
    assert_eq!(record["state"], "stopped", "{record}");
    assert_eq!(record["signal"], libc::SIGTERM, "{record}");
    let done = viewer.finish(Duration::from_secs(10));
    assert_eq!(done.code(), Some(128 + libc::SIGTERM), "{}", done.stderr);
    assert!(
        done.stderr.contains(&format!("ending run {second} now")),
        "{}",
        done.stderr
    );
}

/// contracts/cli.md: `run` refuses flags it cannot honor with exit 3 before it starts anything;
/// with `--json` the refusal is one error object on stderr.
#[test]
fn refused_flags_exit_3_and_start_nothing() {
    let home = Home::new();
    let python = python();
    let cases: [(&[&str], &str, &str); 5] = [
        (
            &["--unprotected"],
            "ERR_CEDEGRID_UNPROTECTED_CONFIRMATION",
            "--confirm-unprotected",
        ),
        (
            &["--admit-immediately"],
            "ERR_CEDEGRID_ADMIT_CONFIRMATION",
            "--confirm-admit-immediately",
        ),
        (&["--mode", "bogus"], "ERR_CEDEGRID_RUN_REFUSED", "bogus"),
        (
            &["--mode", "disk=neutral"],
            "ERR_CEDEGRID_RUN_REFUSED",
            "disk",
        ),
        (
            &["--allocation-class", "bogus"],
            "ERR_CEDEGRID_RUN_REFUSED",
            "bogus",
        ),
    ];
    for (flags, code, needle) in cases {
        let job = [python.as_str(), "-c", "print('never')"];
        let text: Vec<&str> = ["run"]
            .iter()
            .chain(flags)
            .chain(&["--"])
            .chain(&job)
            .copied()
            .collect();
        let done = home.cedegrid(&text);
        assert_eq!(done.code(), Some(3), "{flags:?}: {}", done.stderr);
        assert_eq!(done.stdout, "", "{flags:?}");
        assert!(
            done.stderr.starts_with("cedegrid: ") && done.stderr.contains(needle),
            "{flags:?}: {}",
            done.stderr
        );

        let json: Vec<&str> = ["run", "--json"]
            .iter()
            .chain(flags)
            .chain(&["--"])
            .chain(&job)
            .copied()
            .collect();
        let done = home.cedegrid(&json);
        assert_eq!(done.code(), Some(3), "{flags:?}: {}", done.stderr);
        assert_eq!(done.stdout, "", "{flags:?}");
        let error: Value = serde_json::from_str(&done.stderr)
            .unwrap_or_else(|error| panic!("{flags:?}: {error}: {}", done.stderr));
        assert_eq!(error.as_object().unwrap().len(), 1, "{error}");
        assert_eq!(error["error"].as_object().unwrap().len(), 2, "{error}");
        assert_eq!(error["error"]["code"], code, "{flags:?}: {error}");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(needle), "{flags:?}: {message}");
        assert!(!message.starts_with("ERR_CEDEGRID_"), "{message}");
    }
    assert!(home.agents().is_empty());
    assert!(
        !home.path().join(".local").exists(),
        "a refused run left state"
    );
}

/// contracts/cli.md: a flag value the parser rejects is an invalid flag too, so it exits 3, and
/// with `--json` the refusal is one error object on stderr.
#[test]
fn a_flag_value_the_parser_rejects_exits_3_with_a_json_error() {
    let home = Home::new();
    let python = python();
    let done = home.cedegrid(&[
        "run",
        "--json",
        "--threads",
        "4",
        "--",
        &python,
        "-c",
        "print('never')",
    ]);
    assert_eq!(done.code(), Some(3), "{}", done.stderr);
    let error: Value = serde_json::from_str(&done.stderr)
        .unwrap_or_else(|error| panic!("{error}: {}", done.stderr));
    assert!(error["error"]["code"].is_string(), "{error}");
    assert!(error["error"]["message"].is_string(), "{error}");
    assert!(home.agents().is_empty());
}

/// T063, T064 (FR-062, research R13): a run whose one thread holds a core while it may use
/// several is flagged as a bottleneck in `ps --json`, with the main thread as the cause, once
/// the rule has held for the whole window. Linux reads per-thread usage; with one CPU the rule
/// cannot hold and the test has nothing to check.
#[cfg(target_os = "linux")]
#[test]
fn a_one_thread_run_on_many_cores_is_flagged_as_a_bottleneck() {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        eprintln!("skipped: the bottleneck rule needs at least two CPUs");
        return;
    }
    let home = Home::new();
    home.write_config("\n[bottleneck]\nwindow_intervals = 2\n");
    let job = vec![
        python(),
        "-c".to_owned(),
        "import time\nend = time.monotonic() + 40\nwhile time.monotonic() < end: pass\n".to_owned(),
    ];
    let viewer = Process::spawn(home.command(&with_job(&["run", "--"], &job)));
    let id = poll(Duration::from_secs(10), "the run in ps", || {
        home.runs()
            .first()
            .and_then(|run| run["run_id"].as_str().map(str::to_owned))
    });
    let bottleneck = |record: &Value| {
        record["flags"]
            .as_array()?
            .iter()
            .find(|flag| flag["kind"] == "bottleneck")
            .cloned()
    };
    let flag = poll(Duration::from_secs(30), "the bottleneck flag", || {
        bottleneck(&home.record(&id))
    });
    assert!(
        flag["causes"]
            .as_array()
            .is_some_and(|causes| causes.iter().any(|cause| cause["cause"] == "main_thread")),
        "{flag}"
    );
    home.cedegrid(&["stop", "--force", &id]).ok();
    // The end-of-run summary says it, and the ended run keeps the flag (FR-060).
    let done = viewer.finish(LIMIT);
    assert!(
        done.stderr
            .contains(&format!("run {id} had a single-core bottleneck")),
        "{}",
        done.stderr
    );
    let (record, _) = home.wait_ended(&id, LIMIT);
    assert_eq!(bottleneck(&record), Some(flag), "{record}");
}

/// T022: a script that uses the SDK under `run` gets the same worker context as an SDK task:
/// its context and target file are there, and a `stop` reaches it as a drain it can see
/// before the TERM, so it can save its work and end on its own.
#[test]
fn an_sdk_script_under_run_sees_its_context_and_the_drain() {
    let home = Home::new();
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("python");
    let script = r#"import os, sys, time
from cedegrid import WorkerContext
context = WorkerContext.from_env()
print('context', context.identity['task_id'].startswith('run-'), flush=True)
print('target', bool(os.environ.get('CEDEGRID_RESOURCE_TARGET_FILE')), flush=True)
end = time.monotonic() + 30
while time.monotonic() < end:
    if context.draining():
        print('drained', flush=True)
        sys.exit(0)
    time.sleep(0.05)
print('no drain', flush=True)
"#;
    let job = [
        python(),
        "-u".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
    ];
    let pythonpath = format!("PYTHONPATH={}", sdk.display());
    let mut flags = vec!["run", "--env", pythonpath.as_str(), "--"];
    flags.extend(job.iter().map(String::as_str));
    let mut viewer = Process::spawn(home.command(&flags));
    viewer.wait_for_output("target True\n", LIMIT);
    let id = home.only_run();
    home.cedegrid(&["stop", &id]).ok();
    let done = viewer.finish(LIMIT);
    assert!(done.stdout.contains("context True\n"), "{}", done.stdout);
    assert!(
        done.stdout.contains("drained\n"),
        "{}\n{}",
        done.stdout,
        done.stderr
    );
    let (record, _) = home.wait_ended(&id, LIMIT);
    // It ended by itself during the drain, before any TERM.
    assert_eq!(record["exit_code"], 0, "{record}");
}

/// FR-016: `run --tty` gives the job a terminal for its input and output; without it the job
/// has none.
#[test]
fn a_tty_run_gets_a_terminal() {
    let home = Home::new();
    let python = python();
    let probe = "import sys; print('tty', sys.stdin.isatty(), sys.stdout.isatty())";
    let done = home.cedegrid(&["run", "--tty", "--", &python, "-c", probe]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    // A terminal ends its lines with a carriage return too.
    assert_eq!(done.stdout.replace('\r', ""), "tty True True\n");
    let done = home.cedegrid(&["run", "--", &python, "-c", probe]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "tty False False\n");
}

/// T065 (FR-061): `--threads auto` sets the OpenMP, MKL and OpenBLAS thread counts to the CPUs
/// the run may use at launch, and a count the run sets itself wins.
#[test]
fn threads_auto_sets_the_thread_counts_the_run_does_not() {
    let home = Home::new();
    let python = python();
    let probe = "import os; print(*(os.environ.get(n) for n in ('OMP_NUM_THREADS', 'MKL_NUM_THREADS', 'OPENBLAS_NUM_THREADS')))";
    let cpus = std::thread::available_parallelism()
        .unwrap()
        .get()
        .to_string();
    let done = home.cedegrid(&["run", "--threads", "auto", "--", &python, "-c", probe]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, format!("{cpus} {cpus} {cpus}\n"));
    let done = home.cedegrid(&[
        "run",
        "--threads",
        "auto",
        "--env",
        "MKL_NUM_THREADS=3",
        "--",
        &python,
        "-c",
        probe,
    ]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, format!("{cpus} 3 {cpus}\n"));
    // Without it the run gets none of them.
    let done = home.cedegrid(&["run", "--", &python, "-c", probe]);
    assert_eq!(done.stdout, "None None None\n");
}

/// T015 (FR-005): `--from-json` runs the task in a job JSON as the SDKs build it, or a job with
/// one task. Its fields count after the flags and before any per-job entry, and `--explain`
/// names the file as their source. The job's command runs in the job's directory.
#[test]
fn a_job_json_runs_with_its_fields_and_flags_override_them() {
    let home = Home::new();
    let python = python();
    let work = home.path().join("job dir");
    fs::create_dir(&work).unwrap();
    let probe = "import json, os\n\
print(json.dumps({'cwd': os.getcwd(), 'note': os.environ.get('JOB_NOTE'), \
'other': os.environ.get('JOB_OTHER')}))\n";
    let task = serde_json::json!({
        "task_id": "from-the-sdk",
        "assignment_id": "",
        "argv": [python, "-c", probe],
        "cwd": work,
        "env": {"JOB_NOTE": "from the job", "JOB_OTHER": "kept"},
        "resources": {"cpu_millicores": 500, "ram_mib": 300, "gpu_memory_mib": {}},
        "replay_safe": false,
        "class": "opportunistic",
        "no_escape": false,
        "single_process": false,
        "required_controls": [],
        "allow_fallback": true,
        "max_attempts": 2,
        "contention": {"modes": {"cpu": "neutral"}},
    });
    let file = home.path().join("job.json");
    fs::write(&file, task.to_string()).unwrap();
    let file_text = file.to_str().unwrap();

    // `--explain` with no command typed shows the values and starts nothing.
    let shown = home
        .cedegrid(&[
            "run",
            "--explain",
            "--json",
            "--from-json",
            file_text,
            "--ram-mib",
            "256",
        ])
        .ok();
    let effective: Value = serde_json::from_str(&shown.stdout).unwrap();
    let row = |field: &str| -> Value {
        effective["effective"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["field"] == field)
            .unwrap_or_else(|| panic!("no {field} in {effective}"))
            .clone()
    };
    for (field, value, source) in [
        ("cpu_millicores", serde_json::json!(500), "job_json"),
        ("ram_mib", serde_json::json!(256), "flag"),
        (
            "allocation_class",
            serde_json::json!("opportunistic"),
            "job_json",
        ),
        ("max_attempts", serde_json::json!(2), "job_json"),
        (
            "contention_modes.cpu",
            serde_json::json!("neutral"),
            "job_json",
        ),
    ] {
        let row = row(field);
        assert_eq!(row["value"], value, "{row}");
        assert_eq!(row["source"], source, "{row}");
        if source == "job_json" {
            assert_eq!(row["file"], file_text, "{row}");
        }
    }
    // Environment values are named, never shown.
    assert!(!shown.stdout.contains("from the job"), "{}", shown.stdout);
    assert!(
        home.agents().is_empty(),
        "--explain alone started the agent"
    );

    // The job runs from its own directory, and a flag replaces one of its values.
    let done = home
        .cedegrid(&[
            "run",
            "--from-json",
            file_text,
            "--env",
            "JOB_NOTE=from a flag",
        ])
        .ok();
    let seen: Value = serde_json::from_str(&done.stdout).unwrap();
    assert_eq!(
        fs::canonicalize(seen["cwd"].as_str().unwrap()).unwrap(),
        work.canonicalize().unwrap()
    );
    assert_eq!(seen["note"], "from a flag");
    assert_eq!(seen["other"], "kept");

    // A job with one task runs the same way; a command typed here replaces the job's.
    let job = serde_json::json!({"job_id": "one", "pool_id": "local", "tasks": [task]});
    fs::write(&file, job.to_string()).unwrap();
    let done = home
        .cedegrid(&[
            "run",
            "--from-json",
            file_text,
            "--",
            &python,
            "-c",
            "import os; print(os.environ['JOB_OTHER'])",
        ])
        .ok();
    assert_eq!(done.stdout, "kept\n");

    // A job with two tasks, input artifacts or `--save` beside it is refused with exit 3.
    let two = serde_json::json!({"job_id": "two", "pool_id": "local", "tasks": [task, task]});
    let mut fetching = task.clone();
    fetching["input_artifacts"] =
        serde_json::json!([{"name": "data", "sha256": "0".repeat(64), "size": 1}]);
    for (job, flags, needle) in [
        (two, vec![], "holds 2 tasks"),
        (fetching, vec![], "input artifacts"),
        (task.clone(), vec!["--save"], "--save"),
    ] {
        fs::write(&file, job.to_string()).unwrap();
        let args: Vec<&str> = ["run", "--from-json", file_text]
            .into_iter()
            .chain(flags)
            .collect();
        let done = home.cedegrid(&args);
        assert_eq!(done.code(), Some(3), "{needle}: {}", done.stderr);
        assert!(done.stderr.contains(needle), "{needle}: {}", done.stderr);
    }
}

/// T082 (FR-043) on Linux, end to end: a run gets the core lever, its granted cores show in
/// `ps --json`, and a thread that sets its own mask is left there, shown in the run's flags with
/// its thread ID and the `ps` table, and recorded once in the agent's log. A possibly
/// misdirected thread takes the same path; its detection needs a thread that exits within one
/// call, which `thread_id_call_reports_a_real_thread_that_exits_between_the_checks` forces.
#[cfg(target_os = "linux")]
#[test]
fn a_thread_on_its_own_mask_is_left_there_and_shown_once() {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cpus < 2 {
        eprintln!("skipped: a mask of its own needs at least two CPUs");
        return;
    }
    let home = Home::new();
    let pid_file = home.path().join("job.pid");
    let script = format!(
        "import os, time\n\
os.sched_setaffinity(0, {{min(os.sched_getaffinity(0))}})\n\
open({:?}, 'w').write(str(os.getpid()))\n\
time.sleep(60)\n",
        pid_file.to_str().unwrap()
    );
    let id = home.detach(&[python(), "-c".to_owned(), script]);
    let pid: u64 = poll(Duration::from_secs(20), "the job's PID", || {
        fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
    });
    let record = poll(Duration::from_secs(30), "the own_affinity flag", || {
        let record = home.record(&id);
        record["flags"]
            .as_array()?
            .iter()
            .any(|flag| flag["kind"] == "own_affinity")
            .then_some(record)
    });
    assert!(
        record["granted_cores"]
            .as_array()
            .is_some_and(|cores| !cores.is_empty()),
        "{record}"
    );
    let flag = record["flags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|flag| flag["kind"] == "own_affinity")
        .unwrap();
    assert_eq!(flag["thread_ids"], serde_json::json!([pid]), "{record}");
    let table = home.cedegrid(&["ps"]).ok().stdout;
    assert!(table.contains(&format!("own affinity ({pid})")), "{table}");
    // Some more intervals pass; the thread is still reported once.
    std::thread::sleep(Duration::from_secs(3));
    let log = fs::read_to_string(home.socket().with_file_name("agent.log")).unwrap();
    let events = log
        .lines()
        .filter(|line| line.contains("\"event\":\"own_affinity\""))
        .count();
    assert_eq!(events, 1, "{log}");
    home.cedegrid(&["stop", "--force", &id]).ok();
}

/// 003 Q1: an agent handed a listening socket, as a holding System mode unit hands it, serves
/// `run` on it, and leaves the socket file to the one that bound it when it idles out; the next
/// connection waits in the socket for the next agent.
#[test]
fn an_agent_serves_a_socket_it_was_handed_and_leaves_it() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let home = Home::new();
    home.write_config("\n[local]\nidle_exit_s = 3\n");
    let socket = home.socket();
    let dir = socket.parent().unwrap();
    fs::create_dir_all(dir).unwrap();
    fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let fd = listener.as_raw_fd();
    let start = || {
        let config = home.config();
        let mut command = home.command(&[
            "--config",
            config.to_str().unwrap(),
            "agent",
            "--local",
            "--listen-fd",
            "3",
        ]);
        // SAFETY: dup2 and fcntl are async-signal-safe and touch only descriptor 3. A socket
        // already at 3 only loses its close-on-exec flag.
        unsafe {
            command.pre_exec(move || {
                let moved = if fd == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0)
                } else {
                    libc::dup2(fd, 3)
                };
                if moved < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Process::spawn(command)
    };
    let agent = start();
    let python = python();
    let done = home.cedegrid(&["run", "--", &python, "-c", "print('served')"]);
    assert_eq!(done.code(), Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "served\n");
    let ended = agent.finish(LIMIT);
    assert!(ended.status.success(), "{}", ended.stderr);
    assert!(
        socket.exists(),
        "the agent removed a socket it did not bind"
    );
    // A client now waits in the socket until another agent takes it.
    let listed = Process::spawn(home.command(&["ps", "--json"]));
    std::thread::sleep(Duration::from_millis(300));
    let agent = start();
    let listed = listed.finish(LIMIT).ok();
    let reply: Value = serde_json::from_str(&listed.stdout).unwrap();
    assert_eq!(reply["runs"].as_array().map(Vec::len), Some(1), "{reply}");
    agent.finish(LIMIT);
}

/// T077 (data-model Run.thread_identity): `ps --json` names how thread-ID calls fix a thread:
/// `proc_start_time` with `CEDEGRID_TEST_FORCE_PROC_THREADS=1`, else the kernel's thread pidfd
/// where it has one; elsewhere no such call is made.
#[test]
fn ps_shows_the_thread_identity_path() {
    for forced in [false, true] {
        let home = Home::new();
        let python = python();
        let mut command = home.command(&["run", "-d", "--json", "--", &python, "-c", "pass"]);
        if forced {
            command.env("CEDEGRID_TEST_FORCE_PROC_THREADS", "1");
        }
        let started = Process::spawn(command).finish(LIMIT).ok();
        let id: Value = serde_json::from_str(&started.stdout).unwrap();
        let record = home.record(id["run_id"].as_str().unwrap());
        let path = &record["thread_identity"];
        if cfg!(target_os = "linux") {
            if forced {
                assert_eq!(path, "proc_start_time", "{record}");
            } else {
                assert!(
                    path == "thread_pidfd" || path == "proc_start_time",
                    "{record}"
                );
            }
        } else {
            assert!(path.is_null(), "{record}");
        }
        home.stop_agents();
    }
}

/// 003 research R5 and G6 on Linux, end to end: a lever run starts on the cores the policy
/// grants it before its authorization, with no wait for an interval: its first mask is the
/// grant the agent logged, and the log gives the grant's cost, the start latency it adds.
#[cfg(target_os = "linux")]
#[test]
fn a_lever_run_starts_on_its_grant() {
    let home = Home::new();
    let python = python();
    let probe = "import os; print(*sorted(os.sched_getaffinity(0)))";
    for mode in ["yield-first", "performance"] {
        let done = home.cedegrid(&["run", "--mode", mode, "--", &python, "-c", probe]);
        assert_eq!(done.code(), Some(0), "{mode}: {}", done.stderr);
        let first: Vec<u32> = done
            .stdout
            .split_whitespace()
            .map(|cpu| cpu.parse().unwrap())
            .collect();
        let log = fs::read_to_string(home.socket().with_file_name("agent.log")).unwrap();
        let grants: Vec<Value> = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["event"] == "start_cores")
            .collect();
        let grant = grants
            .last()
            .unwrap_or_else(|| panic!("{mode}: no start_cores in {log}"));
        eprintln!(
            "{mode}: started on {first:?} ({}), grant computed in {} us",
            grant["start"], grant["computed_us"]
        );
        if grant["start"] == "wide" {
            // Beside another account's cgroup on the grant: the whole mask, as plain Linux.
            let scope: Vec<u32> =
                (0..std::thread::available_parallelism().unwrap().get() as u32).collect();
            assert_eq!(first, scope, "{mode}: {log}");
        } else {
            assert_eq!(grant["start"], "grant", "{mode}: {log}");
            assert_eq!(serde_json::json!(first), grant["cpus"], "{mode}: {log}");
        }
    }
}
