# Validation

This page summarizes what automated checks cover, which operational gates remain open,
and the rules for validation runs. The qualification status of the current release is
recorded in the [release record](release-0.2-gates.json) and the
[release evidence](release-0.2-evidence.md).

## Automated checks

Continuous integration runs on every push and pull request:

- Linux x86_64 and arm64, macOS arm64 and x86_64:
  - formatting, Clippy with warnings denied and the serial Rust test suite
  - the Python SDK and tool tests
  - `doctor` and `observe` smoke runs
- Rust 1.89: all-target check.
- SDKs: Python 3.10–3.14 and Node 22.14 and later.

Passing on macOS, or cross-compiling, does not establish Linux runtime behavior.

## Requirement and test matrix

| Requirement | Implementation | Tests |
|---|---|---|
| Versioned config, configurable deadlines, execution opt-in and storage/GPU modes | `src/config.rs`, `src/main.rs` | `tests/policy.rs`, `tests/cli.rs` |
| SQLite storage profiles, schema fence, private state and filesystem gate | `src/state.rs`, `src/storage_qualification.rs` | `tests/state.rs`, `tests/storage_qualification.rs`, `tests/backup.rs` |
| Matching CPU/RAM scopes and per-device GPU capability and freshness | `src/kernel.rs`, `src/telemetry.rs`, `src/policy.rs` | `tests/kernel.rs`, `tests/telemetry.rs`, `tests/policy.rs` |
| Scoped PSI and capability/enforcement reporting | `src/kernel.rs`, `src/cgroup.rs` | `tests/kernel.rs`, `tests/cgroup.rs` |
| Durable launch barrier, verified identity, stable signaling and reaping | `src/supervision.rs`, `src/supervision/unix.rs`, `src/rootless.rs`, `src/execution_state.rs` | `tests/supervision.rs`, `tests/agent.rs` |
| Mediated children, common deadlines, no signals to unrelated processes | `src/child_supervision.rs`, `src/managed_children.rs`, `python/cedegrid/process.py` | `tests/managed_supervision.rs`, `tests/managed_children.rs`, `tests/family_contract.rs` |
| Pending, live and uncertain resource accounting | `src/execution_state.rs`, `src/coordinator.rs` | `tests/execution_state.rs`, `tests/coordinator.rs` |
| One coordinator, versioned mTLS, operator/node role isolation | `src/coordinator.rs`, `src/protocol.rs` | `tests/coordinator.rs`, `tests/tls_transport.rs` |
| Priority/FIFO, pool bounds and minimum protection, cancellation | `src/coordinator.rs`, `src/agent/service.rs` | `tests/coordinator.rs`, `tests/agent.rs` |
| Yielding, gradual growth, CPU-only admission despite GPU uncertainty | `src/policy.rs`, `src/agent/service.rs` | `tests/policy.rs`, `tests/coordinator.rs`, `tests/agent.rs` |
| Distinct disconnect, agent and supervisor failure; profile-specific recovery | `src/agent/reconcile.rs`, `src/supervision/unix.rs` | `tests/agent.rs`, `tests/agent_reconciliation.rs`, `tests/distributed_service.rs` |
| Attempt fencing, bounded retries and yield backoff, idempotent acceptance | `src/coordinator.rs`, `src/state.rs` | `tests/coordinator.rs`, `tests/state.rs` |
| Checksummed uploads, atomic publication, checkpoints and results | `src/artifacts.rs`, `src/coordinator.rs` | `tests/artifacts.rs`, `tests/coordinator.rs` |
| Python worker lifecycle, drain, resume, completion and spool cleanup | `python/cedegrid/worker.py`, `python/cedegrid/client.py`, `src/agent/launch.rs`, `src/agent/publishing.rs` | `python/tests`, `tests/agent.rs`, `tests/tls_transport.rs` |
| CLI lifecycle commands, storage diagnostic, offline backup and restore | `src/main.rs`, `src/backup.rs` | `tests/cli.rs`, `tests/backup.rs`, `tests/storage_qualification.rs` |
| Generic command example | `python/examples/counter.py` | `tests/agent.rs` |
| Matched throughput, protected latency, manager overhead and release timing | `tools/compare.py`, `tools/pressure_comparison.py`, `tools/pressure_probe.py` | `tests/test_compare.py`, `tests/test_pressure_comparison.py` |
| Performance ramp time and a contender started mid-ramp | `tools/ramp_gate.py` | `tests/test_ramp_gate.py`, `tests/contention.rs` |
| Bounded stress and optional long-duration soak | `tools/pressure.py`, `tools/soak.py`, `tools/make_soak_config.py`, `tools/pressure_schedule.py` | `tests/test_local_smoke_stress.py`, `tests/test_operations.py`, `tests/test_validation_tools.py` |

## Open operational gates

Each gate below is open. It says what is not yet shown and which requirement or release gate it
blocks. Measured results are in [Native gate results](#native-gate-results-feature-001).

- **Multiple physical nodes.** Not yet verified on physical hosts:
  - useful work from two nodes
  - loss and rejoin of a node
  - checkpoint transfer between nodes

  This blocks the physical multi-host gate of the [release record](release-0.2-gates.json).
- **GPU devices.** Verified on one consumer device only, with no MPS or MIG. Other devices and
  drivers are not verified, so SC-006 and SC-017 hold for that device only. The GPU attribution
  tolerance (FR-007) stays 15 points until a second device is measured; the first device's
  largest gap was 5. Full's leaf freeze on a time-sliced device is measured in Performance
  beside a saturating user only. A zero GPU compute margin, Aggressive's GPU behavior, leaves
  the saturating user 0.3–6.5 requests a second short of half its rate alone; for feature 001
  that is a record, not a gate.

  Freshness is never inferred from aggregate utilization or from a driver `NotFound` response.
- **Memory.**
  - The kernel's preference for the marked task is shown by `oom_score` only (1343–1385 against
    the allocator's 746–800 at each run's first marked sample): no own task was killed, since
    CedeGrid gave the excess back first each time. FR-023's out-of-memory order by fault is not
    passed natively.
  - An in-share own task killed by an OOM that others caused has not happened natively either.
    Its classification as not own fault and its requeue without an attempt (FR-076) are covered
    by tests only: `a_kill_in_an_interval_where_oom_kill_rose_is_an_oom_kill`
    (`src/agent/oom.rs`), `an_oom_kill_own_work_did_not_cause_requeues_without_an_attempt` and
    `uncounted_oom_requeues_stop_at_three_times_max_attempts` (`tests/coordinator.rs`).
- **An over-share task that ignores its hint while its need pauses and returns.** A held hint's
  deadline starts again each time the need returns. So a task that ignores its hint is not
  drained while its need pauses and returns within each deadline, and nobody else is asked for
  that excess meanwhile. This stays open until the memory ladder's design settles one deadline
  per breach (FR-037).
- **Hosts.** CedeGrid has run natively on one test host only, with one consumer GPU and no MPS or
  MIG. It has never run on the shared host.
- **CPU reclaim through the protection runner.** The protected load of
  `tools/pressure_comparison.py` runs under the account that runs CedeGrid, which shares own
  work's fair share, so the runner exercises no reclaim (SC-002, SC-003, SC-012); CPU reclaim and
  Neutral's convergence are measured beside the second account instead.
- **Launch bursts without lease batches.** A node renews each running assignment's lease every
  heartbeat (2 s by default). Each renewal is a synced coordinator write, about 9 ms on the test
  host. Against a coordinator without `lease_batch/1` (FR-032), renewals share half of each
  monitor interval, so one node keeps about 117 leases renewed. Both figures are derived from a
  loop profile and the heartbeat period; no kept evidence states them. Where synced writes cost
  50–90 ms (a container, macOS) the limit is lower. With `lease_batch/1` (FR-074) the 150-task
  burst passes.
- **Storage.** A FUSE-backed filesystem without a supported directory-sync barrier is not
  qualified for durable namespace publication. The replayable profile tolerates process crashes
  only.
- **Endurance.** A long-duration soak has not been run. Bounded stress is the release
  requirement.

## Native gate results (feature 001)

These results come from one authorized Linux host, the test host, with the commands in
`specs/001-contention-modes/native-gates.md`. They hold for this host only. Each row is the
current result of its gate: the requirement it measures, the commit and date of the run, the
figures and the result. A later run of a gate replaces the earlier one; git history keeps the
earlier ones. Loads of "the other user" ran under a second unprivileged account, the second
account, which started and stopped them; CedeGrid took no action on them. Dates are UTC.

| Host role | Kernel | CPUs | RAM | GPU | Driver |
|---|---|---|---|---|---|
| test host | Linux 7.0.0 (Ubuntu 26.04), cgroup v2 with PSI, `cpu memory pids` delegated to the user manager | 20 logical (Intel Core i5-13500), 1 NUMA node | 31 GiB, 8 GiB swap | NVIDIA GeForce GTX 1060 6 GB | 580.178.04, CUDA 13.0 |

Every GPU row below ran on that GTX 1060 unless it names the RTX 2070, an NVIDIA GeForce RTX 2070
8 GB on the same driver, which replaced it by 2026-11-17.

Rows measured before `9916e59` read principal usage from a refresh that listed every thread as a
process of its own. A process's CPU counted once for the process and again for each thread, its
resident memory once per thread, and own tasks' threads, not in the managed set, as the owner's
unmanaged usage. Since `9916e59` each process counts once. The contender and SC-015 rows at
`07c2d8b` and `770651f` ran with the old count.

### Controls and pressure

| Gate | Requirement | Commit | Measured | Figures | Result |
|---|---|---|---|---|---|
| Delegated cgroup steps | FR-029 | `4d631d0`, `893c1c2` | 2026-10-26 | `cpu.weight`, `cpu.max` and `cgroup.freeze` written, read back and restored; with a foreign test-owned process in the leaf, LowerShare is refused and Cap falls back to the rootless duty cycle ("cgroup write refused"), leaving the leaf unchanged | pass |
| RAM cap | FR-011 | `4d631d0`, `893c1c2` | 2026-10-26 | `memory.high` written, read back and restored to `max`; swap is on, so the swap-off `memory.stat` check does not apply | pass |
| CPU pressure, own session | FR-072 | `4d631d0`, `893c1c2` | 2026-10-26 | status available, 10 external cgroups, external avg10 0; 40 busy loops on 20 CPUs in own session: own avg10 up to 67.7, external 0, busy 20,000 of 20,000 m, no `saturated_by_psi` in 30 samples | pass |
| CPU pressure under another account | FR-072 | `07c2d8b` | 2026-10-27 | eight busy loops of the second account on 2 CPUs: external some avg10 67.9–92.0 in all 30 samples, `saturated_by_psi` on CPU in all 30, busy 10.1–11.2% (`saturation_percent` 98) | pass |

### CPU

| Gate | Requirement | Commit | Measured | Figures | Result |
|---|---|---|---|---|---|
| Performance ramp, a contender pinned to a scope CPU (4 CPUs, 16 tasks of 250 m) | SC-004 | `1c6ca7e` | 2026-10-30 | `ramp_seconds` 2.668 (target 10 s); the second account's one-core contender served 0.51 s after it started; `foreign_actions` 0 | pass |
| Performance ramp, the contender unpinned | SC-004 | `07c2d8b` | 2026-10-27 | `ramp_seconds` 1.173; the contender reaches 0.9 core in 2.0 s, with a median of 0.92 core after 10 s and 0.9 core or more in 75% of half-second samples; `foreign_actions` 0 | pass |
| The contender under the account that runs CedeGrid | SC-002 | `770651f` | 2026-10-26 | a median of 0.70 core after 10 s pinned and 0.62 unpinned, 0.9 core in 2% and 0% of half-second samples; that account's other programs share its fair share, as SC-002 allows | as specified |
| Performance ramp on GPU compute (1 task) | SC-004 | `770651f` | 2026-10-26 | own GPU compute reaches 90% 2.6 s after submission once the deployment's 30 s GPU cooldown has passed; submitted earlier, it waits for that cooldown (22.6 s) | pass |
| The protection-profile runner on CPU, Yield First, Neutral and Performance (`tools/pressure_comparison.py`, `reserve_physical_cores = 1`, three repetitions each) | SC-005, SC-007 | `2afea97` | 2026-11-23 | matched idle throughput 0.922, 0.994 and 0.922; the protected load's p99 beside CedeGrid 11.9–14.2 ms against 11.6–19.3 ms beside the same probe started by hand; no step on own work and no drain in any case; manager peak 0.15–0.20 core and 93–98 MiB. The runner's protected load is a process of the account that runs CedeGrid, which shares own work's fair share (SC-002), so no step is due and its reclaim metrics read `inconclusive`: CPU reclaim is measured beside the second account below | pass (SC-005, SC-007) |
| No action outside own work, CPU and GPU, at the defaults and with Performance and a 512 MiB floor (protection profile) | SC-005 | `1c8a850` (CPU), `c0779d3` (GPU) | 2026-10-26 | 0 actions and 0 drains outside own allocations, protected snapshots unchanged, every protected run completed, no failed external GPU allocation, every owned GPU release confirmed, 0 OOM lines | pass |
| No action outside own work, CPU in each mode and GPU in Neutral and Performance, at the default floor (protection profile) | SC-005 | `2afea97` | 2026-11-23 | 0 actions and 0 drains outside own allocations in 1010–1046 observations per run, protected snapshots unchanged, every protected run completed, 0 OOM lines | pass |
| Return after the second account's 30 s one-core load, Yield First (4 CPUs, 16 steady tasks of 250 m) | SC-002, SC-012 | `2afea97` | 2026-11-23 | 13 tasks admitted; own work at the contended target 1 interval after the load first showed (bound 2); no drain; the target back 2.0 s and own work 3.01 s after the load stopped, so the harness's 3 s return check reads false by 0.01 s, as on 2026-11-13 | SC-002, SC-012 pass |
| The same, Neutral (14 tasks admitted) | SC-002, SC-012, FR-034 | `2afea97` | 2026-11-23 | own work at the contended target in the interval that first showed the load; no drain; the target back 2.0 s and own work 3.0 s after the load stopped | pass |
| Neutral beside the second account's four busy processes for 90 s (4 CPUs, 14 steady tasks of 250 m) | SC-003 | `7310ad2` | 2026-11-23 | own work within 15 points of its 2000 m fair share from the first interval and within half a task after 15 s; 1989 m mean over the last 30 s, never below 1896 m after the first 5 s, at most 6 tasks paused; the second account at most 2111 m; at the target 1 interval after the load showed; no drain; own work back 3.5 s after the load stopped. At `2afea97` the same run failed: single intervals in which the account list read the other account 25–63 m below the scope's reading counted that gap as a second contender and paused more own tasks each time, and once too few ran the busy processes took the rest and running work was held to what they left, 1268 m. `741b6e6` keeps running work at its equal share (1468 m mean, still swinging), `7310ad2` takes a gap within the list's own error for no principal | pass |
| Return after a 30 s one-core contender, Performance (4 CPUs) | SC-002, FR-034 | `cd077e9` | 2026-10-31 | the target and own usage back 1.0 s after the contender's last usage; no pause | pass |
| Idle fill, Performance (14 CPUs, 100 m tasks, the steady loop, no login during the run) | SC-014 | `2afea97` | 2026-11-23 | 137 tasks, all admitted after 32 s; own tasks 98.9% of capacity, 99.9% with CedeGrid's 137 m; no step | pass (97%) |
| Idle fill, Neutral | SC-014 | `2afea97` | 2026-11-23 | 123 tasks, all admitted after 25 min; own tasks 93.6% of capacity, 94.4% with CedeGrid's 123 m; no step | pass (94%) |
| Idle fill, Yield First | SC-014 | `2afea97` | 2026-11-23 | 110 tasks, the last admitted after 59 min; own tasks 83.5% of capacity, 84.3% with CedeGrid's 110 m; no step | pass (84%) |
| Idle fill, Yield First, with a login from each account every 60 s through the warm-up and the window | SC-014, FR-034 | `743312b` | 2026-11-12 | 73 login rounds, none failed, longest gap 62 s. 111 tasks, the last admitted after 62 min; own tasks 84.4% of capacity, 85.1% with CedeGrid's 103 m; `charge_shortfall` 533 m. One login burst read 1363 m external for one interval, 6.8 s before the window: all 111 tasks were capped at 93 m, and the caps were relaxed in steps and gone 19 s into the window. No pause; the later logins read 260–290 m and caused no step | pass (84%) |
| Idle fill, Performance, 4 CPUs, 100 m tasks | SC-014 | `9916e59` | 2026-10-29 | 36 tasks, own tasks 96.6% of capacity, 97.1% with CedeGrid's 19 m, no step | pass |
| Own CPU against the tasks' CPU, in the three 14-CPU idle-fill runs | FR-073 | `743312b` | 2026-11-03 | tasks' CPU from `/proc` 13568 m, 13133 m and 11696 m; the decisions' own-CPU bound 13575–13812 m, 13130–13358 m and 11669–11872 m; the tasks are 244 m, 225 m and 176 m below the upper bound | pass |
| Own-CPU clock tests | FR-073 | `770651f` | 2026-10-26 | 44 telemetry tests pass natively, including the gated process-clock tests (the kept log names two; the count of 3 is not confirmed) | pass |
| External estimate at idle, at p95 at most 1% of capacity, 4 CPUs, Tracked and Full | FR-073 | `64999b1` | 2026-11-02 | 30 m in Tracked and 33 m in Full, 0.75% and 0.82% of capacity (medians 23 m and 24 m); CedeGrid's own 9–10 m; 120 decisions each, every measurement known | pass (1%) |
| The same, 14 CPUs | FR-073 | `9916e59` | 2026-10-29 | Tracked 99 m (0.71%), Full 95 m (0.68%); CedeGrid 8–9 m at the median | pass (1%) |
| Beside a steady external user, each mode (4 CPUs, 250 m steady tasks, a 60 m user of the account that runs CedeGrid, 300 s windows) | SC-015 | `2afea97` | 2026-11-23 | own work 3923 m in Performance, 3543 m in Neutral and 3288 m in Yield First: 1.017, 0.947 and 0.974 of capacity less the user and the margin (target 0.90); no step change and no pause | pass |
| Beside a steady external user, Yield First (4 CPUs, 250 m steady tasks, a 150 s window, the second account's steady light load at 101 m median) | SC-015 | `44f8257` | 2026-11-13 | 12 tasks, the last admitted 373.9 s after submission; own work 3006 m, 91.2% of capacity less the second account's 103 m and the margin (target 90%) | pass |
| Yield First's cooldown in the same run: a one-core burst of 1.5 s on the owner's account every 60 s, and the second account's load raised to about 400 m 90 s into the window | FR-034 | `44f8257` | 2026-11-13 | the bursts read 950–1060 m; five of them, once tasks were admitted, left own work outside its target for one or two decisions each, with a cap for the burst's length and no pause; none restarted the cooldown, and CPU and RAM admission stayed allowed through every burst; the only closed stretch before the raise was the agent's start cooldown; the second account's rise read 407 m 0.56 s after it began, and in that decision the cooldown restarted (closed for 30.5 s) and own work's target fell from about 3110 m to 2897 m, with own work's caps lowered in the same decision | pass |
| No drain when CPU is the only contended resource | SC-007 | `9916e59` | 2026-10-29 | in the idle-fill, SC-015 and return runs at this commit, every drain was the harness's own cancel after its measurement window | pass |
| Loop cadence with 129 tasks (the 14-CPU Performance idle-fill run) | FR-080 | `9916e59` | 2026-10-29 | observation interval p50 498 ms, p95 533 ms, maximum 609 ms; CedeGrid 104 m (0.74% of capacity); agent `loop_cost` per minute: sample 3.6 s, slots 1.08 s, policy 0.18 s, heartbeat 0.15 s | pass |
| CedeGrid's own cost at 117 tasks, in a Linux container (6 CPUs, 117 light tasks, release build with fat LTO, 60 s) | SC-014 | `9916e59` | 2026-10-29 | the agent 74 m and CedeGrid about 109 m in all, 0.78% of 14 CPUs. The agent's sampling stage took 30.2 ms per second against 55.7 ms at `abbcd63`, measured back to back: own tasks are re-verified through the pidfd held since their first check and their counters read from `/proc` directly (from 5.7 to 0.4 ms per interval), and principals come from one `/proc/<pid>/stat` read per process (from 10.9 to 2.9 ms per interval). The rest of the stage is reading each task's clock and anonymous memory (about 7 ms per interval) | pass (1%) |
| CedeGrid's own cost inside a task, by the process's CPU time (`python/tests/test_own_cost.py`, `npm/tests/own-cost.test.ts`) on the development host | SC-014 | `6d1e871` | 2026-11-13 | a drain check, which also checks the target file's identity, costs 3.5 µs in the Python SDK and 4.5–5.4 µs in the TypeScript one; reading and parsing a changed target file costs 36 µs and 42–49 µs; at 20 checks a second, the matched probe's rate, that is 0.007% and 0.009–0.011% of one core (TypeScript ranges over the runs of `6d1e871` and later); both tests fail at 1% | pass |
| Whole-task holds, F2's shape: 8 tasks submitted into contention beside a saturating other user on two CPUs, Neutral, Tracked, 3 runs, and the same work started by hand, 3 runs | FR-089, SC-020 | `ccc3cd3` | 2026-11-23 | own 12180, 12140 and 12186 units/s (the former cap 10559–11573); own work within 2% of its target or above it in 108, 106 and 108 of 110 intervals (bound 95%); the other user 5928, 5950 and 6072 req/s (the former cap 5884–6018), and 5129, 4893 and 4922 beside the same work by hand, which ran at 14800–15400 units/s | pass |
| The same, Full | FR-089, SC-020 | `daaa670` | 2026-11-17 | own 13350, 13846 and 13216 units/s; the other user 5681, 5257 and 5721 req/s; own work never more than 2% below its target | pass |
| The same with one own task of three processes, larger than the excess, Tracked | FR-089 | `115210f` | 2026-11-17 | no step: own 15448 units/s and the other user 4819 req/s, as on plain Linux | known gap |

### Own throughput beside another user

Own throughput is with CedeGrid against the same probe without it. These runs use the
`own-efficiency` profile: every default but the mode, the coordinator and the harness on CPUs
outside the scope, and the agent on the scope's CPUs. For Performance, only loss beyond its 2%
margin and the agent's measured CPU counts.

| Gate | Requirement | Commit | Measured | Figures | Result |
|---|---|---|---|---|---|
| Idle, 2 CPUs, the half-core probe checking for a drain every 50 ms | FR-020, FR-021, FR-022 | `1c6ca7e` | 2026-10-30 | Performance 0.995 (0.995, 0.995, 0.996), Neutral 0.999, Yield First 0.995; the agent 9 m (0.43% of the scope), so no Performance loss counts | pass |
| Two own GPU probes beside a saturating other user, Performance (RTX 2070), 6 runs, 3 with the windows without CedeGrid first and 3 with the managed ones first | FR-021, FR-022, SC-018, SC-019 | `ccc3cd3` | 2026-11-23 | no GPU compute step; own work 1524 units/s with CedeGrid against 1530 without (0.996, within the spread of 34); the other user 803.7 against 806.2 req/s (0.997, spread 18), its p99 1.39 ms both ways. Each order alone reads 0.984–0.990 or 1.002–1.010: the device runs faster in the first window after the other user's alone window | pass |
| A light other user on the probe's core (100 requests a second) | FR-020, FR-021, FR-022 | `1c6ca7e` | 2026-10-30 | no step in any mode; own throughput 0.998 in Performance, 1.010 in Neutral, 0.998 in Yield First; the other user's p99 0.68 ms alone and 0.66–0.69 ms beside own work, with or without CedeGrid; the agent 8 m | pass |
| A saturating other user on the probe's core, Performance, 3 runs, with and without CedeGrid in turn | FR-022, SC-018, SC-019 | `ccc3cd3` | 2026-11-23 | glibc's per-thread allocator cache off in both probes; no window refused, no CPU step. Own work 2490, 2493 and 2570 units/s with CedeGrid against 2573, 2588 and 2587 without (0.975, within the spread of 80); the other user 1772, 1772 and 1777 req/s against 1775, 1774 and 1768 (1.001), its p99 0.84–0.875 ms against 0.84 ms. In the last managed window of two runs own work (−7%) and the other user (−1.4%) lost CPU together while CedeGrid took no step and its agent stayed at 6 m: another process ran on that core, with the login screen's session live | pass |
| The same, the login screen running | FR-022, SC-018, SC-019 | `d8053d6` | 2026-11-26 | no window refused, no CPU step, CedeGrid's agent 25–26 m. Own work 2621, 2617 and 2581 units/s with CedeGrid against 2613, 2630 and 2633 without (0.993 overall; the CPU given to the probe 0.996–1.008 of without); the other user 1797–1816 req/s with against 1788–1805 without, its p99 0.655–0.671 ms against 0.650–0.655 ms. The third run's last managed window read 3.6% fewer units for the same CPU, which CedeGrid did not cause | pass |
| The same, Neutral | FR-021 | `ffa441f` | 2026-11-17 | the same setup: 0.992 and 1.001; no window refused; no CPU step (at `10b784f`: 1.009 and 0.998) | pass |
| The same, Neutral, the allocator's per-thread cache at 0 and at its default 7 (control) | FR-021 | `4f6830d` | 2026-11-17 | at 0: 1.002, no window refused; at 7: 0.995, both unmanaged windows refused (even/odd 1.012–1.013), as in every gate run at the default, managed and unmanaged alike. The cache sets the probe's even/odd unit cost, so the gate runs both probes with it off | control |
| The same, Yield First | FR-020 | `1c6ca7e` | 2026-10-30 | caps, hints and pauses; own throughput 0.174 | as specified |
| A fixed allocation against CedeGrid in Performance: 4 CPUs, the other user saturating two of them 30 s on and 30 s off for 300 s | FR-022 | `1c6ca7e` | 2026-10-30 | own work with CedeGrid 1.24 times that of the probes pinned with taskset to the other two CPUs; the other user's p50 while on 0.325 ms beside the fixed allocation and 0.347 ms beside CedeGrid, p99 0.356 ms and 3.33 ms; 188 CPU step changes in 300 s; the agent 9 m | own work pass; the other user's p99 is the cost |

In the fixed-allocation run the other user's median stays within 0.02 ms, but their p99 grows
while capped own tasks share their CPUs: rootless (Tracked) caps are duty cycles that stop and
resume own work within each period. The loss rule protects the other user's demand and fair
share, not their tail latency. Keeping own threads off a contended CPU, by affinity or
`cpu.weight` before a duty cycle, is not part of this result.

### Launch and stop

| Gate | Requirement | Commit | Measured | Figures | Result |
|---|---|---|---|---|---|
| 150 tasks at once, an operator drain, then TERM, at the test's request budget of 1 MiB/s | FR-074, FR-080 | `10b784f` | 2026-11-17 | 150 of 150 ran. Longest gap between observations 548 ms (bound 1 s). None running 1619 ms after the drain began, all released by 4276 ms; 150 of 150 recorded Draining. Longest supervisor journal wait 292 ms, no `journal_busy` event. No lease expired, no supervisor error | pass |
| The same at the default 10 MiB/s | FR-074, FR-080 | `10b784f` | 2026-11-17 | 150 of 150 ran. Longest gap 552 ms. None running 1620 ms after the drain began, all released by 4274 ms; 150 of 150 recorded Draining. Longest supervisor journal wait 288 ms. No `coordinator_disconnected` event (the run directories were kept to read one). No lease expired, no supervisor error | pass |
| Descriptors in a 150-task burst | FR-077 | `fc5e330` | 2026-10-30 | the agent's soft descriptor limit raised to 524288, 1079 open at the peak; all 150 ran, no agent exit, no lease expired, no refusal and no supervisor error | pass |

A supervisor writes a drain's notice and signals before its Draining record. A run whose
Draining record has not landed reads running until its Released, so the test reports the time
until no run reads running and the time until every run reads Released apart.

### Families and supervision

| Gate | Requirement | Commit | Measured | Figures | Result |
|---|---|---|---|---|---|
| A multiprocessing stand-in, Tracked: a leader filling 1 GiB, then 4 forked workers reading it and spinning for 120 s, 4 CPUs, Performance | FR-083, FR-085, FR-086 | `5c49ee2` | 2026-10-31 | a family of 5, nothing outside it; own memory 1035 MiB against the buffer plus the workers' private pages, 1029 MiB; beside the saturating user own CPU 1914 m against a target of 1849 m, and 17 of 18 stopped samples with all 5 members stopped; the agent 22 m idle and 21 m beside the load (0.56% and 0.53% of the scope) | pass |
| The same in Full | FR-083, FR-085, FR-086 | `cd077e9` | 2026-10-31 | a family of 5 in every decision (`family_members`), nothing outside it, no `cap_at_minimum_duty`, every member at the launch baseline `oom_score_adj` 0; own memory 1035 MiB against 1029 MiB; beside the other user saturating the 4 CPUs own CPU 1685 m against a target of 1671 m, the leader idle in its join; the agent 12 m | pass |
| A data loader with 4 forked workers (`DataLoader(num_workers=4)`) over a synthetic dataset, the same way | FR-083, FR-085, FR-086 | `cd077e9` | 2026-10-31 | a family of 5, nothing outside it; own CPU beside the load 1954 m against 1917 m (Tracked) and 1901 m against 1887 m (Full); own memory 303 MiB (anonymous and shared PSS) against 606 MiB of total PSS with the library pages. In Tracked, 8 of the 10 samples that caught a stop had all 5 members stopped at once, and every stop was followed by all 5 running. The agent 35 m in Tracked (0.9%), 11–12 m in Full | pass |
| Leftovers: the leader exits after 5 s while its 4 workers run on | FR-087 | `cd077e9` | 2026-10-31 | Tracked and Full, Guaranteed and Opportunistic: `members_ended` 4, the release confirmed 7–8 ms after the leader's exit, no member, zombie or leaf left | pass |
| Supervisor loss in Tracked: a leader and 2 CPU workers held in an off phase by a Yield First cap beside a light load of the test's own account, the run's supervisor killed while all 3 were stopped | FR-088 | `cd077e9` | 2026-10-31 | Guaranteed: no SIGHUP; the leader running at once (its parent-death signal is SIGCONT), every member running 0.45 s after the kill, the output complete; `family_recovered` continued 3. Opportunistic: every member gone 0.45 s after the kill, none left stopped; `family_recovered` ended 2, already gone 1 (the leader, by its parent-death signal) | pass |

### GPU

The light other GPU user runs 200 small multiplies a second. In the two-probe runs each own
probe is its own job with 512 MiB, submitted 40 s before each managed window; a window counts
when both probes ran together inside the other user's load. The other user's bound is the
smaller of its rate without CedeGrid and half its rate alone, less 3% (SC-017).

| Gate | Requirement | Commit | Measured | Figures | Result |
|---|---|---|---|---|---|
| GPU work on an occupied device | SC-006 | `893c1c2` (Performance), `770651f` (Neutral) | 2026-10-26 | the owned-context test passes; a fresh external GPU context takes 74 MiB, so the 512 MiB minimum stays. Performance: 100 of 100 GPU tasks complete beside an idle external context, admission open, no GPU step, unattributed device memory 203 MiB. Neutral: 100 of 100 beside an idle external context and 50 of 50 without it, admission open, no GPU step | pass |
| GPU pause, duty cycle and per-process attribution | FR-011, FR-007 | `893c1c2` | 2026-10-26 | paused: 0 completions, VRAM unchanged; a 50% duty cycle at 500 ms gives 0.50 of baseline, longest gap 258 ms, median time between kernel completions 4.4 ms; summed per-process SM differs from device utilization by at most 2, 2 and 5 points with 1, 2 and 4 processes | pass |
| The protection-profile runner on GPU, Neutral and Performance | SC-005, FR-021 | `2afea97` | 2026-11-23 | matched idle throughput 0.997 in Neutral and 0.999 in Performance, so a new job's first interval no longer halves Neutral (0.722 at `770651f`); the protected load's p99 beside CedeGrid 0.91–0.95 ms against 0.91–0.94 ms by hand; no step and no drain. The protected load is the same account's, as on CPU, so GPU reclaim is not exercised | pass |
| Idle device, 3 CPUs (`own-efficiency`) | FR-021, FR-022 | `1c6ca7e` | 2026-10-30 | own throughput Performance 1.002, Neutral 1.000; the agent 16.5–17.1 m (0.55–0.57%) in the idle cases | pass |
| Yield First on an idle device, three comparisons with a 180 s readiness wait | FR-027 | `6e3fb89` | 2026-11-13 | all 18 managed probes were admitted and finished, 37.3–38.8 s after their submission; while the owner's own unmanaged probe was busy, GPU admission read open in every sample | pass |
| Yield First while the second account holds an idle context on the device | FR-027 | `44f8257` | 2026-11-13 | all 15 cases completed; GPU compute admission was open in every sample, also while the owner's unmanaged probe was busy; the managed probes were ready 2.1 to 9.2 s after their start, the longer waits being the GPU memory cooldown (the readiness times are not in the kept evidence) | pass |
| Yield First while the second account computes | FR-027 | `44f8257` | 2026-11-13 | GPU compute and memory admission held on `gpu_yield_first_needs_quiet_device` from the start, and the managed probe was not admitted within 60 s | pass (held) |
| One own probe beside the light user, Performance | SC-017 | `36bfe68` | 2026-11-01 | the probe alone 1572 units/s; without CedeGrid 1319 and 1303 (0.834 of alone); with it 1306 and 1298 (0.831 and 0.826 against a bound of 0.793 at the target 823); the old ratio 0.993; no GPU compute step. The light user ran 200 requests a second; p50 0.77 ms with and without CedeGrid, p99 0.88–0.89 ms without and 1.08–1.10 ms with | pass |
| One own probe beside the saturating user, Performance | SC-017 | `36bfe68` | 2026-11-01 | the probe alone 1560; without 736 and 731 (0.470); with 736 and 731 (0.472 and 0.469 against 0.44); the old ratio 1.000; no step. The other user 1555 requests a second alone, 749–755 without, 775 and 767 with (bound 729); p50 1.36–1.37 ms and p99 1.37–1.38 ms with and without | pass |
| One own probe beside the light user, Neutral | SC-017 | `36bfe68` | 2026-11-01 | the probe alone 1552; without 1304 and 1295 (0.837); with 1298 and 1290 (0.836 and 0.831 against 0.762 at the target 792); the old ratio 0.996; no step. The light user 200 requests a second; p50 0.77–0.78 ms, p99 0.88–0.89 ms without and 0.94–0.98 ms with | pass |
| One own probe beside the saturating user, Neutral | SC-017 | `36bfe68` | 2026-11-01 | the probe alone 1557; without 736 and 731 (0.471); with 731 and 731 (0.469 and 0.469 against 0.441); the old ratio 0.997; no step. The other user 1552 requests a second alone, 749–754 without, 761 and 838 with (bound 729); p50 1.37 ms and p99 1.37–1.38 ms with and without | pass |
| Two own probes beside the saturating user, Performance, Tracked | SC-017 | `a0a7bea` | 2026-11-13 | the pair alone 1496 units/s; without CedeGrid 0.660 of it, the other user 512 requests/s of its 1571 alone. With it: own work 0.486 and 0.475 (bound 0.45); the other user 785.1 and 797.0 (½ × alone × 0.97 = 761.8). Both windows ran both probes together (overlap 39.8 s, m = 2 in 78 decisions of 80 each); no pause; the duty held 0.734 and 0.718; the probes' off phases overlapped 0.998 and 0.997. Both probes counted, and the first duty sent, in each window's first decision (1.1 s and 1.3 s in) | pass |
| The same in Full, the off phase being the leaf freeze | SC-017 | `a0a7bea` | 2026-11-13 | the pair alone 1479 units/s; without CedeGrid 0.664, the other user 509 of its 1555. Own work 0.480 and 0.477; the other user 792.5 and 794.2 (bound 754.2); m = 2 in 78 and 79 decisions; frozen 0.28 of the time in each window; both probes counted and the first duty sent at 1.2 s and 1.0 s | pass |
| Two own probes beside the saturating user, Neutral, Tracked | SC-017 | `a0a7bea` | 2026-11-13 | the pair alone 1480 units/s; without CedeGrid 0.663, the other user 509 of its 1554. Own work 0.447 and 0.447 (bound 0.42); the other user 840.0 and 840.4 (bound 753.4); m = 2 in 79 and 78 decisions; the duty held 0.672 and 0.673; the first duty at 1.0 s and 1.2 s | pass |
| E9: the same with whole-task holds, the pause bound at 60 s, 3 runs | SC-020, SC-017 | `ccc3cd3` | 2026-11-23 | the pair alone 2395–2412 units/s; without CedeGrid 0.633–0.656 of it, the other user 801–834 req/s. In each managed window one probe ran and the other stayed paused until after it: own work 0.463 of the pair alone in the first window and 0.514–0.515 in the second (bound 0.42), the other user 1180–1191 and 1123–1125 req/s (bound 753.4). The first run's second managed window outlasted the other user's load and is left out | pass |
| The same, 3 runs | SC-020, SC-017 | `eb3762c` | 2026-11-26 | the pair alone 2393–2403 units/s; without CedeGrid 0.640–0.642 of it, the other user 798–830 req/s. In the first managed window both probes started and one stayed paused for 99.1% of it; in the second the second probe's admission was held until after it. Own work 0.471–0.474 of the pair alone in the first window and 0.470–0.474 in the second (bound 0.42), the other user 1172–1178 req/s (bound 753.4) | pass |
| The same, 3 runs | SC-020, SC-017 | `59bffa4` | 2026-11-26 | the pair alone 2393–2405 units/s; without CedeGrid 0.641–0.642 of it, the other user 800–827 req/s. In both managed windows one probe ran and the other stayed paused for 98.8–99.1% of the window. Own work 0.473–0.474 of the pair alone in the first window and 0.472 in the second (bound 0.42), the other user 1173–1182 req/s (bound 753.4) | pass |
| Two own probes beside the light user, Performance | SC-017 | `f81a7c0` | 2026-11-01 | the pair alone 1474; without 0.864, the light user 200 requests a second, p99 2.73 ms. With it: own work 0.864 and 0.863 (bound 0.791), never capped (no principal slice-bound in any decision); the light user 200 and 200, p99 2.728 and 2.730 ms (bound 3.005) | pass |
| A zero GPU compute margin (Aggressive's GPU behavior), two own probes beside the saturating user | SC-017 | `23e386e` | 2026-11-01 | the pair alone 1497 units/s; without CedeGrid 0.658 of it, the other user 511 (0.33 of its 1569 alone). With it: own work 0.498 and 0.493 (bound 0.47); the other user 760.7 and 754.5 (½ × alone × 0.97 = 761.0); the duty held 0.754 in both windows | own work passes; the other user falls short by 0.3 and 6.5 requests a second (0.485 and 0.481 of alone); a record, not a feature 001 gate |
| Full, a process of the test's own account joins a probe's frozen leaf | FR-001 | `a0a7bea` | 2026-11-13 | the leaf read frozen at the join and thawed 49.8 ms later and stayed thawed; `cpu.max` stayed `max 100000`; the process kept nice 0, saw no signal, and its largest gap was 35.7 ms | pass |
| Full, the same join, and the probe's task cancelled 19.5 ms after it | FR-001 | `a0a7bea` | 2026-11-13 | the probe was gone 1.52 s after the join. 3 s later the leaf held only the joined process, with `cgroup.freeze` 0 and `frozen` 0; the process was running (`S`) and `cpu.max` read `max 100000`. The leaf, kept by that process, went with the run's scope | pass |
| A GPU job whose three loader threads want more CPU than its fair share, beside a saturating other user on its two CPUs | FR-022 | `1c6ca7e` | 2026-10-30 | Tracked: units 1.01 and CPU 1.00 of the job without CedeGrid, GPU 69% against 70%, with caps. Full: units 0.95, CPU 0.93, GPU 69% against 71%, with a lower share. In neither does GPU throughput fall more than the CPU share explains | as specified |
| First-come floor: two own probes listed first, then a saturating other user, Yield First | FR-090, SC-020 | `164f0f9` (its runtime code) | 2026-11-17 | the floor applied in every interval beside the user; one probe paused and the other kept running at 0.60 of a probe alone (1435 against 2391 units/s); the other user 1590 req/s | pass |
| The same, 3 runs | FR-090, SC-020 | `ccc3cd3` | 2026-11-23 | not measured: the login screen's `gnome-shell`, a 45 MiB graphics context of the display manager's greeter account (a dynamic account above `uid_min`), was listed on the device before own work in every run, so the floor read `own_later`, as FR-090 has it, and both probes paused beside the user | open |
| The same, the login screen running, 4 runs | FR-090, FR-059, SC-020 | `d8053d6` | 2026-11-26 | the login screen's greeter account is above `uid_max`, so it is background. The floor applied from the user's first listing, and from about 2 s later one probe stayed paused in every interval of the window; never both. Own work's share read 500 thousandths, the other user 1188–1192 req/s. About 30 s after the pause, past the window, both probes ran for 1 s once. The first run after the host restarted is left out: its probes were listed 35.5 s after they started, probably from a cold cache, and the user only as the window ended | pass |
| The same, 3 runs | FR-090, FR-089, SC-020 | `eb3762c` | 2026-11-26 | as at `d8053d6`: the floor applied, one probe paused in every interval of the window after the first 1.5–2 s, never both; own work 500 thousandths, the other user 1186–1191 req/s. The paused task now stays counted in the time-slice rule while it is paused (T633). About 30 s after the pause, past the window, both probes ran for 1 s once before the other one was paused | pass |
| The same, 3 runs | FR-090, FR-089, SC-002, SC-020 | `59bffa4` | 2026-11-26 | the host reads GPU activity of unknown amount beside the user, so the pause answers it. One probe stayed paused in every interval from the user's arrival until its load ended 60 s later, and resumed within 0.5 s of that end; the 1 s release seen at `eb3762c` is gone (T634). Own work 500 thousandths, the other user 1199–1201 req/s | pass |
| The same with the other user first, Neutral | FR-090 | `164f0f9` (its runtime code) | 2026-11-17 | own work arrived later, so no floor (`own_later`); no probe paused beside the user | pass |
| GPU admission beside a quiet external context, with per-process samples readable every other interval | FR-021, FR-028 | `164f0f9` (its runtime code) | 2026-11-17 | admission open from 9.3 s on, steady; before `a361ac4` it alternated between open and held every interval and nothing was placed | pass |

### Memory

The test deployment's floors are 16 GiB of RAM and 4096 MiB of GPU memory. The GPU memory
`noise_tolerance` withholds nothing: it is a growth threshold and a reported field, pinned by
`an_idle_device_withholds_no_noise_tolerance_from_gpu_memory` (`tests/policy.rs`).

| Gate | Requirement | Commit | Measured | Figures | Result |
|---|---|---|---|---|---|
| Idle GPU memory fill: capacity 6144 MiB less the 4096 MiB floor and 285 MiB of others' use, 1763 MiB; 1354 MiB less Yield First's margin | SC-014 | `6e3fb89` | 2026-11-13 | what CedeGrid offered before the last task matched the target to the MiB in both modes; with tasks that hold their request, own GPU memory 1756 MiB (99.6%) in Performance and 1346 MiB (99.4%) in Yield First | pass |
| Idle RAM fill: capacity less the 16 GiB floor, others' use and their peak | SC-014 | `6e3fb89` | 2026-11-13 | Performance: own RAM 11540 MiB of 11569 (99.7%), with 264 MiB of others' peak kept back. Yield First: 8831 MiB of 8859 (99.7%), less its 2976 MiB margin. Own RAM was constant over each 60 s window | pass |
| RAM reclaim: after a Performance fill the second account grows by 4 GiB in about 1.1 s | SC-012 | `9c01943` | 2026-11-02 | from the breach to the floor restored: 4.43 s with plain tasks (bound 5.5 s), 5.99 s with hint-ready tasks (bound 10.5 s), 1.04 s with Guaranteed hint-ready tasks (bound 15.5 s). The second account got all its memory each time | pass |
| A floor breach the second account causes, growing by 10 GiB, Performance and Yield First | FR-023 | `9c01943` | 2026-11-02 | Performance: own RAM fell from 12764 MiB to 6172 MiB in 2.3 s and stopped at its fair share of about 6370 MiB, with the floor breached until the second account released 90 s later. Yield First: from 9912 MiB to 760 MiB in 3.2 s and then 0; free memory stayed 1318 MiB above the floor | pass |
| The same, Neutral | FR-023, FR-037 | `10b784f` | 2026-11-17 | own RAM fell from 12828 MiB to 2396 MiB in 3.3 s, every task freeing on its hint, and the floor was restored 2.86 s after the breach; no own task was drained, and the 13 tasks got the save-progress signal at 0.4–2.9 s. No OOM kill | pass |
| GPU memory reclaim, Neutral, RTX 2070: own opportunistic tasks hold 3300 MiB, then the second account allocates 2 GiB past the floor in 5 ms | SC-012 | `7310ad2` | 2026-11-23 | hint-ready tasks: the breach seen and every task sent its GPU memory target at +0.11 s; the test task frees only RAM on a hint, so at the 5 s deadline own work was drained (+5.11 s) and its memory was free by +5.4 to +6.1 s, bound 10.5 s; the floor marked restored at +11 s. Plain tasks: the breach seen and four tasks drained at +0.07 s, TERM at the 3 s drain timeout, the memory free at +3.7 s, bound 5.5 s; they were requeued and ran again after the second account let go | pass |
| The out-of-memory order without an OOM (a 3 GiB capacity) | FR-023 | `9c01943` | 2026-11-02 | the second account's 1.5 GiB took the fair share from 1139 MiB to 558 MiB. Only the task launched last went to `oom_score_adj` 1000; the in-share task kept its launch value 0. When the second account released 3 s later, the share was back at 1038 MiB, and the same process went back to 0 before any drain. With `ram.prefer_own_oom_victim` every own task was at 1000 from launch | pass |
| An own task past its leaf's `memory.max` (Full, 256 MiB) | FR-076 | `9c01943` | 2026-11-02 | with host swap, the kernel swapped the excess, and the task ran at 262 MiB resident to its end. With `memory.swap.max = 0` on the test's own delegated root it was killed three times in its leaf (host `oom_kill` +3). Each kill was recorded as `oom_kill` with `own_fault`, the fair share being unknown before its first memory reading, and counted as a failure. After three attempts the task stood at `needs_reconciliation`. No leaf was left | pass |
| A host-wide OOM the second account causes, beside six 1 GiB in-share tasks and one 3 GiB over-share task, all reading signals (Performance, Guaranteed), 3 runs, and the same seven processes started by hand, 3 runs | FR-023, FR-075, SC-018, SC-019 | `ccc3cd3` | 2026-11-23 | with CedeGrid no own task was hinted, drained or sent TERM, every one got the save-progress signal, and all seven survived; the kernel's one kill each time was the second account's allocator (21–23 GB resident). Without CedeGrid the kernel killed the same allocator each time | pass |
| Host-wide OOMs the second account causes, beside six in-share tasks and one over-share task, with SDK tasks and with no SDK task | FR-023, FR-075 | `9c01943` | 2026-11-02 | in each of three runs at this commit the kernel took one process, the second account's allocator (24–28 GB resident), and no own task; CedeGrid gave the excess back 7–9 s before each OOM. With SDK tasks, all seven got the save-progress signal at the breach, while own memory was within its share, and the task over share was marked and freed on its hint. With no SDK task, the over-share task, marked at `oom_score` 1385 against the allocator's 756, was drained 2.4 s later and started again after the OOM. The second account's processes kept `oom_score_adj` 0 | in-share work pass; no own task was killed, so the kernel's preference and the requeue after a kill were not exercised |

### Own-work ratios in the protection runs

The CPU and GPU reclaim and SC-005 runs use the protection profile of
`tools/pressure_comparison.py`: a 2-CPU scope with `cpu.reserve_physical_cores = 1` (the default
is 0), built to test reclaim and protection, not own-work efficiency. Their own-work ratios,
0.93–0.94 of the same probe without CedeGrid while idle and 0.70–0.80 under contention, come
from that setup:

- **Idle.** No CPU `managed_idle` case stepped (`yielded: false` in all 15). The managed probe
  asked `draining()` before every unit, and the SDK then re-read and parsed the target file on
  each call; the unmanaged probe asked nothing. A per-unit check of that cost ran a half-core
  pbkdf2 loop at 0.893 of the same loop without it. The launch nice of 10 and the agent sharing
  the scope's two cores may add to the loss.
- **Under contention.** The reserve, not contention, set the budget. The decisions show
  `capacity` 2000, `reserve` 1000, `external` 594 and `target_share` 406 against own usage of
  424–524 m, so own work was capped while about 880 m stood idle. With the defaults, Neutral's
  5% margin leaves a budget of about 1306 m, and the case would not step.
- The probe and the protected load run on different physical cores, so the protected load's
  p99 without CedeGrid is not same-core contention either.

From `1c6ca7e` on, the SDKs re-read the target file only when its stat identity changes, both
probes check for a drain every 50 ms (the unmanaged one through a no-op context), Neutral and
Performance tasks launch at nice 0, and the `own-efficiency` profile keeps every default, with
the coordinator and the harness outside the probe's scope and the placement in the report. The
own-throughput rows above use that profile.

## Native gate results (feature 005)

System mode's host runs (`specs/005-system-mode/tasks.md`, T057 to T060) ran on the same test
host as feature 001, with the packages installed by the user: 0.2.0~sys005.2 (built at `3169bb3`)
for the N4 A placement and the first logout check, and 0.2.0~sys005.6 (built at `196394a`) after
that. The coordinator and the harness ran from a build of `51a0caf`. Own work ran as the first
account; the second account ran its own load and, where named, its own units. CedeGrid took no
action on the second account's processes. Each own task was a CPU-bound loop counting fixed
units. "Plain Linux" is the same own work started without CedeGrid, each process in a session of
its own. Dates are UTC.

| Run | Requirement | Commit | Date | Result | Verdict |
|---|---|---|---|---|---|
| F1: one own process against the second account's saturating thread on the same core; plain Linux, System mode under N4 A (unit in the account's user slice) and N4 B (unit in `cedegrid.slice`), 60 s windows, Performance | SC-011 | `3169bb3`, `196394a` | 2026-11-17 | own work 495–497 m plain (6 runs), 492–493 m N4 A (3), 498 m N4 B (3); the second account 1574.5–1583.5 req/s plain, 1588.8–1589.9 N4 A, 1572.2–1572.7 N4 B, p99 3.32 ms in every run | pass: own work no more than plain and the second account no less, within the spread |
| F2: eight own tasks wanting four CPUs against the second account's two saturating threads tied to two of them; the same arms, plus Tracked (CedeGrid without System mode) as the control | SC-011 | `3169bb3`, `196394a`, `51a0caf` | 2026-11-17 | plain: own 2396–2490 m, the second account 4635.1–4918.3 req/s; System mode N4 A: own 2122–2154 m, 5583.0–5655.2 req/s; N4 B: own 2131–2229 m, 5347.6–5638.2 req/s; Tracked: own 2191–2248 m, 5266.5–5474.9 req/s; p99 at or below 3.33 ms in every arm | pass. In the CedeGrid arms, own work was submitted while the second account saturated, so Performance's admission held part of it (four tasks admitted, three running in the window, as in Tracked): 001's F2c shape, not a placement cost |
| The last logout with the second account's ordinary unit in its user slice (N4 A) and a job holding a POSIX shared memory segment; logind's `RemoveIPC=yes` and `KillUserProcesses=no` left at the host's defaults | T057, R18 | `196394a` | 2026-11-17 | after the account's last session closed, `user@<uid>.service` stopped and `/run/user/<uid>` was removed; both units kept their main process and start time, and the job kept running and kept its mapping; about 10 s after the logout, logind removed the segment's name, and the job could no longer open it by name | recorded: units survive the last logout; a job that reopens POSIX shared memory by name loses it under `RemoveIPC=yes` |
| The idle executor after the last logout | T057, R18 | — | 2026-11-17 | not applicable in this version: the idle unit runs a holder until follow-up SYS-3 | deferred |
| Idle cost, 300 s: the broker and both accounts' units, each agent connected to a coordinator, no work, monitor interval 500 ms | SC-012, T059 | `196394a` | 2026-11-17 | broker 0.03% of one CPU, 7.7 MiB resident; each ordinary unit (agent) 2.77–2.80% of one CPU, 37–39 MiB; each idle unit (holder) 0.00%, 5 MiB | broker: pass. The two agents together, 56 m, are 0.28% of the host's 20 CPUs, inside SC-014's 1% bound, so T067 has nothing to fix |
| Busy cost, the F1 and F2 windows above | T059 | `196394a` | 2026-11-17 | broker 0.00–0.03% of one CPU, 7.1–7.2 MiB; own agent cgroup 2.2–2.7% of one CPU, 38–40 MiB | broker: pass |
| Item 054's OOM shape with own work in share: 6 × 1 GiB and 1 × 3 GiB own tasks in Performance in the account's unit, and the second account's allocator growing until the kernel acts; `systemd-oomd` left as the host has it | SC-006, FR-024 | `196394a` | 2026-11-17 | in 3 of 3 runs the broker lowered the own tasks' scores (to −26 and −78) while the second account was over its share; the kernel's one kill was the allocator at 23.1–27.7 s; every own task survived. The same shape without CedeGrid: the kernel killed the allocator at 21.8–23.5 s, every own task survived. `systemd-oomd` acted in no run | pass |
| The same with own work over its share: 20 × 1 GiB own tasks in Neutral, the agent's RAM floor at 1 GiB | SC-007, FR-025 | `196394a` | 2026-11-17 | in 3 of 3 runs the broker marked the over-share tasks at 1000, and the agent's Neutral floor path sent TERM to 17, 14 and 19 of the 20 before any OOM; the kernel's one kill was then the allocator, by then over its own share, at 48.6–72.7 s. Without CedeGrid: own work 20.7 GB, the allocator 16.8 GB, and the kernel killed the allocator at 17.5–17.7 s | recorded: own work over its share gave way first, through Neutral's floor path rather than the kernel's choice; the kernel's first kill was the side over its share at that moment |
| A user write below a root-written score | SC-008 | `196394a` | 2026-11-17 | in each of the 6 System mode runs, the account tried once to write below the broker's value on an own task (−1000 under −26, 999 under 1000): refused with `EACCES` every time | pass |
| A member removed from the group while a job runs in its unit (decision N2, option A), after the broker was restarted on 0.2.0~sys005.6 | T060, FR-004 | `196394a` | 2026-11-17 | a request from a process that still held the group in its credentials was refused by the broker (`not_a_member`), and one from a new login was refused at the socket; both units and the job kept running through more than two of the broker's rest passes; 5 s after the job ended, the broker stopped both units and logged `stopped units: uid=<uid> is not in group cedegrid and no job runs` | pass |
| The broker's journal over the host runs | T057 to T060 | `196394a` | 2026-11-17 | 257 lines: 244 requests answered `ok`, 2 refused `not_a_member` (T060), 130 `oom_score_adj` writes, none failed | recorded |

## Native gate results (feature 004)

Aggressive's host gates (`specs/004-aggressive-mode/tasks.md`, T035, quickstart section 7) ran on
the same test host, with a build of `9647d21`: the agent started directly on a scope of four
physical CPUs (the Tracked backend), the coordinator and the harness outside it. Own work ran as
the first account; the second account ran its own load from its own login. The host enables the
`cpu` controller down to each user slice, so the second account was a cross-cgroup contender;
for the same-cgroup series the host's administrator turned it off at run time and restored it
after.
Each own task was a CPU-bound loop counting fixed units, and the second account's load was two
saturating request loops tied to two of the scope's CPUs, its demand equal to its fair share.
Every run began with an idle check (every CPU at 0%), and CedeGrid took no action on the second
account's processes. The first F2c series, at `9647d21`, admitted own work to one task, half its
share: CedeGrid's own CPU and the owner's other processes (the gate's coordinator and harness)
came out of it. Own work now keeps its equal share while the others keep theirs, counted on its
task requests where the owner has a CPU cgroup of its own (`3c44ff8`, `beff659`); the series
after the fix has its own row below. The first smoke run of the unprotected arm, at `34c936a`, found a bug: the
coordinator placed eight granted tasks and the agent reserved only one, because it reserved
against the protected budget; `9647d21` fixes it. Dates are UTC.

| Run | Requirement | Commit | Date | Result | Verdict |
|---|---|---|---|---|---|
| Fill on an idle scope: eight own tasks of 500 m, 30 s windows, Performance and Aggressive, three runs each | SC-003 | `9647d21` | 2026-11-17 | both modes admitted 7 of the 8 at the first placement after submission (1.40–1.73 s in Performance, 1.41 s in Aggressive) and the same count at every sample after it; the eighth fits neither once CedeGrid's own use is held out, so Aggressive's 0% margin admits no extra 500 m task on four CPUs. Own CPU 3689–3741 m (Performance), 3727–3753 m (Aggressive) | pass: Aggressive never below Performance, full in one placement |
| F2c, protected: eight own tasks of 1000 m submitted while the second account's two loops run; Performance and protected Aggressive, 60 s windows, three runs each, with the second account alone as the reference | SC-001, SC-008 | `9647d21` | 2026-11-17 | own work admitted one task in both modes (983–988 m): the fair share of 2000 m less CedeGrid's own use leaves room for one, and what the second account leaves is the same. The second account kept 97.8–97.9% of its alone rate in Performance and 96.3–97.9% in Aggressive (alone: 6268–6270 requests a second), p99 0.33–0.35 ms against 0.32 ms alone | pass: its whole demand, which is its fair share, kept its CPUs |
| F2c, unprotected: the same, with the host's allowance turned on through `setup --allow-unprotected-aggressive` on a terminal and both SDK fields set | SC-004, SC-008 | `9647d21` | 2026-11-17 | own work started three tasks at once beside the second account (2163–2201 m), each logging its `UNPROTECTED` warning, with no refusal; the second account fell to 85.5–87.7% of its alone rate, and its p99 rose to 3.33 ms | pass: own work starts where another principal contends |
| F2c, protected, after own work's equal share became kept (`3c44ff8`, `beff659`): the same shape, Performance and protected Aggressive, three runs each, with the second account alone as the reference | SC-001, SC-008 | `beff659` | 2026-11-17 | own work held two tasks in every run (1832–1966 m), never fewer once admitted; Aggressive admitted both at the first placement, Performance within 0.1–6.1 s. The second account kept 97.0–97.5% of its alone rate (6261–6269 requests a second), p99 0.34 ms against 0.33 ms alone, and no cap, pause or drain fell on own work | pass: both sides kept their equal share, steadily |
| Steps on running own work over all 18 runs above | SC-002 | `9647d21` | 2026-11-17 | the agent's decisions held no cap, pause or drain on own work in any run | pass |
| F2c with a same-cgroup contender: the same shape, with the `cpu` controller turned off below `user.slice` for the series (`DisableControllers=cpu` at run time on `user.slice` and on the first account's user manager, whose desktop slices otherwise keep it on), so both accounts' processes share `user.slice`'s CPU; Performance and protected Aggressive, three runs each, with the second account alone as the reference | SC-008 | `7ee0a23` | 2026-11-18 | own work held one task in every run (983–990 m), admitted 0.4–0.8 s after submission and never more within the window: with no CPU cgroup of the owner's own, CedeGrid's own use (25–30 m) comes out of the 2000 m share, so the budget read at most 1972 m in Aggressive and 1902 m in Performance, which also keeps its 2% margin, and a second 1000 m task did not fit. The second account kept 97.7–98.0% of its alone rate (6267–6274 requests a second), p99 0.33 ms against 0.32–0.33 ms alone, and no cap, pause or drain fell on own work | pass: the second account kept its CPUs, and own work held steady |
| F2c on GPU compute: two own GPU tasks (1024×1024 multiplies) submitted together while the second account saturates the same GPU from a CPU outside the scope; the second account alone, Performance, protected Aggressive and unprotected Aggressive, three runs each, with `tools/aggressive_gates.py` | SC-001, SC-004, SC-008 | `7d220ed` | 2026-11-17 | in every protected run both own tasks were placed in the same heartbeat while GPU compute admission read open, and own work held two of the device's three contexts: the second account fell to 25.7–26.0% of its alone rate (3019–3113 multiplies a second) and its p99 rose from 0.33–0.35 ms to 1.29–1.34 ms. Unprotected Aggressive came out the same (25.7–25.8%). No cap, pause or drain fell on own work | fail: protected admission let a batch past the one-more-process time-slice rule; passed to 001's GPU admission, fixed in `5504189` (next row) |
| F2c on GPU compute, rerun after 001's fix (`5504189`, T631): the same shape and arms, three runs each | SC-001, SC-004, SC-008 | `b4dda15` | 2026-11-18 | in every Performance and protected Aggressive run, admission held own work to one GPU process beside the second account's saturating one within the window: it was placed 0.04–2.2 s after submission, and admission read `gpu_time_slice_admission_held` in 116–119 of the window's 120 intervals. The second account ran at 38.1–39.0% of its alone rate (1180–1190 against 3024–3114 multiplies a second), p99 0.86–0.89 ms against 0.33–0.35 ms: the driver's time slicing between its process and one own process. Unprotected Aggressive started both own tasks within 4.1 s, each logging its `UNPROTECTED` warning, with no refusal, and the second account fell to 25.4–26.0%. No cap, pause or drain fell on own work | pass: one own process beside one saturating process, the 1:1 share; one own process started by hand beside it was not run |

## Native gate results (feature 006)

Performance First's host gates (`specs/006-performance-first/tasks.md`, T051) ran on the same test
host with `tools/aggressive_gates.py`. Each shape ran with a plain arm, the same own work started
by hand in the same place, and the Performance arm through CedeGrid, three runs each,
interleaved. The setup was otherwise as in feature 004's section: own work as the first account
on a scope of four physical CPUs, and the second account from its own login. On GPU compute the
second account's process ran on a CPU outside the scope; in the CedeGrid-against-CedeGrid shapes
it ran its own CedeGrid on the scope's CPUs. Units are each shape's fixed work: hashes on CPU,
1024×1024 multiplies on GPU. Dates and times are UTC.

In the CedeGrid-against-CedeGrid shapes a first run gave the second account's CedeGrid a CPU of
its own outside the scope; it then charged own work's CPU on the other four CPUs to that one CPU
and held its task for 66 s. Those rows are from a rerun with both accounts on the scope's CPUs,
and `ca0c8c5` now counts a principal's CPU only within the agent's CPU scope.

The first series, at `f13b429`, found Performance 8% to 13% below plain on CPU beside a competing
plain user, because plain Linux starts all eight tasks and the kernel gives more threads more
CPU. With the maintainer's rule that CedeGrid wins against non-CedeGrid users, `05d5c04` starts
every task the node's task limit allows in that case (FR-007a). The CPU and own-first rows below
are from `05d5c04`. The own-first GPU runs at `f13b429` were held 30 s by the validation
deployment's GPU scale-up cooldown, which the harness now leaves at CedeGrid's default
(`34c2892`), so they too are from `05d5c04`.

| Run | Requirement | Commit | Date | Result | Verdict |
|---|---|---|---|---|---|
| F2c on CPU: eight own tasks of 1000 m submitted while the second account's two loops run, plain and Performance | SC-001 | `05d5c04` | 2026-11-18 | Performance started all eight within 0.6 s; own work 887,869–894,033 units against 898,871–941,233 by hand (−1% to −6%). The second account kept 72.6–72.7% of its alone rate against 71.8–76.2% beside the same work by hand, p99 3.33 ms in both | pass: within the start latency of plain |
| Own work first on CPU: the same eight tasks on an idle scope, the second account arriving 20 s later | SC-001 | `05d5c04` | 2026-11-18 | Performance started four on the idle scope at 2–3 s and the other four within 2–4 s of the second account's arrival; own work 1,336,380–1,376,192 units against 1,435,504–1,499,780 by hand (−4% to −11%), the second account at 70.4–71.0% against 62.5–69.5% | fail: short of plain by the seconds of the start and of the reaction to the second account |
| F2c on GPU compute: two own GPU tasks while the second account saturates the device | SC-001 | `f13b429` | 2026-11-18 | Performance started both, the second at 2–4 s; own work 89,985–91,156 multiplies against 93,210–93,749 by hand (−3%), the second account at 25.4–25.5% of its alone rate either way | pass: within the start latency of plain |
| Own work first on GPU compute, the second account arriving 20 s later | SC-001 | `05d5c04` | 2026-11-18 | own work 144,911–145,569 multiplies against 148,862–149,343 by hand (−2.5%) | pass: within the start latency of plain |
| Fill: eight own tasks of 500 m on an idle scope | SC-002 | `f13b429` | 2026-11-18 | all eight admitted at 1.1 s, as by hand | pass |
| Batch: sixteen own tasks of 1000 m, each a fixed 90,000 hashes, on an idle scope | SC-004 | `f13b429` | 2026-11-18 | mean completion 40.4–42.3 s against 56.9–58.1 s by hand (28% lower); the whole batch took 64.6–68.9 s against 58.8–59.3 s (10–16% longer), each next task starting 1–2 s after a CPU frees up | mean: pass; total time: fail, short by the handoff between tasks |
| More GPU tasks than VRAM: six own tasks of 2048 MiB on an 8 GiB device for 30 s each | SC-005 | `05d5c04` | 2026-11-18 | CedeGrid ran all six, three at a time, in 80.8–81.1 s; by hand three of six failed to allocate in every run | pass |
| More tasks than RAM: twelve own tasks of 4096 MiB on 31 GiB of RAM and 8 GiB of swap for 30 s each | SC-005 | `05d5c04` | 2026-11-18 | CedeGrid ran all twelve, six at a time, in 67.7 s with no kill; by hand the kernel killed three of them, and before them the account's whole desktop session, whose processes carry a higher OOM score adjustment; nine finished by 77.3 s. One run each: the other two plain runs were stopped | pass |
| CedeGrid against CedeGrid, the second account first: its one GPU task through its own CedeGrid in Performance, then two own GPU tasks 20 s later, both accounts on the scope's CPUs | SC-003 | `05d5c04` | 2026-11-18 | Performance held own work to one process beside the first-comer; the second account ran 140,684–141,381 multiplies against 115,302–115,559 beside the same two tasks by hand (22% more), and own work 67,300–68,181 against 92,573–92,872. Admit immediately was ignored for it, with its caution logged: 141,154–141,467 and 67,542–67,974. With the second account in Neutral, admit immediately started both own tasks: own work 87,343–88,567 | pass: the first-comer kept more than beside plain Linux, and admit immediately lifted the hold only beside one that yields |
| CedeGrid against CedeGrid, own work first: two own GPU tasks, then the second account's one task 20 s later through its own CedeGrid or by hand | SC-003 | `05d5c04` | 2026-11-18 | own work 142,739–146,355 multiplies beside the second account's CedeGrid against 141,421–142,298 beside its task by hand; its one task fit its fair share and started, 61,697–62,246 against 63,669–63,781 | pass, by a small margin: one later task is within the hold |
| Steps on running own work over all runs above | SC-002 | `f13b429`, `05d5c04` | 2026-11-18 | no cap, pause or drain fell on own work in any run | pass |

### Reruns after the start and handoff work

The rows above left own work short of plain by the seconds it took to start and to react. Placement
waited for the agent's next heartbeat, every 2 s; the heartbeat now comes early when room opens
(`3c4e6ce`), and an agent with room keeps a request open at the coordinator, which answers it when a
task is queued (`await_work/1`, `84e1c8e`). The reruns also found where the new speed broke
things, each fixed before the rows below:

- placed tasks that had not started yet were cancelled, and later refused authorization, after
  the first task started (001's `e5781d6`, `d2084b4`);
- the beside-plain flag rose 9–17 s late (001's `80a8c26`);
- an exited task held its worker place until its release was reported, and the agent counted
  launches still preparing twice (`e1c5236`, `941b45d`);
- a launch's spool walk failed on a file removed under it, which lost one task in 48 (`7574247`).

The harness now also measures CedeGrid's own CPU on the scope, the agent and its supervisors,
which SC-001 allows for (`2bc648f`). The rows below are from `87dad30`, three runs each, on
2026-11-19.

| Run | Requirement | Result | Verdict |
|---|---|---|---|
| Own work first on CPU, the second account arriving 20 s later | SC-001 | first task running at 0.6–0.9 s; all eight 1.4–1.9 s after the second account arrived; own work 1,390,033–1,400,207 units against 1,429,513–1,451,162 by hand (−2.0%, −3.9%, −4.1%). Own CPU with CedeGrid's own 35–37 m: 3,989–4,029 m against 4,023–4,082 m (+0.1%, −2.0%, −2.0%) | fail by 2% in two runs: the start, 1% of the window, and 1% less work per CPU-second than by hand |
| F2c on CPU | SC-001 | all eight at 4.8–5.1 s; own work 876,389–891,940 units against 886,014–931,917 by hand (−1.5%, +0.1%, −6.0%); with CedeGrid's own 26 m, +0.2%, +2.0%, −3.2%. The second account's rate moves between steady levels of about 4,100, 4,500 and 4,800 per second in both arms, by where the kernel places eight own threads beside its two pinned ones, so single runs spread by ±4% | pass in two runs; the third within the host's spread |
| F2c on GPU compute | SC-001 | own work 90,105–90,600 multiplies against 93,023–93,081 by hand (−2.6% to −3.2%); the second account at 788 per second either way | fail by 3%: the second own task is placed 3.2–3.5 s after the first, one new GPU task per device per placement pass |
| Own work first on GPU compute | SC-001 | own work 145,036–145,538 multiplies against 149,183–149,339 by hand (−2.6% to −2.9%) | fail by 3%, for the same reason |
| Fill: eight own tasks of 500 m on an idle scope | SC-002 | all eight at 0.6 s and 0.3 s; in one run five at once, the sixth at 11 s and the last two at 30 s, as own usage above the requests still counted against admission | fail in one run of three |
| Steps on running own work over all runs above | SC-002 | no cap, pause or drain fell on own work in any run | pass |

### Reruns at `6edf7b2`, `568f9e0`, `9032af2`, `2c32860` and `66a5f31`

Five more series ran on 2026-11-19, three runs each per arm, interleaved. `6edf7b2` added 001's
plain-admission flag for the agent's bounds and GPU placement by memory where admission is plain,
and skipped NVML on nodes without a GPU in scope, which brought CedeGrid's own CPU on the CPU
shapes from 26–37 m to 10–15 m. `568f9e0` admitted one own task beyond the scope where admission
is plain (001's `e9fa4c8` and the agent's bound). `9032af2` reverted that, woke the agent on a
launch reaching its barrier and on a task's end, started the whole batch at once beside a
whole-CPU plain user (001's `fe5e8e2`), and authorized a placed GPU task whose device was held
only by its own count (`3e167c5`).

Up to `9032af2` the plain arm started each task from the harness, which runs outside the scope,
and moved it in with `sched_setaffinity`, so the kernel spread the tasks over the scope's CPUs,
the second account's included. From `2c32860` it starts them from one launcher already on the
scope, as a shell or `taskset` there would, where each task forks in place as CedeGrid's do. The
rows name the commit, so the old and new plain arms stay apart.

The Performance arm moved little between series on CPU; the plain arm moved more: F2c by hand
gave 861,000–983,000 units across the day, against 869,000–903,000 under CedeGrid. A sampler of
each thread's CPU every 0.5 s (two F2c pairs at `568f9e0`) showed the split follows how many own
threads the kernel puts on the second account's two CPUs: 2.02 and 2.06 by hand gave 2,360 m and
2,375 m, 2.81 and 2.44 under CedeGrid gave 2,414 m and 2,383 m, and in that pair CedeGrid was
ahead (+3.0%, +1.2%). Cgroup, nice, affinity, scheduling class and autogroup were the same in both
arms.

| Run | Requirement | Commit | Result | Verdict |
|---|---|---|---|---|
| Batch: sixteen own tasks of 1000 m on an idle scope | SC-004 | `6edf7b2` | mean 39.0–39.6 s against 58.2–58.7 s by hand (−33%); total 62.8–65.0 s against 58.8–58.9 s (+7% to +10%) | mean: pass; total: fail |
| The same with one own task beyond the scope | SC-004 | `568f9e0` | mean 39.1–39.5 s (−33%); total 66.6–67.9 s (+13% to +15%): identical tasks at five at once end in waves, and the sixteenth ran alone for 15 s | fail; reverted |
| The same with the agent's wakes | SC-004 | `9032af2` | mean 38.2–38.7 s against 58.4–58.7 s (−34%); total 61.3, 61.4 and 62.1 s against 58.7–58.8 s (+4.4%, +4.5%, +5.8%); handoffs 0.4–0.6 s, from 0.8 s | mean: pass; total: pass in two runs of three |
| Fill: eight own tasks of 500 m on an idle scope | SC-002 | `6edf7b2`, `568f9e0` | all eight at 0.6–1.0 s in five runs; in one run at `568f9e0`, one task for 3 s, then all eight | pass in five of six |
| F2c on CPU | SC-001 | `6edf7b2` | own 869,209–897,820 units against 915,930–982,861 by hand (−4.3%, −5.1%, −8.7%) | fail |
| F2c on CPU | SC-001 | `9032af2` | all eight at once; own 890,120–902,594 against 894,654–931,714 (+0.6%, −4.5%, −3.0%); the second account 4,532–4,606 per second against 4,514–4,872 | fail in two runs |
| Own work first on CPU | SC-001 | `6edf7b2` | own 1,357,094–1,400,539 against 1,448,889–1,500,203 (−3.9% to −6.9%) | fail |
| Own work first on CPU | SC-001 | `9032af2` | own 1,401,574–1,405,907 against 1,443,404–1,504,037 (−2.8%, −4.0%, −6.5%); four tasks on the idle scope where by hand runs eight, all eight once the second account arrives | fail |
| F2c on GPU compute | SC-001 | `6edf7b2` | own 90,846–91,663 multiplies against 92,973–93,191 (−1.6% to −2.3%); the second account at 788 per second either way | fail by 2% |
| Own work first on GPU compute | SC-001 | `6edf7b2` | own 142,066–143,282 against 149,121–149,425 (−3.9% to −4.9%) | fail |
| More GPU tasks than VRAM | SC-005 | `568f9e0` | CedeGrid ran all six, three at a time; by hand three of six failed to allocate in every run | pass |
| CedeGrid against CedeGrid, the second account first, own work in Performance | SC-003 | `568f9e0` | own work started nothing in 60 s: the placed task's own count held GPU compute, and its first authorization was refused until the lease ran out | fail; fixed in `3e167c5` |
| The same | SC-003 | `9032af2` | own work held to one task, 68,893–69,263 multiplies; the first-comer 145,897–146,319 against 121,561–122,863 beside the same work by hand | pass |
| The same with admit immediately | SC-003 | `9032af2` | own work started nothing: while the placed task held the device, the admit immediately budget left the device out, and the authorization against it was refused | fail; fixed in 001's `5382bf9`, rerun at `fd11f37` below |
| CedeGrid against CedeGrid, own work first | SC-003 | `9032af2` | own 143,263–144,095 beside the second account's CedeGrid against 143,512–144,088 beside its task by hand; its task 62,931–63,036 against 63,764–63,845 | pass |
| F2c on CPU, plain arm forked on the scope | SC-001 | `2c32860` | own 894,837–921,870 against 914,583–936,747 (−4.5%, −1.0%, −1.8%); own CPU 2,473–2,532 m against 2,478–2,542 m, about equal; 1.2% to 1.8% less work per CPU-second, from the hashing loop's memory layout (next subsection) | fail |
| Own work first on CPU, plain arm forked on the scope | SC-001 | `2c32860` | own 1,401,267–1,416,316 against 1,447,394–1,471,538 (−4.7%, −2.1%, −3.6%) | fail |
| Diagnostic: F2c with the agent moved off the scope once its eight tasks ran, beside the same arms | SC-001 | `66a5f31` | by hand 910,059–933,078 units at 368.6–369.1 per CPU-millisecond; under CedeGrid with the agent on the scope 858,713–901,945 (−0.9% to −8.0%) at 362.0–364.7; with the agent off it 913,730–917,708 (+0.4%, −1.6%, +0.8%) at 368.1–368.6. The agent's own CPU was 9–12 m either way | diagnostic: read at first as the agent's cost on the tasks' CPUs; the per-CPU-second difference was the hashing loop's memory layout (next subsection) |
| Steps on running own work over all runs above | SC-002 | all five | no cap, pause or drain fell on own work | pass |

### Reruns at `fd11f37` and `82f311b`

On 2026-11-20 the CedeGrid-against-CedeGrid GPU shape ran again with 001's `5382bf9`, three runs
per arm, and the batch ran back to back at `9032af2` and `82f311b`, two runs each. Some runs that
day reused a run name from an earlier day, and the harness read the earlier run's report as
theirs; those are left out, and the driver now refuses a name used before.

| Run | Requirement | Commit | Result | Verdict |
|---|---|---|---|---|
| CedeGrid against CedeGrid, the second account first, own work in Performance | SC-003 | `fd11f37` | own work held to one task, 68,705–69,259 multiplies; the first-comer 145,223–146,130 against 120,655–122,293 beside the same two tasks by hand, where own work ran 92,703–93,734 | pass |
| The same with admit immediately | SC-003 | `fd11f37` | admit immediately was ignored beside the Performance first-comer, with its caution logged: own work 68,874–69,220, the first-comer 144,750–145,771 | pass |
| The same with the second account in Neutral | SC-003 | `fd11f37` | admit immediately started both own tasks at 3.5–3.7 s; own work 90,242–90,727, the first-comer 123,985–124,841 | pass |
| Batch: sixteen own tasks of 1000 m on an idle scope | SC-004 | `9032af2`, `82f311b` | total 61.6 s and 63.7 s at `9032af2`, 63.4 s and 62.5 s at `82f311b` | no change between the two |

### Work per CPU-second: the agent or the benchmark

On 2026-11-20 a set of F2c runs, three per arm unless noted, looked for why Performance's tasks do
less work per CPU-second than the same tasks by hand. The tasks' own accounting, units over their
own process CPU time, is uniform across the eight tasks of a run, so the loss is a per-task speed
difference rather than placement. The diagnostic arms are labeled and are no gate's result.

| Run | Commit | Result |
|---|---|---|
| Agent off the scope by config (`--agent-scope`, the agent's threads on two other CPUs, supervisors and tasks on the scope) | `3e2d270` | F2c by hand 891,913–933,292 units at 368.1–369.0 per CPU-millisecond; Performance 895,698–904,697 at 364.1–364.7; agent off the scope 887,363–907,656 at 364.5–365.0. Own work first: by hand 1,429,357–1,440,634; Performance 1,403,364–1,405,866 (−1.6% to −2.6%); agent off the scope 1,403,899–1,419,903 (−0.7% to −1.8%). No gain in F2c; reverted in `7d86244` |
| Diagnostic: monitor interval 1000 ms; process scan once every 8 intervals | `3e2d270` | 870,862–893,995 and 899,453–903,254 units, both at 364.0–364.8 per CPU-millisecond, against 895,692–932,411 by hand at 368.6–369.1 |
| Diagnostic: the agent moved off the scope once its tasks ran, repeated | `3e2d270` | 887,458–912,282 units at 367.8–367.9 per CPU-millisecond; by hand 368.5–369.0; Performance 364.1–364.7. Moved this way, the agent's observation scope follows its own affinity, so it stops sampling its running tasks |
| Diagnostic: a single-process run's PSS read once every 10 intervals | `fd11f37` | tasks' own 6,071–6,080 units per CPU-second against 6,073–6,082 under Performance and 6,148–6,150 by hand |
| Diagnostic, two runs per arm: hardware counters on the task PIDs (user mode) | `fd11f37`, `3e2d270` | instructions per cycle 3.537 with the agent moved off, 3.500 with the agent off the scope by config and 3.499–3.500 with the PSS diagnostic, at 4.67–4.68 GHz in each; cache, LLC, L1 data and TLB misses near zero and equal |
| Diagnostic, one run per arm: frequency, migrations and interrupts on the scope | `fd11f37`, `3e2d270` | the scope's CPUs averaged 4,634–4,698 MHz in every arm; tasks migrated 4.4 times a second under Performance, 0.17 with the agent off the scope either way, none by hand; timer, function-call and TLB interrupts were the same in every arm |

| Diagnostic: each per-task read skipped in turn | `248a496` | tasks' own units per CPU-second: by hand 6,127–6,150; Performance 6,065–6,073; the affinity recheck skipped 6,140–6,148; the RSS read carried 6,068–6,081; the /proc tick counters instead of the CPU clock 6,074–6,081 |
| The affinity read with `sched_getaffinity` instead of `/proc/<pid>/status`, 07:40–08:07 | `82f311b` | by hand 6,146–6,151; Performance 6,037–6,078 |
| The same three arms, from 08:15 | `82f311b` | by hand 6,076–6,086 in seven runs, two of them with nothing else running, and 5,964 in one; Performance 6,062–6,082; the affinity recheck skipped 6,053–6,082. In three interleaved rounds own work under Performance was −0.4%, +0.7% and +1.4% against by hand |

The affinity read is not the cause. Replacing it changed nothing, and from 08:15 every arm ran
at the same speed. Across three days of F2c runs by hand ran at 6,103–6,152 units per CPU-second,
except in two runs beside a sampler that read its threads' `/proc` every 0.5 s (6,081) and in every
run from 08:15 on 2026-11-20. Performance ran at 6,030–6,094, except in its first three runs on
2026-11-17 (6,154–6,157) and in the two runs beside the sampler (6,121–6,137). The tasks ran at
one of two speeds about 1.2% apart. A host reboot did not change the speed: by hand ran 6,068 and
6,086 afterwards, and Performance 6,072 and 6,077. Hardware counters on the tasks over three
pairs gave 3.499–3.501 instructions per cycle in both arms, with equal branch misses, machine
clears, assists, stalls and store-buffer stalls.

The two speeds come from the hashing loop's memory layout. Run alone on one CPU for 4 s, with only
the length of its output path changed in steps of 4 characters from 0 to 64, twice, the loop ran at
6,221–6,224 or at 6,286–6,292 units per CPU-second, never between. Eight lengths gave the fast
speed both times, five the slow speed both times, and four one of each. A task's arguments and
environment set its layout, and they differ between the arms: CedeGrid passes its worker
environment, and the output path holds the run's name. The eight tasks of a run share one
length, so a run's tasks mostly landed on one speed together, and a series' name length moved
both arms. The per-CPU-second gap was this artifact, not CedeGrid's agent, and `82f311b` stays
only because the affinity call is the cheaper read. The harness now gives each hashing task a
padding argument of random length, 0 to 1023 characters, recorded as `layout_pads` in the report,
so each arm spreads over both speeds.

### Reruns with padded tasks at `2d576a8`

On 2026-11-20 at 16:00–16:29 the CPU shapes ran again with each hashing task padded by a random
length, three runs per arm, interleaved.

| Run | Requirement | Result | Verdict |
|---|---|---|---|
| F2c on CPU | SC-001 | own 883,814–901,749 units against 882,681–912,105 by hand (−1.1%, +1.8%, −1.4%); per CPU-second 6,116–6,138 against 6,103–6,141; own CPU 2,409–2,448 m against 2,400–2,491 m, CedeGrid's own 8 m | fail in two runs by 1.1% and 1.4%: the same work per CPU-second, and own CPU that moves by ±2% run to run in both arms with the split beside the second account |
| Own work first on CPU | SC-001 | own 1,400,719–1,403,444 against 1,438,011–1,444,994 (−2.9%, −2.5%, −2.8%); own CPU 3,987–3,997 m against 4,071–4,080 m; per CPU-second 5,848–5,858 against 5,874–5,915. Four tasks ran at 0.7 s and the other four 1.3 s after the second account arrived, and those four ran at 5,649–5,795 per CPU-second beside its loops | fail: about 2% from the start and the reaction to the second account, the rest from where the late four ran |
| Batch: sixteen own tasks of 1000 m on an idle scope | SC-004 | mean 38.9–39.1 s against 57.7–60.8 s by hand (−33% to −36%); total 63.3–64.0 s against 61.2–62.0 s (+2.4%, +4.6%, +2.5%) | pass |

### Precision series at `2d576a8`

On 2026-11-20 at 16:35–17:50 F2c and own work first ran ten rounds each, by hand and under
Performance, with the arm order alternating between rounds and every hashing task padded. A probe
read each own task's CPU time every 0.25 s, and the scope's idle time, from CPU 19. Intervals
are 95% over the ten paired rounds, Performance against by hand.

| Measure | F2c | Own work first |
|---|---|---|
| Own work | −0.71% ± 2.18% | −2.35% ± 1.19% |
| Own CPU | −0.71% ± 2.16% | −2.12% ± 0.89% |
| Work per CPU-second | +0.01% ± 0.46% | −0.24% ± 0.71% |
| First own task running after submission | 0.82 s (0.46–1.12) against 0.03 s | 0.71 s (0.42–0.94) against 0.04 s |
| Last own task running (first four in own work first) | 1.24 s against 0.11 s | 0.86 s against 0.06 s |
| Scope idle | 1.7 CPU-s against 0.2 | 3.1 against 0.2 before the second account arrives, 0.1 against 0.1 after |
| The second account's rate | 4,572 ± 49 against 4,662 ± 178 per second | 4,237 ± 33 against 4,221 ± 88 after it arrives |

In own work first, own CPU before the second account arrived was 76.6 against 79.7 CPU-s, the
scope idle while the first tasks started. After it arrived own CPU was 162.1 against 164.4 CPU-s
(−2.3 ± 2.4), with the scope busy and the second account's rate the same in both arms. The other
four tasks started 1.0 s (0.8–1.2) after it arrived, and own work held 2.5 CPUs in that second. The
first four ran at 5,920 units per CPU-second and the later four at 5,741, against 5,872 by hand,
which averages to the same. So own work first is short by about 1.3% for the start, at most
about 1% after the second account arrives, and nothing for speed per CPU-second. In F2c the start
leaves the scope's two free CPUs idle for about 0.8 s, about 1% of the run, inside the spread of
the split beside the second account.

### Precision series after the arrival wake (`026e760`)

The precision series showed the agent taking a new assignment 0.40 s (0.09–0.61) after the
coordinator had the job: the wait for work marked the arrival, but the agent's loop saw the mark
only at its next interval. `026e760` wakes the loop on the arrival. The same ten-round series ran
again on 2026-11-20 at 18:14–19:29.

| Measure | F2c | Own work first |
|---|---|---|
| Own work | −1.63% ± 1.93% | −2.42% ± 2.06% |
| Own CPU | −1.39% ± 1.70% | −2.48% ± 1.60% |
| Work per CPU-second | −0.25% ± 0.68% | +0.06% ± 1.01% |
| Agent takes the first assignment | 0.11 s median, from 0.40 s | |
| First own task running after submission | 0.56 s (0.38–0.74), from 0.82 s | 0.46 s (0.38–0.60), from 0.71 s |
| Last own task running (first four in own work first) | 1.74 s (1.03–3.65), from 1.24 s | 0.92 s (0.67–1.07), from 0.86 s |
| Scope idle | 1.2 CPU-s against 0.2, from 1.7 | 2.5 against 0.2 before the second account arrives, from 3.1 |
| The second account's rate | 4,599 ± 28 against 4,600 ± 120 per second | 4,270 ± 75 against 4,172 ± 138 after it arrives |

The first task started a quarter of a second sooner, and the scope idled 0.5–0.6 CPU-s less. In
two F2c runs the eighth task started 3.6 s after submission: the early heartbeat came while the
harness was still submitting, took seven tasks, and launch pacing held the eighth for the 2 s RAM
scale-up cooldown. The interval an arrival brings forward now runs only once arrivals have paused
for 50 ms. Own work stayed within the earlier intervals: the shorter start is smaller than how
much the split beside the second account moves from run to run.

### Precision series after the burst settle (`7e88701`), and the harness's own load

The same ten-round series ran again on 2026-11-21 at 01:58–03:12. The eight F2c tasks now arrive
in one heartbeat: the last one ran at 1.10 s (1.06–1.14), and none waited for launch pacing.

| Measure | F2c | Own work first |
|---|---|---|
| Own work | −1.93% ± 1.76% | −3.30% ± 1.45% |
| Own CPU | −1.68% ± 1.72% | −2.89% ± 1.30% |
| Work per CPU-second | −0.25% ± 0.59% | −0.42% ± 1.01% |
| First own task running after submission | 0.71 s (0.54–0.82) | 0.57 s (0.45–0.64) |
| Scope idle | 1.5 CPU-s against 0.2 | 2.4 against 0.2 before the second account arrives |
| Own CPU after the second account arrives | | 162.0 against 166.8 CPU-s |
| The second account's rate | 4,655 ± 74 against 4,663 ± 127 per second | 4,246 ± 37 against 4,140 ± 156 after it arrives |

Own CPU stayed short while the second account ran, by more than the start explains, and that
account gained about as much. A probe of every process of the owner's account over 30 s of F2c,
two runs per arm, found the account running 266–269% of a CPU under Performance against 253% by
hand. Own tasks ran 248–251% against 253%; the rest was the harness, 8.5% of a CPU, and the
coordinator, 8.3%, both outside the scope, and CedeGrid on the scope, 0.7%. The harness asked
the coordinator for every job's status every 0.25 s. Load anywhere in the account counts toward
its share, so the account had less weight on the CPUs it shares with the second account. The
harness now asks every 0.25 s only for the first 2 s after submission, then every 1 s.

### Precision series with the harness polling less (`f5b1053`)

The same ten-round series ran again on 2026-11-21 at 16:14–17:28, after an alone run of the
second account's load (6,272 per second, as before). The owner's account ran 5.6% of a CPU
outside the scope under Performance, the harness 2.8% and the coordinator 2.8%, from 17%.

| Measure | F2c | Own work first |
|---|---|---|
| Own work | −0.69% ± 1.41% | −2.79% ± 1.55% |
| Own CPU | −0.93% ± 1.10% | −3.00% ± 1.07% |
| Work per CPU-second | +0.24% ± 0.80% | +0.22% ± 1.03% |
| First own task running after submission | 0.69 s (0.54–0.89) | 0.55 s (0.43–0.67) |
| Last own task running (first four in own work first) | 1.12 s (1.04–1.22) | 0.72 s (0.60–0.94) |
| Scope idle | 1.5 CPU-s against 0.2 | 2.4 against 0.2 before the second account arrives |
| Own CPU after the second account arrives | | 162.7 against 167.9 CPU-s |
| The second account's rate | 4,513 ± 104 against 4,608 ± 96 per second | 4,242 ± 24 against 4,074 ± 123 after it arrives |

F2c is level with by hand: its gap is inside its interval, and the 0.7 s start, about 1% of
own CPU, is all that remains measurable. Own work first is short by about 1% for the start
and 2% after the second account arrives, when own CPU is 3.1% lower and that account's rate 4.1%
higher. Under Performance four tasks run on the idle scope and the other four start about 1 s
after the second account arrives; by hand all eight already sit on the scope's CPUs. Which CPUs
the kernel puts the later four on sets how much the account gets on the CPUs it shares with the
second account. A thread sampler over two rounds per arm showed own threads on those CPUs
spreading from 1.9 to 3.2 on average in both arms, too wide to settle it.

### Own work first: the start pattern and where the later tasks run (`1453727`)

On 2026-11-22 at 03:14–04:40 own work first ran ten rounds of five arms, the order rotating
between rounds, each beside the CPU probe. The rows after the first are paired against by hand,
round by round.

| Arm | Own work | Own CPU after the second account arrives | The second account's rate after it arrives |
|---|---|---|---|
| By hand | 1,444,477 ± 19,403 units | 166.4 ± 2.3 CPU-s | 4,141 ± 171 per second |
| By hand, the last four started 1 s after the second account arrives | −2.26% ± 2.05% | −3.03% ± 2.40% | +5.06% ± 5.14% |
| The same, each task pinned to one CPU round the scope | +2.26% ± 1.31% | +4.08% ± 1.39% | −7.74% ± 3.80% |
| By hand, each task pinned to one CPU round the scope | +2.02% ± 1.34% | +4.06% ± 1.38% | −7.69% ± 3.81% |
| Performance | −2.87% ± 1.70% | −2.72% ± 1.74% | +3.25% ± 5.25% |

By hand with CedeGrid's start pattern loses what Performance loses after the second account
arrives, so the pattern costs that share, not CedeGrid's own work. The kernel puts tasks started
after the second account mostly on the CPUs it does not use. With every task pinned round the
scope own work does 2% more than by hand, and the second account gets 7.7% less than beside the
same work by hand: more than plain Linux takes from it. By hand the kernel's placement varies
from run to run, and the second account's rate ranged 3,788–4,596 per second. `--plain-release`
puts each pinned task back on the whole scope a set time after it starts, to test whether
placing the later tasks round the scope and then leaving them to the kernel matches by hand on
both sides.

### Own work first: placing the later tasks and leaving them to the kernel (`c387ca9`)

On 2026-11-22 at 04:51–06:17 own work first ran ten more rounds of five arms, the order rotating.
"Placed" pins each task to one CPU round the scope and puts it back on the whole scope 0.5 s
after it starts.

| Arm | Own work | Own CPU after the second account arrives | The second account's rate after it arrives |
|---|---|---|---|
| By hand | 1,431,164 ± 19,599 units | 164.7 ± 2.9 CPU-s | 4,237 ± 145 per second |
| By hand, the last four started 1 s after the second account arrives | −1.03% ± 2.18% | −1.47% ± 3.02% | +1.69% ± 5.27% |
| The same, each task placed | −0.79% ± 1.29% | −0.40% ± 1.94% | −0.38% ± 4.03% |
| By hand, each task placed | −0.12% ± 1.98% | +0.04% ± 2.48% | −0.63% ± 4.87% |
| Performance | −1.55% ± 1.17% | −1.65% ± 1.52% | −0.17% ± 4.28% |

Placed this way, the later tasks match by hand on both sides: own CPU after the second account
arrives within 0.4%, and the second account's rate within 0.4%. Across the two series the late
start without placement cost own work 1.5% and 3.0% of its CPU after the second account arrived,
and Performance 1.7% and 2.7%.

### Own work first with FR-007b (`b066fec`)

`b066fec` starts the tasks Performance held for the idle scope's capacity, once a plain user
arrives, each on the scope CPU with the fewest own tasks, and puts it back on the whole scope
0.5 s later. In every run the four tasks were placed, mostly three on the second account's CPUs
and one beside them, which with the first four makes two per CPU, and released.

On 2026-11-22 at 12:18–13:21, beside the CPU probe:

| Run | Requirement | Result | Verdict |
|---|---|---|---|
| Own work first on CPU, ten rounds | SC-001 | −2.72% ± 1.12% against by hand; own CPU after the second account arrives 163.0 against 167.4 CPU-s | fail |
| F2c on CPU, five rounds | SC-001 | −1.05% ± 1.99%; work per CPU-second +0.16% ± 0.52% | within the spread |
| Batch, three rounds | SC-004 | mean 38.6–38.8 s against 58.8–60.2 s (−34% to −36%); total +5.8%, +1.1%, +1.4% | mean: pass; total: pass in two runs of three |

A thread sampler beside the next six rounds (13:22–13:55) showed the placed tasks staying where
they were put: 2.7 own threads on the second account's CPUs through the run under Performance,
2.2–2.3 by hand. With it running, own work under Performance did +0.45% ± 1.41% against by hand.
But the sampler runs in the owner's account too, and every arm then lost CPU to the second
account (by hand 156.9 against 167.4 CPU-s after it arrived), so neither series settles it.

At 13:57–14:50 ten rounds ran with nothing beside them, by hand, Performance at `b066fec` and
Performance at `f5b1053` (before FR-007b), the order rotating:

| Arm | Own work against by hand | Own CPU against by hand |
|---|---|---|
| Performance with FR-007b | −1.43% ± 1.31% | −1.62% ± 1.23% |
| Performance before it | −2.40% ± 1.15% | −2.45% ± 0.88% |
| With against before | +1.00% ± 1.39% | +0.86% ± 1.28% |

FR-007b gains about a point in own work first, as the plain arms of 2026-11-22 predicted. What
remains is mostly the start: the first own task runs at 0.59 s against 0.04 s by hand, while
the scope's CPUs wait.

### The start path (`562154c`, `35016ed`)

`562154c` writes an attempt's context and supervisor spec under one ledger commit instead of
one each, and opens the output publisher while the gate is prepared instead of before the gate
is spawned. The publisher must still be open before EXEC, and every synced write is kept.

Launch traces (`--diagnostic-launch-trace`, 2026-11-22 15:57–16:07, three runs of each shape)
showed the publisher's wait moving to just before EXEC rather than going away. At 16:08–17:29
ten rounds of own work first and five of F2c ran with nothing beside them, by hand, Performance
at `562154c` and Performance at `b066fec`, the order rotating:

| Arm | Own work first | F2c | First and last own task start, own work first | F2c |
|---|---|---|---|---|
| By hand | | | 0.04 s, 0.06 s | |
| `562154c` against by hand | −1.15% ± 1.22% (own CPU −1.86% ± 1.10%) | −0.34% ± 2.71% | 0.38 s, 0.43 s | 0.43 s, 0.65 s |
| `b066fec` against by hand | −1.37% ± 1.47% | +0.70% ± 2.08% | 0.38 s, 0.44 s | 0.21 s, 0.98 s |
| `562154c` against `b066fec` | +0.23% ± 0.85% | −1.03% ± 1.75% | | |

No measurable change. `35016ed` adds trace points for the stretch before the agent receives a
task (when it hears of new work, the interval, the sample, the decision, the observation write
and the heartbeat) and records when each submission returns. Its traces (17:42–17:49, three
runs of own work first, two of F2c) split the start:

- the harness's eight submissions return 9 ms apart, from 13 ms on; the agent hears of the
  first at once;
- the interval runs 50 ms after the last arrival, at about 124 ms, so the burst goes in one
  heartbeat; sample, decision, observation write and heartbeat then take about 17 ms;
- the four admitted tasks start at 0.16–0.31 s, each launch taking 80–170 ms after receipt,
  most of it synced writes to the one state database that the four launches take in turn.

The same stages took 0.60–0.87 s in the traces at 15:57–16:07, with each arrival record taking
8 ms instead of 1.5 ms: the host's synced writes were slower then, and a launch's time grows
with them. What remains of the start is the client's own submissions, the 50 ms settle that
keeps a burst in one heartbeat (a split burst waits a cooldown, see `7e88701` above), and the
launch barrier's synced writes. None of these gets shorter without dropping a synced write or
splitting bursts, so the start path stays as it is.

### System mode: priority over plain users and the unprotected raise (`d30b24a`)

On 2026-11-22 at 18:20–19:54 the packages 0.2.0~sys006.1, built at `d30b24a` and installed by
the user, ran with a policy that permits `aggressive`, `unprotected` and `plain_priority`, both
accounts in the `cedegrid` group and each account's unit in its own account slice. The
coordinator and the harness (`--system`) ran from a build of `d30b24a`. Own work ran as the
first account. The second account ran its saturating load (two threads, each tied to one of two
scope CPUs), or its own CedeGrid in its unit with two 1000 m tasks on those CPUs. Three rounds
of each arm, the order rotating, 60 s windows.

"Share of its CPUs" is own work's share of the second account's two CPUs. In F2c it comes from
own CPU beyond the two free CPUs; in own work first, from the second account's rate against its
rate with the two CPUs to itself (6,051 requests/s, from the F2c runs).

Beside a plain account:

| Shape | Arm | Own work against by hand | Second account's rate | Share of its CPUs | Own account slice's weight |
|---|---|---|---|---|---|
| F2c | by hand | | | 19.7–20.6% | 100 |
| F2c | Performance | +2.5% (+0.6 to +4.7) | −6.4% | 22.1–25.4% | 100 |
| F2c | Performance, priority over plain users | +15.5% (+15.2 to +15.7) | −25.8%, p99 3.3 ms | 38.5–39.0% | 200 from 0.8 s after submission until 0.3–0.4 s after the work ended |
| F2c | Unprotected | +10.6% (+8.5 to +12.1) | −20.4%, p99 6.3 ms | 30.3–34.6% | 400 from 5.0–5.3 s until 0.05–0.3 s after the work ended |
| Own work first | by hand | | | 24.1–30.6% | 100 |
| Own work first | Performance | −0.7% (−0.9 to −0.3) | −1.8% | 28.8–29.7% | 100 |
| Own work first | Performance, priority over plain users | +6.0% (+5.9 to +6.2) | −19.9% | 41.2–43.7% | 200 from 0.8 s until 0.3–0.4 s after the work ended |
| One process against one thread on one CPU | by hand | | | 49.4% | 100 |
| One process against one thread on one CPU | Performance, priority over plain users | +32.5% | −33.1%, p99 6.3 ms | 65.4–65.5% | 200 from 0.8 s until 0.3–0.4 s after the work ended |

By hand, own work gets a fifth of the second account's CPUs in F2c and under a third in own
work first, not half: the kernel spreads the account slice's weight over the four CPUs its
tasks run on, while the second account's stays on its two. Priority over plain users roughly
doubles that share: 18–19 points over by hand in F2c and 12–18 in own work first, and own work
does more than by hand in every run. On one CPU it gives the two thirds the spec describes. Own
work first gains less than F2c because its first 25 s run alone in both arms. Unprotected admitted
four of the eight F2c tasks where Performance admitted all eight, so its higher weight bought
less: 10–15 points over by hand.

The second account's p99 was 3.3 ms by hand in every shape. The one-CPU rows ran on 2026-11-22 at
19:44–19:54, three rounds alternating, from a host script that starts the same unit and one task.

Beside the second account's CedeGrid:

| Shape | Arm | Own work against by hand | Second account against by hand | Weights |
|---|---|---|---|---|
| Second account first | priority on, the other's off | −24.7% | +20.2% | both 100 |
| Second account first | both on | −23.8% | +20.2% | the other's 200 from its start, own 200 from 0.8 s |
| Second account first | unprotected | −22.7% | +20.1% | both 100 |
| Own work first | priority on, the other's off | +34.4% | −91.3% | own 200 from 0.8 s, the other's 100 |
| Own work first | both on | +34.2% | −91.0% | own 200; the other's 200 only after own work ended |

Between CedeGrid accounts the first-comer rule decides. The later account's Performance work
waits at admission and uses only the CPUs the first-comer leaves free, so in these shapes the
two never shared a CPU. No raise applied while the other account's work ran without the choice,
and unprotected never raised beside a protected first-comer. The first-comer kept its CPUs
(+20%), and the later account ran its work after the first-comer's ended.

| Requirement | Verdict |
|---|---|
| SC-009: above the even split by 10 points and above by hand, in 3 of 3 runs of F2c and own work first | pass, with the even split read as what plain Linux gives; two thirds only on one CPU |
| SC-009: beside a second CedeGrid account without the choice, no raise while its work runs, and the first-comer rule decides (reworded 2026-11-23) | pass |
| SC-006: above the even split by 10 points, never beside a protected first-comer, back within two monitor intervals | pass: 10–15 points, no raise in the three runs beside a first-comer, back to 100 within 0.3 s |

The four-of-eight start was the coordinator's: it placed a run with admit immediately, alone or
through unprotected, against the node's admit immediately budget, which leaves out the CPU a
plain principal's arrival opens (FR-007a). Protected Aggressive started all eight F2c tasks
like Performance in two rootless runs on 2026-11-23 at 02:16–02:23, and unprotected started
four. `8635f60` places such a run against the larger CPU of the two budgets, as the agent's
launch capacity already did. At 02:31–02:38, rootless, unprotected started all eight at
0.46–0.48 s in three of three runs, with own CPU 2,449–2,474 m against 2,500 m under Performance.
The System mode unprotected rows above predate that change. On 2026-11-23 at 09:12–09:24 they ran
again from 0.2.0~sys006.2 (built at `81aeb30`), F2c by hand and unprotected beside the plain
second account, three rounds alternating:

| Arm | Own work against by hand | Second account's rate | Share of its CPUs | Own account slice's weight |
|---|---|---|---|---|
| by hand | | | 19.6–23.5% | 100 |
| Unprotected | +29.8% (+27.0 to +32.6) | −50.8%, p99 6.3 ms against 3.3 ms | 54.0–60.5% | 400 from 0.8–5.5 s after submission until 0.36–0.37 s after the work ended |

All eight tasks started at 0.45–0.46 s in every run. SC-006: pass, 31–40 points over by hand.

### A shared CPU cgroup (`81aeb30`)

On 2026-11-23 at 09:59–10:28 the host's administrator turned the `cpu` controller off below
`user.slice` at run time (`DisableControllers=cpu` on `user.slice`, on the first account's user
manager, and on the login screen's user slice and user manager, which otherwise keep it on), so
both accounts' processes shared `user.slice`'s CPU and the kernel split it per thread. The first
account had a nice limit of 30 (`nice -10` in its login limits), and System mode was not
installed. The second account ran the F2c load and the GPU load as before. Three rounds of each
arm, the order rotating, from a build of `81aeb30`:

| Shape | Arm | Own work against by hand | Second account's rate | Share of its CPUs |
|---|---|---|---|---|
| F2c | by hand | | | 51.0–65.3% |
| F2c | Performance | +0.4% (−0.0 to +1.2) | −3.4% | 57.1–59.1% |
| F2c | Unprotected | +21.1% (+20.8 to +21.3) | −83.2%, p99 60 ms against 3.3–6.3 ms | 90.8–91.5% |
| GPU F2c | Performance | −1.3% (−1.7 to −1.0) | −0.2% | |

By hand, the per-thread split gives own work's eight threads most of the second account's two
CPUs. Performance starts every task beside the plain principal (FR-007a) and matches it, so the
layout needs no rule of its own (spec Assumptions). Unprotected ran every own thread at nice -10
(`raise_on` in the agent's log, `nice_raised` from each supervisor) and back at the launch value
when the run ended (`raise_off`). On GPU compute own work did 1.3% less, the CPU that CedeGrid's
own agent (30–33 m, with its device sampling) took from the GPU tasks' launch threads in the
same cgroup.

| Requirement | Verdict |
|---|---|
| FR-023 F2c, same cgroup, CPU and GPU | CPU: pass, level with by hand. GPU: −1.3%, within CedeGrid's measured own CPU |
| SC-006 where accounts share a CPU cgroup (FR-016's nice raise) | pass: 33 points over by hand's mean (58.1%) |

### GPU F2c: where the 1.3% went (`81aeb30`, `b4ca330`)

The GPU gap was not the shared cgroup's. In the usual layout on 2026-11-23 at 10:32–11:27, three
rounds each, GPU F2c under Performance did 1.1–1.4% less than by hand, and so it did with the
agent moved off the scope once both tasks ran (−1.3%), with a 1 s monitor interval (−2.0%), with
the agent's per-task reads skipped (−1.2%), with the single-process PSS read once every 20
intervals (−1.2%) and with the process scan once every 20 (−1.2%). Once running, own work's
rate was within 0.2% of by hand; the tasks started 0.6–0.8 s after submission against 0.03 s.
The launch traces put 430–450 ms of that between the gate's spawn and its preparation: a GPU
gate waits for a device reading the agent takes after the gate exists, and that came at the
agent's next regular sample.

`b4ca330` runs the agent's next interval early when a GPU launch's supervisor is up, no sooner
than half an interval after the last sample, and the gate now takes only a reading whose time is
at or after its own preparation. At 11:46–11:57, three rounds alternating:

| Arm | Own work against by hand | Last own task start | Rate |
|---|---|---|---|
| by hand | | 0.03 s | 791.6–794.6 per second |
| Performance at `b4ca330` | −0.57% (−0.47 to −0.67) | 0.34–0.37 s | 791.6–793.4 per second |

The gate now waits about 200 ms, to the half-interval floor that keeps the CPU reading usable.
What is left is the start: own work's rate matches by hand.

### The gate set at the merged head (`2f4f335`)

With 001's work through `d2bc6e2` merged, FR-023's rootless gates ran again on 2026-11-23 at
12:10–13:52, three rounds of each arm, the arms rotating, against the same work by hand:

| Shape | Arm | Own work against by hand | The other side | Verdict |
|---|---|---|---|---|
| F2c on CPU | Performance | +1.9% (+1.2 to +2.3) | the second account's rate −4.3% | pass |
| F2c on CPU | Unprotected (rootless: no raise reaches the other account) | +1.0% | −3.0% | pass |
| Own work first on CPU | Performance | −0.0% (−0.6 to +0.3) | −0.8% | pass |
| F2c on GPU compute | Performance | −0.9% (−0.9 to −0.8) | −0.2% | the GPU start (follow-ups) |
| Own work first on GPU compute | Performance | −0.2% | +0.2% | pass |
| Fill on an idle scope | Performance | all eight tasks admitted at 0.5 s in every run | | pass |
| Batch, sixteen tasks | Performance | mean completion 37.7–38.2 s against 59.3–60.7 s by hand (−36%); total 61.5–64.4 s against 60.9–62.1 s | | mean: pass; total: the handoff (follow-ups) |
| VRAM, six 2048 MiB tasks | Performance | all six ran, three at a time; by hand three of six failed to allocate in every run | | pass |
| CedeGrid against CedeGrid on GPU, the second account first | Performance, admit immediately | −25.3%, −25.2%: own work held to one task beside the Performance first-comer, admit immediately ignored there; the first-comer +19.8%, +19.2% | | pass |
| CedeGrid against CedeGrid on GPU, own work first | Performance | −0.1%; the second account's task +0.4% | | pass |

No cap, pause or drain fell on own work in any run (SC-002).

With the owner's go, the RAM shape ran at 14:12–14:40, three rounds alternating: twelve own tasks
of 4096 MiB for 30 s each, more than the host's RAM and swap. CedeGrid ran all twelve, six at a
time, in 64.9–66.9 s with no kill; by hand the kernel killed three of the twelve in every run
(SC-005: pass).

### Install on a clean account (`f181efc`, `45119ad`, `25e9cf2`)

The 003 gate in `specs/003-everyday-cli/native-gates.md` ran on 2026-11-26 on
the Linux x86_64 test host as an existing non-root account, with release files built from the
branch and served on loopback. With an empty `HOME`, `install.sh` installed the pinned 0.2.0
binary into `~/.local/bin` (mode 755, nothing else written to `HOME`) and said the directory was
not on `PATH`. From a tarball with one byte changed it stopped with nothing installed. The
release build's strip step had first failed on Linux with Rust 1.98.1 (`45119ad` fixes it).

On 2026-11-29 the whole gate ran again at `25e9cf2`, which has `cedegrid run`. Steps 1 to 3
passed as before, and a first `cedegrid run` straight after the install started that `HOME`'s
local agent, ran the work and ended `completed` with exit 0, with nothing set up in between
(SC-012: pass).

### 003 gates on the test host (`64a8aa5`, `8d15814`)

On 2026-11-29, before the test host's Linux moved from its NVMe SSD to its HDD, these 003 gates
ran on the SSD (details in `specs/003-everyday-cli/native-gates.md`):

- G5 overhead (SC-003): CPU benchmark 1.0012 and GPU benchmark 0.9957 of bare under `run`:
  pass.
- G4 descendants: forked and daemonized children stop with the run; a setgid program and work
  through the user's service manager are untouched: pass.
- G8 scan cost (SC-009): +7.4% of one core with 10,000 threads of another account: fail. The
  run-queue scan read every thread of each process it visited; `44bfbe8` bounds threads within a
  process.
- T084 pinned contender: the grant kept every CPU because a Yield First run on a node whose
  default is Performance took its share from the node's mode, a breach of Principle II's "modes
  are per job"; fixed for CPU and GPU compute in `c1b0b64` and `19b19f3`.

The remaining 003 gates run on the HDD; CPU and GPU numbers are comparable across the move,
storage-sensitive ones are not.

## Rules for validation runs

- Report these statuses separately:
  - implementation
  - Linux-native rootless execution
  - optional controls
  - multi-node work
  - fault and recovery
  - bounded stress
  - soak
- Uncertain allocations stay reserved until verified reconciliation. Failure injection affects
  only test-owned processes and connections. Unrelated processes are never signalled.
- Use an isolated run directory under the operator's home. Preserve original datasets,
  checkpoints and failed evidence.
- Targets:
  - zero ownership, accounting or result violations
  - matched managed throughput ≥ 90%
  - manager RSS ≤ 512 MiB per node
  - manager CPU ≤ 0.1 logical CPU idle and ≤ 0.5 active
  - decision p95 ≤ 1 s
  - release p95 ≤ 10 s after the decision
  - protected post-yield p99 ≤ 1.20× baseline
  - coordinator recovery ≤ 60 s
  - node rejoin ≤ 90 s
- Report detection, drain, termination and release separately. Insufficient samples are
  inconclusive. Higher CPU utilization alone is not a speedup.
- A process's work per CPU-second can sit on one of two levels about 1% apart by its memory
  layout alone, which its argument and environment lengths move. Compare arms only over tasks
  whose layouts were spread: `tools/aggressive_gates.py` pads each hashing task's arguments by a
  random length and records the lengths as `layout_pads`.
- Diagnostic arms are labeled as such and are never a gate's result. `tools/aggressive_gates.py`
  offers `--agent-outside`, `--monitor-ms`, `--diagnostic-scan-every` and
  `--diagnostic-single-pss-every` and `--diagnostic-task-reads`, and for the plain arm
  `--plain-late` (in own work first, the last tasks start 1 s after the second account arrives,
  as CedeGrid starts the tasks beyond the idle scope's capacity), `--plain-spread` (each task
  pinned to one CPU, round the scope) and `--plain-release` (with `--plain-spread`, each task back
  on the whole scope that many seconds after it starts). The last three set
  `CEDEGRID_DIAGNOSTIC_PROCESS_SCAN_EVERY` (the agent scans processes once every that many
  intervals and carries stale principals between scans), `CEDEGRID_DIAGNOSTIC_SINGLE_PSS_EVERY`
  (it reads a single-process run's PSS once every that many intervals and estimates between, as
  for larger families) and `CEDEGRID_DIAGNOSTIC_TASK_READS` (comma-separated per-task reads it
  skips: `affinity`, `rss`, `clock`, or `all` for no per-task usage), and
  `--diagnostic-launch-trace` sets `CEDEGRID_DIAGNOSTIC_LAUNCH_TRACE=1` (the agent, its
  supervisors and gates log the wall-clock time of each launch stage). None is an operator
  setting, and none has any effect unless set.
- Every run manifest records:
  - the exact source and environment
  - seeds and worker counts
  - time bounds and scope
  - raw measurements and cleanup
- After a failure or a scoped change, rerun only the affected checks and append the results.

See [comparison](comparison.md) and the [soak and pressure harness](soak-harness.md) for the
tools, and [guarantees](guarantees.md) for the support boundary.

### 003 gates on the test host's HDD (`b316b5d`, `90d28a8`, `988f2bd`)

On 2026-11-30 the remaining 003 gates ran on the test host's Linux, now on its HDD (kernel 7.0;
details in `specs/003-everyday-cli/native-gates.md`):

- G8 scan cost (SC-009): +2.96% of one core with 10,000 threads of another account: pass.
- Pinned contender (T084) and thread-ID calls (T085, both identity paths): pass.
- G1 to G3 (SC-004): Tracked gives back 94% to 97% of Full's amount, with a median response
  within one monitor interval of Full's: pass.
- G5 (SC-003, SC-005): `run` at Full and at Tracked within 1.2% of bare and within 0.5% of each
  other, on CPU and GPU: pass.
- G6: start-at-grant became the default (`ddaf44d`, `988f2bd`). G7: the idle class did not slow
  GPU work on kernel 7.0; the GPU default stays off until a 5.15 kernel is measured.
- Contended-CPU placement (SC-013): the contender's p99 equals its p99 beside a fixed allocation
  in every run. Cores came back in two moves after each stop until `52ec12a`; since then the step
  count is 11 or 12 against 10 switches, the extra changes being real readings of the contender.

### Release head on the test host and the shared GPU server (`44ff780`)

On 2026-12-01 every 003 host gate ran again on `44ff780` (details in
`specs/003-everyday-cli/native-gates.md`): G8, the pinned contender, the thread-ID calls, G5 (CPU
and GPU), G7 and the CPU first-come floor pass; contended-CPU placement passes its p99 and step
bounds, though in one on phase own threads stayed on one of the contender's CPUs. G1 to G3 pass on
medians of three or four runs: Tracked trails Full by 0.11 s beside the second account and 0.20 s
in the same session, giving back 96% and 97% of Full's amount. Beside the second account in
Neutral, a wide start gives own work 3.6% more than a start on the grant, with the contender within
0.8%. On the shared GPU server (001 T623), read-only, `fe2bb7d` runs on the FUSE (mergerfs) home:
`doctor` with no configuration passes, and `run -- sleep 2` runs at the Tracked level and exits 0.
There, on `44ff780`, `observe` held CPU admission on unknown scoped telemetry.
