//! Own work's per-thread CPU for single-core bottleneck detection (003 FR-060, research R13),
//! read only from `/proc`, and only for the verified processes of one run the caller names:
//! each thread's utime and stime from `/proc/<pid>/task/<tid>/stat`, as a rate between two
//! reads. It never signals or changes anything.
//!
//! A reading covers every thread of the run or none: a partial sum would make the rest of the
//! run look idle. So the bound, `[evidence] max_threads_per_interval` as for the run-queue
//! scan, does not rotate: a run with more threads than the bound gives no reading.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// One interval's per-thread usage of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadReading {
    pub busiest_thread_millicores: u64,
    /// The busiest thread's ID equals the run's root process ID.
    pub busiest_is_main: bool,
    /// The run's CPU: the larger of its threads' sum and its processes' own counters, which
    /// keep the time of threads that exited and of reaped children. A child counted before its
    /// parent reaps it can count twice, which only makes a bottleneck less likely.
    pub run_millicores: u64,
    /// The threads' CPU by CPU ID. Approximate: each thread's whole delta goes to the CPU it
    /// last ran on (field 39), though it may have run on others in the interval, so one CPU
    /// can show more than 1000. A CPU without an entry had none of the run's time; threads with
    /// no delta yet are not included.
    pub per_cpu_millicores: BTreeMap<u32, u64>,
}

impl ThreadReading {
    /// The detector's reading, with the cores the run was granted this interval.
    pub fn with_granted_cores(&self, granted_cores: u32) -> crate::bottleneck::Reading {
        crate::bottleneck::Reading {
            busiest_thread_millicores: self.busiest_thread_millicores,
            busiest_is_main: self.busiest_is_main,
            run_millicores: self.run_millicores,
            granted_cores,
        }
    }
}

/// A counter's last reading.
#[derive(Debug, Clone, Copy)]
struct Counter {
    ticks: u64,
    at_ns: u64,
}

impl Counter {
    /// The rate since `last`, in millicores; None for a first read or a counter that went back.
    fn rate(last: Option<&Counter>, ticks: u64, at_ns: u64, clock_hz: u64) -> Option<u64> {
        let last = last?;
        let ticks = ticks.checked_sub(last.ticks)?;
        let span_ns = at_ns.checked_sub(last.at_ns).filter(|span| *span > 0)?;
        let millicores =
            u128::from(ticks) * 1000 * 1_000_000_000 / (u128::from(clock_hz) * u128::from(span_ns));
        Some(u64::try_from(millicores).unwrap_or(u64::MAX))
    }
}

/// One run's per-thread reader.
#[derive(Debug)]
pub struct RunThreads {
    root: PathBuf,
    clock_hz: u64,
    /// Each thread by process ID, process start, thread ID and thread start, so a reused ID
    /// starts again.
    threads: BTreeMap<(u32, u64, u32, u64), Counter>,
    /// Each process's own counter, with its reaped children's, by process ID and start.
    processes: BTreeMap<(u32, u64), Counter>,
}

/// The fields read from one `stat` line.
struct Stat {
    /// utime plus stime, in clock ticks.
    ticks: u64,
    /// cutime plus cstime: reaped children's time, in clock ticks.
    children_ticks: u64,
    /// Start after boot, in clock ticks.
    start: u64,
    /// The CPU it last ran on.
    cpu: u32,
}

/// Splits after the last `)`, so a command holding spaces or parentheses cannot shift fields.
fn parse_stat(line: &str) -> Option<Stat> {
    let fields: Vec<&str> = line.rsplit_once(')')?.1.split_whitespace().collect();
    // The first field after ')' is field 3: utime 14, stime 15, cutime 16, cstime 17,
    // starttime 22, processor 39.
    let field = |n: usize| fields.get(n - 3)?.parse::<u64>().ok();
    Some(Stat {
        ticks: field(14)?.checked_add(field(15)?)?,
        children_ticks: field(16)?.checked_add(field(17)?)?,
        start: field(22)?,
        cpu: u32::try_from(field(39)?).ok()?,
    })
}

/// A thread that exited between listing and reading.
fn gone(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ESRCH) {
        return true;
    }
    error.kind() == std::io::ErrorKind::NotFound
}

impl RunThreads {
    /// A reader of `root` (a `/proc` tree) whose counters tick at `clock_hz`.
    pub fn new(root: impl Into<PathBuf>, clock_hz: u64) -> Self {
        Self {
            root: root.into(),
            clock_hz: clock_hz.max(1),
            threads: BTreeMap::new(),
            processes: BTreeMap::new(),
        }
    }

    /// The host's `/proc`, at the clock tick rate the managed usage reads (`_SC_CLK_TCK`).
    #[cfg(unix)]
    pub fn host() -> anyhow::Result<Self> {
        // SAFETY: sysconf reads a constant.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let hz = u64::try_from(hz)
            .ok()
            .filter(|hz| *hz > 0)
            .ok_or_else(|| anyhow::anyhow!("cannot read the clock tick rate"))?;
        Ok(Self::new("/proc", hz))
    }

    /// One reading of a run's verified `processes`, each as process ID and start in clock ticks
    /// after boot (`ProcessIdentity::start_time` on Linux), at `now_ns` (monotonic), reading at
    /// most `max_threads` threads. `main_pid` is the run's root process. A thread or process
    /// first read, or whose counter went back, adds nothing yet. None while nothing is known:
    /// no process, a process whose ID no longer names the verified one or cannot be read, more
    /// threads than the bound, or no rate yet.
    pub fn sample(
        &mut self,
        processes: &[(u32, u64)],
        main_pid: u32,
        max_threads: usize,
        now_ns: u64,
    ) -> Option<ThreadReading> {
        let mut processes = processes.to_vec();
        processes.sort_unstable();
        processes.dedup();
        let live: BTreeSet<(u32, u64)> = processes.iter().copied().collect();
        self.threads
            .retain(|(pid, start, _, _), _| live.contains(&(*pid, *start)));
        self.processes.retain(|key, _| live.contains(key));
        if processes.is_empty() {
            return None;
        }
        let mut read = 0usize;
        let mut known = false;
        // The busiest thread's rate and ID; ties keep the lower process and thread ID.
        let mut busiest: Option<(u64, u32)> = None;
        let mut threads_sum = 0u64;
        let mut processes_sum = 0u64;
        let mut per_cpu: BTreeMap<u32, u64> = BTreeMap::new();
        for (pid, start) in processes {
            let dir = self.root.join(pid.to_string());
            // The ID must still name the verified process: another one's threads are never read.
            if process_stat(&dir)?.start != start {
                return None;
            }
            let mut tids: Vec<u32> = Vec::new();
            for entry in std::fs::read_dir(dir.join("task")).ok()? {
                let Some(tid) = entry
                    .ok()?
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse().ok())
                else {
                    continue;
                };
                // The listing stops at the bound too.
                read += 1;
                if read > max_threads {
                    return None;
                }
                tids.push(tid);
            }
            tids.sort_unstable();
            let mut listed = BTreeSet::new();
            for tid in tids {
                let line = match std::fs::read_to_string(
                    dir.join("task").join(tid.to_string()).join("stat"),
                ) {
                    Ok(line) => line,
                    // Its time stays in the process's own counter.
                    Err(error) if gone(&error) => continue,
                    Err(_) => return None,
                };
                let stat = parse_stat(&line)?;
                let key = (pid, start, tid, stat.start);
                listed.insert((tid, stat.start));
                let rate = Counter::rate(self.threads.get(&key), stat.ticks, now_ns, self.clock_hz);
                self.threads.insert(
                    key,
                    Counter {
                        ticks: stat.ticks,
                        at_ns: now_ns,
                    },
                );
                let Some(rate) = rate else {
                    continue;
                };
                known = true;
                threads_sum = threads_sum.saturating_add(rate);
                if rate > 0 {
                    let cpu = per_cpu.entry(stat.cpu).or_default();
                    *cpu = cpu.saturating_add(rate);
                }
                if busiest.is_none_or(|(most, _)| rate > most) {
                    busiest = Some((rate, tid));
                }
            }
            // A thread the process no longer lists has exited.
            self.threads.retain(|(p, s, tid, thread_start), _| {
                (*p, *s) != (pid, start) || listed.contains(&(*tid, *thread_start))
            });
            // Read after its threads, so a reused ID is seen; its own counter keeps the time of
            // threads that exited and of reaped children.
            let stat = process_stat(&dir)?;
            if stat.start != start {
                return None;
            }
            let ticks = stat.ticks.checked_add(stat.children_ticks)?;
            let key = (pid, start);
            let rate = Counter::rate(self.processes.get(&key), ticks, now_ns, self.clock_hz);
            self.processes.insert(
                key,
                Counter {
                    ticks,
                    at_ns: now_ns,
                },
            );
            if let Some(rate) = rate {
                known = true;
                processes_sum = processes_sum.saturating_add(rate);
            }
        }
        if !known {
            return None;
        }
        let (busiest_thread_millicores, tid) = busiest.unwrap_or((0, 0));
        Some(ThreadReading {
            busiest_thread_millicores,
            busiest_is_main: busiest.is_some() && tid == main_pid,
            run_millicores: threads_sum.max(processes_sum),
            per_cpu_millicores: per_cpu,
        })
    }
}

fn process_stat(dir: &Path) -> Option<Stat> {
    parse_stat(&crate::kernel::read_text_lossy(dir.join("stat")).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const HZ: u64 = 100;
    const SECOND: u64 = 1_000_000_000;

    /// A `stat` line with utime, stime, cutime, cstime, starttime and processor set.
    fn stat_line(pid: u32, ticks: u64, children: u64, start: u64, cpu: u32) -> String {
        // Fields 1-2, then 3 to 13, 14 to 17, 18 to 21, 22, 23 to 38, 39.
        format!(
            "{pid} (a b) c) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 {children} 0 20 0 1 0 {start} \
             {} 39\n",
            "0 ".repeat(16) + &cpu.to_string()
        )
    }

    fn process(root: &Path, pid: u32, start: u64, ticks: u64, children: u64) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(dir.join("task")).unwrap();
        fs::write(dir.join("stat"), stat_line(pid, ticks, children, start, 0)).unwrap();
    }

    fn thread(root: &Path, pid: u32, tid: u32, start: u64, ticks: u64, cpu: u32) {
        let dir = root
            .join(pid.to_string())
            .join("task")
            .join(tid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stat"), stat_line(tid, ticks, 0, start, cpu)).unwrap();
    }

    #[test]
    fn the_stat_line_parses_after_the_command() {
        let line = stat_line(7, 12, 5, 99, 3);
        let stat = parse_stat(&line).unwrap();
        assert_eq!(
            (stat.ticks, stat.children_ticks, stat.start, stat.cpu),
            (12, 5, 99, 3)
        );
        assert_eq!(
            crate::kernel::start_time_of(&line),
            Some(99),
            "field 22 as the kernel module reads it"
        );
        assert_eq!(crate::kernel::last_cpu_of(&line), Some(3));
        assert!(parse_stat("7 (short) S 1 2").is_none());
    }

    /// Rates are each thread's tick delta over the time between two reads; the busiest thread,
    /// whether it is the root's main thread, the run's total and the use per CPU follow.
    #[test]
    fn deltas_between_two_calls_give_the_busiest_thread() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        process(root, 10, 500, 0, 0);
        thread(root, 10, 10, 500, 0, 0);
        thread(root, 10, 11, 510, 0, 1);
        process(root, 20, 600, 0, 0);
        thread(root, 20, 20, 600, 0, 1);
        let processes = [(10, 500), (20, 600)];
        let mut reader = RunThreads::new(root, HZ);
        // The first read has no rate yet: nothing is known.
        assert_eq!(reader.sample(&processes, 10, 100, SECOND), None);
        // Two seconds later: 196, 40 and 20 ticks, so 980, 200 and 100 millicores.
        thread(root, 10, 10, 500, 196, 0);
        thread(root, 10, 11, 510, 40, 1);
        thread(root, 20, 20, 600, 20, 1);
        process(root, 10, 500, 236, 0);
        process(root, 20, 600, 20, 0);
        let reading = reader.sample(&processes, 10, 100, 3 * SECOND).unwrap();
        assert_eq!(
            reading,
            ThreadReading {
                busiest_thread_millicores: 980,
                busiest_is_main: true,
                run_millicores: 1280,
                per_cpu_millicores: BTreeMap::from([(0, 980), (1, 300)]),
            }
        );
        assert_eq!(
            reading.with_granted_cores(4),
            crate::bottleneck::Reading {
                busiest_thread_millicores: 980,
                busiest_is_main: true,
                run_millicores: 1280,
                granted_cores: 4,
            }
        );
        // A worker thread becomes the busiest: not the main thread.
        thread(root, 10, 10, 500, 200, 0);
        thread(root, 10, 11, 510, 140, 2);
        let reading = reader.sample(&processes, 10, 100, 4 * SECOND).unwrap();
        assert_eq!(reading.busiest_thread_millicores, 1000);
        assert!(!reading.busiest_is_main);
        assert_eq!(
            reading.per_cpu_millicores,
            BTreeMap::from([(0, 40), (2, 1000)])
        );
    }

    /// A thread that exited, or one whose time went to a reaped child, still counts through
    /// the process's own counter; a new thread adds nothing yet.
    #[test]
    fn the_run_total_keeps_exited_threads_and_reaped_children() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        process(root, 10, 500, 0, 0);
        thread(root, 10, 10, 500, 0, 0);
        thread(root, 10, 11, 510, 0, 1);
        let processes = [(10, 500)];
        let mut reader = RunThreads::new(root, HZ);
        assert_eq!(reader.sample(&processes, 10, 100, SECOND), None);
        // Thread 11 used 50 ticks and exited; a child used 30 and was reaped; thread 12 is new.
        fs::remove_dir_all(root.join("10/task/11")).unwrap();
        thread(root, 10, 10, 500, 95, 0);
        thread(root, 10, 12, 520, 70, 3);
        process(root, 10, 500, 215, 30);
        let reading = reader.sample(&processes, 10, 100, 2 * SECOND).unwrap();
        assert_eq!(reading.busiest_thread_millicores, 950);
        assert!(reading.busiest_is_main);
        assert_eq!(reading.run_millicores, 2450);
        assert_eq!(reading.per_cpu_millicores, BTreeMap::from([(0, 950)]));
    }

    /// A reused process ID (another start time) starts over, and a thread ID reused within the
    /// process (another thread start) is a new thread; a counter that went back adds nothing.
    #[test]
    fn a_reused_id_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        process(root, 10, 500, 100, 0);
        thread(root, 10, 10, 500, 100, 0);
        let mut reader = RunThreads::new(root, HZ);
        assert_eq!(reader.sample(&[(10, 500)], 10, 100, SECOND), None);
        // The verified process exited and its ID now names another one.
        process(root, 10, 900, 400, 0);
        thread(root, 10, 10, 900, 400, 0);
        assert_eq!(reader.sample(&[(10, 500)], 10, 100, 2 * SECOND), None);
        // The caller verifies the new process: its first read has no rate.
        assert_eq!(reader.sample(&[(10, 900)], 10, 100, 3 * SECOND), None);
        process(root, 10, 900, 450, 0);
        thread(root, 10, 10, 900, 450, 0);
        let reading = reader.sample(&[(10, 900)], 10, 100, 4 * SECOND).unwrap();
        assert_eq!(reading.busiest_thread_millicores, 500);
        // Thread 11 is replaced by another thread 11 that has used less: no rate for it.
        thread(root, 10, 11, 910, 80, 1);
        reader.sample(&[(10, 900)], 10, 100, 5 * SECOND).unwrap();
        thread(root, 10, 11, 950, 90, 1);
        process(root, 10, 900, 540, 0);
        let reading = reader.sample(&[(10, 900)], 10, 100, 6 * SECOND).unwrap();
        assert_eq!(reading.per_cpu_millicores.get(&1), None);
        thread(root, 10, 11, 950, 100, 1);
        process(root, 10, 900, 550, 0);
        let reading = reader.sample(&[(10, 900)], 10, 100, 7 * SECOND).unwrap();
        assert_eq!(reading.per_cpu_millicores.get(&1), Some(&100));
    }

    /// An unreadable process makes the reading unknown, never zero.
    #[test]
    fn an_unreadable_process_gives_no_reading() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        process(root, 10, 500, 0, 0);
        thread(root, 10, 10, 500, 0, 0);
        process(root, 20, 600, 0, 0);
        thread(root, 20, 20, 600, 0, 0);
        let processes = [(10, 500), (20, 600)];
        let mut reader = RunThreads::new(root, HZ);
        reader.sample(&processes, 10, 100, SECOND);
        thread(root, 10, 10, 500, 90, 0);
        process(root, 10, 500, 90, 0);
        // Process 20 lists no threads it can read.
        fs::remove_dir_all(root.join("20/task")).unwrap();
        assert_eq!(reader.sample(&processes, 10, 100, 2 * SECOND), None);
        // Gone entirely.
        fs::remove_dir_all(root.join("20")).unwrap();
        assert_eq!(reader.sample(&processes, 10, 100, 3 * SECOND), None);
        // A stat line that does not parse.
        process(root, 20, 600, 0, 0);
        thread(root, 20, 20, 600, 0, 0);
        fs::write(root.join("20/task/20/stat"), "20 (x) S 1").unwrap();
        assert_eq!(reader.sample(&processes, 10, 100, 4 * SECOND), None);
        // No process at all is unknown too.
        assert_eq!(reader.sample(&[], 10, 100, 5 * SECOND), None);
    }

    /// The bound counts every listed thread of the run; a run beyond it gives no reading.
    #[test]
    fn the_bound_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        process(root, 10, 500, 0, 0);
        for tid in 10..13 {
            thread(root, 10, tid, 500, 0, 0);
        }
        process(root, 20, 600, 0, 0);
        thread(root, 20, 20, 600, 0, 0);
        let processes = [(10, 500), (20, 600)];
        let mut reader = RunThreads::new(root, HZ);
        reader.sample(&processes, 10, 4, SECOND);
        for tid in 10..13 {
            thread(root, 10, tid, 500, 10, 0);
        }
        process(root, 10, 500, 30, 0);
        assert!(reader.sample(&processes, 10, 4, 2 * SECOND).is_some());
        thread(root, 20, 21, 610, 0, 0);
        assert_eq!(reader.sample(&processes, 10, 4, 3 * SECOND), None);
        // The run is never partly read: a bound of two stops before the first thread.
        let mut reader = RunThreads::new(root, HZ);
        assert_eq!(reader.sample(&processes, 10, 2, 4 * SECOND), None);
        assert!(reader.threads.is_empty());
    }
}
