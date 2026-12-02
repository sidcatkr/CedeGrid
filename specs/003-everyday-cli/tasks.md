---

description: "Task list for the everyday CLI"
---

# Tasks: Everyday CLI for a Single User and Host

**Input**: Design documents from `specs/003-everyday-cli/`

**Prerequisites**: [plan.md](plan.md), [spec.md](spec.md), [research.md](research.md),
[data-model.md](data-model.md), [contracts/](contracts/), [quickstart.md](quickstart.md)

**Tests**: required. Policy, telemetry, supervision and protocol changes start with a failing
test (constitution VI). Hardware claims rest on the native gates in `native-gates.md`.

**Organization**: by user story, in priority order. US1, US2 and US6 are P1; US3, US4 and US7
are P2; US5 is P3. Implementation starts on its own branch after 001 is merged into `dev`, and
only when the user says so.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: can run in parallel (different files, no dependency on an unfinished task).
- **[Story]**: the user story the task belongs to.

## Phase 1: Setup

- [X] T001 Add `ratatui = "0.30"` and `crossterm = "0.29"` to `[dependencies]` in Cargo.toml, with a one-line justification comment (research R11). Confirm `cargo +1.88.0 check --locked --all-targets` and the Windows client check still pass with the full dependency tree.
  - *Done (2026-11-30):* both are in Cargo.toml with the justification comment (R11), with ratatui's default features off; `cargo +1.88.0 check --locked --all-targets` passes. The Windows client check no longer applies: Windows is out of 0.3.0.
- [X] T002 [P] Write specs/003-everyday-cli/native-gates.md with exact commands, requirements and pass criteria for these gates. Any host change a gate needs requires the user's approval first.
  - *Done (2026-11-30):* native-gates.md has exact commands and pass criteria or decisions for G1 to G8, the pinned contender, the thread-ID calls, contended-CPU placement and the clean-account install; G4, G5's SC-003 and the install gate have passed, and the others run on the test host when it is back.
  - G1: Full and forced Tracked side by side on one host.
  - G2: a same-cgroup contender.
  - G3: a cross-cgroup contender.
  - G4: descendants (fork, daemonize, setuid program, work outside the tree).
  - G5: overhead.
  - G6: thread-pool launch strategies.
  - G7: GPU utilization under CPU contention with and without SCHED_IDLE.
  - G8: evidence scan cost.
- [x] T003 [P] Add config keys in src/config.rs, each under `#[serde(default, deny_unknown_fields)]` and validated in `Config::validate`; tests first in tests/configuration.rs.
  - *Done (2026-11-29):* all five keys exist: `local.idle_exit_s`, `logs.max_bytes`, `logs.keep`, `evidence.max_threads_per_interval` and `bottleneck.window_intervals`, each validated with tests in tests/configuration.rs.
  - `local.idle_exit_s`: default 600, at least 1. *(Done 2026-11-29: `LocalConfig`; a local agent's file goes over the local defaults, and the agent exits after this long with no run that is not over.)*
  - `logs.max_bytes`: default 67108864, at least 1048576.
  - `logs.keep`: default 3, 1–100.
  - `evidence.max_threads_per_interval`: default 4096, at least 64.
  - `bottleneck.window_intervals`: default 10, 2–1000.
  - *In part (2026-11-29):* `[logs]` (`LogsConfig`) with `max_bytes` and `keep`, both safe, validated in `Config::validate` and tested in tests/configuration.rs; the supervisor takes them from the run's configuration through `SupervisorOptions.logs`.

## Phase 2: Foundational (blocks every story)

- [x] T004 [P] Test first in tests/task_schema.rs: exporting `src/task_schema.rs` reproduces tests/contracts/task-schema.json byte for byte, and every field has a JSON name, CLI flag, Python name and TypeScript name (SC-002). It fails before T005.
  - *Done (2026-11-26, `1eef4c9`):* `tests/task_schema.rs` holds the fixture to `task_schema::export()` byte for byte and checks every field's names, flags and one-sentence help.
- [ ] T005 Implement src/task_schema.rs with every field in contracts/task-schema.md, including `threads` ("`auto` or absent") and `gpu` ("a device index or `auto`"), and write tests/contracts/task-schema.json.
  - *In part (2026-11-26, `1eef4c9`):* `src/task_schema.rs` and the fixture list every current field, 006's opt-ins included; `threads` and `gpu` join the schema, the wire and both SDKs with their behaviour (T024/T025, item 10), so no field ships without its effect.
  - *`threads` (2026-11-29):* in the schema, the fixture, `LaunchRequest.threads`, `run --threads auto` and both SDKs; any agent sets `OMP_NUM_THREADS`, `MKL_NUM_THREADS` and `OPENBLAS_NUM_THREADS` to the CPUs it may use at launch where the run's environment does not set them. `gpu` waits for the user's answer on the GPU group.
- [x] T006 [P] Python: test python/tests/test_task_schema.py, comparing `command_task` parameters with the fixture. Add `threads` and `gpu` to python/cedegrid/client.py.
  - *Done for today's fields (2026-11-26):* `python/tests/test_task_schema.py` compares `command_task`'s parameters with the fixture; `threads` and `gpu` follow with T005.
- [x] T007 [P] TypeScript: test npm/tests/task-schema.test.ts, comparing `CommandOptions` and `commandTask` output with the fixture. Add `threads` and `gpu` to npm/src/client.ts.
  - *Done for today's fields (2026-11-26):* `COMMAND_TASK_FIELDS` in `npm/src/client.ts`, checked against `CommandOptions` at compile time and against the fixture in `npm/tests/task-schema.test.ts`.
- [ ] T008 Test first in tests/run_cli.rs:
  - the socket directory is mode 0700 and owned by the user, or the agent refuses to listen;
  - a peer with another UID is refused (peer-credential check);
  - a second agent start finds the namespace lock and connects;
  - a local agent exits after `local.idle_exit_s` with no runs;
  - a cluster-mode agent serves the socket and never idles out.
  - *In part (2026-11-30):* the directory (`the_socket_is_private_and_later_runs_reuse_the_agent`, and `a_socket_directory_open_to_others_is_refused`: `run` exits 4 and the agent refuses to listen in a 0755 directory, leaving its mode), the peer UID (`a_peer_of_another_user_is_refused` in src/agent/local.rs, with the served user replaced, since a test cannot connect as another user), the namespace lock (`concurrent_first_runs_share_one_agent`) and idle exit (`a_local_agent_exits_when_idle_and_removes_its_socket`). Q1 (2026-11-30): a holding System mode unit serves the socket on demand (contracts/local-agent.md item 2): `an_agent_serves_a_socket_it_was_handed_and_leaves_it` (tests/run_cli.rs) and the container test `a_holding_unit_serves_the_members_run` (tests/system_mode.rs). A cluster agent still does not serve the socket in 0.3.0.
- [ ] T009 Implement src/agent/local.rs per contracts/local-agent.md: socket location, peer-credential check, namespace lock and idle exit, plus the requests `run`, `ps`, `logs`, `stop`, `top` and `explain`.
  - *In part (2026-11-29):* socket location (runtime, then home state), 0700 directory, peer UID check, namespace lock, idle exit, and `run`, `ps`, `logs`, `stop [force]` and `top`; `explain` is `run --explain` on the client. Q1: a System mode unit still holds its cgroups without a cluster configuration (005 T022's contract); since 2026-11-30 it also binds the home state socket and starts the local agent in the unit when a client waits on it, so `run` gets the System mode level there. Beside a cluster agent, `run` starts a rootless local agent; `run` looks at the runtime socket, then the home state one.
- [x] T010 [P] Test first in tests/control_level.rs, with fake cgroup and user-manager roots:
  - Full only when `systemctl --user` answers and the manager delegates `cpu` and `memory`;
  - any error gives Tracked with a one-sentence reason;
  - `CEDEGRID_TEST_FORCE_TRACKED=1` forces Tracked;
  - `contenders_share_cgroup` is `yes`, `no` or `unknown`.
  - *Done (2026-11-26):* `tests/control_level.rs` with a fake cgroup root: Full only with an answering manager holding cpu and memory, Tracked with its reason otherwise, and `contenders_share_cgroup` from `user.slice`'s subtree control; `CEDEGRID_TEST_FORCE_TRACKED=1` forces Tracked.
- [ ] T011 Implement src/control_level.rs (research R2) and add the level and its reason to the run record and the snapshot.
  - *In part (2026-11-26):* `src/control_level.rs` (`detect_now`, `Detected`), with System mode as a third level (Session 2026-11-26), and doctor's checklist line; the run record and the snapshot take it with `run`.
- [ ] T012 [P] Test first in src/agent/logs.rs unit tests:
  - a writer faster than the disk is never blocked;
  - logs rotate at `logs.max_bytes`, keeping `logs.keep` files;
  - the latest output is always kept;
  - dropped chunks are counted.
  - *In part (2026-11-29):* the capture is the supervisor's, so these are `capture_tests` in src/supervision/unix.rs: a stalled disk never blocks the reader and the latest output is kept; files rotate at `max_bytes`, at most `keep` of them; a refused reservation reads the rest and counts it as dropped. `CaptureCharge::settle_rotation` has its ledger test in src/publication.rs, and `logs` across rotations its test in src/agent/local.rs.
- [ ] T013 Implement src/agent/logs.rs (research R10).
  - *In part (2026-11-29):* in the supervisor's capture (src/supervision/unix.rs). Each stream's reader drains the pipe into a 4 MiB backlog that drops its oldest chunk when full, and a writer rotates `stdout.log` and `stderr.log` to `.1` and on, charging each file to the spool: a rotation moves the charges, the removed file's becoming the new file's reservation, and what stays unused is released when the capture ends, after the files and the directory are synced. `logs` finds a reader's file by inode, reads on through newer files and reports `stdout_lost`/`stderr_lost`. The streams stay two files in the attempt directory, so the job's stdout and stderr stay apart (R10 as built, 2026-11-30); `ps`, `logs` and `run --json` name that directory as `log`.

## Phase 3: User Story 1 - Run a script with one command (P1)

**Goal**: `cedegrid run` starts work through the local agent with no setup (FR-001–FR-009).

**Independent test**: quickstart scenario 1. A fresh account runs `cedegrid run -- <cmd>`, and
the run appears in `ps` within 5 s and finishes like a bare run.

- [x] T014 [P] [US1] Test first in tests/run_cli.rs: with no state, `cedegrid run -- <cmd>` starts the agent, the run passes the same launch-barrier records as an SDK task (reserved, prepared, authorized), and the job's exit code is returned. The run appears in `ps` within 5 s (SC-001). The job is an ordinary process: the gate executes it in place as the supervisor's child, with no interposer, preload or container (FR-006).
  - *Done (2026-11-29):* `a_first_run_starts_the_agent_and_returns_the_jobs_exit_code` in tests/run_cli.rs (the run in `ps` within 0.34 s; exit code 7 returned).
- [ ] T015 [P] [US1] Test first in tests/run_cli.rs:
  - `run --help` lists a flag for every schema field;
  - `--from-json` uses the job JSON, and flags override its fields;
  - `--json` prints `{"run_id", "control_level", "control_reason", "effective", "log"}`.
  - *In part (2026-11-30):* `--from-json` in src/run.rs and src/run/scope.rs: an SDK task or a job with one task; flags, then the job, then the per-job entry, with `job_json` as the source `--explain` names (`a_job_json_runs_with_its_fields_and_flags_override_them` in tests/run_cli.rs, `a_job_json_sits_between_the_flags_and_the_entry` in tests/per_job.rs). The help flags test is `run_has_a_flag_for_every_schema_field_with_one`; `log` waits for R10's single file.
- [x] T016 [P] [US1] Test first in tests/run_cli.rs: the working directory, PATH, the venv or conda variables and `CUDA_VISIBLE_DEVICES` reach the job. No environment value appears in state, logs, reports or `ps --json` (FR-009).
  - *Done (2026-11-29):* `the_job_gets_the_callers_directory_and_environment` and `no_environment_value_is_written_to_state_logs_or_ps`; `CUDA_VISIBLE_DEVICES` stays the agent's: empty for a run with no GPU, the chosen device with `--gpu`.
- [x] T017 [US1] Implement src/run.rs and src/run/client.rs:
  - *Done (2026-11-29):* `src/run.rs`; the agent's last 10 log lines on exit 4.
  - parse the generated flags;
  - connect, or start `cedegrid agent --local` and wait up to 3 s; on failure show the agent's log tail and exit 4;
  - submit the task and print the run record.
  - *In part (2026-11-29):* `src/run.rs` parses one flag per schema field except `--task-id`, `--no-escape` (always on) and `--input-artifact`, plus `--mode [RESOURCE=]MODE` and the 006 options with their confirmations as the SDKs send them; refused flags exit 3 and an agent that does not start exits 4, with the catalog code kept in `--json` errors. `--gpu`, `--threads` and the agent's last 10 log lines on exit 4 followed the same day.
- [x] T018 [US1] Implement src/run/env.rs: pass values at launch only, and record names only.
  - *Done (2026-11-29):* values reach the job only through the supervisor's pipe and the gate's request in memory; spec and journal keep names only.
- [x] T019 [US1] Wire `run` into src/main.rs after the hidden dispatch, which stays first.
  - *Done (2026-11-29):* `Run`, `Ps`, `Logs`, `Stop` and `Top` dispatch after the hidden dispatch and the root refusal.
- [x] T020 [P] [US1] Test first in tests/run_cli.rs:
  - *Done (2026-11-29):* tests in tests/run_cli.rs: closing the viewer, `logs -f`, Ctrl-C once and twice, `-d`.
  - closing the viewer leaves the run running, and `logs -f` reattaches;
  - Ctrl-C once drains; Ctrl-C twice force-stops verified processes only;
  - `-d` detaches;
  - `--tty` gives the job a terminal.
- [x] T021 [US1] Implement src/run/view.rs, and `--tty` in src/agent/local.rs (FR-015, FR-016).
  - *Done (2026-11-29):* the viewer is `follow`/`follow_to` in src/run.rs. `run --tty` asks the agent for a terminal: the supervisor opens a pseudo-terminal, gives the gate the slave as its standard error, and the gate gives it to the workload for all three streams and makes it the controlling terminal in its own session; the master is captured as the run's one output stream. Test `a_tty_run_gets_a_terminal`.
- [x] T022 [P] [US1] Test first in tests/run_cli.rs: a script that imports the SDK receives resource targets, the allowance and drain under `run` exactly as an SDK task does.
  - *Done (2026-11-29):* `an_sdk_script_under_run_sees_its_context_and_the_drain`.
- [x] T023 [US1] Give local runs the same worker context as SDK tasks in src/agent/local.rs and src/agent/service.rs.
  - *Done (2026-11-29):* a local run takes the one launch path (FR-003), so it gets the same context: `CEDEGRID_CONTEXT`, the drain and resource-target files, the supervisor socket and token, and the attempt identity variables, checked on a `run` of a script printing them.
- [ ] T024 [P] [US1] Test first in tests/run_cli.rs: `--gpu N` uses device N if admission allows; `--gpu auto` picks the least-loaded admitted device; with no admitted device the run is refused.
- [ ] T025 [US1] Implement GPU selection in src/run.rs through the agent's admission (FR-027).
  - *In part (2026-11-29):* `run --gpu N|auto` picks the device from the agent's `top` GPU list (index N, or the most free memory among devices whose use is known), reserves `--gpu-vram-mib MIB` on it (0 by default), and refuses with exit 3 when no device fits; admission then holds or starts the run as for any GPU task. The schema's `gpu` field for SDK tasks waits for the user's decision on the GPU group (start-time placement).

## Phase 4: User Story 2 - See and control own runs (P1)

**Goal**: `ps`, `logs`, `stop` and `top` (FR-010–FR-014).

**Independent test**: quickstart scenario 3, plus `stop` refused on another user's run.

- [ ] T026 [P] [US2] Test first in tests/run_cli.rs:
  - `ps` shows state, mode, control level, usage, step and reason, and flags, also with `--json`;
  - `logs <run> -f` follows;
  - `stop` drains, then ends through verified processes; `stop --force` skips the drain;
  - `stop` on another user's run exits 3;
  - no process outside the run is signaled (SC-006);
  - `logs --json` and `stop --json` print the contract shapes (FR-008).
- [x] T027 [US2] Implement `ps`, `logs` and `stop` in src/run.rs and their agent requests in src/agent/local.rs.
  - *Done (2026-11-29):* `ps` (state, CPU with granted cores, RAM, step, exit; `--json` with modes, usage, steps, granted cores and flags), `logs [-f] [--json]`, `stop [--force] [--json]`, run ID prefixes.
  - *In part (2026-11-29):* `ps` with state and how each run ended, `logs [-f]`, `stop [--force]` (a `Terminate` line to the supervisor, which sends TERM at once and KILL after the grace, also ending a drain already under way). `ps` still lacks modes, control level, usage, step and flags.
- [X] T028 [P] [US2] Test first in tests/run_cli.rs: `top --json` has host resources, runs, steps and reason codes; `--follow` prints one snapshot per interval; `NO_COLOR` is honored.
- [X] T029 [US2] Implement src/top.rs with ratatui and a style module shared with the setup interface.

## Phase 5: User Story 6 - Give capacity back without privileges (P1)

**Goal**: Full and Tracked as primary paths on every launch path (FR-040–FR-055).

**Independent test**: quickstart scenarios 5 and 6, and gates G1–G4.

Ownership tests come first, in tests/tracked.rs (Linux; the verification logic takes injected
readers, so it is also tested off Linux):
- [ ] T030 [P] [US6] Test first: the pidfd is opened before the parent chain is read (order recorded through the injected opener and reader).
- [ ] T031 [P] [US6] Test first: liveness is checked through the pidfd after the reads. A process that exits between the reads never joins the verified set.
- [ ] T032 [P] [US6] Test first: a descendant whose real, effective, saved or filesystem user or group ID differs from the run's never joins. A member that changes IDs leaves the set.
- [ ] T033 [P] [US6] Test first (SC-006): every signal to a member goes through its pidfd. A member's dead pidfd yields no signal, and the actuator API has no numeric-PID path.
- [ ] T034 [P] [US6] Test first: an unrelated same-user process and work started through another daemon are never acted on. A daemonizing descendant stays in the tree.
- [ ] T035 [P] [US6] Test first: orphans are reaped through their pidfds, and their rusage is added to accounting with live sums and `cutime`/`cstime`.

Then the implementation:
- [ ] T036 [US6] Implement src/supervision/tracked.rs (research R3): `PR_SET_CHILD_SUBREAPER` before EXEC, the tree walk, member verification, reaping and accounting.
  - *Exists in part (converge, 2026-11-26):* the subreaper, tree walk, verified families and reaping are in `src/supervision/unix.rs` (001 FR-088); check them against T033–T035's tests rather than writing `tracked.rs` anew.
- [ ] T037 [US6] Implement src/supervision/full.rs: a transient scope through the user manager, with its subtree handed to the cgroup backend (research R2).
  - *In part (2026-11-29):* in `src/agent/full.rs`, with one scope per local agent rather than one per run. Where the host gives Full, `cedegrid agent --local` replaces itself, before any thread starts and after a bounded probe scope, with `systemd-run --user --scope --quiet --collect --property=Delegate=yes --unit=cedegrid-agent-<nonce>.scope -- <the same command>`. The re-run checks that it sits in exactly that scope of its own manager, moves into `<scope>/agent`, passes cpu and memory (and pids) down and makes `<scope>/jobs`, which becomes the cgroup backend's delegated root with Full's controls, as in a System mode unit (`jobs_settings`). Supervisors and gates start from the agent as before, so the gate's PID relationship and the launch barrier are unchanged; the gate's self-join crosses only the user-owned scope. Any failure leaves the agent Tracked with its reason. Tests: `agent::full::tests` (scope names, the command, which cgroup is accepted, which delegated root the backend gets) and `a_full_run_lands_in_the_managers_scope_under_the_backends_cpu_weight` in tests/run_cli.rs (Linux; skipped where `systemctl --user` does not answer or cpu and memory are not delegated). Waits for native evidence (G1); research R2 still names one scope per run.
- [ ] T038 [US6] Select the level for every launch path (run, SDK tasks, cluster assignments) in src/agent/service.rs and src/agent/launch.rs:
  - the Tracked one-line notice;
  - `--require-containment` refuses (exit 3);
  - labels in `ps`, `top` and `doctor`.
  - *In part (2026-11-29):* every agent records its level once at start (`agent::full::select`, `control_level::agent_level`): System in a unit; Full in its scope, or on a configured subtree that opens; else Tracked. `core_lever`, the `run` reply and the local socket's new `level` request read it. `run` asks the agent before it submits, prints the one-line Tracked notice (`control_level::tracked_notice`), and `--require-containment` refuses Tracked with `ERR_CEDEGRID_CONTAINMENT_REQUIRED` and exit 3; such a run also takes no rootless fallback. Cluster agents keep their configured backend and only record its level. The labels in `ps`, `top` and `doctor` are still to come (`doctor` shows the host's detection).
- [x] T039 [P] [US6] Test first in tests/tracked.rs, for the affinity actuator:
  - *Done (2026-11-29):* topology tests (whole cores, SMT siblings together, GPU-local CPUs first), `core_tests` (own masks, reversible, bounded), and the Linux test `the_core_lever_holds_every_thread_and_leaves_the_runs_own_masks`.
  - whole physical cores, SMT siblings together;
  - the GPU's NUMA-node cores kept;
  - every thread checked each interval;
  - reversible;
  - a process that changed its own mask reported, not overridden.

  Each call follows Principle I's thread-ID rule (constitution 5.0.0, research R4); its own tests are T074–T077.
- [x] T040 [US6] Implement the affinity actuator in src/supervision/tracked.rs (research R4), with every per-thread call made through T078's thread-ID call.
  - *Done (2026-11-29):* `CoreHold` in src/supervision/unix.rs through `thread_id_call`, run only for `core_lever` requests at a local Tracked agent.
  - *Scope (converge, 2026-11-26):* the lever is a launch request flag only `run` sets (001 FR-091); the actuator applies `Decision.granted_cores` and never runs for SDK or cluster tasks.
  - *In part (2026-11-29):* `LaunchRequest.core_lever`, set by `run`; a local agent on Linux at the Tracked level reports `AllocationFacts.cpu_cores` from `src/telemetry/topology.rs` (whole cores with SMT siblings together, the GPU's local CPUs first) and sends each interval's `granted_cores` to the supervisor as a `cores` line; the supervisor (`CoreHold` in `src/supervision/unix.rs`, beside 006's thread-ID call) moves threads on its own masks, leaves a thread that set its own mask and reports it once, and never touches again a thread whose identity check failed. Tests: `core_tests` and `the_core_lever_holds_every_thread_and_leaves_the_runs_own_masks` (Linux).
- [x] T041 [P] [US6] Test first in tests/runqueue.rs, with a fake `/proc`:
  - per-thread `run_delay` deltas are summed by UID;
  - exited threads are dropped, so no change is negative;
  - the scan is bounded by `evidence.max_threads_per_interval`, with rotation.
  - *Done (001 thread, `bdd6ec3`, 2026-11-26):* run-queue wait and allowed CPUs read from a fake `/proc` in `src/telemetry/runqueue.rs`'s tests and `tests/contention.rs`.
- [x] T042 [US6] Implement src/telemetry/runqueue.rs and add per-principal wait to the snapshot (research R7).
  - *Done (001 thread, `bdd6ec3`, 2026-11-26):* `src/telemetry/runqueue.rs`; `PrincipalUsage.cpu_wait_millicores` and `allowed_cpus` in the snapshot, bounded by `[evidence] max_threads_per_interval` (4096).
- [x] T043 [US6] Test first in tests/contention.rs, then implement in src/contention.rs: wait marks a principal as contending for the probe of 001 FR-021 and FR-072. A waiting user whose CPU use does not grow after a yield is recorded as satisfied. With hidden process details, the host-level signal goes through the same probe, with a `doctor` note.
  - *Done (001 thread, `bdd6ec3`, 2026-11-26):* wait marks a principal as contending for the probe (001 FR-091, T637).
- [ ] T044 [P] [US6] Test first in tests/tracked.rs and tests/contention.rs, for SCHED_IDLE:
  - only for Yield First with same-cgroup contenders;
  - never for GPU runs by default;
  - set before EXEC for the whole tree;
  - a mode raise needs a restart;
  - the starved flag carries its duration.

  Also: autogroup is used only when the tasks sit in the root CPU cgroup, and is off by default.
  - *In part (2026-11-29):* the decision as a unit test in `src/agent/launch.rs` (Opportunistic, CPU mode Yield First under the node cap, no GPU, Tracked, contenders in the same cgroup), and `a_run_started_in_the_idle_class_has_it_in_every_process` (Linux, `tests/supervision.rs`): the leader, a child and a grandchild show `SCHED_IDLE` in `/proc/<pid>/stat`, with `cpu.sched_idle` evidence. Left: the starved flag, the mode-raise reason code, autogroup, and a Linux run of the test.
- [ ] T045 [US6] Implement SCHED_IDLE and autogroup in src/supervision/tracked.rs (research R6).
  - *Starved flag (2026-11-29):* a run whose `cpu.sched_idle` evidence is applied, whose leader is runnable and whose CPU is under 50 millicores is flagged `{"kind": "starved", "since_unix_ms"}` in `ps --json` and `top` until it gets CPU again. Autogroup stays off.
  - *In part (2026-11-29):* SCHED_IDLE, beside `cpu.placement` in `src/supervision/unix.rs`. The agent decides once at launch (`sched_idle_wanted`, mode from `system_mode::job_modes`, level detected once per agent); the flag goes through `SupervisorSpec`, `SupervisorOptions` and `GateSetup`; the gate sets it before EXEC and the supervisor reads it back as `cpu.sched_idle` evidence. Best effort: a refused call, or a run in its own cgroup leaf, starts without it. Never undone, so a mode raise needs a restart (`docs/guarantees.md`). Left: the starved flag with its duration, a `sched_idle_kept` reason beside `launch_nice_kept` (policy), and autogroup nice, left out and off by default.
- [X] T046 [P] [US6] Test first in tests/contention.rs: no thread count or priority is ever raised. `below_fair_share` carries the reason, such as the contender's thread count. In a shared CPU cgroup, Neutral and Performance correct their core count from measured usage (FR-051).
  - *Done (2026-11-30):* the agent fills `cpu_cgroup_shared` for a Tracked run the lever holds where other users share its CPU cgroup (`shares_cpu_cgroup` in src/agent.rs, test `only_a_tracked_lever_run_beside_sharing_users_shares_its_cpu_cgroup`); Full and System runs never take it.
  - *In part (001 thread, 2026-11-29):* the shared-cgroup correction for Neutral (FR-051; Performance and Aggressive keep every core, as FR-051 says), behind `AllocationFacts.cpu_cgroup_shared`, which the agent fills from `contenders_share_cgroup`.
  - *In part (001 thread, `bdd6ec3`, 2026-11-26):* the policy half: `below_fair_share` with its reason and no raised thread count or priority, in `tests/contention.rs`; the agent half waits for the core lever.
- [X] T047 [US6] Implement fair-share reporting and the shared-cgroup correction in src/policy/ and src/agent/service.rs (research R8).
  - *Done (2026-11-30):* with T046's agent fill, the correction runs end to end: the policy corrects a Neutral lever run's cores from measured use when the fact is set.
  - *In part (001 thread, `bdd6ec3`, 2026-11-26):* the policy half: fair-share reporting in `src/policy/`; the agent side in `src/agent/service.rs` waits for the core lever.
- [X] T048 [P] [US6] Test first in tests/tracked.rs, for Tracked RAM: no cap and no address-space limit; hints start one hint deadline earlier; a drain checkpoints and resumes when available memory clears the floor for the calm window.
- [X] T049 [US6] Implement Tracked RAM handling (research R9).
  - *Done (001 thread, 2026-11-29):* policy side, tests in `tests/tracked_ram.rs`; the agent fills `AllocationFacts.tracked` from the detected level.
- [x] T050 [US6] The `granted_cores` worker event (contracts/worker-events.md): tests first in Rust, Python and TypeScript with the contract fixture, then implementation in src/actuation.rs, python/cedegrid/worker.py and npm/src/.
  - *Done (2026-11-29):* `granted_cores` and `granted_cpus` in the target file (`TargetChannel::publish_granted`, written by the supervisor's `cores` handling), `granted_cores()` / `on_granted_cores` in Python and `grantedCores()` / `onGrantedCores` in TypeScript, fixture cases TF-09 and TF-10. *Full level (2026-11-30):* without the lever, a supervisor whose backend has a cgroup leaf publishes the leaf's grant once per duty period when it changes (`LaunchBackend::granted_cores`, `kernel::cgroup_cpu_grant`: the smallest `cpu.max` up the tree in whole cores, at least one, over `cpuset.cpus.effective`); the count may be below the CPU count, so the SDKs accept a count up to the number of CPU IDs (TF-11).

Native gates and docs:
- [X] T051 [US6] Gate G1: Full and forced Tracked side by side on the same host; record the evidence in specs/003-everyday-cli/native-gates.md. Pass: Tracked gives CPU back within one monitor interval of Full and gives back at least 90% of Full's amount (SC-004), and the worker gate stays under the launch barrier with Full's transient scope.
  - *Done (2026-11-30):* with the second account's contender, over four runs (`b316b5d`, three at `90d28a8`) and once at `988f2bd`: Tracked gives back 94% to 97% of Full's amount, and its median response is within one monitor interval of Full's (0.72 s against 0.56 s); at Full the run sits in a leaf of the agent's scope.
- [X] T052 [US6] Gate G2: a same-cgroup contender, started from the run's own session with Tracked forced (no host change). Pass criteria as T051 (SC-004).
  - *Done (2026-11-30, `b316b5d`):* with a contender from the run's own session, Tracked gives back 104% of Full's amount and responds sooner (1.26 s against 6.6 s).
- [X] T053 [US6] Gate G3: a cross-cgroup contender under a second account. Creating an account is a host change that needs the user's approval. Pass criteria as T051 (SC-004).
  - *Done (2026-11-30):* the same runs as T051, whose contender is the second account in a CPU cgroup of its own.
- [X] T054 [US6] Gate G4: descendants (fork, daemonize, setuid program, work outside the tree).
- [X] T055 [US6] Gates G6 and G7: measure both thread-pool launch strategies and set the default; measure GPU utilization under CPU contention with and without SCHED_IDLE before changing the GPU default.
  - *In part (2026-11-30, `b316b5d`):* G6 measured: an OpenMP pool started on the grant does 30% more than one started wide and moved (557 against 426 rounds/s), so the default becomes start-at-grant; the policy grants a prepared lever run (`ddaf44d`) and 002 makes the supervisor start on it, then G6 runs again. G7 measured: the idle class kept the GPU rate at or above the default beside same-cgroup CPU load on kernel 7.0, but the default stays off for GPU runs until it is measured on a 5.15 kernel.
  - *G6 default (2026-11-30):* start-at-grant, per research R5's record: the agent's no-wait grant (`expected_start_grant` in src/agent/service.rs), the `EXEC [cpus]` go line and the gate's mask (src/supervision/unix.rs), and the `CEDEGRID_THREADS_AUTO` marker for the thread-count variables. Tests: `the_go_line_carries_the_start_cores_or_nothing`, `a_run_starts_on_the_grant_it_got_before_authorization` (tests/managed_supervision.rs, Linux) and `a_lever_run_starts_on_its_grant` (tests/run_cli.rs, Linux). G6 and start latency rerun on the test host. *Contended (2026-11-30):* the start grant is recorded in the agent's policy (`seed_granted_cores`, `core_lever::a_started_runs_grant_holds_while_its_use_is_unknown`), and a run starts wide beside another account's own CPU cgroup on its grant (`starts_wide`, `start_tests`), per research R5.
  - *Done (2026-11-30):* G6: start-at-grant is the default (30% faster for an OpenMP pool started on eight E-cores; within 2% to 4% of a wide start under contention through `run`, with no start-time cost), built in `ddaf44d` and `988f2bd`. G7: no harm from the idle class on kernel 7.0, but the GPU default stays off until a 5.15 kernel is measured.
- [X] T056 [US6] Update docs/guarantees.md with the generic description:
  - Full and Tracked; Tracked is not containment;
  - the one-core limit across cgroups;
  - the fair share is not a guarantee;
  - work outside the tree is not tracked;
  - the optional linger and delegate setup.

## Phase 6: User Story 3 - Per-job settings and explain (P2)

**Goal**: per-job entries, profiles, precedence and `--explain` (FR-020–FR-026).

**Independent test**: quickstart scenario 4.

- [X] T057 [P] [US3] Test first in tests/run_cli.rs: lookup relative to the nearest `cedegrid.toml`, searching up to the home directory; `--` commands keyed by the first argument after the interpreter; the nearest file wins.
- [X] T058 [P] [US3] Test first in tests/run_cli.rs:
  - precedence: flags, then per-job, then global, then defaults;
  - `--explain` names a source for every field (SC-007);
  - `-p` and `--no-setup`;
  - `--save` writes names only, and `--save-env` writes values;
  - floors, the node cap and margins are refused in entries;
  - a per-job mode above the cap runs at the cap and says so;
  - `--explain --json` and `setup --json` print the contract shapes (FR-008).
- [X] T059 [US3] Implement src/run/scope.rs.
- [X] T060 [US3] Implement `cedegrid setup <script>` with a per-job scope in src/setup.rs and src/setup/interface.rs, showing floors, the cap and margins read-only, with comment-preserving writes.

## Phase 7: User Story 4 - A clearer setup interface (P2)

**Goal**: grouped sections, a side pane and in-place values (FR-030–FR-033).

**Independent test**: setup on a terminal, with `NO_COLOR`, and non-interactively.

- [X] T061 [P] [US4] Test first in tests/cli.rs, rendering to ratatui's test backend:
  - the header, the three sections, and the side pane with this host's numbers;
  - values change in place with the left and right keys (FR-031);
  - caution marking and the separate confirmation;
  - `NO_COLOR` and non-terminal behavior unchanged.
- [X] T062 [US4] Reimplement src/setup/interface.rs with ratatui and crossterm, sharing its style module with src/top.rs (the style is `src/tui_style.rs`; the pty tests replay the screen onto a grid).

## Phase 8: User Story 7 - Single-core bottlenecks (P2)

**Goal**: detection, `--threads auto` and the core-count event (FR-060–FR-062).

**Independent test**: quickstart scenario 8.

- [ ] T063 [P] [US7] Test first in tests/run_cli.rs, with fake per-thread usage: a bottleneck is flagged when one thread stays at 90% or more of a core while less than half of the other granted cores are used, for `bottleneck.window_intervals`. Causes are named, the flag appears within three monitor intervals after the window (SC-008), and the end-of-run summary shows it.
  - *In part (001 thread, 2026-11-29):* the pure detector and its tests in `src/bottleneck.rs` (window, rule, causes, message with the separate-tasks hint, flag JSON); the end-to-end `run` case waits for the agent half.
- [ ] T064 [US7] Implement detection in src/telemetry/managed.rs, and show it in `ps`, `top` and the summary (research R13).
  - *Summary (2026-11-30):* the agent keeps each run's last bottleneck flag after it ends (`ps` flags, `logs`' `bottleneck`); `run` ends with `cedegrid: run ID had a single-core bottleneck.` and the message, and `run --json` carries `bottleneck`. Linux test `a_one_thread_run_on_many_cores_is_flagged_as_a_bottleneck`.
  - *Agent half (2026-11-29):* each running run gets its own `RunThreads` reader over its verified family and a `Detector` built at launch from its environment values (in memory; names only after a restart); the flag shows in `ps --json` and `top` flags, and the `run` viewer prints `message()` once. Linux test `a_one_thread_run_on_many_cores_is_flagged_as_a_bottleneck`.
  - *In part (001 thread, 2026-11-29):* the read-only per-thread reading in `src/telemetry/threads.rs` (beside `managed.rs`) and `[bottleneck] window_intervals`; the agent loop, `ps`, `top` and the summary are the agent half.
- [x] T065 [P] [US7] Test first in tests/run_cli.rs: `--threads auto` sets `OMP_NUM_THREADS`, `MKL_NUM_THREADS` and `OPENBLAS_NUM_THREADS` to the granted core count. It overrides inherited values only, and `--explain` shows the source `threads_auto`. The SDK field matches.
  - *Done (2026-11-29):* `threads_auto_sets_the_thread_counts_the_run_does_not` in tests/run_cli.rs, and `auto_threads_keep_the_counts_the_run_sets` in src/agent/launch.rs.
- [X] T066 [US7] Implement `--threads auto` in src/run/scope.rs and src/run/env.rs, and the separate-tasks hint in the bottleneck message (FR-062).
  - *Done (2026-11-29):* there is no src/run/env.rs: `--threads auto` resolves in src/run/scope.rs (source `threads_auto` in `--explain`, the per-job `threads = "auto"`), and the launch sets the counts the run did not set in `set_thread_counts` (src/agent/launch.rs, `THREAD_COUNT_VARIABLES`); the bottleneck message ends with the separate-tasks hint (src/bottleneck.rs). T065's tests pass.

## Phase 9: User Story 5 - Install, first run and doctor (P3)

**Goal**: a working first run and a readable `doctor` (FR-070, FR-071).

**Independent test**: a clean account and `doctor` with and without delegation.

- [X] T067 [P] [US5] Test first in tests/cli.rs: `doctor` prints ✓/✗ per check with a fix hint, the control level with its reason, and evidence coverage; it falls back to `[ok]`/`[fail]` under `NO_COLOR`, and supports `--json` (SC-010).
- [X] T068 [US5] Implement the checks in src/explain.rs.
  - *The control level line joins when T011's `control_level::detect_now()` lands: `CheckInputs.level`.*
- [X] T069 [US5] Write the install and first-run guide in README.md and docs/, with generic text only, including when to submit many independent pieces of work as separate tasks (FR-062).
  - *Done (2026-11-29):* README.md "First run" after the install section: `run`, `-d`, `ps`, `logs`, `top`, `stop`, the Ctrl-C steps, per-script settings and their precedence, `--explain`, `doctor`, and the bottleneck advice with separate tasks (FR-062); docs/system-mode.md says where the System mode packages come from and how to check them.

## Phase 10: Polish and cross-cutting

- [X] T070 Gate G5: overhead, median of five bare and five `run` passes for CPU and GPU benchmarks (SC-003), and Tracked against Full (SC-005).
  - *In part (001 thread, 2026-11-29):* SC-003 passes at `64a8aa5` (CPU 1.0012, GPU 0.9957 of bare); SC-005, Tracked against Full, is still to run.
  - *Done (2026-11-30, `b316b5d`, on the HDD):* SC-003 and SC-005 pass on both benchmarks, CPU (Full 1.0082 and Tracked 1.0115 of bare, Tracked 1.0032 of Full) and GPU (1.0000, 1.0051, 1.0051; a torch benchmark, since the probe in `tools/` refuses to run with under 16 GiB of disk free).
- [X] T071 Gate G8: the evidence scan cost with 10,000 threads (SC-009).
  - *In part (001 thread, 2026-11-29):* failed at +7.4% of a core; the cause, a scan that read every thread of each process it visited, is fixed in `44bfbe8`; to run again.
  - *Done (2026-11-30, `b316b5d`):* passes: process sampling rises 2.96% of a core with 10,000 threads (bound 5%).
- [X] T072 [P] Add every new file to the ALLOWLIST in tools/pack_source_review.py, update the CLAUDE.md layout map and docs/validation.md rows, and run the export check.
  - *Done (2026-11-29):* `tests/own_share.rs` and `python/tests/test_own_cost.py` added to the ALLOWLIST; the CLAUDE.md layout map names every module under `src/`; the public-candidate export check passes (287 files, round trip verified).
- [ ] T073 Full verification: fmt, clippy, the 1.88 check, the serial suite, Python, npm and the Docker Linux check.

## Phase 11: Convergence (item 019: thread-ID calls and per-core contention)

**Purpose**: Principle I's thread-ID rule (constitution 5.0.0) for the affinity lever, and
per-core contention. Tests first; T039 and T040 build on T074–T078.

- [ ] T074 [P] [US6] Test first in tests/tracked.rs (`thread_id_call_*`), with an injected thread-identity source: when the member's pidfd shows it dead before the call, the affinity call is skipped and nothing is recorded as applied. Per FR-043 and Constitution I (missing)
  - *In part (2026-11-29):* `thread_id_call_skips_a_member_that_is_gone_or_no_longer_the_runs` (fake `/proc`, every platform) and, on Linux, `thread_id_call_makes_no_real_call_on_a_member_that_is_not_the_runs` and `thread_id_call_release_moves_a_live_leader_and_refuses_a_reaped_one`, in `src/supervision/unix.rs` (`thread_id_tests`), since the call is private to the supervisor. The member check is its `/proc/<pid>/stat` start time, once per member pass, not its pidfd before each call (T078).
- [ ] T075 [P] [US6] Test first in tests/tracked.rs (`thread_id_call_*`): a thread that exits between the pre-check and the post-check (its thread pidfd dead, or its task entry gone or with a different start time) is reported as possibly misdirected, added to `misdirected_tids`, and never touched again. Per FR-043 and Constitution I (missing)
  - *In part (2026-11-29):* `thread_id_call_reports_a_thread_that_exits_during_the_call_and_never_touches_it_again`, `thread_id_call_reports_a_call_after_which_the_member_is_no_longer_the_runs` and `thread_id_call_tells_a_refused_call_from_a_misdirected_one` (fake `/proc`); the lever's set is `CoreHold.misdirected`. The thread-pidfd case is `thread_id_call_reports_a_real_thread_that_exits_between_the_checks` (Linux), which passes in the Linux suite.
- [x] T076 [P] [US6] Test first in tests/tracked.rs (`thread_id_call_*`), with a fake `/proc`: a TID that the member's `/proc/<pid>/task` does not list, such as one that now belongs to another thread group, is never touched. Per FR-043 and Constitution I (missing)
  - *Done (2026-11-29):* `thread_id_call_never_touches_a_tid_its_task_directory_does_not_list` (fake `/proc`, every platform): a TID listed under another thread group, a listed entry with no readable `stat`, and a non-numeric name never reach the call.
- [ ] T077 [P] [US6] Test first in tests/tracked.rs (`thread_id_call_*`): with thread pidfds unavailable (or `CEDEGRID_TEST_FORCE_PROC_THREADS=1`), the `/proc/<pid>/task/<tid>` start-time path skips, reports and refuses exactly as T074–T076 require, and `thread_identity` records `proc_start_time`. Per FR-043 (missing)
  - *In part (2026-11-29):* `CEDEGRID_TEST_FORCE_PROC_THREADS=1` (that value only) turns thread pidfds off in `ThreadSource::host`, read once per supervisor; `thread_id_call_switch_value_one_alone_forces_the_start_time_path`, `thread_id_call_host_source_reads_the_test_switch` (subprocess fixtures) and `thread_id_call_start_time_path_fixes_and_checks_the_task_entry`, and the fake-`/proc` tests of T074–T076 all run on the start-time path. *2026-11-30:* `thread_identity` on each run in `ps --json`, probed once per process (`supervision::thread_identity`); `ps_shows_the_thread_identity_path` in tests/run_cli.rs checks it with and without the switch on Linux.
- [ ] T078 [US6] Implement the thread-ID call in src/supervision/tracked.rs (research R4): detect thread pidfd support (`pidfd_open` with `PIDFD_THREAD`) once per agent start; check the member's pidfd before the call; fix the thread's identity (thread pidfd, else task entry and start time); check the same thread after the call; keep `misdirected_tids` per member; honor `CEDEGRID_TEST_FORCE_PROC_THREADS` in tests and gates only. T040 makes every per-thread affinity change through it. Per FR-043, plan: CPU lever (missing)
  - *Exists (converge, 2026-11-26):* the thread-ID call with its identity checks before and after (`ThreadIdentity`, per-thread `setpriority`) was built for 006's nice raise in `src/supervision/unix.rs`; the affinity actuator reuses it.
  - *In part (2026-11-29):* one call, `thread_id_call` over a `ThreadSource` (proc root and thread-pidfd switch), with each caller's per-thread step injected; the placement release, the nice raise and the lever (`hold_member_cores_with`) all go through it. *2026-11-30:* the member is checked before each call, not only before the pass (`thread_id_call_checks_the_member_before_each_call`); the nice raise keeps its never-touched-again set (`NiceRaise.misdirected`); the path is probed once per process for `thread_identity`, and `ThreadIdentity::fix` still falls back per thread where the kernel refuses a thread pidfd. The member check is its start time, not a pidfd.
- [X] T079 [P] [US6] Test first in tests/runqueue.rs, with a fake `/proc`: each contending process's `Cpus_allowed_list` is read read-only into the principal's `allowed_cpus`; unreadable entries leave it unknown, not empty. Per FR-056 and research R15 (missing)
  - *Done (2026-11-30):* in the unit tests of src/telemetry/runqueue.rs, with a fake `/proc` (tests/runqueue.rs does not exist): `wait_is_summed_by_user_from_thread_deltas` reads each waiting process's `Cpus_allowed_list` into its user's CPUs, and `an_unreadable_cpu_list_leaves_the_users_cpus_unknown` leaves them unknown, not empty.
- [X] T080 [P] [US6] Test first in tests/contention.rs (`pinned_contender_*`): a principal whose wait stays at the contending level (T043) for the probe's response window and whose `allowed_cpus` overlap own work's granted cores, or are unknown, is not recorded as satisfied, under the saturation probe and under the PSI-only probe; at the Tracked level own work's requested granted cores drop a known overlap but never fall below its fair share in cores, and an unknown overlap moves no core; at the Full level no core request is made; with no overlap the 001 behavior is unchanged. Per FR-056 and 001 FR-021, FR-072 (missing)
  - *Done (2026-11-30):* `a_user_pinned_to_own_cpus_is_never_learned_satisfied` (never satisfied while it waits), `granted_cores_move_off_a_waiting_users_cpus` and `contended_cpu_placement_never_goes_below_the_fair_share` (a known overlap moves cores, never below the fair share), `a_waiting_user_with_unknown_cpus_moves_no_core` (an unknown overlap moves none), all in tests/contention.rs. At Full the agent gives no lever, so no core request is made (`core_lever` in src/agent/launch.rs).
  - *In part (001 thread, `bdd6ec3`, 2026-11-26):* the policy half: a contender pinned to own CPUs is never counted satisfied (`pinned_contender_*`).
- [X] T081 [US6] Implement per-core contention: `allowed_cpus` and `pinned_overlap` in src/telemetry/runqueue.rs, the satisfied gate in src/contention.rs's probe (beside T043), and the core request to the affinity actuator (T040, T078). Per FR-056 and plan: per-core contention (missing)
  - *Done (2026-11-30):* `allowed_cpus` in src/telemetry/runqueue.rs and the principal's CPUs in src/telemetry.rs, the satisfied gate in the probe, and the core request through the lever (`hold_family_cores` in src/supervision/unix.rs); the agent fills the contended CPU set (`4160885`).
  - *In part (001 thread, `bdd6ec3`, 2026-11-26):* the policy half: `allowed_cpus` and the satisfied gate; the core request through the actuator is the agent's, with the core lever.
- [ ] T082 [P] [US6] Test first, then implement: `ps` and `ps --json` show `possibly_misdirected` with the thread IDs, and the run log records each one once. Per FR-043, data-model Run.flags, contracts/cli.md (missing)
  - *In part (2026-11-29):* the supervisor reports new own-mask and possibly misdirected thread IDs (`SupervisorReport::Cores`); the agent records each once as an `own_affinity` or `possibly_misdirected` event in its log and shows them in each run's `flags` (`{"kind", "thread_ids"}`) in `ps --json` and `top`. *2026-11-30:* the `ps` table shows each flag with its thread IDs; `a_thread_on_its_own_mask_is_left_there_and_shown_once` (tests/run_cli.rs, Linux) runs the lever end to end: granted cores in `ps --json`, an own-mask thread left in place, in the flags and the table, and logged once. A possibly misdirected thread takes the same path; a thread that exits within one call is forced only at the unit level (`thread_id_call_reports_a_real_thread_that_exits_between_the_checks`, passing on Linux).
- [X] T083 [US6] Add the "Pinned contender" and "Thread-ID calls" gates to specs/003-everyday-cli/native-gates.md with exact commands and pass criteria (plan: native gates). Per FR-056, FR-043 (missing)
  - *Done (2026-11-29):* "Pinned contender" now has its exact commands and `load.py`, and "Thread-ID calls" its runs and pass criteria.
- [X] T084 [US6] Gate, at the Tracked level: a contender pinned with `taskset` to two of own work's cores reaches its demand after own work moves off them and is never recorded as satisfied while it waits; record the evidence in native-gates.md. Per FR-056, SC-006 (missing)
  - *Done (2026-11-30, `b316b5d`):* passes: the contender holds its demand (about 2,000 millicores, run-queue wait 0 to 6) and is never recorded satisfied in 329 decisions; its CPUs stay in the grant because, in a CPU cgroup of its own, it never waits; no affinity change reaches anything outside the run.
- [X] T085 [US6] Gate: on a kernel with thread pidfds and again with `CEDEGRID_TEST_FORCE_PROC_THREADS=1`, a Tracked run's affinity changes reach only verified threads, and no change is reported as possibly misdirected in a normal run; record the evidence in native-gates.md. Per FR-043, SC-006 (missing)
  - *Done (2026-11-30, `b316b5d`, kernel 7.0):* passes on both paths (`thread_pidfd`, and `proc_start_time` with the switch): no thread off the grant after the 2 s a change takes to land, nothing possibly misdirected, the bystander unchanged.

## Phase 12: Item 048 (root refusal, install channel and contended-CPU placement)

Spec Session 2026-11-02 (FR-057, FR-073, FR-082; SC-011 to SC-013); plan "Item 048". Each pair: a
failing test first, then the code.

**Independent test**: quickstart scenarios 10, 11 and 12, and the two gates below.

Root refusal (FR-082, SC-011):
- [X] T086 [P] [US5] Test first in tests/cli.rs (`root_refusal_*`) and a unit test of the refusal function in src/main.rs: at effective UID 0 every subcommand, the hidden `__worker-gate` and `__assignment-supervisor` included, prints one stderr line saying to run the same command as the user without `sudo` and exits 3; with `--json` it prints `{"error": {"code": "ERR_CEDEGRID_ROOT", ...}}`; at any other UID nothing changes. The refusal is a pure function of the effective UID. Per FR-082, SC-011 (missing)
  - *Done (2026-11-29):* the integration tests are in tests/root_refusal.rs, not tests/cli.rs, and the unit tests of `system_mode::root_refusal_line` in src/system_mode.rs; as any other user the binary's tests check that every command still reaches its own handling, and the T090 step checks the refusal as root.
- [X] T087 [US5] Implement one `geteuid` read at the top of `main` in src/main.rs, before the hidden dispatch, which still runs before clap, Tokio, any thread and the launcher terminal handoff, and add `ERR_CEDEGRID_ROOT` to the CLI's error codes, until T086 passes. Per FR-082, research R18 (missing)
  - *Done (2026-11-29):* `system_mode::root_refusal_line` decides from the effective UID and the raw arguments, with `ROOT_REFUSAL_CODE` (`ERR_CEDEGRID_ROOT`) and `ROOT_REFUSAL_EXIT` (3).
- [X] T088 [P] [US5] Test first in tests/control_level.rs (`control_level_ignores_sudo`): detection gives the same level with and without `SUDO_UID`, `SUDO_USER` and `SUDO_COMMAND` set and for any install path, and its recorded inputs hold none of them. Per FR-082 (missing)
- [X] T089 [US5] Make src/control_level.rs (T011) take only the user manager, delegation and the authorized controls, until T088 passes. Per FR-082 (missing)
  - *Done (2026-11-29):* `control_level::Inputs`, `inputs_now` and `detect_from` hold what detection reads; `detect_now` is `detect_from(&inputs_now())`, and the `systemctl --user` probe gets no `SUDO_*` variable.
- [X] T090 [US5] Add a step to .github/workflows/ci.yml on the Ubuntu runner: `sudo -n target/debug/cedegrid <command>` for every subcommand, expecting the one line and exit 3. Per SC-011 (missing)
  - *Done (2026-11-29):* the step is in the `native` job on the Linux runners, with the commands read from `--help` and the hidden ones named; it passed on ubuntu-22.04 and ubuntu-22.04-arm at `ea3046b`.
- [X] T091 [US5] Extend T067's test in tests/cli.rs with `✓ runs as a user other than root`, then add the check in src/explain.rs. Per FR-071, FR-082 (missing)

Install channel (FR-073, SC-012):
- [X] T092 [P] [US5] Test first in tests/test_install_script.py (standard library only): tools/install.sh against local release assets served on loopback, with `HOME` set to an empty temporary directory. It installs `~/.local/bin/cedegrid` at the pinned version. A changed tarball byte, a tarball with no `SHA256SUMS` line, or no `sha256sum` or `shasum` on `PATH` stops it with nothing installed. With an `id -u` stub that prints 0 it refuses. It says when `~/.local/bin` is not on `PATH`. Per FR-073, SC-012 (missing)
- [X] T093 [US5] Write tools/install.sh (POSIX `sh`, research R16) until T092 passes, and add it to `ALLOWLIST` in tools/pack_source_review.py. Per FR-073 (missing)
- [X] T094 [US5] In .github/workflows/release.yml and release-candidate.yml, build Linux x86_64 and aarch64 binaries at the glibc 2.35 floor and publish `cedegrid-<version>-<target>.tar.gz`, `SHA256SUMS` and `install.sh` with the version written in; the candidate checks the sums before publishing. Per FR-073 (missing)
- [X] T095 [P] [US5] Test first in tests/test_packaging.py: the wheel built from python/ holds the SDK only, with no `cedegrid` binary or launcher. Per FR-073 (missing)
- [X] T096 [US5] Lead README.md's install section with the one-line script. Homebrew and `cargo install --locked cedegrid` follow as secondary channels, then the npm launcher packages with a line that they keep working. Update T069's guide to match. Per FR-073, FR-080 (missing)
- [X] T097 [US5] Add "Install on a clean account" to specs/003-everyday-cli/native-gates.md with exact commands: an empty `HOME` under an existing account (a new account only with the user's approval, FR-053), the one-line install, the checksum stop with a changed tarball, and a first `cedegrid run`. Per SC-012 (missing)
- [X] T098 [US5] Gate: run "Install on a clean account" on the test host and record the evidence in native-gates.md and docs/validation.md. Per SC-012 (missing)

Contended-CPU placement (FR-057, SC-013):
- [X] T099 [P] [US6] Test first in tests/telemetry.rs (`contended_cpus_*`): the contended set is per-CPU host busy from `/proc/stat` less own verified threads' per-CPU use, joined with contenders' `Cpus_allowed_list`; unknown per-CPU use counts as contended. Per FR-057, Principle III (missing)
- [X] T100 [P] [US6] Test first in tests/contention.rs (`contended_cpu_placement_*`): when the ladder would cap own work on a contended CPU, the decision first moves own work's granted cores off it (Tracked), or lowers own leaves' `cpu.weight`, never above 100 (Full, where authorized and the contender shares the delegated parent). The duty cycle applies only when own usage still exceeds its target in the next interval, and own work never goes below its fair share in cores. Per FR-057 (missing)
- [X] T101 [P] [US6] Test first in tests/contention.rs: with placement, a contender that switches on and off every 4 intervals (001 SC-009's shape) changes own work's CPU step at most once per switch, and so does report 029 run 4's shape (two of four CPUs saturated 30 s on and 30 s off). Per FR-057 (missing)
- [X] T102 [US6] Implement the contended set in src/telemetry/runqueue.rs and `contended_cpus` in src/model.rs, until T099 passes. Per FR-057 (missing)
  - *Done (001 thread, 2026-11-29):* `contended_cpus` in the snapshot; the agent passes own per-CPU use from `telemetry::ThreadReading` through `Collector::fill_contended_cpus`. T100's Full-level `cpu.weight` variant is a recorded follow-up.
- [x] T103 [US6] Implement placement in src/policy/ladder.rs and src/contention.rs, with the record fields `placement` (`none` \| `moved_off` \| `weight`) and `duty_after_placement`, applied through the Tracked affinity lever (src/supervision/tracked.rs, T078) and `cpu.weight` in src/cgroup.rs, until T100 and T101 pass. Per FR-057 (missing)
  - *Done (001 thread, `bdd6ec3`, 2026-11-26):* re-scoped with 001: a run with a core lever (`AllocationFacts.cpu_cores`) is granted whole cores (`Decision.granted_cores`, reason `cpu_cores_granted`) instead of being paused; fewer cores apply at once, more wait the scale-up interval, unknown keeps the last grant, Performance and Aggressive get every core.
- [X] T104 [US6] Add "Contended-CPU placement" to specs/003-everyday-cli/native-gates.md with exact commands: report 029 run 4's shape beside CedeGrid and beside a fixed `taskset` allocation of the same own share, in the same run, recording the contender's p50 and p99 and own work's step changes. It passes when the contender's p99 beside Tracked caps is at most 1.2× its p99 beside the fixed allocation. Per SC-013 (missing)
  - *Done (2026-11-29):* "Contended-CPU placement" in native-gates.md, with `latency.py`, the two phases and the pass criteria; own work runs in Neutral, since a Performance run gives no core back.
- [X] T105 [US6] Gate: run "Contended-CPU placement" on the test host and record the p99 ratio against the 1.2× bound and the step changes in native-gates.md and docs/validation.md. Per SC-013 (missing)
  - *In part (2026-11-30):* the p99 bound passes in all four runs (1.00). Step changes: 17 before `52ec12a`, then 11 to 12 against 10 switches, each extra change a real reading of the contender (the interval that spans a start, or a wake at the 1% principal floor of the 4-CPU scope). Whether that meets SC-013's step bound is for the user to decide.
  - *Done (2026-12-01):* the user accepted the gate as a pass: the contender's p99 bound holds in every run, and each step change beyond one per switch is a real reading of the contender (the interval that spans a start, or a wake at the principal floor); holding the fall back would delay Neutral's give-back.

- [X] T107 [US5] Add the secondary channels: a Homebrew formula kept in packaging/homebrew/cedegrid.rb that installs the release tarball by its sha256, and a crates.io publish step in .github/workflows/release.yml for `cargo install --locked cedegrid`. Both publish only on the user's release go. Per FR-073 (missing)
- [X] T106 Update docs/guarantees.md, README.md, the CLAUDE.md layout map, `ALLOWLIST` and Cargo `include` for FR-057, FR-073 and FR-082. Per Constitution VIII (missing)
  - *Done (2026-11-29):* docs/guarantees.md "Control levels" covers FR-057 placement and FR-082 (the refusal, and the level from the host's state); README.md leads with the install script and the secondary channels (FR-073); the layout map and ALLOWLIST as in T072; Cargo `include` already covers every new file through its globs.

## Dependencies and execution order

- Setup (T001–T003), then Foundational (T004–T013), then the user stories.
- US1 needs T004–T009, T012 and T013. US2 needs US1's run path (T017).
- US6 needs T010 and T011 and the supervisor path. T039 and T040 need T074–T078, the thread-ID
  rule of constitution 5.0.0. T081 (per-core contention) needs T042, T043 and T078.
- US3 needs T005 and T017. US4 needs T001. US7 needs T017 and T050. US5 needs T011.
- Polish follows the stories it measures.
- Phase 12: T087 needs T086 and T089 needs T011 and T088. T091 needs T067 and T068, and T096
  needs T069. T094 needs T093, and T098 needs T094 and T097. T102 needs T042 and T081, and T103
  needs T040, T078, T100 and T101. T105 needs T103 and T104. T107 needs T094. T106 comes last.

## Parallel examples

- Foundational: T004, T006, T007, T010 and T012 together; then T005, T009, T011 and T013.
- US1: T014, T015, T016, T020, T022 and T024 (all tests) together, then the implementations.
- US6: T030–T035 together, then T036; T041, T044, T046 and T048 together.

## Implementation strategy

1. MVP: Setup, Foundational and US1 give `cedegrid run` on the existing supervisor path.
2. Then US2 (see and stop), then US6 (Full and Tracked with gates), each tested on its own.
3. Then US3, US4 and US7, and finally US5.

## Backlog (notes, not tasks)

- `cedegrid update` (0.3.1, user, 2026-12-02): update the CLI in place from the latest release,
  with the same checks as `install.sh` (that release's `SHA256SUMS`, no root, nothing replaced on a
  failed check). In 0.3.0, running `releases/latest/download/install.sh` again is the update. With
  it, the CLI and a running local agent should check each other's version: today an agent started
  before an update keeps the earlier binary until it has had no runs for `local.idle_exit_s`.
- `cedegrid state purge`: remove a stopped node's or coordinator's state directory together with the
  control directory beside it (`.<name>.cedegrid-control`). Until then `docs/guarantees.md` names
  the control directory, and removing state means removing both (feature 001, T418).

## Phase 13: Convergence (item 048)

Item 048's converge against constitution 7.0.0 and `specs/001-contention-modes/follow-ups.md`. Spec changes go through `/speckit-clarify` first; each code task starts with a failing test.

- [x] T108 CRITICAL: Bring FR-052 and research R9 in line with Principle II's OOM order by fault: a Tracked member within own memory's fair share keeps the `oom_score_adj` it launched with, and only the members that make up own memory above its fair share are marked as preferred victims, as 001 FR-023 does; then a failing test beside T048 in tests/tracked.rs. Per Constitution II, FR-052 (contradicts)
  - *Done (converge, 2026-11-26):* FR-052 and research R9 follow Principle II's OOM order and floors by mode.
- [x] T109 Make Performance `run`'s default mode in FR-025 and US1 scenario 1 (now "Neutral"), and make T014 and T058 assert it. Per Constitution II, 001 FR-030 (contradicts)
  - *Done in the spec (converge, 2026-11-26):* FR-025 and US1 scenario 1 say Performance; T014 and T058 assert it when written.
- [x] T110 Make US6 scenario 6 and FR-052 depend on the mode and the memory fair share, as 001's ladder does: in Performance and Aggressive own memory within its fair share is not given up for a floor breach others caused; add that case to T048. Per Constitution II (contradicts)
  - *Done (converge, 2026-11-26):* FR-052, FR-051, FR-056 and FR-057 depend on the mode: Performance and Aggressive keep every core and get no floor hint or drain.
- [x] T111 Re-run plan.md's Constitution Check against 7.0.0 (row II: the OOM order and the memory fair share at the floors), and update the version references in spec.md, research.md R3 and R4, and T039. Per Constitution II, plan: Constitution Check (contradicts)
  - *Done (converge, 2026-11-26):* plan.md's Constitution Check re-checked against 9.2.0; the spec cites 9.2.0.
- [X] T112 Plan the follow-up "Full moves cores too": whether Full verifies its leaf members per thread through `cgroup.procs` plus a pidfd and takes the core move, through `/speckit-clarify` (FR-056, R15, R17, T080, T081 say Full makes no per-thread call). Per follow-ups "019 analyze C1" (partial)
  - *Done (2026-11-29):* plan.md "Follow-up for the next version: Full moves cores too" records the question and what each answer needs; 0.3.0 keeps FR-056 (no per-thread call at Full), and the question goes to `/speckit-clarify` with the next version's spec.
- [x] T113 Set and validate the numeric default of the wait level that marks a principal as contending (T003, T043; src/config.rs, research R7), test first in tests/contention.rs. Per FR-050, FR-056, follow-ups "019 analyze A1" (missing)
  - *Done (001 thread, `bdd6ec3`, 2026-11-26):* the contending wait level's default is set and validated in `src/config.rs`, with its test in `tests/contention.rs`.
- [X] T114 Add a Full-level same-cgroup contender case to T052 and native-gates.md, or record in plan.md why Full cannot have one and amend FR-053. Per FR-053 (partial)
  - *Done (2026-11-29):* plan.md "No same-cgroup case at Full" records why a Full run cannot share its leaf with a contender; FR-053 now asks for the same-cgroup contender at the Tracked level only.
- [ ] T115 Add a failing test in tests/run_cli.rs before T038 for the one-line Tracked notice and the `--require-containment` refusal (exit 3). Per FR-040, US6 scenarios 2 and 3 (partial)
  - *In part (2026-11-29):* `a_tracked_run_says_so_in_one_line` and `require_containment_refuses_a_tracked_run_with_exit_3` in tests/run_cli.rs, each through a local agent of its own with `CEDEGRID_TEST_FORCE_TRACKED=1`, failed before T038's change and pass after it; `only_a_tracked_run_gets_the_one_line_notice` and `require_containment_refuses_only_tracked` in tests/control_level.rs cover the texts.
- [X] T116 Add to T058 (tests/run_cli.rs) the `[run."<script>"]` write, the kept comments, the read-only floors and the one-line notice naming the file. Per FR-020, FR-021, FR-026, US3 scenarios 1, 2 and 5 (partial)
  - *Done (2026-11-29):* in tests/setup_script.rs, not tests/run_cli.rs: `flags_write_the_entry_and_keep_comments` (the `[run."train.py"]` write with comments kept), `floors_the_cap_and_margins_are_refused_for_a_script` and `host_wide_values_are_read_only_and_entry_values_change_in_place` (read-only floors in the interface); tests/per_job.rs asserts the one-line notice naming the file (`cedegrid: using [run."sub/train.py"] from ../cedegrid.toml`).
- [X] T117 Add to T039 (tests/tracked.rs) a case showing the Tracked actuator never grants fewer than one core under cross-cgroup contention. Per FR-048, edge case "Every core is granted away except one" (partial)
  - *Done (2026-11-29):* tests/tracked.rs does not exist; the case is `core_lever::yield_first_keeps_one_core_when_another_user_wants_every_cpu` in tests/contention.rs (another user in another CPU cgroup keeps 7.9 of 8 CPUs busy and waits for 4 more: the grant keeps one or two cores and pauses nothing), beside `yield_first_keeps_at_least_one_core`. The supervisor skips an empty core command (src/supervision/unix.rs), so no grant reaches the actuator below one core.

## Phase 14: Convergence (item 058, no distribution through npm or PyPI)

Recorded, not to be done now: each task waits for the user's go-ahead and for the install script (FR-073). Nothing is deprecated or removed on a registry without the user's word.

- [X] T118 Remove the npm launcher: `npm/src/launcher.ts`, `src/launcher_terminal.rs` and its use in `src/main.rs`, the `CEDEGRID_LAUNCHER_PID` removal in `src/supervision/unix.rs`, and `tests/cli.rs`'s `npm_launcher_identity_does_not_reach_internal_gate_or_supervisor`; and the native npm packages, per FR-073, R19 (unrequested)
- [X] T119 Remove the registry publishing (`tools/publish_packages.py`, `tools/publish_github_packages.py`, the registry steps in `.github/workflows/release.yml`, `.github/workflows/github-packages.yml`) and the gates that exist only for it (`tools/verify_launcher_pty.py`; the registry-only parts of `tools/build_packages.py`, `tools/verify_package_interop.py`, `tools/verify_python_packages.py`, `npm/scripts/build.ts` and `npm/scripts/verify-packages.ts`; the 7 registry tests in `tests/test_release_gate.py`), keeping everything that builds and checks the release binaries and the SDK files, per FR-073, R19 (unrequested)
- [X] T120 Update `docs/release.md`, `docs/release-0.2-gates.json`, `CLAUDE.md` and `tools/pack_source_review.py`'s `ALLOWLIST` for the removal, per FR-073 (partial)
- [X] T121 Write the migration note for 0.2.0 on the registries and for CLIs installed through npm, per FR-073, Clarifications Session 2026-11-14 (missing)
- [X] T122 Once the user confirms how an SDK is installed without a registry, provide it (the reviewer's recommendation: a wheel and an npm tarball attached to the GitHub Release, each with its sha256), per Clarifications Session 2026-11-14 (missing)
