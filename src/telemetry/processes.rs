//! Every process's CPU, resident memory and start time from one read of its `/proc/<pid>/stat`
//! per interval, and its user ID once, for the principals and the external memory processes
//! (research R26). Threads are not processes; CPU is computed as sysinfo computes it. Linux
//! only; other platforms keep sysinfo.
use super::*;

/// The fields a principal sample needs from one `/proc/<pid>/stat` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatFields {
    /// utime plus stime, in clock ticks.
    pub(super) cpu_ticks: u64,
    /// Start time after boot, in clock ticks.
    pub(super) start_ticks: u64,
    /// Resident pages, as `statm` counts them.
    pub(super) rss_pages: u64,
    /// The parent PID.
    pub(super) parent: u32,
    /// A kernel thread (`PF_KTHREAD` in the flags).
    pub(super) kernel: bool,
}

/// `PF_KTHREAD` in a `stat` line's flags.
const PF_KTHREAD: u64 = 0x0020_0000;

/// Kernel threads are read once every this many samples, about a third of the host's processes
/// skipped most of the time; their CPU is carried between reads and counted over the whole span
/// at the next one (SC-014). They are never CedeGrid work and belong to accounts below
/// `uid_min`, whose usage is background.
pub(super) const KERNEL_READ_EVERY: u32 = 4;

/// Whether a kernel thread is read in sample `round`; the reads spread over the samples by PID.
pub(super) fn kernel_read_due(round: u64, pid: u32) -> bool {
    round % u64::from(KERNEL_READ_EVERY) == u64::from(pid % KERNEL_READ_EVERY)
}

/// Splits after the last `)`, so a command holding spaces or parentheses cannot shift fields.
pub(super) fn parse_stat(line: &str) -> Option<StatFields> {
    let fields: Vec<&str> = line.rsplit_once(')')?.1.split_whitespace().collect();
    // The first field after ')' is field 3 (state): ppid 4, utime 14, stime 15, starttime 22,
    // rss 24.
    let field = |n: usize| fields.get(n - 3)?.parse::<u64>().ok();
    Some(StatFields {
        cpu_ticks: field(14)?.saturating_add(field(15)?),
        start_ticks: field(22)?,
        rss_pages: field(24)?,
        parent: u32::try_from(field(4)?).ok()?,
        kernel: field(9)? & PF_KTHREAD != 0,
    })
}

/// A process's CPU in millicores, as sysinfo computes it: its ticks over the global ticks per
/// CPU, at most the CPU count.
pub(super) fn cpu_millicores(delta_ticks: u64, delta_total: u64, cpus: u64) -> u64 {
    let cpus = cpus.max(1);
    let per_cpu = delta_total.max(1) as f64 / cpus as f64;
    let percent = (delta_ticks as f64 / per_cpu * 100.0).min(cpus as f64 * 100.0);
    (percent * 10.0).round() as u64
}

/// The global CPU ticks and the online CPU count from `/proc/stat`, and the boot time.
fn global_ticks() -> Option<(u64, u64, u64)> {
    parse_global(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// The total CPU ticks, the online CPU count and the boot time of a `/proc/stat` text.
pub(super) fn parse_global(stat: &str) -> Option<(u64, u64, u64)> {
    let mut total = None;
    let mut cpus = 0u64;
    let mut boot = None;
    for line in stat.lines() {
        if let Some(rest) = line.strip_prefix("cpu ") {
            // User through steal: guest and guest_nice are already inside user and nice.
            total = Some(
                rest.split_whitespace()
                    .take(8)
                    .filter_map(|v| v.parse::<u64>().ok())
                    .fold(0u64, u64::saturating_add),
            );
        } else if line.starts_with("cpu") && line.as_bytes().get(3).is_some_and(u8::is_ascii_digit)
        {
            cpus += 1;
        } else if let Some(rest) = line.strip_prefix("btime ") {
            boot = rest.trim().parse().ok();
        }
    }
    Some((total?, cpus, boot?))
}

/// How much of a command line is read for a marker: a supervisor's program, subcommand, spec
/// path and marker fit many times over.
const CMDLINE_HEAD_BYTES: u64 = 64 * 1024;

/// At most the first `limit` bytes of a file.
fn read_head(path: &str, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

/// The real user ID from `/proc/<pid>/status`.
fn status_uid(pid: u32) -> Option<u32> {
    crate::kernel::read_text_lossy(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub(super) struct ProcessTable {
    /// Each process's start ticks and CPU ticks at its last read, and the global ticks then.
    previous: BTreeMap<u32, (u64, u64, u64)>,
    /// Kernel threads' last samples, carried between their reads.
    kernel: BTreeMap<u32, ProcessSample>,
    /// Samples taken, for the kernel threads' turns.
    round: u64,
    /// Real user IDs, read once per PID and start time.
    uids: BTreeMap<(u32, u64), Option<u32>>,
    /// CedeGrid supervisors' markers, read once per PID and start time (006 FR-001).
    markers: BTreeMap<(u32, u64), Option<crate::execution_model::WorkMarker>>,
    clock_hz: u64,
    page_bytes: u64,
    uid_reads: u64,
}

impl ProcessTable {
    pub(super) fn new() -> Option<Self> {
        // SAFETY: sysconf reads constants.
        let (hz, page) = unsafe {
            (
                libc::sysconf(libc::_SC_CLK_TCK),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        Some(Self {
            previous: BTreeMap::new(),
            kernel: BTreeMap::new(),
            round: 0,
            uids: BTreeMap::new(),
            markers: BTreeMap::new(),
            clock_hz: u64::try_from(hz).ok().filter(|hz| *hz > 0)?,
            page_bytes: u64::try_from(page).ok().filter(|page| *page > 0)?,
            uid_reads: 0,
        })
    }

    /// One entry per readable `/proc/<pid>` directory. A process first seen, or one whose start
    /// time changed, has no CPU yet. `None` when the table itself cannot be read: `/proc/stat`,
    /// the `/proc` listing, or a process's `stat` for want of a descriptor. The table then
    /// keeps its state, the MPS flag included, so the next sample's CPU spans the gap.
    pub(super) fn sample(&mut self) -> Option<Vec<ProcessSample>> {
        let (total, cpus, boot) = global_ticks()?;
        let entries = std::fs::read_dir("/proc").ok()?;
        let mut next = BTreeMap::new();
        let mut samples = Vec::new();
        let now_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        // On a System mode host only work inside the broker's units counts (006 FR-003).
        let system_mode = std::path::Path::new(crate::broker::SOCKET_PATH).exists();
        for entry in entries {
            let entry = entry.ok()?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            // A kernel thread between its reads keeps its last sample and its last read.
            if let Some(sample) = self.kernel.get(&pid)
                && !kernel_read_due(self.round, pid)
                && let Some(previous) = self.previous.get(&pid)
            {
                next.insert(pid, *previous);
                samples.push(sample.clone());
                continue;
            }
            let line = match crate::kernel::read_text_lossy(format!("/proc/{pid}/stat")) {
                Ok(line) => line,
                // Out of descriptors: the rest of the table would read as gone.
                Err(error) if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                    return None;
                }
                // The process exited, or its entry is hidden from this account.
                Err(_) => continue,
            };
            let Some(fields) = parse_stat(&line) else {
                continue;
            };
            let command = line
                .split_once('(')
                .and_then(|(_, rest)| rest.rsplit_once(')'))
                .map(|(command, _)| command);
            let cpu = match self.previous.get(&pid) {
                Some((start, ticks, at)) if *start == fields.start_ticks => cpu_millicores(
                    fields.cpu_ticks.saturating_sub(*ticks),
                    total.saturating_sub(*at),
                    cpus,
                ),
                _ => 0,
            };
            next.insert(pid, (fields.start_ticks, fields.cpu_ticks, total));
            let key = (pid, fields.start_ticks);
            let uid = match self.uids.get(&key) {
                Some(uid) => *uid,
                None => {
                    self.uid_reads += 1;
                    let uid = status_uid(pid);
                    self.uids.insert(key, uid);
                    uid
                }
            };
            // Only a CedeGrid binary's command line is read, once per process; what cannot be
            // read is no marker, so that account stays plain (006 FR-004).
            let marker = match (command, uid) {
                (Some(command), Some(uid)) if command.starts_with("cedegrid") => {
                    *self.markers.entry(key).or_insert_with(|| {
                        // Another account's process chooses its command line, so only its
                        // start is read, and its arrival is kept between boot and now.
                        let marker = supervisor_marker(&read_head(
                            &format!("/proc/{pid}/cmdline"),
                            CMDLINE_HEAD_BYTES,
                        )?)?
                        .bounded(boot.saturating_mul(1000), now_unix_ms);
                        (!system_mode
                            || std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                                .is_ok_and(|cgroup| in_broker_unit(&cgroup, uid)))
                        .then_some(marker)
                    })
                }
                _ => None,
            };
            let sample = ProcessSample {
                pid,
                uid,
                cpu_millicores: cpu,
                ram_mib: fields.rss_pages.saturating_mul(self.page_bytes) / MIB,
                start_time: boot.saturating_add(fields.start_ticks / self.clock_hz),
                parent: Some(fields.parent),
                marker,
            };
            if fields.kernel {
                self.kernel.insert(pid, sample.clone());
            } else {
                self.kernel.remove(&pid);
            }
            samples.push(sample);
        }
        self.kernel.retain(|pid, _| next.contains_key(pid));
        self.round = self.round.wrapping_add(1);
        self.uids
            .retain(|(pid, start), _| next.get(pid).is_some_and(|(s, _, _)| s == start));
        self.markers
            .retain(|(pid, start), _| next.get(pid).is_some_and(|(s, _, _)| s == start));
        self.previous = next;
        Some(samples)
    }

    #[cfg(test)]
    pub(super) fn uid_reads(&self) -> u64 {
        self.uid_reads
    }
}
