# CedeGrid release

From 0.3.0 on, CedeGrid ships as files on GitHub Releases only. The command-line tool installs
for one user with a script, and the Python and TypeScript SDKs are files attached to the same
release. Nothing is published to npm or PyPI. Version 0.2.0 stays on both registries, and
[Moving off npm and PyPI][migration-registries] covers an existing install. The 0.2.0
[qualification record][release-0.2-gates], [evidence][release-0.2-evidence] and
[contract][release-0.2-spec] are kept as they were.

The executable, Rust library, Python import and environment prefix are `cedegrid`/`CEDEGRID_`.
Runtime configuration is TOML 1.0. Rust 1.89, Python 3.10 and Node 22.14 are the compatibility
floors.

## Not verified in 0.3.0

Release 0.3.0 was qualified on the machines the maintainers have. Its gates for these
environments are recorded as blocked, with what each was checked on instead:

- macOS 14, the minimum, on Apple silicon: checked on macOS 27 on Apple silicon.
- macOS on an Intel Mac: not run; the Intel binary is built and packaged only.
- Linux at the minimum, glibc 2.35 with kernel 5.15: checked with glibc 2.35 on a 6.8 kernel on
  arm64, and on Ubuntu 26.04 on x64.
- The NVIDIA RTX 5060 Ti and L4 GPU scenarios: not run.
- Three physical hosts, and three agents uploading 256 MiB artifacts at once: not run.

If you run CedeGrid on one of these, [Hardware validation][hardware-validation] has the
commands and how to report the result.

## Version

The release version is the `version` in Cargo.toml's `[package]` table. Every release tool and
both release workflows read it through `tools/release_version.py`; nothing else names it.
`python3 tools/release_version.py --check` prints it, and fails unless `python/pyproject.toml`
and `npm/package.json` carry the same version. To start a release, change those three lines
together and run `cargo check` so Cargo.lock follows. The release's gates file is
`docs/release-MAJOR.MINOR-gates.json`, here [release-0.3-gates.json][release-0.3-gates].

## Release files

| File | What it holds |
| --- | --- |
| `install.sh` | The user-level installer, with the release version written in; the newest release's copy is at `releases/latest/download/install.sh` |
| `cedegrid.rb` | The Homebrew formula, with each macOS and Linux tarball's sha256 written in |
| `cedegrid-VERSION-linux-x64-gnu.tar.gz`, `cedegrid-VERSION-linux-arm64-gnu.tar.gz` | The CLI for Linux, glibc 2.35 and kernel 5.15 or newer |
| `cedegrid-VERSION-darwin-arm64.tar.gz`, `cedegrid-VERSION-darwin-x64.tar.gz` | The CLI for macOS 14 or newer |
| `cedegrid_VERSION_amd64.deb`, `cedegrid_VERSION_arm64.deb`, `cedegrid-system_VERSION_*.deb` | System mode packages, for administrators |
| `cedegrid-VERSION-py3-none-any.whl`, `cedegrid-VERSION.tar.gz` | The Python SDK, wheel and sdist |
| `cedegrid-VERSION.tgz` | The TypeScript SDK |
| `cedegrid-VERSION-source.tar.gz` | The reviewed source export |
| `SHA256SUMS` | One line for each file above, under the file's release name |

Each CLI archive holds one directory, `cedegrid-VERSION-TARGET/`, with the binary, LICENSE,
NOTICE and THIRD_PARTY_NOTICES.md. Because `SHA256SUMS` names each file as the release does,
`sha256sum -c --ignore-missing SHA256SUMS` works in a download directory, and `install.sh` finds
its tarball's line there.

The wheel holds the `cedegrid` package's Python files and metadata only, and the TypeScript SDK
tarball has no `bin` entry, no optional native packages and no install hook. Neither installs a
command; the CLI is its own file.

macOS binaries have an ad-hoc integrity signature after stripping build provenance paths. They
are not Developer ID signed or notarized.
Checksums and build attestations identify release files; no certificate-backed platform-signing
claim is made.

## Build and validate locally

`tools/build_native.py` produces immutable native candidates and their build records; it
remaps private paths, strips debug records and hashes the final binary. Linux cross builds use
Zig with a glibc 2.35 sysroot. ARM64 links preserve the Cortex-A53 erratum workaround through
LLVM. Release 0.3.0 has no Windows files. Native execution
on the minimum OS is still required after cross compilation.

`tools/build_packages.py --out NEW_DIRECTORY --binary TARGET=PATH ...` builds the wheel and
sdist, the TypeScript SDK tarball, one standalone archive per target, `install.sh` with the
version written in, and `cedegrid.rb` from [the formula template][homebrew-formula]
once all four macOS and Linux archives exist; `tools/release_manifest.py` checks that the formula
names exactly those archives with their sha256. It refuses an SDK tarball that declares a command, an optional native
package or an install hook, verifies embedded binary bytes, and scans extracted archive members,
including printable native strings, for accidental private data. The candidate job then builds
the System mode Debian packages, `cedegrid` and `cedegrid-system` for amd64 and arm64, with
`tools/build_deb.py` from the same two Linux binaries. Each package carries the license and the
notices of the CLI archive that holds its binary, under `/usr/share/doc`. Preserve failed
candidates and create a new candidate after fixes; resume only an unfinished package set without
rewriting its files.

`tools/verify_python_packages.py` installs the original wheel and an independently rebuilt
sdist on Python 3.10 to 3.14, and refuses a wheel that holds more than the SDK.
`tools/verify_package_interop.py` installs the TypeScript SDK from the candidate's tarball and
unpacks the native binary from its standalone archive, then passes metadata from workers of
both SDKs through native publication and SQLite, restarts the coordinator, and reads it back
with the other SDK. `tests/test_install_script.py` runs `install.sh` against release files
served on loopback.

`tools/release_manifest.py` freezes the reviewed source file hash map, writes `SHA256SUMS`,
checks each artifact hash and enforces the fixed gate set. Qualification records are excluded
from their own source digest. Its `--require-stable` mode fails for missing, changed,
unqualified or mismatched evidence. The 0.3 gate set drops 0.2's two registry gates and adds
`SDK-FILES` (the wheel, sdist and TypeScript SDK tarball, and that they hold the SDK only) and
`INSTALL-SCRIPT` (003 SC-012: `install.sh` on a clean account without root installs the pinned
version, and installs nothing from a changed tarball). The other gates keep the scenarios
[the 0.2 contract][release-0.2-spec] defines.

A gate that needs hardware the maintainers do not have is recorded as BLOCKED with its reason,
and the release notes list those environments. Only the hardware gates may ship that way: the
four `PLATFORM-*` gates, `RECOVERY-MACOS`, `PHYSICAL-THREE-HOST`, `GPU-RTX5060TI`, `GPU-L4` and
`ARTIFACT-CONTROL`. Each needs an `accepted` record with `by`, `on` (a date) and `reason`, for the
exact candidate; `--require-stable` then lists it under `accepted_blocked_gates`, never as
qualified. Every other gate must pass. [Hardware validation][hardware-validation] gives the
commands for each one and how to report a run, through the repository's issue template.

Before a merge into `main`, a release or a tag, one more gate applies: an independent security
review of the commit to be published, run in an isolated environment. Nothing is merged into
`main`, released or tagged until it has run on that exact commit and its findings are fixed or
accepted in writing.

## Publishing

Run `release-candidate.yml` in `build` mode to produce the original unqualified file set,
uploaded as `cedegrid-unqualified-VERSION`. The build matrix is for compilation; dedicated
baseline and physical-host evidence is still required, following
[GitHub's runner specifications](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).

Qualify those exact files, then record the gates in that build's `gates.json` and put each
evidence file it names under `evidence/`. Only these records leave the qualifying machines:

1. `python3 tools/qualification_evidence.py --private-words FILE pack DIRECTORY --out
   qualification-evidence.tar` checks the records and writes one reproducible tar, then prints its
   sha256. `FILE` lists, one per line, the words that must never appear: host names, account names,
   private network names. The check also refuses, whatever the list holds, home paths other than
   placeholders, addresses outside the documentation ranges, email addresses, user IDs, file
   owners, GPU UUIDs, MAC addresses and local or private network host names. It prints only the
   file, the line and the kind of each finding, never the value.
2. Attach the tar to a draft release, which only people with write access can see. Never
   publish that release.
3. Run `release-candidate.yml` in `accept-qualified` mode on a GitHub-hosted runner, with the
   build run's ID, the draft release's tag and the printed sha256. It takes the release files
   from the build run itself, checks the tar's sha256, unpacks only `gates.json` and
   `evidence/*`, runs the same privacy check with the `PRIVACY_WORDS` secret (the same word
   list), and checks every gate with `--require-stable` before it uploads
   `cedegrid-qualified-VERSION`. No step writes a summary, and no input or log line names a
   machine, a path or an account.

`release.yml` takes the accept run's ID. It rechecks the source, every file hash and every stable
gate, and checks that `SHA256SUMS` matches the manifest. With its `publish` input set, in the
repository's release environment, it attests the files and creates the GitHub Release
`vVERSION` with them and `SHA256SUMS`, unchanged. It never rebuilds or repackages, uses no
registry credentials, and stops without overwriting anything when the release already exists.
This file is the release's notes, so its links are absolute and name the release tag. The default
dispatch verifies only. Attestations follow the
[official provenance guidance](https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/use-artifact-attestations).

Two second channels install the same version. After the release job, the `homebrew-tap` job
downloads the published `cedegrid.rb` and `SHA256SUMS`, checks the formula with
`tools/update_homebrew_tap.py`, and pushes it to the tap
[sidcatkr/homebrew-cedegrid](https://github.com/sidcatkr/homebrew-cedegrid) as
`Formula/cedegrid.rb`, with the tap's README from `packaging/homebrew/tap-README.md`; that is what
`brew install sidcatkr/cedegrid/cedegrid` installs. It needs the `HOMEBREW_TAP_TOKEN` secret in
the release environment: a fine-grained token for that repository alone, with read and write
access to its contents. It is a job of its own, so it can be re-run alone. crates.io gets this
commit's crate for `cargo install --locked cedegrid` when the `publish_crate` input is also set,
after the GitHub Release exists, in a job of its own with read-only repository access; it needs
the `CARGO_REGISTRY_TOKEN` secret in the release environment and the crate name on crates.io.
A first job builds and checks the package with no secret; the upload then runs in a second job,
on a fresh runner, without building again.

## Migration and retained limits

Drain and stop the old services, supervisors and workload writers before upgrade.
The [migration guide][migration-0.2] explains effective-path-preserving config
conversion, explicit offline state upgrade, immutable rollback bundles, and held
legacy work. Mixed-version rolling upgrade and in-place downgrade are unsupported.

GPU sharing remains best effort. Hostile-code isolation, arbitrary unmediated
process descendants, hard VRAM partitions, and unqualified optional controls are
outside the stable claim. Preserve [LICENSE][license], [NOTICE][notice], and
collected dependency license texts. NVIDIA driver libraries, application assets,
credentials, private host details, and raw deployment evidence are excluded from
public artifacts. See [guarantees][guarantees].

[guarantees]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/guarantees.md
[hardware-validation]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/hardware-validation.md
[homebrew-formula]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/packaging/homebrew/cedegrid.rb
[license]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/LICENSE
[migration-0.2]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/migration-0.2.md
[migration-registries]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/migration-registries.md
[notice]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/NOTICE
[release-0.2-evidence]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/release-0.2-evidence.md
[release-0.2-gates]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/release-0.2-gates.json
[release-0.2-spec]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/release-0.2-spec.md
[release-0.3-gates]: https://github.com/sidcatkr/CedeGrid/blob/v0.3.0/docs/release-0.3-gates.json
