//! Run-queue wait by user and the CPUs a waiting user's processes may use (003 FR-050, FR-056),
//! read only from `/proc`: each thread's `schedstat` run delay, as a rate between two reads, and
//! a waiting process's `Cpus_allowed_list`. A scan reads a bounded number of threads and rotates
//! through the rest over later intervals, so its cost stays bounded (research R7). Each CPU's
//! busy time from `/proc/stat` gives the contended CPUs own work leaves first (FR-057).

use crate::model::PrincipalUsage;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Each CPU's busy share between two reads of `/proc/stat`, read only (003 FR-057).
#[derive(Debug)]
pub struct CpuBusy {
    root: PathBuf,
    last: BTreeMap<u32, crate::kernel::CpuTicks>,
}

impl CpuBusy {
    /// A reader of `<root>/stat`; `/proc` on a host.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            last: BTreeMap::new(),
        }
    }

    /// Each listed CPU's busy time since the last read, in millicores, from its own tick counts,
    /// so no clock is involved. A CPU first listed, or whose counters went back, reads None; the
    /// whole reading is None when `/proc/stat` cannot be read or parsed.
    pub fn sample(&mut self) -> Option<BTreeMap<u32, Option<u64>>> {
        let ticks = std::fs::read_to_string(self.root.join("stat"))
            .ok()
            .and_then(|text| crate::kernel::parse_cpu_stat(&text).ok());
        let Some(ticks) = ticks else {
            self.last.clear();
            return None;
        };
        let busy = ticks
            .iter()
            .map(|(cpu, now)| {
                let share = self.last.get(cpu).and_then(|last| {
                    let total = now.total.checked_sub(last.total).filter(|t| *t > 0)?;
                    let busy = now
                        .total
                        .saturating_sub(now.idle)
                        .checked_sub(last.total.saturating_sub(last.idle))?
                        .min(total);
                    // Rounded up: more busy time only makes a CPU contended sooner.
                    Some(busy.saturating_mul(1000).div_ceil(total))
                });
                (*cpu, share)
            })
            .collect();
        self.last = ticks;
        Some(busy)
    }
}

/// The CPUs own work leaves first when it keeps fewer cores (003 FR-057): each CPU that other
/// principals use, as its busy time (`host_busy`) less own work's (`own`, by the CPU each own
/// thread last ran on), at `principal_min_percent` of that CPU or more, and every CPU a waiting
/// user may use where it may use fewer than the host's. A waiting user is one whose run-queue wait
/// reaches the CPU principal floor, as the policy reads it. Unknown counts as contended
/// (Principle III): a CPU without a reading, and every CPU while own work's use, the principal
/// list or a waiting user's CPUs cannot be read. None when no per-CPU reading exists.
pub fn contended_cpus(
    host_busy: Option<&BTreeMap<u32, Option<u64>>>,
    own: Option<&BTreeMap<u32, u64>>,
    principals: Option<&[PrincipalUsage]>,
    principal_min_percent: u8,
) -> Option<Vec<u32>> {
    let host_busy = host_busy?;
    let percent = u64::from(principal_min_percent);
    let level = (1000 * percent / 100).max(1);
    let capacity = (host_busy.len() as u64).saturating_mul(1000);
    let floor = (capacity.saturating_mul(percent) / 100).max(1);
    let mut pinned = BTreeSet::new();
    let mut every = own.is_none() || principals.is_none();
    for principal in principals.into_iter().flatten() {
        if principal.is_owner
            || principal
                .cpu_wait_millicores
                .is_none_or(|wait| wait < floor)
        {
            continue;
        }
        match &principal.allowed_cpus {
            None => every = true,
            Some(cpus) if (cpus.len() as u64).saturating_mul(1000) < capacity => {
                pinned.extend(cpus.iter().copied());
            }
            Some(_) => {}
        }
    }
    Some(
        host_busy
            .iter()
            .filter(|(cpu, busy)| {
                let others = busy.map(|busy| {
                    busy.saturating_sub(own.and_then(|own| own.get(cpu)).copied().unwrap_or(0))
                });
                every || pinned.contains(cpu) || others.is_none_or(|others| others >= level)
            })
            .map(|(cpu, _)| *cpu)
            .collect(),
    )
}

/// A thread's last reading.
#[derive(Debug, Clone, Copy)]
struct Thread {
    delay_ns: u64,
    at_ns: u64,
    /// Its wait over the last two readings, in millicores.
    rate: u64,
    /// Whether `rate` comes from two readings; a thread read once has no wait yet.
    measured: bool,
}

#[derive(Debug)]
pub(super) struct RunQueue {
    root: PathBuf,
    /// Each thread by process ID, process start and thread ID, so a reused ID starts again.
    threads: BTreeMap<(u32, u64, u32), Thread>,
    /// Where each user's next scan starts, as a position in its processes' ID order.
    cursors: BTreeMap<u32, usize>,
    /// Which user the next scan serves first, so a bound smaller than the number of users
    /// still reaches every user.
    first_user: usize,
    /// Where the next read of a process's threads starts, as a position in thread ID order, for
    /// a process with more threads than one scan reads.
    thread_cursor: BTreeMap<(u32, u64), usize>,
}

/// What one pass over a user's processes did.
struct Pass {
    /// Threads read.
    read: usize,
    /// Processes read to the end.
    finished: usize,
}

impl RunQueue {
    pub(super) fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            threads: BTreeMap::new(),
            cursors: BTreeMap::new(),
            first_user: 0,
            thread_cursor: BTreeMap::new(),
        }
    }

    /// One scan of `processes`, each as process ID, start and user ID, reading at most
    /// `max_threads` threads at `now_ns` (monotonic). The bound is split evenly between the
    /// users, and what a user with few threads leaves goes to those with more: one user's
    /// many threads never take another user's turn. A thread first read, or whose run delay
    /// went back, has no wait yet; a thread no longer listed is dropped. Every user with a
    /// process gets an entry; its wait is None until one of its threads was read twice.
    pub(super) fn sample(
        &mut self,
        processes: &[(u32, u64, u32)],
        max_threads: usize,
        now_ns: u64,
    ) -> BTreeMap<u32, (Option<u64>, Option<BTreeSet<u32>>)> {
        let mut processes = processes.to_vec();
        processes.sort_unstable();
        processes.dedup();
        let live: BTreeSet<(u32, u64)> = processes
            .iter()
            .map(|(pid, start, _)| (*pid, *start))
            .collect();
        self.threads
            .retain(|(pid, start, _), _| live.contains(&(*pid, *start)));
        self.thread_cursor.retain(|key, _| live.contains(key));
        let mut by_user: BTreeMap<u32, Vec<(u32, u64)>> = BTreeMap::new();
        for (pid, start, uid) in &processes {
            by_user.entry(*uid).or_default().push((*pid, *start));
        }
        self.cursors.retain(|uid, _| by_user.contains_key(uid));
        let users: Vec<u32> = by_user.keys().copied().collect();
        let share = (max_threads / users.len().max(1)).max(1);
        let mut left = max_threads;
        let mut unreadable: BTreeSet<u32> = BTreeSet::new();
        let first = if users.is_empty() {
            0
        } else {
            self.first_user % users.len()
        };
        // Each user's share first. A user with more to read comes back for what is left.
        let mut more: Vec<(u32, usize)> = Vec::new();
        let mut served = 0usize;
        for offset in 0..users.len() {
            if left == 0 {
                break;
            }
            let uid = users[(first + offset) % users.len()];
            let list = &by_user[&uid];
            let pass = self.scan_user(
                uid,
                list,
                list.len(),
                share.min(left),
                now_ns,
                &mut unreadable,
            );
            left -= pass.read;
            served += 1;
            if pass.finished < list.len() {
                more.push((uid, list.len() - pass.finished));
            }
        }
        if !users.is_empty() {
            self.first_user = (first + served) % users.len();
        }
        for (uid, unread) in more {
            if left == 0 {
                break;
            }
            // Only the processes this scan has not finished, so no thread is read twice.
            let pass = self.scan_user(uid, &by_user[&uid], unread, left, now_ns, &mut unreadable);
            left -= pass.read;
        }
        let uid_of: BTreeMap<(u32, u64), u32> = processes
            .iter()
            .map(|(pid, start, uid)| ((*pid, *start), *uid))
            .collect();
        let mut wait: BTreeMap<u32, u64> = BTreeMap::new();
        let mut waiting: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
        for ((pid, start, _), thread) in &self.threads {
            let Some(uid) = uid_of.get(&(*pid, *start)) else {
                continue;
            };
            if !thread.measured {
                continue;
            }
            let sum = wait.entry(*uid).or_default();
            *sum = sum.saturating_add(thread.rate);
            if thread.rate > 0 {
                waiting.entry(*uid).or_default().insert(*pid);
            }
        }
        let mut result = BTreeMap::new();
        for uid in users {
            let allowed = waiting.get(&uid).map_or(Some(BTreeSet::new()), |pids| {
                pids.iter().try_fold(BTreeSet::new(), |mut cpus, pid| {
                    cpus.extend(self.allowed_cpus(*pid)?);
                    Some(cpus)
                })
            });
            result.insert(uid, (wait.get(&uid).copied(), allowed));
        }
        result
    }

    /// Reads up to `budget` threads of one user's processes, from where its last pass
    /// stopped, over at most `visits` processes. A process with more threads than the budget
    /// is read in turns, and the next pass resumes in it (003 SC-009).
    fn scan_user(
        &mut self,
        uid: u32,
        processes: &[(u32, u64)],
        visits: usize,
        budget: usize,
        now_ns: u64,
        unreadable: &mut BTreeSet<u32>,
    ) -> Pass {
        let count = processes.len();
        let first = self.cursors.get(&uid).copied().unwrap_or(0) % count.max(1);
        let mut read = 0usize;
        let mut finished = 0usize;
        while finished < visits.min(count) && read < budget {
            let (pid, start) = processes[(first + finished) % count];
            let Ok(entries) = std::fs::read_dir(self.root.join(pid.to_string()).join("task"))
            else {
                unreadable.insert(uid);
                finished += 1;
                continue;
            };
            let mut tids: Vec<u32> = entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
                .collect();
            tids.sort_unstable();
            let listed: BTreeSet<u32> = tids.iter().copied().collect();
            let from =
                self.thread_cursor.get(&(pid, start)).copied().unwrap_or(0) % tids.len().max(1);
            // From the cursor to the end of the list at most; the next pass goes on from there.
            let take = (tids.len() - from).min(budget - read);
            for tid in &tids[from..from + take] {
                read += 1;
                let path = self
                    .root
                    .join(pid.to_string())
                    .join("task")
                    .join(tid.to_string())
                    .join("schedstat");
                let Some(delay_ns) = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| text.split_whitespace().nth(1)?.parse::<u64>().ok())
                else {
                    continue;
                };
                let key = (pid, start, *tid);
                let (rate, measured) = match self.threads.get(&key) {
                    Some(last) if delay_ns >= last.delay_ns && now_ns > last.at_ns => (
                        (delay_ns - last.delay_ns).saturating_mul(1000) / (now_ns - last.at_ns),
                        true,
                    ),
                    _ => (0, false),
                };
                self.threads.insert(
                    key,
                    Thread {
                        delay_ns,
                        at_ns: now_ns,
                        rate,
                        measured,
                    },
                );
            }
            // A thread the process no longer lists has exited.
            self.threads
                .retain(|(p, s, tid), _| (*p, *s) != (pid, start) || listed.contains(tid));
            if from + take < tids.len() {
                // Part read: the next pass resumes in this process.
                self.thread_cursor.insert((pid, start), from + take);
                break;
            }
            self.thread_cursor.remove(&(pid, start));
            finished += 1;
        }
        if count > 0 {
            self.cursors.insert(uid, (first + finished) % count);
        }
        Pass { read, finished }
    }

    /// A process's `Cpus_allowed_list`, read only.
    fn allowed_cpus(&self, pid: u32) -> Option<BTreeSet<u32>> {
        let status =
            crate::kernel::read_text_lossy(self.root.join(pid.to_string()).join("status")).ok()?;
        parse_cpu_list(
            status
                .lines()
                .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))?
                .trim(),
        )
    }
}

/// A kernel CPU list such as `0-3,8,10-11`.
pub(super) fn parse_cpu_list(text: &str) -> Option<BTreeSet<u32>> {
    let mut cpus = BTreeSet::new();
    for part in text
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        match part.split_once('-') {
            Some((first, last)) => {
                let (first, last): (u32, u32) = (first.parse().ok()?, last.parse().ok()?);
                if first > last || last - first > 65_535 {
                    return None;
                }
                cpus.extend(first..=last);
            }
            None => {
                cpus.insert(part.parse().ok()?);
            }
        }
    }
    Some(cpus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn thread(root: &std::path::Path, pid: u32, tid: u32, delay_ns: u64) {
        let dir = root
            .join(pid.to_string())
            .join("task")
            .join(tid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("schedstat"), format!("1000 {delay_ns} 5\n")).unwrap();
    }

    fn allowed(root: &std::path::Path, pid: u32, list: &str) {
        fs::write(
            root.join(pid.to_string()).join("status"),
            format!("Name:\tx\nCpus_allowed_list:\t{list}\n"),
        )
        .unwrap();
    }

    /// Wait is each thread's run delay over the time between two reads, summed by user; a new
    /// thread and one whose delay went back count nothing yet, and an exited one is dropped
    /// (003 FR-050).
    #[test]
    fn wait_is_summed_by_user_from_thread_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        thread(root, 10, 10, 0);
        thread(root, 10, 11, 0);
        thread(root, 20, 20, 5_000_000);
        allowed(root, 10, "0-1");
        allowed(root, 20, "2");
        let processes = [(10, 1, 1500), (20, 7, 1600)];
        let mut queue = RunQueue::new(root);
        // One reading says nothing about wait yet: unknown, not zero.
        let first = queue.sample(&processes, 100, 1_000_000_000);
        assert_eq!(first[&1500], (None, Some(BTreeSet::new())));
        // A second later: 500 ms and 250 ms of wait for the first user, none for the second.
        thread(root, 10, 10, 500_000_000);
        thread(root, 10, 11, 250_000_000);
        thread(root, 20, 20, 5_000_000);
        let second = queue.sample(&processes, 100, 2_000_000_000);
        assert_eq!(second[&1500], (Some(750), Some(BTreeSet::from([0, 1]))));
        assert_eq!(second[&1600], (Some(0), Some(BTreeSet::new())));
        // Thread 11 exits and thread 10's delay goes back (a reused ID): no negative wait.
        fs::remove_dir_all(root.join("10/task/11")).unwrap();
        thread(root, 10, 10, 100);
        let third = queue.sample(&processes, 100, 3_000_000_000);
        assert_eq!(third[&1500].0, None);
        assert_eq!(third[&1600].0, Some(0));
    }

    /// A waiting process whose `Cpus_allowed_list` cannot be read leaves its user's CPUs
    /// unknown, not empty, so no core moves for it (003 FR-056, Principle III).
    #[test]
    fn an_unreadable_cpu_list_leaves_the_users_cpus_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        thread(root, 10, 10, 0);
        thread(root, 20, 20, 0);
        allowed(root, 10, "0-1");
        let processes = [(10, 1, 1500), (20, 7, 1500)];
        let mut queue = RunQueue::new(root);
        queue.sample(&processes, 100, 1_000_000_000);
        thread(root, 10, 10, 500_000_000);
        thread(root, 20, 20, 500_000_000);
        let waiting = queue.sample(&processes, 100, 2_000_000_000);
        assert_eq!(waiting[&1500], (Some(1000), None));
        // Readable again: the user's CPUs are the union of its waiting processes'.
        allowed(root, 20, "4");
        thread(root, 10, 10, 1_000_000_000);
        thread(root, 20, 20, 1_000_000_000);
        let known = queue.sample(&processes, 100, 3_000_000_000);
        assert_eq!(known[&1500], (Some(1000), Some(BTreeSet::from([0, 1, 4]))));
    }

    /// The scan reads at most the bound and rotates, so every process is read over later
    /// intervals; a process whose threads cannot be listed leaves its user's wait unknown.
    #[test]
    fn the_scan_is_bounded_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for pid in [10, 20, 30] {
            thread(root, pid, pid, 0);
        }
        let processes = [(10, 1, 1500), (20, 1, 1600), (30, 1, 1700), (40, 1, 1800)];
        let mut queue = RunQueue::new(root);
        let mut read = BTreeSet::new();
        for second in 1..=4u64 {
            queue.sample(&processes, 1, second * 1_000_000_000);
            read.extend(queue.threads.keys().map(|(pid, _, _)| *pid));
        }
        assert_eq!(read, BTreeSet::from([10, 20, 30]));
        // Process 40 lists no task directory: its user's wait is unknown.
        let result = queue.sample(&processes, 100, 5_000_000_000);
        assert_eq!(result[&1800].0, None);
    }

    /// The bound counts threads within a process too: one process with more threads than a scan
    /// reads is read in turns, and the next scan resumes in it (003 SC-009). Another user's
    /// threads do not wait for it: each user has its share of every scan.
    #[test]
    fn a_process_with_many_threads_is_read_in_turns_within_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for tid in 100..110 {
            thread(root, 10, tid, 0);
        }
        thread(root, 20, 20, 0);
        let processes = [(10, 1, 1500), (20, 1, 1600)];
        let mut queue = RunQueue::new(root);
        let mut seen = BTreeSet::new();
        for second in 1..=5u64 {
            let before: BTreeSet<_> = queue.threads.keys().copied().collect();
            let result = queue.sample(&processes, 3, second * 1_000_000_000);
            let new = queue
                .threads
                .keys()
                .filter(|key| !before.contains(key))
                .count();
            assert!(new <= 3, "scan {second} read more than the bound");
            seen.extend(queue.threads.keys().map(|(_, _, tid)| *tid));
            // The second user's one thread is read in every scan, so its wait is known from
            // the second scan on, while the first user's process is still part read.
            assert!(
                seen.contains(&20),
                "scan {second} did not reach the second user"
            );
            assert_eq!(result[&1600].0.is_some(), second >= 2, "scan {second}");
        }
        assert!((100..110).all(|tid| seen.contains(&tid)), "{seen:?}");
    }

    /// With more users than the bound, the scan still reaches every user over later scans.
    #[test]
    fn a_bound_smaller_than_the_users_still_reaches_every_user() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let processes: Vec<(u32, u64, u32)> = (1..=5).map(|n| (n * 10, 1, 1500 + n)).collect();
        for (pid, _, _) in &processes {
            thread(root, *pid, *pid, 0);
        }
        let mut queue = RunQueue::new(root);
        for second in 1..=3u64 {
            queue.sample(&processes, 2, second * 1_000_000_000);
            assert!(queue.threads.len() <= 2 * second as usize);
        }
        let read: BTreeSet<u32> = queue.threads.keys().map(|(pid, _, _)| *pid).collect();
        assert_eq!(read, BTreeSet::from([10, 20, 30, 40, 50]));
    }

    #[test]
    fn cpu_lists_parse() {
        assert_eq!(
            parse_cpu_list("0-3,8,10-11"),
            Some(BTreeSet::from([0, 1, 2, 3, 8, 10, 11]))
        );
        assert_eq!(parse_cpu_list(""), Some(BTreeSet::new()));
        assert_eq!(parse_cpu_list("3-1"), None);
        assert_eq!(parse_cpu_list("x"), None);
    }
}
