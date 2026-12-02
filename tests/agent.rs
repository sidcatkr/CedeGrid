#![cfg(unix)]
use cedegrid::{
    agent::SupervisorSpec,
    config::{Config, NodeMode},
    execution_model::*,
    model::Resources,
    protocol::{Assignment, Lease},
    state::StateStore,
    supervision::ExecutionOutcome,
};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};
/// A test's directory, removed on drop after success, failure or panic. The agent
/// refuses state outside the runtime home, and the macOS default TMPDIR is not in
/// it, so it lives in the current directory, the repository root under cargo. Only
/// a killed run leaves it behind.
struct TestDir(PathBuf);
impl TestDir {
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        // The namespace control directory beside a state root here goes with it.
        if let Ok(control) = cedegrid::namespace::control_dir_for(&self.0)
            && control.exists()
        {
            let _ = fs::remove_dir_all(control);
        }
        // The test's own processes may still be exiting, so removal is retried.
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
fn directory() -> TestDir {
    TestDir(
        tempfile::Builder::new()
            .prefix(".agent-test-")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap()
            .keep(),
    )
}
/// A process the test started, killed and reaped on drop so that a failing test
/// never leaves it writing into its directory.
struct Owned(Child);
impl std::ops::Deref for Owned {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}
impl std::ops::DerefMut for Owned {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // Cleanup only: the process may already have exited and been reaped.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// A failing test leaves neither its directory nor its processes behind, even
/// while one of them still writes into the directory.
#[test]
fn a_failing_test_leaves_no_directory_or_process_behind() {
    let seen = std::sync::Mutex::new(None);
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let dir = directory();
        // One process that recreates the directory while it runs, so a survivor
        // would show.
        let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
        let _writer = Owned(
            Command::new(python)
                .args([
                    "-c",
                    "import os,sys\nwhile True:\n    os.makedirs(sys.argv[1]+'/w',exist_ok=True)\n    open(sys.argv[1]+'/w/log','a').write('x')\n",
                ])
                .arg(dir.path())
                .spawn()
                .unwrap(),
        );
        *seen.lock().unwrap() = Some(dir.path().to_owned());
        std::thread::sleep(Duration::from_millis(100));
        panic!("deliberate failure to check cleanup");
    }));
    assert!(failed.is_err());
    let path = seen.into_inner().unwrap().unwrap();
    assert!(!path.exists(), "{} survived the panic", path.display());
    std::thread::sleep(Duration::from_millis(300));
    assert!(!path.exists(), "a process recreated {}", path.display());
}

fn clock_ms() -> u64 {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) },
        0
    );
    time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
}
fn spec(dir: &Path, class: AllocationClass, argv: Vec<String>) -> SupervisorSpec {
    let mut config = Config {
        node_id: "node".into(),
        node_mode: NodeMode::Guaranteed,
        state_dir: dir.join("state"),
        ..Config::default()
    };
    config.execution.enabled = true;
    config.execution.prepare_timeout_ms = 2000;
    config.execution.release_confirm_timeout_ms = 1000;
    config.cpu.reserve_physical_cores = 0;
    config.ram.reserve_mib = 0;
    config.ram.reserve_percent = 0;
    config.lifecycle.drain_timeout_ms = 50;
    config.lifecycle.term_grace_ms = 50;
    config.lifecycle.heartbeat_interval_ms = 100;
    config.lifecycle.allocation_lease_ms = 2000;
    let output_dir = dir.join("output");
    fs::create_dir(&output_dir).unwrap();
    let request = LaunchRequest {
        task_id: "task".into(),
        assignment_id: "assignment".into(),
        argv,
        cwd: dir.to_path_buf(),
        env: BTreeMap::new(),
        resources: Resources {
            cpu_millicores: 100,
            ram_mib: 32,
            gpu_memory_mib: BTreeMap::new(),
        },
        replay_safe: true,
        class,
        no_escape: true,
        single_process: true,
        managed_child_limit: 0,
        max_attempts: None,
        input_artifacts: vec![],
        required_controls: vec![],
        allow_fallback: true,
        core_lever: false,
        threads: None,
        contention: None,
    };
    SupervisorSpec {
        config,
        assignment: Assignment {
            node_id: "node".into(),
            generation: 7,
            coordinator_epoch: 3,
            request,
            checkpoint: None,
        },
        capacity: Resources {
            cpu_millicores: 8000,
            ram_mib: 2048,
            gpu_memory_mib: BTreeMap::new(),
        },
        envelope: None,
        output_dir,
        control_token: None,
        nofile_soft: None,
        launched_at_unix_ms: None,
        cpu_placement: None,
        sched_idle: false,
        tty: false,
        env_on_pipe: false,
    }
}
fn start(spec: &SupervisorSpec) -> (Owned, ChildStdin, mpsc::Receiver<serde_json::Value>) {
    let bootstrap_store =
        StateStore::open_with_profile(&spec.config.state_dir, spec.config.storage_profile).unwrap();
    let namespace = serde_json::to_string(bootstrap_store.namespace_guard().identity()).unwrap();
    let path = spec.output_dir.join("spec.json");
    fs::write(&path, serde_json::to_vec(spec).unwrap()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cedegrid"))
        .arg("__assignment-supervisor")
        .arg(path)
        .env("TMPDIR", &spec.output_dir)
        .env("CEDEGRID_SUPERVISOR_STATE_ROOT", &spec.config.state_dir)
        .env("CEDEGRID_SUPERVISOR_NAMESPACE", namespace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str(&line) {
                let _ = tx.send(value);
            }
        }
    });
    (Owned(child), input, rx)
}
fn wait(child: &mut Child) -> std::process::ExitStatus {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > end {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("owned test supervisor failed deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn authorize(input: &mut ChildStdin, lease_ms: u64) {
    let lease = Lease {
        assignment_id: "assignment".into(),
        generation: 7,
        coordinator_epoch: 3,
        sequence: 1,
        valid_for_ms: lease_ms,
        drain: false,
    };
    writeln!(input,"{}",serde_json::json!({"kind":"authorize","lease":lease,"expires_monotonic_ms":clock_ms()+lease_ms})).unwrap();
    input.flush().unwrap();
}
#[test]
fn independent_supervisor_agent_loss_before_authorization_never_executes() {
    let dir = directory();
    let marker = dir.path().join("must-not-run");
    let spec = spec(
        dir.path(),
        AllocationClass::Guaranteed,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("printf forbidden > '{}'", marker.display()),
        ],
    );
    let (mut child, input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    drop(input);
    assert!(!wait(&mut child).success());
    assert!(!marker.exists());
    let rows = StateStore::open(&spec.config.state_dir)
        .unwrap()
        .executions()
        .unwrap();
    assert_eq!(rows[0].phase, ExecutionPhase::Released);
    assert_eq!(rows[0].generation, 7);
}
#[test]
fn independent_supervisor_agent_loss_holds_until_the_lease_expires() {
    for class in [AllocationClass::Opportunistic, AllocationClass::Guaranteed] {
        let dir = directory();
        let spec = spec(
            dir.path(),
            class,
            vec![
                std::env::current_exe().unwrap().display().to_string(),
                "--ignored".into(),
                "--exact".into(),
                "full_single_cpu_fixture".into(),
            ],
        );
        let (mut child, mut input, rx) = start(&spec);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
            "prepared"
        );
        authorize(&mut input, 1000);
        drop(input);
        assert!(wait(&mut child).success());
        let outcome: ExecutionOutcome = serde_json::from_slice(
            &fs::read(spec.output_dir.join("execution-outcome.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(outcome.record.phase, ExecutionPhase::Released);
        // Opportunistic work yields at its lease expiry, not at the moment of loss.
        assert_eq!(outcome.yielded, class == AllocationClass::Opportunistic);
        if class == AllocationClass::Opportunistic {
            assert!(outcome.drain_started_ms.unwrap() >= 900, "{outcome:?}");
        } else {
            assert_eq!(outcome.exit_code, Some(0));
        }
    }
}
#[test]
fn delayed_authorization_cannot_extend_its_remote_deadline() {
    let dir = directory();
    let marker = dir.path().join("must-not-run");
    let spec = spec(
        dir.path(),
        AllocationClass::Guaranteed,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("printf forbidden > '{}'", marker.display()),
        ],
    );
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    let lease = Lease {
        assignment_id: "assignment".into(),
        generation: 7,
        coordinator_epoch: 3,
        sequence: 1,
        valid_for_ms: 1000,
        drain: false,
    };
    writeln!(
        input,
        "{}",
        serde_json::json!({"kind":"authorize","lease":lease,"expires_monotonic_ms":clock_ms()-1})
    )
    .unwrap();
    assert!(!wait(&mut child).success());
    assert!(!marker.exists());
}

#[test]
#[ignore = "owned subprocess fixture"]
fn full_single_cpu_fixture() {
    let until = Instant::now() + Duration::from_secs(3);
    let threads: usize = std::env::var("CEDEGRID_TEST_BUSY_THREADS")
        .ok()
        .map(|v| v.parse().unwrap())
        .unwrap_or(1);
    let mut workers = vec![];
    for _ in 0..threads {
        workers.push(std::thread::spawn(move || {
            let mut value = 1u64;
            while Instant::now() < until {
                value =
                    std::hint::black_box(value.wrapping_mul(6364136223846793005).wrapping_add(1));
            }
            std::hint::black_box(value);
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
}

fn busy_envelope_spec(dir: &Path) -> SupervisorSpec {
    let mut spec = spec(
        dir,
        AllocationClass::Guaranteed,
        vec![
            std::env::current_exe().unwrap().display().to_string(),
            "--ignored".into(),
            "--exact".into(),
            "full_single_cpu_fixture".into(),
        ],
    );
    spec.assignment
        .request
        .env
        .insert("CEDEGRID_TEST_BUSY_THREADS".into(), "3".into());
    spec.assignment.request.resources.cpu_millicores = 1000;
    spec.capacity.cpu_millicores = 1000;
    spec.config.monitor.interval_ms = 500;
    spec.envelope = Some(spec.capacity.clone());
    spec
}

#[test]
fn supervisors_run_no_collector_or_policy_and_never_drain_locally() {
    // Three busy threads exceed the 1000m envelope, but only the agent decides.
    let dir = directory();
    let spec = busy_envelope_spec(dir.path());
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    authorize(&mut input, 10_000);
    assert!(wait(&mut child).success());
    let mut diagnostics = String::new();
    std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut diagnostics).unwrap();
    assert!(!diagnostics.contains("local_policy_drain"), "{diagnostics}");
    let outcome: ExecutionOutcome =
        serde_json::from_slice(&fs::read(spec.output_dir.join("execution-outcome.json")).unwrap())
            .unwrap();
    assert!(
        !outcome.yielded,
        "a supervisor never drains on its own measurement"
    );
    assert_eq!(outcome.exit_code, Some(0));
}

/// A worker for drains behind a locked journal: in its working directory it writes `ready`,
/// `noticed` once its drain file appears and `termed` on SIGTERM, and runs until `stop` appears.
const DRAIN_PROBE: &str = r#"import os, signal, time
def term(*_):
    open('termed', 'w').close()
signal.signal(signal.SIGTERM, term)
open('ready', 'w').close()
drain = os.environ.get('CEDEGRID_DRAIN_FILE', '')
while not os.path.exists('stop'):
    if drain and os.path.exists(drain) and not os.path.exists('noticed'):
        open('noticed', 'w').close()
    time.sleep(0.02)
"#;

/// The phase the supervisor's journal shows for the test's assignment.
fn journal_phase(spec: &SupervisorSpec) -> Option<ExecutionPhase> {
    StateStore::open_read_only(&spec.config.state_dir)
        .ok()?
        .executions()
        .ok()?
        .into_iter()
        .find(|r| r.assignment_id == "assignment")
        .map(|r| r.phase)
}

/// Poll until `done` or the deadline; whether it came.
fn within(deadline: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + deadline;
    loop {
        if done() {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A leader drain behind a locked node journal: the notice is written in the pass that reads
/// the drain, TERM goes at its deadline counted from the request, the journal shows the run as
/// running meanwhile, and Draining lands once the lock is gone (FR-012, R84).
#[test]
fn a_drain_behind_a_locked_journal_notifies_and_signals_before_its_record() {
    let dir = directory();
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let mut spec = spec(
        dir.path(),
        AllocationClass::Guaranteed,
        vec![python, "-c".into(), DRAIN_PROBE.into()],
    );
    spec.config.lifecycle.drain_timeout_ms = 1_500;
    spec.config.lifecycle.term_grace_ms = 3_000;
    let work = PathBuf::from(&spec.assignment.request.cwd);
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    authorize(&mut input, 60_000);
    let running = within(Duration::from_secs(5), || {
        work.join("ready").exists() && journal_phase(&spec) == Some(ExecutionPhase::Running)
    });
    assert!(
        running,
        "ready {} phase {:?}",
        work.join("ready").exists(),
        journal_phase(&spec)
    );
    let rival = rusqlite::Connection::open(
        spec.config
            .state_dir
            .join(cedegrid::state::DATABASE_FILENAME),
    )
    .unwrap();
    rival.execute_batch("BEGIN IMMEDIATE").unwrap();
    let asked = Instant::now();
    writeln!(input, "{}", serde_json::json!({"kind":"drain"})).unwrap();
    input.flush().unwrap();
    let noticed = within(Duration::from_secs(1), || work.join("noticed").exists());
    let noticed_after = asked.elapsed();
    std::thread::sleep(
        (asked + Duration::from_millis(1_200)).saturating_duration_since(Instant::now()),
    );
    let termed_early = work.join("termed").exists();
    let termed = within(
        (asked + Duration::from_millis(2_500)).saturating_duration_since(Instant::now()),
        || work.join("termed").exists(),
    );
    let while_locked = journal_phase(&spec);
    rival.execute_batch("ROLLBACK").unwrap();
    drop(rival);
    let draining = within(Duration::from_secs(1), || {
        journal_phase(&spec) == Some(ExecutionPhase::Draining)
    });
    fs::write(work.join("stop"), b"").unwrap();
    wait(&mut child);
    assert!(
        noticed,
        "no drain notice within 1 s of the drain ({noticed_after:?})"
    );
    assert!(!termed_early, "TERM came before its deadline");
    assert!(termed, "no TERM by 2.5 s");
    assert_eq!(while_locked, Some(ExecutionPhase::Running));
    assert!(draining, "Draining did not land within 1 s of the unlock");
    let outcome: ExecutionOutcome =
        serde_json::from_slice(&fs::read(spec.output_dir.join("execution-outcome.json")).unwrap())
            .unwrap();
    assert!(outcome.yielded);
    assert_eq!(
        outcome.termination_deadline_ms,
        outcome.drain_started_ms.map(|ms| ms + 1_500),
        "{outcome:?}"
    );
}

/// A supervisor started on `DRAIN_PROBE` and authorized, its worker ready and its journal row
/// Running, with the node journal then held by a rival writer.
fn locked_probe(
    dir: &Path,
) -> (
    SupervisorSpec,
    Owned,
    ChildStdin,
    mpsc::Receiver<serde_json::Value>,
    rusqlite::Connection,
) {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let mut spec = spec(
        dir,
        AllocationClass::Guaranteed,
        vec![python, "-c".into(), DRAIN_PROBE.into()],
    );
    spec.config.lifecycle.drain_timeout_ms = 1_500;
    spec.config.lifecycle.term_grace_ms = 3_000;
    let work = PathBuf::from(&spec.assignment.request.cwd);
    let (child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    authorize(&mut input, 60_000);
    assert!(within(Duration::from_secs(5), || {
        work.join("ready").exists() && journal_phase(&spec) == Some(ExecutionPhase::Running)
    }));
    let rival = rusqlite::Connection::open(
        spec.config
            .state_dir
            .join(cedegrid::state::DATABASE_FILENAME),
    )
    .unwrap();
    rival.execute_batch("BEGIN IMMEDIATE").unwrap();
    (spec, child, input, rx, rival)
}

/// The first event of this kind within `deadline`.
fn event_within(
    rx: &mpsc::Receiver<serde_json::Value>,
    kind: &str,
    deadline: Duration,
) -> Option<serde_json::Value> {
    let end = Instant::now() + deadline;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(event) if event["event"] == kind => return Some(event),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

/// The journal rows written for the test's assignment, oldest first.
fn journal_events(spec: &SupervisorSpec) -> Vec<serde_json::Value> {
    let db = rusqlite::Connection::open_with_flags(
        spec.config
            .state_dir
            .join(cedegrid::state::DATABASE_FILENAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut rows = db
        .prepare("SELECT record_json FROM execution_events WHERE assignment_id='assignment' ORDER BY rowid")
        .unwrap();
    rows.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|json| serde_json::from_str(&json.unwrap()).unwrap())
        .collect()
}

/// Behind a locked journal a cap adjust and a query are each answered within 1 s: no control
/// line waits for a record (R84).
#[test]
fn a_control_line_is_answered_while_a_record_waits() {
    let dir = directory();
    let (spec, mut child, mut input, rx, rival) = locked_probe(dir.path());
    let work = PathBuf::from(&spec.assignment.request.cwd);
    writeln!(
        input,
        "{}",
        serde_json::json!({"kind":"adjust","sequence":1,"resources":{"cpu":{"step":"cap","target":200,"cause":"external_growth"}}})
    )
    .unwrap();
    input.flush().unwrap();
    let adjusted = event_within(&rx, "adjusted", Duration::from_secs(1));
    writeln!(input, "{}", serde_json::json!({"kind":"query"})).unwrap();
    input.flush().unwrap();
    let state = event_within(&rx, "state", Duration::from_secs(1));
    rival.execute_batch("ROLLBACK").unwrap();
    drop(rival);
    fs::write(work.join("stop"), b"").unwrap();
    wait(&mut child);
    assert!(adjusted.is_some(), "no adjusted within 1 s");
    assert!(state.is_some(), "no state within 1 s");
}

/// Behind a locked journal a critical terminate step sends TERM and `adjusted` within 1 s, the
/// row still reads Running with no applied steps, and after the unlock the step's record lands
/// before the Draining record (FR-063, R84).
#[test]
fn the_critical_term_goes_before_either_record() {
    let dir = directory();
    let (spec, mut child, mut input, rx, rival) = locked_probe(dir.path());
    let work = PathBuf::from(&spec.assignment.request.cwd);
    writeln!(
        input,
        "{}",
        serde_json::json!({"kind":"adjust","sequence":1,"resources":{"ram":{"step":"terminate","cause":"floor_breach"}}})
    )
    .unwrap();
    input.flush().unwrap();
    let asked = Instant::now();
    let adjusted = event_within(&rx, "adjusted", Duration::from_secs(1));
    let termed = within(
        (asked + Duration::from_secs(1)).saturating_duration_since(Instant::now()),
        || work.join("termed").exists(),
    );
    let while_locked = journal_events(&spec);
    rival.execute_batch("ROLLBACK").unwrap();
    drop(rival);
    let draining = within(Duration::from_secs(2), || {
        journal_phase(&spec) == Some(ExecutionPhase::Draining)
    });
    let events = journal_events(&spec);
    fs::write(work.join("stop"), b"").unwrap();
    wait(&mut child);
    assert!(adjusted.is_some(), "no adjusted within 1 s");
    assert!(termed, "no TERM within 1 s of the critical step");
    let last = while_locked.last().unwrap();
    assert_eq!(last["phase"], "running", "{last}");
    assert!(last.get("contention").is_none(), "{last}");
    assert!(draining, "Draining did not land after the unlock");
    let step = events
        .iter()
        .position(|row| row["contention"]["applied"]["ram"]["step"] == "terminate");
    let drained = events.iter().position(|row| row["phase"] == "draining");
    assert!(
        step.is_some() && step < drained,
        "the step's record did not land before Draining: {events:?}"
    );
}

/// A renewal line that says drain is taken with its time run out: the run yields (FR-079, R85).
#[test]
fn a_renewal_that_says_drain_is_taken_with_no_time_left() {
    let dir = directory();
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let spec = spec(
        dir.path(),
        AllocationClass::Guaranteed,
        vec![python, "-c".into(), DRAIN_PROBE.into()],
    );
    let work = PathBuf::from(&spec.assignment.request.cwd);
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    authorize(&mut input, 60_000);
    assert!(within(Duration::from_secs(5), || work
        .join("ready")
        .exists()));
    let lease = Lease {
        assignment_id: "assignment".into(),
        generation: 7,
        coordinator_epoch: 3,
        sequence: 2,
        valid_for_ms: 10_000,
        drain: true,
    };
    writeln!(
        input,
        "{}",
        serde_json::json!({"kind":"renewal","lease":lease,"expires_monotonic_ms":clock_ms().saturating_sub(1_000)})
    )
    .unwrap();
    input.flush().unwrap();
    let noticed = within(Duration::from_secs(2), || work.join("noticed").exists());
    fs::write(work.join("stop"), b"").unwrap();
    wait(&mut child);
    let outcome: ExecutionOutcome =
        serde_json::from_slice(&fs::read(spec.output_dir.join("execution-outcome.json")).unwrap())
            .unwrap();
    assert!(noticed, "the drain was not taken");
    assert!(outcome.yielded, "{outcome:?}");
}

#[test]
fn real_extra_cpu_threads_still_trigger_the_agent_envelope() {
    // The test plays the agent: it measures the owned worker with the agent's
    // collector, applies the agent's envelope check and delivers the drain.
    let dir = directory();
    let spec = busy_envelope_spec(dir.path());
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    authorize(&mut input, 10_000);
    let mut collector = cedegrid::telemetry::ManagedCollector::new(&spec.config).unwrap();
    let store = StateStore::open_read_only(&spec.config.state_dir).unwrap();
    let mut drained = false;
    let end = Instant::now() + Duration::from_secs(3);
    while !drained && Instant::now() < end && child.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(500));
        let (_, allocations) = collector.sample(&store.executions().unwrap()).unwrap();
        if cedegrid::agent::envelope_exceeded(&allocations, &spec.capacity, 0) {
            writeln!(input, "{}", serde_json::json!({"kind":"drain"})).unwrap();
            input.flush().unwrap();
            drained = true;
        }
    }
    assert!(
        drained,
        "real measured parallel CPU excess must exceed the envelope"
    );
    assert!(wait(&mut child).success());
    let outcome: ExecutionOutcome =
        serde_json::from_slice(&fs::read(spec.output_dir.join("execution-outcome.json")).unwrap())
            .unwrap();
    assert!(outcome.yielded, "the agent's envelope drain must yield");
    assert_eq!(outcome.record.phase, ExecutionPhase::Released);
}

#[test]
fn full_single_cpu_does_not_yield_from_counter_rounding() {
    let dir = directory();
    let mut spec = spec(
        dir.path(),
        AllocationClass::Guaranteed,
        vec![
            std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into()),
            "-c".into(),
            "import time\nend=time.monotonic()+3\nwhile time.monotonic()<end: pass".into(),
        ],
    );
    spec.assignment.request.resources.cpu_millicores = 1000;
    spec.capacity.cpu_millicores = 1000;
    spec.config.monitor.interval_ms = 500;
    spec.envelope = Some(spec.capacity.clone());
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    authorize(&mut input, 2000);
    assert!(wait(&mut child).success());
    let outcome: ExecutionOutcome =
        serde_json::from_slice(&fs::read(spec.output_dir.join("execution-outcome.json")).unwrap())
            .unwrap();
    let mut diagnostics = String::new();
    std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut diagnostics).unwrap();
    assert!(
        !outcome.yielded,
        "single CPU counter rounding must not trigger eviction: {diagnostics}"
    );
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.record.phase, ExecutionPhase::Released);
    let usage: serde_json::Value =
        serde_json::from_slice(&fs::read(spec.output_dir.join("supervisor-usage.json")).unwrap())
            .unwrap();
    let identity: serde_json::Value = serde_json::from_slice(
        &fs::read(spec.output_dir.join("supervisor-identity.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(usage["identity"], identity);
    assert_eq!(usage["scope"], "supervisor_self_excludes_workers");
    assert!(usage["peak_rss_bytes"].as_u64().unwrap() > 0);
    assert!(
        usage["user_cpu_us"].as_u64().unwrap() + usage["system_cpu_us"].as_u64().unwrap()
            < 1_500_000,
        "supervisor accounting must exclude the three-second busy user worker"
    );
}
#[test]
#[ignore = "only executed as a supervised single-process fixture"]
fn short_single_process_fixture() {
    std::thread::sleep(Duration::from_millis(700));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_agent_schedules_command_over_mtls_and_publishes_one_receipt() {
    use cedegrid::{agent::AgentConfig, coordinator::serve, protocol::*};
    let dir = directory();
    let root = std::env::current_dir().unwrap();
    let pki = dir.path().join("pki");
    let generated = Command::new("python3")
        .arg(root.join("tools/make_test_pki.py"))
        .arg("--output")
        .arg(&pki)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("TMPDIR", dir.path())
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "PKI: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&generated.stdout).unwrap();
    let tls = |name: &str| TlsIdentity {
        ca_cert: pki.join("ca.pem"),
        certificate: pki.join(format!("{name}.pem")),
        private_key: pki.join(format!("{name}.key")),
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let endpoint = format!("https://{address}");
    let cc = CoordinatorConfig {
        storage_profile: Default::default(),
        state_dir: dir.path().join("coordinator"),
        listen: address,
        tls: tls("server"),
        clients: BTreeMap::from([
            (
                info["client_fingerprints"]["operator"]
                    .as_str()
                    .unwrap()
                    .into(),
                Principal::Operator,
            ),
            (
                info["client_fingerprints"]["node"].as_str().unwrap().into(),
                Principal::Node {
                    node_id: "node".into(),
                },
            ),
        ]),
        lease_ms: 3000,
        telemetry_ttl_ms: 3000,
        max_artifact_bytes: 1024 * 1024,
        artifact_quota_bytes: 10 * 1024 * 1024,
        retry_limit: 3,
        retry_backoff_ms: 1000,
        retry_backoff_max_ms: 30000,
        yield_retry_backoff_ms: 1000,
        yield_retry_backoff_max_ms: 30000,
    };
    let server = tokio::spawn(serve(cc));
    let operator = RpcClient::new(&endpoint, &tls("operator")).unwrap();
    for _ in 0..50 {
        if operator
            .request(&Request::Status { job_id: None })
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut local = spec(
        dir.path(),
        AllocationClass::Guaranteed,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf managed > \"$CEDEGRID_OUTPUT_DIR/marker\"".into(),
        ],
    );
    local.config.gpu.scale_up_cooldown_ms = Some(0);
    local.config.contention.cpu.scale_up_cooldown_ms = Some(0);
    local.config.contention.ram.scale_up_cooldown_ms = Some(0);
    local.config.lifecycle.heartbeat_interval_ms = 200;
    local.config.monitor.interval_ms = 200;
    let config_file = dir.path().join("node.toml");
    fs::write(
        &config_file,
        cedegrid::config::serialize_runtime(
            &local.config,
            cedegrid::config::RuntimeConfigKind::Node,
        )
        .unwrap(),
    )
    .unwrap();
    let deployment = AgentConfig {
        coordinator_url: endpoint,
        tls: tls("node"),
        cpu_affinity: None,
        max_transfer_bytes_per_second: 10 * 1024 * 1024,
        capacity: local.capacity,
        max_workers: 3,
        max_spool_bytes: 10 * 1024 * 1024,
        max_runtime_seconds: 60,
    };
    let deployment_file = dir.path().join("agent.toml");
    fs::write(
        &deployment_file,
        cedegrid::config::serialize_runtime(
            &deployment,
            cedegrid::config::RuntimeConfigKind::Agent,
        )
        .unwrap(),
    )
    .unwrap();
    operator
        .request(&Request::PutPool {
            pool: PoolSpec {
                pool_id: "bounded".into(),
                class: AllocationClass::Guaranteed,
                node_ids: vec!["node".into()],
                min_workers: 1,
                max_workers: 1,
            },
        })
        .await
        .unwrap();
    local.assignment.request.assignment_id = String::new();
    let mut sdk_request = local.assignment.request.clone();
    sdk_request.task_id = "sdk-task".into();
    sdk_request.cwd = root.clone();
    sdk_request.argv = vec![
        std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_|"python3".into()),
        "-c".into(),
        "from cedegrid import WorkerContext; c=WorkerContext.from_env(); p=c.output/'payload'; p.write_bytes(b'bounded real SDK artifact'); a=c.artifact('payload',p); q=c.output/'checkpoint-payload'; q.write_bytes(b'x'*262144); c.checkpoint({'completed_steps':2},[a,c.artifact('checkpoint-payload',q)]); c.complete({'completed_steps':4},[a])".into(),
    ];
    sdk_request.env.insert(
        "PYTHONPATH".into(),
        root.join("python").display().to_string(),
    );
    sdk_request
        .env
        .insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    let mut input_request = sdk_request.clone();
    let mut resume_request = sdk_request.clone();
    resume_request.task_id = "resume-task".into();
    resume_request.argv[2]="from cedegrid import WorkerContext\nfrom pathlib import Path\nimport time\nc=WorkerContext.from_env()\nif c.resume:\n p=Path(c.resume['artifacts'][0]['path']); assert p.read_bytes()==b'resume-payload'; c.complete({'continued_from':c.resume['metadata']['cursor']},[c.artifact('payload',p)])\nelse:\n p=c.output/'payload'; p.write_bytes(b'resume-payload'); c.checkpoint({'cursor':3},[c.artifact('payload',p)])\n while not c.draining(): time.sleep(0.02)\n raise SystemExit(75)\n".into();
    operator
        .request(&Request::Submit {
            job: JobSpec {
                job_id: "job".into(),
                pool_id: "bounded".into(),
                priority: 0,
                tasks: vec![local.assignment.request, sdk_request, resume_request],
            },
        })
        .await
        .unwrap();
    let log = dir.path().join("agent.log");
    let err = dir.path().join("agent.err");
    let mut process = Owned(
        Command::new(env!("CARGO_BIN_EXE_cedegrid"))
            .arg("--config")
            .arg(config_file)
            .arg("agent")
            .arg("--deployment")
            .arg(deployment_file)
            .env("TMPDIR", dir.path())
            .stdout(Stdio::from(fs::File::create(&log).unwrap()))
            .stderr(Stdio::from(fs::File::create(&err).unwrap()))
            .spawn()
            .unwrap(),
    );
    let mut result = None;
    for _ in 0..80 {
        if let Response::Result { submission } = operator
            .request(&Request::GetResult {
                task_id: "task".into(),
            })
            .await
            .unwrap()
            && submission.is_some()
        {
            result = submission;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut checkpoint_ready = false;
    for _ in 0..80 {
        if let Ok(store) = StateStore::open_read_only(&local.config.state_dir) {
            for record in store
                .executions()
                .unwrap()
                .iter()
                .filter(|r| r.task_id == "resume-task")
            {
                let output = local
                    .config
                    .state_dir
                    .join("attempts")
                    .join(&record.assignment_id);
                checkpoint_ready = fs::read_dir(&output).is_ok_and(|mut entries| {
                    entries.any(|e| {
                        e.is_ok_and(|e| {
                            let n = e.file_name();
                            let n = n.to_string_lossy();
                            n.starts_with("checkpoint-") && n.ends_with(".receipt.json")
                        })
                    })
                });
            }
        }
        if checkpoint_ready {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    operator
        .request(&Request::DrainNode {
            node_id: "node".into(),
            drain: true,
        })
        .await
        .unwrap();
    for _ in 0..50 {
        let Response::Status { tasks, .. } = operator
            .request(&Request::Status { job_id: None })
            .await
            .unwrap()
        else {
            panic!("status missing");
        };
        if tasks
            .iter()
            .any(|t| t.task_id == "resume-task" && t.status == cedegrid::state::TaskStatus::Queued)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    operator
        .request(&Request::DrainNode {
            node_id: "node".into(),
            drain: false,
        })
        .await
        .unwrap();
    let mut resumed = None;
    for _ in 0..50 {
        if let Response::Result { submission } = operator
            .request(&Request::GetResult {
                task_id: "resume-task".into(),
            })
            .await
            .unwrap()
            && submission.is_some()
        {
            resumed = submission;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Response::Result {
        submission: Some(source),
    } = operator
        .request(&Request::GetResult {
            task_id: "sdk-task".into(),
        })
        .await
        .unwrap()
    else {
        let attempts: Vec<_> = fs::read_dir(local.config.state_dir.join("attempts"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                let directory = entry.path();
                (
                    directory.display().to_string(),
                    fs::read_to_string(directory.join("supervisor.stderr")).unwrap_or_default(),
                    fs::read_to_string(directory.join("stderr.log")).unwrap_or_default(),
                    fs::read_to_string(directory.join("execution-outcome.json"))
                        .unwrap_or_default(),
                )
            })
            .collect();
        let records = StateStore::open_read_only(&local.config.state_dir)
            .and_then(|store| store.executions());
        let _ = process.kill();
        let _ = process.wait();
        panic!(
            "input source result missing; agent stdout={} stderr={} attempts={attempts:?} records={records:?}",
            fs::read_to_string(&log).unwrap_or_default(),
            fs::read_to_string(&err).unwrap_or_default()
        )
    };
    input_request.input_artifacts = vec![cedegrid::execution_model::NamedArtifact {
        name: "published-model".into(),
        sha256: source.artifacts[0].sha256.clone(),
        size: source.artifacts[0].size,
    }];
    input_request.argv[2]="from cedegrid import WorkerContext\nimport os,json\nfrom pathlib import Path\nc=WorkerContext.from_env()\ni=json.loads(Path(os.environ['CEDEGRID_CONTEXT']).read_text())['inputs'][0]\nassert Path(i['path']).read_bytes()==b'bounded real SDK artifact'\nc.complete({'verified_input':i['sha256']})".into();
    input_request.task_id = "input-task-a".into();
    let mut second = input_request.clone();
    second.task_id = "input-task-b".into();
    operator
        .request(&Request::Submit {
            job: JobSpec {
                job_id: "input-job".into(),
                pool_id: "bounded".into(),
                priority: 0,
                tasks: vec![input_request, second],
            },
        })
        .await
        .unwrap();
    for task in ["input-task-a", "input-task-b"] {
        let mut done = false;
        for _ in 0..60 {
            if let Response::Result {
                submission: Some(value),
            } = operator
                .request(&Request::GetResult {
                    task_id: task.into(),
                })
                .await
                .unwrap()
            {
                assert_eq!(
                    value.result["metadata"]["verified_input"],
                    source.artifacts[0].sha256
                );
                done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            done,
            "named input was not consumed: {}",
            fs::read_to_string(&log).unwrap()
        );
    }
    operator
        .request(&Request::PutPool {
            pool: PoolSpec {
                pool_id: "bounded".into(),
                class: AllocationClass::Guaranteed,
                node_ids: vec!["node".into()],
                min_workers: 1,
                max_workers: 3,
            },
        })
        .await
        .unwrap();
    let original: SupervisorSpec = serde_json::from_slice(
        &fs::read(
            local
                .config
                .state_dir
                .join("attempts")
                .join(&result.as_ref().unwrap().assignment_id)
                .join("supervisor-spec.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut tasks = vec![];
    for index in 0..55 {
        let mut task = original.assignment.request.clone();
        task.task_id = format!("short-{index}");
        task.assignment_id = String::new();
        task.argv = vec!["/bin/sh".into(), "-c".into(), ":".into()];
        task.env = BTreeMap::new();
        tasks.push(task);
    }
    operator
        .request(&Request::Submit {
            job: JobSpec {
                job_id: "many-short".into(),
                pool_id: "bounded".into(),
                priority: 0,
                tasks,
            },
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut all_short = false;
    while Instant::now() < deadline {
        let Response::Status { tasks, .. } = operator
            .request(&Request::Status {
                job_id: Some("many-short".into()),
            })
            .await
            .unwrap()
        else {
            panic!("status missing")
        };
        if tasks
            .iter()
            .all(|t| t.status == cedegrid::state::TaskStatus::Completed)
        {
            all_short = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !all_short || std::env::var_os("CEDEGRID_TEST_CAPACITY_DIAGNOSTICS").is_some() {
        let captured_ms = cedegrid::coordinator::now_ms();
        let node_report = StateStore::open_read_only(&dir.path().join("coordinator"))
            .and_then(|store| {
                let connection = rusqlite::Connection::open_with_flags(
                    store.database_path(),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                let (received, report): (i64, String) = connection.query_row(
                    "SELECT received_ms,report_json FROM nodes WHERE node_id='node'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let report: serde_json::Value = serde_json::from_str(&report)?;
                Ok(serde_json::json!({
                    "received_age_ms": captured_ms.saturating_sub(u64::try_from(received)?),
                    "observed_age_ms": captured_ms.saturating_sub(report["observed_at_unix_ms"].as_u64().unwrap_or(0)),
                    "expansion_allowed": report["expansion_allowed"],
                    "launch_slots": report["launch_slots"],
                    "managed_budget": report["managed_budget"],
                }))
            });
        let observations = StateStore::open_read_only(&local.config.state_dir)
            .and_then(|store| store.observations(20))
            .map(|rows| {
                rows.into_iter().map(|row| serde_json::json!({
                "id": row["id"],
                "observed_at_unix_ms": row["snapshot"]["observed_at_unix_ms"],
                "cpu_busy_millicores": row["snapshot"]["cpu_busy_millicores"],
                "cpu_telemetry": row["snapshot"]["capabilities"]["cpu_telemetry"],
                "expansion_allowed": row["decision"]["expansion_allowed"],
                "cpu_ram_expansion_allowed": row["decision"]["cpu_ram_expansion_allowed"],
                "reasons": row["decision"]["reasons"],
            })).collect::<Vec<_>>()
            });
        eprintln!("short-task diagnostic: node={node_report:?} observations={observations:?}");
    }
    assert!(
        all_short,
        "55 bounded short tasks did not complete: {}",
        fs::read_to_string(&log).unwrap()
    );
    // This harness exclusively owns the unreaped direct agent child; request
    // graceful service shutdown so its final report can confirm zero held slots.
    assert_eq!(
        unsafe { libc::kill(process.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let status = wait(&mut process);
    assert!(
        status.success(),
        "agent failed: {} {}",
        fs::read_to_string(&log).unwrap(),
        fs::read_to_string(&err).unwrap()
    );
    assert!(
        result.is_some(),
        "missing useful result: {} {}",
        fs::read_to_string(&log).unwrap(),
        fs::read_to_string(&err).unwrap()
    );
    let result = result.unwrap();
    assert_eq!(result.result["metadata"]["exit_code"], 0);
    let output = local
        .config
        .state_dir
        .join("attempts")
        .join(&result.assignment_id);
    let saved_spec: SupervisorSpec =
        serde_json::from_slice(&fs::read(output.join("supervisor-spec.json")).unwrap()).unwrap();
    let workspace_output = PathBuf::from(&saved_spec.assignment.request.env["CEDEGRID_OUTPUT_DIR"]);
    assert_eq!(
        fs::read_to_string(workspace_output.join("marker")).unwrap(),
        "managed"
    );
    assert!(output.join("result.receipt.json").is_file());
    let records = StateStore::open(&local.config.state_dir)
        .unwrap()
        .executions()
        .unwrap();
    assert_eq!(
        records.len(),
        61,
        "expected six lifecycle/input attempts and 55 short commands; log:{}",
        fs::read_to_string(&log).unwrap()
    );
    assert!(checkpoint_ready, "checkpoint upload was not confirmed");
    assert_eq!(
        resumed.expect("resume result missing").result["metadata"]["continued_from"],
        3
    );
    assert!(records.iter().all(|r| r.phase == ExecutionPhase::Released));
    let Response::Result {
        submission: Some(sdk_result),
    } = operator
        .request(&Request::GetResult {
            task_id: "sdk-task".into(),
        })
        .await
        .unwrap()
    else {
        panic!("SDK result missing: {}", fs::read_to_string(&log).unwrap());
    };
    assert_eq!(sdk_result.result["metadata"]["completed_steps"], 4);
    assert_eq!(sdk_result.artifacts.len(), 1);
    let Response::Chunk { data_hex, eof } = operator
        .request(&Request::ReadArtifact {
            sha256: sdk_result.artifacts[0].sha256.clone(),
            offset: 0,
            max_bytes: 1024,
        })
        .await
        .unwrap()
    else {
        panic!("artifact missing");
    };
    assert!(eof);
    assert_eq!(hex::decode(data_hex).unwrap(), b"bounded real SDK artifact");
    let cache = local
        .config
        .state_dir
        .join("attempts/.input-cache")
        .join(&source.artifacts[0].sha256);
    assert_eq!(fs::read(&cache).unwrap(), b"bounded real SDK artifact");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&cache).unwrap().nlink(),
            1,
            "released input hardlinks should be reclaimed"
        );
    }
    assert!(
        records
            .iter()
            .filter(|r| r.task_id.starts_with("input-task-"))
            .all(|r| local
                .config
                .state_dir
                .join("attempts")
                .join(&r.assignment_id)
                .join("spool-reclaimed.json")
                .is_file())
    );
    let stopped: serde_json::Value = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["event"] == "agent_stopped")
        .unwrap();
    assert_eq!(
        stopped["retained_slots"],
        0,
        "completed supervisor handles must not accumulate: log={} stderr={}",
        fs::read_to_string(&log).unwrap(),
        fs::read_to_string(&err).unwrap()
    );
    assert!(
        !fs::read_to_string(&log)
            .unwrap()
            .contains("completed task cannot change checkpoint"),
        "checkpoint publication must finish before final result acceptance fences it"
    );
    server.abort();
    let _ = server.await;
}

#[test]
fn unknown_control_kinds_are_ignored_and_adjust_reports_applied_steps() {
    let dir = directory();
    let mut spec = spec(
        dir.path(),
        AllocationClass::Opportunistic,
        vec![
            std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into()),
            "-c".into(),
            "import time; time.sleep(1.5)".into(),
        ],
    );
    spec.config.lifecycle.allocation_lease_ms = 10_000;
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    // A newer agent's control kind is reported and ignored, never agent loss.
    writeln!(
        input,
        "{}",
        serde_json::json!({"kind":"future_control","x":1})
    )
    .unwrap();
    authorize(&mut input, 10_000);
    writeln!(input, "{}", serde_json::json!({"kind":"future_control"})).unwrap();
    writeln!(
        input,
        "{}",
        serde_json::json!({"kind":"adjust","sequence":1,"resources":{"cpu":{"step":"pause","cause":"external_growth"}}})
    )
    .unwrap();
    writeln!(
        input,
        "{}",
        serde_json::json!({"kind":"adjust","sequence":2,"resources":{"cpu":{"step":"none","cause":"external_growth"}}})
    )
    .unwrap();
    writeln!(input, "{}", serde_json::json!({"kind":"query"})).unwrap();
    input.flush().unwrap();
    let mut events = vec![];
    let end = Instant::now() + Duration::from_secs(5);
    while events.len() < 3 && Instant::now() < end {
        if let Ok(event) = rx.recv_timeout(Duration::from_millis(200))
            && matches!(event["event"].as_str(), Some("adjusted" | "state"))
        {
            events.push(event);
        }
    }
    assert_eq!(events[0]["event"], "adjusted");
    assert_eq!(events[0]["sequence"], 1);
    assert_eq!(events[0]["applied"]["cpu"], "pause");
    assert_eq!(events[1]["applied"]["cpu"], "none");
    assert_eq!(events[2]["event"], "state");
    assert_eq!(events[2]["authority"], "connected");
    assert!(wait(&mut child).success());
    let outcome: ExecutionOutcome =
        serde_json::from_slice(&fs::read(spec.output_dir.join("execution-outcome.json")).unwrap())
            .unwrap();
    assert!(
        !outcome.yielded,
        "an unknown control line is not agent loss"
    );
    assert_eq!(outcome.exit_code, Some(0));
}

/// A coordinator and a node configuration for an end-to-end agent test.
struct Service {
    dir: TestDir,
    operator: cedegrid::protocol::RpcClient,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
    local: SupervisorSpec,
    config_file: PathBuf,
    deployment_file: PathBuf,
}

impl Drop for Service {
    fn drop(&mut self) {
        // Stop the coordinator before its directory is removed.
        self.server.abort();
    }
}

impl Service {
    /// Start a coordinator, write node and agent configs, and submit one task.
    async fn start(
        class: AllocationClass,
        argv: Vec<String>,
        configure: impl FnOnce(&mut SupervisorSpec),
    ) -> Self {
        Self::start_tasks(vec![("task", class, argv)], configure).await
    }

    /// As `start`, with one pool and job per task so their classes can differ; the first
    /// task's pool and job are `pool` and `job`, the others' are suffixed with the task id.
    async fn start_tasks(
        tasks: Vec<(&str, AllocationClass, Vec<String>)>,
        configure: impl FnOnce(&mut SupervisorSpec),
    ) -> Self {
        use cedegrid::{agent::AgentConfig, coordinator::serve, protocol::*};
        let (_, class, argv) = tasks[0].clone();
        let dir = directory();
        let root = std::env::current_dir().unwrap();
        let pki = dir.path().join("pki");
        let generated = Command::new("python3")
            .arg(root.join("tools/make_test_pki.py"))
            .arg("--output")
            .arg(&pki)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("TMPDIR", dir.path())
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "PKI: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let info: serde_json::Value = serde_json::from_slice(&generated.stdout).unwrap();
        let tls = |name: &str| TlsIdentity {
            ca_cert: pki.join("ca.pem"),
            certificate: pki.join(format!("{name}.pem")),
            private_key: pki.join(format!("{name}.key")),
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let endpoint = format!("https://{address}");
        let server = tokio::spawn(serve(CoordinatorConfig {
            storage_profile: Default::default(),
            state_dir: dir.path().join("coordinator"),
            listen: address,
            tls: tls("server"),
            clients: BTreeMap::from([
                (
                    info["client_fingerprints"]["operator"]
                        .as_str()
                        .unwrap()
                        .into(),
                    Principal::Operator,
                ),
                (
                    info["client_fingerprints"]["node"].as_str().unwrap().into(),
                    Principal::Node {
                        node_id: "node".into(),
                    },
                ),
            ]),
            lease_ms: 30_000,
            telemetry_ttl_ms: 3000,
            max_artifact_bytes: 1024 * 1024,
            artifact_quota_bytes: 10 * 1024 * 1024,
            retry_limit: 3,
            retry_backoff_ms: 1000,
            retry_backoff_max_ms: 30000,
            yield_retry_backoff_ms: 1000,
            yield_retry_backoff_max_ms: 30000,
        }));
        let operator = RpcClient::new(&endpoint, &tls("operator")).unwrap();
        for _ in 0..50 {
            if operator
                .request(&Request::Status { job_id: None })
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut local = spec(dir.path(), class, argv);
        local.config.gpu.scale_up_cooldown_ms = Some(0);
        local.config.contention.cpu.scale_up_cooldown_ms = Some(0);
        local.config.contention.ram.scale_up_cooldown_ms = Some(0);
        local.config.lifecycle.heartbeat_interval_ms = 400;
        local.config.monitor.interval_ms = 400;
        configure(&mut local);
        let config_file = dir.path().join("node.toml");
        fs::write(
            &config_file,
            cedegrid::config::serialize_runtime(
                &local.config,
                cedegrid::config::RuntimeConfigKind::Node,
            )
            .unwrap(),
        )
        .unwrap();
        let deployment_file = dir.path().join("agent.toml");
        fs::write(
            &deployment_file,
            cedegrid::config::serialize_runtime(
                &AgentConfig {
                    coordinator_url: endpoint,
                    tls: tls("node"),
                    cpu_affinity: None,
                    max_transfer_bytes_per_second: 10 * 1024 * 1024,
                    capacity: local.capacity.clone(),
                    max_workers: tasks.len(),
                    max_spool_bytes: 10 * 1024 * 1024,
                    max_runtime_seconds: 90,
                },
                cedegrid::config::RuntimeConfigKind::Agent,
            )
            .unwrap(),
        )
        .unwrap();
        local.assignment.request.assignment_id = String::new();
        for (index, (task_id, class, argv)) in tasks.iter().enumerate() {
            let suffix = if index == 0 {
                String::new()
            } else {
                format!("-{task_id}")
            };
            let mut request = local.assignment.request.clone();
            if index > 0 {
                request.task_id = (*task_id).into();
                request.class = *class;
                request.argv = argv.clone();
            }
            operator
                .request(&Request::PutPool {
                    pool: PoolSpec {
                        pool_id: format!("pool{suffix}"),
                        class: request.class,
                        node_ids: vec!["node".into()],
                        min_workers: 1,
                        max_workers: 1,
                    },
                })
                .await
                .unwrap();
            operator
                .request(&Request::Submit {
                    job: JobSpec {
                        job_id: format!("job{suffix}"),
                        pool_id: format!("pool{suffix}"),
                        priority: 0,
                        tasks: vec![request],
                    },
                })
                .await
                .unwrap();
        }
        Self {
            dir,
            operator,
            server,
            local,
            config_file,
            deployment_file,
        }
    }

    fn agent(&self, log: &str) -> Owned {
        Owned(
            Command::new(env!("CARGO_BIN_EXE_cedegrid"))
                .arg("--config")
                .arg(&self.config_file)
                .arg("agent")
                .arg("--deployment")
                .arg(&self.deployment_file)
                .env("TMPDIR", self.dir.path())
                .stdout(Stdio::from(
                    fs::File::create(self.dir.path().join(format!("{log}.log"))).unwrap(),
                ))
                .stderr(Stdio::from(
                    fs::File::create(self.dir.path().join(format!("{log}.err"))).unwrap(),
                ))
                .spawn()
                .unwrap(),
        )
    }

    /// The agent started under the given soft and hard `RLIMIT_NOFILE`.
    fn agent_with_limit(&self, log: &str, soft: u64, hard: u64) -> Owned {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(env!("CARGO_BIN_EXE_cedegrid"));
        command
            .arg("--config")
            .arg(&self.config_file)
            .arg("agent")
            .arg("--deployment")
            .arg(&self.deployment_file)
            .env("TMPDIR", self.dir.path())
            .stdout(Stdio::from(
                fs::File::create(self.dir.path().join(format!("{log}.log"))).unwrap(),
            ))
            .stderr(Stdio::from(
                fs::File::create(self.dir.path().join(format!("{log}.err"))).unwrap(),
            ));
        // SAFETY: setrlimit is async-signal-safe and changes only the child.
        unsafe {
            command.pre_exec(move || {
                let limit = libc::rlimit {
                    rlim_cur: soft as libc::rlim_t,
                    rlim_max: hard as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Owned(command.spawn().unwrap())
    }

    async fn result(&self, attempts: usize) -> Option<cedegrid::protocol::ResultSubmission> {
        use cedegrid::protocol::*;
        for _ in 0..attempts {
            if let Response::Result { submission } = self
                .operator
                .request(&Request::GetResult {
                    task_id: "task".into(),
                })
                .await
                .unwrap()
                && submission.is_some()
            {
                return submission;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }

    fn record(&self) -> Option<ExecutionRecord> {
        StateStore::open_read_only(&self.local.config.state_dir)
            .ok()?
            .executions()
            .ok()?
            .into_iter()
            .find(|r| r.task_id == "task")
    }

    fn record_of(&self, task_id: &str) -> Option<ExecutionRecord> {
        StateStore::open_read_only(&self.local.config.state_dir)
            .ok()?
            .executions()
            .ok()?
            .into_iter()
            .find(|r| r.task_id == task_id)
    }

    /// The coordinator's lease sequence for a task: one more for each granted renewal.
    fn lease_sequence(&self, task_id: &str) -> i64 {
        let db = rusqlite::Connection::open_with_flags(
            self.dir
                .path()
                .join("coordinator")
                .join(cedegrid::state::DATABASE_FILENAME),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT r.lease_sequence FROM reservations r JOIN assignments a USING(assignment_id) WHERE a.task_id=?1",
            [task_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    }

    fn outcome(&self, assignment: &str) -> ExecutionOutcome {
        serde_json::from_slice(
            &fs::read(
                self.local
                    .config
                    .state_dir
                    .join("attempts")
                    .join(assignment)
                    .join("execution-outcome.json"),
            )
            .unwrap(),
        )
        .unwrap()
    }
}

/// Quickstart §3: rootless CPU contention caps the job and reverses, never drains.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rootless_cpu_contention_caps_the_job_and_reverses_without_drain() {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![
            python.clone(),
            "-c".into(),
            "import time\nend=time.monotonic()+30\nwhile time.monotonic()<end: pass\n".into(),
        ],
        |local| {
            local.config.lifecycle.allocation_lease_ms = 30_000;
            local.config.contention.cpu.mode =
                Some(cedegrid::contention::ContentionMode::YieldFirst);
            local.config.contention.cpu.scale_up_step_interval_s = Some(1);
            local.assignment.request.resources.cpu_millicores = 1000;
        },
    )
    .await;
    let mut agent = service.agent("agent");
    // The latest decision's own CPU and the job's CPU step, from the agent's history.
    let state = service.local.config.state_dir.clone();
    let latest = move || -> Option<(u64, Option<String>, String)> {
        let store = StateStore::open_read_only(&state).ok()?;
        let row = store.observations(1).ok()?.into_iter().next()?;
        let decision = &row["decision"];
        let own = decision["resources"]["cpu"]["own"][0].as_u64()?;
        let step = decision["actions"].as_array().and_then(|actions| {
            actions
                .iter()
                .find(|a| a["resource"] == "cpu")
                .and_then(|a| a["step"].as_str().map(str::to_owned))
        });
        let evidence = format!(
            "busy={} budget={} cpu={} actions={}",
            row["snapshot"]["cpu_busy_millicores"],
            decision["managed_budget"],
            decision["resources"]["cpu"],
            decision["actions"]
        );
        Some((own, step, evidence))
    };
    let wait_for = |what: &str, deadline: Duration, ok: &dyn Fn(u64, Option<&str>) -> bool| {
        let end = Instant::now() + deadline;
        loop {
            let current = latest();
            if let Some((own, step, _)) = &current
                && ok(*own, step.as_deref())
            {
                return (*own, step.clone());
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}: {}",
                current.map(|c| c.2).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    // A shared CI host can be busy for a while on its own; Yield First admits only once it calms.
    let (alone, _) = wait_for("the job to run", Duration::from_secs(60), &|own, step| {
        own >= 600 && step.is_none()
    });
    // Test-owned external load on every logical CPU.
    let cpus = std::thread::available_parallelism().map_or(8, |n| n.get());
    let mut load: Vec<Owned> = (0..cpus)
        .map(|_| {
            Owned(
                Command::new(&python)
                    .args([
                        "-c",
                        "import time\nend=time.monotonic()+40\nwhile time.monotonic()<end: pass\n",
                    ])
                    .spawn()
                    .unwrap(),
            )
        })
        .collect();
    let (_, step) = wait_for("a cap or pause", Duration::from_secs(8), &|_, step| {
        matches!(step, Some("cap" | "pause"))
    });
    let (capped, _) = wait_for("own CPU to fall", Duration::from_secs(8), &|own, step| {
        own < alone / 2 && matches!(step, Some("cap" | "pause"))
    });
    let assignment = service.record().unwrap().assignment_id;
    let journaled = StateStore::open_read_only(&service.local.config.state_dir)
        .unwrap()
        .contention(&assignment)
        .unwrap();
    for process in &mut load {
        let _ = process.kill();
        let _ = process.wait();
    }
    wait_for(
        "the step to reverse",
        Duration::from_secs(15),
        &|_, step| step.is_none(),
    );
    let completed = service.result(400).await;
    let _ = agent.kill();
    let _ = agent.wait();
    service.server.abort();
    assert!(step.is_some(), "own work was capped or paused");
    assert!(capped < alone / 2, "own CPU fell from {alone} to {capped}");
    assert!(
        journaled.is_some_and(|c| c.applied.values().any(|s| matches!(
            s.step,
            cedegrid::contention::YieldStep::Cap | cedegrid::contention::YieldStep::Pause
        ))),
        "the supervisor journaled the applied step"
    );
    assert!(completed.is_some(), "the job completed instead of draining");
    assert!(
        !service.outcome(&assignment).yielded,
        "CPU contention never drains running work"
    );
}

/// A restarted agent reattaches through control.sock, renews the lease and never
/// marks the live supervisor NeedsReconciliation (FR-015, audit H5).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_agent_reattaches_to_live_supervisors() {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![python, "-c".into(), "import time; time.sleep(8)".into()],
        |local| {
            // Without renewals after the restart this lease would expire and drain.
            local.config.lifecycle.allocation_lease_ms = 3000;
        },
    )
    .await;
    let mut agent = service.agent("first");
    let end = Instant::now() + Duration::from_secs(20);
    while !service
        .record()
        .is_some_and(|r| r.phase == ExecutionPhase::Running)
    {
        assert!(Instant::now() < end, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    agent.kill().unwrap();
    agent.wait().unwrap();
    let mut restarted = service.agent("second");
    let mut phases = std::collections::BTreeSet::new();
    let mut completed = None;
    for _ in 0..200 {
        if let Some(record) = service.record() {
            phases.insert(format!("{:?}", record.phase));
        }
        completed = service.result(1).await;
        if completed.is_some() {
            break;
        }
    }
    let _ = restarted.kill();
    let _ = restarted.wait();
    service.server.abort();
    let log = fs::read_to_string(service.dir.path().join("second.log")).unwrap();
    assert!(log.contains("supervisor_reattached"), "{log}");
    assert!(!phases.contains("NeedsReconciliation"), "{phases:?}");
    assert!(completed.is_some(), "the job completed after the restart");
    let assignment = service.record().unwrap().assignment_id;
    let outcome = service.outcome(&assignment);
    assert!(
        !outcome.yielded,
        "the reattached agent renewed the lease: {outcome:?}"
    );
    assert_eq!(outcome.exit_code, Some(0));
}

#[test]
fn advertised_controls_come_from_backend_capability_never_from_observations() {
    let mut config = Config::default();
    config.cgroup.enabled = true;
    config.cgroup.delegated_root = Some("/nonexistent/cedegrid-control-test".into());
    config.cgroup.authorized_controls = vec![
        "cgroup.procs".into(),
        "cpu.weight".into(),
        "cpu.max".into(),
        "cgroup.freeze".into(),
    ];
    config.cgroup.validate().unwrap();
    // The controls a prepared backend would offer follow its authorized settings. `cpu.max` is
    // a launch setting only, offered when a launch quota is set (FR-029, FR-089).
    let offered = config.cgroup.advertised_controls();
    assert!(offered.contains(&"cpu.weight".to_string()));
    assert!(!offered.contains(&"cpu.max".to_string()));
    assert!(offered.contains(&"cgroup.freeze".to_string()));
    assert!(!offered.iter().any(|c| c.ends_with(".pressure")));
    let mut quota = config.cgroup.clone();
    quota.cpu_max = Some(cedegrid::cgroup::CpuMax {
        quota_us: 50_000,
        period_us: 100_000,
    });
    assert!(quota.advertised_controls().contains(&"cpu.max".to_string()));
    // This backend cannot prepare, so none of them is advertised.
    let advertised = cedegrid::agent::advertised_controls(&config, false);
    assert!(advertised.contains(&"cpu.nice".to_string()));
    for name in [
        "cpu.weight",
        "cpu.max",
        "cgroup.freeze",
        "memory.high",
        "cpu.pressure",
        "memory.pressure",
        "io.pressure",
    ] {
        assert!(
            !advertised.contains(&name.to_string()),
            "{name}: {advertised:?}"
        );
    }
}

/// The `ps` run state of a process, such as `S`, `R` or `T` (stopped).
fn run_state(pid: u32) -> String {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A restarted agent's steps reach the verified family, the leader's own fork included on
/// Linux, and never a process outside it (FR-083, Constitution I).
#[test]
fn a_reconnected_controller_still_reaches_only_the_verified_family() {
    let dir = directory();
    let mut foreign = Owned(Command::new("sleep").arg("30").spawn().unwrap());
    let code = r#"
import os,sys,time,subprocess
from pathlib import Path
d=Path.cwd()
loose=subprocess.Popen([sys.executable,'-c','import time;time.sleep(30)'])
(d/'loose.pid').write_text(str(loose.pid))
(d/'leader.pid').write_text(str(os.getpid()))
while not (d/'stop').exists():
    time.sleep(0.02)
loose.kill();loose.wait()
"#;
    let mut spec = spec(
        dir.path(),
        AllocationClass::Opportunistic,
        vec![
            std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into()),
            "-c".into(),
            code.into(),
        ],
    );
    spec.config.lifecycle.allocation_lease_ms = 20_000;
    let token = "5a".repeat(32);
    spec.control_token = Some(token.clone());
    let (mut child, mut input, rx) = start(&spec);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()["event"],
        "prepared"
    );
    authorize(&mut input, 20_000);
    let end = Instant::now() + Duration::from_secs(10);
    while read_pid(&dir.path().join("leader.pid")).is_none() {
        assert!(Instant::now() < end, "job never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let leader = read_pid(&dir.path().join("leader.pid")).unwrap();
    let loose = read_pid(&dir.path().join("loose.pid")).unwrap();
    // The first agent is gone; a restarted one reconnects through the socket.
    drop(input);
    let socket: serde_json::Value =
        serde_json::from_slice(&fs::read(spec.output_dir.join("control-socket.json")).unwrap())
            .unwrap();
    let mut stream = cedegrid::supervision::control_socket::connect(
        Path::new(socket["path"].as_str().unwrap()),
        &token,
    )
    .unwrap();
    let (tx, events) = mpsc::channel();
    let reader = stream.try_clone().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                let _ = tx.send(value);
            }
        }
    });
    let mut adjust = |sequence: u64, step: &str| {
        writeln!(
            stream,
            "{}",
            serde_json::json!({"kind":"adjust","sequence":sequence,"resources":{"cpu":{"step":step,"cause":"external_growth"}}})
        )
        .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < end, "no adjusted event for {sequence}");
            if let Ok(event) = events.recv_timeout(Duration::from_millis(100))
                && event["event"] == "adjusted"
            {
                assert_eq!(event["sequence"], sequence);
                assert_eq!(event["applied"]["cpu"], step, "{event}");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
        [leader, loose, foreign.id()].map(run_state)
    };
    let paused = adjust(1, "pause");
    let resumed = adjust(2, "none");
    fs::write(dir.path().join("stop"), "").unwrap();
    let status = wait(&mut child);
    let foreign_alive = foreign.try_wait().unwrap().is_none();
    let foreign_after = run_state(foreign.id());
    foreign.kill().unwrap();
    foreign.wait().unwrap();
    assert!(status.success());
    assert!(paused[0].contains('T'), "{paused:?}");
    // On Linux the leader's loose fork is a verified descendant and is stopped with it
    // (FR-083); the test's own process never is.
    assert_eq!(
        paused[1].contains('T'),
        cfg!(target_os = "linux"),
        "{paused:?}"
    );
    assert!(!paused[2].contains('T'), "{paused:?}");
    assert!(
        resumed.iter().all(|state| !state.contains('T')),
        "{resumed:?}"
    );
    assert!(
        foreign_alive && !foreign_after.contains('T'),
        "{foreign_after}"
    );
    let outcome: ExecutionOutcome =
        serde_json::from_slice(&fs::read(spec.output_dir.join("execution-outcome.json")).unwrap())
            .unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    assert!(!outcome.yielded, "{outcome:?}");
}

/// A restarted agent never reattaches to, or signals, a process that reuses the
/// recorded supervisor PID (FR-002).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_agent_refuses_a_reused_supervisor_pid() {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![python, "-c".into(), "import time; time.sleep(30)".into()],
        |local| {
            // The orphaned supervisor stays live past the restart, then drains.
            local.config.lifecycle.allocation_lease_ms = 6000;
        },
    )
    .await;
    let mut agent = service.agent("first");
    let end = Instant::now() + Duration::from_secs(20);
    while !service
        .record()
        .is_some_and(|r| r.phase == ExecutionPhase::Running)
    {
        assert!(Instant::now() < end, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    agent.kill().unwrap();
    agent.wait().unwrap();
    // The recorded supervisor PID now names another live process.
    let mut decoy = Owned(Command::new("sleep").arg("30").spawn().unwrap());
    let record = service.record().unwrap();
    let path = service
        .local
        .config
        .state_dir
        .join("attempts")
        .join(&record.assignment_id)
        .join("supervisor-identity.json");
    let mut identity: ProcessIdentity = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let supervisor = identity.pid;
    identity.pid = decoy.id();
    fs::write(&path, serde_json::to_vec(&identity).unwrap()).unwrap();
    let mut restarted = service.agent("second");
    let mut states = vec![];
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        states.push(run_state(decoy.id()));
    }
    let _ = restarted.kill();
    let _ = restarted.wait();
    let decoy_alive = decoy.try_wait().unwrap().is_none();
    decoy.kill().unwrap();
    decoy.wait().unwrap();
    // The orphaned supervisor drains at its own lease expiry and exits.
    let end = Instant::now() + Duration::from_secs(15);
    while unsafe { libc::kill(supervisor as libc::pid_t, 0) } == 0 {
        assert!(Instant::now() < end, "orphaned supervisor did not exit");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    service.server.abort();
    let log = fs::read_to_string(service.dir.path().join("second.log")).unwrap();
    assert!(!log.contains("supervisor_reattached"), "{log}");
    assert!(
        log.contains("supervisor_not_reattached") && log.contains("supervisor is not live"),
        "{log}"
    );
    assert!(decoy_alive, "the decoy was signaled");
    assert!(
        states.iter().all(|state| !state.contains('T')),
        "{states:?}"
    );
}

async fn task_state(service: &Service) -> Option<(String, u64)> {
    use cedegrid::protocol::*;
    let Response::Status { tasks, .. } = service
        .operator
        .request(&Request::Status { job_id: None })
        .await
        .ok()?
    else {
        return None;
    };
    let task = serde_json::to_value(tasks.first()?).ok()?;
    Some((
        task["status"].as_str()?.to_owned(),
        task["generation"].as_u64()?,
    ))
}

/// A job cancelled while its agent is down ends as cancelled once the restarted
/// agent drains it, and the task is never assigned again (A18).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_task_stays_cancelled_across_an_agent_restart() {
    use cedegrid::protocol::*;
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![python, "-c".into(), "import time; time.sleep(30)".into()],
        |local| {
            local.config.lifecycle.allocation_lease_ms = 6000;
        },
    )
    .await;
    let mut agent = service.agent("first");
    let end = Instant::now() + Duration::from_secs(20);
    while !service
        .record()
        .is_some_and(|r| r.phase == ExecutionPhase::Running)
    {
        assert!(Instant::now() < end, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    agent.kill().unwrap();
    agent.wait().unwrap();
    service
        .operator
        .request(&Request::Cancel {
            job_id: "job".into(),
        })
        .await
        .unwrap();
    let mut restarted = service.agent("second");
    let end = Instant::now() + Duration::from_secs(30);
    let mut state = None;
    while Instant::now() < end {
        state = task_state(&service).await;
        if state
            .as_ref()
            .is_some_and(|(status, _)| status != "assigned")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Several more heartbeats with free capacity never bring the task back.
    let mut later = vec![];
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        later.push(task_state(&service).await);
    }
    let _ = restarted.kill();
    let _ = restarted.wait();
    service.server.abort();
    let log = fs::read_to_string(service.dir.path().join("second.log")).unwrap();
    assert!(log.contains("supervisor_reattached"), "{log}");
    assert_eq!(state, Some(("cancelled".into(), 1)), "{log}");
    assert!(
        later.iter().all(|s| s == &Some(("cancelled".into(), 1))),
        "{later:?}"
    );
    let assignment = service.record().unwrap().assignment_id;
    assert!(service.outcome(&assignment).yielded);
}

/// A descriptor limit too small for a launch refuses it with `descriptor_limit` and the
/// agent stays up; under a larger hard limit the task runs and its command sees the soft
/// limit the agent started with (FR-077).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agent_raises_its_descriptor_limit_and_refuses_launches_that_do_not_fit() {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![
            python,
            "-c".into(),
            "import pathlib,resource; pathlib.Path('nofile').write_text(str(resource.getrlimit(resource.RLIMIT_NOFILE)[0]))".into(),
        ],
        |_| {},
    )
    .await;
    // 72 descriptors leave no room once 64 are kept free.
    let mut tight = service.agent_with_limit("tight", 72, 72);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        tight.try_wait().unwrap().is_none(),
        "{}",
        fs::read_to_string(service.dir.path().join("tight.err")).unwrap()
    );
    let _ = tight.kill();
    let _ = tight.wait();
    let log = fs::read_to_string(service.dir.path().join("tight.log")).unwrap();
    assert!(log.contains("descriptor_limit"), "{log}");
    assert!(service.record().is_none(), "nothing launched");
    let (_, hard) = descriptor_limits();
    let mut agent = service.agent_with_limit("raised", 200, hard.min(4096));
    let submission = service.result(200).await;
    let _ = agent.kill();
    let _ = agent.wait();
    assert!(
        submission.is_some(),
        "{}",
        fs::read_to_string(service.dir.path().join("raised.log")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(service.dir.path().join("nofile")).unwrap(),
        "200"
    );
}

// `rlim_t` is not `u64` on every target.
#[allow(clippy::unnecessary_cast)]
fn descriptor_limits() -> (u64, u64) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: valid output pointer.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    (limit.rlim_cur as u64, limit.rlim_max as u64)
}

/// Operator limits through the policy authority (FR-057, FR-058).
mod operator_limits {
    use cedegrid::{
        config::Config,
        contention::{ResourceKey, YieldCause, YieldStep},
        execution_model::AllocationClass,
        model::*,
        policy::PolicyEngine,
    };
    use std::collections::BTreeMap;

    fn config() -> Config {
        let mut config = Config::default();
        config.cpu.reserve_physical_cores = 0;
        config.ram.reserve_mib = 1000;
        config.ram.reserve_percent = 0;
        config
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            schema_version: SCHEMA_VERSION,
            node_id: "local".into(),
            observed_at_unix_ms: 100,
            cpu_capacity_millicores: 8000,
            physical_cores: Some(4),
            cpu_busy_millicores: Some(3500),
            cpu_busy_lower_millicores: None,
            managed_cpu_lower_millicores: None,
            managed_cpu_window_lower_millicores: None,
            cedegrid_cpu_lower_millicores: None,
            cedegrid_cpu_window_lower_millicores: None,
            contended_cpus: None,
            total_ram_mib: 32_000,
            available_ram_mib: Some(26_000),
            gpu_inventory: CapabilityStatus::Unsupported,
            gpus: vec![],
            capabilities: BTreeMap::new(),
            kernel: None,
            principals: None,
            external_processes: None,
        }
    }

    fn allocation(
        id: &str,
        class: AllocationClass,
        requested: (u64, u64),
        observed: (u64, u64),
    ) -> Allocation {
        let resources = |(cpu, ram): (u64, u64)| Resources {
            cpu_millicores: cpu,
            ram_mib: ram,
            gpu_memory_mib: BTreeMap::new(),
        };
        Allocation {
            id: id.into(),
            class,
            phase: AllocationPhase::Running,
            requested: resources(requested),
            observed: Some(resources(observed)),
            observed_upper: None,
            observed_window_cpu: None,
            usage_unknown: None,
            modes: Default::default(),
        }
    }

    fn step(decision: &Decision, id: &str, key: ResourceKey) -> Option<(YieldStep, YieldCause)> {
        decision
            .actions
            .iter()
            .find(|a| a.allocation_id == id && a.resource == key)
            .map(|a| (a.step, a.cause))
    }

    #[test]
    fn an_envelope_breach_is_restored_per_resource_opportunistic_first_without_an_all_stop() {
        let input = PolicyInput {
            allocations: vec![
                // Over its RAM request: together the work exceeds the 4000 MiB envelope.
                allocation(
                    "o",
                    AllocationClass::Opportunistic,
                    (500, 1000),
                    (500, 3000),
                ),
                allocation("g", AllocationClass::Guaranteed, (500, 2000), (500, 2000)),
                // Over its CPU request: the 2000m envelope is exceeded by usage.
                allocation("c", AllocationClass::Opportunistic, (500, 0), (2500, 0)),
            ],
            envelope: Some(Resources {
                cpu_millicores: 2000,
                ram_mib: 4000,
                gpu_memory_mib: BTreeMap::new(),
            }),
            // Plain commands without the SDK cannot take a hint.
            facts: ["o", "g", "c"]
                .map(|id| {
                    let mut facts = AllocationFacts::default();
                    facts
                        .unavailable
                        .insert(ResourceKey::Ram, [YieldStep::Hint].into());
                    (id.to_string(), facts)
                })
                .into(),
            ..PolicyInput::default()
        };
        let decision = PolicyEngine::new()
            .evaluate(&config(), &snapshot(), &input, 0)
            .unwrap();
        assert_eq!(
            step(&decision, "o", ResourceKey::Ram),
            Some((YieldStep::Drain, YieldCause::EnvelopeBreach)),
            "{:?}",
            decision.actions
        );
        assert_eq!(step(&decision, "g", ResourceKey::Ram), None);
        // Performance, the default, leaves own CPU over the envelope alone (006 FR-007a).
        assert_eq!(step(&decision, "c", ResourceKey::Cpu), None);
        assert_eq!(decision.would_drain, ["o"]);
        // Neutral restores the CPU envelope by a step short of a drain.
        let mut neutral = config();
        neutral.contention.default_mode = cedegrid::contention::ContentionMode::Neutral;
        let decision = PolicyEngine::new()
            .evaluate(&neutral, &snapshot(), &input, 0)
            .unwrap();
        let cpu = step(&decision, "c", ResourceKey::Cpu).unwrap();
        assert!(
            cpu.0 < YieldStep::Drain && cpu.0 > YieldStep::None,
            "{cpu:?}"
        );
        assert_eq!(cpu.1, YieldCause::EnvelopeBreach);
    }

    #[test]
    fn spool_exhaustion_blocks_admission_and_drains_nothing() {
        let input = PolicyInput {
            allocations: vec![
                allocation(
                    "o",
                    AllocationClass::Opportunistic,
                    (500, 1000),
                    (500, 1000),
                ),
                allocation("g", AllocationClass::Guaranteed, (500, 1000), (500, 1000)),
            ],
            spool_full: true,
            ..PolicyInput::default()
        };
        let decision = PolicyEngine::new()
            .evaluate(&config(), &snapshot(), &input, 0)
            .unwrap();
        assert!(decision.actions.is_empty(), "{:?}", decision.actions);
        assert!(decision.would_drain.is_empty());
        assert!(!decision.expansion_allowed && !decision.cpu_ram_expansion_allowed);
        assert_eq!(decision.admission_headroom.cpu_millicores, 0);
        assert_eq!(decision.admission_headroom.ram_mib, 0);
        assert!(decision.reasons.iter().any(|r| r.contains("spool")));
    }

    #[test]
    fn an_explicit_operator_drain_still_drains_every_allocation() {
        let input = PolicyInput {
            allocations: vec![
                allocation(
                    "o",
                    AllocationClass::Opportunistic,
                    (500, 1000),
                    (500, 1000),
                ),
                allocation("g", AllocationClass::Guaranteed, (500, 1000), (500, 1000)),
            ],
            explicit_drain: true,
            ..PolicyInput::default()
        };
        let decision = PolicyEngine::new()
            .evaluate(&config(), &snapshot(), &input, 0)
            .unwrap();
        let mut drained = decision.would_drain.clone();
        drained.sort();
        assert_eq!(drained, ["g", "o"]);
        assert!(
            decision
                .actions
                .iter()
                .all(|a| a.cause == YieldCause::OperatorDrain)
        );
    }
}

/// A coordinator that accepts connections and never answers does not stop the agent's
/// loop: it keeps sampling (and so yielding) about once per monitor interval, retrying its
/// requests each iteration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_coordinator_does_not_stall_sampling() {
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec!["/bin/true".into()],
        |_| {},
    )
    .await;
    // A listener that takes connections and says nothing, in place of the coordinator.
    let hung = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = hung.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in hung.incoming().flatten() {
            held.push(stream);
        }
    });
    let deployment = fs::read_to_string(&service.deployment_file).unwrap();
    let start = deployment.find("https://").unwrap();
    let end = start + deployment[start..].find('"').unwrap();
    fs::write(
        &service.deployment_file,
        format!(
            "{}https://{address}{}",
            &deployment[..start],
            &deployment[end..]
        ),
    )
    .unwrap();
    let mut agent = service.agent("hung");
    tokio::time::sleep(Duration::from_secs(6)).await;
    let _ = agent.kill();
    let _ = agent.wait();
    let observations = StateStore::open_read_only(&service.local.config.state_dir)
        .unwrap()
        .observations(100)
        .unwrap()
        .len();
    // 400 ms intervals over 6 s: about 15; a loop stalled on one request records one.
    assert!(observations >= 8, "{observations} observations in 6 s");
}

/// A journal locked by another writer for longer than the 5 s a write waits holds the agent's
/// interval instead of ending the agent: the event names the stretch once, observations resume
/// once the lock is gone, and the running job is neither drained nor changed (FR-077, R73).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_journal_locked_for_its_whole_wait_holds_the_interval_and_the_loop_goes_on() {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![python, "-c".into(), "import time; time.sleep(22)".into()],
        |local| {
            local.config.lifecycle.allocation_lease_ms = 15_000;
        },
    )
    .await;
    let mut agent = service.agent("held");
    let end = Instant::now() + Duration::from_secs(20);
    while !service
        .record()
        .is_some_and(|r| r.phase == ExecutionPhase::Running)
    {
        assert!(Instant::now() < end, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let before = service.record().unwrap();
    let database = service
        .local
        .config
        .state_dir
        .join(cedegrid::state::DATABASE_FILENAME);
    let rival = rusqlite::Connection::open(&database).unwrap();
    rival.execute_batch("BEGIN IMMEDIATE").unwrap();
    let held = clock_ms();
    tokio::time::sleep(Duration::from_millis(11_500)).await;
    let released = clock_ms();
    rival.execute_batch("ROLLBACK").unwrap();
    drop(rival);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        agent.try_wait().unwrap().is_none(),
        "the agent ended on a locked journal: {}",
        fs::read_to_string(service.dir.path().join("held.err")).unwrap_or_default()
    );
    let log = fs::read_to_string(service.dir.path().join("held.log")).unwrap();
    let busy: Vec<serde_json::Value> = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "journal_busy" && event["stage"] == "interval")
        .collect();
    assert_eq!(busy.len(), 1, "{log}");
    let times: Vec<u64> = StateStore::open_read_only(&service.local.config.state_dir)
        .unwrap()
        .observations(400)
        .unwrap()
        .iter()
        .filter_map(|row| row["snapshot"]["observed_at_unix_ms"].as_u64())
        .collect();
    // An interval sampled in the hold may write its row once the lock is gone; no more.
    let inside = times
        .iter()
        .filter(|&&t| t > held + 1000 && t < released)
        .count();
    assert!(inside <= 1, "{inside} observations sampled inside the hold");
    let after = times.iter().filter(|&&t| t >= released).count();
    assert!(after >= 3, "{after} observations after the release");
    let during = service.record().unwrap();
    assert_eq!(during.phase, ExecutionPhase::Running);
    assert_eq!(during.generation, before.generation);
    let mut completed = None;
    for _ in 0..200 {
        completed = service.result(1).await;
        if completed.is_some() {
            break;
        }
    }
    let _ = agent.kill();
    let _ = agent.wait();
    service.server.abort();
    assert!(completed.is_some(), "the job did not complete: {log}");
    let outcome = service.outcome(&during.assignment_id);
    assert!(!outcome.yielded, "the job was drained: {log}");
    assert_eq!(outcome.exit_code, Some(0));
}

/// Three running tasks behind a node journal held by a rival writer, with `task`'s supervisor
/// killed so that each interval ends at the journal write before its sample: `guaranteed` and
/// `opportunistic` are watched, and `guaranteed`'s workload writes `term` to its marker when
/// it is drained. The agent's lease is 8 s; the coordinator's is 30 s, so `opportunistic`
/// stays renewable at the coordinator through the hold.
struct WithheldRenewals {
    service: Service,
    agent: Owned,
    rival: rusqlite::Connection,
    log: &'static str,
    pids: Vec<PathBuf>,
    marker: PathBuf,
    started: Instant,
}

impl WithheldRenewals {
    async fn start(log: &'static str) -> Self {
        Self::start_with(log, AllocationClass::Guaranteed, 8_000).await
    }

    /// As `start`, with the killed task `task` in the given class and the agent's lease.
    async fn start_with(log: &'static str, victim: AllocationClass, lease_ms: u64) -> Self {
        let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
        let base = std::env::temp_dir().join(format!("cedegrid-{log}-{}", std::process::id()));
        let pids: Vec<PathBuf> = ["task", "guaranteed", "opportunistic"]
            .iter()
            .map(|name| base.with_extension(format!("{name}.pid")))
            .collect();
        let marker = base.with_extension("term");
        let _ = fs::remove_file(&marker);
        let sleeper = |pid: &Path| {
            vec![
                python.clone(),
                "-c".into(),
                format!(
                    "import os,time; open({:?},'w').write(str(os.getpid())); time.sleep(60)",
                    pid.display()
                ),
            ]
        };
        let drained = vec![
            python.clone(),
            "-c".into(),
            format!(
                "import os,signal,sys,time\n\
                 def term(*_):\n    open({:?},'w').write('term'); sys.exit(0)\n\
                 signal.signal(signal.SIGTERM, term)\n\
                 open({:?},'w').write(str(os.getpid()))\n\
                 time.sleep(60)",
                marker.display(),
                pids[1].display()
            ),
        ];
        let service = Service::start_tasks(
            vec![
                ("task", victim, sleeper(&pids[0])),
                ("guaranteed", AllocationClass::Guaranteed, drained),
                (
                    "opportunistic",
                    AllocationClass::Opportunistic,
                    sleeper(&pids[2]),
                ),
            ],
            |local| {
                local.config.lifecycle.allocation_lease_ms = lease_ms;
            },
        )
        .await;
        let agent = service.agent(log);
        let end = Instant::now() + Duration::from_secs(30);
        while !["task", "guaranteed", "opportunistic"].iter().all(|task| {
            service
                .record_of(task)
                .is_some_and(|r| r.phase == ExecutionPhase::Running)
        }) || service.lease_sequence("opportunistic") == 0
            || service.lease_sequence("guaranteed") == 0
        {
            assert!(Instant::now() < end, "the three tasks never ran");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let victim = service.record_of("task").unwrap();
        let journal = service
            .local
            .config
            .state_dir
            .join(cedegrid::state::DATABASE_FILENAME);
        let rival = rusqlite::Connection::open(&journal).unwrap();
        rival.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = Instant::now();
        let identity: ProcessIdentity = serde_json::from_slice(
            &fs::read(
                service
                    .local
                    .config
                    .state_dir
                    .join("attempts")
                    .join(&victim.assignment_id)
                    .join("supervisor-identity.json"),
            )
            .unwrap(),
        )
        .unwrap();
        // SAFETY: the test's own supervisor, by its recorded PID.
        assert_eq!(
            unsafe { libc::kill(identity.pid as libc::pid_t, libc::SIGKILL) },
            0
        );
        Self {
            service,
            agent,
            rival,
            log,
            pids,
            marker,
            started,
        }
    }

    /// Sleep until `seconds` after the lock was taken.
    async fn until(&self, seconds: f64) {
        let at = self.started + Duration::from_secs_f64(seconds);
        tokio::time::sleep(at.saturating_duration_since(Instant::now())).await;
    }

    fn log(&self) -> String {
        fs::read_to_string(self.service.dir.path().join(format!("{}.log", self.log)))
            .unwrap_or_default()
    }

    fn withheld_events(&self) -> usize {
        self.log()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["event"] == "renewals_withheld")
            .count()
    }

    fn release(&self) {
        self.rival.execute_batch("ROLLBACK").unwrap();
    }

    /// Stop the agent and every workload by the PID it wrote; whether the agent was alive.
    fn finish(mut self) -> (bool, String) {
        let alive = self.agent.try_wait().unwrap().is_none();
        let _ = self.agent.kill();
        let _ = self.agent.wait();
        for pid in &self.pids {
            if let Ok(text) = fs::read_to_string(pid) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    // SAFETY: the test's own workload, by the PID it wrote.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                let _ = fs::remove_file(pid);
            }
        }
        let _ = fs::remove_file(&self.marker);
        self.service.server.abort();
        let log = self.log();
        (alive, log)
    }
}

/// Behind a locked journal past one lease without an acted-on sample, the agent still asks
/// for renewals of Guaranteed work, whose lease bounds nothing, and asks for none of
/// Opportunistic work (FR-077, FR-079, R81).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_one_lease_without_a_sample_only_guaranteed_work_is_still_renewed() {
    let run = WithheldRenewals::start("classes").await;
    run.until(8.0).await;
    let early = (
        run.service.lease_sequence("guaranteed"),
        run.service.lease_sequence("opportunistic"),
    );
    run.until(21.5).await;
    let late = (
        run.service.lease_sequence("guaranteed"),
        run.service.lease_sequence("opportunistic"),
    );
    let withheld = run.withheld_events();
    run.release();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (alive, log) = run.finish();
    assert!(alive, "the agent ended: {log}");
    assert!(
        late.0 > early.0,
        "Guaranteed work was not renewed without a sample: {early:?} then {late:?}: {log}"
    );
    assert_eq!(
        late.1, early.1,
        "Opportunistic work was renewed with no sample for 21 s: {log}"
    );
    assert_eq!(withheld, 1, "{log}");
}

/// While renewals of Opportunistic work are withheld for want of a sample, a cancel of a
/// Guaranteed task's job still reaches that task's supervisor with its next renewal reply,
/// and its workload is stopped while the journal is still locked (FR-077, FR-079, R81): about one
/// blocked interval after the cancel, since a drain's notice and signals never wait for its
/// record (R84).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_reaches_guaranteed_work_while_renewals_are_withheld() {
    use cedegrid::protocol::Request;
    let run = WithheldRenewals::start("drained").await;
    let end = run.started + Duration::from_secs(16);
    while run.withheld_events() == 0 {
        assert!(Instant::now() < end, "renewals were never withheld");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let withheld_at = run.started.elapsed();
    let opportunistic = run.service.lease_sequence("opportunistic");
    run.service
        .operator
        .request(&Request::Cancel {
            job_id: "job-guaranteed".into(),
        })
        .await
        .unwrap();
    let cancelled = Instant::now();
    let end = cancelled + Duration::from_secs(40);
    while !run.marker.exists() && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let drained = run.marker.exists();
    let stopped_after = cancelled.elapsed();
    let still_withheld = run.service.lease_sequence("opportunistic") == opportunistic;
    let held_for = run.started.elapsed();
    run.release();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (alive, log) = run.finish();
    assert!(alive, "the agent ended: {log}");
    assert!(
        still_withheld,
        "Opportunistic renewals resumed while the journal was still locked: {log}"
    );
    assert!(
        drained,
        "the cancel never reached the Guaranteed workload in the {held_for:?} hold (withheld from {withheld_at:?}): {log}"
    );
    assert!(
        stopped_after < Duration::from_secs(10),
        "the Guaranteed workload stopped {stopped_after:?} after the cancel"
    );
    eprintln!("the Guaranteed workload stopped {stopped_after:?} after the cancel");
}

/// A slot whose supervisor has exited is asked no renewal, Guaranteed or Opportunistic: behind a
/// locked journal its record still reads Running until the dead supervisor's write lands, and
/// before this its lease was renewed once per interval (FR-079, R83).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slot_whose_supervisor_exited_is_asked_no_renewal() {
    for (log, class) in [
        ("exited-guaranteed", AllocationClass::Guaranteed),
        ("exited-opportunistic", AllocationClass::Opportunistic),
    ] {
        let run = WithheldRenewals::start_with(log, class, 8_000).await;
        run.until(1.5).await;
        let early = run.service.lease_sequence("task");
        run.until(12.0).await;
        let late = run.service.lease_sequence("task");
        let others = run.service.lease_sequence("guaranteed");
        run.release();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (alive, log) = run.finish();
        assert!(alive, "the agent ended: {log}");
        assert_eq!(
            late, early,
            "{class:?}: the exited supervisor's lease was renewed: {log}"
        );
        assert!(others > 0, "{log}");
    }
}

/// Renewals of Opportunistic work withheld behind a locked journal are asked again once the
/// lock is released and an interval acts on a sample. The lock is released as soon as the
/// stretch is named, while the task's supervisor still holds its last grant: with a 12 s lease
/// and intervals about 5 s apart that grant outlasts the release by about 7 s. Released after
/// it ends, the supervisor drains the task and nothing is left to renew (FR-079, R80).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withheld_renewals_are_asked_again_after_the_next_acted_on_sample() {
    let run = WithheldRenewals::start_with("returned", AllocationClass::Guaranteed, 12_000).await;
    run.until(12.5).await;
    let early = run.service.lease_sequence("opportunistic");
    let end = run.started + Duration::from_secs(21);
    while run.withheld_events() == 0 && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let withheld = run.service.lease_sequence("opportunistic");
    let events = run.withheld_events();
    run.release();
    let released = Instant::now();
    let end = released + Duration::from_secs(5);
    while run.service.lease_sequence("opportunistic") == withheld && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let returned = run.service.lease_sequence("opportunistic");
    let after = released.elapsed();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let running = run
        .service
        .record_of("opportunistic")
        .is_some_and(|r| r.phase == ExecutionPhase::Running);
    let (alive, log) = run.finish();
    assert!(alive, "the agent ended: {log}");
    assert_eq!(events, 1, "renewals were not withheld once: {log}");
    assert_eq!(withheld, early, "renewals went on with no sample: {log}");
    assert!(
        returned > withheld,
        "no renewal in the {after:?} after the lock was released: {log}"
    );
    assert!(running, "the Opportunistic task was not running: {log}");
}

/// An interval that ends at the observation write has acted on its sample, so an agent whose
/// observation write stays locked keeps asking for renewals: an 8 s lease outlived by a 16.5 s
/// hold is renewed, and the job ends with exit 0, not drained (FR-079, R80).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_whose_intervals_end_at_the_observation_write_keeps_renewing() {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![python, "-c".into(), "import time; time.sleep(22)".into()],
        |local| {
            local.config.lifecycle.allocation_lease_ms = 8_000;
        },
    )
    .await;
    let mut agent = service.agent("acting");
    let end = Instant::now() + Duration::from_secs(20);
    while !service
        .record()
        .is_some_and(|r| r.phase == ExecutionPhase::Running)
    {
        assert!(Instant::now() < end, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let sequence = || {
        let db = rusqlite::Connection::open_with_flags(
            service
                .dir
                .path()
                .join("coordinator")
                .join(cedegrid::state::DATABASE_FILENAME),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT r.lease_sequence FROM reservations r JOIN assignments a USING(assignment_id) WHERE a.task_id='task'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    let journal = service
        .local
        .config
        .state_dir
        .join(cedegrid::state::DATABASE_FILENAME);
    let rival = rusqlite::Connection::open(&journal).unwrap();
    rival.execute_batch("BEGIN IMMEDIATE").unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let early = sequence();
    tokio::time::sleep(Duration::from_secs(12)).await;
    let late = sequence();
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    rival.execute_batch("ROLLBACK").unwrap();
    drop(rival);
    let mut completed = None;
    for _ in 0..200 {
        completed = service.result(1).await;
        if completed.is_some() {
            break;
        }
    }
    let _ = agent.kill();
    let _ = agent.wait();
    service.server.abort();
    let log = fs::read_to_string(service.dir.path().join("acting.log")).unwrap();
    assert!(late >= early + 2, "{early} then {late}: {log}");
    assert!(completed.is_some(), "the job did not complete: {log}");
    let record = service.record().unwrap();
    let outcome = service.outcome(&record.assignment_id);
    assert!(!outcome.yielded, "the job was drained: {log}");
    assert_eq!(outcome.exit_code, Some(0));
}

/// An agent whose stdout reader went away keeps working and stops normally: its event lines
/// are diagnostics, and a broken pipe there is no reason to fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_stdout_does_not_end_the_agent() {
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec!["/bin/true".into()],
        |_| {},
    )
    .await;
    // A short run, so the agent's stop event is written to the closed pipe.
    let deployment = fs::read_to_string(&service.deployment_file).unwrap();
    assert!(deployment.contains("max_runtime_seconds = 90"));
    fs::write(
        &service.deployment_file,
        deployment.replace("max_runtime_seconds = 90", "max_runtime_seconds = 2"),
    )
    .unwrap();
    let mut agent = Owned(
        Command::new(env!("CARGO_BIN_EXE_cedegrid"))
            .arg("--config")
            .arg(&service.config_file)
            .arg("agent")
            .arg("--deployment")
            .arg(&service.deployment_file)
            .env("TMPDIR", service.dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    drop(agent.stdout.take());
    let status = wait(&mut agent);
    assert!(
        status.success(),
        "the agent failed on a closed stdout: {status}"
    );
    let observations = StateStore::open_read_only(&service.local.config.state_dir)
        .unwrap()
        .observations(100)
        .unwrap()
        .len();
    assert!(observations >= 3, "{observations} observations in 2 s");
}

/// SIGTERM or SIGINT ends the agent without draining: its supervisors keep running, and a
/// restarted agent re-adopts them and renews their leases, so the job completes unyielded
/// (FR-080).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signalled_agent_leaves_its_supervisors_for_a_restarted_one() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
        let service = Service::start(
            AllocationClass::Opportunistic,
            vec![python, "-c".into(), "import time; time.sleep(8)".into()],
            |local| {
                local.config.lifecycle.allocation_lease_ms = 3000;
            },
        )
        .await;
        let mut agent = service.agent("first");
        let end = Instant::now() + Duration::from_secs(20);
        while !service
            .record()
            .is_some_and(|r| r.phase == ExecutionPhase::Running)
        {
            assert!(Instant::now() < end, "job never started");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        // SAFETY: the test's own unreaped child.
        assert_eq!(unsafe { libc::kill(agent.id() as libc::pid_t, signal) }, 0);
        let status = wait(&mut agent);
        assert!(status.success(), "signal {signal}: {status}");
        let mut restarted = service.agent("second");
        let mut completed = None;
        for _ in 0..200 {
            completed = service.result(1).await;
            if completed.is_some() {
                break;
            }
        }
        let _ = restarted.kill();
        let _ = restarted.wait();
        service.server.abort();
        let second = fs::read_to_string(service.dir.path().join("second.log")).unwrap();
        assert!(
            second.contains("supervisor_reattached"),
            "signal {signal}: {second}"
        );
        assert!(
            completed.is_some(),
            "signal {signal}: the job completed after the restart"
        );
        let assignment = service.record().unwrap().assignment_id;
        let outcome = service.outcome(&assignment);
        assert!(!outcome.yielded, "signal {signal}: not drained: {second}");
        assert_eq!(outcome.exit_code, Some(0));
    }
}

/// SIGHUP reloads the configuration: a mode change applies without a restart, and a change
/// to anything outside `[contention]` is refused while the agent keeps running (FR-080).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_applies_a_mode_change_and_refuses_a_path_change() {
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec!["/bin/true".into()],
        |_| {},
    )
    .await;
    let mut agent = service.agent("reload");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let write = |config: &cedegrid::config::Config| {
        fs::write(
            &service.config_file,
            cedegrid::config::serialize_runtime(config, cedegrid::config::RuntimeConfigKind::Node)
                .unwrap(),
        )
        .unwrap();
    };
    let log = || fs::read_to_string(service.dir.path().join("reload.log")).unwrap_or_default();
    let mut config = service.local.config.clone();
    config.contention.cpu.mode = Some(cedegrid::contention::ContentionMode::YieldFirst);
    write(&config);
    // SAFETY: the test's own unreaped child.
    unsafe { libc::kill(agent.id() as libc::pid_t, libc::SIGHUP) };
    let end = Instant::now() + Duration::from_secs(5);
    while !log().contains("config_reloaded") {
        assert!(Instant::now() < end, "no reload: {}", log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    config.state_dir = service.dir.path().join("elsewhere");
    write(&config);
    unsafe { libc::kill(agent.id() as libc::pid_t, libc::SIGHUP) };
    let end = Instant::now() + Duration::from_secs(5);
    while !log().contains("config_reload_refused") {
        assert!(Instant::now() < end, "no refusal: {}", log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(log().contains("state_dir"), "{}", log());
    assert!(
        agent.try_wait().unwrap().is_none(),
        "the agent keeps running"
    );
    let _ = agent.kill();
    let _ = agent.wait();
}

/// A live supervisor that does not answer the new agent's first query is re-adopted on a
/// later iteration once it answers, so its job completes unyielded (FR-080).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervisor_that_misses_the_first_query_is_readopted_later() {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        AllocationClass::Opportunistic,
        vec![python, "-c".into(), "import time; time.sleep(12)".into()],
        |local| {
            local.config.lifecycle.allocation_lease_ms = 20_000;
        },
    )
    .await;
    let mut agent = service.agent("first");
    let end = Instant::now() + Duration::from_secs(20);
    while !service
        .record()
        .is_some_and(|r| r.phase == ExecutionPhase::Running)
    {
        assert!(Instant::now() < end, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    agent.kill().unwrap();
    agent.wait().unwrap();
    let record = service.record().unwrap();
    let identity: ProcessIdentity = serde_json::from_slice(
        &fs::read(
            service
                .local
                .config
                .state_dir
                .join("attempts")
                .join(&record.assignment_id)
                .join("supervisor-identity.json"),
        )
        .unwrap(),
    )
    .unwrap();
    // The supervisor is stopped through the restart, so the first query times out.
    // SAFETY: the test's own supervisor tree, checked live just above through its identity.
    assert_eq!(
        cedegrid::supervision::process_identity(
            identity.pid,
            &identity.assignment_id,
            identity.generation
        )
        .unwrap(),
        identity
    );
    unsafe { libc::kill(identity.pid as libc::pid_t, libc::SIGSTOP) };
    let mut restarted = service.agent("second");
    let log = || fs::read_to_string(service.dir.path().join("second.log")).unwrap_or_default();
    let end = Instant::now() + Duration::from_secs(10);
    while !log().contains("supervisor_not_reattached") {
        assert!(Instant::now() < end, "{}", log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    unsafe { libc::kill(identity.pid as libc::pid_t, libc::SIGCONT) };
    let end = Instant::now() + Duration::from_secs(10);
    while !log().contains("supervisor_reattached") {
        assert!(Instant::now() < end, "never re-adopted: {}", log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let completed = service.result(300).await;
    let _ = restarted.kill();
    let _ = restarted.wait();
    service.server.abort();
    assert!(completed.is_some(), "the job completed: {}", log());
    let outcome = service.outcome(&record.assignment_id);
    assert!(!outcome.yielded, "{outcome:?}");
}

/// A family workload: a leader, with 2 forked workers unless `PIN_FAMILY=0`, each doing
/// 1.5 s of CPU work, so a stopped member only finishes once it is continued. With
/// `PIN_HANDLERS=1` each logs SIGHUP and SIGCONT and keeps running; otherwise they keep the
/// default disposition. The leader writes `done` once its workers finished cleanly.
#[cfg(target_os = "linux")]
const SUPERVISOR_LOSS_WORKLOAD: &str = r#"
import os, signal, sys, time
from pathlib import Path
d = Path.cwd()
def arm(role):
    if os.environ.get('PIN_HANDLERS') == '1':
        def log(sig, _):
            with open(d / 'signals.log', 'a') as f:
                f.write('%s %s\n' % (role, signal.Signals(sig).name))
        for s in (signal.SIGHUP, signal.SIGCONT):
            signal.signal(s, log)
    (d / ('%s-%d' % (role, os.getpid()))).touch()
def work(role):
    arm(role)
    while time.process_time() < 1.5:
        pass
workers = []
if os.environ.get('PIN_FAMILY') == '1':
    for n in range(2):
        pid = os.fork()
        if pid == 0:
            work('worker%d' % n)
            os._exit(0)
        workers.append(pid)
work('leader')
codes = [os.waitpid(pid, 0)[1] for pid in workers]
(d / 'done').write_text('ok' if all(c == 0 for c in codes) else 'failed %s' % codes)
"#;

/// What happened to each member of a run whose supervisor was killed in an off phase.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct SupervisorLoss {
    /// Each member's role, signals logged, and whether it was stopped or gone 2 s later.
    members: Vec<(String, Vec<String>, bool, bool)>,
    /// Whether the workload wrote `done` with `ok` within 15 s, and every member is gone.
    finished: bool,
    /// Whether every member is gone by then, and whether any is still stopped.
    ended: bool,
    stopped_left: bool,
}

#[cfg(target_os = "linux")]
fn proc_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

#[cfg(target_os = "linux")]
impl Service {
    /// The agent as a service manager or `setsid` starts it: in a session of its own, so the
    /// run's reaper, here the container's first process, is outside that session.
    fn agent_in_session(&self, log: &str) -> Owned {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(env!("CARGO_BIN_EXE_cedegrid"));
        command
            .arg("--config")
            .arg(&self.config_file)
            .arg("agent")
            .arg("--deployment")
            .arg(&self.deployment_file)
            .env("TMPDIR", self.dir.path())
            .stdout(Stdio::from(
                fs::File::create(self.dir.path().join(format!("{log}.log"))).unwrap(),
            ))
            .stderr(Stdio::from(
                fs::File::create(self.dir.path().join(format!("{log}.err"))).unwrap(),
            ));
        // SAFETY: setsid is async-signal-safe and only changes the new process's session.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Owned(command.spawn().unwrap())
    }
}

/// Kill a Tracked run's supervisor while its family is stopped (Opportunistic) or running
/// (Guaranteed), with the agent alive or down at that moment, and record what each member
/// received and how the run ended.
#[cfg(target_os = "linux")]
async fn supervisor_loss(
    class: AllocationClass,
    family: bool,
    handlers: bool,
    agent_down: bool,
) -> SupervisorLoss {
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let service = Service::start(
        class,
        vec![python, "-c".into(), SUPERVISOR_LOSS_WORKLOAD.into()],
        |local| {
            local.config.lifecycle.allocation_lease_ms = 60_000;
            local.assignment.request.resources.cpu_millicores = 100;
            let env = &mut local.assignment.request.env;
            env.insert("PIN_FAMILY".into(), if family { "1" } else { "0" }.into());
            env.insert(
                "PIN_HANDLERS".into(),
                if handlers { "1" } else { "0" }.into(),
            );
        },
    )
    .await;
    let mut agent = service.agent_in_session("first");
    let end = Instant::now() + Duration::from_secs(20);
    let record = loop {
        if let Some(record) = service
            .record()
            .filter(|r| r.phase == ExecutionPhase::Running)
        {
            break record;
        }
        assert!(Instant::now() < end, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let attempt = service
        .local
        .config
        .state_dir
        .join("attempts")
        .join(&record.assignment_id);
    let workdir = PathBuf::from(&service.local.assignment.request.cwd);
    let roles = if family { 3 } else { 1 };
    let members = || -> Vec<(String, u32)> {
        fs::read_dir(&workdir)
            .unwrap()
            .filter_map(|e| {
                let name = e.ok()?.file_name().into_string().ok()?;
                let (role, pid) = name.rsplit_once('-')?;
                Some((role.to_owned(), pid.parse().ok()?))
            })
            .collect()
    };
    while members().len() < roles {
        assert!(Instant::now() < end, "members never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The agent has recorded the family before the supervisor dies, as for any run that has
    // run a while; a member found and stopped in the instant its supervisor dies is the
    // documented limit, which this test does not race.
    {
        while serde_json::from_slice::<serde_json::Value>(
            &fs::read(attempt.join("family.json")).unwrap_or_default(),
        )
        .ok()
        .and_then(|family| family["descendants"].as_array().map(Vec::len))
        .unwrap_or(0)
            < roles - 1
        {
            assert!(Instant::now() < end, "the family was never recorded");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    if agent_down {
        agent.kill().unwrap();
        agent.wait().unwrap();
    }
    let spec: serde_json::Value =
        serde_json::from_slice(&fs::read(attempt.join("supervisor-spec.json")).unwrap()).unwrap();
    let socket: serde_json::Value =
        serde_json::from_slice(&fs::read(attempt.join("control-socket.json")).unwrap()).unwrap();
    let mut stream = cedegrid::supervision::control_socket::connect(
        Path::new(socket["path"].as_str().unwrap()),
        spec["control_token"].as_str().unwrap(),
    )
    .unwrap();
    // A pause the agent's own sequence never overtakes. Guaranteed work is never paused, and
    // since the stop-and-resume duty cycle went it has no runtime step in a rootless run
    // (057 C2, T616), so its supervisor dies while the family runs.
    let guaranteed = class == AllocationClass::Guaranteed;
    if !guaranteed {
        writeln!(
            stream,
            "{}",
            serde_json::json!({"kind":"adjust","sequence":1_000_000,"resources":{"cpu":{"step":"pause","cause":"external_growth"}}})
        )
        .unwrap();
    }
    let leader = members().iter().find(|(r, _)| r == "leader").unwrap().1;
    let supervisor: u32 = fs::read_to_string(format!("/proc/{leader}/stat"))
        .unwrap()
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    // Kill it with every member stopped at once, or for Guaranteed work, with every member
    // alive.
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if members().iter().all(|(_, pid)| {
            let state = proc_state(*pid);
            if guaranteed {
                state.is_some_and(|s| s != 'Z')
            } else {
                state == Some('T')
            }
        }) {
            // SAFETY: the test's own run's supervisor, the leader's parent read just above.
            unsafe { libc::kill(supervisor as i32, libc::SIGKILL) };
            break;
        }
        assert!(Instant::now() < end, "the family never stopped together");
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(stream);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let signals = fs::read_to_string(workdir.join("signals.log")).unwrap_or_default();
    let observed: Vec<(String, Vec<String>, bool, bool)> = members()
        .into_iter()
        .map(|(role, pid)| {
            let received = signals
                .lines()
                .filter_map(|l| l.strip_prefix(&format!("{role} ")))
                .map(str::to_owned)
                .collect();
            let state = proc_state(pid);
            (
                role,
                received,
                state == Some('T'),
                state.is_none_or(|s| s == 'Z'),
            )
        })
        .collect();
    if agent_down {
        agent = service.agent_in_session("second");
    }
    let end = Instant::now() + Duration::from_secs(15);
    let gone = || {
        members()
            .iter()
            .all(|(_, pid)| proc_state(*pid).is_none_or(|s| s == 'Z'))
    };
    let finished = loop {
        let done = fs::read_to_string(workdir.join("done")).ok();
        if done.as_deref() == Some("ok") && gone() {
            break true;
        }
        if Instant::now() > end || (class == AllocationClass::Opportunistic && gone()) {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let ended = gone();
    let stopped_left = members()
        .iter()
        .any(|(_, pid)| proc_state(*pid) == Some('T'));
    // Test cleanup of this run's own processes, whatever state they were left in.
    for (_, pid) in members() {
        // SAFETY: processes this test's run started, read from its own marker files.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    let _ = agent.kill();
    let _ = agent.wait();
    let loss = SupervisorLoss {
        members: observed,
        finished,
        ended,
        stopped_left,
    };
    println!(
        "PIN033 {class:?} family={family} handlers={handlers} agent_down={agent_down}: {loss:?}"
    );
    loss
}

/// Guaranteed work whose supervisor dies is never sent SIGHUP and runs on, family or single
/// process, with the agent alive or started later: the workload finishes with its output (033
/// D.1, D.3).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guaranteed_work_survives_its_supervisors_death() {
    let mut losses = Vec::new();
    for (family, handlers, agent_down) in [
        (true, true, false),
        (true, false, false),
        (false, false, false),
        (true, false, true),
    ] {
        losses
            .push(supervisor_loss(AllocationClass::Guaranteed, family, handlers, agent_down).await);
    }
    for loss in &losses {
        for (role, signals, _, _) in &loss.members {
            assert!(
                !signals.iter().any(|s| s == "SIGHUP"),
                "{role}: {losses:#?}"
            );
        }
        assert!(loss.finished, "{losses:#?}");
    }
}

/// Opportunistic work whose supervisor dies in an off phase ends, every member, and leaves no
/// stopped process, with the agent alive or started later (033 D.2, D.3).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opportunistic_work_ends_with_its_supervisor() {
    let mut losses = Vec::new();
    for (family, handlers, agent_down) in [
        (true, true, false),
        (true, false, false),
        (false, false, false),
        (true, false, true),
    ] {
        losses.push(
            supervisor_loss(AllocationClass::Opportunistic, family, handlers, agent_down).await,
        );
    }
    for loss in &losses {
        assert!(loss.ended && !loss.stopped_left, "{losses:#?}");
    }
}
