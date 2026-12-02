# Changelog

## Unreleased

### Added

- **Contention modes.** CPU, RAM, GPU compute and GPU memory each run in Yield First, Neutral
  or Performance (`contention.default_mode`, `contention.<resource>.mode`). Own work yields in
  graduated steps (lower share, cap, pause, hint, drain) instead of being drained.
  `contention.max_mode` caps the modes jobs may request; unset, it is the node's most
  aggressive configured mode. Performance needs `contention.acknowledge_caution =
  ["performance_mode"]`.
- **Per-job modes.** A task may set `contention.modes` per resource (Python
  `command_task(..., contention_modes=...)`, TypeScript `commandTask(..., { contentionModes })`).
  It runs at the less aggressive of that mode and the node cap; a capped request is reported
  with `mode_capped`. A job's mode decides how that job gives back: a job in Performance is
  never held for another user, for unknown activity or at a memory floor breach, whatever the
  node's mode; only the operator envelope steps it. The node mode still sets the aggregate and
  admission, and the node's Yield First and Neutral jobs give what it needs as far as they can,
  so another user can get less than the node's mode promises (known limitation). Such tasks are
  placed only on agents that negotiated `contention/1`.
- **Everyday commands.** `cedegrid run [flags] -- <command>` starts work through this user's
  local agent, starting one when none runs, and shows its output live; it exits with the run's
  exit code, or 128 plus the signal that ended it. The first Ctrl-C stops the run with its
  drain, the second ends it at once, `-d` detaches. `cedegrid ps`, `cedegrid logs <run> [-f]`
  and `cedegrid stop <run> [--force]` list, show and stop runs; a run counts as stopped only
  once its release is confirmed. `run` takes one flag per task field, `--mode`, the 006 options
  with their confirmations, `--threads auto` (OpenMP, MKL and OpenBLAS thread counts set to the
  CPUs the run may use) and `--gpu N|auto`. A local agent exits after `local.idle_exit_s` (600)
  with no runs. In System mode, the account's unit runs the local agent when no cluster
  deployment is configured, so its runs get the System mode level.
- **Core lever.** On Linux at the Tracked level, a `cedegrid run` is held on whole cores by
  per-thread affinity, through verified threads only; a thread that set its own mask is left
  alone and reported. SDK workers learn the grant through `granted_cores` and `granted_cpus` in
  the target file (`on_granted_cores` in Python, `onGrantedCores` in TypeScript).
- **Idle class for Yield First.** An opportunistic, CPU-only Yield First run at the Tracked
  level whose contenders share its CPU cgroup starts in SCHED_IDLE, for its whole tree. The
  class is kept until the run ends, so a mode raise needs a restart.
- **Hardware validation.** `docs/hardware-validation.md` lists the platforms and devices this
  release was not verified on, with the commands to run on each and how to report the result
  through a new issue template.
- **Batch submit.** `Client.submit_batch(job_id, pool_id, tasks, priority=0)` (Python) and
  `client.submitBatch(jobId, poolId, tasks, { priority })` (TypeScript) send many tasks as one
  job in one request, so the agent gets the burst at once instead of one commit at a time. Both
  check the batch before sending it: at least one task, no repeated task ID, at most
  `MAX_JOB_TASKS` (100,000) tasks, and a request within `MAX_REQUEST_BYTES` (3 MiB).
- **Measured GPU compute.** External GPU compute is measured from per-process samples when
  they account for the device within `contention.gpu_compute.attribution_tolerance_percent`
  (15) points; external users are grouped by UID. While an external process is listed,
  device time not attributed to own processes counts as external. Otherwise, and under MPS,
  the amount is unknown. A device returns to the measured path only after
  `contention.gpu_compute.quiet_window_intervals` consecutive measured intervals. Under an
  unknown amount, Neutral holds the fair share and Performance admits nothing new there.
- **Whole-task holds.** Yield First and Neutral hold own CPU and GPU compute work back by
  pausing whole tasks, in Tracked and in Full, with no rate cap and no stop-and-resume duty
  cycle; in Full a pause freezes the leaf, and `cpu.max` is a launch setting only. On CPU the
  paused tasks are those whose usage comes nearest the excess, so neither own work nor the other
  user loses more than half the smallest task; on GPU compute a task is paused only while the
  own work left running stays at or above the target. A pause still answering its demand after
  `pause_bound_s` (10 s) moves to other tasks with the held amount kept, so no task is drained
  for CPU; where every task is paused, as in Yield First, the pauses take turns. Guaranteed CPU
  work above its request only gets a lower share. On a time-sliced GPU, own tasks are paused
  down to the share of the busy
  processes the time-slice rule allows beside a principal that reads at least
  `contention.gpu_compute.slice_bound_percent` (75) percent of its slices.
  `contention.gpu_compute.slice_step_percent` still loads and has no effect. An own GPU task placed
  but not yet running on the device counts toward that rule, and one heartbeat places at most one
  new GPU task on each device. Admission reads another user's latest GPU use as well as its
  average, so a user that has just become busy holds it, and amounts that cannot be measured for
  the sample age count every listed user as busy.
- **First-come GPU floor.** Own GPU work that was on a device before every other user listed
  there keeps, in Yield First and Neutral, at least the share that leaves none of them more
  than half of the device. An unreadable user ID or an unknown process list withholds it.
- **System accounts.** Usage by user IDs below `contention.uid_min` (1000) and in
  `contention.system_accounts.uid_ranges` is background: it comes off the capacity but never
  forms a user that own work gives back to. The default ranges are systemd's dynamic greeter
  users (60578–60705), dynamic service users (61184–65519) and `nobody`, so a login screen's
  GPU context is not a user that arrived first. People with systemd-homed or directory accounts
  stay users. A user ID in an `/etc/subuid` range counts as its owner, so a rootless
  container's processes are their owner's (`contention.system_accounts.subordinate_uid_file`;
  empty turns it off). A range beyond the defaults needs `relaxed_detection`.
- **Run-queue wait and core grants.** Other users' run-queue wait and the CPUs their waiting
  processes may use are read from `/proc`, at most `evidence.max_threads_per_interval` (4096)
  threads per interval. A waiting user contends even when the CPU is not saturated, and is
  recorded satisfied when a step does not help it; one waiting for CPUs own work uses never is.
  A `cedegrid run` that the agent can steer by affinity gives CPU back by whole cores, never by
  a pause: at least one core, every core in Performance and Aggressive. Own work that gets less
  than its fair share says so (`below_fair_share`).
- **Contended-CPU placement.** When such a run keeps fewer cores, it keeps those no other user is
  measured on, from each CPU's busy time in `/proc/stat` less own work's, and gives up a waiting
  user's CPUs first; an unknown reading counts as contended. While its core count holds, its
  cores move off measured use only after the same cores stay contended for
  `min_step_dwell_intervals`, so per-CPU noise does not move them every interval. Where other
  users share the run's CPU cgroup, CPU is split per thread, so a Neutral run's core count follows
  its measured use toward its fair share, never below it and never above its lever's cores.
- **Satisfied demand.** Under saturation, a small external demand is probed and a larger one
  is watched for one response window. A user whose usage stays within its demand is recorded
  as satisfied and no longer contends until its usage grows past it. At most 64 records are
  kept per resource; the least recently seen user is dropped first.
- **Allowance signal.** The resource-target file carries `allowance`, per CPU, RAM and GPU
  memory, with its own `allowance_sequence`: what the allocation may grow to now without
  causing a step. The SDKs add `resource_allowance()` / `on_resource_allowance()` (Python) and
  `resourceAllowance()` / `onResourceAllowance()` (TypeScript).
- **Resource targets.** `CEDEGRID_RESOURCE_TARGET_FILE` and the worker-context keys
  `resource_target_file` and `capabilities` deliver hint targets. Both SDKs keep accepting
  0.2 contexts, and 0.2 workers keep their drain behavior.
- **Protocol negotiation.** Coordinators advertise `["api/1", "contention/1"]` in heartbeat
  replies. Agents send the new report fields only after that, and coordinators send requests
  without `contention` to agents that did not negotiate it.

- **Performance first.** Performance, the default, starts new compute work as plain Linux would
  beside users who do not run CedeGrid, and beside CedeGrid users that arrived after own work.
  Beside a CedeGrid user whose work arrived first it holds new work at the fair share. Other
  users' CedeGrid work is recognized read-only from a marker on each task supervisor's command
  line, which also carries the run's arrival; a user CedeGrid cannot identify counts as plain.
  While a plain user competes for the CPU, Performance starts every task the node's task limit
  and memory allow, beyond the CPU count, as plain Linux does.
- **Admit immediately and unprotected.** Two per-run SDK options for Performance and Aggressive
  work (`admit_immediately`, `unprotected`, each with its confirmation field). Admit immediately
  also starts beside a CedeGrid user that arrived first and yields; it is ignored beside one that
  arrived first in Performance. Unprotected, at the highest warning level and behind the host's
  allowance (`cedegrid setup --allow-unprotected`) and, in System mode, `modes.unprotected`,
  also raises the account slice's CPU weight through the broker where the host splits CPU by
  account (`modes.unprotected_cpu_weight`, 400 by default). The raise never replaces a weight
  the broker did not set, and ends within 5 s of the key turning off or the member leaving the
  group, and when the broker stops or restarts. Where accounts share a CPU cgroup and the
  account has a granted nice limit (`RLIMIT_NICE`), unprotected instead runs every thread of the
  run at the lowest nice value the limit allows, never below -10, and back at the launch value
  within two monitor intervals of the run ending or draining, or of a protected first-comer
  arriving. A run with either option starts at least the tasks Performance would start for it.
- **Priority over plain users.** An install option that runs own CPU work above users who run
  no CedeGrid work, never above another CedeGrid user. It needs both the administrator's
  permission in System mode (`modes.plain_priority`, weight `modes.plain_priority_cpu_weight`,
  200 by default) and the user's choice in `cedegrid setup`, which asks on a terminal with Yes
  preselected (`contention.priority_over_plain`; `--priority-over-plain` and
  `--no-priority-over-plain` set it unattended, where it is otherwise off). The broker raises
  the account slice while own Performance or Aggressive CPU work runs and no other CedeGrid
  user on the CPU is below the weight, and ends it as it ends the unprotected raise. `doctor`
  and `observe` show whether it is chosen, permitted and in force. In System mode, an account
  whose unit runs work counts as CedeGrid even where its processes are hidden. Between CedeGrid
  users the first-comer rule decides, as without the option. On the test host, own work with
  the option took two thirds of a CPU shared with a plain user, against half by hand, and did
  15.5% more than the same work by hand in F2c and 6.0% more in own work first.
- **Held-back tasks start where plain Linux has them.** In Performance and Aggressive, tasks
  that waited for the scope's capacity and start because a user without CedeGrid began to
  compete each start on the scope CPU with the fewest own tasks, and go back on the whole scope
  0.5 s later. Started where the kernel puts them, those tasks got 1.5–3% less CPU than the same
  work started by hand. With the placement, own work first goes from 2.4% to 1.4% below the same
  work started by hand. Only
  single-process tasks on a node with a CPU scope are placed; launch evidence records
  `cpu.placement`.
- **Waiting for work.** A node with room waits at the coordinator for the next queued task
  (`await_work/1`), and the answer wakes the agent's loop, so new work is placed within half a
  monitor interval of its submission instead of at the next 2 s heartbeat.

### Changed

- **Install from the latest release.** `curl -fsSL
  https://github.com/sidcatkr/CedeGrid/releases/latest/download/install.sh | sh` installs the
  newest release into `~/.local/bin`, checked against that release's `SHA256SUMS`, and running it
  again updates in place; a failed check keeps the earlier binary. A release's own copy,
  `releases/download/v<version>/install.sh`, still installs that version.
- **No Windows build in 0.3.0.** Release 0.3.0 has no Windows file, CI job or gate; the
  Windows client paths stay in the code but are not checked.
- **Rust 1.89 is the minimum.** Building from source, `cargo install` included, needs Rust 1.89
  or later (was 1.88), for rusqlite 0.41 and its bundled SQLite 3.54.
- **Validation layout.** The application validation manifest generator is
  `tools/make_application_validation.py`, and validation bundles hold the application checkout
  under `source/application`. Repack an existing validation root, or rename its application
  directory to match.
- **Neutral is the default.** A configuration without mode settings runs every resource in
  Neutral, and `config_version = 1` files load unchanged.
- **System mode tells people from system accounts as the agent does.** The broker's policy
  takes the agent's `[contention.system_accounts]` table as `[principals.system_accounts]`, with
  the same defaults: systemd's ranges that hold no people (dynamic greeter and service users and
  `nobody`) are system accounts, and a user ID in a `/etc/subuid` range counts as the range's
  owner. Memory shares count only people, and the broker refuses callers in those ranges as it
  refuses those below `UID_MIN`. The broker reads the subordinate file only when root owns it and
  only root may write it.
- **Legacy GPU keys are interpreted.** `gpu.execution_mode` applies to GPU resources without an
  explicit mode: absent, `auto`, `contention_aware` and `best_effort_occupied` mean Neutral;
  `conservative_non_sharing` sets `contention.never_share_occupied_gpus = true`. Every value
  but `auto` warns at load time with the replacement keys, and `doctor` shows the
  interpretation. A non-empty `gpu.best_effort_external_processes` warns that the list is no
  longer used. `gpu.scale_up_cooldown_ms` applies to GPU memory only when
  `contention.gpu_memory.scale_up_cooldown_ms` is unset.
- **Floor and Neutral memory policies.** `contention.floor_policy` and
  `contention.neutral_memory_policy` accept only `a`. `b` and `c` fail to load with a message
  that names the replacement settings.
- **Envelope and spool.** Own work beyond the operator envelope is brought back per resource
  through the yield steps, opportunistic work first; Guaranteed memory is drained only as floor
  policy A allows, and a breach no longer stops every allocation. An exhausted spool budget
  blocks admission and drains nothing. Explicit operator drain still drains every allocation.
- **`cpu.nice` clamp.** A negative `cpu.nice` warns and is treated as 0.
- **Margins and floors.** CPU and GPU compute keep 15% free in Yield First, 5% in Neutral and
  2% in Performance; on memory, Yield First keeps 20% free beyond the floor. The GPU memory
  floor defaults to max(1 GiB, 5% of the device) instead of a fixed 3 GiB. RAM and GPU memory
  floors are at least 512 MiB, and a smaller setting is raised with a warning.

- **Operator certificates can no longer act for a node's assignment.** Assignment-scoped
  requests now require the certificate of the node that owns the assignment. Before, an
  operator certificate could also send them. The affected requests are `prepared`, `renew`,
  `complete`, `publish_checkpoint`, `fail`, `begin_upload`, `upload_chunk`, `commit_upload` and
  `abort_upload`. Operator requests such as `submit`, `status`, `cancel`, `retry`, `get_result`
  and artifact reads are unchanged.
  - **Migration:** a tool that sent those requests with an operator certificate must now use
    the owning node's certificate.
- **Coordinator connections.** The coordinator speaks HTTP/1 only. One client certificate holds
  at most 16 of its 64 served connections, and TLS handshakes in progress have a separate budget
  of 64, 8 per source address. A connection takes requests for 60 s and is closed 15 s later,
  whatever it is doing.
- **Node limits at the coordinator.** A node keeps at most 2048 allocations the coordinator does
  not know, and a report past that is refused. An attempt may have at most eight uploads begun
  and not committed. A `fail` detail is cut at 4096 bytes, and a preparation record over 256 KiB
  is refused. A heartbeat reply carries offers up to the client's 8 MiB reply limit and leaves
  the rest for the next heartbeat.
- **`resume` takes a released assigned task.** `cedegrid resume` now also requeues a task that is
  still assigned once its node has released the attempt: a node that reported the release and
  never sent a result or a failure no longer holds the task.
- **Turning unprotected off ends idle grants.** `cedegrid setup --disallow-unprotected` keeps the
  grant of an unprotected run that has an attempt still running on the host, and ends every other
  started grant. A grant is now recorded when its launch is authorized, and it also ends when an
  attempt of its run finishes with its result accepted.
- **Blocked hardware gates.** `tools/release_manifest.py` lets the nine hardware gates (platform
  minimums, Intel macOS recovery, three hosts, both GPUs, artifact load) ship BLOCKED with a
  written acceptance of the exact candidate, and lists them as accepted, never as qualified.
  Every other gate must still pass. The Debian packages carry the license and notices under
  `/usr/share/doc`.
- **Acceptance on GitHub-hosted runners.** `release-candidate.yml`'s `accept-qualified` mode takes
  the release files from the build run and only `gates.json` and `evidence/*` from the
  qualifying machines, as a tar on a draft release bound by its sha256. A privacy check refuses
  those records if they hold private host or account names, home paths, addresses, emails, user
  IDs, file owners or device IDs (`tools/qualification_evidence.py`). The self-hosted
  `cedegrid-release-qualification` runner is no longer used.

### Fixed

- Internal gates and supervisors no longer fail with "launcher parent identity mismatch" when
  CedeGrid is started through the npm launcher on Node versions without `process.execve`.
- A supervisor no longer aborts, and leaves its workload unsupervised, when its diagnostic
  stderr pipe has no reader.
- The coordinator retries transient connection-accept errors instead of stopping.
- Lease expiry is atomic. A failed requeue no longer leaves a task assigned to an expired
  lease.
- `tools/release_manifest.py` runs on Python 3.10.

### Security

These come from security reviews of this release. None needs a configuration change.

- **System mode broker.** The OOM pass resets a lowered score it can no longer verify, including
  on processes that changed IDs, and freezes a unit to write every process once when a lowering
  ends. It sets `cgroup.max.depth` and `cgroup.max.descendants` on each unit and walks the whole
  unit. Task modes in leaf names are checked against the policy. Account slice raises need a
  running job, are recorded under `/run/cedegrid-broker`, and reset only weights the broker set.
  A job move checks each process again before every write and before putting one back, and one
  caller's requests wait at most 400 ms for a worker.
- **Agent input from the coordinator.** Assignment IDs from a heartbeat reply or a replay import
  must be one safe file name of at most 128 bytes, or they are dropped. Refusal records hold only
  the ID, generation and detail, and one bad record no longer stops an agent start.
- **Files a run can write.** A run's code can no longer stop or hang the agent through its own
  attempt files: links, FIFOs and unreadable directories in the attempt are refused or reported
  for that attempt only, and the outcome file is read without following a link.
- **Other local users.** A System mode unit counts only directly below the slice the broker puts
  it in. A work marker's arrival is kept between boot and now, and only the start of another
  user's command line is read. A system account's GPU context without samples stays unknown
  until the gap outlasts the sample age, and MPS is taken only from a device's own process lists.
  Without System mode, markers are not authenticated, as `docs/guarantees.md` now says.
- **Supervisors.** A nice raise ends when a drain starts, when the agent is lost and on the error
  path. The agent's control lines to a supervisor have a time bound, and the control socket
  client checks the other end before it sends its token.
- **Coordinator.** A peer without a certificate no longer holds the coordinator's connections.
  A node can no longer drain other nodes' work by reporting old attempts as live, stall
  everyone's results by naming files it did not publish, or fill the artifact quota with uploads
  it never sends.
- **SDKs.** The Python client's deadline also bounds the reply head. Both SDKs refuse oversized
  integer tokens before converting them and accept an existing download only as the caller's own
  regular file that no other account can write. Downloads are saved with mode 0644 whatever the
  umask, so the same artifact downloaded again matches the first copy.
- **Dependencies.** The bundled SQLite is 3.54.1 (RUSTSEC-2026-0459), and rustls, rustls-webpki,
  webpki-roots, url, tokio and rustix are on their patched releases. `cargo audit` reports no
  vulnerability; rustls-pemfile and unsafe-libyaml are flagged as unmaintained, with no fixed
  release.
- **Install and release.** `install.sh` allows no redirect to plain HTTP, needs curl for HTTPS
  and matches its checksum line exactly. The crate upload runs in a job of its own, after a
  check without the registry token.
