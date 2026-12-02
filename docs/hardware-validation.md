# Hardware validation

Release 0.3.0 was qualified on the machines the maintainers have: macOS on Apple silicon, Linux
arm64 in a container, and Linux x64 on one host. The environments below were not verified on real
hardware before the release. Reports from people who run CedeGrid there are welcome; each one
helps close a gate in the [release record](release-0.3-gates.json).

## Not yet verified

| Environment | What was verified instead | Release gate |
| --- | --- | --- |
| macOS 14, the minimum, on Apple silicon | macOS 27 on Apple silicon | PLATFORM-MACOS-ARM64 |
| macOS on an Intel Mac, 14 or later | The binary is built on an Intel CI runner; no maintainer ran it on Intel hardware | PLATFORM-MACOS-X64, RECOVERY-MACOS |
| Linux at the minimum: glibc 2.35 and kernel 5.15 | arm64 on glibc 2.35 in a container with a 6.8 kernel; x64 on glibc 2.43 with a 7.0 kernel | PLATFORM-LINUX-X64, PLATFORM-LINUX-ARM64 |
| NVIDIA GPUs other than one consumer card: an RTX 5060 Ti and a data-center L4 in the release record | One RTX 2070, in earlier feature work | GPU-RTX5060TI, GPU-L4 |
| Three physical hosts: a durable coordinator, a durable agent and a replay agent | Single-host and container runs | PHYSICAL-THREE-HOST |
| Artifact load: three agents with concurrent 256 MiB uploads | Smaller loopback runs | ARTIFACT-CONTROL |

## What to run

Use the release's own files, and check them first:

```sh
sha256sum --check --ignore-missing SHA256SUMS     # macOS: shasum -a 256 --check --ignore-missing SHA256SUMS
```

### Any platform

Install with `install.sh` or from the tarball, as the [README](../README.md#install) shows, then:

```sh
cedegrid --version
cedegrid doctor --text --verbose
cedegrid run -- /bin/sh -c 'echo validation-ok; exit 3'; echo "exit $?"   # expect validation-ok, then exit 3
cedegrid ps
```

Also report `uname -srm`, the OS name and version, and on Linux `ldd --version | head -1`.

### NVIDIA GPU

On a machine you may load fully, with no one else's work on it:

```sh
nvidia-smi --query-gpu=name,driver_version --format=csv,noheader
cedegrid doctor --text --verbose     # the GPU lines
cedegrid run --gpu 1 -- nvidia-smi
```

The full GPU scenarios, with checkpoint, resume, drain and the release of the device's memory,
are in `tools/gpu_qualification.py` in the source archive. Read `python3
tools/gpu_qualification.py run --help` first. It drains the node it runs on, so never point it at
a shared server.

### Several hosts and artifact load

These follow [Validation](validation.md): `tools/two_node_validation.py` for work across nodes,
and `tools/artifact_load_qualification.py` for concurrent uploads. Both start their own services
and need hosts you control.

## How to report

Open an issue with the **Hardware validation report** template. Include:

- the environment from the table above, and the release version;
- the OS, kernel and glibc versions, the CPU model, and for a GPU its model and driver;
- each command you ran and its full output.

Before you post, remove host names, IP addresses, user names and home paths. Replace them with
placeholders such as `host-a`, `192.0.2.10`, `user` and `/home/user`. Keep the versions and the
hardware models, which the report needs.
