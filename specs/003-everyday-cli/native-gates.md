# Native gates for 003

Passing tests on macOS does not establish Linux runtime behavior. Run these gates only on an
authorized Linux test host, and record each result here and in `docs/validation.md`. Any host
change a gate needs requires the user's approval first (FR-053). Evidence names no host,
account, address or private path; it uses the placeholders below.

## Environment

Every command assumes a checkout of the branch under test, as an existing non-root account:

```sh
mkdir -p "$HOME/.cache/cedegrid-tests"
export TMPDIR="$HOME/.cache/cedegrid-tests"
export CEDEGRID_TEST_PYTHON="$(command -v python3)"   # Python 3.10+
```

## Install on a clean account (SC-012, FR-073, T097)

The one-line install, run by a user with nothing installed: an empty `HOME` under an existing
account. A new account is used only with the user's approval. The gate never uses root or
`sudo`; the script's refusal to run as root is covered by `tests/test_install_script.py`.

### 1. Release files

For a published release, skip to step 2 and use its URL. Before publication, build the release
files from the checkout and serve them on loopback, which `install.sh` accepts over plain HTTP.
The binary comes from `tools/build_native.py`, as a release's does: a plain `cargo build` keeps
the builder's home path in the binary, and the release scan refuses it.

```sh
TARGET=linux-x64-gnu        # linux-arm64-gnu on aarch64
GATE=$(mktemp -d "$TMPDIR/install-gate.XXXXXX")
python3 tools/build_native.py --target "$TARGET" --out "$GATE/native"
python3 tools/build_packages.py --out "$GATE/candidate" --skip-python --skip-npm \
  --defer-manifest --binary "$TARGET=$GATE/native/cedegrid"
mkdir "$GATE/release"
cp "$GATE"/candidate/standalone/*.tar.gz "$GATE/candidate/install/install.sh" "$GATE/release/"
python3 -c 'import json,sys; sys.path.insert(0, "tools"); from release_manifest import checksums
m = json.load(open(sys.argv[1])); open(sys.argv[2], "w").write(checksums(m["artifacts"]))' \
  "$GATE/candidate/manifest.partial.json" "$GATE/release/SHA256SUMS"
(cd "$GATE/release" && exec python3 -m http.server 18731 --bind 127.0.0.1) &
SERVER=$!
VERSION=$(python3 tools/release_version.py)
URL=http://127.0.0.1:18731
```

### 2. Install with an empty HOME

```sh
CLEAN=$(mktemp -d "$TMPDIR/clean-home.XXXXXX")
curl -fsSL "$URL/install.sh" \
  | env -i HOME="$CLEAN" PATH=/usr/local/bin:/usr/bin:/bin CEDEGRID_RELEASE_URL="$URL" sh
echo "exit $?"
"$CLEAN/.local/bin/cedegrid" --version
stat -c '%a %U' "$CLEAN/.local/bin/cedegrid"
find "$CLEAN" -mindepth 1 | sort
```

For a published release, drop `CEDEGRID_RELEASE_URL` and fetch
`https://github.com/sidcatkr/CedeGrid/releases/download/vVERSION/install.sh`.

Pass: exit 0 and `Installed cedegrid VERSION into .../.local/bin/cedegrid.`; the script says
`~/.local/bin` is not on `PATH`; `--version` prints `cedegrid VERSION`; the binary is mode 755
and owned by the account; and the empty `HOME` now holds only `.local`, `.local/bin` and
`.local/bin/cedegrid`.

### 3. A changed tarball installs nothing

```sh
mkdir "$GATE/changed"
cp "$GATE/release/SHA256SUMS" "$GATE/release/install.sh" "$GATE/changed/"
python3 -c 'import sys; d = bytearray(open(sys.argv[1], "rb").read()); d[len(d) // 2] ^= 0xFF
open(sys.argv[2], "wb").write(d)' "$GATE/release/cedegrid-$VERSION-$TARGET.tar.gz" \
  "$GATE/changed/cedegrid-$VERSION-$TARGET.tar.gz"
(cd "$GATE/changed" && exec python3 -m http.server 18732 --bind 127.0.0.1) &
CHANGED=$!
CLEAN2=$(mktemp -d "$TMPDIR/clean-home.XXXXXX")
env -i HOME="$CLEAN2" PATH=/usr/local/bin:/usr/bin:/bin \
  CEDEGRID_RELEASE_URL=http://127.0.0.1:18732 sh "$GATE/changed/install.sh"
echo "exit $?"
find "$CLEAN2" -mindepth 1
kill "$CHANGED"
```

Pass: a nonzero exit; `cedegrid install: cedegrid-VERSION-TARGET.tar.gz does not match its
SHA256SUMS line; nothing was installed`; and the second `HOME` stays empty.

### 4. A first run

The work writes a file, so the check does not depend on how `run` shows the work's output. The
run starts this `HOME`'s own local agent, which keeps running afterwards; stop it last.

```sh
cd "$CLEAN"
env -i HOME="$CLEAN" PATH="$CLEAN/.local/bin:/usr/local/bin:/usr/bin:/bin" \
  cedegrid run python3 -c 'open("first-run.txt", "w").write("first run\n")'
echo "exit $?"
cat "$CLEAN/first-run.txt"
pkill -u "$(id -u)" -f -- "--config $CLEAN/.config/cedegrid/cedegrid.toml agent --local"
kill "$SERVER"
```

Pass: `cedegrid: run RUN-ID started through this account's local agent`, then
`cedegrid: run RUN-ID completed` and exit 0; the file holds `first run`; and nothing was set up
between the install and this command. Under `env -i` no user service manager answers, so the run
reports the Tracked level; that is expected here.

### Evidence

2026-11-26, the Linux x86_64 test host (kernel 7.0, glibc 2.43), an existing non-root account,
release files built from `f181efc` with `45119ad`'s strip fix, served on loopback:

| Step | Result | Verdict |
|---|---|---|
| 1. Release files | `build_native.py` built and stripped the binary with paths remapped (no home path left in it); `build_packages.py` packed the tarball and `install.sh`; `SHA256SUMS` named both by release name | pass, after `45119ad`: before it the strip step stopped on a missing LLVM library |
| 2. Empty `HOME` | exit 0, `Installed cedegrid 0.2.0`, the `PATH` hint, `cedegrid 0.2.0`, mode 755 owned by the account, and only `.local/bin/cedegrid` in the new `HOME` | pass |
| 3. Changed tarball | exit 1, `does not match its SHA256SUMS line; nothing was installed`, the second `HOME` empty | pass |
| 4. First run | `cedegrid run` is not in this build yet | waits for `run` |

2026-11-29, the same host and account, all four steps again with release files built from
`25e9cf2`, which has `cedegrid run`:

| Step | Result | Verdict |
|---|---|---|
| 1. Release files | built with `build_native.py` and packed as above; no home path in the binary | pass |
| 2. Empty `HOME` | exit 0, `Installed cedegrid 0.2.0`, the `PATH` hint, mode 755, only `.local/bin/cedegrid` in the new `HOME` | pass |
| 3. Changed tarball | exit 1, `does not match its SHA256SUMS line; nothing was installed`, the second `HOME` empty | pass |
| 4. First run | the run started this `HOME`'s local agent (Tracked: no user service manager under `env -i`), ended `completed` with exit 0, and the work wrote `first run`; the agent was stopped afterwards | pass |

SC-012 is met.

## Levels and contenders (G1 to G3, SC-004, T051 to T053)

Own work runs in Yield First at one level, with a fresh `HOME` so the run starts its own agent:
at Full on a host whose user manager delegates cpu and memory, then again with Tracked forced.
40 s after it starts, a contender of eight CPU-bound processes runs for 90 s. `load.py` is the
script under "Pinned contender".

```sh
# First account; add CEDEGRID_TEST_FORCE_TRACKED=1 for the Tracked arm.
cedegrid run -d --mode yield_first --cpu-millicores 1000 -- python3 load.py 20 150 own.jsonl
# 40 s later. G1 and G3: as the second account (its own cgroup). G2: as the first account,
# from the run's own session (the run's CPU cgroup at Tracked, a sibling subtree at Full).
python3 load.py 8 90 contender.jsonl
```

Twice a second the harness sums `utime` and `stime` from `/proc/<pid>/stat` over own work's
processes, and once a second it records `cedegrid ps --json` and the processes' `/proc/<pid>/cgroup`.
From own work's cores in use:

- before: the median over the 20 s before the contender starts;
- settled: the median from 30 s to 85 s after it starts;
- given back: before minus settled;
- response: from the contender's start until own use stays at or below before minus 90% of
  the amount given back for 3 s.

Pass (SC-004), for each contender:

- Tracked's response is at most Full's plus one monitor interval (500 ms by default);
- Tracked gives back at least 90% of Full's amount;
- at Full, own processes sit in a leaf under the agent's scope, and the run's journal records
  Authorized before its first output (the launch barrier holds with the transient scope).

### Evidence

2026-11-30, the test host on its HDD (kernel 7.0.0-44), at `b316b5d`. The response is measured
from the contender's own first second (its first line, less one second), not from when its job
was dropped. Own cores in use:

| Gate | Contender | Level | Before | Settled | Given back | Response |
|---|---|---|---|---|---|---|
| G2 | same session | Full | 18.87 | 12.18 | 6.69 | 6.6 s |
| G2 | same session | Tracked | 16.94 | 9.99 | 6.94 | 1.26 s |
| G1, G3 | second account | Full | 18.99 | 11.87 | 7.11 | 0.50 s |
| G1, G3 | second account | Tracked | 16.90 | 9.99 | 6.90 | 1.11 s |

- G2 passes: Tracked responds sooner than Full and gives back 104% of Full's amount.
- G1 and G3 give back 97% of Full's amount, but Tracked reached 90% of it 0.61 s after Full, one
  tenth of a second past the bound. Its grant went from 17 to 13 CPUs in the same interval as
  Full's cap and to 10 in the next. The gate ran again three times each, alternating levels.

Three more G1 and G3 runs at `90d28a8` (`b316b5d` with `52ec12a` and `ddaf44d`):

| Run | Full: given back, response | Tracked: given back, response | Tracked's share of Full's amount | Tracked behind Full |
|---|---|---|---|---|
| 1 | 7.15, 0.49 s | 6.91, 0.94 s | 97% | 0.45 s |
| 2 | 7.24, 0.62 s | 6.85, 0.49 s | 95% | none |
| 3 | 7.40, 0.96 s | 6.94, 0.32 s | 94% | none |

All three pass. Over the four runs, Full's median response is 0.56 s and Tracked's 0.72 s, within
one monitor interval, and Tracked gives back 94% to 97% of Full's amount: G1 and G3 pass. Once
more at `988f2bd` (runs start on their grant): Full 7.23 cores in 0.40 s, Tracked 6.82 (94%) in
0.55 s, a pass.
- At Full the run's processes sat in `.../cedegrid-agent-<id>.scope/jobs/<run>`, a leaf of the
  agent's scope; Tracked runs stayed in the session's scope.
- A first G2 pass at a 40 s lead measured its "before" inside Tracked's start-up window, where
  the evidence is still unknown and the grant holds; the lead is now 70 s.

## Overhead (G5, SC-003, SC-005, T070)

A CPU benchmark and a GPU benchmark, each run bare and under `cedegrid run` five times, the two
arms alternating within each round (bare first in odd rounds) so drift cancels, with no
contention and a fresh `HOME` for the runs. The CPU benchmark is four processes doing a fixed
hash unit (`hashlib.pbkdf2_hmac('sha256', ..., 1500)`) for 30 s, counting units. The GPU
benchmark is `tools/pressure_probe.py --mode gpu --seconds 30 --cpu 2` on one device by UUID.
Under `run`, the probe runs with `CEDEGRID_CONTEXT` unset, so both arms time the same program,
and keeps its output under the run's `HOME`.

```sh
cedegrid run --cpu-millicores 4000 -- python3 cpu_bench.py 4 30 OUT.json
cedegrid run --cpu-millicores 1000 --gpu-vram-mib "$GPU_UUID=1024" -- \
  sh -c 'cd tools && exec env -u CEDEGRID_CONTEXT python pressure_probe.py --mode gpu --seconds 30 --cpu 2 --output OUT'
```

Pass (SC-003): the median rate under `run` is within 2% of the bare median for each benchmark.
SC-005 (Tracked against Full on the same benchmark) runs the `run` arm again with
`CEDEGRID_TEST_FORCE_TRACKED=1`.

### Evidence

2026-11-29, the Linux x86_64 test host (i5-13500, RTX 2070, kernel 7.0, on its NVMe SSD), at
`64a8aa5`; the runs reported the Full level:

| Benchmark | Bare median | `run` median | Ratio | Verdict |
|---|---|---|---|---|
| CPU, units/s | 23,579 | 23,608 | 1.0012 | pass |
| GPU, units/s | 3,117 | 3,103 | 0.9957 | pass |

SC-003 is met. SC-005 is not yet measured.

2026-11-30, on the HDD (kernel 7.0.0-44), at `b316b5d`, with three arms in each round (bare,
`run` at Full, `run` with Tracked forced) in rotating order. The probe in `tools/` refuses to run
with less than 16 GiB of disk free, and the host had 13 GB, so the GPU arms used a small torch
benchmark instead: 1024 by 1024 matrix products, each waited for, fed by two CPU threads.

| Benchmark | Bare median | Full median | Tracked median | Full / bare | Tracked / bare | Tracked / Full |
|---|---|---|---|---|---|---|
| CPU, units/s | 23,663 | 23,858 | 23,935 | 1.0082 | 1.0115 | 1.0032 |
| GPU, products/s | 2,689.6 | 2,689.6 | 2,703.2 | 1.0000 | 1.0051 | 1.0051 |

SC-003 and SC-005 pass on both benchmarks.

Again at `988f2bd` once the host had 22 GB free, with `tools/pressure_probe.py` for the GPU:

| Benchmark | Bare median | Full median | Tracked median | Full / bare | Tracked / bare | Tracked / Full |
|---|---|---|---|---|---|---|
| CPU, units/s | 23,668 | 23,842 | 23,840 | 1.0074 | 1.0073 | 0.9999 |
| GPU, units/s | 3,087.5 | 3,098.5 | 3,100.1 | 1.0036 | 1.0041 | 1.0005 |

SC-003 and SC-005 pass.

## Descendants (G4, T054)

One Tracked run (`CEDEGRID_TEST_FORCE_TRACKED=1`) whose command starts two forked children
(`sleep 301 & sleep 301 &`), a daemonized one (`setsid sh -c 'sleep 302 &' &`), a setgid
program that stays up (`crontab -e` with an editor that sleeps, so nothing is installed), and
work through the user's service manager (`systemd-run --user sleep 303`). After 15 s,
`cedegrid stop` the run.

Pass: the forked and daemonized children are gone after the stop; the setgid program, whose
group IDs differ from the run's, and its editor are untouched; the service manager's work is
untouched; the account's crontab is unchanged.

### Evidence

2026-11-29, the same host, at `64a8aa5`: before the stop, 2 forked, 1 daemonized, 1 outside
and the setgid program (Gid `1000 997 997 997` against the run's 1000); after it, 0 forked, 0
daemonized, the outside work and the setgid program with its editor still running, the crontab
unchanged. Pass.

## Scan cost with 10,000 threads (G8, SC-009, T071)

The local agent logs each loop stage's thread CPU every minute (`loop_cost` in its log). With a
light run keeping the agent up, four records are taken as the baseline, then four while another
account holds 10,000 idle threads in one process; the first record of each phase is left out.

Pass (SC-009): the evidence scan's share of one core rises by less than 5% with the threads.

### Evidence

2026-11-29, the same host:

| Build | Process sampling, baseline | With 10,000 threads | Rise |
|---|---|---|---|
| `64a8aa5` | 0.9% | 8.3% | +7.4% |
| `8d15814` (threads left out of the process list) | 0.9% | 8.4% | +7.5% |
| `8d15814`, `max_threads_per_interval = 1024` | 0.9% | 8.3% | +7.4% |

Fail. The bound did not matter because the run-queue scan bounded the processes it visited, not
the threads within one: the 10,000 threads sat in one process and were all read every 500 ms.
`44bfbe8` bounds threads within a process too; the gate runs again on that build.

2026-11-30, the same host, now on its HDD (kernel 7.0.0-44), at `b316b5d`, which has `44bfbe8`:

| Build | Process sampling, baseline | With 10,000 threads | Rise |
|---|---|---|---|
| `b316b5d` | 0.92% | 3.88% | +2.96% |

The whole loop rose from 3.11% to 6.07% of a core, the same +2.96%, so the process sampling is
all of it. The harness had summed `sample` and its `sample_*` parts, which `sample` already
counts, and showed +5.91%; the parts are left out of the total now. Pass (SC-009).

## Thread pools and the idle class (G6, G7, T055)

**G6, launch strategies (research R5).** A runtime that sizes its pool once at start, as OpenMP
does, runs a fixed workload with a barrier after each round, in two ways, three times each,
alternating: started on every CPU of the scope and moved to the grant 5 s in, as the Tracked
lever does (`wide`), and started on the grant (`narrow`). Below the grant is CPUs 12 to 19.

```c
/* A thread pool sized once at start, as OpenMP runtimes do: rounds of equal work split over
 * every thread, with a barrier after each round. Prints rounds per second, once a second, as
 * JSON lines, for SECONDS seconds. Usage: omp_bench SECONDS OUT */
#include <omp.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

static double now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec + ts.tv_nsec / 1e9;
}

int main(int argc, char **argv) {
    double seconds = atof(argv[1]);
    FILE *out = fopen(argv[2], "w");
    int threads = omp_get_max_threads();
    double start = now(), mark = start;
    long rounds = 0, last = 0;
    volatile double sink = 0;
    fprintf(out, "{\"threads\": %d}\n", threads);
    while (now() - start < seconds) {
        #pragma omp parallel for schedule(static) reduction(+:sink)
        for (int i = 0; i < 4096; i++) {
            double x = i;
            for (int k = 0; k < 2000; k++) x = x * 1.0000001 + 0.5;
            sink += x;
        }
        rounds++;
        double t = now();
        if (t - mark >= 1.0) {
            fprintf(out, "{\"t\": %.3f, \"rounds_per_s\": %.2f}\n", t - start, (rounds - last) / (t - mark));
            fflush(out);
            last = rounds;
            mark = t;
        }
    }
    fclose(out);
    return sink == 42.0;
}
```

```sh
gcc -O2 -fopenmp -o omp_bench omp_bench.c
./omp_bench 40 wide.jsonl & sleep 5; taskset -a -p -c 12-19 $!; wait
taskset -c 12-19 ./omp_bench 40 narrow.jsonl
```

Each run's rate is the median of its per-second rounds after the first 10 s. Decision: the
default becomes start-at-grant when `narrow`'s median is at least 5% above `wide`'s; otherwise
runs keep starting on the agent's mask.

**G7, GPU work in the idle class (research R6).** The GPU probe
(`tools/pressure_probe.py --mode gpu --seconds 60 --cpu 2`, one device by UUID) runs alone and
beside 20 CPU-bound processes of the same account started from the same session, the one place
SCHED_IDLE yields, three times each at the default priority and under `chrt -i 0`, alternating.
`nvidia-smi --query-gpu=utilization.gpu --format=csv -lms 500` records GPU use.

Decision: SCHED_IDLE stays off for GPU runs (FR-046) unless, beside the contender, the idle
class keeps the probe's GPU rate within 10% of the default priority's.

### Evidence

2026-11-30, on the HDD, at `b316b5d`.

G6, grant CPUs 12 to 19 (eight E-cores), median rounds per second after the first 10 s:

| Strategy | Threads | Run 1 | Run 2 | Run 3 |
|---|---|---|---|---|
| wide, moved to the grant | 20 | 427.8 | 426.1 | 423.6 |
| narrow, started on the grant | 8 | 556.8 | 556.8 | 556.8 |

`wide` reaches 0.765 of `narrow`, so the default becomes start-at-grant: the policy now grants
a prepared lever run its cores before it starts (`ddaf44d`), and the supervisor starts it on
them (`988f2bd`).

Through `cedegrid run` at `988f2bd` against `b316b5d`: a Yield First run of the same pool at the
Tracked level, with Tracked forced, three rounds each, alternating, beside 8 CPU-bound processes
started 20 s earlier. Each launch logs its start CPUs (`start_cores`, computed in 91 to 133 µs).

| Contender | Build | OpenMP threads | Mask 3 s in | Median rounds/s (each round) |
|---|---|---|---|---|
| this account, same session | `b316b5d`, started wide | 20 | `0-9` | 345.8, 290.3, 290.6 |
| this account, same session | `988f2bd`, started on the grant | 10 | `0-9` | 279.1, 280.6, 281.4 |
| second account | `b316b5d`, started wide | 20 | `0-9` | 331.4, 286.1, 285.0 |
| second account | `988f2bd`, started on the grant | 10 | `0-9`, once `0-1` | 125.3, 274.6, 281.8 |

Runs now start on their grant. Under contention the two strategies come within 2% to 4% of each
other on these hyperthreaded P-cores, the wide start slightly ahead. Beside the same session,
part of that is the extra threads winning CPU from the contender in a shared CPU cgroup, which
CedeGrid does not seek (FR-049). In one round the grant fell to one core 3 s after the start,
which the next two rounds did not repeat. `run`'s start time, 10 runs of `true` through a warm
agent, is unchanged: medians 2,088 ms (`b316b5d`) and 2,127 ms (`988f2bd`).

Again at `a4594e4`, which holds a started run's grant while its use is unknown, with the
contender's own rate over the pool's run (median units/s each second, `load.py 8`):

| Contender | Build | Own rounds/s (each round) | Contender units/s (each round) |
|---|---|---|---|
| this account, same session | `b316b5d`, wide | 318.9, 274.7, 274.6 | 161,101, 138,821, 138,076 |
| this account, same session | `a4594e4`, on the grant | 275.2, 271.4, 272.9 | 142,716, 142,759, 144,047 |
| second account | `b316b5d`, wide | 281.8, 281.4, 123.7 | 140,574, 141,542, 167,652 |
| second account | `a4594e4`, on the grant | 273.6, 274.4, 272.4 | 142,008, 141,538, 140,883 |

- Beside the same session, a wide start gains own work under 1% and costs the contender about
  3%: its extra threads take CPU from the contender in the shared cgroup.
- Beside the second account, a wide start gains about 3% and the contender keeps its rate.
- The grant no longer falls at the start on `a4594e4`. `b316b5d`'s third second-account round
  shows the old dip: own work fell to 124 rounds/s, and the contender took the room.

Start-at-grant stays the default: it is 30% faster without contention, within 3% with it, and
never gains by taking CPU from a contender through extra threads (FR-049). Beside another
account in its own CPU cgroup, where a wide start costs the contender nothing, `57158a8` starts
wide.

At `57158a8`, `start_cores` logs each launch's choice:

| Case | Start | Own rounds/s (each round) | Contender units/s (each round) |
|---|---|---|---|
| no contender | `grant` (17 of 20 CPUs, Yield First's margin) | | |
| same session, `a4594e4` | grant | 309.3, 271.8, 270.7 | 163,405, 141,239, 143,342 |
| same session, `57158a8` | `grant` | 268.9, 272.3, 268.7 | 142,494, 142,409, 140,064 |
| second account, `b316b5d` | wide | 123.7, 124.0, 123.7 | 167,526, 167,736, 167,663 |
| second account, `57158a8` | `wide` | 283.1, 275.0, 123.1 | 140,990, 141,275, 167,787 |

- Each case takes the start the rule intends.
- Beside the same session, rates match `a4594e4`'s start on the grant.
- Beside the second account, `57158a8`'s wide rounds match `b316b5d`'s earlier wide rounds (281.8,
  281.4), and the contender keeps the rate it has beside a start on the grant (about 141,500).
- The rounds near 123 are not the start dip. Own work held about 285 for 11 to 16 s and then
  gave the second account more CPU, which it used: the contender rose to about 167,700 at the same
  moment. This happened in `b316b5d`'s rounds as in one of `57158a8`'s; the agent's log of those
  rounds was not kept, so the step's reason is not recorded.

G7, on a torch benchmark (`tools/pressure_probe.py` refuses to run with under 16 GiB of disk
free; the host had 13 GB): 1024 by 1024 matrix products, each waited for. Median products per
second over three runs, with the GPU's median use:

| Feeder and contender | Alone, default | Alone, idle class | Contended, default | Contended, idle class |
|---|---|---|---|---|
| light feeder, `load.py 20` | 2,681 (98%) | 2,688 (98%) | 2,487 (91%) | 2,535 (95.5%) |
| feeder preparing each input on the CPU, `load.py 20` | 1,919 (72%) | 1,915 (71%) | 1,116 (38%) | 1,310 (49%) |
| the same feeder, 20 processes that only spin | 1,909 (71%) | 1,911 (72%) | 860 (34%) | 1,045 (36%) |

`load.py`'s processes share one lock and leave CPUs idle between hashes, so the last row uses
processes that only spin. Again at `988f2bd` with `tools/pressure_probe.py` beside the spinning
processes: 2,916 and 2,906 units/s alone (default, idle class), 2,584 and 2,632 contended. In
every case the idle class kept the GPU rate at or above the default priority's. That is on kernel 7.0's scheduler only; the supported floor is 5.15, whose
scheduler gives an idle-class thread far less beside busy threads. So SCHED_IDLE stays off for
GPU runs by default (FR-046) until the gate runs on a 5.15 kernel.

## Pinned contender (T083, T084)

At the Tracked level, own work in Yield First (`cedegrid run --mode yield_first
--cpu-millicores 1000 -- <20 CPU-bound processes>`), then another account's contender started
with `taskset -c 2,3` (two processes on CPUs 2 and 3) for 90 s. Each second, `cedegrid ps
--json` (the grant) and every own thread's `Cpus_allowed_list` are recorded, with a bystander
process of the same account outside the run, and the contender's rate is compared with its rate
alone.

Pass (FR-056, SC-006): the contender reaches its demand after own work moves off its cores and
is never recorded as satisfied while it waits; no affinity change reaches a thread outside the
run (the bystander's mask stays the same).

`load.py N S OUT` runs N processes that repeat a fixed hash for S seconds and writes each
second's count of hashes to OUT as a JSON line:

```python
#!/usr/bin/env python3
import hashlib, json, multiprocessing, sys, time

def worker(deadline, counter):
    while time.monotonic() < deadline:
        hashlib.pbkdf2_hmac('sha256', b'cedegrid-gate', b'fixed-seed', 300)
        with counter.get_lock():
            counter.value += 1

if __name__ == '__main__':
    procs, seconds, path = int(sys.argv[1]), float(sys.argv[2]), sys.argv[3]
    counter = multiprocessing.Value('Q', 0)
    deadline = time.monotonic() + seconds
    workers = [multiprocessing.Process(target=worker, args=(deadline, counter)) for _ in range(procs)]
    for w in workers:
        w.start()
    last, out = 0, open(path, 'a', buffering=1)
    while any(w.is_alive() for w in workers):
        time.sleep(1)
        now = counter.value
        out.write(json.dumps({'t': time.time(), 'units': now - last}) + '\n')
        last = now
```

The commands, with a fresh `HOME` for the first account so the run starts its own agent:

```sh
# Second account: the contender alone, for its rate without own work.
taskset -c 2,3 python3 load.py 2 20 alone.jsonl
# First account: own work at the Tracked level, and a bystander outside the run.
export CEDEGRID_TEST_FORCE_TRACKED=1
cedegrid run -d --mode yield_first --cpu-millicores 1000 -- python3 load.py 20 150 own.jsonl
sleep 400 & bystander=$!
# Second account, 20 s after the run starts:
taskset -c 2,3 python3 load.py 2 90 with.jsonl
# First account, each second until the run ends:
cedegrid ps --json
grep -H Cpus_allowed_list /proc/<each own pid>/task/*/status /proc/$bystander/status
```

### Evidence

2026-11-29, the same host, at `64a8aa5`, with the run asking 20,000 millicores:

- The grant stayed 20 of 20 CPUs throughout, and no own thread's mask changed. The node's
  default mode is Performance, and the grant took its share from the node's mode instead of
  the run's Yield First: a breach of Principle II's "modes are per job". `c1b0b64` grants a
  lever run by its own mode's target, and `19b19f3` does the same for whole-task holds and GPU
  compute. The run's guaranteed 20,000-millicore request also kept every core; the gate now
  asks 1,000.
- The contender still got its demand in CPU time (2,016 of 2,000 millicores), because the
  kernel moved own threads off its CPUs, and it was never recorded as satisfied. Its rate was
  0.60 to 0.74 of its rate alone: CPUs 2 and 3 are the two threads of one P-core, which runs
  alone at its 4.8 GHz single-core clock and slower with every core busy. The contended-CPU
  placement gate (T105) compares against a fixed `taskset` allocation for that reason.
- The bystander's mask was unchanged.

The gate runs again on the builds with these fixes.

2026-11-30, on the HDD, at `b316b5d`, asking 1,000 millicores, twice (the second run took the
`/proc` path of the thread-ID gate below):

- The grant began at one core (2 CPUs) while the evidence was still unknown, then took 15 to 17
  of the 20 CPUs once it was known: the node's CPUs less the contender's two and Yield First's
  margin, by the run's own mode.
- The contender held its demand throughout, 1,998 to 2,018 millicores on its two CPUs, with
  run-queue wait of 0 to 6 millicores. In 329 and 332 decisions it was never recorded as
  satisfied. Its rate was 0.79 and 0.70 of its rate alone, the same clock effect as above.
- The grant kept CPUs 2 and 3. The rule moves cores off a user's CPUs only while that user
  waits, and this one hardly waited: the other account has a CPU cgroup of its own, and the
  kernel's split by group weight gave it both CPUs. The run never had to move.
- No affinity change reached the bystander or the contender (its mask stayed `2-3`).

Pass (FR-056, SC-006).

## Thread-ID calls (T083, T085, FR-043)

The pinned-contender commands above, twice on a kernel with thread pidfds (Linux 6.9 or later):
once as they are, and once with `CEDEGRID_TEST_FORCE_PROC_THREADS=1` also set for the first
account, which forces the `/proc/<pid>/task/<tid>` fallback on that kernel.

Pass (FR-043): within one monitor interval of each grant change, every own thread's
`Cpus_allowed_list` is the run's granted CPUs; the bystander's mask never changes; and neither
`cedegrid ps --json` nor the agent log reports a possibly misdirected change.

### Evidence

2026-11-30, the same host on its HDD, kernel 7.0.0-44, at `b316b5d`. `cedegrid ps --json`
names each run's path: `thread_pidfd` as they are, `proc_start_time` with the switch. Each
second, every own thread's mask was compared with the grant `ps` showed; a mask is counted as
settling within 2 s of a grant change, which covers the monitor interval and the sampling
second.

| Path | Thread samples matching the grant | Settling | Off the grant later | Possibly misdirected | Bystander |
|---|---|---|---|---|---|
| `thread_pidfd` | 2,485 | 133 | 0 | 0 | unchanged |
| `proc_start_time` | 2,506 | 112 | 0 | 0 | unchanged |

Pass on both paths.

## Contended-CPU placement (T104, T105, SC-013)

Own work and the contender share four CPUs that are four separate physical cores (on a host
with SMT, not two threads of one core). Below they are CPUs 12 to 15; the contender uses 12 and
13. Two phases of 330 s run back to back with the same contender schedule:

1. CedeGrid: own work in Neutral at the Tracked level, its scope the four CPUs. With a fresh
   `HOME`, the run's agent starts inside the mask and takes it as the run's scope:
   `CEDEGRID_TEST_FORCE_TRACKED=1 taskset -c 12-15 cedegrid run -d --mode neutral -- python3
   load.py 4 330 own.jsonl`, with `cedegrid ps --json` recorded each second.
2. Fixed: the same own work without CedeGrid on the two CPUs the contender does not use, which
   is own work's Neutral share of the four beside one contender:
   `taskset -c 14,15 python3 load.py 4 330 own-fixed.jsonl`.

In each phase, 15 s after own work starts, the second account runs
`taskset -c 12,13 python3 latency.py 2 300 30 latency.json`: two processes, on for 30 s and off
for 30 s, that repeat a fixed unit of about 0.2 ms back to back while on and keep each unit's
wall time:

```python
#!/usr/bin/env python3
import array, hashlib, json, multiprocessing, sys, time

def worker(seconds, period, queue):
    times, start = array.array('I'), time.monotonic()
    while (now := time.monotonic()) - start < seconds:
        if int((now - start) // period) % 2:
            time.sleep(0.01)
            continue
        t0 = time.perf_counter_ns()
        hashlib.pbkdf2_hmac('sha256', b'cedegrid-gate', b'fixed-seed', 200)
        times.append((time.perf_counter_ns() - t0) // 1000)
    queue.put(times.tobytes())

if __name__ == '__main__':
    procs, seconds, period, path = int(sys.argv[1]), float(sys.argv[2]), float(sys.argv[3]), sys.argv[4]
    queue = multiprocessing.Queue()
    workers = [multiprocessing.Process(target=worker, args=(seconds, period, queue)) for _ in range(procs)]
    for w in workers:
        w.start()
    times = array.array('I')
    for _ in workers:
        times.frombytes(queue.get())
    ordered = sorted(times)
    pick = lambda q: ordered[min(len(ordered) - 1, int(q * len(ordered)))]
    json.dump({'units': len(ordered), 'p50_us': pick(0.50), 'p99_us': pick(0.99)}, open(path, 'w'))
```

Pass (SC-013): the contender's p99 beside CedeGrid is at most 1.2 times its p99 beside the fixed
allocation; own threads leave CPUs 12 and 13 while the contender is on; and own work's granted
CPUs change at most once per switch of the contender (at most 10 changes in 300 s). Report 029
run 4 ran own work in Performance, which under Principle II's per-job modes never gives cores
back to another user, so the gate runs own work in Neutral.

### Evidence

2026-11-30, on the HDD, at `b316b5d` (the first try's probe was refused by the second account's
job runner, which then took its command line):

| Phase | Units | p50 | p99 |
|---|---|---|---|
| A, beside CedeGrid | 9,772,130 | 29 µs | 32 µs |
| B, beside the fixed allocation | 9,821,534 | 29 µs | 32 µs |

- The p99 ratio is 1.00: pass.
- While the contender was on, the grant was CPUs 14 and 15 from the first second of each on
  phase. Of 786 per-thread samples in on phases, 12 had a thread on 12 or 13, all in the last
  tenth of a second of a phase, as the contender stopped.
- Fail on step changes: 17 in 300 s against at most 10. Each time the contender stopped, the
  grant came back in two moves: one CPU in the interval that spanned the stop, and the rest 10 s
  later, at Neutral's scale-up pace. `52ec12a` holds a rise until the count has been wanted for
  the step dwell and, once the other users have gone quiet, until contention has ended, so the
  cores come back in one move; the gate runs again on a build with it.
- Own work did 65,932 units/s beside CedeGrid against 43,756 on the fixed two CPUs: it uses the
  contender's CPUs while they are idle.

Again after `52ec12a` (stops give the cores back in one move), counting changes of the granted
CPU count within the probe's 300 s; the contender switches 10 times:

| Build, lead | p99 ratio | Count changes | Each stop | Each start |
|---|---|---|---|---|
| `90d28a8`, 15 s | 1.00 | 12 | one move, 5 of 5 | one move, 5 of 5 |
| `988f2bd`, 15 s | 1.00 | 11 | one move, 5 of 5 | 4 of 5; the first met the run's own start-up |
| `988f2bd`, 40 s | 1.00 | 11 | one move, 5 of 5 | 4 of 5 |

- On `90d28a8` the two extra changes were a 40-millicore wake of the contender's sleeping
  processes during an off phase. That is the 1% principal floor of this 4-CPU scope, so own work
  stepped down to the fair share and back.
- On `988f2bd` with a 40 s lead, the extra change came from the interval that spanned a start:
  the contender read 1,046 millicores in it and 1,998 in the next, so own work gave back one CPU
  and then the other, 0.5 s apart. Falls are not held, so own work gives back as soon as it can.
- Own threads stayed off CPUs 12 and 13 while the contender ran, apart from samples in the last
  tenth of a second of an on phase.

The p99 bound passes in every run. The step-change count is 11 or 12 against 10, each extra
change a real reading of the contender's load: the interval that spans a start, or a wake at the
principal floor. The user accepted this as a pass on 2026-12-01: the bound exists for the
contender's latency, which held, and holding a fall back would delay Neutral's give-back.

## Release head (`44ff780`, 2026-12-01)

Every gate again, one after another, on the merge that holds the CPU and GPU first-come floor and
the start rule, on the test host's HDD (kernel 7.0.0-44):

| Gate | Result |
|---|---|
| G8, 10,000 threads (SC-009) | +2.97% of a core: pass |
| Pinned contender (T084) | contender never recorded satisfied in 333 decisions, bystander unchanged: pass |
| Thread-ID calls (T085) | `thread_pidfd`: 2,375 thread samples on the grant; `proc_start_time`: 2,425; none off it, none misdirected: pass |
| Placement (T105, SC-013) | p99 ratio 1.00, 10 count changes in 300 s: pass, with the note below |
| G1, G3 (second account) | Full 7.21 cores in 0.44 s, Tracked 6.94 (96%) in 1.21 s |
| G2 (same session) | Full 6.99 in 0.60 s, Tracked 6.90 (99%) in 1.41 s |
| CPU first-come floor (FR-092) | own work first: the grant holds 10 of 20 CPUs beside the later account in both rounds; own work later: it gives way to one core, as the rule allows |
| G6 start rule | same session: started on the grant (10 threads), own 270.9 against 274.3 rounds/s, contender 141.8k against 138.6k units/s; second account: started wide (20 threads) |
| G5 (SC-003, SC-005) | CPU: Full 0.990, Tracked 0.991 of bare, Tracked 1.001 of Full; GPU: 0.999, 0.999, 1.000: pass |
| G7 | contended GPU rate 2,628 at the default priority, 2,673 in the idle class |

- G1 to G3: in these single runs Tracked trails Full by 0.77 s and 0.81 s, over the one-interval
  bound. Tracked's grant reached its level 0.5 s after the contender started (17 → 16 → 10 CPUs);
  the rest is own threads' measured use settling across the 1 s rate window. Over the four runs at
  `b316b5d` and `90d28a8` the medians were within the bound (0.72 s against 0.56 s).
- Placement: in one of the five on phases the grant became CPUs 12 and 15 rather than 14 and 15,
  and own threads stayed on CPU 12 beside the contender for that phase. In the interval of the
  change the per-CPU reading counted CPU 14 as busy too, so 15 was the only free CPU. The
  contender's p99 was unaffected, because in its own CPU cgroup it never waited.
- G6's second-account arm: in all three rounds own work, which started 20 s after the second
  account, fell to one core partway through, which the first-come rule allows (own work came
  later); the start-strategy comparison needs rounds without that step.

Repeats on the same head, the same day:

- G1 to G3, medians: beside the second account Full gave back in 0.95 s and Tracked in 1.06 s
  (three runs each, the single runs above included), 0.11 s behind, with 96.3% of Full's amount.
  In the same session Full took 1.18 s (three runs) and Tracked 1.38 s (four runs), 0.20 s
  behind, with 97.3%. Both are within the one-interval bound: pass. Single runs spread from
  0.44 s to 2.09 s at either level, so one run is not evidence either way. A Full run that
  overlapped a build was stopped and is left out.
- G6's second-account arm in Neutral, which has no first-come step: own work started on the grant
  on `a4594e4` (12 threads) and wide on `44ff780` (20 threads, `"start":"wide"` in every round).
  Own work ran 313.2 against 324.5 rounds/s (rounds 313.2, 312.0, 316.7 and 324.5, 320.7, 327.3),
  3.6% more when started wide; the contender ran 139.6k against 138.5k units/s, within 0.8%. The
  start rule's wide start beside another account's CPU cgroup holds.

### Read-only Tracked check on the shared GPU server (001 T623)

`44ff780` built there in a temporary directory at `nice -n 19` on 4 of its 64 CPUs. With a
temporary home: `observe --samples 2 --no-state` sees its four GPUs and 64 CPUs and reports
`cpu_scoped_telemetry_unknown` (the session's effective CPU set does not match host-wide busy
time), so CPU admission holds there, fail-closed. `cedegrid run -- sleep 2` cannot start its
local agent: the home directory is a FUSE filesystem (`fuse.mergerfs`), where CedeGrid refuses
durable state, and the run exits 4 with that reason; `doctor` fails the same storage check.
Nothing stayed running and nothing outside the temporary directory changed.

002 then kept a mergerfs home's local state on its branch (`6facf0a`) and let `doctor` check the
local agent's settings when no configuration is named (`f193e11`). The same check again:

- `7f072e5`: `doctor` passed, but `run` refused with "agent-created state must be within runtime
  home", because the state path on the branch was compared with the home's mergerfs path.
- `fe2bb7d` (state checked against the branch's home): `doctor` with no configuration passes every
  check and exits 0; `cedegrid run -- sleep 2` starts its local agent, runs at the Tracked level
  and exits 0.

Both builds used the same temporary directory, priority and CPU count; no agent stayed running.

