# CLAUDE.md

CedeGrid runs explicitly submitted compute jobs on spare CPU, RAM and NVIDIA GPU capacity and
yields that capacity when other workloads need it.

## Layout

- `src/`: one Rust crate, `cedegrid` (lib + bin, edition 2024, MSRV 1.89).
  - `main.rs`: the CLI. The hidden `__worker-gate` / `__assignment-supervisor` dispatch runs
    before clap, Tokio and any thread. Keep it first.
  - `agent.rs` and `agent/`: the rootless node agent. `agent/service.rs` runs each loop:
    sample, evaluate policy, drain, report and launch. `launch`, `publishing`, `replay`,
    `reconcile` (restart), `report` (contention report) and `client` hold its stages;
    `supervisor` is the per-assignment supervisor process. `local` is the per-user local agent
    that `run`, `ps`, `logs`, `stop` and `top` reach; `full` gives it the Full level's
    transient scope; `recovery`, `oom` and `history` hold restart recovery, OOM-kill checks
    and the journal reads of each loop.
  - `supervision.rs`, `child_supervision.rs`, `managed_children.rs`: the per-assignment
    supervisor, launch barrier, drain/terminate lifecycle and SDK-managed children. The Unix
    lifecycle is `supervision/unix.rs`, which includes `child_supervision.rs`;
    `supervision/family.rs` keeps a run's verified descendants.
  - `policy.rs`: pure, deterministic admission and yield decisions; `evaluate` runs named
    phases in order on a private `Interval` context, in `policy/measure.rs`,
    `policy/ladder.rs` and `policy/admission.rs`, with arrival order for Performance and
    Aggressive in `policy/arrival.rs`. `contention.rs`: modes,
    mode targets, the yield ladder, victim order and the reason-code catalog.
  - `actuation.rs`: supervisor-side steps on owned processes (duty-cycle caps, pauses) and the
    resource-target file.
  - `telemetry.rs` (sysinfo; NVML devices in `telemetry/gpu.rs`, own work's usage in
    `telemetry/managed.rs`, per-process reads in `telemetry/processes.rs`, run-queue wait in
    `telemetry/runqueue.rs`, per-thread CPU in `telemetry/threads.rs`, CPU topology in
    `telemetry/topology.rs`, subordinate IDs in `telemetry/subuid.rs`) and `kernel.rs`
    (pidfd, PSI, cgroup readback): read-only observation. `bottleneck.rs`: pure single-core
    bottleneck detection over those reads.
  - `execution_model.rs`: the `LaunchBackend` and `ExecutionJournal` traits, implemented by
    `rootless.rs` and `cgroup.rs` (delegated cgroup v2 subtree only).
  - `state.rs`, `execution_state.rs`, `namespace.rs`: the SQLite ledger, supervisor journal
    and lifetime locks.
  - `coordinator.rs`, `protocol.rs`, `pagination.rs`: the axum coordinator behind mandatory
    rustls mTLS, the v1 wire types and bounded cursors.
  - `artifacts.rs`, `publication.rs` (worker RPC socket), `publication_gc.rs`, `config.rs`
    (TOML, `config_version = 1`), `config_migration.rs`, `backup.rs`, `upgrade.rs`, `numeric.rs`.
  - `setup.rs`: `cedegrid setup` and its flags, with the keyboard interface and line prompts
    in `setup/interface.rs` and `cedegrid setup SCRIPT` in `setup/script.rs`. `explain.rs`: the
    `observe` and `doctor` renderings.
  - `run.rs`: `cedegrid run`, with per-script settings and their precedence in `run/scope.rs`.
    `top.rs`: `cedegrid top`; `tui_style.rs`: the one look of `setup` and `top`.
    `control_level.rs`: the Full or Tracked level a launch gets, detected without changing the
    host. `task_schema.rs`: the one list of task fields for `run` and both SDKs.
  - `system_mode.rs` (client side, and the refusal to run as root) and `broker.rs` with
    `broker/`: System mode.
  - `storage_qualification.rs` (storage diagnostics); `lib.rs` declares the modules.
- `tests/`: Rust integration tests (`*.rs`), tool tests (`test_*.py`), shared test modules
  (`tests/support/`) and the contract fixture `tests/contracts/cedegrid-0.2.json`.
- `python/cedegrid/`, `npm/src/`: the Python and TypeScript SDKs, which mirror each other.
- `tools/`: operator, validation and release scripts. `release_version.py` reads the release
  version from Cargo.toml for every release tool; the release is GitHub Release files only.
- `docs/`: user and operator docs. `docs/guarantees.md` defines the support boundary.
- `specs/`, `.specify/`: Spec Kit specs, templates and the constitution.

## Build and test

Test fixtures need state under `$HOME`. The macOS default `TMPDIR` does not qualify.

```sh
mkdir -p "$HOME/.cache/cedegrid-tests"
export TMPDIR="$HOME/.cache/cedegrid-tests"
export CEDEGRID_TEST_PYTHON="$(command -v python3)"   # Python 3.10+; 3.10 needs tomli
export CEDEGRID_SERVICE_TEST_MONITOR_MS=500           # CI cadence for distributed_service

cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked -- --test-threads=1               # serial, as CI runs it
cargo test --locked --test policy                     # one integration test file
cargo +1.89.0 check --locked --all-targets            # MSRV

PYTHONPATH="$PWD/python" python3 -m unittest discover -s python/tests -p 'test_*.py'
PYTHONPATH="$PWD/python" python3 -m unittest discover -s tests -p 'test_*.py'
(cd npm && npm ci --ignore-scripts && npm test)
```

- Run the Rust suite serially. In parallel, the multi-process service tests can time out.
- `#[ignore]` tests are subprocess fixtures that other tests re-launch, opt-in hardware gates
  (`CEDEGRID_TEST_CGROUP_ROOT`, `CEDEGRID_TEST_GPU_UUID`), `decision_snapshot`, which
  writes or compares every scripted decision (`CEDEGRID_DECISION_SNAPSHOT`, see
  `tests/support/snapshot.rs`, which test files `include!` rather than `mod`), or
  `replay_gpu_trace`, which replays a recorded GPU trace (`CEDEGRID_GPU_REPLAY`). Never run
  `--ignored` across the suite, and run hardware
  gates only when explicitly authorized.
- A failed integration test keeps its `.distributed-service-*` or `..*.cedegrid-control`
  directory as evidence. Don't bulk-delete them. `tests/agent.rs` removes its `.agent-test-*`
  directories after success, failure or panic; only a killed run leaves one.
- Windows is out of 0.3.0 (no CI job, no release files). Its `cfg(windows)` client paths stay,
  but nothing checks them now; don't add new Windows-only code.

## Invariants

The [constitution](.specify/memory/constitution.md) is binding. `docs/guarantees.md` details
the support boundary. In short:

- CedeGrid acts only on processes it launched and verified. It never signals, renices,
  throttles, pauses, moves or adopts any other process, and never acts on a persisted PID
  alone: restart recovery re-opens a recorded identity (PID, start time, boot ID, IDs) through
  a pidfd and signals only through it.
- Harm is measured against the same own work run without CedeGrid, and Performance must do
  better for own work than that baseline. Yield First and Neutral give capacity back first;
  Performance and Aggressive hold back only at admission. Own priority is never raised above
  the default, except by the broker's two raises the constitution names: priority over plain
  users (an install option) and unprotected (per run).
- Unknown or stale telemetry is never idle or free. Responses to it are graduated.
- User code runs only after the launch barrier persists Authorized.
- `policy.rs` stays pure; telemetry and kernel code are read-only; effects live in the agent,
  the supervisor and, in System mode, the root broker (`src/broker/`), whose limits Principle V
  lists. Nothing else runs as root.
- Never weaken ownership checks, launch barriers, retained reservations or unknown handling to
  make a test pass. macOS results are not Linux runtime evidence.

## Conventions

- Errors: use `anyhow::Result` with `ensure!`, `bail!` and `.context()`. Fail closed. Don't
  discard errors with `let _ =` or `.ok()` where they decide safety.
- Config: every section uses `#[serde(default, deny_unknown_fields)]` and is validated once,
  in `Config::validate`. Relative paths resolve against the config file, with no env
  interpolation. Jobs, RPC and metadata stay JSON.
- Wire, worker-context and numeric changes land in Rust, Python and TypeScript together, with
  the contract fixture.
- Platform: use the newest kernel features when present, detected at run time with a fallback;
  the floor stays glibc 2.35 / kernel 5.15.
- Dependencies: add one only with a written justification. Code must build on Rust 1.89.
  `tools/` uses only the standard library plus the in-repo SDK, on Python 3.10.
- Comments: short and factual. Explain why, not what. Keep each decision reason and error
  message to one sentence.
- Export: modules are `mod x;` in `src/lib.rs`, or in a module's file for its own directory
  (`src/agent/`), never through `#[path]`. A new file that ships goes into `ALLOWLIST`
  in `tools/pack_source_review.py` and into `include` in `Cargo.toml`. Exported text uses
  placeholder home paths and loopback or RFC 5737 addresses. `source-manifest.json` exists
  only in the pack output; never track or hand-edit it.

## Spec Kit workflow

Run feature work through `/speckit-specify`, `/speckit-clarify`, `/speckit-plan`,
`/speckit-tasks` and `/speckit-implement`, in that order (`/speckit-analyze` cross-checks).
Specs in `specs/NNN-name/` state behavior in operational terms; implementation candidates go in
the plan, whose Constitution Check names the principles it touches.
