#![cfg(unix)]
use anyhow::{Result, bail};
use cedegrid::{
    execution_model::*,
    model::Resources,
    supervision::{self, SupervisorOptions},
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

struct Journal {
    records: RefCell<Vec<ExecutionRecord>>,
    fail: Option<ExecutionPhase>,
    fail_reserve: bool,
    ready: Option<PathBuf>,
    pause_phase: ExecutionPhase,
    /// Refuse this phase's record as a locked journal this many times.
    busy: Option<(ExecutionPhase, std::cell::Cell<u32>)>,
    /// When Draining is first asked: whether the drain file named in this file exists.
    notice_seen: Option<(PathBuf, std::cell::Cell<Option<bool>>)>,
    /// When the contention record or Draining is first asked: whether this file appears within
    /// 300 ms.
    term_seen: Option<(PathBuf, std::cell::Cell<Option<bool>>)>,
    /// The contention record waits for the lock as long as it is given, at most 1 s, and is
    /// refused as busy.
    slow_contention: bool,
    /// The lock wait of the write in progress, from `within`.
    wait: std::cell::Cell<Option<Duration>>,
    /// Every contention record is refused as busy at once.
    busy_contention: bool,
    /// When the first contention record was refused.
    first_refused: std::rc::Rc<std::cell::Cell<Option<Instant>>>,
}
impl Journal {
    fn new() -> Self {
        Self {
            records: RefCell::new(vec![]),
            fail: None,
            fail_reserve: false,
            ready: None,
            pause_phase: ExecutionPhase::Prepared,
            busy: None,
            notice_seen: None,
            term_seen: None,
            slow_contention: false,
            wait: std::cell::Cell::new(None),
            busy_contention: false,
            first_refused: Default::default(),
        }
    }
    fn note_term(&self) {
        if let Some((path, seen)) = &self.term_seen
            && seen.get().is_none()
        {
            let end = Instant::now() + Duration::from_millis(300);
            while !path.exists() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            seen.set(Some(path.exists()));
        }
    }
    fn last(&self) -> ExecutionRecord {
        self.records.borrow().last().unwrap().clone()
    }
}
impl ExecutionJournal for Journal {
    fn reserve(&self, request: &LaunchRequest, _: &Resources) -> Result<ExecutionRecord> {
        if self.fail_reserve {
            bail!("injected reservation persistence failure");
        }
        let record = ExecutionRecord {
            task_id: request.task_id.clone(),
            assignment_id: request.assignment_id.clone(),
            generation: 7,
            class: request.class,
            phase: ExecutionPhase::Reserved,
            resources: request.resources.clone(),
            identity: None,
            backend: "pending".into(),
            evidence: vec![],
            detail: String::new(),
            modes: Default::default(),
        };
        self.records.borrow_mut().push(record.clone());
        Ok(record)
    }
    fn within(&self, wait: Duration, write: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        self.wait.set(Some(wait));
        let result = write();
        self.wait.set(None);
        result
    }
    fn record_contention(
        &self,
        _assignment_id: &str,
        _generation: u64,
        _contention: &cedegrid::contention::AllocationContention,
    ) -> Result<()> {
        self.note_term();
        if self.busy_contention {
            if self.first_refused.get().is_none() {
                self.first_refused.set(Some(Instant::now()));
            }
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )
            .into());
        }
        if self.slow_contention {
            let wait = self.wait.get().unwrap_or(Duration::from_secs(1));
            std::thread::sleep(wait.min(Duration::from_secs(1)));
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )
            .into());
        }
        Ok(())
    }
    fn transition(&self, record: &ExecutionRecord) -> Result<()> {
        if record.phase == ExecutionPhase::Draining {
            self.note_term();
        }
        if record.phase == ExecutionPhase::Draining
            && let Some((path, seen)) = &self.notice_seen
            && seen.get().is_none()
        {
            let drain = fs::read_to_string(path).unwrap_or_default();
            seen.set(Some(
                !drain.trim().is_empty() && Path::new(drain.trim()).exists(),
            ));
        }
        if let Some((phase, left)) = &self.busy
            && *phase == record.phase
            && left.get() > 0
        {
            left.set(left.get() - 1);
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )
            .into());
        }
        if self.fail.as_ref() == Some(&record.phase) {
            bail!("injected {:?} persistence failure", record.phase);
        }
        self.records.borrow_mut().push(record.clone());
        if record.phase == self.pause_phase
            && let Some(path) = &self.ready
        {
            fs::write(path, serde_json::to_vec(&record.identity)?)?;
            // Outer test kills this supervisor while the gate still awaits EXEC.
            std::thread::sleep(Duration::from_secs(20));
        }
        Ok(())
    }
}

struct Backend {
    fail_prepare: bool,
    bad_setup: bool,
    fail_verify: bool,
    fail_release: bool,
    partial: bool,
    prepared: bool,
    verified: bool,
    released: bool,
    /// When set, the actuator reports this as its RAM step code, so a test can change it.
    ram_code: Option<std::rc::Rc<std::cell::Cell<Option<&'static str>>>>,
}

/// The rootless actuator, with a RAM step code the test sets.
struct CodedActuator {
    inner: Box<dyn Actuator>,
    ram_code: std::rc::Rc<std::cell::Cell<Option<&'static str>>>,
}
impl Actuator for CodedActuator {
    fn unavailable(
        &self,
        kind: cedegrid::contention::ResourceKind,
    ) -> std::collections::BTreeSet<cedegrid::contention::YieldStep> {
        self.inner.unavailable(kind)
    }
    fn apply(
        &mut self,
        family: &mut dyn Family,
        kind: cedegrid::contention::ResourceKind,
        step: cedegrid::contention::YieldStep,
        target: Option<u64>,
    ) -> Result<cedegrid::contention::YieldStep> {
        self.inner.apply(family, kind, step, target)
    }
    fn tick(&mut self, family: &mut dyn Family) -> Result<()> {
        self.inner.tick(family)
    }
    fn next_deadline(&self) -> Option<Instant> {
        self.inner.next_deadline()
    }
    fn step_code(&self, kind: cedegrid::contention::ResourceKind) -> Option<&'static str> {
        if kind == cedegrid::contention::ResourceKind::Ram {
            return self.ram_code.get();
        }
        self.inner.step_code(kind)
    }
    fn release(&mut self, family: &mut dyn Family) -> Result<()> {
        self.inner.release(family)
    }
}
impl Backend {
    fn new() -> Self {
        Self {
            fail_prepare: false,
            bad_setup: false,
            fail_verify: false,
            fail_release: false,
            partial: false,
            prepared: false,
            verified: false,
            released: false,
            ram_code: None,
        }
    }
}
impl LaunchBackend for Backend {
    fn name(&self) -> &str {
        "rootless"
    }
    fn actuator(&self, settings: &ActuatorSettings) -> Box<dyn Actuator> {
        let inner = Box::new(cedegrid::actuation::RootlessActuator::new(settings));
        match &self.ram_code {
            Some(code) => Box::new(CodedActuator {
                inner,
                ram_code: code.clone(),
            }),
            None => inner,
        }
    }
    fn prepare(&mut self, _: &LaunchRequest) -> Result<GateSetup> {
        self.prepared = true;
        if self.fail_prepare {
            bail!("injected control preparation failure");
        }
        Ok(GateSetup {
            cgroup_path: None,
            nice: if self.bad_setup { Some(-1) } else { None },
            oom_score_adj: None,
            nofile_soft: None,
            parent_death_signal: None,
            cpu_placement: None,
            sched_idle: false,
            tty: false,
        })
    }
    fn preparation_evidence(&self) -> Vec<ControlEvidence> {
        if !self.partial {
            return vec![];
        }
        vec![ControlEvidence {
            control: "cpu.weight".into(),
            available: Some(true),
            permitted: Some(true),
            configured: true,
            applied: true,
            fallback: false,
            scope: "fixture".into(),
            requested: Some("10".into()),
            effective: Some("10".into()),
            detail: "partial application fixture".into(),
        }]
    }
    fn verify(&mut self, _: &ProcessIdentity) -> Result<Vec<ControlEvidence>> {
        self.verified = true;
        if self.fail_verify {
            bail!("injected backend membership verification failure");
        }
        Ok(vec![])
    }
    fn confirm_release(&mut self) -> Result<()> {
        self.released = true;
        if self.fail_release {
            bail!("unconfirmed descendants / release");
        }
        Ok(())
    }
}
fn request(dir: &Path) -> LaunchRequest {
    LaunchRequest {
        task_id: "task".into(),
        assignment_id: "assignment".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf authorized > marker".into(),
        ],
        cwd: dir.to_path_buf(),
        env: BTreeMap::new(),
        resources: Resources {
            cpu_millicores: 100,
            ram_mib: 1,
            ..Default::default()
        },
        replay_safe: true,
        class: AllocationClass::Guaranteed,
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
    }
}
fn options() -> SupervisorOptions {
    SupervisorOptions {
        nice: 10,
        lease_ms: 40,
        drain_timeout_ms: 20,
        term_grace_ms: 20,
        prepare_timeout_ms: 2_000,
        release_confirm_timeout_ms: 2_000,
        duty_period_ms: 100,
        hint_deadline_ms: 5_000,
        prefer_own_oom_victim: false,
        ram_noise_tolerance_mib: 256,
        ram_calm_window_ms: 1_500,
        nofile_soft: None,
        cpu_placement: None,
        sched_idle: false,
        tty: false,
        logs: Default::default(),
    }
}
fn run(
    request: &LaunchRequest,
    options: &SupervisorOptions,
    journal: &Journal,
    backend: &mut Backend,
) -> Result<supervision::ExecutionOutcome> {
    supervision::supervise(
        request,
        &Resources {
            cpu_millicores: 1_000,
            ram_mib: 1_000,
            ..Default::default()
        },
        options,
        journal,
        backend,
        Path::new(env!("CARGO_BIN_EXE_cedegrid")),
    )
}

#[test]
fn gate_runs_only_after_prepared_and_authorized_commits() {
    let temp = TempDir::new().unwrap();
    let req = request(temp.path());
    let journal = Journal::new();
    let outcome = run(&req, &options(), &journal, &mut Backend::new()).unwrap();
    assert_eq!(
        fs::read_to_string(temp.path().join("marker")).unwrap(),
        "authorized"
    );
    let phases: Vec<_> = journal
        .records
        .borrow()
        .iter()
        .map(|r| r.phase.clone())
        .collect();
    assert_eq!(
        phases,
        vec![
            ExecutionPhase::Reserved,
            ExecutionPhase::Prepared,
            ExecutionPhase::Authorized,
            ExecutionPhase::Running,
            ExecutionPhase::Released
        ]
    );
    let records = journal.records.borrow();
    let prepared = &records[1];
    assert_eq!(prepared.identity.as_ref().unwrap().generation, 7);
    assert_eq!(
        prepared.identity.as_ref().unwrap().assignment_id,
        "assignment"
    );
    assert!(!prepared.identity.as_ref().unwrap().boot_id.is_empty());
    assert!(prepared.identity.as_ref().unwrap().start_time > 0);
    assert_eq!(outcome.exit_code, Some(0));
    assert!(!outcome.yielded);
    assert!(outcome.release_confirmed_ms.is_some());
    #[cfg(target_os = "macos")]
    assert!(outcome.process_handle.contains("fallback"));
}

#[test]
fn every_preparation_failure_keeps_user_code_behind_barrier() {
    for stage in [
        "reserve",
        "prepare",
        "setup",
        "verify",
        "required",
        "prepared_commit",
        "authorized_commit",
    ] {
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        let mut journal = Journal::new();
        let mut backend = Backend::new();
        match stage {
            "reserve" => journal.fail_reserve = true,
            "prepare" => {
                backend.fail_prepare = true;
                backend.partial = true;
            }
            "setup" => backend.bad_setup = true,
            "verify" => backend.fail_verify = true,
            "required" => req.required_controls = vec!["unavailable_hard_control".into()],
            "prepared_commit" => journal.fail = Some(ExecutionPhase::Prepared),
            "authorized_commit" => journal.fail = Some(ExecutionPhase::Authorized),
            _ => unreachable!(),
        }
        assert!(
            run(&req, &options(), &journal, &mut backend).is_err(),
            "{stage}"
        );
        assert!(
            !temp.path().join("marker").exists(),
            "user exec escaped barrier at {stage}"
        );
        if stage == "reserve" {
            assert!(!backend.prepared && !backend.released);
        } else {
            assert_eq!(journal.last().phase, ExecutionPhase::Released, "{stage}");
        }
        if matches!(
            stage,
            "verify" | "required" | "prepared_commit" | "authorized_commit"
        ) {
            assert!(
                backend.verified,
                "gate did not reach the intended failure stage {stage}"
            );
        }
        if stage == "prepare" {
            assert!(
                journal
                    .last()
                    .evidence
                    .iter()
                    .any(|e| e.control == "cpu.weight" && e.applied)
            );
        }
    }
}

#[test]
fn spawn_failure_and_identity_protocol_failure_do_not_authorize() {
    for executable in ["/cedegrid-test-missing-gate", "/bin/false"] {
        let temp = TempDir::new().unwrap();
        let req = request(temp.path());
        let journal = Journal::new();
        let mut backend = Backend::new();
        assert!(
            supervision::supervise(
                &req,
                &req.resources,
                &options(),
                &journal,
                &mut backend,
                Path::new(executable)
            )
            .is_err()
        );
        assert!(!temp.path().join("marker").exists());
        assert_eq!(journal.last().phase, ExecutionPhase::Released);
    }
}

#[test]
fn failed_release_is_reconciliation_and_retains_evidence() {
    let temp = TempDir::new().unwrap();
    let req = request(temp.path());
    let journal = Journal::new();
    let mut backend = Backend::new();
    backend.fail_release = true;
    assert!(run(&req, &options(), &journal, &mut backend).is_err());
    assert_eq!(journal.last().phase, ExecutionPhase::NeedsReconciliation);
    assert!(journal.last().identity.is_some());
    assert!(journal.last().detail.contains("capacity retained"));
}

#[test]
fn rootless_escape_and_gpu_work_require_future_verified_support() {
    for unsupported in ["escape", "gpu"] {
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        match unsupported {
            "escape" => req.no_escape = false,
            "gpu" => {
                req.resources.gpu_memory_mib.insert("GPU-fixture".into(), 1);
            }
            _ => unreachable!(),
        }
        let journal = Journal::new();
        assert!(run(&req, &options(), &journal, &mut Backend::new()).is_err());
        assert!(journal.records.borrow().is_empty());
        assert!(!temp.path().join("marker").exists());
    }
}

/// On Linux, where descendants join the verified family, the rootless launch accepts
/// multi-process work whatever `single_process` says; elsewhere the single-process or
/// bounded SDK-children contract stays required (FR-084).
#[test]
fn rootless_multi_process_work_needs_tracked_descendants() {
    use cedegrid::rootless::RootlessBackend;
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.single_process = false;
    req.managed_child_limit = 0;
    assert_eq!(
        RootlessBackend::new(0).prepare(&req).is_ok(),
        cfg!(target_os = "linux")
    );
    let journal = Journal::new();
    let result = run(&req, &options(), &journal, &mut Backend::new());
    if cfg!(target_os = "linux") {
        result.unwrap();
    } else {
        assert!(result.is_err());
        assert!(journal.records.borrow().is_empty());
    }
    // SDK children still need a multi-process request with a bound of 1 to 8.
    req.single_process = true;
    req.managed_child_limit = 2;
    assert!(RootlessBackend::new(0).prepare(&req).is_err());
    req.single_process = false;
    req.managed_child_limit = 9;
    assert!(RootlessBackend::new(0).prepare(&req).is_err());
}

/// A process the run forks without SDK mediation joins the verified family on Linux and is
/// ended with the run; where descendants are not tracked it is outside the verified set, so
/// termination never reaches it (FR-083, FR-087, Principle I).
#[test]
fn termination_reaches_a_forked_descendant_only_where_it_is_tracked() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > forked; trap '' TERM; while :; do :; done"
            .into(),
    ];
    let mut opts = options();
    opts.lease_ms = 500;
    let outcome = run(&req, &opts, &Journal::new(), &mut Backend::new()).unwrap();
    assert!(outcome.yielded);
    assert_eq!(outcome.termination_signal, Some(libc::SIGKILL));
    let forked: libc::pid_t = fs::read_to_string(temp.path().join("forked"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal zero only probes whether the forked process still exists.
    let survived = unsafe { libc::kill(forked, 0) } == 0;
    if survived {
        // SAFETY: test cleanup of the process this test's run forked moments ago.
        unsafe { libc::kill(forked, libc::SIGKILL) };
    }
    assert_eq!(survived, !cfg!(target_os = "linux"));
    assert_eq!(outcome.members_ended, u64::from(cfg!(target_os = "linux")));
}

#[test]
fn opportunistic_fixed_lease_terminates_owned_process_only() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        "trap '' TERM; while :; do :; done".into(),
    ];
    // The unrelated same-user child is deliberately outside manager ownership.
    let mut unrelated = Command::new("/bin/sleep").arg("5").spawn().unwrap();
    let result = run(&req, &options(), &Journal::new(), &mut Backend::new());
    let unrelated_survived = unrelated.try_wait().unwrap().is_none();
    if unrelated_survived {
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }
    let outcome = result.unwrap();
    assert!(outcome.yielded);
    assert_eq!(outcome.termination_signal, Some(libc::SIGKILL));
    assert!(
        outcome.termination_started_ms.unwrap() >= options().lease_ms + options().drain_timeout_ms
    );
    assert!(
        outcome.process_exit_ms
            >= options().lease_ms + options().drain_timeout_ms + options().term_grace_ms
    );
    assert!(unrelated_survived);
}

#[test]
fn cooperative_drain_file_allows_exit_before_term() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        "while [ ! -f \"$CEDEGRID_DRAIN_FILE\" ]; do :; done".into(),
    ];
    let opts = SupervisorOptions {
        drain_timeout_ms: 200,
        ..options()
    };
    let outcome = run(&req, &opts, &Journal::new(), &mut Backend::new()).unwrap();
    assert!(outcome.yielded);
    assert_eq!(outcome.exit_code, Some(0));
    assert!(outcome.termination_started_ms.is_none());
}

#[test]
fn gate_eof_before_authorization_never_executes_workload() {
    let temp = TempDir::new().unwrap();
    let req = request(temp.path());
    let mut gate = Command::new(env!("CARGO_BIN_EXE_cedegrid"))
        .arg("__worker-gate")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = gate.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        serde_json::json!({ "request": req, "generation": 7,
        "setup": {}, "drain_file": temp.path().join("drain") })
    )
    .unwrap();
    let mut identity = String::new();
    BufReader::new(gate.stdout.take().unwrap())
        .read_line(&mut identity)
        .unwrap();
    let id: ProcessIdentity = serde_json::from_str(&identity).unwrap();
    assert_eq!(id.pid, gate.id());
    drop(input); // exact pipe behavior when the supervisor exits before EXEC
    assert!(!gate.wait().unwrap().success());
    assert!(!temp.path().join("marker").exists());
}

/// Runs only in a helper process selected by supervisor_loss_before_authorization.
#[test]
fn supervisor_loss_fixture() {
    let Some(dir) = std::env::var_os("CEDEGRID_TEST_SUPERVISOR_LOSS_DIR") else {
        return;
    };
    let path = PathBuf::from(dir);
    let mut journal = Journal::new();
    journal.ready = Some(path.join("ready"));
    if std::env::var("CEDEGRID_TEST_PAUSE_PHASE").as_deref() == Ok("authorized") {
        journal.pause_phase = ExecutionPhase::Authorized;
    }
    let _ = run(&request(&path), &options(), &journal, &mut Backend::new());
}

#[test]
fn supervisor_loss_before_authorization_closes_gate_without_running_user_code() {
    for pause_phase in ["prepared", "authorized"] {
        let temp = TempDir::new().unwrap();
        let mut supervisor = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "supervisor_loss_fixture", "--nocapture"])
            .env("CEDEGRID_TEST_SUPERVISOR_LOSS_DIR", temp.path())
            .env("CEDEGRID_TEST_PAUSE_PHASE", pause_phase)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !temp.path().join("ready").exists() {
            if supervisor.try_wait().unwrap().is_some() {
                panic!("fixture exited before gate preparation");
            }
            if Instant::now() > deadline {
                let _ = supervisor.kill();
                let _ = supervisor.wait();
                panic!("fixture did not prepare its child");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!temp.path().join("marker").exists());
        supervisor.kill().unwrap();
        supervisor.wait().unwrap();
        // EOF is consumed by the orphaned trusted gate. Never signal its numeric PID.
        std::thread::sleep(Duration::from_millis(100));
        assert!(!temp.path().join("marker").exists());
    }
}

#[test]
fn malformed_identity_and_unresponsive_gate_fail_closed() {
    use std::os::unix::fs::PermissionsExt;
    for body in [
        "#!/bin/sh\nread -r request\nprintf '%s\\n' '{\"pid\":1,\"boot_id\":\"fake\",\"start_time\":1,\"assignment_id\":\"assignment\",\"generation\":7}'\nread -r ignored\n",
        "#!/bin/sh\nread -r request\nwhile :; do :; done\n",
    ] {
        let temp = TempDir::new().unwrap();
        let executable = temp.path().join("gate-fixture");
        fs::write(&executable, body).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let req = request(temp.path());
        let journal = Journal::new();
        let mut backend = Backend::new();
        let opts = SupervisorOptions {
            prepare_timeout_ms: 100,
            ..options()
        };
        assert!(
            supervision::supervise(
                &req,
                &req.resources,
                &opts,
                &journal,
                &mut backend,
                &executable
            )
            .is_err()
        );
        assert!(!backend.verified);
        assert_eq!(journal.last().phase, ExecutionPhase::Released);
        assert!(!temp.path().join("marker").exists());
    }
}

#[test]
fn incompatible_reaping_policy_fixture() {
    if std::env::var_os("CEDEGRID_TEST_IGNORE_SIGCHLD").is_none() {
        return;
    }
    // This exact test runs alone in a disposable helper process. Never alter
    // the parent test runner's process-wide reaping policy.
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_IGN);
    }
    let temp = TempDir::new().unwrap();
    let journal = Journal::new();
    let error = run(
        &request(temp.path()),
        &options(),
        &journal,
        &mut Backend::new(),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("SIGCHLD"));
    assert!(journal.records.borrow().is_empty());
}

#[test]
fn inherited_auto_reaping_is_rejected_before_reservation() {
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "incompatible_reaping_policy_fixture"])
        .env("CEDEGRID_TEST_IGNORE_SIGCHLD", "1")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[test]
fn required_nice_has_one_verified_application_record_before_launch() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    req.required_controls = vec!["cpu.nice".into()];
    let journal = Journal::new();
    let outcome = run(
        &req,
        &SupervisorOptions {
            lease_ms: 1_000,
            ..options()
        },
        &journal,
        &mut Backend::new(),
    )
    .unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    let records = journal.records.borrow();
    let prepared = records
        .iter()
        .find(|r| r.phase == ExecutionPhase::Prepared)
        .unwrap();
    let nice: Vec<_> = prepared
        .evidence
        .iter()
        .filter(|e| e.control == "cpu.nice")
        .collect();
    assert_eq!(nice.len(), 1);
    assert!(nice[0].applied && !nice[0].fallback);
    assert_eq!(nice[0].effective.as_deref(), Some("10"));
}

/// Work launched outside Yield First keeps the default priority: no nice is applied, so
/// none is recorded (FR-011).
/// The worker gate restores the soft descriptor limit the agent started with before the
/// user's command runs (FR-077).
#[test]
fn the_gate_restores_the_original_descriptor_limit() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.argv = vec!["/bin/sh".into(), "-c".into(), "ulimit -n > nofile".into()];
    let journal = Journal::new();
    let outcome = run(
        &req,
        &SupervisorOptions {
            lease_ms: 1_000,
            nofile_soft: Some(100),
            ..options()
        },
        &journal,
        &mut Backend::new(),
    )
    .unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(
        fs::read_to_string(temp.path().join("nofile"))
            .unwrap()
            .trim(),
        "100"
    );
}

#[test]
fn a_task_outside_yield_first_launches_without_a_nice() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    let journal = Journal::new();
    let outcome = run(
        &req,
        &SupervisorOptions {
            nice: 0,
            lease_ms: 1_000,
            ..options()
        },
        &journal,
        &mut Backend::new(),
    )
    .unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    let records = journal.records.borrow();
    let prepared = records
        .iter()
        .find(|r| r.phase == ExecutionPhase::Prepared)
        .unwrap();
    assert!(
        prepared.evidence.iter().all(|e| e.control != "cpu.nice"),
        "{:?}",
        prepared.evidence
    );
}

#[test]
fn external_authorization_refusal_never_runs_user_code() {
    struct Refuse;
    impl supervision::SupervisorControl for Refuse {
        fn prepared(&mut self, _: &ExecutionRecord) -> Result<()> {
            bail!("authenticated grant unavailable")
        }
    }
    let dir = TempDir::new().unwrap();
    let marker = dir.path().join("must-not-execute");
    let mut req = request(dir.path());
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!("touch '{}'", marker.display()),
    ];
    let journal = Journal::new();
    let mut backend = Backend::new();
    assert!(
        supervision::supervise_controlled(
            &req,
            &req.resources,
            &SupervisorOptions::default(),
            &journal,
            &mut backend,
            Path::new(env!("CARGO_BIN_EXE_cedegrid")),
            &mut Refuse
        )
        .is_err()
    );
    assert!(!marker.exists());
    assert_eq!(journal.last().phase, ExecutionPhase::Released);
}

#[test]
fn explicit_cpu_affinity_is_verified_or_refused_before_execution() {
    let dir = TempDir::new().unwrap();
    let mut request = request(dir.path());
    let journal = Journal::new();
    let mut backend = Backend::new();
    #[cfg(target_os = "linux")]
    let cpus = {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let ids = cedegrid::kernel::parse_cpu_list(
            status
                .lines()
                .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
                .unwrap()
                .trim(),
        )
        .unwrap();
        vec![ids[0]]
    };
    #[cfg(not(target_os = "linux"))]
    let cpus = vec![0u32];
    request.env.insert(
        "CEDEGRID_CPU_AFFINITY".into(),
        serde_json::to_string(&cpus).unwrap(),
    );
    request.required_controls.push("cpu.affinity".into());
    let result = run(&request, &options(), &journal, &mut backend);
    #[cfg(target_os = "linux")]
    {
        let outcome = result.unwrap();
        assert_eq!(outcome.exit_code, Some(0));
        assert!(
            outcome
                .record
                .evidence
                .iter()
                .any(|e| e.control == "cpu.affinity" && e.applied && !e.fallback)
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert!(result.is_err());
        assert!(!dir.path().join("marker").exists());
        assert_eq!(journal.last().phase, ExecutionPhase::Released);
    }
}

/// A placed task starts on its one CPU of the scope and is back on the whole scope after the
/// release, with the placement in its evidence (006 FR-007b).
#[cfg(target_os = "linux")]
#[test]
fn a_placed_task_starts_on_its_cpu_and_goes_back_on_the_scope() {
    let dir = TempDir::new().unwrap();
    let mut request = request(dir.path());
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let allowed = cedegrid::kernel::parse_cpu_list(
        status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    if allowed.len() < 2 {
        eprintln!("skipped: needs two CPUs");
        return;
    }
    let scope = allowed[..2].to_vec();
    let python = std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    request.argv = vec![
        python,
        "-c".into(),
        "import os, time\n\
         open('first', 'w').write(str(sorted(os.sched_getaffinity(0))))\n\
         time.sleep(1.5)\n\
         open('later', 'w').write(str(sorted(os.sched_getaffinity(0))))"
            .into(),
    ];
    request.env.insert(
        "CEDEGRID_CPU_AFFINITY".into(),
        serde_json::to_string(&scope).unwrap(),
    );
    let options = SupervisorOptions {
        cpu_placement: Some(scope[1]),
        ..options()
    };
    let journal = Journal::new();
    let outcome = run(&request, &options, &journal, &mut Backend::new()).unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(
        fs::read_to_string(dir.path().join("first")).unwrap(),
        format!("[{}]", scope[1])
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("later")).unwrap(),
        format!("[{}, {}]", scope[0], scope[1])
    );
    assert!(
        outcome
            .record
            .evidence
            .iter()
            .any(|e| e.control == "cpu.placement"
                && e.effective.as_deref() == Some(scope[1].to_string().as_str()))
    );
}

/// A run started in the idle scheduling class has it from its first instruction, and so does
/// every process it forks, with the class in its evidence. Without the option the run keeps the
/// class it inherits (003 FR-046, research R6).
#[cfg(target_os = "linux")]
#[test]
fn a_run_started_in_the_idle_class_has_it_in_every_process() {
    // The PID and scheduling policy of a `/proc/<pid>/stat` line: fields 1 and 41, where the
    // fields after the parenthesized command name start at field 3.
    fn pid_and_policy(stat: &str) -> (u32, i32) {
        let (pid, rest) = stat.split_once(' ').unwrap();
        let fields: Vec<&str> = rest[rest.rfind(')').unwrap() + 1..]
            .split_whitespace()
            .collect();
        (pid.parse().unwrap(), fields[41 - 3].parse().unwrap())
    }
    // SAFETY: reads this test process's own policy.
    let inherited = unsafe { libc::sched_getscheduler(0) };
    assert!(inherited >= 0);
    // A process outside the run, which must keep its class.
    let mut outside = Command::new("sleep").arg("30").spawn().unwrap();
    for sched_idle in [true, false] {
        let dir = TempDir::new().unwrap();
        let mut request = request(dir.path());
        // The leader reads its own line; a child and a grandchild read theirs. The trailing
        // commands keep the shells from replacing themselves with their last command.
        request.argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat /proc/$$/stat > leader; cat /proc/self/stat > child; \
             sh -c 'cat /proc/self/stat > grandchild; true'; true"
                .into(),
        ];
        let options = SupervisorOptions {
            sched_idle,
            ..options()
        };
        let journal = Journal::new();
        let outcome = run(&request, &options, &journal, &mut Backend::new()).unwrap();
        assert_eq!(outcome.exit_code, Some(0));
        let expected = if sched_idle {
            libc::SCHED_IDLE
        } else {
            inherited
        };
        let read = |name: &str| pid_and_policy(&fs::read_to_string(dir.path().join(name)).unwrap());
        let (leader, policy) = read("leader");
        assert_eq!(policy, expected, "leader, sched_idle {sched_idle}");
        for name in ["child", "grandchild"] {
            let (pid, policy) = read(name);
            assert_ne!(pid, leader, "{name} is a process of its own");
            assert_eq!(policy, expected, "{name}, sched_idle {sched_idle}");
        }
        let evidence: Vec<&ControlEvidence> = outcome
            .record
            .evidence
            .iter()
            .filter(|e| e.control == "cpu.sched_idle")
            .collect();
        if sched_idle {
            assert_eq!(evidence.len(), 1, "{evidence:?}");
            assert!(evidence[0].applied && !evidence[0].fallback);
            assert_eq!(evidence[0].effective.as_deref(), Some("SCHED_IDLE"));
        } else {
            assert!(evidence.is_empty(), "{evidence:?}");
        }
        // Only the run's own tree changed: not the supervisor, here this test, nor another
        // process.
        // SAFETY: reads this test process's own policy.
        assert_eq!(unsafe { libc::sched_getscheduler(0) }, inherited);
        let stat = fs::read_to_string(format!("/proc/{}/stat", outside.id())).unwrap();
        assert_eq!(pid_and_policy(&stat).1, inherited);
    }
    outside.kill().unwrap();
    outside.wait().unwrap();
}

fn run_controlled(
    request: &LaunchRequest,
    options: &SupervisorOptions,
    journal: &Journal,
    backend: &mut Backend,
    control: &mut dyn supervision::SupervisorControl,
) -> Result<supervision::ExecutionOutcome> {
    supervision::supervise_controlled(
        request,
        &Resources {
            cpu_millicores: 1_000,
            ram_mib: 1_000,
            ..Default::default()
        },
        options,
        journal,
        backend,
        Path::new(env!("CARGO_BIN_EXE_cedegrid")),
        control,
    )
}

fn short_marker_job(dir: &Path) -> Vec<String> {
    let _ = dir;
    vec![
        "/bin/sh".into(),
        "-c".into(),
        "sleep 0.3; printf done > marker".into(),
    ]
}

#[test]
fn a_control_channel_error_after_exec_holds_the_step() {
    struct Broken;
    impl supervision::SupervisorControl for Broken {
        fn poll(&mut self) -> Result<Vec<supervision::SupervisorCommand>> {
            bail!("injected control channel failure")
        }
    }
    for class in [AllocationClass::Guaranteed, AllocationClass::Opportunistic] {
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.class = class;
        req.argv = short_marker_job(temp.path());
        // The lease outlives the job, so only the control error could stop it.
        let opts = SupervisorOptions {
            lease_ms: 10_000,
            ..options()
        };
        let outcome = run_controlled(
            &req,
            &opts,
            &Journal::new(),
            &mut Backend::new(),
            &mut Broken,
        )
        .unwrap();
        assert_eq!(outcome.exit_code, Some(0), "{class:?}");
        assert!(!outcome.yielded && outcome.termination_signal.is_none());
        assert!(temp.path().join("marker").exists());
    }
}

#[test]
fn a_rejected_journal_transition_is_retried_and_never_kills_guaranteed_work() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.argv = short_marker_job(temp.path());
    let journal = Journal {
        fail: Some(ExecutionPhase::Running),
        ..Journal::new()
    };
    let outcome = run(&req, &options(), &journal, &mut Backend::new()).unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    assert!(!outcome.yielded && outcome.termination_signal.is_none());
    assert!(temp.path().join("marker").exists());
    assert_eq!(journal.last().phase, ExecutionPhase::Released);
    assert!(
        !journal
            .records
            .borrow()
            .iter()
            .any(|r| r.phase == ExecutionPhase::Running)
    );
}

#[test]
fn opportunistic_work_with_a_failing_journal_goes_through_drain_term_and_kill() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        "trap '' TERM; while :; do :; done".into(),
    ];
    let journal = Journal {
        fail: Some(ExecutionPhase::Running),
        ..Journal::new()
    };
    let opts = SupervisorOptions {
        lease_ms: 10_000,
        drain_timeout_ms: 50,
        term_grace_ms: 50,
        ..options()
    };
    let outcome = run(&req, &opts, &journal, &mut Backend::new()).unwrap();
    assert!(outcome.yielded);
    assert_eq!(outcome.termination_signal, Some(libc::SIGKILL));
    let drain = outcome.drain_started_ms.unwrap();
    let term = outcome.termination_started_ms.unwrap();
    assert!(term >= drain + opts.drain_timeout_ms, "{outcome:?}");
    assert!(
        outcome.process_exit_ms >= term + opts.term_grace_ms,
        "{outcome:?}"
    );
    assert_eq!(journal.last().phase, ExecutionPhase::Released);
}

/// Drains once the worker has written its drain file's path to `drain-path`.
struct DrainWhenReady(PathBuf, bool);
impl supervision::SupervisorControl for DrainWhenReady {
    fn poll(&mut self) -> Result<Vec<supervision::SupervisorCommand>> {
        if !self.1 && self.0.exists() {
            self.1 = true;
            return Ok(vec![supervision::SupervisorCommand::Drain]);
        }
        Ok(vec![])
    }
}

/// A worker that writes its drain file's path, ignores TERM and runs until it is killed.
fn drain_path_worker() -> Vec<String> {
    vec![
        "/bin/sh".into(),
        "-c".into(),
        "printf %s \"$CEDEGRID_DRAIN_FILE\" > drain-path.tmp; mv drain-path.tmp drain-path; \
         trap '' TERM; while :; do sleep 0.05; done"
            .into(),
    ]
}

/// A drain's notice is written before its Draining record is asked: the journal, when first
/// asked for Draining, finds the drain file there (FR-012, R84).
#[test]
fn the_drain_notice_is_written_before_the_draining_record() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.argv = drain_path_worker();
    let journal = Journal {
        notice_seen: Some((temp.path().join("drain-path"), std::cell::Cell::new(None))),
        ..Journal::new()
    };
    let opts = SupervisorOptions {
        lease_ms: 60_000,
        drain_timeout_ms: 200,
        term_grace_ms: 200,
        ..options()
    };
    let mut control = DrainWhenReady(temp.path().join("drain-path"), false);
    let outcome = run_controlled(&req, &opts, &journal, &mut Backend::new(), &mut control).unwrap();
    assert!(outcome.yielded, "{outcome:?}");
    assert_eq!(
        journal.notice_seen.as_ref().unwrap().1.get(),
        Some(true),
        "Draining was asked before the drain notice was written"
    );
}

/// The critical terminate step's TERM is sent before either record is asked: the journal, when
/// first asked for the step's record or for Draining, sees the worker's `termed` (FR-063, R84).
#[test]
fn the_critical_term_is_sent_before_the_step_and_drain_records() {
    struct TerminateWhenReady(PathBuf, bool);
    impl supervision::SupervisorControl for TerminateWhenReady {
        fn poll(&mut self) -> Result<Vec<supervision::SupervisorCommand>> {
            use cedegrid::contention::{ResourceKey, StepRequest, YieldCause, YieldStep};
            if !self.1 && self.0.exists() {
                self.1 = true;
                return Ok(vec![supervision::SupervisorCommand::Adjust {
                    sequence: 1,
                    resources: BTreeMap::from([(
                        ResourceKey::Ram,
                        StepRequest {
                            step: YieldStep::Terminate,
                            target: None,
                            cause: YieldCause::FloorBreach,
                            deadline_ms: None,
                        },
                    )]),
                }]);
            }
            Ok(vec![])
        }
    }
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        "trap 'touch termed' TERM; touch ready; while :; do sleep 0.05; done".into(),
    ];
    let journal = Journal {
        term_seen: Some((temp.path().join("termed"), std::cell::Cell::new(None))),
        ..Journal::new()
    };
    let opts = SupervisorOptions {
        lease_ms: 60_000,
        drain_timeout_ms: 3_000,
        term_grace_ms: 500,
        ..options()
    };
    let mut control = TerminateWhenReady(temp.path().join("ready"), false);
    let outcome = run_controlled(&req, &opts, &journal, &mut Backend::new(), &mut control).unwrap();
    assert!(outcome.yielded, "{outcome:?}");
    assert_eq!(
        journal.term_seen.as_ref().unwrap().1.get(),
        Some(true),
        "a record was asked before the critical TERM"
    );
}

/// A RAM cap's contention record refused for the lock drains Opportunistic work even after the
/// stretch was already reported for an adjust's record, which asks no drain (R84).
#[test]
fn a_ram_cap_record_refused_after_the_stretch_was_reported_still_drains() {
    use cedegrid::contention::{ResourceKey, StepRequest, YieldCause, YieldStep};
    struct Steps {
        started: Instant,
        first_refused: std::rc::Rc<std::cell::Cell<Option<Instant>>>,
        sent: bool,
        flipped: Option<Instant>,
        code: std::rc::Rc<std::cell::Cell<Option<&'static str>>>,
    }
    impl supervision::SupervisorControl for Steps {
        fn poll(&mut self) -> Result<Vec<supervision::SupervisorCommand>> {
            if !self.sent {
                self.sent = true;
                return Ok(vec![supervision::SupervisorCommand::Adjust {
                    sequence: 1,
                    resources: BTreeMap::from([(
                        ResourceKey::Cpu,
                        StepRequest {
                            step: YieldStep::Cap,
                            target: Some(500),
                            cause: YieldCause::ExternalGrowth,
                            deadline_ms: None,
                        },
                    )]),
                }]);
            }
            // Past the patience the stretch is reported for the adjust's record; then the RAM
            // cap's code changes and its record is owed too.
            if self.flipped.is_none()
                && self
                    .first_refused
                    .get()
                    .is_some_and(|at| at.elapsed() > Duration::from_secs(21))
            {
                self.flipped = Some(Instant::now());
                self.code.set(Some("ram_cap_ineffective"));
            }
            Ok(vec![])
        }
    }
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        "trap 'exit 0' TERM; i=0; while [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done".into(),
    ];
    let journal = Journal {
        busy_contention: true,
        ..Journal::new()
    };
    let code = std::rc::Rc::new(std::cell::Cell::new(None));
    let mut backend = Backend::new();
    backend.ram_code = Some(code.clone());
    let opts = SupervisorOptions {
        lease_ms: 120_000,
        drain_timeout_ms: 200,
        term_grace_ms: 200,
        ..options()
    };
    let mut control = Steps {
        started: Instant::now(),
        first_refused: journal.first_refused.clone(),
        sent: false,
        flipped: None,
        code,
    };
    let outcome = run_controlled(&req, &opts, &journal, &mut backend, &mut control).unwrap();
    let flipped = control.flipped.expect("the RAM cap's code never changed");

    assert!(
        outcome.yielded,
        "the RAM cap's refused record drained nothing: {outcome:?}"
    );
    // The drain came after the flip, so from the RAM cap's record, not the adjust's report.
    let first = control.first_refused.get().unwrap();
    let drain = Duration::from_millis(outcome.drain_started_ms.unwrap());
    let supervisor_to_first = first.duration_since(control.started);
    assert!(
        drain + Duration::from_secs(2) > flipped.duration_since(control.started),
        "drained at {drain:?}, before the RAM cap's code changed"
    );
    assert!(supervisor_to_first < Duration::from_secs(5));
}

/// A Draining record refused for the lock more often than the old four tries is tried again on
/// later passes and lands while the worker still runs (R84).
#[test]
fn a_draining_record_refused_for_the_lock_lands_on_a_later_pass() {
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.argv = drain_path_worker();
    let journal = Journal {
        busy: Some((ExecutionPhase::Draining, std::cell::Cell::new(6))),
        ..Journal::new()
    };
    let opts = SupervisorOptions {
        lease_ms: 60_000,
        drain_timeout_ms: 3_000,
        term_grace_ms: 1_000,
        ..options()
    };
    let mut control = DrainWhenReady(temp.path().join("drain-path"), false);
    let outcome = run_controlled(&req, &opts, &journal, &mut Backend::new(), &mut control).unwrap();
    assert!(outcome.yielded, "{outcome:?}");
    let phases: Vec<_> = journal
        .records
        .borrow()
        .iter()
        .map(|r| r.phase.clone())
        .collect();
    assert!(
        phases.contains(&ExecutionPhase::Draining),
        "Draining never landed: {phases:?}"
    );
    assert_eq!(journal.busy.as_ref().unwrap().1.get(), 0);
}

#[test]
fn kill_waits_a_minimum_term_grace_after_the_first_sigterm_actually_sent() {
    struct Stalled(u32);
    impl supervision::SupervisorControl for Stalled {
        fn poll(&mut self) -> Result<Vec<supervision::SupervisorCommand>> {
            self.0 += 1;
            match self.0 {
                1 => Ok(vec![supervision::SupervisorCommand::Drain]),
                // The loop stalls past both the drain and TERM deadlines.
                2 => {
                    std::thread::sleep(Duration::from_millis(400));
                    Ok(vec![])
                }
                _ => Ok(vec![]),
            }
        }
    }
    let temp = TempDir::new().unwrap();
    let mut req = request(temp.path());
    req.class = AllocationClass::Opportunistic;
    req.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        "trap '' TERM; while :; do :; done".into(),
    ];
    let opts = SupervisorOptions {
        lease_ms: 10_000,
        drain_timeout_ms: 20,
        term_grace_ms: 100,
        ..options()
    };
    let outcome = run_controlled(
        &req,
        &opts,
        &Journal::new(),
        &mut Backend::new(),
        &mut Stalled(0),
    )
    .unwrap();
    assert_eq!(outcome.termination_signal, Some(libc::SIGKILL));
    let anchor = outcome.termination_deadline_ms.unwrap();
    let sent = outcome.termination_started_ms.unwrap();
    // Both are recorded: the deadline anchor and the late actual send.
    assert!(sent >= anchor + 300, "{outcome:?}");
    assert!(
        outcome.process_exit_ms >= sent + opts.term_grace_ms,
        "{outcome:?}"
    );
}

mod actuation {
    use super::*;
    use cedegrid::contention::{ResourceKey, StepRequest, YieldCause, YieldStep};
    use std::collections::VecDeque;
    use supervision::{SupervisorCommand, SupervisorReport};

    fn python() -> String {
        std::env::var("CEDEGRID_TEST_PYTHON").unwrap_or_else(|_| "python3".into())
    }

    /// A single-process worker that bumps a counter file until a `stop` file
    /// appears, so time spent paused does not end it. Writes are atomic renames.
    /// A worker that counts its iterations in `counter`; a busy one also writes its own CPU
    /// time in `cpu`, in microseconds. Rates compare by CPU time: the loop's speed changes with
    /// the core it runs on, while the CPU it gets shows a cap or a pause on any core.
    fn counter_worker(busy: bool) -> Vec<String> {
        let body = if busy {
            "import os, time\nend=time.monotonic()+60\ni=0\nwhile time.monotonic()<end:\n    i+=1\n    if i%20000==0:\n        open('counter.tmp','w').write(str(i))\n        os.replace('counter.tmp','counter')\n        open('cpu.tmp','w').write(str(int(time.process_time()*1e6)))\n        os.replace('cpu.tmp','cpu')\n        if os.path.exists('stop'): break\n"
        } else {
            "import os, time\nend=time.monotonic()+60\ni=0\nwhile time.monotonic()<end and not os.path.exists('stop'):\n    i+=1\n    open('counter.tmp','w').write(str(i))\n    os.replace('counter.tmp','counter')\n    time.sleep(0.02)\n"
        };
        vec![python(), "-c".into(), body.into()]
    }

    /// The same busy loop as the worker, outside CedeGrid, sampled in the same windows. On a
    /// shared runner both lose CPU to the same neighbours, so comparing the worker with it in each
    /// window measures what the supervisor did, not how busy the runner was at the time.
    struct Reference {
        child: std::process::Child,
        cpu: PathBuf,
    }
    impl Reference {
        fn start(dir: &Path) -> Self {
            fs::create_dir_all(dir).unwrap();
            let argv = counter_worker(true);
            let child = Command::new(&argv[0])
                .args(&argv[1..])
                .current_dir(dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Self {
                child,
                cpu: dir.join("cpu"),
            }
        }
    }
    impl Drop for Reference {
        fn drop(&mut self) {
            // Test cleanup of a child this test started; nothing else depends on it.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn read_counter(path: &Path) -> u64 {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    fn adjust(sequence: u64, step: YieldStep, target: Option<u64>) -> SupervisorCommand {
        SupervisorCommand::Adjust {
            sequence,
            resources: BTreeMap::from([(
                ResourceKey::Cpu,
                StepRequest {
                    step,
                    target,
                    cause: YieldCause::ExternalGrowth,
                    deadline_ms: None,
                },
            )]),
        }
    }

    /// What phases observe: elapsed time, every report and named counter samples.
    #[derive(Default)]
    struct Seen {
        now_ms: u64,
        reports: Vec<SupervisorReport>,
        adjusted_ms: BTreeMap<u64, u64>,
        marks: BTreeMap<&'static str, (u64, u64)>,
    }
    impl Seen {
        /// Reads a counter and keeps it, with the time, under `name`.
        fn record(&mut self, name: &'static str, path: &Path) -> u64 {
            let value = read_counter(path);
            self.marks.insert(name, (self.now_ms, value));
            value
        }
        fn mark(&self, name: &str) -> u64 {
            self.marks[name].1
        }
        fn since(&self, name: &str) -> u64 {
            self.now_ms - self.marks[name].0
        }
        fn adjusted(&self, sequence: u64) -> bool {
            self.adjusted_ms.contains_key(&sequence)
        }
        fn since_adjusted(&self, sequence: u64) -> u64 {
            self.now_ms - self.adjusted_ms[&sequence]
        }
        fn rate(&self, from: &str, to: &str) -> f64 {
            let ((t0, v0), (t1, v1)) = (self.marks[from], self.marks[to]);
            v1.saturating_sub(v0) as f64 / t1.saturating_sub(t0).max(1) as f64
        }
    }

    /// Polled until it returns the commands to send; then the next phase starts.
    type Phase = Box<dyn FnMut(&mut Seen) -> Option<Vec<SupervisorCommand>>>;

    fn wait(mut until: impl FnMut(&mut Seen) -> bool + 'static) -> Phase {
        Box::new(move |seen| until(seen).then(Vec::new))
    }

    fn send(command: SupervisorCommand) -> Phase {
        let mut command = Some(command);
        Box::new(move |_| command.take().map(|command| vec![command]))
    }

    fn running(path: &Path) -> Phase {
        let path = path.to_path_buf();
        wait(move |_| read_counter(&path) > 0)
    }

    fn record(counters: &[(&'static str, &Path)]) -> Phase {
        let counters: Vec<_> = counters
            .iter()
            .map(|(name, path)| (*name, path.to_path_buf()))
            .collect();
        wait(move |seen| {
            for (name, path) in &counters {
                seen.record(name, path);
            }
            true
        })
    }

    /// Waits until the counter is `by` past the `from` mark and keeps it as `name`.
    fn advances(name: &'static str, path: &Path, from: &'static str, by: u64) -> Phase {
        let path = path.to_path_buf();
        wait(move |seen| seen.record(name, &path) >= seen.mark(from) + by)
    }

    /// Waits `ms` past the `from` mark and keeps the counter as `name`.
    fn after(name: &'static str, path: &Path, from: &'static str, ms: u64) -> Phase {
        let path = path.to_path_buf();
        wait(move |seen| seen.since(from) >= ms && seen.record(name, &path) > 0)
    }

    /// Like `after`, for several counters kept at the same instant.
    fn after_all(counters: &[(&'static str, &Path)], from: &'static str, ms: u64) -> Phase {
        let counters: Vec<_> = counters
            .iter()
            .map(|(name, path)| (*name, path.to_path_buf()))
            .collect();
        wait(move |seen| {
            if seen.since(from) < ms {
                return false;
            }
            // Every counter is read at this instant before any is judged.
            let values: Vec<u64> = counters
                .iter()
                .map(|(name, path)| seen.record(name, path))
                .collect();
            values.iter().all(|value| *value > 0)
        })
    }

    /// Waits until the counter has not changed for `quiet_ms`.
    fn settled(path: &Path, quiet_ms: u64) -> Phase {
        let path = path.to_path_buf();
        let mut last: Option<(u64, u64)> = None;
        wait(move |seen| {
            let value = read_counter(&path);
            match last {
                Some((previous, since)) if previous == value => seen.now_ms - since >= quiet_ms,
                _ => {
                    last = Some((value, seen.now_ms));
                    false
                }
            }
        })
    }

    const PHASE_DEADLINE_MS: u64 = 20_000;

    /// Drives the supervisor through phases that wait for observed conditions,
    /// each within `PHASE_DEADLINE_MS`. When the phases end or one times out, it
    /// resumes the worker and creates the `stop` file that ends it.
    struct Script {
        started: Instant,
        phase_started_ms: u64,
        phases: VecDeque<Phase>,
        completed: usize,
        stop: PathBuf,
        stopped: bool,
        failure: Option<String>,
        seen: Seen,
    }
    impl Script {
        fn new(dir: &Path, phases: Vec<Phase>) -> Self {
            Self {
                started: Instant::now(),
                phase_started_ms: 0,
                phases: phases.into(),
                completed: 0,
                stop: dir.join("stop"),
                stopped: false,
                failure: None,
                seen: Seen::default(),
            }
        }

        fn finish(&mut self) -> Vec<SupervisorCommand> {
            self.stopped = true;
            if let Err(error) = fs::write(&self.stop, b"") {
                self.failure.get_or_insert(format!("stop file: {error}"));
            }
            vec![adjust(1_000_000, YieldStep::None, None)]
        }

        fn check(&self) {
            if let Some(failure) = &self.failure {
                panic!("{failure}");
            }
            assert!(
                self.phases.is_empty(),
                "the worker ended in phase {}: {:?}",
                self.completed,
                self.seen.reports
            );
        }
    }
    impl supervision::SupervisorControl for Script {
        fn poll(&mut self) -> Result<Vec<SupervisorCommand>> {
            self.seen.now_ms = self.started.elapsed().as_millis() as u64;
            if self.stopped {
                return Ok(vec![]);
            }
            let Some(phase) = self.phases.front_mut() else {
                return Ok(self.finish());
            };
            if let Some(commands) = phase(&mut self.seen) {
                self.phases.pop_front();
                self.completed += 1;
                self.phase_started_ms = self.seen.now_ms;
                return Ok(commands);
            }
            if self.seen.now_ms - self.phase_started_ms > PHASE_DEADLINE_MS {
                self.failure = Some(format!(
                    "phase {} timed out: {:?}",
                    self.completed, self.seen.reports
                ));
                return Ok(self.finish());
            }
            Ok(vec![])
        }
        fn report(&mut self, report: SupervisorReport) -> Result<()> {
            if let SupervisorReport::Adjusted { sequence, .. } = &report {
                let now = self.started.elapsed().as_millis() as u64;
                self.seen.adjusted_ms.insert(*sequence, now);
            }
            self.seen.reports.push(report);
            Ok(())
        }
    }

    /// OOM order by fault (FR-023): the launch value is the baseline and stays; an `oom`
    /// line raises the family to 1000, a child started later inherits it, and clearing it
    /// returns the family to the baseline, never below. The test process runs at 100, so
    /// the baseline is 100, not 0 or 1000.
    #[cfg(target_os = "linux")]
    #[test]
    fn oom_preference_raises_the_family_and_returns_to_the_launch_baseline() {
        let before = fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        fs::write("/proc/self/oom_score_adj", "100").unwrap();
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.class = AllocationClass::Opportunistic;
        let body = "import os, subprocess, time\nend=time.monotonic()+60\nwhile time.monotonic()<end and not os.path.exists('stop'):\n    adj=open('/proc/self/oom_score_adj').read().strip()\n    open('adj.tmp','w').write(adj)\n    os.replace('adj.tmp','adj')\n    if adj=='1000' and not os.path.exists('child'):\n        out=subprocess.run(['cat','/proc/self/oom_score_adj'],capture_output=True,text=True).stdout.strip()\n        open('child.tmp','w').write(out)\n        os.replace('child.tmp','child')\n    time.sleep(0.02)\n";
        req.argv = vec![python(), "-c".into(), body.into()];
        let adj = temp.path().join("adj");
        let child = temp.path().join("child");
        let reads = |path: &Path, value: &'static str| {
            let path = path.to_path_buf();
            wait(move |_| fs::read_to_string(&path).is_ok_and(|s| s.trim() == value))
        };
        let mut script = Script::new(
            temp.path(),
            vec![
                reads(&adj, "100"),
                send(SupervisorCommand::Oom { preferred: true }),
                reads(&adj, "1000"),
                reads(&child, "1000"),
                send(SupervisorCommand::Oom { preferred: false }),
                reads(&adj, "100"),
            ],
        );
        let journal = Journal::new();
        let outcome = run_controlled(
            &req,
            &long_lease(),
            &journal,
            &mut Backend::new(),
            &mut script,
        );
        fs::write("/proc/self/oom_score_adj", before.trim()).unwrap();
        let outcome = outcome.unwrap();
        script.check();
        assert_eq!(outcome.exit_code, Some(0));
        let records = journal.records.borrow();
        let prepared = records
            .iter()
            .find(|r| r.phase == ExecutionPhase::Prepared)
            .unwrap();
        let baseline = prepared
            .evidence
            .iter()
            .find(|e| e.control == "memory.oom_score_adj")
            .unwrap();
        assert_eq!(
            (baseline.requested.as_deref(), baseline.effective.as_deref()),
            (None, Some("100"))
        );
        let changes: Vec<(i32, i32)> = script
            .seen
            .reports
            .iter()
            .filter_map(|r| match r {
                SupervisorReport::Oom { changes, .. } => {
                    Some(changes.iter().map(|c| (c.from, c.to)).collect::<Vec<_>>())
                }
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(changes, [(100, 1000), (1000, 100)]);
    }

    /// The unprotected nice raise (006 FR-016): a `nice` line moves every thread of the run to
    /// the value, and clearing it returns them to the launch value. Lowering nice needs a granted
    /// `RLIMIT_NICE` (`--ulimit nice=40:40` in a container); without one the test has nothing to
    /// check and says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_nice_raise_moves_every_thread_and_returns_to_the_launch_value() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit writes into the struct passed.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NICE, &mut limit) }, 0);
        let cedegrid::actuation::Raise::Nice(raise) =
            cedegrid::actuation::Raise::on_host(false, false, Some(limit.rlim_cur))
        else {
            eprintln!("skipped: lowering nice needs an RLIMIT_NICE above 20");
            return;
        };
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.class = AllocationClass::Opportunistic;
        let body = "import os, threading, time\nend=time.monotonic()+60\ndef run(i):\n    while time.monotonic()<end and not os.path.exists('stop'):\n        v=os.getpriority(os.PRIO_PROCESS, 0)\n        open(f'n{i}.tmp','w').write(str(v))\n        os.replace(f'n{i}.tmp', f'n{i}')\n        time.sleep(0.02)\nts=[threading.Thread(target=run, args=(i,)) for i in (1, 2)]\nfor t in ts: t.start()\nrun(0)\nfor t in ts: t.join()\n";
        req.argv = vec![python(), "-c".into(), body.into()];
        let dir = temp.path().to_path_buf();
        // Every thread reports the same value, and it is the one wanted.
        let all = move |want: Box<dyn Fn(i32) -> bool>| {
            let dir = dir.clone();
            wait(move |_| {
                let values: Vec<Option<i32>> = (0..3)
                    .map(|i| {
                        fs::read_to_string(dir.join(format!("n{i}")))
                            .ok()
                            .and_then(|s| s.trim().parse().ok())
                    })
                    .collect();
                values.iter().all(Option::is_some)
                    && values.windows(2).all(|w| w[0] == w[1])
                    && values[0].is_some_and(&want)
            })
        };
        let mut script = Script::new(
            temp.path(),
            vec![
                all(Box::new(move |v| v > raise)),
                send(SupervisorCommand::Nice { value: Some(raise) }),
                all(Box::new(move |v| v == raise)),
                send(SupervisorCommand::Nice { value: None }),
                // Back at the launch value, above the raise.
                all(Box::new(move |v| v > raise)),
            ],
        );
        let journal = Journal::new();
        let outcome = run_controlled(
            &req,
            &long_lease(),
            &journal,
            &mut Backend::new(),
            &mut script,
        )
        .unwrap();
        script.check();
        assert_eq!(outcome.exit_code, Some(0));
    }

    /// The affinity lever (003 FR-043, research R4): a `cores` line holds every thread of the
    /// run on those CPUs, a thread that set its own mask keeps it, and a wider grant moves the
    /// threads back. Needs at least two CPUs; with one the test has nothing to check.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_core_lever_holds_every_thread_and_leaves_the_runs_own_masks() {
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: reads this process's mask into a set of the size given.
        assert_eq!(
            unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set) },
            0
        );
        let scope: Vec<u32> = (0..libc::CPU_SETSIZE as usize)
            // SAFETY: the index is within the set's size.
            .filter(|id| unsafe { libc::CPU_ISSET(*id, &set) })
            .map(|id| id as u32)
            .collect();
        if scope.len() < 2 {
            eprintln!("skipped: the lever needs at least two CPUs");
            return;
        }
        let (first, last) = (scope[0], scope[scope.len() - 1]);
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.class = AllocationClass::Opportunistic;
        // Threads 0 and 1 keep the mask they get; thread 2 sets its own first.
        let body = "import os, sys, threading, time\nend=time.monotonic()+60\ndef run(i, own=None):\n    if own is not None: os.sched_setaffinity(0, own)\n    while time.monotonic()<end and not os.path.exists('stop'):\n        v=','.join(map(str, sorted(os.sched_getaffinity(0))))\n        open(f'a{i}.tmp','w').write(v)\n        os.replace(f'a{i}.tmp', f'a{i}')\n        time.sleep(0.02)\nts=[threading.Thread(target=run, args=(1,)), threading.Thread(target=run, args=(2, {int(sys.argv[1])}))]\nfor t in ts: t.start()\nrun(0)\nfor t in ts: t.join()\n";
        req.argv = vec![python(), "-c".into(), body.into(), last.to_string()];
        let dir = temp.path().to_path_buf();
        let list = |cpus: &[u32]| {
            cpus.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        // Each thread reports the mask wanted for it.
        let masks = move |want: [String; 3]| {
            let dir = dir.clone();
            wait(move |_| {
                (0..3).all(|i| {
                    fs::read_to_string(dir.join(format!("a{i}")))
                        .ok()
                        .as_deref()
                        == Some(want[i].as_str())
                })
            })
        };
        let all = list(&scope);
        let own = last.to_string();
        let mut script = Script::new(
            temp.path(),
            vec![
                masks([all.clone(), all.clone(), own.clone()]),
                send(SupervisorCommand::Cores { cpus: vec![first] }),
                masks([first.to_string(), first.to_string(), own.clone()]),
                send(SupervisorCommand::Cores {
                    cpus: scope.clone(),
                }),
                masks([all.clone(), all, own]),
            ],
        );
        let journal = Journal::new();
        let outcome = run_controlled(
            &req,
            &long_lease(),
            &journal,
            &mut Backend::new(),
            &mut script,
        )
        .unwrap();
        script.check();
        assert_eq!(outcome.exit_code, Some(0));
    }

    fn adjusted(
        reports: &[SupervisorReport],
        sequence: u64,
    ) -> (
        BTreeMap<ResourceKey, YieldStep>,
        BTreeMap<ResourceKey, Vec<YieldStep>>,
    ) {
        reports
            .iter()
            .find_map(|r| match r {
                SupervisorReport::Adjusted {
                    sequence: s,
                    applied,
                    unavailable,
                    ..
                } if *s == sequence => Some((applied.clone(), unavailable.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no adjusted report for {sequence}: {reports:?}"))
    }

    fn long_lease() -> SupervisorOptions {
        SupervisorOptions {
            lease_ms: 30_000,
            duty_period_ms: 100,
            hint_deadline_ms: 5_000,
            prefer_own_oom_victim: false,
            ram_noise_tolerance_mib: 256,
            ram_calm_window_ms: 1_500,
            nofile_soft: None,
            ..options()
        }
    }

    #[test]
    fn pause_stops_only_the_owned_worker_and_resume_continues_it() {
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.class = AllocationClass::Opportunistic;
        req.argv = counter_worker(false);
        // A same-user process outside manager ownership must never be touched.
        let unrelated_dir = TempDir::new().unwrap();
        let mut unrelated = Command::new(python())
            .args(["-c", "import os, time\ni=0\nwhile True:\n    i+=1\n    open('counter.tmp','w').write(str(i))\n    os.replace('counter.tmp','counter')\n    time.sleep(0.02)\n"])
            .current_dir(unrelated_dir.path())
            .spawn()
            .unwrap();
        let mine = temp.path().join("counter");
        let theirs = unrelated_dir.path().join("counter");
        let mut script = Script::new(
            temp.path(),
            vec![
                running(&mine),
                running(&theirs),
                send(adjust(1, YieldStep::Pause, None)),
                wait(|seen| seen.adjusted(1)),
                // A write in flight when the pause lands may still complete.
                settled(&mine, 200),
                record(&[("mine_paused", &mine), ("theirs_paused", &theirs)]),
                advances("theirs_later", &theirs, "theirs_paused", 10),
                record(&[("mine_later", &mine)]),
                send(adjust(2, YieldStep::None, None)),
                wait(|seen| seen.adjusted(2)),
                advances("mine_resumed", &mine, "mine_later", 1),
            ],
        );
        let result = run_controlled(
            &req,
            &long_lease(),
            &Journal::new(),
            &mut Backend::new(),
            &mut script,
        );
        let unrelated_alive = unrelated.try_wait().unwrap().is_none();
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
        let outcome = result.unwrap();
        script.check();
        assert!(unrelated_alive);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.yielded);
        let (applied, _) = adjusted(&script.seen.reports, 1);
        assert_eq!(applied[&ResourceKey::Cpu], YieldStep::Pause);
        let (applied, _) = adjusted(&script.seen.reports, 2);
        assert_eq!(applied[&ResourceKey::Cpu], YieldStep::None);
        let mark = |name| script.seen.mark(name);
        assert_eq!(
            mark("mine_paused"),
            mark("mine_later"),
            "the paused worker must not progress"
        );
        assert!(
            mark("theirs_later") > mark("theirs_paused"),
            "an unrelated process is never paused"
        );
        assert!(
            mark("mine_resumed") > mark("mine_later"),
            "resume continues the worker"
        );
    }

    #[test]
    fn pause_is_refused_for_guaranteed_work_and_unavailable_steps_are_reported() {
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.argv = counter_worker(false);
        let counter = temp.path().join("counter");
        let mut script = Script::new(
            temp.path(),
            vec![
                running(&counter),
                send(adjust(1, YieldStep::Pause, None)),
                wait(|seen| seen.adjusted(1)),
                send(SupervisorCommand::Adjust {
                    sequence: 2,
                    resources: BTreeMap::from([
                        (
                            ResourceKey::Cpu,
                            StepRequest {
                                step: YieldStep::LowerShare,
                                target: None,
                                cause: YieldCause::ExternalGrowth,
                                deadline_ms: None,
                            },
                        ),
                        (
                            ResourceKey::Ram,
                            StepRequest {
                                step: YieldStep::Hint,
                                target: Some(1),
                                cause: YieldCause::ExternalGrowth,
                                deadline_ms: None,
                            },
                        ),
                    ]),
                }),
                wait(|seen| seen.adjusted(2)),
                record(&[("refused", &counter)]),
                advances("later", &counter, "refused", 10),
            ],
        );
        let outcome = run_controlled(
            &req,
            &long_lease(),
            &Journal::new(),
            &mut Backend::new(),
            &mut script,
        )
        .unwrap();
        script.check();
        assert_eq!(outcome.exit_code, Some(0));
        let (applied, unavailable) = adjusted(&script.seen.reports, 1);
        assert_eq!(applied.get(&ResourceKey::Cpu), Some(&YieldStep::None));
        assert_eq!(unavailable[&ResourceKey::Cpu], [YieldStep::Pause]);
        let (_, unavailable) = adjusted(&script.seen.reports, 2);
        assert_eq!(unavailable[&ResourceKey::Cpu], [YieldStep::LowerShare]);
        assert_eq!(unavailable[&ResourceKey::Ram], [YieldStep::Hint]);
        assert!(
            script.seen.mark("later") > script.seen.mark("refused"),
            "Guaranteed work kept running"
        );
    }

    /// Tracked has no CPU rate cap: a cap is reported unavailable and the worker runs on at its
    /// rate; a pause stops it and its end resumes it (FR-089).
    #[test]
    fn a_tracked_cpu_cap_is_unavailable_and_a_pause_stops_the_worker() {
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.class = AllocationClass::Opportunistic;
        req.resources.cpu_millicores = 1000;
        req.argv = counter_worker(true);
        // CPU time, not iterations: the loop's speed varies with the core it lands on. Each
        // 2 s window is compared with a reference loop sampled at the same instants, not with
        // an earlier window: CI runners lose CPU to neighbours unevenly over a few seconds.
        let cpu = temp.path().join("cpu");
        let reference = Reference::start(&temp.path().join("reference"));
        let both = |worker: &'static str, other: &'static str| -> Vec<(&'static str, PathBuf)> {
            vec![(worker, cpu.clone()), (other, reference.cpu.clone())]
        };
        let window = |from: (&'static str, &'static str), to: (&'static str, &'static str)| {
            let counters = both(to.0, to.1);
            let counters: Vec<(&'static str, &Path)> = counters
                .iter()
                .map(|(name, path)| (*name, path.as_path()))
                .collect();
            after_all(&counters, from.0, 2000)
        };
        let start = |names: (&'static str, &'static str)| {
            let counters = both(names.0, names.1);
            let counters: Vec<(&'static str, &Path)> = counters
                .iter()
                .map(|(name, path)| (*name, path.as_path()))
                .collect();
            record(&counters)
        };
        let mut script = Script::new(
            temp.path(),
            vec![
                running(&cpu),
                running(&reference.cpu),
                start(("free0", "ref_free0")),
                window(("free0", "ref_free0"), ("free1", "ref_free1")),
                send(adjust(1, YieldStep::Cap, Some(250))),
                wait(|seen| seen.adjusted(1)),
                start(("capped0", "ref_capped0")),
                window(("capped0", "ref_capped0"), ("capped1", "ref_capped1")),
                send(adjust(2, YieldStep::Pause, None)),
                wait(|seen| seen.adjusted(2)),
                wait(|seen| seen.since_adjusted(2) >= 200),
                start(("paused0", "ref_paused0")),
                window(("paused0", "ref_paused0"), ("paused1", "ref_paused1")),
                send(adjust(3, YieldStep::None, None)),
                wait(|seen| seen.adjusted(3)),
                start(("resumed0", "ref_resumed0")),
                window(("resumed0", "ref_resumed0"), ("resumed1", "ref_resumed1")),
            ],
        );
        let outcome = run_controlled(
            &req,
            &long_lease(),
            &Journal::new(),
            &mut Backend::new(),
            &mut script,
        )
        .unwrap();
        script.check();
        assert_eq!(outcome.exit_code, Some(0));
        let (applied, unavailable) = adjusted(&script.seen.reports, 1);
        assert_eq!(applied.get(&ResourceKey::Cpu), Some(&YieldStep::None));
        assert_eq!(unavailable[&ResourceKey::Cpu], [YieldStep::Cap]);
        // The worker's rate over the reference's in the same window: about 1 while both run, and
        // about 0 while paused. A 250 m cap in force would hold the worker near 250 m whatever
        // the reference gets, so that window also needs the worker well above 250 m; and when
        // the runner gives the reference under 400 m, the two cannot be told apart at all.
        let rates = |phase: &str| {
            let seen = &script.seen;
            let worker = seen.rate(&format!("{phase}0"), &format!("{phase}1"));
            let other = seen.rate(&format!("ref_{phase}0"), &format!("ref_{phase}1"));
            assert!(
                other >= 400.0,
                "{phase}: the runner gave the reference loop only {other} m, too little to tell a 250 m cap from none"
            );
            (worker, worker / other)
        };
        let ((_, free), (capped_rate, capped), (_, paused), (_, resumed)) = (
            rates("free"),
            rates("capped"),
            rates("paused"),
            rates("resumed"),
        );
        assert!(free > 0.7, "free {free}");
        assert!(
            capped > 0.7 && capped_rate > 400.0,
            "free {free} capped {capped} at {capped_rate} m"
        );
        assert!(paused < 0.1, "free {free} paused {paused}");
        assert!(resumed > 0.7, "free {free} resumed {resumed}");
    }

    /// A new pause holds while its journal record waits for a locked journal: the record waits
    /// only the bounded time (R84).
    #[test]
    fn a_pause_holds_while_its_record_waits() {
        let temp = TempDir::new().unwrap();
        let mut req = request(temp.path());
        req.class = AllocationClass::Opportunistic;
        req.resources.cpu_millicores = 1000;
        req.argv = counter_worker(true);
        let cpu = temp.path().join("cpu");
        let mut script = Script::new(
            temp.path(),
            vec![
                running(&cpu),
                record(&[("free0", &cpu)]),
                after("free1", &cpu, "free0", 1000),
                send(adjust(1, YieldStep::Pause, None)),
                wait(|seen| seen.since_adjusted(1) >= 200),
                record(&[("paused0", &cpu)]),
                after("paused1", &cpu, "paused0", 1500),
                send(adjust(2, YieldStep::None, None)),
                wait(|seen| seen.adjusted(2)),
            ],
        );
        let journal = Journal {
            slow_contention: true,
            ..Journal::new()
        };
        run_controlled(
            &req,
            &long_lease(),
            &journal,
            &mut Backend::new(),
            &mut script,
        )
        .unwrap();
        script.check();
        let free = script.seen.rate("free0", "free1");
        let paused = script.seen.rate("paused0", "paused1");
        assert!(paused < 0.1 * free, "free {free} paused {paused}");
    }
}

mod control_socket {
    use cedegrid::supervision::control_socket::{Line, Listener, connect, token};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::Duration;

    fn next(rx: &mpsc::Receiver<Line>) -> Line {
        rx.recv_timeout(Duration::from_secs(3)).unwrap()
    }

    fn read_line(stream: &UnixStream) -> Option<String> {
        // macOS refuses socket options once the peer has closed the connection.
        stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
        let mut line = String::new();
        let read = BufReader::new(stream).read_line(&mut line).ok()?;
        (read > 0).then(|| line.trim_end().to_owned())
    }

    #[test]
    fn only_the_token_holder_controls_and_a_newer_controller_replaces_the_older() {
        let token = token().unwrap();
        assert_eq!(token.len(), 64, "32 random bytes, hex");
        let listener = Listener::bind(token.clone()).unwrap();
        let path = listener.path().to_owned();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&path), 0o600);
        let (tx, rx) = mpsc::channel();
        let sink = listener.serve(move |line| {
            let _ = tx.send(line);
        });

        // A wrong token and a connection without hello are both refused.
        assert!(connect(&path, &"0".repeat(64)).is_err());
        let mut stranger = UnixStream::connect(&path).unwrap();
        writeln!(stranger, "{{\"kind\":\"adjust\"}}").unwrap();
        assert_eq!(read_line(&stranger), None, "closed without authority");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());

        let mut first = connect(&path, &token).unwrap();
        assert_eq!(next(&rx), Line::Attached);
        writeln!(first, "from-first").unwrap();
        assert_eq!(next(&rx), Line::Text("from-first".into()));
        assert!(sink.write_line("to-first"));
        assert_eq!(read_line(&first).as_deref(), Some("to-first"));

        // A newer authenticated controller replaces the older one.
        let mut second = connect(&path, &token).unwrap();
        assert_eq!(next(&rx), Line::Attached);
        assert_eq!(read_line(&first), None, "the replaced controller is closed");
        writeln!(second, "from-second").unwrap();
        assert_eq!(next(&rx), Line::Text("from-second".into()));
        assert!(sink.write_line("to-second"));
        assert_eq!(read_line(&second).as_deref(), Some("to-second"));
        drop(second);
        assert_eq!(next(&rx), Line::Detached);
        assert!(!sink.write_line("nobody"));
    }

    /// The client checks the socket's other end before it sends the token: this account's,
    /// and on Linux the process it expects to be listening. A path with no listener fails at
    /// once.
    #[test]
    fn the_client_sends_its_token_only_to_the_supervisor_it_expects() {
        use cedegrid::supervision::control_socket::connect_to;
        let token = token().unwrap();
        let listener = Listener::bind(token.clone()).unwrap();
        let path = listener.path().to_owned();
        let (tx, rx) = mpsc::channel();
        let _sink = listener.serve(move |line| {
            let _ = tx.send(line);
        });
        #[cfg(target_os = "linux")]
        {
            let error = connect_to(&path, &token, Some(1)).unwrap_err();
            assert!(
                format!("{error:#}").contains("not the supervisor"),
                "{error:#}"
            );
            // The token never went out, so no controller attached.
            assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        }
        let _stream = connect_to(&path, &token, Some(std::process::id())).unwrap();
        assert_eq!(next(&rx), Line::Attached);
        assert!(connect_to(&path.with_extension("absent"), &token, None).is_err());
    }
}

/// OOM order by fault (FR-023): own work launches at its baseline, recorded before EXEC;
/// only `ram.prefer_own_oom_victim` marks every own process at 1000 at launch, Guaranteed
/// work included.
#[cfg(target_os = "linux")]
#[test]
fn the_gate_keeps_the_oom_baseline_unless_every_own_task_is_preferred() {
    let baseline = fs::read_to_string("/proc/self/oom_score_adj").unwrap();
    for (class, prefer, expected) in [
        (AllocationClass::Opportunistic, false, baseline.trim()),
        (AllocationClass::Guaranteed, false, baseline.trim()),
        (AllocationClass::Opportunistic, true, "1000"),
        (AllocationClass::Guaranteed, true, "1000"),
    ] {
        let dir = TempDir::new_in(std::env::current_dir().unwrap()).unwrap();
        let mut request = request(dir.path());
        request.class = class;
        request.argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat /proc/self/oom_score_adj > adj".into(),
        ];
        let options = SupervisorOptions {
            prefer_own_oom_victim: prefer,
            ..options()
        };
        let outcome = run(&request, &options, &Journal::new(), &mut Backend::new()).unwrap();
        assert_eq!(outcome.exit_code, Some(0), "{class:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join("adj")).unwrap().trim(),
            expected,
            "{class:?} prefer {prefer}"
        );
        let evidence = outcome
            .record
            .evidence
            .iter()
            .find(|e| e.control == "memory.oom_score_adj")
            .unwrap();
        assert_eq!(evidence.applied, prefer, "{class:?}");
        assert_eq!(evidence.effective.as_deref(), Some(expected), "{class:?}");
    }
}

/// Platforms where an unprivileged process cannot mark itself claim nothing.
#[cfg(not(target_os = "linux"))]
#[test]
fn no_oom_preference_is_claimed_where_the_platform_cannot_apply_it() {
    let dir = TempDir::new_in(std::env::current_dir().unwrap()).unwrap();
    let outcome = run(
        &request(dir.path()),
        &options(),
        &Journal::new(),
        &mut Backend::new(),
    )
    .unwrap();
    assert!(
        !outcome
            .record
            .evidence
            .iter()
            .any(|e| e.control == "memory.oom_score_adj")
    );
}

/// Once the agent has died, a supervisor's stderr is a pipe nobody reads; `eprintln!` panics
/// on it, which would leave the workload unsupervised. Supervisor code reports through its
/// non-panicking `report` helper instead.
#[test]
fn supervisor_runtime_code_never_uses_eprintln() {
    for file in [
        "src/supervision/unix.rs",
        "src/child_supervision.rs",
        "src/actuation.rs",
        "src/cgroup.rs",
        "src/agent/supervisor.rs",
    ] {
        let source =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap();
        let runtime = source.split("#[cfg(test)]").next().unwrap();
        let uses: Vec<_> = runtime
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains("eprintln!"))
            .map(|(number, _)| number + 1)
            .collect();
        assert!(uses.is_empty(), "{file}: eprintln! on lines {uses:?}");
    }
}

/// Processes outside the verified family: the leader's children read from its `/proc` task
/// lists, less the family, are counted and nothing else (FR-082).
#[test]
fn processes_outside_the_family_are_counted() {
    use std::collections::BTreeSet;
    assert_eq!(
        cedegrid::supervision::parse_children("41 42\n43\n"),
        BTreeSet::from([41, 42, 43])
    );
    assert_eq!(
        cedegrid::supervision::outside_family(
            &BTreeSet::from([10, 41, 42]),
            &BTreeSet::from([10, 42])
        ),
        1
    );
    assert_eq!(
        cedegrid::supervision::outside_family(&BTreeSet::from([10]), &BTreeSet::from([10])),
        0
    );
}
