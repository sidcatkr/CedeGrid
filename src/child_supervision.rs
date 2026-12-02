// Included inside supervision::unix: direct children share its exclusive reaper.
use crate::managed_children::{ManagedChildPhase as ChildPhase, ManagedChildRecord};
use std::collections::BTreeMap;
use std::os::unix::net::{UnixListener, UnixStream};

struct ChildConnection {
    stream: UnixStream,
    bytes: Vec<u8>,
    deadline: Instant,
    peer: Option<u32>,
    reply: Option<std::sync::mpsc::Receiver<serde_json::Value>>,
    end_deadline: Instant,
}
struct MediatedChild {
    id: String,
    request: LaunchRequest,
    generation: u64,
    setup: GateSetup,
    initialized: bool,
    owned: OwnedChild,
    drain: DrainDirectory,
    input: Option<std::process::ChildStdin>,
    output: Option<std::process::ChildStdout>,
    payload: Vec<u8>,
    sent: usize,
    identity_bytes: Vec<u8>,
    identity: Option<ProcessIdentity>,
    deadline: Instant,
    phase: ChildPhase,
    stop_at: Option<Instant>,
    term_sent: bool,
    kill_sent: bool,
    capture: Option<OutputCapture>,
    log_dir: Option<PathBuf>,
    exit: Option<(ExitStatus, Instant)>,
    /// Its Running or Draining record has not landed; it is written from `phase` (R84).
    owes_record: bool,
    /// Refusals of that record for a reason other than the lock.
    record_refusals: u32,
}
struct ChildServer {
    listener: UnixListener,
    path: PathBuf,
    directory: PathBuf,
    token: String,
    connections: Vec<ChildConnection>,
    children: BTreeMap<String, MediatedChild>,
    parent: LaunchRequest,
    generation: u64,
    setup: GateSetup,
    publisher: Option<crate::publication::PublisherService>,
    namespace_id: String,
    session_id: String,
    /// An authenticated request arrived, so the worker uses the SDK and polls the
    /// drain file (FR-062).
    served: bool,
    /// The leader's private directory, whose current target a new child copies.
    leader_directory: Option<PathBuf>,
    /// After a child record was refused for the lock, none is tried before this (R84).
    records_retry_at: Option<Instant>,
    /// When this stretch of the children's lock refusals began, and whether it was reported.
    records_since: Option<Instant>,
    records_reported: bool,
    /// Reservations whose gate was never spawned. Each left its request in the journal, so
    /// they count toward the lifetime limit like a child that ran.
    failed_spawns: usize,
}
impl ChildServer {
    fn new(parent: &LaunchRequest, generation: u64, setup: GateSetup, journal: &dyn ExecutionJournal) -> Result<Option<Self>> {
        ensure!(
            parent.managed_child_limit == 0 || (!parent.single_process && parent.no_escape && parent.managed_child_limit <= 8),
            "mediated children require explicit no-escape family contract and limit 1..=8"
        );
        let guard = journal.namespace_guard();
        let namespace_id = guard.as_ref().map(|g| g.identity().namespace_id.clone()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let session_id = guard.as_ref().and_then(|g| g.identity().session_id.clone()).unwrap_or_else(|| namespace_id.clone());
        let publisher = parent.env.get("CEDEGRID_PUBLICATION_SPEC").map(|raw| -> Result<_> {
            let settings = serde_json::from_str(raw)?;
            crate::publication::PublisherService::start(settings, guard.clone().context("publication requires a protected native namespace")?)
        }).transpose()?;
        let directory = Path::new("/tmp").canonicalize()?.join(format!(
            "rmc-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..16]
        ));
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let path = directory.join("s");
        let listener = match UnixListener::bind(&path) {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_dir(&directory);
                return Err(e.into());
            }
        };
        listener.set_nonblocking(true)?;
        Ok(Some(Self {
            listener,
            path,
            directory,
            token: uuid::Uuid::new_v4().to_string(),
            connections: vec![],
            children: BTreeMap::new(),
            parent: parent.clone(),
            generation,
            setup,
            publisher, namespace_id, session_id,
            served: false,
            leader_directory: None,
            records_retry_at: None,
            records_since: None,
            records_reported: false,
            failed_spawns: 0,
        }))
    }
    /// Waits for the publisher started with the server; user code never runs before it is open
    /// (006 SC-001).
    fn publisher_ready(&mut self) -> Result<()> {
        match self.publisher.as_mut() {
            Some(publisher) => publisher.wait_ready(),
            None => Ok(()),
        }
    }
    fn expose(&self, request: &mut LaunchRequest) {
        request.env.remove("CEDEGRID_PUBLICATION_SPEC");
        request.env.insert("CEDEGRID_NAMESPACE_ID".into(), self.namespace_id.clone());
        request.env.insert("CEDEGRID_SESSION_ID".into(), self.session_id.clone());
        request.env.insert(
            "CEDEGRID_SUPERVISOR_SOCKET".into(),
            self.path.to_string_lossy().into(),
        );
        request
            .env
            .insert("CEDEGRID_SUPERVISOR_TOKEN".into(), self.token.clone());
    }
    fn served(&self) -> bool {
        self.served
    }
    /// No connection or mediated child needs a pass: only a new connection can, and it
    /// makes the listener readable.
    fn idle(&self) -> bool {
        self.connections.is_empty() && self.children.is_empty()
    }
    fn listener_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.listener.as_raw_fd()
    }
    /// Verified identities of mediated children that are running user code.
    /// Private directories of running children, for resource targets.
    fn target_directories(&self) -> Vec<PathBuf> {
        self.children
            .values()
            .filter(|c| c.phase == ChildPhase::Running && c.exit.is_none() && !c.owned.reaped)
            .map(|c| c.drain.path.clone())
            .collect()
    }
    fn running_identities(&self) -> Vec<ProcessIdentity> {
        self.children
            .values()
            .filter(|c| matches!(c.phase, ChildPhase::Running | ChildPhase::Draining))
            .filter(|c| c.exit.is_none() && !c.owned.reaped)
            .filter_map(|c| c.identity.clone())
            .collect()
    }
    /// Signal running mediated children through their owned handles only.
    fn signal_running(&mut self, signal: i32) -> Result<()> {
        let mut result = Ok(());
        for child in self.children.values_mut().filter(|c| {
            matches!(c.phase, ChildPhase::Running | ChildPhase::Draining)
                && c.exit.is_none()
                && !c.owned.reaped
                && c.identity.is_some()
        }) {
            // A failing child does not keep the signal from the rest.
            if let Err(error) = child.owned.signal(signal)
                && result.is_ok()
            {
                result = Err(error);
            }
        }
        result
    }
    /// Every SDK child gate this server spawned and has not reaped, running or not: none of
    /// them is an orphan of the run (FR-083).
    fn gate_pids(&self) -> std::collections::BTreeSet<u32> {
        self.children
            .values()
            .filter(|c| !c.owned.reaped)
            .map(|c| c.owned.child.id())
            .collect()
    }
    fn all_released(&self) -> bool {
        self.children
            .values()
            .all(|c| c.phase == ChildPhase::Released)
    }
    /// Write the children's owed Running or Draining records from their current phase, each
    /// waiting at most `RECORD_WAIT`; after a refusal for the lock none is tried for
    /// `RECORD_RETRY`. A record refused for the lock past `RECORD_PATIENCE`, reported once for
    /// the stretch, or refused four times for another reason and dropped, asks what the
    /// leader's does: true, so that Opportunistic work drains. A refusal never stops a child
    /// itself (R84).
    fn settle_records(&mut self, journal: &dyn ExecutionJournal) -> bool {
        let now = Instant::now();
        if self.records_retry_at.is_some_and(|at| now < at) {
            return false;
        }
        self.records_retry_at = None;
        let mut drain = false;
        for child in self.children.values_mut().filter(|c| c.owes_record) {
            let phase = child.phase;
            let detail = match phase {
                ChildPhase::Running => "EXEC sent after durable child authorization",
                _ => "Parent allocation or explicit child stop requested drain",
            };
            let written = journal.within(RECORD_WAIT, &mut || {
                journal.transition_managed_child(&child.id, phase, None, None, detail)
            });
            match written {
                Ok(()) => {
                    child.owes_record = false;
                    child.record_refusals = 0;
                }
                Err(error) if crate::state::journal_busy(&error) => {
                    self.records_retry_at = Some(now + RECORD_RETRY);
                    let since = *self.records_since.get_or_insert(now);
                    if now.duration_since(since) >= RECORD_PATIENCE {
                        if !self.records_reported {
                            self.records_reported = true;
                            report(
                                "journal_unavailable",
                                &child.id,
                                format!("{error:#}; the child's record is not written"),
                            );
                        }
                        drain = true;
                    }
                    return drain;
                }
                Err(error) => {
                    child.record_refusals += 1;
                    if child.record_refusals >= JOURNAL_ATTEMPTS {
                        child.owes_record = false;
                        child.record_refusals = 0;
                        report(
                            "journal_unavailable",
                            &child.id,
                            format!("{error:#}; the child's record is not written"),
                        );
                        drain = true;
                    }
                }
            }
        }
        if !self.children.values().any(|c| c.owes_record) {
            self.records_since = None;
            self.records_reported = false;
        }
        drain
    }
    fn request_stop(&mut self) {
        for child in self.children.values_mut() {
            child.stop_at.get_or_insert_with(Instant::now);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        parent_identity: &ProcessIdentity,
        accepting: bool,
        journal: &dyn ExecutionJournal,
        backend: &mut dyn LaunchBackend,
        executable: &Path,
        options: &SupervisorOptions,
        gpu: &crate::telemetry::GpuReleaseGuard,
        authorize: &mut dyn FnMut(&LaunchRequest) -> Result<()>,
    ) -> Result<()> {
        // Bounded nonblocking input work; a client that sends no newline never stalls deadlines.
        for _ in 0..4 {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if self.connections.len() >= 16 {
                        continue;
                    }
                    stream.set_nonblocking(true)?;
                    let peer = socket_peer(&stream).ok();
                    self.connections.push(ChildConnection {
                        stream,
                        bytes: vec![],
                        deadline: Instant::now() + Duration::from_secs(5),
                        peer, reply: None, end_deadline: Instant::now() + Duration::from_secs(15),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        let mut remaining = Vec::new();
        for mut connection in std::mem::take(&mut self.connections) {
            if let Some(reply) = &connection.reply {
                match reply.try_recv() {
                    Ok(response) => { let mut encoded = serde_json::to_vec(&response)?; encoded.push(b'\n'); let _ = connection.stream.write_all(&encoded); }
                    Err(std::sync::mpsc::TryRecvError::Empty) if Instant::now() < connection.end_deadline => remaining.push(connection),
                    _ => {}
                }
                continue;
            }
            if Instant::now() >= connection.deadline || Instant::now() >= connection.end_deadline {
                continue;
            }
            let mut bytes = [0; 4096];
            let mut closed = false;
            let mut read_this_tick = 0;
            loop {
                match connection.stream.read(&mut bytes) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => {
                        connection.bytes.extend_from_slice(&bytes[..n]);
                        read_this_tick += n;
                        connection.deadline = Instant::now() + Duration::from_secs(5);
                        if connection.bytes.len() > crate::publication::LOCAL_FRAME_LIMIT || connection.bytes.contains(&b'\n') || read_this_tick >= 128 * 1024 {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            if connection.bytes.len() > crate::publication::LOCAL_FRAME_LIMIT {
                continue;
            }
            if let Some(end) = connection.bytes.iter().position(|b| *b == b'\n') {
                let response = (|| -> Result<serde_json::Value> {
                    ensure!(
                        end + 1 == connection.bytes.len(),
                        "trailing child protocol data"
                    );
                    let value: serde_json::Value =
                        crate::numeric::from_slice(&connection.bytes[..end])?;
                    ensure!(
                        value["version"] == 2 && value["token"] == self.token && value["namespace_id"] == self.namespace_id && value["session_id"] == self.session_id && value["assignment_id"] == self.parent.assignment_id && value["generation"] == self.generation,
                        "child protocol authentication failed"
                    );
                    ensure!(connection.peer.is_some(), "cannot verify socket peer");
                    #[cfg(target_os = "linux")]
                    ensure!(
                        connection.peer == Some(parent_identity.pid),
                        "socket caller is not the verified allocation leader"
                    );
                    ensure!(
                        identity(
                            parent_identity.pid,
                            &parent_identity.assignment_id,
                            parent_identity.generation
                        )? == *parent_identity,
                        "allocation leader identity is no longer verified"
                    );
                    self.served = true;
                    match value["op"].as_str() {
                        Some("artifact_begin" | "artifact_chunk" | "artifact_finish" | "publication_commit" | "publication_status" | "publication_abort") => {
                            connection.reply = Some(self.publisher.as_ref().context("publication is unavailable for this invocation")?.submit(value)?);
                            Ok(serde_json::Value::Null)
                        }
                        Some("spawn") => {
                            ensure!(accepting, "allocation is draining; child launch refused");
                            let request_id = value["request_id"]
                                .as_str()
                                .context("missing child request_id")?;
                            ensure!(
                                !request_id.is_empty() && request_id.len() <= 128,
                                "invalid child request_id"
                            );
                            let argv: Vec<String> = serde_json::from_value(value["argv"].clone())?;
                            ensure!(
                                !argv.is_empty() && !argv[0].is_empty(),
                                "child executable missing"
                            );
                            ensure!(
                                value["single_process"] == true && value["no_escape"] == true,
                                "child requires explicit single-process/no-escape contract"
                            );
                            let mut request = self.parent.clone();
                            request.argv = argv;
                            request.single_process = true;
                            request.managed_child_limit = 0;
                            request.cwd = value["cwd"]
                                .as_str()
                                .map(PathBuf::from)
                                .unwrap_or_else(|| self.parent.cwd.clone());
                            ensure!(
                                request.cwd.is_absolute() && request.cwd.is_dir(),
                                "child cwd must be an existing absolute directory"
                            );
                            request.env.retain(|key, _| {
                                !key.starts_with("CEDEGRID_") || key == "CEDEGRID_CPU_AFFINITY"
                            });
                            if let Some(env) = value.get("env") {
                                let env: BTreeMap<String, String> =
                                    serde_json::from_value(env.clone())?;
                                ensure!(
                                    env.keys().all(|k| !k.starts_with("CEDEGRID_")
                                        && k != "CUDA_VISIBLE_DEVICES"),
                                    "reserved managed-child environment key"
                                );
                                request.env.extend(env);
                            }
                            if let Some(record) =
                                journal.managed_child(&self.parent.assignment_id, request_id)?
                            {
                                ensure!(
                                    serde_json::to_value(&record.request)?
                                        == serde_json::to_value(&request)?,
                                    "child request ID reused with different command"
                                );
                                return Ok(child_response(&record));
                            }
                            ensure!(
                                self.children.len() + self.failed_spawns
                                    < usize::from(self.parent.managed_child_limit),
                                "allocation managed child lifetime limit reached"
                            );
                            authorize(&request)?;
                            ensure!(
                                Instant::now() < connection.deadline,
                                "child request expired during launch verification"
                            );
                            let child_id = uuid::Uuid::new_v4().to_string();
                            let record = journal.reserve_managed_child(
                                &self.parent.assignment_id,
                                self.generation,
                                &child_id,
                                request_id,
                                &request,
                            )?;
                            let created =
                                self.create_child(&child_id, request, executable, options);
                            match created {
                                Ok(child) => {
                                    self.children.insert(child_id, child);
                                    Ok(child_response(&record))
                                }
                                Err(e) => {
                                    self.failed_spawns += 1;
                                    journal.transition_managed_child(
                                        &record.child_id,
                                        ChildPhase::Released,
                                        None,
                                        None,
                                        &format!("Gate was never spawned: {e:#}"),
                                    )?;
                                    Err(e)
                                }
                            }
                        }
                        Some("status") | Some("stop") => {
                            let id = value["child_id"].as_str().context("missing child_id")?;
                            if value["op"] == "stop" {
                                let child =
                                    self.children.get_mut(id).context("unknown managed child")?;
                                child.stop_at.get_or_insert_with(Instant::now);
                            }
                            let record = journal
                                .managed_children(&self.parent.assignment_id)?
                                .into_iter()
                                .find(|c| c.child_id == id)
                                .context("unknown managed child")?;
                            Ok(child_response(&record))
                        }
                        _ => bail!("unsupported child operation"),
                    }
                })()
                .unwrap_or_else(|e| serde_json::json!({"ok":false,"code":"ERR_CEDEGRID_SUPERVISOR","message":format!("{e:#}"),"error":format!("{e:#}")}));
                if connection.reply.is_some() { remaining.push(connection); continue; }
                let mut encoded = serde_json::to_vec(&response)?;
                encoded.push(b'\n');
                // Replies are small. If a peer cannot receive them, request_id makes retry safe.
                let _ = connection.stream.write_all(&encoded);
            } else if !closed {
                remaining.push(connection);
            }
        }
        self.connections = remaining;
        for child in self.children.values_mut() {
            if child.phase == ChildPhase::Released {
                continue;
            }
            let tick = child.tick(accepting, journal, backend, options, gpu, authorize);
            if let Err(error) = tick {
                let cleanup = child
                    .owned
                    .kill_and_confirm(Duration::from_millis(options.release_confirm_timeout_ms));
                let phase = if cleanup.is_ok()
                    && gpu.is_released(child.owned.child.id()).unwrap_or(false)
                {
                    ChildPhase::Released
                } else {
                    ChildPhase::NeedsReconciliation
                };
                // Bounded: a locked journal holds this pass and the next comes back (R84).
                let detail = format!("Child launch/lifecycle failed: {error:#}; {cleanup:?}");
                journal.within(RECORD_WAIT, &mut || {
                    journal.transition_managed_child(&child.id, phase, None, None, &detail)
                })?;
                child.phase = phase;
                child.owes_record = false;
                if child.phase != ChildPhase::Released {
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    fn create_child(
        &self,
        id: &str,
        mut request: LaunchRequest,
        executable: &Path,
        options: &SupervisorOptions,
    ) -> Result<MediatedChild> {
        // Every fallible preparation before spawn is completed first. After spawn,
        // ownership is installed immediately; acquisition/verification happens in tick.
        let drain = DrainDirectory::new()?;
        // The child sees the current target from its first read (FR-035).
        if let Some(leader) = &self.leader_directory {
            crate::actuation::copy_current_target(leader, &drain.path)?;
        }
        if let Some(settings) = self.parent.env.get("CEDEGRID_PUBLICATION_SPEC") { request.env.insert("CEDEGRID_PUBLICATION_SPEC".into(),settings.clone()); }
        let log_dir = if let Some(parent) = self.parent.env.get("CEDEGRID_OUTPUT_DIR") {
            let base = self.parent.env.get("CEDEGRID_PUBLICATION_SPEC").map(|raw| serde_json::from_str::<crate::publication::NativePublisherSettings>(raw).map(|s| s.output_dir)).transpose()?.unwrap_or_else(|| PathBuf::from(parent));
            let path = base.join(format!("child-{id}"));
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            request
                .env
                .insert("CEDEGRID_CAPTURE_OUTPUT".into(), "1".into());
            Some(path)
        } else {
            None
        };
        let gate = GateRequest {
            request: request.clone(),
            generation: self.generation,
            setup: self.setup.clone(),
            drain_file: drain.file(),
            resource_target_file: Some(drain.path.join(crate::actuation::TARGET_FILE)),
        };
        let mut payload = serde_json::to_vec(&gate)?;
        ensure!(payload.len() <= 65_536, "oversized child launch");
        payload.push(b'\n');
        let raw = Command::new(executable)
            .arg("__worker-gate")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if log_dir.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .spawn()?;
        let mut owned = OwnedChild::new(raw);
        let input = owned.child.stdin.take();
        let output = owned.child.stdout.take();
        Ok(MediatedChild {
            id: id.into(),
            request,
            generation: self.generation,
            setup: self.setup.clone(),
            initialized: false,
            owned,
            drain,
            input,
            output,
            payload,
            sent: 0,
            identity_bytes: vec![],
            identity: None,
            deadline: Instant::now() + Duration::from_millis(options.prepare_timeout_ms),
            phase: ChildPhase::Reserved,
            stop_at: None,
            term_sent: false,
            kill_sent: false,
            capture: None,
            log_dir,
            exit: None,
            owes_record: false,
            record_refusals: 0,
        })
    }
    fn cleanup(
        &mut self,
        journal: &dyn ExecutionJournal,
        options: &SupervisorOptions,
        gpu: &crate::telemetry::GpuReleaseGuard,
    ) -> Result<()> {
        let mut failures = vec![];
        // Children get their drain file, then TERM, before KILL, as on the normal path
        // (research R3): a supervisor error is no reason to skip a cooperative stop.
        let live = |c: &&mut MediatedChild| c.phase != ChildPhase::Released && !c.owned.reaped;
        for child in self.children.values_mut().filter(live) {
            if let Err(error) = child.drain.notify() {
                failures.push(format!("{error:#}"));
            }
        }
        for (wait, signal) in [
            (options.drain_timeout_ms, Some(libc::SIGTERM)),
            (options.term_grace_ms, None),
        ] {
            let until = Instant::now() + Duration::from_millis(wait);
            while Instant::now() < until {
                let mut running = false;
                for child in self.children.values_mut().filter(live) {
                    running |= !matches!(child.owned.try_wait(), Ok(Some(_)));
                }
                if !running {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if let Some(signal) = signal {
                for child in self.children.values_mut().filter(live) {
                    if let Err(error) = child.owned.signal(signal) {
                        failures.push(format!("{error:#}"));
                    }
                }
            }
        }
        let deadline = Instant::now() + Duration::from_millis(options.release_confirm_timeout_ms);
        for child in self
            .children
            .values_mut()
            .filter(|c| c.phase != ChildPhase::Released && !c.owned.reaped)
        {
            if let Err(error) = child.owned.signal(libc::SIGKILL) {
                failures.push(format!("{error:#}"));
            }
        }
        for child in self
            .children
            .values_mut()
            .filter(|c| c.phase != ChildPhase::Released)
        {
            let release = child
                .owned
                .kill_and_confirm(deadline.saturating_duration_since(Instant::now()))
                .and_then(|()| {
                    gpu.confirm(
                        child.owned.child.id(),
                        deadline.saturating_duration_since(Instant::now()),
                    )
                });
            let phase = if release.is_ok() {
                ChildPhase::Released
            } else {
                ChildPhase::NeedsReconciliation
            };
            journal.transition_managed_child(
                &child.id,
                phase,
                None,
                None,
                &format!("Supervisor cleanup: {release:?}"),
            )?;
            child.phase = phase;
            if let Err(e) = release {
                failures.push(format!("{e:#}"));
            }
        }
        ensure!(
            failures.is_empty(),
            "managed children remain uncertain: {failures:?}"
        );
        Ok(())
    }
}
impl Drop for ChildServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.directory);
    }
}
fn child_response(record: &ManagedChildRecord) -> serde_json::Value {
    let state = match record.phase {
        ChildPhase::Released => "released",
        ChildPhase::Draining => "draining",
        ChildPhase::NeedsReconciliation => "needs_reconciliation",
        ChildPhase::Reserved | ChildPhase::Prepared | ChildPhase::Authorized => "preparing",
        ChildPhase::Running => "running",
    };
    serde_json::json!({"ok":true,"child_id":record.child_id,"state":state,"exit_code":record.exit_code,"signal":record.signal})
}
fn socket_peer(stream: &UnixStream) -> Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        ensure!(
            unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut credentials as *mut libc::ucred).cast(),
                    &mut size,
                )
            } == 0,
            "cannot read child socket credentials"
        );
        ensure!(
            credentials.uid == unsafe { libc::geteuid() } && credentials.pid > 0,
            "child socket peer not owned by runtime user"
        );
        Ok(credentials.pid as u32)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut uid = 0;
        let mut gid = 0;
        ensure!(
            unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0
                && uid == unsafe { libc::geteuid() },
            "child socket peer UID not verified"
        );
        Ok(0)
    }
}
impl MediatedChild {
    fn tick(
        &mut self,
        accepting: bool,
        journal: &dyn ExecutionJournal,
        backend: &mut dyn LaunchBackend,
        options: &SupervisorOptions,
        gpu: &crate::telemetry::GpuReleaseGuard,
        authorize: &mut dyn FnMut(&LaunchRequest) -> Result<()>,
    ) -> Result<()> {
        if !self.initialized {
            // Exclusive owner has not reaped; PID cannot be reused before pidfd acquisition.
            self.owned.acquire_handle()?;
            set_nonblocking(
                self.input
                    .as_ref()
                    .context("missing child gate input")?
                    .as_raw_fd(),
            )?;
            set_nonblocking(
                self.output
                    .as_ref()
                    .context("missing child gate output")?
                    .as_raw_fd(),
            )?;
            self.initialized = true;
        }
        if self.exit.is_none()
            && let Some(status) = self.owned.try_wait()?
        {
            self.exit = Some((status, Instant::now()));
        }
        if let Some((status, observed)) = self.exit {
            if !gpu.is_released(self.owned.child.id())? {
                ensure!(
                    observed.elapsed() < Duration::from_millis(options.release_confirm_timeout_ms),
                    "child GPU context release remains uncertain"
                );
                return Ok(());
            }
            if let Some(logs) = self.capture.take()
                && let Some(error) = logs
                    .finish(Duration::from_millis(options.release_confirm_timeout_ms))?
                    .error
            {
                report("log_capture_failed", &self.id, error);
            }
            // A locked journal means "not yet": the next pass tries again (R84).
            match journal.within(RECORD_WAIT, &mut || {
                journal.transition_managed_child(
                    &self.id,
                    ChildPhase::Released,
                    status.code(),
                    status.signal(),
                    "Owned mediated child reaped and GPU absence confirmed",
                )
            }) {
                Ok(()) => {}
                Err(error) if crate::state::journal_busy(&error) => return Ok(()),
                Err(error) => return Err(error),
            }
            self.phase = ChildPhase::Released;
            self.owes_record = false;
            return Ok(());
        }
        if !accepting {
            self.stop_at.get_or_insert_with(Instant::now);
        }
        if self.phase == ChildPhase::Reserved {
            ensure!(
                accepting && self.stop_at.is_none() && Instant::now() < self.deadline,
                "child preparation canceled or expired before execution"
            );
            let input = self.input.as_mut().context("missing child gate input")?;
            while self.sent < self.payload.len() {
                match input.write(&self.payload[self.sent..]) {
                    Ok(0) => bail!("child gate input closed"),
                    Ok(n) => self.sent += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
            let output = self.output.as_mut().context("missing child gate output")?;
            let mut bytes = [0; 4096];
            loop {
                match output.read(&mut bytes) {
                    Ok(0) => bail!("child gate closed before identity"),
                    Ok(n) => {
                        self.identity_bytes.extend_from_slice(&bytes[..n]);
                        ensure!(
                            self.identity_bytes.len() <= 65_536,
                            "oversized child identity"
                        );
                        if self.identity_bytes.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
            let claimed: ProcessIdentity = serde_json::from_slice(&self.identity_bytes)?;
            let actual = identity(
                self.owned.child.id(),
                &self.request.assignment_id,
                self.generation,
            )?;
            ensure!(claimed == actual, "mediated child identity mismatch");
            let mut evidence = backend.verify_child(&actual)?;
            evidence.push(ControlEvidence{control:"process_handle".into(),available:Some(true),permitted:Some(true),configured:true,applied:true,fallback:self.owned.pidfd.is_none(),scope:format!("mediated_child:{}",actual.pid),requested:Some("stable owned handle".into()),effective:Some(self.owned.handle_detail.clone()),detail:"Supervisor-created direct child with exclusive reaping; no arbitrary descendant adoption".into()});
            if let Some(cpus) = self.request.env.get("CEDEGRID_CPU_AFFINITY") {
                #[cfg(target_os = "linux")]
                {
                    let mut expected: Vec<u32> = serde_json::from_str(cpus)?;
                    expected.sort_unstable();
                    ensure!(
                        read_cpu_affinity(actual.pid)? == expected,
                        "mediated child affinity mismatch"
                    );
                    evidence.push(ControlEvidence {
                        control: "cpu.affinity".into(),
                        available: Some(true),
                        permitted: Some(true),
                        configured: true,
                        applied: true,
                        fallback: false,
                        scope: format!("mediated_child:{}", actual.pid),
                        requested: Some(cpus.clone()),
                        effective: Some(cpus.clone()),
                        detail: "Verified exact allowed CPU IDs".into(),
                    });
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = cpus;
                    bail!("child CPU affinity unsupported");
                }
            }
            if let Some(requested) = self.setup.oom_score_adj {
                evidence.push(crate::supervision::verify_oom_score_adj(
                    actual.pid,
                    requested,
                    &format!("mediated_child:{}", actual.pid),
                )?);
            }
            if let Some(expected) = self.setup.nice {
                let actual_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, actual.pid) };
                ensure!(actual_nice == expected, "child nice mismatch");
                evidence.push(ControlEvidence {
                    control: "cpu.nice".into(),
                    available: Some(true),
                    permitted: Some(true),
                    configured: true,
                    applied: true,
                    fallback: false,
                    scope: format!("mediated_child:{}", actual.pid),
                    requested: Some(expected.to_string()),
                    effective: Some(actual_nice.to_string()),
                    detail: "Verified per-process relative priority".into(),
                });
            }
            if self.setup.sched_idle {
                evidence.push(sched_idle_evidence(
                    actual.pid,
                    format!("mediated_child:{}", actual.pid),
                    false,
                ));
            }
            for required in &self.request.required_controls {
                ensure!(
                    evidence.iter().any(|e| &e.control == required
                        && e.applied
                        && !e.fallback
                        && e.available == Some(true)
                        && e.permitted == Some(true)),
                    "child required control {required} was not applied"
                );
            }
            if let Some(directory) = &self.log_dir {
                let stdout = self
                    .output
                    .take()
                    .context("missing mediated child stdout")?;
                clear_nonblocking(stdout.as_raw_fd())?;
                self.capture = Some(OutputCapture::start(
                    stdout,
                    self.owned
                        .child
                        .stderr
                        .take()
                        .context("missing mediated child stderr")?,
                    directory,
                    journal.namespace_guard(),
                    self.request.env.get("CEDEGRID_PUBLICATION_SPEC").map(|raw| serde_json::from_str(raw)).transpose()?,
                    options.logs,
                )?);
            }
            journal.prepare_managed_child(&self.id, &actual, &evidence)?;
            self.identity = Some(actual);
            self.phase = ChildPhase::Prepared;
        }
        if self.phase == ChildPhase::Prepared {
            ensure!(
                accepting && self.stop_at.is_none() && Instant::now() < self.deadline,
                "child authorization expired"
            );
            journal.transition_managed_child(
                &self.id,
                ChildPhase::Authorized,
                None,
                None,
                "Verified child authorization durable before EXEC",
            )?;
            self.phase = ChildPhase::Authorized;
        }
        if self.phase == ChildPhase::Authorized {
            ensure!(
                accepting && self.stop_at.is_none() && Instant::now() < self.deadline,
                "child authorization revoked before EXEC"
            );
            authorize(&self.request)?;
            ensure!(
                self.stop_at.is_none() && Instant::now() < self.deadline,
                "child preparation deadline expired during launch verification"
            );
            match self
                .input
                .as_mut()
                .context("missing child EXEC gate")?
                .write(b"EXEC\n")
            {
                Ok(5) => {}
                Ok(_) => bail!("incomplete child EXEC authorization"),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e.into()),
            }
            self.input.take();
            self.output.take();
            // Recorded after the effect, bounded and retried; a refusal never kills the child.
            self.phase = ChildPhase::Running;
            self.owes_record = true;
        }
        if let Some(start) = self.stop_at {
            if self.phase == ChildPhase::Running {
                self.drain.notify()?;
                self.phase = ChildPhase::Draining;
                self.owes_record = true;
            }
            if start.elapsed() >= Duration::from_millis(options.drain_timeout_ms) && !self.term_sent
            {
                self.owned.signal(libc::SIGTERM)?;
                self.term_sent = true;
            }
            if start.elapsed()
                >= Duration::from_millis(
                    options
                        .drain_timeout_ms
                        .saturating_add(options.term_grace_ms),
                )
                && !self.kill_sent
            {
                self.owned.signal(libc::SIGKILL)?;
                self.kill_sent = true;
            }
            ensure!(
                start.elapsed()
                    < Duration::from_millis(
                        options
                            .drain_timeout_ms
                            .saturating_add(options.term_grace_ms)
                            .saturating_add(options.release_confirm_timeout_ms)
                    ),
                "child release remains uncertain after termination"
            );
        }
        Ok(())
    }
}
