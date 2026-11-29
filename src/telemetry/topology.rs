//! The host's CPU topology for the affinity lever (003 research R4), read only: each physical
//! core as its logical CPUs, SMT siblings together, and the CPUs local to a GPU.

// Only the Linux agent gives a run a core lever.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::BTreeSet;
use std::path::Path;

/// The physical cores within `scope`, each as its logical CPUs within `scope`, ordered by their
/// lowest CPU. A CPU whose siblings cannot be read makes the whole answer unknown: a lever on
/// a guessed topology could split a core between own work and a contender.
pub fn cores_in(sys_root: &Path, scope: &[u32]) -> Option<Vec<Vec<u32>>> {
    let scope: BTreeSet<u32> = scope.iter().copied().collect();
    let mut cores: Vec<Vec<u32>> = Vec::new();
    let mut seen = BTreeSet::new();
    for cpu in &scope {
        if seen.contains(cpu) {
            continue;
        }
        let topology = sys_root
            .join("devices/system/cpu")
            .join(format!("cpu{cpu}"))
            .join("topology");
        // core_cpus_list replaced thread_siblings_list in Linux 5.7; both stay readable.
        let text = std::fs::read_to_string(topology.join("core_cpus_list"))
            .or_else(|_| std::fs::read_to_string(topology.join("thread_siblings_list")))
            .ok()?;
        let siblings = crate::kernel::parse_cpu_list(&text).ok()?;
        if !siblings.contains(cpu) {
            return None;
        }
        let core: Vec<u32> = siblings
            .into_iter()
            .filter(|sibling| scope.contains(sibling))
            .collect();
        seen.extend(core.iter().copied());
        cores.push(core);
    }
    Some(cores)
}

/// The CPUs this process may run on.
#[cfg(target_os = "linux")]
pub fn own_cpus() -> Option<Vec<u32>> {
    // SAFETY: a zeroed set is valid, and the call only writes into it.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: reads this process's own mask into a set of the size given.
    if unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set) } != 0 {
        return None;
    }
    Some(
        (0..libc::CPU_SETSIZE as usize)
            // SAFETY: the index is within the set's size.
            .filter(|id| unsafe { libc::CPU_ISSET(*id, &set) })
            .map(|id| id as u32)
            .collect(),
    )
}

/// The CPUs local to the NVIDIA GPU `uuid`: its PCI address from the driver's
/// `<proc_root>/driver/nvidia/gpus/<address>/information`, then that device's `local_cpulist`.
/// None when either cannot be read.
pub fn gpu_local_cpus(proc_root: &Path, sys_root: &Path, uuid: &str) -> Option<BTreeSet<u32>> {
    let gpus = proc_root.join("driver/nvidia/gpus");
    let address = std::fs::read_dir(&gpus).ok()?.find_map(|entry| {
        let entry = entry.ok()?;
        let text = std::fs::read_to_string(entry.path().join("information")).ok()?;
        text.lines()
            .any(|line| {
                line.split_once(':').is_some_and(|(key, value)| {
                    key.trim() == "GPU UUID" && value.trim().eq_ignore_ascii_case(uuid)
                })
            })
            .then(|| entry.file_name())
    })?;
    let text = std::fs::read_to_string(
        sys_root
            .join("bus/pci/devices")
            .join(address)
            .join("local_cpulist"),
    )
    .ok()?;
    Some(
        crate::kernel::parse_cpu_list(&text)
            .ok()?
            .into_iter()
            .collect(),
    )
}

/// The cores with every CPU in `near` first, each group in its order, so the cores near a
/// run's GPU are the last it gives back.
pub fn near_first(cores: Vec<Vec<u32>>, near: &BTreeSet<u32>) -> Vec<Vec<u32>> {
    let (mut first, rest): (Vec<_>, Vec<_>) = cores
        .into_iter()
        .partition(|core| core.iter().all(|cpu| near.contains(cpu)));
    first.extend(rest);
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// SMT siblings form one core; CPUs outside the scope are left out of every core.
    #[test]
    fn siblings_form_one_core_within_the_scope() {
        let root = tempfile::tempdir().unwrap();
        for (cpu, list) in [(0, "0,4"), (1, "1,5"), (2, "2,6"), (4, "0,4"), (5, "1,5")] {
            write(
                root.path(),
                &format!("devices/system/cpu/cpu{cpu}/topology/core_cpus_list"),
                list,
            );
        }
        write(
            root.path(),
            "devices/system/cpu/cpu6/topology/thread_siblings_list",
            "2,6\n",
        );
        assert_eq!(
            cores_in(root.path(), &[0, 1, 2, 4, 5, 6]),
            Some(vec![vec![0, 4], vec![1, 5], vec![2, 6]])
        );
        // CPU 5 outside the scope: core 1 keeps only CPU 1.
        assert_eq!(
            cores_in(root.path(), &[0, 1, 4]),
            Some(vec![vec![0, 4], vec![1]])
        );
        // An unreadable CPU makes the topology unknown.
        assert_eq!(cores_in(root.path(), &[0, 3]), None);
    }

    /// A GPU's local CPUs come from its PCI device, found by the UUID the driver lists.
    #[test]
    fn a_gpus_local_cpus_come_from_its_pci_device() {
        let proc_root = tempfile::tempdir().unwrap();
        let sys_root = tempfile::tempdir().unwrap();
        write(
            proc_root.path(),
            "driver/nvidia/gpus/0000:01:00.0/information",
            "Model: \t\t Example GPU\nGPU UUID: \t GPU-00000000-1111-2222-3333-444444444444\n",
        );
        write(
            sys_root.path(),
            "bus/pci/devices/0000:01:00.0/local_cpulist",
            "4-7\n",
        );
        assert_eq!(
            gpu_local_cpus(
                proc_root.path(),
                sys_root.path(),
                "GPU-00000000-1111-2222-3333-444444444444"
            ),
            Some(BTreeSet::from([4, 5, 6, 7]))
        );
        assert_eq!(
            gpu_local_cpus(proc_root.path(), sys_root.path(), "GPU-other"),
            None
        );
        let cores = vec![vec![0, 1], vec![4, 5], vec![2, 3], vec![6, 7]];
        assert_eq!(
            near_first(cores, &BTreeSet::from([4, 5, 6, 7])),
            vec![vec![4, 5], vec![6, 7], vec![0, 1], vec![2, 3]]
        );
    }
}
