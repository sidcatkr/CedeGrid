use super::*;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::DirBuilderExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "linux")]
use std::os::fd::FromRawFd;

/// Direct-child ownership and reaping stay serialized through &mut self.
/// A process cannot be reaped between identity verification and pidfd_open.
struct OwnedChild {
    child: Child,
    pidfd: Option<OwnedFd>,
    reaped: bool,
    handle_detail: String,
}

/// What a placement release did: threads put back on the scope, and those whose identity could
/// not be confirmed around the call (006 FR-007b).
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct ThreadRelease {
    done: usize,
    /// Called, but the thread or the member failed the check after the call.
    misdirected: Vec<u32>,
    /// The kernel refused the call; the thread stays where it is.
    refused: Vec<u32>,
}

/// Signal zero through a pidfd: whether the process or thread it holds is alive.
#[cfg(target_os = "linux")]
fn pidfd_alive(fd: i32) -> bool {
    // SAFETY: a probe through an owned descriptor; signal zero sends nothing.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd,
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        ) == 0
    }
}

/// Forces the `/proc` start-time path of the thread-ID call on a kernel with thread pidfds, so
/// both paths can be checked on one host (003 FR-043); for tests and native gates only.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const FORCE_PROC_THREADS: &str = "CEDEGRID_TEST_FORCE_PROC_THREADS";

/// Whether thread pidfds may fix a thread's identity, given the test and gate switch's value.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn thread_pidfds_allowed(switch: Option<&std::ffi::OsStr>) -> bool {
    switch != Some(std::ffi::OsStr::new("1"))
}

/// Where the thread-ID call reads a member and its threads: the host's `/proc`, or a fake
/// root in tests. Without `pidfds`, every thread's identity is its start time.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug)]
struct ThreadSource {
    proc: PathBuf,
    pidfds: bool,
}
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ThreadSource {
    /// The host's `/proc`, with thread pidfds unless `CEDEGRID_TEST_FORCE_PROC_THREADS=1`.
    fn host() -> Self {
        static PIDFDS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        Self {
            proc: PathBuf::from("/proc"),
            pidfds: *PIDFDS.get_or_init(|| {
                thread_pidfds_allowed(std::env::var_os(FORCE_PROC_THREADS).as_deref())
            }),
        }
    }
    /// The member's start time in clock ticks, or `None` once its entry is gone.
    fn member_start(&self, pid: u32) -> Option<u64> {
        let stat =
            crate::kernel::read_text_lossy(self.proc.join(pid.to_string()).join("stat")).ok()?;
        crate::kernel::start_time_of(&stat)
    }
    /// The thread IDs the member's `task` directory lists.
    fn tids(&self, pid: u32) -> Result<Vec<u32>> {
        let mut tids = Vec::new();
        for entry in fs::read_dir(self.proc.join(pid.to_string()).join("task"))? {
            if let Some(tid) = entry?
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            {
                tids.push(tid);
            }
        }
        Ok(tids)
    }
    /// A thread's start time in clock ticks, from its entry under the member's `task`.
    fn thread_start(&self, pid: u32, tid: u32) -> Option<u64> {
        let entry = self.proc.join(pid.to_string()).join("task");
        let stat = crate::kernel::read_text_lossy(entry.join(tid.to_string()).join("stat")).ok()?;
        crate::kernel::start_time_of(&stat)
    }
}

/// One thread of a verified member, its identity fixed before a call that takes only its
/// thread ID: a thread pidfd where the kernel has them (Linux 6.9 and later), else its start
/// time under the member's `/proc/<pid>/task`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
enum ThreadIdentity {
    #[cfg(target_os = "linux")]
    Pidfd(OwnedFd),
    Start(u64),
}
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ThreadIdentity {
    /// The identity of thread `tid` of member `pid`, or `None` when it is gone or is not this
    /// member's.
    fn fix(source: &ThreadSource, pid: u32, tid: u32) -> Option<Self> {
        #[cfg(target_os = "linux")]
        if source.pidfds {
            // PIDFD_THREAD is O_EXCL; a kernel before 6.9 refuses it, and the start time
            // stands in.
            // SAFETY: opens a new descriptor or fails; no other state changes.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, tid, libc::O_EXCL as u32) };
            if fd >= 0 {
                // SAFETY: a successful syscall returns a newly owned descriptor.
                let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
                // Still listed under this member once the handle is held.
                source.thread_start(pid, tid)?;
                return pidfd_alive(fd.as_raw_fd()).then_some(Self::Pidfd(fd));
            }
        }
        let start = source.thread_start(pid, tid)?;
        // Still listed under this member, with the same start time, once it is held.
        (source.thread_start(pid, tid)? == start).then_some(Self::Start(start))
    }
    /// Whether the same thread is still alive under the member after the call.
    fn still(&self, source: &ThreadSource, pid: u32, tid: u32) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Self::Pidfd(fd) => {
                pidfd_alive(fd.as_raw_fd()) && source.thread_start(pid, tid).is_some()
            }
            Self::Start(start) => source.thread_start(pid, tid) == Some(*start),
        }
    }
}

/// The path [`ThreadIdentity::fix`] takes on this host, probed once with this thread's own
/// thread pidfd: a kernel before 6.9 refuses `PIDFD_THREAD`.
#[cfg(target_os = "linux")]
pub(super) fn thread_identity() -> &'static str {
    static PATH: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        if !ThreadSource::host().pidfds {
            return "proc_start_time";
        }
        // SAFETY: gettid has no preconditions; pidfd_open opens a new descriptor or fails.
        let fd =
            unsafe { libc::syscall(libc::SYS_pidfd_open, libc::gettid(), libc::O_EXCL as u32) };
        if fd < 0 {
            return "proc_start_time";
        }
        // SAFETY: a successful syscall returns a newly owned descriptor, closed here.
        drop(unsafe { OwnedFd::from_raw_fd(fd as i32) });
        "thread_pidfd"
    })
}

/// What a caller's step did with one thread whose identity was fixed.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum ThreadStep {
    /// No call was needed: the thread is left as it is.
    Left,
    /// The call was made and the kernel took it.
    Made,
    /// The call, or a read before it, failed: nothing was changed.
    Failed(String),
}

/// One member's threads after a thread-ID call, in the order its `task` directory lists them.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Default, PartialEq, Eq)]
struct ThreadPass {
    /// Called, and the same thread and member were there after the call.
    done: Vec<u32>,
    /// Called, but a check after the call failed: possibly misdirected.
    misdirected: Vec<u32>,
    /// The step failed, with its reason.
    failed: Vec<(u32, String)>,
}

/// Principle I's rule for calls that take only a thread ID, for one member. `member` must show
/// it alive and still the run's before each call. Each thread the member's `task` directory
/// lists, and `skip` does not hold, has its identity fixed before `step` makes the call; after
/// a call, the same thread and the member are checked again. An error from `step`, or a member
/// that is no longer the run's, ends the pass, and what it did so far stays in `pass`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn thread_id_call(
    source: &ThreadSource,
    pid: u32,
    member: impl Fn() -> bool,
    skip: &std::collections::BTreeSet<u32>,
    pass: &mut ThreadPass,
    mut step: impl FnMut(u32) -> Result<ThreadStep>,
) -> Result<()> {
    ensure!(member(), "the member is gone or is no longer this run's");
    for tid in source.tids(pid)? {
        if skip.contains(&tid) {
            continue;
        }
        let Some(thread) = ThreadIdentity::fix(source, pid, tid) else {
            continue;
        };
        ensure!(member(), "the member is gone or is no longer this run's");
        match step(tid)? {
            ThreadStep::Left => {}
            ThreadStep::Failed(reason) => pass.failed.push((tid, reason)),
            ThreadStep::Made if thread.still(source, pid, tid) && member() => pass.done.push(tid),
            ThreadStep::Made => pass.misdirected.push(tid),
        }
    }
    Ok(())
}

impl OwnedChild {
    fn new(child: Child) -> Self {
        Self {
            child,
            pidfd: None,
            reaped: false,
            handle_detail: "verified unreaped direct-child fallback".into(),
        }
    }
    fn acquire_handle(&mut self) -> Result<()> {
        #[cfg(target_os = "linux")]
        self.acquire_handle_with(|pid| {
            // SAFETY: owned unreaped direct child; no concurrent waiter exists.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: successful syscall returns a newly owned descriptor.
            let handle = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            // Signal zero is a non-destructive permission/interface probe
            // against this owned gate, before any workload is authorized.
            let permitted = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    handle.as_raw_fd(),
                    0,
                    std::ptr::null::<libc::siginfo_t>(),
                    0u32,
                )
            };
            if permitted != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(handle)
        })?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    fn acquire_handle_with(&mut self, open: impl FnOnce(u32) -> io::Result<OwnedFd>) -> Result<()> {
        ensure!(
            !self.reaped && self.pidfd.is_none(),
            "handle acquisition must precede reaping"
        );
        match open(self.child.id()) {
            Ok(fd) => {
                self.pidfd = Some(fd);
                self.handle_detail = "linux_pidfd".into();
            }
            Err(error) => {
                ensure!(
                    matches!(
                        error.raw_os_error(),
                        Some(libc::ENOSYS | libc::EINVAL | libc::EPERM | libc::EACCES)
                    ),
                    "pidfd acquisition failed for owned child: {error}"
                );
                self.handle_detail =
                    format!("verified unreaped direct-child fallback: pidfd unavailable ({error})");
            }
        }
        Ok(())
    }
    /// Puts every thread of this unreaped leader on `cpus`, under the constitution's rule for
    /// calls that take only a thread ID (006 FR-007b). The leader is alive before the calls
    /// (its pidfd, or unreaped where there is none). Each thread's identity is fixed by a
    /// thread pidfd where the kernel has them, else by its entry under this leader's
    /// `/proc/<pid>/task` with its start time, and checked the same way after the call.
    #[cfg(target_os = "linux")]
    fn release_threads(&mut self, cpus: &[u32]) -> Result<ThreadRelease> {
        ensure!(!self.reaped, "refusing to touch a reaped leader");
        if let Some(fd) = self.pidfd.as_ref() {
            ensure!(
                pidfd_alive(fd.as_raw_fd()),
                "the leader ended before its placement release"
            );
        }
        let pid = self.child.id();
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        for id in cpus {
            ensure!(
                (*id as usize) < libc::CPU_SETSIZE as usize,
                "CPU affinity exceeds supported native mask"
            );
            // SAFETY: the index is within the set's size.
            unsafe { libc::CPU_SET(*id as usize, &mut set) };
        }
        ensure!(!cpus.is_empty(), "empty scope for the placement release");
        let mut pass = ThreadPass::default();
        // An unreaped leader's PID cannot be reused, so the checks above stand for the member.
        thread_id_call(
            &ThreadSource::host(),
            pid,
            || true,
            &std::collections::BTreeSet::new(),
            &mut pass,
            |tid| {
                // SAFETY: a valid set for a thread of this leader whose identity was just fixed.
                let rc = unsafe {
                    libc::sched_setaffinity(tid as libc::pid_t, std::mem::size_of_val(&set), &set)
                };
                Ok(if rc == 0 {
                    ThreadStep::Made
                } else {
                    ThreadStep::Failed(io::Error::last_os_error().to_string())
                })
            },
        )?;
        Ok(ThreadRelease {
            done: pass.done.len(),
            misdirected: pass.misdirected,
            refused: pass.failed.into_iter().map(|(tid, _)| tid).collect(),
        })
    }
    fn signal(&mut self, signal: i32) -> Result<()> {
        ensure!(!self.reaped, "refusing to signal a reaped child");
        #[cfg(target_os = "linux")]
        if let Some(fd) = self.pidfd.as_ref() {
            // SAFETY: handle denotes the owned child; no PID lookup is used.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0u32,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            bail!("pidfd signal failed; no numeric PID fallback after handle acquisition: {err}");
        }
        // SAFETY: only this owner can reap this direct child, SIGCHLD is normal,
        // and try_wait marks reaped before another signal can be attempted.
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(err.into());
            }
        }
        Ok(())
    }
    fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        #[cfg(target_os = "linux")]
        if let Some(fd) = self.pidfd.as_ref() {
            let mut item = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: read-only lifecycle observation through this child's stable handle.
            let ready = unsafe { libc::poll(&mut item, 1, 0) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(error.into());
            }
            ensure!(
                item.revents & (libc::POLLERR | libc::POLLNVAL) == 0,
                "pidfd lifecycle observation failed"
            );
            if ready == 0 {
                return Ok(None);
            }
        }
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }
    fn kill_and_confirm(&mut self, timeout: Duration) -> Result<()> {
        if self.reaped {
            return Ok(());
        }
        self.signal(libc::SIGKILL)?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .context("release confirmation timeout is too large")?;
        loop {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "owned child exit remains unconfirmed after SIGKILL"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn check_reaping_policy() -> Result<()> {
    // SAFETY: read-only query to a correctly sized initialized sigaction.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) };
    ensure!(
        rc == 0,
        "cannot inspect SIGCHLD policy: {}",
        io::Error::last_os_error()
    );
    ensure!(
        action.sa_sigaction == libc::SIG_DFL && action.sa_flags & libc::SA_NOCLDWAIT == 0,
        "supervision requires default SIGCHLD and exclusive direct-child reaping"
    );
    Ok(())
}

fn clear_nonblocking(fd: i32) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    ensure!(
        flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } == 0,
        "cannot restore blocking log pipe"
    );
    Ok(())
}
fn set_nonblocking(fd: i32) -> Result<()> {
    // SAFETY: these descriptors belong to supervisor-owned protocol pipes.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    ensure!(flags >= 0, "cannot read protocol descriptor flags");
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    ensure!(rc == 0, "cannot make protocol pipe nonblocking");
    Ok(())
}
fn wait_ready(fd: i32, events: i16, deadline: Instant) -> Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "launch preparation deadline exceeded");
        let mut item = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: poll receives one valid initialized element.
        let rc = unsafe { libc::poll(&mut item, 1, remaining.as_millis().min(100) as i32 + 1) };
        if rc > 0 {
            return Ok(());
        }
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error().into());
        }
    }
}
fn write_deadline(
    pipe: &mut (impl Write + AsRawFd),
    bytes: &[u8],
    deadline: Instant,
) -> Result<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        ensure!(
            Instant::now() < deadline,
            "launch preparation deadline exceeded"
        );
        match pipe.write(&bytes[offset..]) {
            Ok(0) => bail!("worker gate closed its input"),
            Ok(n) => offset += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait_ready(pipe.as_raw_fd(), libc::POLLOUT, deadline)?
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
fn read_identity(pipe: &mut (impl Read + AsRawFd), deadline: Instant) -> Result<ProcessIdentity> {
    let mut bytes = Vec::new();
    let mut buf = [0; 1024];
    loop {
        ensure!(
            Instant::now() < deadline,
            "launch preparation deadline exceeded"
        );
        match pipe.read(&mut buf) {
            Ok(0) => bail!("worker gate exited before identity verification"),
            Ok(n) => {
                bytes.extend_from_slice(&buf[..n]);
                ensure!(bytes.len() <= 65_536, "oversized gate identity response");
                if let Some(end) = bytes.iter().position(|b| *b == b'\n') {
                    ensure!(
                        end + 1 == bytes.len(),
                        "unexpected trailing gate protocol data"
                    );
                    return serde_json::from_slice(&bytes[..end]).context("invalid gate identity");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait_ready(pipe.as_raw_fd(), libc::POLLIN, deadline)?
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

struct DrainDirectory {
    path: PathBuf,
}
impl DrainDirectory {
    fn new() -> Result<Self> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        Self::with_nonce(&std::env::temp_dir(), nonce)
    }
    fn with_nonce(parent: &Path, nonce: u128) -> Result<Self> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);
        Self::create_with_candidates(|| {
            // Wall-clock nanoseconds are not unique on every platform. This
            // sequence separates concurrent launches even at a frozen clock.
            // A plain CAS loop: `fetch_update` is deprecated on current stable
            // and its replacement is newer than the MSRV.
            let mut current = NEXT_DIRECTORY.load(Ordering::Relaxed);
            let sequence = loop {
                let next = current
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("drain directory sequence exhausted"))?;
                match NEXT_DIRECTORY.compare_exchange_weak(
                    current,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(previous) => break previous,
                    Err(actual) => current = actual,
                }
            };
            Ok(parent.join(format!(
                "cedegrid-drain-{}-{nonce}-{sequence}",
                std::process::id()
            )))
        })
    }
    fn create_with_candidates(mut candidate: impl FnMut() -> Result<PathBuf>) -> Result<Self> {
        for _ in 0..64 {
            let path = candidate()?;
            let mut builder = fs::DirBuilder::new();
            match builder.mode(0o700).create(&path) {
                // Ownership is established only by a successful atomic mkdir.
                Ok(()) => return Ok(Self { path }),
                // Existing directories/files/symlinks are never opened,
                // removed, reused, or modified. Retry with a fresh sequence.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        bail!("could not allocate a private drain directory after name collisions")
    }
    fn file(&self) -> PathBuf {
        self.path.join("drain")
    }
    fn notify(&self) -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.file())?;
        file.write_all(b"drain\n")?;
        Ok(())
    }
}
impl Drop for DrainDirectory {
    fn drop(&mut self) {
        // Only known owned entries; no recursive deletion or traversal.
        let _ = fs::remove_file(self.file());
        crate::actuation::remove_target_files(&self.path);
        let _ = fs::remove_dir(&self.path);
    }
}

struct OutputCapture {
    /// Each stream's reader, and whether the stream has ended.
    readers: Vec<(
        std::thread::JoinHandle<CaptureEnd>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    )>,
}

/// A stream that says, outside its reader's thread, when it has ended.
struct EndSeen<R> {
    inner: R,
    ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl<R: Read> Read for EndSeen<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer);
        match &read {
            Ok(0) => self.ended.store(true, std::sync::atomic::Ordering::SeqCst),
            Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                self.ended.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
        read
    }
}

/// How a capture of one stream ended: what its files hold, what it holds in the spool ledger,
/// what it never wrote, and the first error.
#[derive(Debug, Default)]
struct CaptureEnd {
    /// Bytes the stream's files hold, rotated ones included.
    retained: u64,
    /// The stream's spool charge: each rotated file's size and the current file's reservation.
    reserved: u64,
    /// Bytes the current file holds.
    current: u64,
    dropped: u64,
    error: Option<String>,
}

/// One captured stream's files: the current one, then the rotated ones, newest first.
trait StreamFiles: Send {
    /// Append to the current file.
    fn append(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Make the current file the newest rotated one, remove the one past `keep`, and start an
    /// empty current file.
    fn rotate(&mut self) -> Result<()>;
}

/// One captured stream's spool charge.
trait StreamCharge: Send {
    /// Charge more bytes to the current file.
    fn reserve(&mut self, bytes: u64) -> Result<()>;
    /// After a rotation, each file's charge, newest first: the new current file's, then each
    /// rotated file's size. A rotation only moves charge.
    fn rotated(&mut self, sizes: &[u64]) -> Result<()>;
}

impl StreamCharge for Option<crate::publication::CaptureCharge> {
    fn reserve(&mut self, bytes: u64) -> Result<()> {
        self.as_ref().map_or(Ok(()), |charge| charge.reserve(bytes))
    }
    fn rotated(&mut self, sizes: &[u64]) -> Result<()> {
        self.as_ref()
            .map_or(Ok(()), |charge| charge.settle_rotation(sizes))
    }
}

/// A stream's files in the attempt directory: `<name>`, then `<name>.1` up to
/// `<name>.<keep - 1>`, newest first (003 FR-016).
struct RotatingFiles {
    directory: PathBuf,
    name: String,
    keep: u32,
    file: File,
    /// How many rotated files exist.
    rotated: u32,
}

impl RotatingFiles {
    fn create(directory: &Path, name: &str, keep: u32) -> Result<Self> {
        Ok(Self {
            directory: directory.to_owned(),
            name: name.to_owned(),
            keep,
            file: new_log_file(&directory.join(name))?,
            rotated: 0,
        })
    }
    fn path(&self, index: u32) -> PathBuf {
        match index {
            0 => self.directory.join(&self.name),
            _ => self.directory.join(format!("{}.{index}", self.name)),
        }
    }
    /// Flush every kept file and the directory to disk once the capture ends, so the files a
    /// rotation removed are gone for good before their charge is released. A rotation itself
    /// never waits for the disk.
    fn sync(&self) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        self.file.sync_all()?;
        for index in 1..=self.rotated {
            // A run's code can put a link or a FIFO at a rotated file's name. The open neither
            // follows the one nor waits on the other, and only a regular file is flushed.
            let rotated = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(self.path(index));
            match rotated {
                Ok(file) if file.metadata()?.is_file() => file.sync_all()?,
                Ok(_) => {}
                Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {}
                Err(error) => return Err(error),
            }
        }
        File::open(&self.directory)?.sync_all()
    }
}

fn new_log_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

impl StreamFiles for RotatingFiles {
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)
    }
    fn rotate(&mut self) -> Result<()> {
        for index in (0..=self.rotated).rev() {
            if index + 1 >= self.keep {
                fs::remove_file(self.path(index))?;
            } else {
                fs::rename(self.path(index), self.path(index + 1))?;
            }
        }
        self.rotated = (self.rotated + 1).min(self.keep - 1);
        self.file = new_log_file(&self.path(0))?;
        Ok(())
    }
}

/// Read output the log writer has not taken yet. When it holds more than its bound, the
/// oldest chunk is dropped, so a slow disk or ledger never holds up the read side.
#[derive(Default)]
struct Backlog {
    chunks: std::collections::VecDeque<Vec<u8>>,
    bytes: u64,
    /// Bytes dropped from the front, or as read once the writer stopped.
    dropped: u64,
    /// The pipe reached its end or failed.
    closed: bool,
    /// The writer stopped keeping output.
    stopped: bool,
}

/// The backlog, even if a writer panicked while it held it: its fields stay consistent.
fn locked(backlog: &std::sync::Mutex<Backlog>) -> std::sync::MutexGuard<'_, Backlog> {
    backlog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The most read output that waits for a slow disk or ledger before the oldest is dropped.
const BACKLOG_BYTES: u64 = 4 * 1024 * 1024;
/// The size of one read and of one backlog chunk.
const READ_BYTES: usize = 16384;

/// Read the workload's pipe to its end whatever happens to the log: the read side never
/// closes early or waits for the disk, so a workload never gets SIGPIPE or blocks because of
/// log retention. A writer thread keeps the latest output in files that rotate at
/// `limits.max_bytes`, `limits.keep` of them, and reserves spool first, in chunks of 1 MiB
/// and up. Output
/// it has not taken waits in a backlog of at most `backlog` bytes, whose oldest chunk is
/// dropped when it is full. After a reserve, write or rotation error the rest is read and
/// dropped.
fn drain_pipe(
    reader: &mut dyn Read,
    files: &mut dyn StreamFiles,
    limits: crate::config::LogsConfig,
    charge: &mut dyn StreamCharge,
    backlog: u64,
) -> CaptureEnd {
    let shared = (
        std::sync::Mutex::new(Backlog::default()),
        std::sync::Condvar::new(),
    );
    let lock = || locked(&shared.0);
    let mut read_error = None;
    let mut end = std::thread::scope(|scope| {
        let writer = std::thread::Builder::new()
            .name("cedegrid-log-write".into())
            .spawn_scoped(scope, || write_backlog(&shared, files, limits, charge));
        let writer = match writer {
            Ok(writer) => Ok(writer),
            Err(error) => {
                lock().stopped = true;
                Err(format!("starting the log writer: {error}"))
            }
        };
        let mut buffer = [0; READ_BYTES];
        loop {
            let n = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // A pseudo-terminal's master reads EIO once every slave is closed: the end.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => {
                    read_error = Some(format!("reading output: {error}"));
                    break;
                }
            };
            let mut queue = lock();
            if queue.stopped {
                queue.dropped += n as u64;
                continue;
            }
            match queue.chunks.back_mut() {
                Some(last) if last.len() + n <= READ_BYTES => {
                    last.extend_from_slice(&buffer[..n]);
                }
                _ => {
                    let mut chunk = Vec::with_capacity(READ_BYTES);
                    chunk.extend_from_slice(&buffer[..n]);
                    queue.chunks.push_back(chunk);
                }
            }
            queue.bytes += n as u64;
            while queue.bytes > backlog {
                let Some(oldest) = queue.chunks.pop_front() else {
                    break;
                };
                queue.bytes -= oldest.len() as u64;
                queue.dropped += oldest.len() as u64;
            }
            drop(queue);
            shared.1.notify_one();
        }
        lock().closed = true;
        shared.1.notify_one();
        match writer {
            Ok(writer) => writer.join().unwrap_or_else(|_| CaptureEnd {
                error: Some("the log writer panicked".into()),
                ..CaptureEnd::default()
            }),
            Err(error) => CaptureEnd {
                error: Some(error),
                ..CaptureEnd::default()
            },
        }
    });
    // What a writer that stopped early left in the backlog was never written either.
    let queue = lock();
    end.dropped += queue.dropped + queue.bytes;
    drop(queue);
    if end.error.is_none() {
        end.error = read_error;
    }
    end
}

/// The log writer: takes chunks from the backlog and keeps them until the pipe ends or an
/// error stops it, after which the reader drops what it reads.
fn write_backlog(
    shared: &(std::sync::Mutex<Backlog>, std::sync::Condvar),
    files: &mut dyn StreamFiles,
    limits: crate::config::LogsConfig,
    charge: &mut dyn StreamCharge,
) -> CaptureEnd {
    let mut kept = Kept::default();
    let mut end = CaptureEnd::default();
    loop {
        let chunk = {
            let mut queue = locked(&shared.0);
            loop {
                if let Some(chunk) = queue.chunks.pop_front() {
                    queue.bytes -= chunk.len() as u64;
                    break Some(chunk);
                }
                if queue.closed {
                    break None;
                }
                queue = shared
                    .1
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        if let Err((unwritten, error)) = kept.keep(&chunk, files, limits, charge) {
            end.dropped += unwritten;
            end.error = Some(error);
            let mut queue = locked(&shared.0);
            queue.stopped = true;
            queue.dropped += queue.bytes;
            queue.bytes = 0;
            queue.chunks.clear();
            break;
        }
    }
    let rotated: u64 = kept.rotated.iter().sum();
    end.retained = rotated + kept.written;
    end.reserved = rotated + kept.reserved;
    end.current = kept.written;
    end
}

/// What the log writer has kept: the current file's bytes and charge, and each rotated
/// file's size, newest first.
#[derive(Debug, Default)]
struct Kept {
    written: u64,
    reserved: u64,
    rotated: Vec<u64>,
}

impl Kept {
    /// Write `data`, rotating whenever the current file is full and charging bytes before
    /// they are written. On an error: how much was not written, and why.
    fn keep(
        &mut self,
        mut data: &[u8],
        files: &mut dyn StreamFiles,
        limits: crate::config::LogsConfig,
        charge: &mut dyn StreamCharge,
    ) -> Result<(), (u64, String)> {
        const CHUNK: u64 = 1024 * 1024;
        while !data.is_empty() {
            let left = data.len() as u64;
            if self.written >= limits.max_bytes {
                files
                    .rotate()
                    .map_err(|error| (left, format!("rotating output log: {error:#}")))?;
                let mut rotated = self.rotated.clone();
                rotated.insert(0, self.written);
                let removed = if rotated.len() >= limits.keep as usize {
                    rotated.pop().unwrap_or(0)
                } else {
                    0
                };
                // The removed file's charge becomes the new file's reservation, so a rotation
                // needs no fsync and no quota, and the stream holds at most `keep` files'
                // worth. What the last file leaves unused is released once the capture ends,
                // after the removals are synced.
                let carried = removed;
                let sizes: Vec<u64> = std::iter::once(carried)
                    .chain(rotated.iter().copied())
                    .collect();
                // Until the ledger moves the charge, the old charges stand.
                charge
                    .rotated(&sizes)
                    .map_err(|error| (left, format!("{error:#}")))?;
                *self = Self {
                    written: 0,
                    reserved: carried,
                    rotated,
                };
            }
            let take = left.min(limits.max_bytes - self.written);
            if self.written + take > self.reserved {
                // Doubling chunks keep the ledger commits per file few.
                let chunk = CHUNK
                    .max(take)
                    .max(self.reserved)
                    .min(limits.max_bytes - self.reserved);
                charge
                    .reserve(chunk)
                    .map_err(|error| (left, format!("{error:#}")))?;
                self.reserved += chunk;
            }
            if let Err(error) = files.append(&data[..take as usize]) {
                // The file may hold part of it, so its charge stays.
                self.written += take;
                return Err((left, format!("writing output log: {error}")));
            }
            self.written += take;
            data = &data[take as usize..];
        }
        Ok(())
    }
}

impl OutputCapture {
    fn start(
        output: impl Read + Send + 'static,
        error: impl Read + Send + 'static,
        directory: &Path,
        guard: Option<crate::namespace::NamespaceGuard>,
        publication: Option<crate::publication::NativePublisherSettings>,
        limits: crate::config::LogsConfig,
    ) -> Result<Self> {
        let capture = |reader: Box<dyn Read + Send>, name: &str| -> Result<_> {
            let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut reader = EndSeen {
                inner: reader,
                ended: std::sync::Arc::clone(&ended),
            };
            let mut files = RotatingFiles::create(directory, name, limits.keep)?;
            let guard = guard.clone();
            let mut charge = publication
                .as_ref()
                .map(|settings| {
                    crate::publication::CaptureCharge::new(
                        settings,
                        guard.clone().context("capture namespace missing")?,
                        &directory.join(name),
                    )
                })
                .transpose()?;
            let handle = std::thread::Builder::new()
                .name("cedegrid-log-drain".into())
                .spawn(move || -> CaptureEnd {
                    let _guard = guard;
                    let mut end =
                        drain_pipe(&mut reader, &mut files, limits, &mut charge, BACKLOG_BYTES);
                    // Unused charge is released only after the files and removals are synced.
                    let done =
                        files
                            .sync()
                            .map_err(anyhow::Error::from)
                            .and_then(|()| match &charge {
                                Some(charge) if end.reserved > end.retained => {
                                    charge.settle(end.current)
                                }
                                _ => Ok(()),
                            });
                    if let Err(error) = done
                        && end.error.is_none()
                    {
                        end.error = Some(format!("{error:#}"));
                    }
                    end
                })?;
            Ok((handle, ended))
        };
        Ok(Self {
            readers: vec![
                capture(Box::new(output), "stdout.log")?,
                capture(Box::new(error), "stderr.log")?,
            ],
        })
    }
    /// Wait for both readers; their ends combined. Only a reader that panicked is an error.
    /// A stream's writing end can outlive the run, because its code may have handed it to a
    /// process outside the run's family. So a stream that has not ended within `wait` is
    /// left unfinished and named, and what it reserved stays charged. A stream that has ended
    /// is always waited for: what is left then is writing its backlog to disk, however slow.
    fn finish(self, wait: Duration) -> Result<CaptureEnd> {
        use std::sync::atomic::Ordering;
        let deadline = Instant::now() + wait;
        let mut total = CaptureEnd::default();
        for (reader, ended) in self.readers {
            while !reader.is_finished()
                && (ended.load(Ordering::SeqCst) || Instant::now() < deadline)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            if !reader.is_finished() {
                total.error.get_or_insert_with(|| {
                    "a captured stream was still open after the run ended; its capture was left unfinished".into()
                });
                continue;
            }
            let end = reader
                .join()
                .map_err(|_| anyhow::anyhow!("log drain thread panicked"))?;
            total.retained += end.retained;
            total.reserved += end.reserved;
            total.dropped += end.dropped;
            if total.error.is_none() {
                total.error = end.error;
            }
        }
        Ok(total)
    }
}
include!("../child_supervision.rs");

/// Apply lifecycle commands and return the runtime-step commands for the caller.
fn apply_control_commands(
    commands: Vec<SupervisorCommand>,
    lifecycle: &mut Lifecycle,
    start: Instant,
    polled_at: u64,
) -> Vec<SupervisorCommand> {
    let mut runtime = Vec::new();
    for command in commands {
        let elapsed = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        match command {
            SupervisorCommand::Renew {
                assignment_id,
                generation,
                sequence,
                remaining_ms,
            } => {
                // Invalid/stale grants never cancel an already-started drain.
                if lifecycle
                    .coordinator_renewal(&assignment_id, generation, sequence, elapsed)
                    .is_ok()
                {
                    // Remaining authority may have been read before slow
                    // telemetry inside poll. Anchoring it at poll entry
                    // never extends that grant by the observation delay.
                    lifecycle.cap_lease_remaining(polled_at, remaining_ms);
                }
            }
            // A raise is renewed by the agent every interval. It ends with the run's authority
            // and with the agent, without waiting for a line that may never come (006 FR-018).
            SupervisorCommand::Drain => {
                lifecycle.request_drain(elapsed);
                runtime.push(SupervisorCommand::Nice { value: None });
            }
            SupervisorCommand::Terminate => {
                lifecycle.force_terminate(elapsed);
                runtime.push(SupervisorCommand::Nice { value: None });
            }
            SupervisorCommand::AgentLost => {
                lifecycle.agent_failed(elapsed);
                runtime.push(SupervisorCommand::Nice { value: None });
            }
            command @ (SupervisorCommand::Adjust { .. }
            | SupervisorCommand::Query
            | SupervisorCommand::Allowance { .. }
            | SupervisorCommand::Oom { .. }
            | SupervisorCommand::Nice { .. }
            | SupervisorCommand::Cores { .. }
            | SupervisorCommand::SaveProgress) => runtime.push(command),
        }
    }
    runtime
}

type HostDescendants = super::family::Descendants<super::family::HostSource>;

/// The owned family seen by an actuator: the leader through its owned handle, running
/// mediated children through theirs, and verified descendants through their pidfds.
struct OwnedFamily<'a> {
    leader: &'a mut OwnedChild,
    identity: &'a ProcessIdentity,
    children: Option<&'a mut ChildServer>,
    descendants: &'a mut HostDescendants,
    meter: &'a mut crate::actuation::CpuMeter,
}
impl OwnedFamily<'_> {
    /// The verified members whose children are this run's descendants.
    fn roots(&self) -> Vec<u32> {
        let mut roots = Vec::new();
        if !self.leader.reaped {
            roots.push(self.identity.pid);
        }
        if let Some(children) = &self.children {
            roots.extend(children.running_identities().iter().map(|id| id.pid));
        }
        roots
    }
    /// Every gate the supervisor spawned and has not reaped: never an orphan.
    fn gates(&self) -> std::collections::BTreeSet<u32> {
        let mut gates = self
            .children
            .as_ref()
            .map(|children| children.gate_pids())
            .unwrap_or_default();
        if !self.leader.reaped {
            gates.insert(self.leader.child.id());
        }
        gates
    }
    /// Find and verify new descendants, reap exited orphans by PID, and return the family
    /// as reported (FR-083).
    fn discover(&mut self) -> Result<FamilyReport> {
        let (roots, gates) = (self.roots(), self.gates());
        self.descendants.discover(&roots, &gates)?;
        self.descendants.reap_orphans(&gates)?;
        Ok(FamilyReport {
            leader: u64::from(!self.leader.reaped),
            sdk_children: self
                .children
                .as_ref()
                .map_or(0, |children| children.running_identities().len() as u64),
            descendants: self.descendants.reported(),
            uid: self.descendants.ids().0,
            gid: self.descendants.ids().1,
        })
    }
    /// The family as it stands, without discovery, for a report right after a stop pass.
    fn report(&self) -> FamilyReport {
        FamilyReport {
            leader: u64::from(!self.leader.reaped),
            sdk_children: self
                .children
                .as_ref()
                .map_or(0, |children| children.running_identities().len() as u64),
            descendants: self.descendants.reported(),
            uid: self.descendants.ids().0,
            gid: self.descendants.ids().1,
        }
    }
}
impl Family for OwnedFamily<'_> {
    fn identities(&self) -> Vec<ProcessIdentity> {
        let mut identities = Vec::new();
        if !self.leader.reaped {
            identities.push(self.identity.clone());
        }
        if let Some(children) = &self.children {
            identities.extend(children.running_identities());
        }
        identities.extend(self.descendants.members().map(|member| ProcessIdentity {
            pid: member.pid,
            boot_id: self.identity.boot_id.clone(),
            start_time: member.start_time,
            assignment_id: self.identity.assignment_id.clone(),
            generation: self.identity.generation,
        }));
        identities
    }
    fn signal(&mut self, signal: i32) -> Result<()> {
        // Every member gets the signal; the first failure is returned after the rest.
        let leader = if self.leader.reaped {
            Ok(())
        } else {
            self.leader.signal(signal)
        };
        let children = match self.children.as_mut() {
            Some(children) => children.signal_running(signal),
            None => Ok(()),
        };
        // A stop also finds members forked meanwhile; its discovery errors hold (FR-086).
        let descendants = if signal == libc::SIGSTOP {
            let (roots, gates) = (self.roots(), self.gates());
            self.descendants.stop(&roots, &gates)
        } else {
            self.descendants.signal(signal)
        };
        leader.and(children).and(descendants)
    }
    fn cpu_time(&mut self) -> Option<Duration> {
        let pids: Vec<u32> = self.identities().iter().map(|id| id.pid).collect();
        self.meter.read(&pids)
    }
}

/// The cap or hint targets applied per resource.
fn applied_targets(
    contention: &crate::contention::AllocationContention,
) -> std::collections::BTreeMap<crate::contention::ResourceKey, u64> {
    contention
        .applied
        .iter()
        .filter(|(_, step)| step.step != crate::contention::YieldStep::None)
        .filter_map(|(key, step)| step.target.map(|target| (key.clone(), target)))
        .collect()
}

/// The actuator's catalog code for each applied resource and for RAM.
fn step_codes(
    actuator: &dyn Actuator,
    contention: &crate::contention::AllocationContention,
) -> std::collections::BTreeMap<crate::contention::ResourceKey, String> {
    contention
        .applied
        .keys()
        .cloned()
        .chain([crate::contention::ResourceKey::Ram])
        .filter_map(|key| {
            actuator
                .step_code(key.kind())
                .map(|code| (key, code.to_owned()))
        })
        .collect()
}

/// Apply `adjust` and answer `query` commands. Unavailable or refused steps are
/// reported, never forced (FR-011); actuation errors mark the step unavailable.
#[allow(clippy::too_many_arguments)]
fn apply_runtime_commands(
    commands: Vec<SupervisorCommand>,
    request: &LaunchRequest,
    record: &ExecutionRecord,
    lifecycle: &mut Lifecycle,
    elapsed: u64,
    actuator: &mut dyn Actuator,
    family: &mut OwnedFamily<'_>,
    oom: &mut OomMarks,
    nice: &mut NiceRaise,
    cores: &mut CoreHold,
    contention: &mut crate::contention::AllocationContention,
    targets: &mut crate::actuation::TargetChannel,
    directories: &[PathBuf],
    journal: &dyn ExecutionJournal,
    outstanding: &mut Outstanding,
    control: &mut dyn SupervisorControl,
    (hint_ready, observes_drain): (bool, bool),
    leader_exited: bool,
    (outside_family, outside_reason, family_report): (u64, Option<OutsideReason>, &FamilyReport),
) {
    use crate::contention::{ResourceKind, StepRequest, YieldCause, YieldStep};
    for command in commands {
        match command {
            SupervisorCommand::Adjust {
                sequence,
                resources,
            } => {
                if sequence <= contention.sequence {
                    continue;
                }
                let mut applied = std::collections::BTreeMap::new();
                let mut unavailable = std::collections::BTreeMap::new();
                let mut details = Vec::new();
                let mut hints_changed = false;
                for (key, mut wanted) in resources {
                    let kind = key.kind();
                    // A Guaranteed CPU cap never goes below the request, nor does
                    // a Guaranteed RAM cap (FR-024).
                    let floor = match kind {
                        ResourceKind::Cpu
                            if matches!(wanted.step, YieldStep::Cap | YieldStep::Hint) =>
                        {
                            Some(request.resources.cpu_millicores)
                        }
                        ResourceKind::Ram if wanted.step == YieldStep::Cap => {
                            Some(request.resources.ram_mib)
                        }
                        _ => None,
                    };
                    if request.class == AllocationClass::Guaranteed
                        && let Some(floor) = floor
                    {
                        wanted.target = wanted.target.map(|target| target.max(floor));
                    }
                    let current = contention
                        .applied
                        .get(&key)
                        .map_or(YieldStep::None, |s| s.step);
                    // Any other step ends this resource's hint.
                    if wanted.step != YieldStep::Hint {
                        hints_changed |= targets.set(key.clone(), None);
                    }
                    if wanted.step >= YieldStep::Drain {
                        // Guaranteed work drains only for a floor or envelope
                        // breach or an operator drain (supervisor-control contract).
                        // A Guaranteed envelope drain is for memory only (FR-024).
                        let permitted = request.class == AllocationClass::Opportunistic
                            || match wanted.cause {
                                YieldCause::FloorBreach | YieldCause::OperatorDrain => true,
                                YieldCause::EnvelopeBreach => kind.is_memory(),
                                _ => false,
                            };
                        if permitted && lifecycle.phase == LifecyclePhase::Running {
                            // The critical floor path skips the drain-file wait
                            // for a worker that does not poll it (FR-063).
                            let step = if wanted.step == YieldStep::Terminate
                                && wanted.cause == YieldCause::FloorBreach
                            {
                                lifecycle.request_terminate(elapsed);
                                YieldStep::Terminate
                            } else {
                                lifecycle.request_drain(elapsed);
                                YieldStep::Drain
                            };
                            applied.insert(key.clone(), step);
                            contention.applied.insert(key, wanted);
                        } else {
                            unavailable
                                .entry(key.clone())
                                .or_insert_with(Vec::new)
                                .push(wanted.step);
                            applied.insert(key, current);
                        }
                        continue;
                    }
                    if lifecycle.phase != LifecyclePhase::Running {
                        details.push(format!(
                            "{key}: drain in progress; runtime steps are released"
                        ));
                        applied.insert(key, current);
                        continue;
                    }
                    // The leader's exit started the children's drain and released the steps;
                    // a new step could stop a child that must see its drain file.
                    if leader_exited {
                        details.push(format!(
                            "{key}: the leader has exited; its children are draining"
                        ));
                        applied.insert(key, current);
                        continue;
                    }
                    if wanted.step == YieldStep::Hint {
                        // Only a worker that acknowledged the channel can take a
                        // hint; the file has no GPU compute target.
                        if kind == ResourceKind::GpuCompute
                            || !crate::actuation::TargetChannel::acknowledged(directories)
                        {
                            unavailable
                                .entry(key.clone())
                                .or_insert_with(Vec::new)
                                .push(YieldStep::Hint);
                            applied.insert(key, current);
                            continue;
                        }
                        // A CPU hint keeps CPU capped at the target while the worker
                        // adapts; a RAM cap already held only stops growth and stays.
                        let runtime = if kind == ResourceKind::Cpu
                            && !actuator.unavailable(kind).contains(&YieldStep::Cap)
                        {
                            YieldStep::Cap
                        } else {
                            YieldStep::None
                        };
                        let held =
                            kind == ResourceKind::Ram && actuator.applied_target(kind).is_some();
                        let result = if held {
                            Ok(YieldStep::Cap)
                        } else {
                            actuator.apply(family, kind, runtime, wanted.target)
                        };
                        if let Err(error) = result {
                            details.push(format!("{key} Hint: {error:#}"));
                            unavailable
                                .entry(key.clone())
                                .or_insert_with(Vec::new)
                                .push(YieldStep::Hint);
                            applied.insert(key, current);
                            continue;
                        }
                        hints_changed |= targets.set_hint(
                            key.clone(),
                            wanted.target.unwrap_or(0),
                            wanted.deadline_ms,
                        );
                        applied.insert(key.clone(), YieldStep::Hint);
                        contention.applied.insert(key, wanted);
                        continue;
                    }
                    if wanted.step != YieldStep::None
                        && actuator.unavailable(kind).contains(&wanted.step)
                    {
                        unavailable
                            .entry(key.clone())
                            .or_insert_with(Vec::new)
                            .push(wanted.step);
                        applied.insert(key, current);
                        continue;
                    }
                    match actuator.apply(family, kind, wanted.step, wanted.target) {
                        Ok(step) => {
                            if let Some(note) = actuator.take_detail() {
                                details.push(format!("{key}: {note}"));
                            }
                            // A cap held above its target only stops growth: the
                            // next step frees the rest.
                            if step == YieldStep::Cap && actuator.step_code(kind).is_some() {
                                unavailable
                                    .entry(key.clone())
                                    .or_insert_with(Vec::new)
                                    .push(YieldStep::Cap);
                            }
                            applied.insert(key.clone(), step);
                            if step == YieldStep::None {
                                contention.applied.remove(&key);
                            } else {
                                contention.applied.insert(
                                    key,
                                    StepRequest {
                                        step,
                                        target: actuator.applied_target(kind).or(wanted.target),
                                        cause: wanted.cause,
                                        deadline_ms: None,
                                    },
                                );
                            }
                        }
                        Err(error) => {
                            details.push(format!("{key} {:?}: {error:#}", wanted.step));
                            unavailable
                                .entry(key.clone())
                                .or_insert_with(Vec::new)
                                .push(wanted.step);
                            applied.insert(key, current);
                        }
                    }
                }
                if hints_changed && let Err(error) = targets.publish(directories) {
                    details.push(format!("resource targets unavailable: {error:#}"));
                }
                contention.sequence = sequence;
                // Recorded before `adjusted` while the run is Running, at most one bounded try;
                // a step that started a drain or TERM is recorded after its signals (R84).
                outstanding.owe_contention(false);
                if lifecycle.phase == LifecyclePhase::Running {
                    let drains = outstanding.contention_drains;
                    if let Some(refused) =
                        outstanding.settle(|kind| write_owed(journal, record, contention, kind))
                    {
                        details.push(format!("journal unavailable: {:#}", refused.error));
                        record_refused(request, lifecycle, elapsed, refused, drains);
                    }
                }
                let _ = control.report(SupervisorReport::Adjusted {
                    sequence,
                    applied,
                    unavailable,
                    detail: details.join("; "),
                    hint_ready,
                    observes_drain,
                    applied_targets: applied_targets(contention),
                    step_codes: step_codes(actuator, contention),
                });
            }
            SupervisorCommand::Oom { preferred } => {
                // The launch value is the leader's baseline; under the opt-in it already is
                // 1000. Every other member returns to its own (FR-023, R7).
                let leader = record
                    .evidence
                    .iter()
                    .find(|e| e.control == "memory.oom_score_adj")
                    .and_then(|e| e.effective.as_deref()?.parse::<i32>().ok());
                oom.mark(preferred, spell_ticks(preferred));
                let (mut changes, mut details) = settle_oom(family, oom, leader);
                for identity in family.identities() {
                    let member = (identity.pid, identity.start_time);
                    let leads = identity.pid == family.identity.pid
                        && identity.start_time == family.identity.start_time;
                    if preferred && !leads {
                        // Marked by the settle above, or skipped there with its reason.
                        continue;
                    }
                    let target = if preferred {
                        Some(OOM_PREFERRED)
                    } else if leads {
                        leader
                    } else {
                        oom.baselines.get(&member).copied()
                    };
                    let Some(target) = target else {
                        details.push(format!("pid {} has no recorded baseline", identity.pid));
                        continue;
                    };
                    match set_oom_score_adj(&identity, target) {
                        Ok(from) => changes.push(crate::supervision::OomChange {
                            pid: identity.pid,
                            from,
                            to: target,
                        }),
                        Err(error) => details.push(format!(
                            "pid {} skipped as possibly misdirected: {error:#}",
                            identity.pid
                        )),
                    }
                }
                let _ = control.report(SupervisorReport::Oom {
                    preferred,
                    changes,
                    detail: details.join("; "),
                });
            }
            SupervisorCommand::Nice { value } => {
                // Nothing is raised and nothing is asked: no baseline is taken.
                if value.is_none() && nice.raised.is_none() {
                    continue;
                }
                // The launch value is every member's baseline: the one the gate verified, else
                // the leader's main thread at the first raise, which the gate left as inherited
                // (006 FR-016).
                let baseline = *nice.baseline.get_or_insert_with(|| {
                    record
                        .evidence
                        .iter()
                        .find(|e| e.control == "cpu.nice")
                        .and_then(|e| e.effective.as_deref()?.parse::<i32>().ok())
                        .or_else(|| leader_nice(family.identity))
                        .unwrap_or(0)
                });
                match nice.step(value, baseline) {
                    Ok(Some((from, to))) => {
                        let change =
                            renice_family(&family.identities(), from, to, &mut nice.misdirected);
                        nice.raised = value;
                        report(
                            if value.is_some() {
                                "nice_raised"
                            } else {
                                "nice_restored"
                            },
                            &request.assignment_id,
                            change.describe(to),
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        report("nice_refused", &request.assignment_id, format!("{error:#}"))
                    }
                }
            }
            SupervisorCommand::Cores { mut cpus } => {
                cpus.sort_unstable();
                cpus.dedup();
                if cpus.is_empty() {
                    continue;
                }
                // The family inherited the supervisor's own mask at launch: the first mask the
                // lever counts as its own.
                if cores.target.is_none() {
                    match own_cpu_mask() {
                        Ok(scope) => cores.remember(scope),
                        Err(error) => {
                            report(
                                "cores_refused",
                                &request.assignment_id,
                                format!("{error:#}"),
                            );
                            continue;
                        }
                    }
                }
                let change = hold_family_cores(&family.identities(), &cpus, cores);
                let new = cores.target.as_ref() != Some(&cpus);
                cores.remember(cpus.clone());
                if new || change.worth_reporting() {
                    report("cores_held", &request.assignment_id, change.describe(&cpus));
                }
                // The agent shows these on the run (`ps` flags, T082); each comes once.
                if !change.own.is_empty() || !change.unverified.is_empty() {
                    let _ = control.report(SupervisorReport::Cores {
                        own: change.own.clone(),
                        misdirected: change.unverified.clone(),
                    });
                }
                // The worker learns its grant through the target file (worker-events.md).
                if let Err(error) = targets.publish_granted(cpus.clone(), directories) {
                    report(
                        "granted_cores_unavailable",
                        &request.assignment_id,
                        format!("granted cores unavailable to the worker: {error:#}"),
                    );
                }
                cores.target = Some(cpus);
            }
            SupervisorCommand::Allowance { allowance } => {
                if targets.set_allowance(allowance)
                    && let Err(error) = targets.publish_allowance(directories)
                {
                    report(
                        "allowance_unavailable",
                        &request.assignment_id,
                        format!("resource allowance unavailable: {error:#}"),
                    );
                }
            }
            SupervisorCommand::SaveProgress => {
                if let Err(error) = targets.publish_save_progress(directories) {
                    report(
                        "save_progress_unavailable",
                        &request.assignment_id,
                        format!("save-progress request unavailable: {error:#}"),
                    );
                }
            }
            SupervisorCommand::Query => {
                // A new agent: no limit stays on own work without a recorded step.
                if let Err(error) = actuator.reconcile(family, &contention.applied) {
                    report(
                        "step_reconcile_failed",
                        &request.assignment_id,
                        format!("step reconcile failed: {error:#}"),
                    );
                }
                let _ = control.report(SupervisorReport::State {
                    applied: contention
                        .applied
                        .iter()
                        .map(|(k, v)| (k.clone(), v.step))
                        .collect(),
                    targets: contention
                        .applied
                        .iter()
                        .filter_map(|(k, v)| v.target.map(|t| (k.clone(), t)))
                        .collect(),
                    lease_sequence: lifecycle.lease_sequence(),
                    sequence: contention.sequence,
                    hint_ready,
                    observes_drain,
                    outside_family,
                    outside_reason,
                    family: Some(family_report.clone()),
                    causes: contention
                        .applied
                        .iter()
                        .map(|(k, v)| (k.clone(), v.cause))
                        .collect(),
                });
            }
            _ => {}
        }
    }
}

/// Bounded attempts for a journal transition after EXEC (research R3).
const JOURNAL_ATTEMPTS: u32 = 4;
/// How often, and how many times, the error path tries again to undo a restriction a failed
/// release left (FR-078).
const RELEASE_RETRY_EVERY: Duration = Duration::from_millis(50);
const RELEASE_RETRIES: u32 = 20;
/// The running loop's pass while a source it watches has no event to wait on.
const PASS: Duration = Duration::from_millis(5);
/// The longest wait for an event before the running loop passes anyway; every source it
/// watches has an event or a deadline, so this only bounds an unforeseen one.
const IDLE_PASS: Duration = Duration::from_secs(1);

/// Waits until a descriptor turns readable or `until` passes, whichever comes first. An
/// interrupted or failed wait only ends this pass early.
fn wait_for_events(fds: &[std::os::fd::RawFd], until: Instant) {
    let timeout = until.saturating_duration_since(Instant::now());
    if fds.is_empty() {
        std::thread::sleep(timeout);
        return;
    }
    let mut items: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // Rounded up, so the pass never comes before its deadline.
    let ms = i32::try_from(timeout.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
    // SAFETY: `items` holds `items.len()` valid pollfd entries for the call.
    unsafe { libc::poll(items.as_mut_ptr(), items.len() as libc::nfds_t, ms) };
}

/// How long one record after EXEC waits for the journal's lock: the attempt pin's bound (R84).
const RECORD_WAIT: Duration = crate::state::PIN_WAIT;
/// How soon after a refusal for the lock a record is tried again.
const RECORD_RETRY: Duration = Duration::from_millis(250);
/// How long records may stay refused for the lock before `journal_unavailable`: the four waits
/// this replaces.
const RECORD_PATIENCE: Duration = Duration::from_secs(20);

/// A journal record the loop owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owed {
    Phase,
    Contention,
}

/// Journal records taken after EXEC that have not landed, oldest first and at most one of each
/// kind; a write sends the current value. Nothing that takes authority or capacity from own work
/// waits for them (R84).
#[derive(Default)]
struct Outstanding {
    owed: std::collections::VecDeque<Owed>,
    /// When this stretch of refusals began.
    since: Option<Instant>,
    /// Refusals of the head for a reason other than the lock.
    refusals: u32,
    /// Nothing is tried before this.
    retry_at: Option<Instant>,
    /// `journal_unavailable` went out for this stretch.
    reported: bool,
    /// Giving up the contention record drains Opportunistic work, as the RAM cap's always did.
    contention_drains: bool,
}

/// Write one owed record with the bounded wait.
fn write_owed(
    journal: &dyn ExecutionJournal,
    record: &ExecutionRecord,
    contention: &crate::contention::AllocationContention,
    kind: Owed,
) -> Result<()> {
    journal.within(RECORD_WAIT, &mut || match kind {
        Owed::Phase => journal.transition(record),
        Owed::Contention => {
            journal.record_contention(&record.assignment_id, record.generation, contention)
        }
    })
}

/// A record given up, or refused for `RECORD_PATIENCE`: reported once, and Opportunistic work
/// drains as before when it was its phase record or a RAM cap's record (research R3, R84).
fn record_refused(
    request: &LaunchRequest,
    lifecycle: &mut Lifecycle,
    elapsed: u64,
    Refused {
        kind,
        error,
        report: first,
    }: Refused,
    contention_drains: bool,
) {
    let detail = match kind {
        Owed::Phase => "reservation needs reconciliation",
        Owed::Contention => "the applied steps are not recorded",
    };
    // The event goes once for a stretch; the drain is asked each time a record that drains is
    // refused past the patience or dropped.
    if first {
        report(
            "journal_unavailable",
            &request.assignment_id,
            format!("{error:#}; {detail}"),
        );
    }
    if request.class == AllocationClass::Opportunistic && (kind == Owed::Phase || contention_drains)
    {
        lifecycle.request_drain(elapsed);
    }
}

/// A record given up, or refused past `RECORD_PATIENCE`; `report` for the first in a stretch.
struct Refused {
    kind: Owed,
    error: anyhow::Error,
    report: bool,
}

impl Outstanding {
    fn owe(&mut self, kind: Owed) {
        if !self.owed.contains(&kind) {
            self.owed.push_back(kind);
        }
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    /// Owe the contention record; `drains` when giving it up drains Opportunistic work.
    fn owe_contention(&mut self, drains: bool) {
        self.contention_drains |= drains;
        self.owe(Owed::Contention);
    }

    fn retry_at(&self) -> Option<Instant> {
        self.retry_at.filter(|_| !self.owed.is_empty())
    }

    /// Write owed records, oldest first, each waiting at most `RECORD_WAIT` for the lock. A
    /// refusal for the lock holds every record for `RECORD_RETRY`; any other refusal is tried
    /// again after 10, 20 and 40 ms and dropped after the fourth. Returns a refusal past
    /// `RECORD_PATIENCE` or a dropped record, marked to report once for a stretch.
    fn settle(&mut self, mut write: impl FnMut(Owed) -> Result<()>) -> Option<Refused> {
        let now = Instant::now();
        if self.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        while let Some(&kind) = self.owed.front() {
            let error = match write(kind) {
                Ok(()) => {
                    self.owed.pop_front();
                    self.refusals = 0;
                    self.retry_at = None;
                    if kind == Owed::Contention {
                        self.contention_drains = false;
                    }
                    continue;
                }
                Err(error) => error,
            };
            let since = *self.since.get_or_insert(now);
            let dropped = if crate::state::journal_busy(&error) {
                self.retry_at = Some(now + RECORD_RETRY);
                false
            } else {
                self.refusals += 1;
                self.retry_at =
                    Some(now + Duration::from_millis(10) * (1 << (self.refusals - 1).min(2)));
                self.refusals >= JOURNAL_ATTEMPTS
            };
            if dropped {
                self.owed.pop_front();
                self.refusals = 0;
                if kind == Owed::Contention {
                    self.contention_drains = false;
                }
            }
            if dropped || now.duration_since(since) >= RECORD_PATIENCE {
                let report = !self.reported;
                self.reported = true;
                return Some(Refused {
                    kind,
                    error,
                    report,
                });
            }
            return None;
        }
        self.since = None;
        self.reported = false;
        self.retry_at = None;
        None
    }
}

/// Puts a placed leader's threads back on the whole scope and reports what it did (006
/// FR-007b). A thread whose check fails stays where it is; the run goes on either way.
fn release_placement(owned: &mut OwnedChild, request: &LaunchRequest, assignment_id: &str) {
    #[cfg(target_os = "linux")]
    {
        let scope = match request.env.get("CEDEGRID_CPU_AFFINITY") {
            Some(cpus) => serde_json::from_str::<Vec<u32>>(cpus).map_err(anyhow::Error::from),
            None => read_cpu_affinity(0),
        };
        match scope.and_then(|cpus| owned.release_threads(&cpus)) {
            Ok(released) if released.misdirected.is_empty() && released.refused.is_empty() => {
                report(
                    "placement_released",
                    assignment_id,
                    format!("threads back on the whole scope: {}", released.done),
                )
            }
            Ok(released) => report(
                "placement_release_unverified",
                assignment_id,
                format!(
                    "threads back on the whole scope: {}; possibly misdirected, as their identity could not be confirmed after the call: {:?}; refused by the kernel and left where they are: {:?}",
                    released.done, released.misdirected, released.refused
                ),
            ),
            Err(error) => report(
                "placement_release_failed",
                assignment_id,
                format!("{error:#}"),
            ),
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (owned, request, assignment_id);
}

/// Best-effort operator diagnostic; a closed stderr never unwinds supervision.
fn report(event: &str, assignment_id: &str, detail: String) {
    let _ = writeln!(
        io::stderr(),
        "{}",
        serde_json::json!({"event": event, "assignment_id": assignment_id, "detail": detail})
    );
}

/// Wait up to `ms` for the owned child to exit. An unobservable child counts
/// as still running so the chain proceeds to its next step.
fn exited_within(owned: &mut OwnedChild, ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        if owned.try_wait().ok().flatten().is_some() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The opportunistic chain after an unrecoverable error once EXEC was sent:
/// drain, TERM and KILL with their deadlines, on the owned child only.
fn drain_chain(
    owned: &mut OwnedChild,
    drain: &DrainDirectory,
    options: &SupervisorOptions,
) -> Result<()> {
    if owned.reaped {
        return Ok(());
    }
    // A failed drain-file write only forgoes cooperative exit; TERM and KILL still follow.
    let _ = drain.notify();
    if exited_within(owned, options.drain_timeout_ms) {
        return Ok(());
    }
    if owned.signal(libc::SIGTERM).is_ok() && exited_within(owned, options.term_grace_ms) {
        return Ok(());
    }
    owned.kill_and_confirm(Duration::from_millis(options.release_confirm_timeout_ms))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn supervise(
    request: &LaunchRequest,
    capacity: &Resources,
    options: &SupervisorOptions,
    journal: &dyn ExecutionJournal,
    backend: &mut dyn LaunchBackend,
    executable: &Path,
    control: &mut dyn SupervisorControl,
) -> Result<ExecutionOutcome> {
    ensure!(
        !request.argv.is_empty() && !request.argv[0].is_empty(),
        "argv must contain an executable"
    );
    ensure!(
        request.cwd.is_absolute() && request.cwd.is_dir(),
        "cwd must be an existing absolute directory"
    );
    ensure!(
        request.no_escape,
        "execution requires acknowledgement of the no-escape workload contract"
    );
    ensure!(
        backend.name() != "rootless" || crate::rootless::contract_holds(request),
        "rootless execution requires single-process or explicitly bounded supervisor-mediated child contract"
    );
    ensure!(
        (0..=19).contains(&options.nice),
        "nice must be between 0 and 19"
    );
    ensure!(
        options.prepare_timeout_ms > 0
            && options.lease_ms > 0
            && options.release_confirm_timeout_ms > 0,
        "preparation timeout, release confirmation timeout and lease must be positive"
    );
    ensure!(
        options.logs.max_bytes > 0 && (1..=100).contains(&options.logs.keep),
        "output logs need a positive size and 1 to 100 files"
    );
    crate::supervision::launch_trace("supervise_start", &request.assignment_id);
    let gpu_release = crate::telemetry::GpuReleaseGuard::prepare(&request.resources)?;
    check_reaping_policy()?;
    let drain = DrainDirectory::new()?;
    let mut record = journal.reserve(request, capacity)?;
    crate::supervision::launch_trace("reserved", &request.assignment_id);
    record.backend = backend.name().into();
    let mut child: Option<OwnedChild> = None;
    let mut children: Option<ChildServer> = None;
    let mut capture: Option<OutputCapture> = None;
    let mut exec_sent = false;
    let mut actuator: Option<Box<dyn Actuator>> = None;
    let mut meter = crate::actuation::CpuMeter::default();
    // The supervisor is its run's child subreaper before it forks the gate, so orphans of the
    // run come to it; the previous setting returns when supervision ends (FR-083).
    #[cfg(target_os = "linux")]
    let _subreaper = Subreaper::set()?;
    #[cfg(target_os = "linux")]
    let run_ids = super::family::run_ids();
    #[cfg(not(target_os = "linux"))]
    let run_ids = (0, 0);
    let mut descendants =
        HostDescendants::new(super::family::HostSource, std::process::id(), run_ids, 0);
    // The family as last reported, and the most processes found outside it at once, and why.
    let mut family_report = FamilyReport::default();
    let mut oom = OomMarks::default();
    let mut nice = NiceRaise::default();
    let mut cores = CoreHold::default();
    let mut outside_reason: Option<OutsideReason> = None;
    // (hint_ready, observes_drain), reported when either changes (FR-062).
    let mut readiness = (false, false);
    let mut readiness_checked_at: Option<Instant> = None;
    // The most processes found outside the verified family, and when they were last counted.
    let mut outside_family = 0u64;
    let mut outside_checked_at: Option<Instant> = None;
    // When the cgroup's core grant was last read, and whether publishing it failed already.
    let mut grant_checked_at: Option<Instant> = None;
    let mut grant_failed = false;
    let duty_period = Duration::from_millis(options.duty_period_ms.max(1));
    let mut contention = crate::contention::AllocationContention::default();
    // The RAM cap code last reported to the agent.
    let mut ram_code: Option<&'static str> = None;
    let mut targets = crate::actuation::TargetChannel::new(options.hint_deadline_ms);
    let result = (|| -> Result<ExecutionOutcome> {
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(options.prepare_timeout_ms))
            .context("preparation timeout is too large")?;
        crate::supervision::launch_trace("preparing", &request.assignment_id);
        let mut setup = backend.prepare(request)?;
        crate::supervision::launch_trace("backend_prepared", &request.assignment_id);
        // The launch nice already reflects the task's mode; 0 leaves the default priority.
        if request.class == AllocationClass::Opportunistic
            && setup.nice.is_none()
            && options.nice > 0
        {
            setup.nice = Some(options.nice);
        }
        // OOM order by fault keeps the launch value as the baseline; only the opt-in marks
        // every own process at launch (FR-023).
        if cfg!(target_os = "linux") && options.prefer_own_oom_victim {
            setup.oom_score_adj = Some(OOM_PREFERRED);
        }
        setup.nofile_soft = options.nofile_soft;
        setup.cpu_placement = options.cpu_placement;
        // The idle class yields only to threads in the same CPU cgroup: in its own leaf a run
        // would yield to nothing else (003 FR-046).
        setup.sched_idle =
            options.sched_idle && setup.cgroup_path.is_none() && cfg!(target_os = "linux");
        // A terminal only where its output is captured (`run --tty`, 003 FR-016).
        setup.tty = options.tty && request.env.contains_key("CEDEGRID_OUTPUT_DIR");
        // Without its supervisor an Opportunistic run can be neither yielded nor drained,
        // and a replacement would start beside it; Guaranteed work goes on (FR-078). The
        // kernel sends it when the thread that spawned the gate exits, not the process: the
        // gate and SDK children are spawned on this supervision thread, which lives as long as
        // the run, so moving either spawn to another thread would end Opportunistic work early.
        if cfg!(target_os = "linux") {
            setup.parent_death_signal = Some(match request.class {
                AllocationClass::Opportunistic => libc::SIGKILL,
                AllocationClass::Guaranteed => libc::SIGCONT,
            });
        }
        // Mediated children start on the whole scope: only the leader is placed (006 FR-007b).
        let child_setup = GateSetup {
            cpu_placement: None,
            ..setup.clone()
        };
        children = ChildServer::new(request, record.generation, child_setup, journal)?;
        if let Some(server) = children.as_mut() {
            server.leader_directory = Some(drain.path.clone());
        }
        let mut gated_request = request.clone();
        // Values that no file holds go to the gate through its pipe only (003 FR-009).
        gated_request.env.extend(control.launch_env());
        if request.env.contains_key("CEDEGRID_OUTPUT_DIR") {
            gated_request
                .env
                .insert("CEDEGRID_CAPTURE_OUTPUT".into(), "1".into());
        }
        if let Some(server) = &children {
            server.expose(&mut gated_request);
        }
        let gate = GateRequest {
            request: gated_request,
            generation: record.generation,
            setup,
            drain_file: drain.file(),
            resource_target_file: Some(drain.path.join(crate::actuation::TARGET_FILE)),
        };
        let mut payload = serde_json::to_vec(&gate)?;
        ensure!(
            payload.len() <= 2 * 1024 * 1024,
            "launch request exceeds private protocol limit"
        );
        payload.push(b'\n');
        // With a terminal, the gate's standard error is the terminal's slave end, which the
        // workload gets for all three streams; this supervisor keeps the master.
        let terminal = if gate.setup.tty {
            Some(open_terminal()?)
        } else {
            None
        };
        let mut gate_command = Command::new(executable);
        let raw_child = gate_command
            .arg("__worker-gate")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(match &terminal {
                Some((_, slave)) => Stdio::from(slave.try_clone()?),
                None if request.env.contains_key("CEDEGRID_OUTPUT_DIR") => Stdio::piped(),
                None => Stdio::inherit(),
            })
            .spawn()
            .context("cannot spawn trusted worker gate")?;
        // Only the gate may hold the slave now, so the master reads its end when the run's
        // do: the command keeps its copy of the slave until it is dropped.
        drop(gate_command);
        let terminal = terminal.map(|(master, slave)| {
            drop(slave);
            master
        });
        crate::supervision::launch_trace("gate_spawned", &request.assignment_id);
        child = Some(OwnedChild::new(raw_child));
        let owned = child.as_mut().expect("just installed child");
        // Never call try_wait or permit another reaper before this operation.
        owned.acquire_handle()?;
        let mut input = owned.child.stdin.take().context("missing gate input")?;
        let mut output = owned.child.stdout.take().context("missing gate output")?;
        set_nonblocking(input.as_raw_fd())?;
        set_nonblocking(output.as_raw_fd())?;
        write_deadline(&mut input, &payload, deadline)?;
        let claimed = read_identity(&mut output, deadline)?;
        let actual = identity(owned.child.id(), &record.assignment_id, record.generation)?;
        ensure!(
            claimed == actual,
            "gate identity does not match owned child and assignment"
        );
        record.identity = Some(actual.clone());
        record.backend = backend.name().into();
        record.evidence = backend.verify(&actual)?;
        record.evidence.extend(journal.storage_control_evidence()?);
        if let Some(cpus) = request.env.get("CEDEGRID_CPU_AFFINITY") {
            let mut requested: Vec<u32> = serde_json::from_str(cpus)?;
            requested.sort_unstable();
            #[cfg(target_os = "linux")]
            {
                // A placed task starts on its one CPU (006 FR-007b).
                let expected = match gate.setup.cpu_placement {
                    Some(cpu) => vec![cpu],
                    None => requested.clone(),
                };
                ensure!(
                    read_cpu_affinity(actual.pid)? == expected,
                    "owned gate CPU affinity verification failed"
                );
                record.evidence.push(ControlEvidence{control:"cpu.affinity".into(),available:Some(true),permitted:Some(true),configured:true,applied:true,fallback:false,scope:format!("direct_child:{}",actual.pid),requested:Some(cpus.clone()),effective:Some(serde_json::to_string(&requested)?),detail:"Exact inherited/gate CPU-ID placement within permitted CPUs; not a CPU bandwidth guarantee".into()});
                if let Some(cpu) = gate.setup.cpu_placement {
                    record.evidence.push(ControlEvidence {
                        control: "cpu.placement".into(),
                        available: Some(true),
                        permitted: Some(true),
                        configured: true,
                        applied: true,
                        fallback: false,
                        scope: format!("direct_child:{}", actual.pid),
                        requested: Some(cpu.to_string()),
                        effective: Some(cpu.to_string()),
                        detail: "Starts on one CPU of the scope and goes back on the whole scope shortly after (006 FR-007b)".into(),
                    });
                }
            }
            #[cfg(not(target_os = "linux"))]
            bail!("required CPU affinity unavailable");
        }
        if let Some(requested) = gate.setup.oom_score_adj {
            record.evidence.push(verify_oom_score_adj(
                actual.pid,
                requested,
                &format!("direct_child:{}", actual.pid),
            )?);
        } else if cfg!(target_os = "linux") {
            record.evidence.push(oom_baseline_evidence(actual.pid)?);
        }
        if let Some(requested_nice) = gate.setup.nice {
            // SAFETY: a read-only query for the verified, unreaped owned gate.
            let actual_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, actual.pid) };
            ensure!(
                actual_nice == requested_nice,
                "gate nice setting was not verified"
            );
            record.evidence.push(ControlEvidence { control: "cpu.nice".into(), available: Some(true),
                    permitted: Some(true), configured: true, applied: true, fallback: false,
                    scope: format!("direct_child:{}", actual.pid), requested: Some(requested_nice.to_string()),
                    effective: Some(actual_nice.to_string()),
                    detail: "Verified per-process scheduler priority; not a CPU percentage or bandwidth guarantee".into() });
        }
        if options.sched_idle {
            record.evidence.push(sched_idle_evidence(
                actual.pid,
                format!("direct_child:{}", actual.pid),
                gate.setup.cgroup_path.is_some(),
            ));
        }

        record.evidence.push(ControlEvidence { control: "process_handle".into(), available: Some(true),
                permitted: Some(true), configured: true, applied: true,
                fallback: owned.pidfd.is_none(), scope: format!("direct_child:{}", actual.pid),
                requested: Some("stable owned process handle".into()), effective: Some(owned.handle_detail.clone()),
                detail: "Leader-only lifecycle observation; not descendant containment. Exclusive direct-child reaping required.".into() });
        for required in &request.required_controls {
            ensure!(
                record.evidence.iter().any(|e| &e.control == required
                    && e.applied
                    && !e.fallback
                    && e.available == Some(true)
                    && e.permitted == Some(true)),
                "required control {required} has not been successfully applied"
            );
        }
        if let Some(directory) = request.env.get("CEDEGRID_OUTPUT_DIR") {
            // Identity is fully consumed before this reader takes the gate stdout pipe.
            // Reset O_NONBLOCK for the dedicated drain thread; no process reaping there.
            clear_nonblocking(output.as_raw_fd())?;
            // With a terminal the run's output is one stream, on the master; the gate's
            // standard output carries nothing after its identity.
            let (stdout_source, stderr_source): (Box<dyn Read + Send>, Box<dyn Read + Send>) =
                match terminal {
                    Some(master) => (Box::new(master), Box::new(output)),
                    None => (
                        Box::new(output),
                        Box::new(
                            owned
                                .child
                                .stderr
                                .take()
                                .context("missing workload stderr pipe")?,
                        ),
                    ),
                };
            capture = Some(OutputCapture::start(
                stdout_source,
                stderr_source,
                &request
                    .env
                    .get("CEDEGRID_PUBLICATION_SPEC")
                    .map(|raw| {
                        serde_json::from_str::<crate::publication::NativePublisherSettings>(raw)
                            .map(|s| s.output_dir)
                    })
                    .transpose()?
                    .unwrap_or_else(|| PathBuf::from(directory)),
                journal.namespace_guard(),
                request
                    .env
                    .get("CEDEGRID_PUBLICATION_SPEC")
                    .map(|raw| serde_json::from_str(raw))
                    .transpose()?,
                options.logs,
            )?);
        } else {
            drop(output);
        }
        record.phase = ExecutionPhase::Prepared;
        record.detail =
            "Gate blocked: identity, required controls and backend membership verified".into();
        journal.transition(&record)?;
        control.prepared(&record)?;
        // The publisher opened while the gate was prepared and authorized; it must be open
        // before anything runs (006 SC-001).
        if let Some(server) = children.as_mut() {
            server.publisher_ready()?;
        }
        ensure!(
            Instant::now() < deadline,
            "launch preparation deadline exceeded before authorization"
        );
        record.phase = ExecutionPhase::Authorized;
        record.detail =
            "Durable authorization committed before sending EXEC to the blocked gate".into();
        journal.transition(&record)?;
        // Every descendant starts after this, and no child the supervisor has now is one.
        #[cfg(target_os = "linux")]
        {
            let mut gates = children
                .as_ref()
                .map(|server| server.gate_pids())
                .unwrap_or_default();
            gates.insert(owned.child.id());
            descendants.begin(super::family::boot_ticks()?, &gates)?;
        }
        // A lever run's family starts on its grant, unless a placement holds it on one CPU
        // (003 research R5; 006 FR-007b).
        let start_cores = control
            .start_cores()
            .filter(|_| cfg!(target_os = "linux") && options.cpu_placement.is_none());
        write_deadline(
            &mut input,
            exec_line(start_cores.as_deref())?.as_bytes(),
            deadline,
        )?;
        // Set only once the whole line is written: a write that fails leaves the gate without
        // its line end, so it never runs user code and the error path may kill it.
        exec_sent = true;
        crate::supervision::launch_trace("exec_sent", &request.assignment_id);
        if let Some(cpus) = start_cores {
            // The supervisor's own mask stays one of the lever's: managed children inherit it,
            // and a gate the kernel refused the grant runs on it.
            if let Ok(scope) = own_cpu_mask() {
                cores.remember(scope);
            }
            cores.remember(cpus.clone());
            cores.target = Some(cpus);
        }
        drop(input);
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(
            request.class,
            record.assignment_id.clone(),
            record.generation,
            0,
            options,
        );
        if let Some(remaining) = control.initial_remaining_ms() {
            lifecycle.cap_lease_remaining(0, remaining);
        }
        record.phase = ExecutionPhase::Running;
        record.detail =
            "EXEC sent after durable authorization; no claim that exec itself succeeded yet".into();
        // After EXEC no error leads straight to SIGKILL (research R3). A journal
        // that stays unavailable drains opportunistic work through its
        // deadlines; Guaranteed work stays supervised and is reported.
        let mut outstanding = Outstanding::default();
        outstanding.owe(Owed::Phase);
        if let Some(refused) =
            outstanding.settle(|kind| write_owed(journal, &record, &contention, kind))
        {
            let elapsed = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
            record_refused(request, &mut lifecycle, elapsed, refused, false);
        }
        let actuator = actuator.insert(backend.actuator(&ActuatorSettings {
            class: request.class,
            requested: request.resources.clone(),
            period: Duration::from_millis(options.duty_period_ms),
            ram_noise_tolerance_mib: options.ram_noise_tolerance_mib,
            ram_calm_window: Duration::from_millis(options.ram_calm_window_ms),
        }));
        let leader_identity = record.identity.clone().context("verified gate identity")?;
        let mut drain_started_ms = None;
        let mut drain_notified = false;
        let mut termination_started_ms = None;
        let mut termination_deadline_ms = None;
        let mut term_sent_at: Option<Instant> = None;
        let mut term_unavailable = false;
        let mut control_failing = false;
        // An error in the supervisor's own bookkeeping holds the run and is retried, reported
        // once per failing spell of each source; it is not a reason to drain (R3).
        let (mut leader_spell, mut children_spell, mut family_spell) =
            (Spell::default(), Spell::default(), Spell::default());
        let hold = |result: Result<()>, spell: &mut Spell| {
            let started = spell.starts(result.is_err());
            if let Err(error) = result
                && started
            {
                report(
                    "supervision_held",
                    &request.assignment_id,
                    format!("{error:#}"),
                );
            }
        };
        let mut killed = false;
        let mut kill_at = None;
        let mut leader_status = None;
        let mut leader_exit_ms = None;
        // Members still alive when the run ends: when they were sent SIGTERM and SIGKILL, and
        // every member ended (FR-087).
        let (mut leftovers_termed, mut members_killed) = (None::<Instant>, None::<Instant>);
        let mut ended = std::collections::BTreeSet::new();
        // A placed task goes back on the whole scope once it has run on its CPU (006 FR-007b).
        let mut placement_due = options
            .cpu_placement
            .map(|_| start + Duration::from_millis(crate::supervision::PLACEMENT_RELEASE_MS));
        loop {
            let elapsed = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
            if placement_due.is_some_and(|due| Instant::now() >= due) {
                placement_due = None;
                if leader_status.is_none() {
                    release_placement(owned, request, &record.assignment_id);
                }
            }
            let waited = if leader_status.is_none() {
                match owned.try_wait() {
                    Ok(status) => status,
                    Err(error) => {
                        hold(Err(error), &mut leader_spell);
                        None
                    }
                }
            } else {
                None
            };
            if let Some(status) = waited {
                leader_status = Some(status);
                leader_exit_ms = Some(elapsed);
                // Continue any stopped mediated child so it can stop cleanly.
                let mut family = OwnedFamily {
                    leader: &mut *owned,
                    identity: &leader_identity,
                    children: children.as_mut(),
                    descendants: &mut descendants,
                    meter: &mut meter,
                };
                if let Err(error) = actuator.release(&mut family) {
                    report(
                        "step_release_failed",
                        &request.assignment_id,
                        format!("{error:#}"),
                    );
                }
                if let Some(server) = &mut children {
                    server.request_stop();
                }
                leftovers_termed = Some(Instant::now());
            }
            // The run ends with its leader: members still alive get SIGTERM once, and SIGKILL
            // after the grace or at the drain's deadline, whichever comes first (FR-087).
            if leftovers_termed.is_some() {
                let mut family = OwnedFamily {
                    leader: &mut *owned,
                    identity: &leader_identity,
                    children: children.as_mut(),
                    descendants: &mut descendants,
                    meter: &mut meter,
                };
                hold(family.discover().map(|_| ()), &mut family_spell);
                let grace = Duration::from_millis(options.term_grace_ms);
                if members_killed.is_none()
                    && leftovers_termed.is_some_and(|termed| termed.elapsed() >= grace)
                {
                    members_killed = Some(Instant::now());
                }
                let signal = if members_killed.is_some() {
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                };
                if let Err(error) = family.descendants.end(signal, &mut ended) {
                    hold(Err(error), &mut family_spell);
                }
                if let Some(killed_at) = members_killed {
                    ensure!(
                        killed_at.elapsed()
                            < Duration::from_millis(options.release_confirm_timeout_ms)
                            || family.descendants.members().next().is_none(),
                        "members remain after SIGKILL at the end of the run"
                    );
                }
            }
            if let Some(status) = leader_status
                && children.as_ref().is_none_or(ChildServer::all_released)
                && descendants.members().next().is_none()
            {
                let logs = match capture.take() {
                    Some(logs) => {
                        logs.finish(Duration::from_millis(options.release_confirm_timeout_ms))?
                    }
                    None => CaptureEnd::default(),
                };
                if let Some(error) = &logs.error {
                    report("log_capture_failed", &request.assignment_id, error.clone());
                }
                let leaf_oom_kills = backend.oom_kills();
                backend.confirm_release()?;
                gpu_release.confirm(
                    actual.pid,
                    Duration::from_millis(options.release_confirm_timeout_ms),
                )?;
                lifecycle.confirm_release();
                // Released supersedes every record still owed and is written as before.
                outstanding.clear();
                record.phase = ExecutionPhase::Released;
                record.detail = "Leader and every registered mediated child reaped; backend/GPU release confirmed".into();
                journal.transition(&record)?;
                return Ok(ExecutionOutcome {
                    record: record.clone(),
                    exit_code: status.code(),
                    termination_signal: status.signal(),
                    yielded: drain_started_ms.is_some(),
                    process_handle: owned.handle_detail.clone(),
                    drain_started_ms,
                    termination_started_ms,
                    termination_deadline_ms,
                    process_exit_ms: leader_exit_ms.unwrap_or(elapsed),
                    release_confirmed_ms: Some(
                        start.elapsed().as_millis().min(u64::MAX as u128) as u64
                    ),
                    leaf_oom_kills,
                    log_bytes_dropped: logs.dropped,
                    log_capture_error: logs.error,
                    single_process_violated: outside_family,
                    members_ended: ended.len() as u64,
                });
            }
            let polled_at = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
            // A control-channel error holds the current step; lease rules still apply.
            let commands = match control.poll() {
                Ok(commands) => {
                    control_failing = false;
                    commands
                }
                Err(error) => {
                    if !control_failing {
                        report(
                            "control_unavailable",
                            &request.assignment_id,
                            format!("{error:#}; holding the current step"),
                        );
                    }
                    control_failing = true;
                    Vec::new()
                }
            };
            let mut runtime = apply_control_commands(commands, &mut lifecycle, start, polled_at);
            let elapsed = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
            if STOP_SIGNALLED.load(std::sync::atomic::Ordering::SeqCst)
                && lifecycle.phase == LifecyclePhase::Running
            {
                report(
                    "supervisor_signalled",
                    &request.assignment_id,
                    "a stop signal releases the run's steps and drains it".into(),
                );
                lifecycle.request_drain(elapsed);
            }
            let phase = lifecycle.tick(elapsed);
            // A drain that began on its own, as at lease expiry, ends a raise too.
            if phase != LifecyclePhase::Running && nice.raised.is_some() {
                runtime.push(SupervisorCommand::Nice { value: None });
            }
            if let Some(server) = &mut children {
                let accepting = phase == LifecyclePhase::Running && leader_status.is_none();
                let mut authorize_child = |request: &LaunchRequest| -> Result<()> {
                    let elapsed = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    ensure!(
                        lifecycle.tick(elapsed) == LifecyclePhase::Running
                            && leader_status.is_none(),
                        "parent no longer authorizes managed child launches"
                    );
                    let commands = control.authorize_managed_child(request)?;
                    // The hook returns queued cancellation/grants after its
                    // final telemetry check. Do not poll telemetry again:
                    // Guaranteed continuity could ignore newer unsafe GPU
                    // observations for the parent but not for a new child.
                    runtime.extend(apply_control_commands(
                        commands,
                        &mut lifecycle,
                        start,
                        elapsed,
                    ));
                    let elapsed = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    if let Some(status) = owned.try_wait()? {
                        leader_status = Some(status);
                        leader_exit_ms = Some(elapsed);
                    }
                    ensure!(
                        lifecycle.tick(elapsed) == LifecyclePhase::Running
                            && leader_status.is_none(),
                        "parent authorization expired or ended during child launch verification"
                    );
                    Ok(())
                };
                let polled = server.poll(
                    &actual,
                    accepting,
                    journal,
                    backend,
                    executable,
                    options,
                    &gpu_release,
                    &mut authorize_child,
                );
                hold(polled, &mut children_spell);
            }
            let elapsed = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
            {
                let mut directories = vec![drain.path.clone()];
                if let Some(server) = children.as_ref() {
                    directories.extend(server.target_directories());
                }
                // Readiness only ever turns true, so a ready family is not
                // checked again; others are checked once per duty period.
                let served = children.as_ref().is_some_and(|server| server.served());
                if !readiness.0
                    && readiness_checked_at.is_none_or(|at: Instant| at.elapsed() >= duty_period)
                {
                    readiness_checked_at = Some(Instant::now());
                    let hint_ready = crate::actuation::TargetChannel::acknowledged(&directories);
                    let next = (hint_ready, hint_ready || served);
                    if next != readiness {
                        readiness = next;
                        let _ = control.report(SupervisorReport::Readiness {
                            hint_ready: readiness.0,
                            observes_drain: readiness.1,
                        });
                    }
                } else if served && !readiness.1 {
                    readiness.1 = true;
                    let _ = control.report(SupervisorReport::Readiness {
                        hint_ready: readiness.0,
                        observes_drain: true,
                    });
                }
                // Without the core lever, a worker in a cgroup leaf learns the cores the leaf's
                // CPU limit allows, once per duty period when it changes (worker-events.md).
                if cores.target.is_none()
                    && grant_checked_at.is_none_or(|at: Instant| at.elapsed() >= duty_period)
                {
                    grant_checked_at = Some(Instant::now());
                    if let Some((count, cpus)) = backend.granted_cores() {
                        match targets.publish_grant(count, cpus, &directories) {
                            Ok(()) => grant_failed = false,
                            Err(error) if !grant_failed => {
                                grant_failed = true;
                                report(
                                    "granted_cores_unavailable",
                                    &request.assignment_id,
                                    format!("granted cores unavailable to the worker: {error:#}"),
                                );
                            }
                            Err(_) => {}
                        }
                    }
                }
                let mut family = OwnedFamily {
                    leader: &mut *owned,
                    identity: &leader_identity,
                    children: children.as_mut(),
                    descendants: &mut descendants,
                    meter: &mut meter,
                };
                if !runtime.is_empty() {
                    apply_runtime_commands(
                        std::mem::take(&mut runtime),
                        request,
                        &record,
                        &mut lifecycle,
                        elapsed,
                        actuator.as_mut(),
                        &mut family,
                        &mut oom,
                        &mut nice,
                        &mut cores,
                        &mut contention,
                        &mut targets,
                        &directories,
                        journal,
                        &mut outstanding,
                        control,
                        readiness,
                        leader_status.is_some(),
                        (outside_family, outside_reason, &family_report),
                    );
                    ram_code = actuator.step_code(crate::contention::ResourceKind::Ram);
                }
                // Once per duty period the family is discovered, exited orphans are reaped, and
                // processes outside the family are counted; none of those is acted on. An
                // error holds the family as it is and is reported once (FR-082, FR-083).
                if outside_checked_at.is_none_or(|at: Instant| at.elapsed() >= duty_period) {
                    outside_checked_at = Some(Instant::now());
                    if let Some(error) = family.descendants.take_error() {
                        hold(Err(error), &mut family_spell);
                    }
                    match family.discover() {
                        Ok(report) => {
                            hold(Ok(()), &mut family_spell);
                            // A member that joins while its run is marked is marked too.
                            if cfg!(target_os = "linux") {
                                let leader = record
                                    .evidence
                                    .iter()
                                    .find(|e| e.control == "memory.oom_score_adj")
                                    .and_then(|e| e.effective.as_deref()?.parse::<i32>().ok());
                                let (changes, details) = settle_oom(&family, &mut oom, leader);
                                if !changes.is_empty() {
                                    let _ = control.report(SupervisorReport::Oom {
                                        preferred: true,
                                        changes,
                                        detail: details.join("; "),
                                    });
                                }
                            }
                            // The agent knows the leader and SDK children from their records;
                            // the report follows the descendants.
                            let changed = report.descendants != family_report.descendants;
                            family_report = report;
                            if changed {
                                let _ = control.report(SupervisorReport::Family {
                                    family: family_report.clone(),
                                });
                            }
                        }
                        Err(error) => hold(Err(error), &mut family_spell),
                    }
                    let verified: std::collections::BTreeSet<u32> =
                        family.identities().iter().map(|id| id.pid).collect();
                    // In Full the leaf's members outside the family; elsewhere the descendants
                    // that failed verification or are past the bound.
                    let reasons: Vec<OutsideReason> = match actuator.members() {
                        Some(leaf) => leaf
                            .difference(&verified)
                            .map(|pid| {
                                family
                                    .descendants
                                    .outside
                                    .get(pid)
                                    .copied()
                                    .unwrap_or(OutsideReason::ChainUnconfirmed)
                            })
                            .collect(),
                        None => family.descendants.outside.values().copied().collect(),
                    };
                    let count = reasons.len() as u64;
                    if count > outside_family {
                        outside_family = count;
                        outside_reason = crate::supervision::dominant(&reasons);
                        report(
                            "single_process_violated",
                            &request.assignment_id,
                            format!(
                                "{count} processes outside the verified family ({}); none is measured as own work or stepped",
                                outside_reason.map_or("unknown", OutsideReason::code)
                            ),
                        );
                        let _ = control.report(SupervisorReport::OutsideFamily {
                            count,
                            reason: outside_reason,
                        });
                    }
                }
                // Outside a running step, what this supervisor restricted is still lifted: a refused
                // restore is retried and a frozen leaf whose members changed thaws (FR-078).
                if (lifecycle.phase != LifecyclePhase::Running || leader_status.is_some())
                    && let Err(error) = actuator.watch(&mut family)
                {
                    report(
                        "step_release_failed",
                        &request.assignment_id,
                        format!("{error:#}"),
                    );
                }
                if lifecycle.phase == LifecyclePhase::Running
                    && leader_status.is_none()
                    && let Err(error) = actuator.tick(&mut family)
                {
                    // A failed actuation marks the step unavailable; it never
                    // escalates by itself (research R3).
                    report(
                        "step_unavailable",
                        &request.assignment_id,
                        format!("{error:#}"),
                    );
                    // A refused restore stays with the actuator, which retries it each tick.
                    if let Err(error) = actuator.release(&mut family) {
                        report(
                            "step_release_failed",
                            &request.assignment_id,
                            format!("{error:#}"),
                        );
                    }
                    contention.applied.clear();
                }
                // A member a stop pass found is reported at once, so an agent can recover it if
                // this supervisor dies before the next interval (FR-083, FR-088).
                if family.descendants.take_joined_in_stop() {
                    family_report = family.report();
                    let _ = control.report(SupervisorReport::Family {
                        family: family_report.clone(),
                    });
                }
                // A RAM cap the actuator raised to current usage is reported at
                // once, so the policy goes on to the hint.
                let code = actuator.step_code(crate::contention::ResourceKind::Ram);
                if code != ram_code {
                    ram_code = code;
                    if let Some(step) = contention
                        .applied
                        .get_mut(&crate::contention::ResourceKey::Ram)
                        && step.step == crate::contention::YieldStep::Cap
                    {
                        step.target = actuator
                            .applied_target(crate::contention::ResourceKind::Ram)
                            .or(step.target);
                    }
                    outstanding.owe_contention(true);
                    if lifecycle.phase == LifecyclePhase::Running {
                        let drains = outstanding.contention_drains;
                        if let Some(refused) = outstanding
                            .settle(|kind| write_owed(journal, &record, &contention, kind))
                        {
                            record_refused(request, &mut lifecycle, elapsed, refused, drains);
                        }
                    }
                    let unavailable = actuator
                        .unavailable(crate::contention::ResourceKind::Ram)
                        .contains(&crate::contention::YieldStep::Cap)
                        .then(|| {
                            (
                                crate::contention::ResourceKey::Ram,
                                vec![crate::contention::YieldStep::Cap],
                            )
                        })
                        .into_iter()
                        .collect();
                    let _ = control.report(SupervisorReport::Adjusted {
                        sequence: contention.sequence,
                        applied: contention
                            .applied
                            .iter()
                            .map(|(key, step)| (key.clone(), step.step))
                            .collect(),
                        unavailable,
                        detail: actuator.take_detail().unwrap_or_default(),
                        hint_ready: readiness.0,
                        observes_drain: readiness.1,
                        applied_targets: applied_targets(&contention),
                        step_codes: step_codes(actuator.as_ref(), &contention),
                    });
                }
            }
            let phase = lifecycle.tick(elapsed);
            if phase != LifecyclePhase::Running && drain_started_ms.is_none() {
                // Runtime steps are released first so the worker can drain.
                let mut family = OwnedFamily {
                    leader: &mut *owned,
                    identity: &leader_identity,
                    children: children.as_mut(),
                    descendants: &mut descendants,
                    meter: &mut meter,
                };
                if let Err(error) = actuator.release(&mut family) {
                    report(
                        "step_release_failed",
                        &request.assignment_id,
                        format!("{error:#}"),
                    );
                }
                drain_started_ms = Some(lifecycle.drain_requested_ms().unwrap_or(elapsed));
                record.phase = ExecutionPhase::Draining;
                record.detail =
                    "Agent, cancellation, or authorization deadline requested drain".into();
                // Recorded after the notice and any due signal, at the end of this pass (R84).
                outstanding.owe(Owed::Phase);
            }
            // A failed drain-file write is retried every pass; the drain
            // deadline still escalates to TERM.
            if drain_started_ms.is_some() && !drain_notified {
                match drain.notify() {
                    Ok(()) => drain_notified = true,
                    Err(error) => report(
                        "drain_file_unavailable",
                        &request.assignment_id,
                        format!("{error:#}; retrying"),
                    ),
                }
            }
            if matches!(
                phase,
                LifecyclePhase::Terminating | LifecyclePhase::KillRequested
            ) && termination_started_ms.is_none()
                && !term_unavailable
            {
                termination_deadline_ms = lifecycle.termination_deadline_ms();
                if leader_status.is_none() {
                    match owned.signal(libc::SIGTERM) {
                        Ok(()) => {
                            termination_started_ms = Some(elapsed);
                            term_sent_at = Some(Instant::now());
                        }
                        // An unavailable step is skipped; KILL follows at its deadline.
                        Err(error) => {
                            term_unavailable = true;
                            report(
                                "step_unavailable",
                                &request.assignment_id,
                                format!("SIGTERM: {error:#}"),
                            );
                        }
                    }
                } else {
                    termination_started_ms = Some(elapsed);
                }
            }
            // KILL never follows a SIGTERM actually sent sooner than the TERM grace,
            // even when a stalled pass reached both deadlines together (audit M6).
            let grace_elapsed = term_sent_at
                .is_none_or(|sent| sent.elapsed() >= Duration::from_millis(options.term_grace_ms));
            if phase == LifecyclePhase::KillRequested && !killed && grace_elapsed {
                if leader_status.is_none() {
                    owned.signal(libc::SIGKILL)?;
                }
                // A drain signals the leader first; members still alive now get SIGKILL, and
                // a leader that exited during the drain gets no second grace (FR-087).
                if let Err(error) = descendants.end(libc::SIGKILL, &mut ended) {
                    hold(Err(error), &mut family_spell);
                }
                members_killed.get_or_insert_with(Instant::now);
                killed = true;
                kill_at = Some(Instant::now());
            }
            if let Some(kill_at) = kill_at {
                ensure!(
                    kill_at.elapsed() < Duration::from_millis(options.release_confirm_timeout_ms),
                    "resource release remains unconfirmed after forced termination"
                );
            }
            // The journal step comes after every effect of this pass (R84).
            let drains = outstanding.contention_drains;
            if let Some(refused) =
                outstanding.settle(|kind| write_owed(journal, &record, &contention, kind))
            {
                record_refused(request, &mut lifecycle, elapsed, refused, drains);
            }
            // The children's records follow, unless the lock was just found held.
            if let Some(server) = children.as_mut()
                && outstanding.retry_at().is_none_or(|at| at <= Instant::now())
            {
                // A given-up child record drains Opportunistic work, as the leader's does.
                if server.settle_records(journal) && request.class == AllocationClass::Opportunistic
                {
                    lifecycle.request_drain(elapsed);
                }
            }
            // Wait for a control line, the leader's exit or a new SDK connection until the
            // next deadline; a source without an event keeps the short pass.
            let mut fds = Vec::new();
            let mut busy = control_failing
                || (leftovers_termed.is_some() && descendants.members().next().is_some())
                || (drain_started_ms.is_some() && !drain_notified)
                || children.as_ref().is_some_and(|server| !server.idle());
            match control.wake() {
                Some(wake) => fds.push(wake.fd()),
                None => busy = true,
            }
            if leader_status.is_none() {
                match owned.pidfd.as_ref() {
                    Some(pidfd) => fds.push(pidfd.as_raw_fd()),
                    None => busy = true,
                }
            }
            if let Some(server) = children.as_ref().filter(|server| server.idle()) {
                fds.push(server.listener_fd());
            }
            let now = Instant::now();
            let deadlines = [
                lifecycle
                    .next_deadline_ms()
                    .map(|ms| start + Duration::from_millis(ms)),
                actuator.next_deadline(),
                (!readiness.0).then(|| readiness_checked_at.map_or(now, |at| at + duty_period)),
                (phase == LifecyclePhase::KillRequested && !killed).then(|| {
                    term_sent_at.map_or(now, |sent| {
                        sent + Duration::from_millis(options.term_grace_ms)
                    })
                }),
                kill_at.map(|at| at + Duration::from_millis(options.release_confirm_timeout_ms)),
                outstanding.retry_at(),
                placement_due,
            ];
            let until = deadlines
                .into_iter()
                .flatten()
                .fold(now + if busy { PASS } else { IDLE_PASS }, Instant::min);
            wait_for_events(&fds, until);
            if let Some(wake) = control.wake() {
                wake.drain();
            }
        }
    })();
    match result {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            for evidence in backend.preparation_evidence() {
                if let Some(prior) = record
                    .evidence
                    .iter_mut()
                    .find(|e| e.control == evidence.control)
                {
                    *prior = evidence;
                } else {
                    record.evidence.push(evidence);
                }
            }
            // A failed preparation never sends EXEC: the gate is killed before it
            // runs user code. After EXEC no error kills directly (research R3):
            // opportunistic work goes through drain, TERM and KILL with their
            // deadlines, and running Guaranteed work is never signaled for an
            // error. Only a verified owned child is signaled; uncertain release
            // remains charged.
            // Never leave a family stopped by a runtime step.
            if let (Some(actuator), Some(owned), Some(identity)) =
                (actuator.as_mut(), child.as_mut(), record.identity.as_ref())
            {
                let mut family = OwnedFamily {
                    leader: owned,
                    identity,
                    children: children.as_mut(),
                    descendants: &mut descendants,
                    meter: &mut meter,
                };
                if let Err(release_error) = actuator.release(&mut family) {
                    report(
                        "step_release_failed",
                        &request.assignment_id,
                        format!("{release_error:#}"),
                    );
                    // The error path does not tick again, so it retries here, bounded.
                    for _ in 0..RELEASE_RETRIES {
                        std::thread::sleep(RELEASE_RETRY_EVERY);
                        if actuator.release(&mut family).is_ok() {
                            break;
                        }
                    }
                }
                // Never leave a family at a raise either: no agent line reaches it after this.
                if let (Some(from), Some(baseline)) = (nice.raised.take(), nice.baseline) {
                    let change =
                        renice_family(&family.identities(), from, baseline, &mut nice.misdirected);
                    report(
                        "nice_restored",
                        &request.assignment_id,
                        change.describe(baseline),
                    );
                }
            }
            let guaranteed_running = exec_sent
                && request.class == AllocationClass::Guaranteed
                && child.as_ref().is_some_and(|owned| !owned.reaped);
            let child_release = match child.as_mut() {
                Some(_) if guaranteed_running => Err(anyhow::anyhow!(
                    "Guaranteed workload left running after a supervisor error"
                )),
                Some(owned) if exec_sent => drain_chain(owned, &drain, options),
                Some(owned) => owned
                    .kill_and_confirm(Duration::from_millis(options.release_confirm_timeout_ms)),
                None => Ok(()),
            };
            // The run's members go the way of its leader, never Guaranteed work's (FR-087).
            let members_release = if exec_sent && !guaranteed_running {
                let mut gates = children
                    .as_ref()
                    .map(|server| server.gate_pids())
                    .unwrap_or_default();
                if let Some(owned) = child.as_ref().filter(|owned| !owned.reaped) {
                    gates.insert(owned.child.id());
                }
                end_descendants(&mut descendants, &gates, options)
            } else {
                Ok(())
            };
            let family_release = if guaranteed_running {
                Ok(())
            } else {
                children.as_mut().map_or(Ok(()), |server| {
                    server.cleanup(journal, options, &gpu_release)
                })
            };
            let release = child_release
                .and(members_release)
                .and(family_release)
                .and_then(|()| backend.confirm_release())
                .and_then(|()| {
                    if let Some(identity) = &record.identity {
                        gpu_release.confirm(
                            identity.pid,
                            Duration::from_millis(options.release_confirm_timeout_ms),
                        )
                    } else {
                        Ok(())
                    }
                });
            record.phase = if release.is_ok() {
                ExecutionPhase::Released
            } else {
                ExecutionPhase::NeedsReconciliation
            };
            record.detail = format!(
                "Execution failed: {error:#}; cleanup: {}",
                match release {
                    Ok(()) => "verified release".into(),
                    Err(ref e) => format!("unconfirmed ({e:#}); capacity retained"),
                }
            );
            if let Err(persist_error) = journal.transition(&record) {
                return Err(error.context(format!("cleanup state not committed: {persist_error:#}; persisted reservation must remain charged")));
            }
            Err(error.context(record.detail))
        }
    }
}

/// After an error, a run's members follow its leader: SIGTERM, the grace, then SIGKILL,
/// confirmed within the release timeout (FR-087).
fn end_descendants(
    descendants: &mut HostDescendants,
    gates: &std::collections::BTreeSet<u32>,
    options: &SupervisorOptions,
) -> Result<()> {
    let mut ended = std::collections::BTreeSet::new();
    let started = Instant::now();
    let grace = Duration::from_millis(options.term_grace_ms);
    loop {
        descendants.discover(&[], gates)?;
        descendants.reap_orphans(gates)?;
        if descendants.members().next().is_none() {
            return Ok(());
        }
        let signal = if started.elapsed() >= grace {
            libc::SIGKILL
        } else {
            libc::SIGTERM
        };
        descendants.end(signal, &mut ended)?;
        ensure!(
            started.elapsed() < grace + Duration::from_millis(options.release_confirm_timeout_ms),
            "members remain after SIGKILL after a supervisor error"
        );
        std::thread::sleep(PASS);
    }
}

/// Set by SIGTERM, SIGINT or SIGHUP to a supervisor: release the run's steps and drain it
/// (FR-078).
static STOP_SIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn note_stop_signal(_: libc::c_int) {
    STOP_SIGNALLED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Turn SIGTERM, SIGINT and SIGHUP into a drain. Only a supervisor's own process installs
/// it; the gate's exec resets it for the workload.
pub fn install_stop_handlers() -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = note_stop_signal as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        let rc = unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut())
        };
        ensure!(
            rc == 0,
            "supervisor signal handler failed: {}",
            io::Error::last_os_error()
        );
    }
    Ok(())
}

pub(super) fn worker_gate() -> Result<()> {
    // The supervisor that started this gate, before anything can outlive it.
    #[cfg(target_os = "linux")]
    let supervisor = unsafe { libc::getppid() };
    let input = io::stdin();
    let mut input = input.lock();
    let mut line = String::new();
    let bytes = input
        .by_ref()
        .take(2 * 1024 * 1024 + 1)
        .read_line(&mut line)?;
    ensure!(
        bytes > 0 && bytes <= 2 * 1024 * 1024 && line.ends_with('\n'),
        "missing or oversized gate setup"
    );
    let gate: GateRequest = serde_json::from_str(&line)?;
    ensure!(!gate.request.argv.is_empty(), "missing workload argv");
    if let Some(signal) = gate.setup.parent_death_signal {
        ensure!(
            signal == libc::SIGKILL || signal == libc::SIGCONT,
            "invalid parent-death signal"
        );
        #[cfg(target_os = "linux")]
        {
            // SAFETY: sets this gate's own parent-death signal; it survives the exec below.
            let rc =
                unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal as libc::c_ulong, 0, 0, 0) };
            ensure!(
                rc == 0,
                "gate parent-death signal failed: {}",
                io::Error::last_os_error()
            );
            // A supervisor that died before the call left no one to signal this gate.
            ensure!(
                unsafe { libc::getppid() } == supervisor,
                "supervisor exited before the parent-death signal was set"
            );
        }
        #[cfg(not(target_os = "linux"))]
        bail!("the parent-death signal is unavailable on this platform");
    }
    // A session of its own: sharing the supervisor's process group, the workload's group was
    // orphaned when a supervisor died with members stopped, and the kernel sent them SIGHUP and
    // SIGCONT (FR-078, R41). A forked gate is never a group leader, so this cannot fail on that.
    // SAFETY: setsid only changes this gate's own session and process group.
    ensure!(
        unsafe { libc::setsid() } >= 0,
        "gate session failed: {}",
        io::Error::last_os_error()
    );
    if let Some(path) = &gate.setup.cgroup_path {
        #[cfg(target_os = "linux")]
        {
            // Backend created and verified the leaf before this trusted gate.
            // Write only this process's membership, never another PID.
            join_cgroup(path)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            bail!("cgroup gate unavailable on this platform");
        }
    }
    if let Some(adj) = gate.setup.oom_score_adj {
        ensure!(
            adj == OOM_PREFERRED,
            "invalid requested oom_score_adj value"
        );
        #[cfg(target_os = "linux")]
        {
            // Raising only this gate's own value needs no privilege.
            std::fs::write("/proc/self/oom_score_adj", adj.to_string())
                .context("gate oom_score_adj application failed")?;
        }
        #[cfg(not(target_os = "linux"))]
        bail!("oom_score_adj is unavailable on this platform");
    }
    if let Some(nice) = gate.setup.nice {
        ensure!((0..=19).contains(&nice), "invalid requested nice value");
        // SAFETY: changes only the current gate, before user execution.
        let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) };
        ensure!(
            rc == 0,
            "gate nice application failed: {}",
            io::Error::last_os_error()
        );
    }
    if let Some(soft) = gate.setup.nofile_soft {
        // The agent raised its soft limit for its own use; the user's command gets back the
        // one it started with, within the hard limit (FR-077).
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: valid output pointer, then a change to this gate's own soft limit only.
        let rc = unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
                limit.rlim_cur = (soft as libc::rlim_t).min(limit.rlim_max);
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit)
            } else {
                -1
            }
        };
        ensure!(
            rc == 0,
            "gate descriptor limit restore failed: {}",
            io::Error::last_os_error()
        );
    }
    if let Some(cpus) = gate.request.env.get("CEDEGRID_CPU_AFFINITY") {
        apply_current_cpu_affinity(&serde_json::from_str::<Vec<u32>>(cpus)?)?;
    }
    // Started for room a plain principal opened: on one CPU of the scope until the supervisor
    // puts it back on the whole scope (006 FR-007b).
    if let Some(cpu) = gate.setup.cpu_placement {
        apply_current_cpu_affinity(&[cpu])?;
    }
    // The idle class is inherited through exec and fork, so the whole tree has it (003 FR-046).
    // Best effort, not a safety control: a gate the kernel refuses runs without it, and the
    // supervisor's read of the gate's class is the evidence.
    #[cfg(target_os = "linux")]
    if gate.setup.sched_idle {
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: changes only this single-threaded gate's own policy, before user execution.
        unsafe { libc::sched_setscheduler(0, libc::SCHED_IDLE, &param) };
    }
    let id = identity(
        std::process::id(),
        &gate.request.assignment_id,
        gate.generation,
    )?;
    serde_json::to_writer(io::stdout().lock(), &id)?;
    io::stdout().write_all(b"\n")?;
    io::stdout().flush()?;
    line.clear();
    let n = input.by_ref().take(EXEC_LINE_LIMIT).read_line(&mut line)?;
    ensure!(
        n > 0,
        "supervisor disappeared or did not authorize execution"
    );
    let start_cores = parse_exec_line(&line)?;
    drop(input);
    // Best effort, before user code: a grant the kernel refuses leaves the gate on its
    // inherited mask, which the lever moves later (003 research R5).
    #[cfg(target_os = "linux")]
    let started_on = start_cores
        .as_ref()
        .filter(|cpus| crate::supervision::apply_current_cpu_affinity(cpus).is_ok())
        .map(Vec::len);
    #[cfg(not(target_os = "linux"))]
    let started_on: Option<usize> = start_cores.as_ref().and(None);
    let mut command = Command::new(&gate.request.argv[0]);
    command
        .args(&gate.request.argv[1..])
        .current_dir(&gate.request.cwd)
        .envs(&gate.request.env)
        .env_remove("CEDEGRID_PUBLICATION_SPEC")
        .env_remove("CEDEGRID_SUPERVISOR_STATE_ROOT")
        .env_remove("CEDEGRID_SUPERVISOR_NAMESPACE")
        .env("CEDEGRID_ASSIGNMENT_ID", &gate.request.assignment_id)
        .env("CEDEGRID_TASK_ID", &gate.request.task_id)
        .env("CEDEGRID_ATTEMPT_GENERATION", gate.generation.to_string())
        .env("CEDEGRID_DRAIN_FILE", &gate.drain_file)
        .env_remove(crate::execution_model::THREADS_AUTO_MARKER);
    // `threads = "auto"` counts the CPUs the run starts on (003 FR-061).
    if let Some(count) = started_on {
        for name in threads_auto_names(&gate.request.env) {
            command.env(name, count.to_string());
        }
    }
    if gate.setup.tty {
        // The terminal on the gate's standard error is the workload's for all three streams
        // and, in the gate's own new session, its controlling terminal (`run --tty`).
        // SAFETY: TIOCSCTTY on this gate's own descriptor; a refusal leaves output working.
        unsafe { libc::ioctl(2, libc::TIOCSCTTY as _, 0) };
        use std::os::fd::FromRawFd;
        // SAFETY: dup of this gate's own standard error.
        let terminal = || -> Result<Stdio> {
            let fd = unsafe { libc::dup(2) };
            ensure!(
                fd >= 0,
                "cannot share the run's terminal: {}",
                io::Error::last_os_error()
            );
            // SAFETY: a new descriptor owned here.
            Ok(Stdio::from(unsafe { File::from_raw_fd(fd) }))
        };
        command
            .stdin(terminal()?)
            .stdout(terminal()?)
            .stderr(Stdio::inherit());
    } else {
        command
            .stdin(Stdio::from(File::open("/dev/null")?))
            .stdout(
                if gate
                    .request
                    .env
                    .get("CEDEGRID_CAPTURE_OUTPUT")
                    .is_some_and(|v| v == "1")
                {
                    Stdio::inherit()
                } else {
                    Stdio::from(OpenOptions::new().write(true).open("/dev/null")?)
                },
            )
            .stderr(Stdio::inherit());
    }
    if let Some(path) = &gate.resource_target_file {
        command.env("CEDEGRID_RESOURCE_TARGET_FILE", path);
    }
    crate::supervision::launch_trace("gate_exec", &gate.request.assignment_id);
    Err(command.exec()).context("authorized workload exec failed")
}

/// The most one go line to the gate may hold: `EXEC` and a CPU list.
const EXEC_LINE_LIMIT: u64 = 64 * 1024;

/// The supervisor's go line to the gate: `EXEC`, or `EXEC` and the CPUs the family starts on
/// as a JSON list (003 research R5).
fn exec_line(start_cores: Option<&[u32]>) -> Result<String> {
    Ok(match start_cores {
        Some(cpus) => format!("EXEC {}\n", serde_json::to_string(cpus)?),
        None => "EXEC\n".to_owned(),
    })
}

/// The gate's reading of a go line: exactly `exec_line`'s shapes, or a refusal.
fn parse_exec_line(line: &str) -> Result<Option<Vec<u32>>> {
    if line == "EXEC\n" {
        return Ok(None);
    }
    let cpus = line
        .strip_prefix("EXEC ")
        .and_then(|rest| rest.strip_suffix('\n'))
        .and_then(|list| serde_json::from_str::<Vec<u32>>(list).ok())
        .filter(|cpus| !cpus.is_empty());
    ensure!(
        cpus.is_some(),
        "supervisor disappeared or did not authorize execution"
    );
    Ok(cpus)
}

/// The thread-count variables the agent set for `threads = "auto"`, as its marker names them;
/// only those, so a count the run set itself stays.
fn threads_auto_names(env: &std::collections::BTreeMap<String, String>) -> Vec<&'static str> {
    let named = env
        .get(crate::execution_model::THREADS_AUTO_MARKER)
        .map(String::as_str)
        .unwrap_or_default();
    crate::execution_model::THREAD_COUNT_VARIABLES
        .into_iter()
        .filter(|name| named.split(',').any(|item| item == *name))
        .collect()
}

#[cfg(target_os = "linux")]
fn join_cgroup(path: &Path) -> Result<()> {
    use std::{ffi::CString, path::Component};
    ensure!(
        path.is_absolute(),
        "cgroup gate requires an absolute leaf path"
    );
    // Resolve every component through directory handles; never follow a
    // substituted symlink or create/truncate a file through the gate.
    let root_fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    ensure!(root_fd >= 0, "cannot open filesystem root for cgroup join");
    // SAFETY: successful open returns a new owned descriptor.
    let mut dir = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for component in path.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(name) => {
                use std::os::unix::ffi::OsStrExt;
                let name = CString::new(name.as_bytes())?;
                // SAFETY: valid retained directory, bounded NUL-terminated component.
                let fd = unsafe {
                    libc::openat(
                        dir.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                ensure!(
                    fd >= 0,
                    "cgroup gate path traversal failed: {}",
                    io::Error::last_os_error()
                );
                // SAFETY: successful openat returns a new owned descriptor.
                dir = unsafe { OwnedFd::from_raw_fd(fd) };
            }
            _ => bail!("unsafe cgroup gate path component"),
        }
    }
    // SAFETY: initialized native statfs storage and valid retained descriptor.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatfs(dir.as_raw_fd(), &mut info) };
    ensure!(
        rc == 0 && info.f_type as u64 == 0x6367_7270,
        "cgroup gate refuses a leaf outside cgroup v2"
    );
    // SAFETY: relative open under the verified cgroup filesystem handle.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c"cgroup.procs".as_ptr(),
            libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    ensure!(
        fd >= 0,
        "cannot open cgroup membership for self-join: {}",
        io::Error::last_os_error()
    );
    // SAFETY: successful openat returns a new owned descriptor.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(format!("{}\n", std::process::id()).as_bytes())?;
    Ok(())
}

/// The gate's `oom_score_adj` before user code runs: the baseline OOM order by fault never
/// writes below (FR-023).
fn oom_baseline_evidence(pid: u32) -> Result<ControlEvidence> {
    let baseline: i32 = fs::read_to_string(format!("/proc/{pid}/oom_score_adj"))
        .context("cannot read the gate oom_score_adj")?
        .trim()
        .parse()?;
    Ok(ControlEvidence {
        control: "memory.oom_score_adj".into(),
        available: Some(true),
        permitted: Some(true),
        configured: true,
        applied: false,
        fallback: false,
        scope: format!("direct_child:{pid}"),
        requested: None,
        effective: Some(baseline.to_string()),
        detail: "Launch baseline; raised to 1000 only while this task is part of own memory above its fair share".into(),
    })
}

/// The idle scheduling class of an owned, unreaped gate, read back from the kernel (003
/// FR-046). Best effort: a gate without it still runs, and this says so.
fn sched_idle_evidence(pid: u32, scope: String, own_cgroup: bool) -> ControlEvidence {
    let mut evidence = ControlEvidence {
        control: "cpu.sched_idle".into(),
        available: Some(cfg!(target_os = "linux")),
        permitted: None,
        configured: true,
        applied: false,
        fallback: true,
        scope,
        requested: Some("SCHED_IDLE".into()),
        effective: None,
        detail: String::new(),
    };
    #[cfg(target_os = "linux")]
    {
        if own_cgroup {
            evidence.detail =
                "The run has its own CPU cgroup, where the idle class yields to no other work, so it starts without it".into();
            return evidence;
        }
        // SAFETY: a read-only query of the verified, unreaped owned gate.
        let policy = unsafe { libc::sched_getscheduler(pid as libc::pid_t) };
        evidence.effective = Some(match policy {
            libc::SCHED_OTHER => "SCHED_OTHER".into(),
            libc::SCHED_BATCH => "SCHED_BATCH".into(),
            libc::SCHED_IDLE => "SCHED_IDLE".into(),
            other => other.to_string(),
        });
        if policy == libc::SCHED_IDLE {
            evidence.permitted = Some(true);
            evidence.applied = true;
            evidence.fallback = false;
            evidence.detail = "Idle scheduling class entered before exec and inherited by every descendant; kept until the run restarts".into();
        } else {
            evidence.detail =
                "The gate is not in the idle scheduling class, so the run starts without it".into();
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, own_cgroup);
        evidence.detail =
            "This platform has no idle scheduling class, so the run starts without it".into();
    }
    evidence
}

/// Set a family member's `oom_score_adj` and return its value before. The member's `/proc`
/// directory is opened once and checked against its start time before and after the write;
/// that descriptor stops working if the process exits, so a reused PID is never written
/// (Principle I, FR-023).
#[cfg(target_os = "linux")]
fn set_oom_score_adj(identity: &ProcessIdentity, value: i32) -> Result<i32> {
    oom_score_adj(identity, Some(value))
}

/// A family member's `oom_score_adj`, read the same way and never written.
#[cfg(target_os = "linux")]
fn read_oom_score_adj(identity: &ProcessIdentity) -> Result<i32> {
    oom_score_adj(identity, None)
}

#[cfg(target_os = "linux")]
fn oom_score_adj(identity: &ProcessIdentity, value: Option<i32>) -> Result<i32> {
    use std::ffi::CString;
    let path = CString::new(format!("/proc/{}", identity.pid))?;
    // SAFETY: a NUL-terminated path; a successful open returns a new descriptor.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    ensure!(fd >= 0, "cannot open the member's /proc directory");
    // SAFETY: successful open returns a new owned descriptor.
    let dir = unsafe { OwnedFd::from_raw_fd(fd) };
    let open = |name: &std::ffi::CStr, flags: i32| -> Result<File> {
        // SAFETY: relative open under the member's retained /proc directory.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC) };
        ensure!(fd >= 0, "{}", io::Error::last_os_error());
        // SAFETY: successful openat returns a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    };
    let start_time = || -> Result<u64> {
        // A name that is not UTF-8 must not make the stat line unreadable.
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut open(c"stat", libc::O_RDONLY)?, &mut bytes)?;
        let stat = String::from_utf8_lossy(&bytes);
        let after_name = stat
            .rsplit_once(')')
            .context("invalid /proc process stat")?
            .1;
        Ok(after_name
            .split_whitespace()
            .nth(19)
            .context("missing process start ticks")?
            .parse()?)
    };
    ensure!(
        start_time()? == identity.start_time,
        "the PID no longer names the verified process"
    );
    let mut before = String::new();
    io::Read::read_to_string(&mut open(c"oom_score_adj", libc::O_RDONLY)?, &mut before)?;
    let before: i32 = before.trim().parse()?;
    let Some(value) = value else {
        ensure!(
            start_time()? == identity.start_time,
            "the PID no longer names the verified process after the read"
        );
        return Ok(before);
    };
    open(c"oom_score_adj", libc::O_WRONLY)?.write_all(value.to_string().as_bytes())?;
    ensure!(
        start_time()? == identity.start_time,
        "the PID no longer names the verified process after the write"
    );
    Ok(before)
}

#[cfg(not(target_os = "linux"))]
fn set_oom_score_adj(_identity: &ProcessIdentity, _value: i32) -> Result<i32> {
    bail!("oom_score_adj is unavailable on this platform")
}

#[cfg(not(target_os = "linux"))]
fn read_oom_score_adj(_identity: &ProcessIdentity) -> Result<i32> {
    bail!("oom_score_adj is unavailable on this platform")
}

/// The unprotected nice raise in force on the run, if any (006 FR-016).
#[derive(Debug, Default)]
struct NiceRaise {
    raised: Option<i32>,
    /// The launch value, fixed at the first raise.
    baseline: Option<i32>,
    /// Threads possibly misdirected by an earlier call: never touched again.
    misdirected: std::collections::BTreeSet<u32>,
}
impl NiceRaise {
    /// The threads to move for `value`: from the value they run at to the one they get, or
    /// nothing to do. A raise goes only below the launch value and never below
    /// `LOWEST_RAISE_NICE`.
    fn step(&self, value: Option<i32>, baseline: i32) -> Result<Option<(i32, i32)>> {
        if let Some(value) = value {
            ensure!(
                (crate::actuation::LOWEST_RAISE_NICE..baseline).contains(&value),
                "nice {value} is not a raise from {baseline}"
            );
        }
        Ok(match (self.raised, value) {
            (None, Some(to)) => Some((baseline, to)),
            (Some(from), None) => Some((from, baseline)),
            (Some(from), Some(to)) if from != to => Some((from, to)),
            _ => None,
        })
    }
}

/// What a renice did across the family's threads (006 FR-016).
#[derive(Debug, Default, PartialEq, Eq)]
struct NiceChange {
    changed: usize,
    /// Threads at another value than the one moved from, which the run set itself.
    kept: usize,
    /// Threads whose identity could not be confirmed around the call.
    unverified: Vec<u32>,
    failed: Vec<String>,
}
impl NiceChange {
    fn describe(&self, to: i32) -> String {
        let mut detail = format!("threads at nice {to}: {}", self.changed);
        if self.kept > 0 {
            detail.push_str(&format!("; left at the value the run set: {}", self.kept));
        }
        if !self.unverified.is_empty() {
            detail.push_str(&format!(
                "; possibly misdirected, as their identity could not be confirmed after the call, and not touched again: {:?}",
                self.unverified
            ));
        }
        if !self.failed.is_empty() {
            detail.push_str(&format!("; not changed: {}", self.failed.join("; ")));
        }
        detail
    }
}

/// The affinity lever in one supervisor (003 FR-043, research R4).
#[derive(Debug, Default)]
struct CoreHold {
    /// The CPUs the family is held on now.
    target: Option<Vec<u32>>,
    /// The masks this supervisor launched the family with or set, newest last: a thread on
    /// another one set its own.
    ours: std::collections::VecDeque<Vec<u32>>,
    /// Threads whose identity failed a check around a call; never touched again.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    misdirected: std::collections::BTreeSet<u32>,
    /// Threads already reported for setting their own mask.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    reported_own: std::collections::BTreeSet<u32>,
}

/// The supervisor's own CPU mask, which the family inherited at launch.
fn own_cpu_mask() -> Result<Vec<u32>> {
    #[cfg(target_os = "linux")]
    {
        read_cpu_affinity(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        bail!("CPU affinity per thread is Linux only")
    }
}

/// A new pseudo-terminal pair, both ends closed on exec here: the master stays with this
/// supervisor and the slave goes to the gate only as its standard error.
fn open_terminal() -> Result<(File, File)> {
    use std::os::fd::FromRawFd;
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty writes two new descriptors; the name, termios and size are not used.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    ensure!(
        rc == 0,
        "cannot open a terminal for the run: {}",
        io::Error::last_os_error()
    );
    // SAFETY: both descriptors were just opened and are owned here alone.
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: sets close-on-exec on a descriptor this process owns.
        ensure!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
            "cannot mark the run's terminal close-on-exec: {}",
            io::Error::last_os_error()
        );
    }
    Ok((master, slave))
}

/// What the lever does with one thread.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum ThreadPlacement {
    /// Already on the target.
    Keep,
    /// On a mask the lever set or launched with: moved to the target.
    Move,
    /// On a mask the run set itself: reported, not overridden.
    Own,
}

impl CoreHold {
    /// Masks remembered as the lever's own; a thread still on an older one is treated as the
    /// run's choice.
    const MASKS: usize = 16;

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn placement(&self, current: &[u32], target: &[u32]) -> ThreadPlacement {
        if current == target {
            ThreadPlacement::Keep
        } else if self.ours.iter().any(|mask| mask.as_slice() == current) {
            ThreadPlacement::Move
        } else {
            ThreadPlacement::Own
        }
    }

    fn remember(&mut self, mask: Vec<u32>) {
        self.ours.retain(|known| *known != mask);
        self.ours.push_back(mask);
        while self.ours.len() > Self::MASKS {
            self.ours.pop_front();
        }
    }
}

/// What one pass of the affinity lever did.
#[derive(Debug, Default, PartialEq, Eq)]
struct CoreChange {
    moved: usize,
    /// Threads on a mask the run set itself, reported once each.
    own: Vec<u32>,
    /// Threads whose identity could not be confirmed around the call: possibly misdirected.
    unverified: Vec<u32>,
    failed: Vec<String>,
}
impl CoreChange {
    fn worth_reporting(&self) -> bool {
        self.moved > 0
            || !self.own.is_empty()
            || !self.unverified.is_empty()
            || !self.failed.is_empty()
    }
    fn describe(&self, cpus: &[u32]) -> String {
        let mut detail = format!("threads moved to CPUs {cpus:?}: {}", self.moved);
        if !self.own.is_empty() {
            detail.push_str(&format!(
                "; left on the CPUs the run chose for them: {:?}",
                self.own
            ));
        }
        if !self.unverified.is_empty() {
            detail.push_str(&format!(
                "; possibly misdirected, as their identity could not be confirmed around the call, and not touched again: {:?}",
                self.unverified
            ));
        }
        if !self.failed.is_empty() {
            detail.push_str(&format!("; not changed: {}", self.failed.join("; ")));
        }
        detail
    }
}

/// Holds every thread of the verified family members on `cpus`, under the constitution's rule
/// for calls that take only a thread ID: the member's start time is checked before and after,
/// each thread's identity is fixed as for the placement release, and a thread whose check
/// fails is never touched again.
fn hold_family_cores(members: &[ProcessIdentity], cpus: &[u32], hold: &mut CoreHold) -> CoreChange {
    let mut change = CoreChange::default();
    #[cfg(target_os = "linux")]
    for member in members {
        if let Err(error) = hold_member_cores(member, cpus, hold, &mut change) {
            change.failed.push(format!("pid {}: {error:#}", member.pid));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (members, cpus, hold);
        change
            .failed
            .push("CPU affinity per thread is Linux only".into());
    }
    change
}

#[cfg(target_os = "linux")]
fn hold_member_cores(
    member: &ProcessIdentity,
    cpus: &[u32],
    hold: &mut CoreHold,
    change: &mut CoreChange,
) -> Result<()> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for id in cpus {
        ensure!(
            (*id as usize) < libc::CPU_SETSIZE as usize,
            "CPU affinity exceeds supported native mask"
        );
        // SAFETY: the index is within the set's size.
        unsafe { libc::CPU_SET(*id as usize, &mut set) };
    }
    hold_member_cores_with(
        &ThreadSource::host(),
        member,
        cpus,
        hold,
        change,
        read_cpu_affinity,
        |tid| {
            // SAFETY: a valid set for a thread of a verified member whose identity was just
            // fixed.
            let rc = unsafe {
                libc::sched_setaffinity(tid as libc::pid_t, std::mem::size_of_val(&set), &set)
            };
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        },
    )
}

/// The lever's pass over one member through the thread-ID call, with the thread mask's `read`
/// and `set` given: a thread on one of the lever's masks moves, one on its own mask is reported
/// once, and one whose check failed around a call is never touched again.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn hold_member_cores_with(
    source: &ThreadSource,
    member: &ProcessIdentity,
    cpus: &[u32],
    hold: &mut CoreHold,
    change: &mut CoreChange,
    read: impl Fn(u32) -> Result<Vec<u32>>,
    mut set: impl FnMut(u32) -> io::Result<()>,
) -> Result<()> {
    let pid = member.pid;
    let same = || source.member_start(pid) == Some(member.start_time);
    let (mut pass, mut own) = (ThreadPass::default(), Vec::new());
    let result = thread_id_call(source, pid, same, &hold.misdirected, &mut pass, |tid| {
        let current = match read(tid) {
            Ok(current) => current,
            Err(error) => return Ok(ThreadStep::Failed(format!("{error:#}"))),
        };
        Ok(match hold.placement(&current, cpus) {
            ThreadPlacement::Keep => ThreadStep::Left,
            ThreadPlacement::Own => {
                own.push(tid);
                ThreadStep::Left
            }
            ThreadPlacement::Move => match set(tid) {
                Ok(()) => ThreadStep::Made,
                Err(error) => ThreadStep::Failed(error.to_string()),
            },
        })
    });
    for tid in own {
        if hold.reported_own.insert(tid) {
            change.own.push(tid);
        }
    }
    change.moved += pass.done.len();
    change.failed.extend(
        pass.failed
            .into_iter()
            .map(|(tid, reason)| format!("thread {tid}: {reason}")),
    );
    hold.misdirected.extend(pass.misdirected.iter().copied());
    change.unverified.extend(pass.misdirected);
    result
}

/// Moves every thread of the verified family members that runs at `from` to `to`. Nice is
/// per thread on Linux, and a thread inherits its creator's, so threads and processes started
/// during a raise carry it and return with the rest. Each call takes only a thread ID, so the
/// constitution's rule applies: the member's start time is checked before and after, and each
/// thread's identity is fixed as for the placement release.
fn renice_family(
    members: &[ProcessIdentity],
    from: i32,
    to: i32,
    misdirected: &mut std::collections::BTreeSet<u32>,
) -> NiceChange {
    let mut change = NiceChange::default();
    #[cfg(target_os = "linux")]
    for member in members {
        if let Err(error) = renice_member(member, from, to, misdirected, &mut change) {
            change.failed.push(format!("pid {}: {error:#}", member.pid));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (members, from, to, misdirected);
        change.failed.push("nice per thread is Linux only".into());
    }
    change
}

#[cfg(target_os = "linux")]
fn renice_member(
    member: &ProcessIdentity,
    from: i32,
    to: i32,
    misdirected: &mut std::collections::BTreeSet<u32>,
    change: &mut NiceChange,
) -> Result<()> {
    let pid = member.pid;
    let source = ThreadSource::host();
    let same = || source.member_start(pid) == Some(member.start_time);
    let (mut pass, mut kept) = (ThreadPass::default(), 0);
    // A thread whose check failed after a call is never touched again (Principle I).
    let result = thread_id_call(&source, pid, same, misdirected, &mut pass, |tid| {
        // A thread that exits before its value is read fails alone; the rest still move.
        match thread_nice(tid) {
            Ok(value) if value != from => {
                kept += 1;
                return Ok(ThreadStep::Left);
            }
            Ok(_) => {}
            Err(error) => return Ok(ThreadStep::Failed(format!("{error:#}"))),
        }
        // SAFETY: a thread of a verified member whose identity was just fixed.
        let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, to) };
        Ok(if rc == 0 {
            ThreadStep::Made
        } else {
            ThreadStep::Failed(io::Error::last_os_error().to_string())
        })
    });
    change.kept += kept;
    change.changed += pass.done.len();
    change.failed.extend(
        pass.failed
            .into_iter()
            .map(|(tid, reason)| format!("thread {tid}: {reason}")),
    );
    misdirected.extend(pass.misdirected.iter().copied());
    change.unverified.extend(pass.misdirected);
    result
}

/// The leader's main thread's nice value, while the leader is still this run's.
fn leader_nice(identity: &ProcessIdentity) -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        let value = thread_nice(identity.pid).ok()?;
        (crate::kernel::process_start_time(identity.pid) == Some(identity.start_time))
            .then_some(value)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = identity;
        None
    }
}

/// A thread's nice value. -1 is a valid one, so errno tells a failure apart.
#[cfg(target_os = "linux")]
fn thread_nice(tid: u32) -> Result<i32> {
    // SAFETY: errno is this thread's; getpriority only reads.
    unsafe { *libc::__errno_location() = 0 };
    // SAFETY: a read of one thread's priority.
    let value = unsafe { libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t) };
    // SAFETY: as above.
    let errno = unsafe { *libc::__errno_location() };
    ensure!(
        value != -1 || errno == 0,
        "{}",
        io::Error::from_raw_os_error(errno)
    );
    Ok(value)
}

/// The run's OOM preference over time and each member's own baseline (FR-023).
#[derive(Default)]
struct OomMarks {
    preferred: bool,
    /// Marked spells in boot-time ticks, the last 16: `oom_score_adj` is inherited across
    /// fork, so a member that started in one carries CedeGrid's mark, not its own value.
    spells: std::collections::VecDeque<(u64, Option<u64>)>,
    /// Each member's own baseline but the leader's, which its launch evidence holds.
    baselines: BTreeMap<(u32, u64), i32>,
    /// Members marked in this spell.
    marked: std::collections::BTreeSet<(u32, u64)>,
}
impl OomMarks {
    fn mark(&mut self, preferred: bool, now: u64) {
        match (self.preferred, preferred) {
            (false, true) => {
                self.spells.push_back((now, None));
                if self.spells.len() > 16 {
                    self.spells.pop_front();
                }
            }
            (true, false) => {
                if let Some(spell) = self.spells.back_mut() {
                    spell.1 = Some(now);
                }
                self.marked.clear();
            }
            _ => {}
        }
        self.preferred = preferred;
    }
    fn during(&self, start: u64) -> bool {
        self.spells
            .iter()
            .any(|(from, to)| start >= *from && to.is_none_or(|to| start <= to))
    }
}

/// Boot-time ticks for marked spells; an unreadable clock counts every member as started in
/// the spell, so it takes its parent's baseline rather than a possible mark.
fn spell_ticks(start: bool) -> u64 {
    #[cfg(target_os = "linux")]
    if let Ok(ticks) = super::family::boot_ticks() {
        return ticks;
    }
    if start { 0 } else { u64::MAX }
}

/// Record each new member's own baseline, and mark it while its run is marked (FR-023). A
/// member that started in a marked spell takes its parent member's baseline; an orphan, whose
/// parent is gone, the leader's.
fn settle_oom(
    family: &OwnedFamily<'_>,
    oom: &mut OomMarks,
    leader: Option<i32>,
) -> (Vec<crate::supervision::OomChange>, Vec<String>) {
    let (mut changes, mut details) = (Vec::new(), Vec::new());
    let identities = family.identities();
    let key = |id: &ProcessIdentity| (id.pid, id.start_time);
    let leader_key = key(family.identity);
    oom.baselines
        .retain(|k, _| identities.iter().any(|id| key(id) == *k));
    oom.marked
        .retain(|k| identities.iter().any(|id| key(id) == *k));
    for identity in &identities {
        let member = key(identity);
        if member != leader_key && !oom.baselines.contains_key(&member) {
            let inherited = family
                .descendants
                .members()
                .find(|m| m.pid == identity.pid && m.start_time == identity.start_time)
                .filter(|m| oom.during(m.start_time))
                .map(|m| {
                    identities
                        .iter()
                        .find(|id| id.pid == m.parent)
                        .and_then(|parent| {
                            if key(parent) == leader_key {
                                leader
                            } else {
                                oom.baselines.get(&key(parent)).copied()
                            }
                        })
                        .or(leader)
                });
            match inherited {
                Some(Some(baseline)) => {
                    oom.baselines.insert(member, baseline);
                }
                Some(None) => details.push(format!("pid {} has no known baseline", identity.pid)),
                None => match read_oom_score_adj(identity) {
                    Ok(baseline) => {
                        oom.baselines.insert(member, baseline);
                    }
                    Err(error) => details.push(format!(
                        "pid {} skipped as possibly misdirected: {error:#}",
                        identity.pid
                    )),
                },
            }
        }
        if oom.preferred && member != leader_key && oom.marked.insert(member) {
            match set_oom_score_adj(identity, OOM_PREFERRED) {
                Ok(from) => changes.push(crate::supervision::OomChange {
                    pid: identity.pid,
                    from,
                    to: OOM_PREFERRED,
                }),
                Err(error) => {
                    oom.marked.remove(&member);
                    details.push(format!(
                        "pid {} skipped as possibly misdirected: {error:#}",
                        identity.pid
                    ));
                }
            }
        }
    }
    (changes, details)
}

#[cfg(target_os = "linux")]
pub(super) fn identity(pid: u32, assignment: &str, generation: u64) -> Result<ProcessIdentity> {
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned();
    ensure!(!boot_id.is_empty(), "missing kernel boot identity");
    let stat = crate::kernel::read_text_lossy(format!("/proc/{pid}/stat"))?;
    let after_name = stat
        .rsplit_once(')')
        .context("invalid /proc process stat")?
        .1;
    // First field after ')' is field 3; starttime is field 22.
    let start_time = after_name
        .split_whitespace()
        .nth(19)
        .context("missing process start ticks")?
        .parse()?;
    Ok(ProcessIdentity {
        pid,
        boot_id,
        start_time,
        assignment_id: assignment.into(),
        generation,
    })
}
#[cfg(target_os = "macos")]
pub(super) fn identity(pid: u32, assignment: &str, generation: u64) -> Result<ProcessIdentity> {
    // SAFETY: initialized structure, exact libproc ABI size and valid pointer.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    let read = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size as i32,
        )
    };
    ensure!(
        read == size as i32 && info.pbi_pid == pid,
        "cannot verify native process identity: {}",
        io::Error::last_os_error()
    );
    let mut uuid = [0u8; 128];
    let mut len = uuid.len();
    // SAFETY: read-only sysctl into bounded writable storage.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            uuid.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    ensure!(
        rc == 0 && len <= uuid.len() && len > 1,
        "cannot read native boot identity"
    );
    let boot_id = std::str::from_utf8(&uuid[..len])?
        .trim_end_matches('\0')
        .to_owned();
    let start_time = info
        .pbi_start_tvsec
        .checked_mul(1_000_000)
        .and_then(|v| v.checked_add(info.pbi_start_tvusec))
        .context("native process start overflow")?;
    Ok(ProcessIdentity {
        pid,
        boot_id,
        start_time,
        assignment_id: assignment.into(),
        generation,
    })
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn identity(_pid: u32, _assignment: &str, _generation: u64) -> Result<ProcessIdentity> {
    bail!("native process identity is unavailable on this platform")
}
/// One bookkeeping source's failing spell: its failure is reported when a spell starts, and
/// a success ends it, apart from every other source's (R3).
/// The supervisor as its run's child subreaper; the previous setting returns on drop, so an
/// in-process supervisor leaves its process as it found it (FR-083).
#[cfg(target_os = "linux")]
struct Subreaper(libc::c_int);
#[cfg(target_os = "linux")]
impl Subreaper {
    fn set() -> Result<Self> {
        let mut previous: libc::c_int = 0;
        // SAFETY: PR_GET_CHILD_SUBREAPER writes one int; PR_SET_CHILD_SUBREAPER takes a flag.
        ensure!(
            unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut previous) } == 0
                && unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } == 0,
            "cannot become the run's child subreaper: {}",
            io::Error::last_os_error()
        );
        Ok(Self(previous))
    }
}
#[cfg(target_os = "linux")]
impl Drop for Subreaper {
    fn drop(&mut self) {
        // SAFETY: restores a flag this process set; failure leaves it a subreaper.
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, self.0) };
    }
}

#[derive(Default)]
struct Spell(bool);
impl Spell {
    /// Records this turn's result; true when it starts a failing spell.
    fn starts(&mut self, failed: bool) -> bool {
        !std::mem::replace(&mut self.0, failed) && failed
    }
}

#[cfg(test)]
mod nice_tests {
    use super::NiceRaise;

    /// A raise goes only below the launch value and never below -10; it moves threads from the
    /// launch value to the raise, from one raise to another, and back (006 FR-016).
    #[test]
    fn a_nice_raise_moves_between_the_launch_value_and_the_raise() {
        let fresh = NiceRaise::default();
        assert_eq!(fresh.step(Some(-5), 0).unwrap(), Some((0, -5)));
        assert_eq!(fresh.step(Some(4), 10).unwrap(), Some((10, 4)));
        assert_eq!(fresh.step(None, 0).unwrap(), None);
        for refused in [0, 3, -11] {
            assert!(fresh.step(Some(refused), 0).is_err(), "{refused}");
        }
        let raised = NiceRaise {
            raised: Some(-5),
            baseline: Some(0),
            misdirected: Default::default(),
        };
        assert_eq!(raised.step(None, 0).unwrap(), Some((-5, 0)));
        assert_eq!(raised.step(Some(-10), 0).unwrap(), Some((-5, -10)));
        assert_eq!(raised.step(Some(-5), 0).unwrap(), None);
    }
}

#[cfg(test)]
mod core_tests {
    use super::{CoreHold, ThreadPlacement};

    /// A thread on the launch mask or on a mask the lever set moves to the target; a thread on
    /// any other mask set it itself and is left alone; the lever forgets its oldest masks past
    /// its bound, so a thread still on one counts as the run's choice (003 R4).
    #[test]
    fn the_lever_moves_only_threads_on_its_own_masks() {
        let mut hold = CoreHold::default();
        hold.remember(vec![0, 1, 2, 3]);
        assert_eq!(
            hold.placement(&[0, 1, 2, 3], &[0, 1]),
            ThreadPlacement::Move
        );
        assert_eq!(hold.placement(&[0, 1], &[0, 1]), ThreadPlacement::Keep);
        assert_eq!(hold.placement(&[3], &[0, 1]), ThreadPlacement::Own);
        hold.remember(vec![0, 1]);
        // Growing back is the same move: reversible.
        assert_eq!(
            hold.placement(&[0, 1], &[0, 1, 2, 3]),
            ThreadPlacement::Move
        );
        for cpu in 10..10 + CoreHold::MASKS as u32 {
            hold.remember(vec![cpu]);
        }
        assert_eq!(hold.ours.len(), CoreHold::MASKS);
        assert_eq!(hold.placement(&[0, 1, 2, 3], &[0]), ThreadPlacement::Own);
        // Remembering a known mask again keeps one copy, as the newest.
        hold.remember(vec![10]);
        assert_eq!(hold.ours.back(), Some(&vec![10]));
        assert_eq!(hold.ours.iter().filter(|mask| **mask == [10]).count(), 1);
    }
}

/// Principle I's rule for calls that take only a thread ID (003 FR-043, T074–T077): against a
/// fake `/proc` with injected calls on every platform, and against real threads on Linux.
#[cfg(test)]
mod exec_line_tests {
    use super::*;

    /// 003 research R5: the go line is `EXEC` or `EXEC` with a CPU list, and the gate reads
    /// back exactly what the supervisor wrote; anything else keeps the gate blocked.
    #[test]
    fn the_go_line_carries_the_start_cores_or_nothing() {
        assert_eq!(exec_line(None).unwrap(), "EXEC\n");
        assert_eq!(parse_exec_line("EXEC\n").unwrap(), None);
        let line = exec_line(Some(&[2, 3, 12])).unwrap();
        assert_eq!(line, "EXEC [2,3,12]\n");
        assert_eq!(parse_exec_line(&line).unwrap(), Some(vec![2, 3, 12]));
        for refused in [
            "",
            "EXEC",
            "EXEC []\n",
            "EXEC [1,-2]\n",
            "EXEC 1,2\n",
            "EXECUTE\n",
            "EXEC [1]\nEXEC\n",
            "exec\n",
        ] {
            assert!(parse_exec_line(refused).is_err(), "{refused:?}");
        }
    }

    /// FR-061: only the variables the agent's marker names take the starting count.
    #[test]
    fn only_the_agents_thread_variables_take_the_start_count() {
        let env = std::collections::BTreeMap::from([
            (
                crate::execution_model::THREADS_AUTO_MARKER.to_owned(),
                "OMP_NUM_THREADS,OPENBLAS_NUM_THREADS,PATH".to_owned(),
            ),
            ("MKL_NUM_THREADS".to_owned(), "3".to_owned()),
        ]);
        assert_eq!(
            threads_auto_names(&env),
            ["OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS"]
        );
        assert!(threads_auto_names(&Default::default()).is_empty());
    }
}

#[cfg(test)]
mod thread_id_tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    const PID: u32 = 4000;
    const START: u64 = 500;
    /// The mask the fake run was launched with, which the lever counts as its own.
    const LAUNCH: [u32; 4] = [0, 1, 2, 3];

    /// A `stat` line whose start time, field 22, is `start`. The command name holds a space and
    /// a parenthesis, as a real one may.
    fn stat_line(pid: u32, start: u64) -> String {
        format!("{pid} (a b) c) S{} {start}\n", " 0".repeat(18))
    }

    /// A fake `/proc` of members and their threads, each with its start time.
    struct FakeProc(tempfile::TempDir);
    impl FakeProc {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }
        /// The start-time path, as thread pidfds unavailable or the test switch leave it.
        fn source(&self) -> ThreadSource {
            ThreadSource {
                proc: self.0.path().to_owned(),
                pidfds: false,
            }
        }
        fn entry(&self, pid: u32) -> PathBuf {
            self.0.path().join(pid.to_string())
        }
        fn task(&self, pid: u32, tid: u32) -> PathBuf {
            self.entry(pid).join("task").join(tid.to_string())
        }
        /// A member with this start time, or the process that now has its PID.
        fn member(&self, pid: u32, start: u64) {
            fs::create_dir_all(self.entry(pid).join("task")).unwrap();
            fs::write(self.entry(pid).join("stat"), stat_line(pid, start)).unwrap();
        }
        /// A thread of `pid`, or a new thread that took the ID.
        fn thread(&self, pid: u32, tid: u32, start: u64) {
            fs::create_dir_all(self.task(pid, tid)).unwrap();
            fs::write(self.task(pid, tid).join("stat"), stat_line(tid, start)).unwrap();
        }
        /// The thread exits: its entry goes.
        fn exit(&self, pid: u32, tid: u32) {
            fs::remove_dir_all(self.task(pid, tid)).unwrap();
        }
    }

    fn member_of(pid: u32, start_time: u64) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            boot_id: "boot".into(),
            start_time,
            assignment_id: "a".into(),
            generation: 1,
        }
    }

    /// The run `PID`, started at `START`, with threads `PID`, 4001 and 4002.
    fn run() -> FakeProc {
        let proc = FakeProc::new();
        proc.member(PID, START);
        for (tid, start) in [(PID, START), (4001, START + 10), (4002, START + 20)] {
            proc.thread(PID, tid, start);
        }
        proc
    }

    /// A lever that launched the run on `LAUNCH`, and every thread's mask.
    fn lever() -> (CoreHold, RefCell<BTreeMap<u32, Vec<u32>>>) {
        let mut hold = CoreHold::default();
        hold.remember(LAUNCH.to_vec());
        let masks = [PID, 4001, 4002].map(|tid| (tid, LAUNCH.to_vec()));
        (hold, RefCell::new(masks.into_iter().collect()))
    }

    /// One lever pass over the fake run toward `cpus`, with injected mask reads and moves;
    /// `during` runs inside each move. Returns what the pass did and the threads it moved,
    /// sorted, as the task directory's order is the filesystem's.
    fn lever_pass(
        proc: &FakeProc,
        hold: &mut CoreHold,
        masks: &RefCell<BTreeMap<u32, Vec<u32>>>,
        cpus: &[u32],
        during: impl Fn(u32),
    ) -> (CoreChange, Result<()>, Vec<u32>) {
        let mut change = CoreChange::default();
        let mut calls = Vec::new();
        let result = hold_member_cores_with(
            &proc.source(),
            &member_of(PID, START),
            cpus,
            hold,
            &mut change,
            |tid| {
                masks
                    .borrow()
                    .get(&tid)
                    .cloned()
                    .context("no mask for this thread")
            },
            |tid| {
                calls.push(tid);
                masks.borrow_mut().insert(tid, cpus.to_vec());
                during(tid);
                Ok(())
            },
        );
        calls.sort_unstable();
        change.unverified.sort_unstable();
        (change, result, calls)
    }

    /// T074: a member whose entry is gone, or whose start time is not the run's (its PID now
    /// another process's), gets no call, even with its threads still listed, and nothing counts
    /// as applied: neither in the thread-ID call nor in the lever, which marks no thread.
    #[test]
    fn thread_id_call_skips_a_member_that_is_gone_or_no_longer_the_runs() {
        let stat_gone = run();
        fs::remove_file(stat_gone.entry(PID).join("stat")).unwrap();
        let entry_gone = run();
        fs::remove_dir_all(entry_gone.entry(PID)).unwrap();
        let reused = run();
        reused.member(PID, START + 1);
        for proc in [stat_gone, entry_gone, reused] {
            let source = proc.source();
            let (mut pass, mut steps) = (ThreadPass::default(), Vec::new());
            let result = thread_id_call(
                &source,
                PID,
                || source.member_start(PID) == Some(START),
                &BTreeSet::new(),
                &mut pass,
                |tid| {
                    steps.push(tid);
                    Ok(ThreadStep::Made)
                },
            );
            let error = result.unwrap_err().to_string();
            assert!(error.contains("no longer this run's"), "{error}");
            assert!(steps.is_empty(), "{steps:?}");
            assert_eq!(pass, ThreadPass::default());

            let (mut hold, masks) = lever();
            let (change, result, calls) = lever_pass(&proc, &mut hold, &masks, &[0, 1], |_| {});
            assert!(result.is_err());
            assert!(calls.is_empty(), "{calls:?}");
            assert_eq!(change, CoreChange::default());
            assert!(hold.misdirected.is_empty());
        }
    }

    /// T078: the member is checked before each call, not only before the pass: once its entry
    /// holds another start time, no further thread of it gets a call, and the thread called just
    /// before counts as possibly misdirected.
    #[test]
    fn thread_id_call_checks_the_member_before_each_call() {
        let proc = run();
        let source = proc.source();
        let (mut pass, mut steps) = (ThreadPass::default(), Vec::new());
        let result = thread_id_call(
            &source,
            PID,
            || source.member_start(PID) == Some(START),
            &BTreeSet::new(),
            &mut pass,
            |tid| {
                steps.push(tid);
                // The member's process ID is reused during the first call.
                proc.member(PID, START + 1);
                Ok(ThreadStep::Made)
            },
        );
        let error = result.unwrap_err().to_string();
        assert!(error.contains("no longer this run's"), "{error}");
        // Whichever thread the directory lists first.
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(pass.misdirected, steps);
        assert!(pass.done.is_empty());
    }

    /// T075: a thread that exits during the call, or whose entry then holds another start time
    /// (its ID taken by a new thread of the member), is reported as possibly misdirected and kept
    /// in the lever's misdirected set. It is never touched again, even when its ID is listed
    /// once more, while the member's other threads follow the next grant.
    #[test]
    fn thread_id_call_reports_a_thread_that_exits_during_the_call_and_never_touches_it_again() {
        let proc = run();
        let (mut hold, masks) = lever();
        let (change, result, calls) =
            lever_pass(&proc, &mut hold, &masks, &[0, 1], |tid| match tid {
                4001 => proc.exit(PID, 4001),
                4002 => proc.thread(PID, 4002, START + 30),
                _ => {}
            });
        result.unwrap();
        assert_eq!(calls, [PID, 4001, 4002]);
        assert_eq!(change.moved, 1);
        assert_eq!(change.unverified, [4001, 4002]);
        assert!(change.failed.is_empty() && change.own.is_empty());
        assert_eq!(hold.misdirected, BTreeSet::from([4001, 4002]));
        let detail = change.describe(&[0, 1]);
        assert!(
            detail.contains("possibly misdirected") && detail.contains("not touched again"),
            "{detail}"
        );

        // The supervisor counts the grant as its own mask once it held it.
        hold.remember(vec![0, 1]);
        proc.thread(PID, 4001, START + 40);
        let (change, result, calls) = lever_pass(&proc, &mut hold, &masks, &[2, 3], |_| {});
        result.unwrap();
        assert_eq!(calls, [PID]);
        assert_eq!(change.moved, 1);
        assert!(change.unverified.is_empty());
        assert_eq!(hold.misdirected, BTreeSet::from([4001, 4002]));
    }

    /// T075: the member's entry changing during the call (its PID now another process's) makes
    /// the call possibly misdirected though the thread's own entry is unchanged.
    #[test]
    fn thread_id_call_reports_a_call_after_which_the_member_is_no_longer_the_runs() {
        let proc = FakeProc::new();
        proc.member(PID, START);
        proc.thread(PID, PID, START);
        let (mut hold, masks) = lever();
        let (change, result, calls) = lever_pass(&proc, &mut hold, &masks, &[0, 1], |_| {
            proc.member(PID, START + 1)
        });
        result.unwrap();
        assert_eq!(calls, [PID]);
        assert_eq!((change.moved, change.unverified), (0, vec![PID]));
        assert!(hold.misdirected.contains(&PID));
    }

    /// T075: in the thread-ID call the placement release and the nice raise share, a call the
    /// kernel refused changed nothing: it is a failure, neither applied nor misdirected. A
    /// thread that exits during a made call is misdirected; one left alone needs no check.
    #[test]
    fn thread_id_call_tells_a_refused_call_from_a_misdirected_one() {
        let proc = run();
        let source = proc.source();
        let mut pass = ThreadPass::default();
        thread_id_call(
            &source,
            PID,
            || source.member_start(PID) == Some(START),
            &BTreeSet::new(),
            &mut pass,
            |tid| {
                Ok(match tid {
                    PID => ThreadStep::Failed("refused".into()),
                    4001 => {
                        proc.exit(PID, 4001);
                        ThreadStep::Made
                    }
                    _ => {
                        proc.exit(PID, tid);
                        ThreadStep::Left
                    }
                })
            },
        )
        .unwrap();
        assert_eq!(pass.done, Vec::<u32>::new());
        assert_eq!(pass.misdirected, [4001]);
        assert_eq!(pass.failed, [(PID, "refused".to_owned())]);
    }

    /// T076: only thread IDs the member's `task` directory lists reach the call: not one listed
    /// under another process (the thread group the ID now belongs to), not a listed entry whose
    /// `stat` is gone or unreadable, and not a name that is no thread ID.
    #[test]
    fn thread_id_call_never_touches_a_tid_its_task_directory_does_not_list() {
        let proc = run();
        proc.member(5000, 900);
        proc.thread(5000, 5000, 900);
        proc.thread(5000, 4003, 910);
        fs::create_dir_all(proc.task(PID, 4004)).unwrap();
        fs::create_dir_all(proc.task(PID, 4005)).unwrap();
        fs::write(proc.task(PID, 4005).join("stat"), "4005 (cut").unwrap();
        fs::create_dir_all(proc.entry(PID).join("task").join("self")).unwrap();
        let source = proc.source();
        let (mut pass, mut steps) = (ThreadPass::default(), Vec::new());
        thread_id_call(
            &source,
            PID,
            || source.member_start(PID) == Some(START),
            &BTreeSet::new(),
            &mut pass,
            |tid| {
                steps.push(tid);
                Ok(ThreadStep::Made)
            },
        )
        .unwrap();
        steps.sort_unstable();
        pass.done.sort_unstable();
        assert_eq!(steps, [PID, 4001, 4002]);
        assert_eq!(pass.done, [PID, 4001, 4002]);

        let (mut hold, masks) = lever();
        for tid in [4003, 4004, 4005, 5000] {
            masks.borrow_mut().insert(tid, LAUNCH.to_vec());
        }
        let (change, result, calls) = lever_pass(&proc, &mut hold, &masks, &[0, 1], |_| {});
        result.unwrap();
        assert_eq!(calls, [PID, 4001, 4002]);
        assert_eq!(change.moved, 3);
        assert!(change.unverified.is_empty() && hold.misdirected.is_empty());
        assert_eq!(masks.borrow()[&4003], LAUNCH);
    }

    /// T077: on the start-time path a thread's identity is its entry's start time. It is fixed
    /// only while the member lists the thread, and the same thread is there after the call only
    /// with that start time.
    #[test]
    fn thread_id_call_start_time_path_fixes_and_checks_the_task_entry() {
        let proc = run();
        proc.member(5000, 900);
        proc.thread(5000, 4006, 910);
        let source = proc.source();
        let thread = ThreadIdentity::fix(&source, PID, 4001).unwrap();
        assert!(matches!(thread, ThreadIdentity::Start(start) if start == START + 10));
        assert!(thread.still(&source, PID, 4001));
        proc.thread(PID, 4001, START + 11);
        assert!(!thread.still(&source, PID, 4001));
        proc.exit(PID, 4001);
        assert!(!thread.still(&source, PID, 4001));
        assert!(ThreadIdentity::fix(&source, PID, 4001).is_none());
        assert!(ThreadIdentity::fix(&source, PID, 4006).is_none());
        assert!(ThreadIdentity::fix(&source, 5000, 4006).is_some());
    }

    /// T077: `CEDEGRID_TEST_FORCE_PROC_THREADS=1`, and no other value, turns thread pidfds off.
    #[test]
    fn thread_id_call_switch_value_one_alone_forces_the_start_time_path() {
        use std::ffi::OsStr;
        assert!(thread_pidfds_allowed(None));
        assert!(!thread_pidfds_allowed(Some(OsStr::new("1"))));
        for other in ["", "0", "true", "yes", " 1", "1 "] {
            assert!(thread_pidfds_allowed(Some(OsStr::new(other))), "{other:?}");
        }
    }

    #[test]
    #[ignore = "subprocess fixture for thread_id_call_host_source_reads_the_test_switch"]
    fn thread_id_call_forced_fixture() {
        assert!(!ThreadSource::host().pidfds);
    }

    #[test]
    #[ignore = "subprocess fixture for thread_id_call_host_source_reads_the_test_switch"]
    fn thread_id_call_default_fixture() {
        let host = ThreadSource::host();
        assert!(host.pidfds);
        assert_eq!(host.proc, PathBuf::from("/proc"));
    }

    /// T077: the host source reads the switch from the environment under its test and gate
    /// name, as the supervisor inherits it from the agent.
    #[test]
    fn thread_id_call_host_source_reads_the_test_switch() {
        assert_eq!(FORCE_PROC_THREADS, "CEDEGRID_TEST_FORCE_PROC_THREADS");
        for (value, fixture) in [
            (Some("1"), "forced"),
            (None, "default"),
            (Some("0"), "default"),
        ] {
            let name =
                format!("supervision::unix::thread_id_tests::thread_id_call_{fixture}_fixture");
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--ignored", "--exact", name.as_str()]);
            match value {
                Some(value) => command.env(FORCE_PROC_THREADS, value),
                None => command.env_remove(FORCE_PROC_THREADS),
            };
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{value:?}: {stdout}"
            );
        }
    }

    /// A thread of this test process that waits until it is told to end.
    #[cfg(target_os = "linux")]
    struct Parked {
        tid: u32,
        end: std::sync::mpsc::Sender<()>,
        handle: std::thread::JoinHandle<()>,
    }
    #[cfg(target_os = "linux")]
    impl Parked {
        fn start() -> Self {
            let (tid_tx, tid_rx) = std::sync::mpsc::channel();
            let (end, wait) = std::sync::mpsc::channel::<()>();
            let handle = std::thread::spawn(move || {
                // SAFETY: gettid has no preconditions.
                tid_tx
                    .send(unsafe { libc::syscall(libc::SYS_gettid) } as u32)
                    .unwrap();
                // Runs until the sender is dropped.
                while wait.recv().is_ok() {}
            });
            Self {
                tid: tid_rx.recv().unwrap(),
                end,
                handle,
            }
        }
        /// Ends the thread and waits until its task entry is gone.
        fn end(self) {
            drop(self.end);
            self.handle.join().unwrap();
            let entry = PathBuf::from(format!("/proc/{}/task/{}", std::process::id(), self.tid));
            let deadline = Instant::now() + Duration::from_secs(10);
            while entry.exists() {
                assert!(Instant::now() < deadline, "thread {} did not go", self.tid);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// T075 and T077 on Linux: a real thread that exits between the checks is reported as
    /// possibly misdirected and kept in the lever's set, by thread pidfd where the kernel has
    /// them and on the start-time path the test switch forces. The injected calls touch no
    /// mask: every other thread of this process reads as already on the grant.
    #[cfg(target_os = "linux")]
    #[test]
    fn thread_id_call_reports_a_real_thread_that_exits_between_the_checks() {
        let pid = std::process::id();
        for pidfds in [true, false] {
            let source = ThreadSource {
                proc: PathBuf::from("/proc"),
                pidfds,
            };
            let member = member_of(pid, source.member_start(pid).unwrap());
            let parked = Parked::start();
            let target = parked.tid;
            let fixed = ThreadIdentity::fix(&source, pid, target).unwrap();
            if pidfds {
                eprintln!("thread identity on this kernel: {fixed:?}");
            } else {
                assert!(matches!(fixed, ThreadIdentity::Start(_)), "{fixed:?}");
            }
            drop(fixed);
            let mut hold = CoreHold::default();
            hold.remember(vec![0, 1]);
            let parked = RefCell::new(Some(parked));
            let (mut change, mut calls) = (CoreChange::default(), Vec::new());
            hold_member_cores_with(
                &source,
                &member,
                &[0],
                &mut hold,
                &mut change,
                |tid| Ok(if tid == target { vec![0, 1] } else { vec![0] }),
                |tid| {
                    calls.push(tid);
                    if let Some(parked) = parked.borrow_mut().take() {
                        parked.end();
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(calls, [target], "pidfds {pidfds}");
            assert_eq!((change.moved, change.unverified), (0, vec![target]));
            assert!(hold.misdirected.contains(&target));
        }
    }

    /// T074 on Linux, through the real callers: a member whose start time is not the run's, or
    /// that is gone, gets no call, so its mask and nice value stay as they were, and nothing
    /// counts as applied.
    #[cfg(target_os = "linux")]
    #[test]
    fn thread_id_call_makes_no_real_call_on_a_member_that_is_not_the_runs() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let real = identity(pid, "a", 1).unwrap();
        let other = ProcessIdentity {
            start_time: real.start_time + 1,
            ..real.clone()
        };
        let mask = read_cpu_affinity(pid).unwrap();
        let nice = thread_nice(pid).unwrap();
        let mut hold = CoreHold::default();
        hold.remember(mask.clone());
        let refusal = "the member is gone or is no longer this run's";
        let change = hold_family_cores(std::slice::from_ref(&other), &mask[..1], &mut hold);
        assert_eq!((change.moved, change.unverified.len()), (0, 0));
        assert!(change.failed[0].contains(refusal), "{:?}", change.failed);
        let raise = renice_family(
            std::slice::from_ref(&other),
            nice,
            nice + 1,
            &mut Default::default(),
        );
        assert_eq!((raise.changed, raise.unverified.len()), (0, 0));
        assert!(raise.failed[0].contains(refusal), "{:?}", raise.failed);
        assert_eq!(read_cpu_affinity(pid).unwrap(), mask);
        assert_eq!(thread_nice(pid).unwrap(), nice);
        child.kill().unwrap();
        child.wait().unwrap();
        let change = hold_family_cores(&[real], &mask[..1], &mut hold);
        assert_eq!((change.moved, change.unverified.len()), (0, 0));
        assert!(change.failed[0].contains(refusal), "{:?}", change.failed);
        assert!(hold.misdirected.is_empty());
    }

    /// T074 for the placement release: a live leader's thread goes back on the scope through
    /// the thread-ID call, and a reaped leader is refused before any thread is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn thread_id_call_release_moves_a_live_leader_and_refuses_a_reaped_one() {
        check_reaping_policy().unwrap();
        let mut owned = OwnedChild::new(Command::new("/bin/sleep").arg("30").spawn().unwrap());
        owned.acquire_handle().unwrap();
        let scope = read_cpu_affinity(0).unwrap();
        let released = owned.release_threads(&scope).unwrap();
        assert_eq!(
            (released.done, released.misdirected, released.refused),
            (1, Vec::new(), Vec::new())
        );
        owned.kill_and_confirm(Duration::from_secs(2)).unwrap();
        let error = owned.release_threads(&scope).unwrap_err().to_string();
        assert!(error.contains("reaped"), "{error}");
    }
}

#[cfg(test)]
mod spell_tests {
    use super::Spell;

    /// The leader's wait failing every turn while the child server's poll succeeds is
    /// reported once, not on every turn.
    #[test]
    fn each_source_reports_its_own_failing_spell_once() {
        let (mut leader, mut children) = (Spell::default(), Spell::default());
        let reported = (0..5)
            .filter(|_| {
                let failed = leader.starts(true);
                children.starts(false);
                failed
            })
            .count();
        assert_eq!(reported, 1);
        assert!(!leader.starts(false), "a success ends the spell");
        assert!(leader.starts(true), "a new spell is reported again");
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;
    use crate::config::LogsConfig;
    use std::sync::{Arc, Condvar, Mutex};

    /// Yields `chunks` reads of 16 KiB, then EOF, and counts what was read.
    struct Source {
        chunks: usize,
        read: usize,
    }
    impl Read for Source {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.chunks == 0 {
                return Ok(0);
            }
            self.chunks -= 1;
            let n = buffer.len().min(16384);
            self.read += n;
            Ok(n)
        }
    }
    /// Yields `data` in reads of at most `piece` bytes.
    struct Pieces {
        data: Vec<u8>,
        at: usize,
        piece: usize,
    }
    impl Read for Pieces {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let n = buffer.len().min(self.piece).min(self.data.len() - self.at);
            buffer[..n].copy_from_slice(&self.data[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }
    impl StreamFiles for Vec<u8> {
        fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.extend_from_slice(bytes);
            Ok(())
        }
        fn rotate(&mut self) -> Result<()> {
            bail!("no rotation at this size")
        }
    }
    struct FailingSink;
    impl StreamFiles for FailingSink {
        fn append(&mut self, _: &[u8]) -> io::Result<()> {
            Err(io::Error::other("disk full"))
        }
        fn rotate(&mut self) -> Result<()> {
            bail!("no rotation at this size")
        }
    }
    /// A spool ledger for one stream: each file's charge, newest first, and the most it held.
    #[derive(Default)]
    struct Ledger {
        reservations: Vec<u64>,
        /// Reservations after this many are refused.
        refuse_after: Option<usize>,
        rows: Vec<u64>,
        most: u64,
    }
    impl StreamCharge for Ledger {
        fn reserve(&mut self, bytes: u64) -> Result<()> {
            if self
                .refuse_after
                .is_some_and(|after| self.reservations.len() >= after)
            {
                bail!("quota full");
            }
            self.reservations.push(bytes);
            if self.rows.is_empty() {
                self.rows.push(0);
            }
            self.rows[0] += bytes;
            self.most = self.most.max(self.rows.iter().sum());
            Ok(())
        }
        fn rotated(&mut self, sizes: &[u64]) -> Result<()> {
            ensure!(sizes.iter().sum::<u64>() <= self.rows.iter().sum::<u64>());
            self.rows = sizes.to_vec();
            Ok(())
        }
    }
    fn unlimited() -> LogsConfig {
        LogsConfig::default()
    }

    /// A capture error never ends the read side early: the workload's writes keep draining,
    /// and what was not kept is counted.
    #[test]
    fn a_capture_error_keeps_draining_and_counts_what_it_drops() {
        let mut source = Source { chunks: 8, read: 0 };
        let mut kept = Vec::new();
        let mut refusing = Ledger {
            refuse_after: Some(0),
            ..Ledger::default()
        };
        let end = drain_pipe(
            &mut source,
            &mut kept,
            unlimited(),
            &mut refusing,
            BACKLOG_BYTES,
        );
        assert_eq!(source.read, 8 * 16384, "read to the end");
        assert!(kept.is_empty());
        assert_eq!(end.dropped, 8 * 16384);
        assert!(end.error.unwrap().contains("quota full"));

        let mut source = Source { chunks: 8, read: 0 };
        let end = drain_pipe(
            &mut source,
            &mut FailingSink,
            unlimited(),
            &mut Ledger::default(),
            BACKLOG_BYTES,
        );
        assert_eq!(source.read, 8 * 16384);
        assert!(end.error.unwrap().contains("disk full"));

        // Reservations come in chunks of 1 MiB, not one per read; the caller settles the
        // charge to what was kept.
        let mut source = Source {
            chunks: 70,
            read: 0,
        };
        let mut ledger = Ledger::default();
        let mut kept = Vec::new();
        let end = drain_pipe(
            &mut source,
            &mut kept,
            unlimited(),
            &mut ledger,
            BACKLOG_BYTES,
        );
        assert_eq!(kept.len(), 70 * 16384);
        assert!(end.error.is_none() && end.dropped == 0);
        assert_eq!(ledger.reservations, [1024 * 1024, 1024 * 1024]);
        assert_eq!((end.retained, end.reserved), (70 * 16384, 2 * 1024 * 1024));
    }

    /// Output past `max_bytes` rotates the file instead of being dropped (003 FR-016): the
    /// latest output survives in at most `keep` files, and the stream's charge never exceeds
    /// what those files hold at once.
    #[test]
    fn rotation_keeps_the_latest_output_in_at_most_keep_files() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        for keep in [1u32, 2, 3] {
            let dir = tempfile::tempdir().unwrap();
            let mut files = RotatingFiles::create(dir.path(), "stdout.log", keep).unwrap();
            let mut ledger = Ledger::default();
            let mut source = Pieces {
                data: data.clone(),
                at: 0,
                piece: 37,
            };
            let limits = LogsConfig {
                max_bytes: 100,
                keep,
            };
            let end = drain_pipe(&mut source, &mut files, limits, &mut ledger, BACKLOG_BYTES);
            assert!(end.error.is_none() && end.dropped == 0, "{end:?}");
            let mut kept = Vec::new();
            for index in (0..keep).rev() {
                kept.extend(fs::read(files.path(index)).unwrap());
            }
            assert_eq!(kept, data[1000 - 100 * keep as usize..], "keep {keep}");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), keep as usize);
            // Once `keep` files exist, each rotation hands the removed file's charge to the
            // new one, so no more reservations are needed.
            assert_eq!(ledger.reservations, vec![100; keep as usize]);
            assert!(ledger.most <= 100 * u64::from(keep), "keep {keep}");
            assert_eq!(ledger.rows.iter().sum::<u64>(), end.reserved);
            assert_eq!(
                (end.retained, end.current),
                (100 * u64::from(keep), 100),
                "keep {keep}"
            );
        }
    }

    /// A refused reservation stops keeping output but not reading it: what the rotated files
    /// hold stays, and the rest is read to the end and counted as dropped.
    #[test]
    fn a_refused_reservation_after_rotations_counts_the_rest_as_dropped() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let mut files = RotatingFiles::create(dir.path(), "stdout.log", 3).unwrap();
        let mut ledger = Ledger {
            refuse_after: Some(2),
            ..Ledger::default()
        };
        let mut source = Pieces {
            data: data.clone(),
            at: 0,
            piece: 64,
        };
        let limits = LogsConfig {
            max_bytes: 100,
            keep: 3,
        };
        let end = drain_pipe(&mut source, &mut files, limits, &mut ledger, BACKLOG_BYTES);
        assert_eq!(source.at, 1000, "read to the end");
        assert!(end.error.unwrap().contains("quota full"));
        assert_eq!(end.dropped, 800);
        assert_eq!(fs::read(files.path(2)).unwrap(), data[..100]);
        assert_eq!(fs::read(files.path(1)).unwrap(), data[100..200]);
        assert!(fs::read(files.path(0)).unwrap().is_empty());
        assert_eq!((end.retained, end.reserved), (200, 200));
    }

    /// Holds its first write until the pipe has been read to its end, as a stalled disk
    /// would, and gives up after ten seconds.
    struct StalledDisk {
        open: Arc<(Mutex<bool>, Condvar)>,
        kept: Vec<u8>,
        held: bool,
        gave_up: bool,
    }
    impl StreamFiles for StalledDisk {
        fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
            if !self.held {
                self.held = true;
                let (lock, opened) = &*self.open;
                let (_open, wait) = opened
                    .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(10), |open| {
                        !*open
                    })
                    .unwrap();
                self.gave_up = wait.timed_out();
            }
            self.kept.extend_from_slice(bytes);
            Ok(())
        }
        fn rotate(&mut self) -> Result<()> {
            bail!("no rotation at this size")
        }
    }
    /// Opens the stalled disk once the pipe reaches its end.
    struct OpensAtEnd {
        inner: Pieces,
        open: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Read for OpensAtEnd {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buffer)?;
            if n == 0 {
                *self.open.0.lock().unwrap() = true;
                self.open.1.notify_all();
            }
            Ok(n)
        }
    }

    /// A writer faster than the disk is never blocked: the pipe is read to its end while the
    /// disk is stalled, the backlog drops its oldest chunks, and the latest output is kept.
    #[test]
    fn a_stalled_disk_never_blocks_the_reader_and_keeps_the_latest_output() {
        let chunk = 16384;
        let data: Vec<u8> = (0..64 * chunk).map(|i| (i / chunk) as u8).collect();
        let open = Arc::new((Mutex::new(false), Condvar::new()));
        let mut source = OpensAtEnd {
            inner: Pieces {
                data: data.clone(),
                at: 0,
                piece: chunk,
            },
            open: open.clone(),
        };
        let mut disk = StalledDisk {
            open,
            kept: Vec::new(),
            held: false,
            gave_up: false,
        };
        let backlog = 4 * chunk as u64;
        let end = drain_pipe(
            &mut source,
            &mut disk,
            unlimited(),
            &mut Ledger::default(),
            backlog,
        );
        assert!(!disk.gave_up, "the reader waited for the disk");
        assert_eq!(source.inner.at, data.len(), "read to the end");
        assert!(end.error.is_none());
        assert!(disk.kept.ends_with(&data[data.len() - backlog as usize..]));
        assert!(end.dropped > 0);
        assert_eq!(end.dropped + disk.kept.len() as u64, data.len() as u64);
    }
}

#[cfg(test)]
mod handle_tests {
    use super::*;
    fn child() -> OwnedChild {
        check_reaping_policy().unwrap();
        OwnedChild::new(Command::new("/bin/sleep").arg("5").spawn().unwrap())
    }
    #[test]
    fn concurrent_drain_directories_are_unique_with_a_frozen_clock() {
        use std::os::unix::fs::PermissionsExt;
        use std::{
            collections::BTreeSet,
            sync::{Arc, Barrier},
        };
        let parent = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(32));
        let threads: Vec<_> = (0..32)
            .map(|_| {
                let base = parent.path().to_owned();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    DrainDirectory::with_nonce(&base, 1_000_000).unwrap()
                })
            })
            .collect();
        let directories: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let paths: BTreeSet<_> = directories.iter().map(|d| d.path.clone()).collect();
        assert_eq!(paths.len(), 32);
        for directory in &directories {
            assert_eq!(
                fs::metadata(&directory.path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        drop(directories);
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }
    #[test]
    fn drain_directory_collision_never_adopts_or_modifies_existing_paths() {
        use std::os::unix::fs::symlink;
        let parent = tempfile::tempdir().unwrap();
        let existing = parent.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::write(existing.join("drain"), "unrelated").unwrap();
        let link = parent.path().join("link");
        symlink(&existing, &link).unwrap();
        let fresh = parent.path().join("fresh");
        let mut candidates = [existing.clone(), link.clone(), fresh.clone()].into_iter();
        let owned =
            DrainDirectory::create_with_candidates(|| Ok(candidates.next().unwrap())).unwrap();
        assert_eq!(owned.path, fresh);
        owned.notify().unwrap();
        drop(owned);
        assert!(!fresh.exists());
        assert_eq!(
            fs::read_to_string(existing.join("drain")).unwrap(),
            "unrelated"
        );
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }
    #[test]
    fn reaping_and_signaling_are_serialized_by_one_owner() {
        let mut owned = child();
        owned.acquire_handle().unwrap();
        owned.kill_and_confirm(Duration::from_secs(2)).unwrap();
        assert!(owned.reaped);
        assert!(owned.signal(libc::SIGTERM).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn pidfd_permission_failure_reports_direct_child_fallback() {
        let mut owned = child();
        owned
            .acquire_handle_with(|_| Err(io::Error::from_raw_os_error(libc::EPERM)))
            .unwrap();
        assert!(owned.pidfd.is_none());
        assert!(owned.handle_detail.contains("fallback"));
        owned.kill_and_confirm(Duration::from_secs(2)).unwrap();
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn unexpected_pidfd_failure_does_not_lose_owned_child() {
        let mut owned = child();
        assert!(
            owned
                .acquire_handle_with(|_| Err(io::Error::from_raw_os_error(libc::ESRCH)))
                .is_err()
        );
        assert!(!owned.reaped);
        owned.kill_and_confirm(Duration::from_secs(2)).unwrap();
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn pidfd_signal_failure_never_silently_uses_numeric_pid() {
        let mut owned = child();
        owned.pidfd = Some(File::open("/dev/null").unwrap().into());
        assert!(owned.signal(libc::SIGKILL).is_err());
        // Discard the injected fake handle, then inspect/reap only our child.
        owned.pidfd = None;
        assert!(owned.try_wait().unwrap().is_none());
        owned.kill_and_confirm(Duration::from_secs(2)).unwrap();
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn gate_refuses_ordinary_and_symlinked_filesystems_before_writes() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let ordinary = temp.path().join("leaf");
        fs::create_dir(&ordinary).unwrap();
        fs::write(ordinary.join("cgroup.procs"), "untouched").unwrap();
        let link = temp.path().join("link");
        symlink(&ordinary, &link).unwrap();
        assert!(join_cgroup(&ordinary).is_err());
        assert!(join_cgroup(&link).is_err());
        assert_eq!(
            fs::read_to_string(ordinary.join("cgroup.procs")).unwrap(),
            "untouched"
        );
    }
}
