//! Durable observations and attempt-fenced result receipts on one local host.
//!
//! Receipt acceptance is not artifact publication. The caller must first durably
//! publish content (including its parent directory) and verify its digest. This
//! module accepts one final receipt per task; it cannot prevent duplicate execution
//! or make a workload's external side effects idempotent.

use crate::model::{Decision, Snapshot};
use crate::namespace::{Namespace, NamespaceGuard};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DATABASE_FILENAME: &str = "state.sqlite3";
/// How long a write waits for the journal's lock.
pub(crate) const JOURNAL_WAIT: Duration = Duration::from_secs(5);
/// How long an attempt pin waits for it: a busy pin defers its report to the next interval.
pub(crate) const PIN_WAIT: Duration = Duration::from_millis(50);
const BUSY_FIRST_US: u64 = 1_000;
const BUSY_CAP_US: u64 = 16_000;
/// How long observations are kept, and at most how many (FR-081).
pub const OBSERVATION_RETENTION_MS: u64 = 24 * 3600 * 1000;
pub const OBSERVATION_ROWS: u64 = 200_000;
#[cfg(unix)]
const INITIALIZATION_LOCK_FILENAME: &str = ".storage-profile.lock";
/// Unified schema fence. Schema 6 adds the terminal `cancelled` task status.
/// Legacy 0.1 databases require explicit offline upgrade.
pub const SCHEMA_VERSION: i64 = 6;
pub const DELETE_EXTRA_SCHEMA_VERSION: i64 = 6;
pub const MAX_SCHEMA_VERSION: i64 = 6;
/// The 0.2 schema, which migrates in place when the state is opened.
pub const IN_PLACE_SCHEMA_VERSION: i64 = 5;

/// SQLite transaction and storage-assurance profile. The replayable variant is
/// an explicit deployment opt-in for non-authoritative, replay-safe local state.
/// It admits the FUSE namespace limitation, not known broken locking or I/O.
/// No profile permits a live change or ignores synchronization errors.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StorageProfile {
    #[default]
    WalFull,
    DeleteExtra,
    BurstReplayDeleteExtra,
}
impl StorageProfile {
    pub fn name(self) -> &'static str {
        match self {
            Self::WalFull => "wal_full",
            Self::DeleteExtra => "delete_extra",
            Self::BurstReplayDeleteExtra => "burst_replay_delete_extra",
        }
    }
    pub fn journal_mode(self) -> &'static str {
        match self {
            Self::WalFull => "wal",
            Self::DeleteExtra | Self::BurstReplayDeleteExtra => "delete",
        }
    }
    pub fn schema_version(self) -> i64 {
        match self {
            Self::WalFull => SCHEMA_VERSION,
            Self::DeleteExtra => DELETE_EXTRA_SCHEMA_VERSION,
            Self::BurstReplayDeleteExtra => MAX_SCHEMA_VERSION,
        }
    }
    pub fn synchronous(self) -> i64 {
        match self {
            Self::WalFull => 2,
            Self::DeleteExtra | Self::BurstReplayDeleteExtra => 3,
        }
    }
    pub fn is_replayable(self) -> bool {
        self == Self::BurstReplayDeleteExtra
    }
    pub fn assurance(self) -> StorageAssurance {
        if self.is_replayable() {
            StorageAssurance::ReplayableLocal
        } else {
            StorageAssurance::DurableLocal
        }
    }
    fn parse(name: &str) -> Result<Self> {
        match name {
            "wal_full" => Ok(Self::WalFull),
            "delete_extra" => Ok(Self::DeleteExtra),
            "burst_replay_delete_extra" => Ok(Self::BurstReplayDeleteExtra),
            _ => bail!("unknown persisted storage profile {name:?}"),
        }
    }
}

/// The local state's permitted role, independent of successful SQLite commits.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StorageAssurance {
    #[default]
    DurableLocal,
    ReplayableLocal,
}
impl StorageAssurance {
    pub fn name(self) -> &'static str {
        match self {
            Self::DurableLocal => "durable_local",
            Self::ReplayableLocal => "replayable_local",
        }
    }
    pub fn detail(self) -> &'static str {
        match self {
            Self::DurableLocal => {
                "Known local filesystem; durability depends on reliable OS/storage sync and locking"
            }
            Self::ReplayableLocal => {
                "Non-authoritative replay-safe local state only; no host/power-loss or filesystem-daemon-failure durability and no namespace barrier claimed; local state may be lost or corrupt and requires authoritative reconciliation"
            }
        }
    }
}

/// Requires the upstream WAL-reset race fix; see <https://www.sqlite.org/wal.html>.
pub const MIN_SQLITE_VERSION_NUMBER: i32 = 3_051_003;

pub fn sqlite_version() -> String {
    rusqlite::version().to_owned()
}

pub fn sqlite_version_supported(version_number: i32) -> bool {
    version_number >= MIN_SQLITE_VERSION_NUMBER
}

pub fn runtime_sqlite_supported() -> bool {
    sqlite_version_supported(rusqlite::version_number())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoragePreflight {
    pub requested_path: PathBuf,
    /// Canonical nearest existing ancestor; a path under home is not assumed local.
    pub inspected_path: PathBuf,
    pub filesystem: String,
    pub supported: bool,
    pub detail: String,
    /// The mount's own type where it says more than `filesystem`, such as `fuse.mergerfs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_type: Option<String>,
}

impl StoragePreflight {
    /// The file system type as people know it: the mount's own type where known.
    pub fn shown_type(&self) -> &str {
        self.mount_type.as_deref().unwrap_or(&self.filesystem)
    }

    /// Why the state cannot be kept here, naming the path and its file system, in one sentence.
    pub fn refusal(&self) -> String {
        format!(
            "cannot keep the state in {}: {}",
            self.requested_path.display(),
            self.detail
        )
    }

    /// Explicit deployment selection can accept a FUSE namespace with no proven
    /// backing directory barrier. The operator must first verify actual locking
    /// and process-crash behavior; this classification supplies no such proof.
    /// Unknown/network/volatile filesystems are never blanket-admitted.
    pub fn admitted_by(&self, profile: StorageProfile) -> bool {
        self.supported || (profile.is_replayable() && self.filesystem == "fuse")
    }
}

/// Inspects filesystem capability without creating directories or opening SQLite.
/// Unknown, network, FUSE, overlay, and memory-backed storage fail closed. A known
/// local filesystem still depends on the OS and storage honoring sync requests.
pub fn preflight(path: &Path) -> Result<StoragePreflight> {
    ensure!(
        !path.as_os_str().is_empty(),
        "state directory must not be empty"
    );
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut ancestor = absolute.as_path();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor
                    .parent()
                    .context("no existing ancestor for state directory")?;
            }
            Err(error) => return Err(error).context("cannot inspect state directory ancestor"),
        }
    }
    // A missing component followed by `..` could traverse into an existing mount
    // which the nearest-ancestor check never inspected. Require that portion of
    // a not-yet-created path to be direct child names instead of interpreting it.
    let missing_suffix = absolute.strip_prefix(ancestor)?;
    ensure!(
        !missing_suffix
            .components()
            .any(|component| component == std::path::Component::ParentDir),
        "parent traversal after a missing path component is unsupported; use the resolved destination path"
    );
    let inspected_path = ancestor
        .canonicalize()
        .context("cannot resolve state directory ancestor")?;
    ensure!(
        inspected_path.is_dir(),
        "state directory ancestor is not a directory"
    );
    let (filesystem, supported) = inspect_filesystem(&inspected_path)?;
    #[cfg(target_os = "linux")]
    let mount_type = (filesystem == "fuse")
        .then(|| std::fs::read_to_string("/proc/self/mountinfo").ok())
        .flatten()
        .and_then(|table| mount_type_in(&table, &inspected_path));
    #[cfg(not(target_os = "linux"))]
    let mount_type = None;
    let detail = if supported {
        "Known local filesystem; durability still depends on reliable OS/storage sync and locking"
            .to_owned()
    } else {
        unsupported_detail(&filesystem, mount_type.as_deref().unwrap_or(&filesystem))
    };
    Ok(StoragePreflight {
        requested_path: absolute,
        inspected_path,
        filesystem,
        supported,
        detail,
        mount_type,
    })
}

/// Why a file system cannot hold the state: `class` is the preflight's classification and
/// `shown` the type people know it by.
pub fn unsupported_detail(class: &str, shown: &str) -> String {
    let why = match class {
        "fuse" => "is a FUSE file system",
        "nfs" | "smb" | "ceph" | "lustre" => "is a network file system",
        "overlay" => "is an overlay file system",
        "tmpfs" | "ramfs" => "keeps files only in memory",
        "unknown" => "is a file system type CedeGrid does not know",
        _ => "is not a local disk file system CedeGrid keeps state on",
    };
    format!("{shown} {why}; keep the state on a local disk file system such as ext4, xfs or APFS")
}

/// The type of the mount that holds `path` in a `/proc/self/mountinfo` table, such as
/// `fuse.mergerfs`: the deepest mount point above it, the last one where mounts stack.
pub fn mount_type_in(table: &str, path: &Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for line in table.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let (Some(point), Some(kind)) = (left.split(' ').nth(4), right.split(' ').next()) else {
            continue;
        };
        let point = PathBuf::from(unescape_mount_field(point));
        if path.starts_with(&point) {
            let depth = point.components().count();
            if best.as_ref().is_none_or(|(deepest, _)| depth >= *deepest) {
                best = Some((depth, kind.to_owned()));
            }
        }
    }
    best.map(|(_, kind)| kind)
}

/// A mountinfo field with its octal escapes (`\040` for a space) decoded.
fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let octal = bytes.get(index + 1..index + 4).and_then(|digits| {
            std::str::from_utf8(digits)
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 8).ok())
        });
        match (bytes[index], octal) {
            (b'\\', Some(byte)) => {
                out.push(byte);
                index += 4;
            }
            (byte, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Name-based classification is intentionally conservative, including on systems
/// where a filesystem has a local-looking name but is not marked local by the OS.
pub fn filesystem_supported(name: &str, locally_mounted: bool) -> bool {
    locally_mounted
        && matches!(
            name,
            "apfs" | "hfs" | "ufs" | "ext" | "xfs" | "btrfs" | "zfs" | "f2fs" | "jfs" | "nilfs"
        )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn inspect_filesystem(path: &Path) -> Result<(String, bool)> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).context("state path contains NUL")?;
    let mut storage = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: c_path is NUL-terminated and storage points to enough writable memory.
    let result = unsafe { libc::statfs(c_path.as_ptr(), storage.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).context("statfs failed for state directory");
    }
    // SAFETY: a successful statfs initialized the entire output structure.
    let storage = unsafe { storage.assume_init() };
    #[cfg(target_os = "macos")]
    let (name, local) = {
        use std::ffi::CStr;
        // SAFETY: macOS statfs returns a NUL-terminated f_fstypename field.
        let name = unsafe { CStr::from_ptr(storage.f_fstypename.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        (name, (storage.f_flags & libc::MNT_LOCAL as u32) != 0)
    };
    #[cfg(target_os = "linux")]
    let (name, local) = {
        // Filesystem magic is a 32-bit value even where statfs stores it in a
        // signed machine word; normalize away sign extension on 32-bit Linux.
        let name = match storage.f_type as u32 {
            0xef53 => "ext",
            0x5846_5342 => "xfs",
            0x9123_683e => "btrfs",
            0x2fc1_2fc1 => "zfs",
            0xf2f5_2010 => "f2fs",
            0x3153_464a => "jfs",
            0x3434 => "nilfs",
            0x6969 => "nfs",
            0x517b | 0xff53_4d42 => "smb",
            0x6573_5546 => "fuse",
            0x794c_7630 => "overlay",
            0x0102_1994 => "tmpfs",
            0x8584_58f6 => "ramfs",
            0x00c3_6400 => "ceph",
            0x0bd0_0bd0 => "lustre",
            _ => "unknown",
        };
        (name.to_owned(), true)
    };
    let supported = filesystem_supported(&name, local);
    Ok((name, supported))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn inspect_filesystem(_path: &Path) -> Result<(String, bool)> {
    Ok(("unknown".to_owned(), false))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Assigned,
    Completed,
    NeedsReconciliation,
    /// Terminal: the job was cancelled and the task never runs again.
    Cancelled,
}

impl TaskStatus {
    fn from_database(value: &str) -> Result<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "assigned" => Ok(Self::Assigned),
            "completed" => Ok(Self::Completed),
            "needs_reconciliation" => Ok(Self::NeedsReconciliation),
            "cancelled" => Ok(Self::Cancelled),
            _ => bail!("unknown task status {value:?}; refusing to infer recovery behavior"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskRecord {
    pub task_id: String,
    pub replay_safe: bool,
    pub status: TaskStatus,
    pub generation: u64,
    pub assignment_id: Option<String>,
    pub receipt_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResultReceipt {
    pub task_id: String,
    pub generation: u64,
    pub receipt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DurabilitySettings {
    #[serde(default)]
    pub profile: StorageProfile,
    #[serde(default)]
    pub assurance: StorageAssurance,
    #[serde(default)]
    pub assurance_detail: String,
    #[serde(default)]
    pub busy_timeout_ms: u64,
    pub journal_mode: String,
    pub synchronous: i64,
    pub foreign_keys: bool,
    pub schema_version: i64,
}

pub struct StateStore {
    pub(crate) connection: Journal,
    path: PathBuf,
    profile: StorageProfile,
    // Last field: SQLite must close before the final lifecycle reference.
    namespace_guard: NamespaceGuard,
}

impl StateStore {
    pub fn open(state_dir: &Path) -> Result<Self> {
        Self::open_with_busy_timeout(state_dir, Duration::from_secs(5))
    }

    /// The SQLite lock wait is independently adjustable; it is not a workload
    /// drain, termination, lease, or release-confirmation deadline.
    pub fn open_with_busy_timeout(state_dir: &Path, busy_timeout: Duration) -> Result<Self> {
        Self::open_with_profile_and_busy_timeout(state_dir, StorageProfile::default(), busy_timeout)
    }

    pub fn open_with_profile(state_dir: &Path, profile: StorageProfile) -> Result<Self> {
        Self::open_with_profile_and_busy_timeout(state_dir, profile, Duration::from_secs(5))
    }

    /// Open a provisioned journal for an existing session. This path never
    /// creates directories or database files, changes permissions, adopts a
    /// legacy profile, or migrates schemas. SQLite may maintain its own normal
    /// WAL/rollback bookkeeping for an already initialized database.
    pub fn open_existing_with_profile(state_dir: &Path, profile: StorageProfile) -> Result<Self> {
        ensure_existing_state(state_dir)?;
        let guard = Namespace::new(state_dir)?.acquire(None, Duration::from_secs(30))?;
        Self::open_existing_with_profile_guarded(state_dir, profile, guard)
    }

    pub fn open_existing_with_profile_guarded(
        state_dir: &Path,
        profile: StorageProfile,
        namespace_guard: NamespaceGuard,
    ) -> Result<Self> {
        Self::open_existing_with_wait_guarded(state_dir, profile, namespace_guard, JOURNAL_WAIT)
    }

    /// As `open_existing_with_profile_guarded`, with its own lock wait (an attempt pin's).
    pub(crate) fn open_existing_with_wait_guarded(
        state_dir: &Path,
        profile: StorageProfile,
        namespace_guard: NamespaceGuard,
        wait: Duration,
    ) -> Result<Self> {
        namespace_guard.validate_root(state_dir)?;
        ensure!(
            runtime_sqlite_supported(),
            "SQLite {} is unsupported: require >=3.51.3",
            sqlite_version()
        );
        let capability = preflight(state_dir)?;
        ensure!(capability.admitted_by(profile), "{}", capability.refusal());
        validate_private_state_leaf(state_dir)?;
        let canonical_dir = state_dir
            .canonicalize()
            .context("existing state directory is missing")?;
        let before = existing_private_state_identity(state_dir, &canonical_dir)?;
        let path = canonical_dir.join(DATABASE_FILENAME);
        // Do not call InitializationLock/prepare_private_state: both have creation
        // behavior. The absence of SQLITE_OPEN_CREATE closes the check/open race.
        let connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .context("cannot open existing private state database")?;
        ensure!(
            existing_private_state_identity(state_dir, &canonical_dir)? == before,
            "existing state identity changed while opening SQLite"
        );
        verify_sqlite_named_inode(&connection)?;
        let connection = Journal::with_wait(connection, wait)?;
        connection.pragma_update(None, "synchronous", profile.synchronous())?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        #[cfg(target_os = "macos")]
        {
            connection.pragma_update(None, "fullfsync", "ON")?;
            connection.pragma_update(None, "checkpoint_fullfsync", "ON")?;
        }
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version == profile.schema_version(),
            "existing state schema {version} differs from required schema {}; initialization or migration is forbidden",
            profile.schema_version()
        );
        let persisted = persisted_profile(&connection)?
            .context("existing state has no persisted storage profile; adoption is forbidden")?;
        ensure!(
            persisted == profile,
            "existing state storage profile mismatch: database uses {}, requested {}",
            persisted.name(),
            profile.name()
        );
        let store = Self {
            connection,
            path,
            profile,
            namespace_guard,
        };
        store.verify_durability()?;
        ensure!(
            preflight(state_dir)?.admitted_by(profile),
            "existing state filesystem changed while opening SQLite"
        );
        ensure!(
            existing_private_state_identity(state_dir, &canonical_dir)? == before,
            "existing state identity changed during validation"
        );
        verify_sqlite_named_inode(&store.connection)?;
        Ok(store)
    }

    /// Existing databases have an immutable persisted profile. A different
    /// requested profile is refused before any journal-mode change; migration
    /// and recovery use the original SQLite connection/transaction abstraction.
    /// Provision a fresh store before starting services. The schema fence
    /// rejects old binaries on reopen; an old binary concurrently entering
    /// its own first-open path does not participate in this initialization lock.
    pub fn open_with_profile_and_busy_timeout(
        state_dir: &Path,
        profile: StorageProfile,
        busy_timeout: Duration,
    ) -> Result<Self> {
        let guard = Namespace::new(state_dir)?.acquire(None, busy_timeout)?;
        Self::open_with_profile_timeout_guarded(state_dir, profile, busy_timeout, guard)
    }

    pub fn open_with_profile_guarded(
        state_dir: &Path,
        profile: StorageProfile,
        guard: NamespaceGuard,
    ) -> Result<Self> {
        Self::open_with_profile_timeout_guarded(state_dir, profile, Duration::from_secs(5), guard)
    }

    fn open_with_profile_timeout_guarded(
        state_dir: &Path,
        profile: StorageProfile,
        busy_timeout: Duration,
        namespace_guard: NamespaceGuard,
    ) -> Result<Self> {
        namespace_guard.validate_root(state_dir)?;
        validate_private_state_leaf(state_dir)?;
        if state_dir.exists() {
            reject_database_links(&state_dir.canonicalize()?)?;
        }
        reject_legacy_before_mutation(state_dir)?;
        ensure!(
            busy_timeout.as_millis() <= i32::MAX as u128,
            "SQLite busy timeout exceeds supported range"
        );
        ensure!(
            runtime_sqlite_supported(),
            "SQLite {} is unsupported: require >=3.51.3 for the WAL-reset fix",
            sqlite_version()
        );
        let capability = preflight(state_dir)?;
        ensure!(capability.admitted_by(profile), "{}", capability.refusal());
        validate_private_state_leaf(state_dir)?;
        create_directory_with_profile(state_dir, profile, &mut sync_directory)
            .context("cannot durably create state directory")?;
        // Resolve again after creation: nested mounts and symlinks must not turn
        // an accepted ancestor into an unchecked database destination.
        let capability = preflight(state_dir)?;
        ensure!(
            capability.admitted_by(profile),
            "state filesystem changed or is unsupported: {}",
            capability.filesystem
        );
        let canonical_dir = state_dir.canonicalize()?;
        let path = canonical_dir.join(DATABASE_FILENAME);
        // Scope permissions to the verified state leaf and its SQLite files;
        // never change the process umask or permissions of existing ancestors.
        let _initialization = InitializationLock::acquire(&canonical_dir, busy_timeout)?;
        prepare_private_state(state_dir, &canonical_dir)?;
        reject_database_links(&canonical_dir)?;
        let connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .context("cannot open private state database")?;
        let connection = Journal::with_wait(connection, busy_timeout)?;
        let existing_version: i64 =
            connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            matches!(
                existing_version,
                0 | IN_PLACE_SCHEMA_VERSION | SCHEMA_VERSION
            ),
            "state upgrade required: schema {existing_version}; use offline state upgrade"
        );
        ensure!(
            existing_version >= 0,
            "invalid negative database schema {existing_version}"
        );
        ensure!(
            existing_version <= profile.schema_version(),
            "database schema {existing_version} is newer than supported schema {} for profile {}",
            profile.schema_version(),
            profile.name()
        );
        let current_mode: String =
            connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        let persisted = persisted_profile(&connection)?;
        let table_count: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='table'",
            [],
            |row| row.get(0),
        )?;
        if let Some(existing) = persisted {
            ensure!(
                existing == StorageProfile::WalFull
                    || existing_version == existing.schema_version()
                    || existing_version == IN_PLACE_SCHEMA_VERSION,
                "persisted rollback profile schema fence is invalid; refusing automatic repair"
            );
            ensure!(
                existing == profile,
                "storage profile mismatch: database uses {}, requested {}; live profile transitions are forbidden",
                existing.name(),
                profile.name()
            );
            ensure!(
                current_mode.eq_ignore_ascii_case(existing.journal_mode()),
                "persisted storage profile and actual journal mode disagree; refusing automatic repair"
            );
        } else if existing_version != 0 || table_count != 0 {
            // Pre-profile releases only supported WAL/FULL. An unmarked database
            // with another journal mode is not silently adopted or converted.
            ensure!(
                profile == StorageProfile::WalFull && current_mode.eq_ignore_ascii_case("wal"),
                "legacy state must retain WAL/FULL; profile adoption requires a verified offline transition"
            );
        } else if !current_mode.eq_ignore_ascii_case(profile.journal_mode()) {
            // Only the serialized, empty first-open path changes journal mode.
            connection.pragma_update(None, "journal_mode", profile.journal_mode())?;
        }
        connection.pragma_update(None, "synchronous", profile.synchronous())?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        #[cfg(target_os = "macos")]
        {
            connection.pragma_update(None, "fullfsync", "ON")?;
            connection.pragma_update(None, "checkpoint_fullfsync", "ON")?;
        }
        let store = Self {
            connection,
            path,
            profile,
            namespace_guard,
        };
        // A current, explicitly profiled database needs only connection-local
        // settings and validation. Re-entering migration would take a write
        // reservation and rewrite schema metadata on every concurrent reopen.
        if existing_version != SCHEMA_VERSION || persisted.is_none() {
            store.migrate()?;
        }
        store.verify_durability()?;
        // Request the strongest available namespace sync under both assurances.
        // Replayable storage does not claim that this supplies a backing barrier.
        sync_directory(&canonical_dir).context("cannot synchronize database directory")?;
        Ok(store)
    }

    /// Opens an existing database without migrations or logical state changes.
    /// SQLite may maintain WAL shared-memory bookkeeping on the local filesystem.
    pub fn open_read_only(state_dir: &Path) -> Result<Self> {
        Self::open_read_only_checked(state_dir, None)
    }

    /// Pins the expected profile while preserving a strictly read-only database
    /// handle. Missing legacy metadata is interpreted as WAL/FULL only.
    pub fn open_read_only_with_profile(state_dir: &Path, profile: StorageProfile) -> Result<Self> {
        Self::open_read_only_checked(state_dir, Some(profile))
    }

    fn open_read_only_checked(state_dir: &Path, expected: Option<StorageProfile>) -> Result<Self> {
        ensure_existing_state(state_dir)?;
        let guard = Namespace::new(state_dir)?.acquire(None, Duration::from_secs(30))?;
        Self::open_read_only_guarded(state_dir, expected, guard)
    }

    pub fn open_read_only_guarded(
        state_dir: &Path,
        expected: Option<StorageProfile>,
        namespace_guard: NamespaceGuard,
    ) -> Result<Self> {
        Self::open_read_only_format_guarded(state_dir, expected, namespace_guard, false)
    }
    pub(crate) fn open_legacy_read_only_guarded(
        state_dir: &Path,
        profile: StorageProfile,
        namespace_guard: NamespaceGuard,
    ) -> Result<Self> {
        ensure!(
            namespace_guard.is_exclusive(),
            "legacy state inspection requires exclusive namespace protection"
        );
        Self::open_read_only_format_guarded(state_dir, Some(profile), namespace_guard, true)
    }
    fn open_read_only_format_guarded(
        state_dir: &Path,
        expected: Option<StorageProfile>,
        namespace_guard: NamespaceGuard,
        allow_legacy: bool,
    ) -> Result<Self> {
        namespace_guard.validate_root(state_dir)?;
        ensure!(
            runtime_sqlite_supported(),
            "SQLite {} is unsupported: require >=3.51.3",
            sqlite_version()
        );
        let capability = preflight(state_dir)?;
        ensure!(
            capability.admitted_by(expected.unwrap_or_default()),
            "{}",
            capability.refusal()
        );
        let canonical_dir = state_dir
            .canonicalize()
            .context("state directory does not exist")?;
        reject_database_links(&canonical_dir)?;
        let path = canonical_dir.join(DATABASE_FILENAME);
        let connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let profile = persisted_profile(&connection)?.unwrap_or_default();
        ensure!(
            !profile.is_replayable() || expected == Some(profile),
            "replayable local state requires explicit profile selection"
        );
        ensure!(
            expected.is_none_or(|expected| expected == profile),
            "storage profile mismatch during read-only open"
        );
        connection.pragma_update(None, "synchronous", profile.synchronous())?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self {
            connection: Journal::without_wait(connection),
            path,
            profile,
            namespace_guard,
        };
        if allow_legacy {
            let settings = store.durability_settings()?;
            let legacy = match profile {
                StorageProfile::WalFull => 2,
                StorageProfile::DeleteExtra => 3,
                StorageProfile::BurstReplayDeleteExtra => 4,
            };
            ensure!(
                !profile.is_replayable()
                    && matches!(settings.schema_version, version if version == legacy || version == IN_PLACE_SCHEMA_VERSION || version == SCHEMA_VERSION),
                "unsupported legacy snapshot schema"
            );
            ensure!(
                settings
                    .journal_mode
                    .eq_ignore_ascii_case(profile.journal_mode()),
                "legacy snapshot storage profile mismatch"
            );
            verify_assurance(&store.connection, profile)?;
        } else {
            store.verify_durability_for(true)?;
        }
        Ok(store)
    }

    /// How many lock waits this connection began, and the longest of them.
    pub fn lock_waits(&self) -> (u64, Duration) {
        self.connection
            .busy_wait()
            .map_or((0, Duration::ZERO), |busy| {
                (busy.waits.get(), busy.longest.get())
            })
    }

    pub fn namespace_guard(&self) -> NamespaceGuard {
        self.namespace_guard.clone()
    }

    pub fn storage_profile(&self) -> StorageProfile {
        self.profile
    }

    pub fn database_path(&self) -> &Path {
        &self.path
    }

    pub fn sqlite_version(&self) -> String {
        sqlite_version()
    }

    /// Run one write with the lock wait cut to `wait`, the connection's own limit restored after
    /// it on every path (R84).
    pub fn within<T>(&self, wait: Duration, write: impl FnOnce() -> Result<T>) -> Result<T> {
        struct Restore<'a>(Option<(&'a BusyWait, Duration)>);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                if let Some((busy, limit)) = self.0 {
                    busy.limit.set(limit);
                }
            }
        }
        let _restore = Restore(
            self.connection
                .busy_wait()
                .map(|busy| (busy, busy.limit.replace(wait))),
        );
        write()
    }

    pub fn durability_settings(&self) -> Result<DurabilitySettings> {
        Ok(DurabilitySettings {
            profile: self.profile,
            assurance: self.profile.assurance(),
            assurance_detail: self.profile.assurance().detail().into(),
            // A custom busy handler reads 0 from the pragma, so the store reports its own limit.
            busy_timeout_ms: match self.connection.busy_wait() {
                Some(busy) => u64::try_from(busy.limit.get().as_millis())?,
                None => u64::try_from(self.connection.pragma_query_value(
                    None,
                    "busy_timeout",
                    |row| row.get::<_, i64>(0),
                )?)?,
            },
            journal_mode: self
                .connection
                .pragma_query_value(None, "journal_mode", |row| row.get(0))?,
            synchronous: self
                .connection
                .pragma_query_value(None, "synchronous", |row| row.get(0))?,
            foreign_keys: self
                .connection
                .pragma_query_value(None, "foreign_keys", |row| row.get(0))?,
            schema_version: self
                .connection
                .pragma_query_value(None, "user_version", |row| row.get(0))?,
        })
    }

    fn verify_durability(&self) -> Result<()> {
        self.verify_durability_for(false)
    }

    /// Read-only handles also accept schema 5, so a snapshot can precede the
    /// first open that migrates it.
    fn verify_durability_for(&self, read_only: bool) -> Result<()> {
        verify_assurance(&self.connection, self.profile)?;
        let actual = self.durability_settings()?;
        ensure!(
            actual
                .journal_mode
                .eq_ignore_ascii_case(self.profile.journal_mode()),
            "SQLite did not enable requested journal mode {}: {:?}",
            self.profile.journal_mode(),
            actual.journal_mode
        );
        ensure!(
            actual.synchronous == self.profile.synchronous(),
            "SQLite did not enable requested synchronous setting {}",
            self.profile.synchronous()
        );
        ensure!(actual.foreign_keys, "SQLite did not enable foreign keys");
        ensure!(
            actual.schema_version == self.profile.schema_version()
                || (read_only && actual.schema_version == IN_PLACE_SCHEMA_VERSION),
            "unsupported database schema {}",
            actual.schema_version
        );
        Ok(())
    }

    fn transaction(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(
            &self.connection,
            TransactionBehavior::Immediate,
        )?)
    }

    fn migrate(&self) -> Result<()> {
        // Rebuilding `tasks` follows SQLite's table-rebuild procedure: foreign
        // keys off outside the transaction, checked before it commits.
        self.connection.pragma_update(None, "foreign_keys", "OFF")?;
        let migrated = self.migrate_schema();
        let restored = self.connection.pragma_update(None, "foreign_keys", "ON");
        migrated?;
        restored?;
        Ok(())
    }

    fn migrate_schema(&self) -> Result<()> {
        let transaction = self.transaction()?;
        let version: i64 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version <= self.profile.schema_version(),
            "database schema {version} is newer than supported schema {} for selected profile",
            self.profile.schema_version()
        );
        if version == 0 {
            transaction.execute_batch(
                "CREATE TABLE observations (
                    id INTEGER PRIMARY KEY,
                    node_id TEXT NOT NULL,
                    observed_at_unix_ms INTEGER NOT NULL CHECK(observed_at_unix_ms >= 0),
                    snapshot_json TEXT NOT NULL CHECK(json_valid(snapshot_json)),
                    decision_json TEXT NOT NULL CHECK(json_valid(decision_json))
                ) STRICT;
                CREATE TABLE tasks (
                    task_id TEXT PRIMARY KEY NOT NULL,
                    replay_safe INTEGER NOT NULL CHECK(replay_safe IN (0, 1)),
                    status TEXT NOT NULL CHECK(status IN ('queued','assigned','completed','needs_reconciliation','cancelled')),
                    generation INTEGER NOT NULL DEFAULT 0 CHECK(generation >= 0),
                    assignment_id TEXT,
                    receipt_hash TEXT,
                    CHECK((status = 'completed') = (receipt_hash IS NOT NULL))
                ) STRICT;
                CREATE TABLE assignments (
                    assignment_id TEXT PRIMARY KEY NOT NULL,
                    task_id TEXT NOT NULL REFERENCES tasks(task_id),
                    generation INTEGER NOT NULL CHECK(generation > 0),
                    UNIQUE(task_id, generation)
                ) STRICT;
                PRAGMA user_version = 1;",
            )?;
        }
        if version < 2 {
            transaction.execute_batch(
                "CREATE TABLE executions (
                    assignment_id TEXT PRIMARY KEY REFERENCES assignments(assignment_id),
                    request_json TEXT NOT NULL CHECK(json_valid(request_json)),
                    record_json TEXT NOT NULL CHECK(json_valid(record_json))
                ) STRICT;
                CREATE TABLE execution_events (
                    id INTEGER PRIMARY KEY,
                    assignment_id TEXT NOT NULL REFERENCES executions(assignment_id),
                    record_json TEXT NOT NULL CHECK(json_valid(record_json))
                ) STRICT;
                PRAGMA user_version = 2;",
            )?;
        }
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS state_storage_profile (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                profile TEXT NOT NULL CHECK(profile IN ('wal_full','delete_extra','burst_replay_delete_extra'))
            ) STRICT;",
        )?;
        transaction.execute(
            "INSERT OR IGNORE INTO state_storage_profile(singleton,profile) VALUES (1,?1)",
            [self.profile.name()],
        )?;
        ensure!(
            persisted_profile(&transaction)? == Some(self.profile),
            "storage profile changed during migration"
        );
        if self.profile.is_replayable() && version == 0 {
            transaction.execute_batch(
                "CREATE TABLE state_storage_assurance (
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                    assurance TEXT NOT NULL CHECK(assurance='replayable_local')
                ) STRICT;
                INSERT INTO state_storage_assurance VALUES (1,'replayable_local');",
            )?;
        }
        verify_assurance(&transaction, self.profile)?;
        migrate_task_statuses(&transaction)?;
        // Every profile fences all 0.1 writable readers.
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.commit()?;
        Ok(())
    }

    /// Observation and the exact policy decision are one atomic record under the
    /// selected storage assurance. Replayable local records are not authority.
    pub fn append_observation(&self, snapshot: &Snapshot, decision: &Decision) -> Result<i64> {
        ensure!(
            snapshot.node_id == decision.node_id,
            "snapshot and decision node IDs differ"
        );
        ensure!(
            crate::model::supported_schema(snapshot.schema_version)
                && crate::model::supported_schema(decision.schema_version),
            "unsupported observation schema version"
        );
        // Persist the caller's actual mode. Recording a live-agent decision is
        // diagnostic state only; this method never authorizes or launches work.
        let timestamp = i64::try_from(snapshot.observed_at_unix_ms)
            .context("observation timestamp exceeds SQLite integer range")?;
        let snapshot_json = serde_json::to_string(snapshot)?;
        let decision_json = serde_json::to_string(decision)?;
        let transaction = self.transaction()?;
        transaction.execute(
            "INSERT INTO observations(node_id, observed_at_unix_ms, snapshot_json, decision_json) VALUES (?1,?2,?3,?4)",
            params![snapshot.node_id, timestamp, snapshot_json, decision_json],
        )?;
        let id = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(id)
    }

    /// Delete observations older than `max_age_ms` before `now_unix_ms` and beyond the newest
    /// `max_rows`, in one statement (FR-081). Rows arrive in time order, so each bound is an
    /// ID below which everything goes, and the larger one applies.
    pub fn prune_observations(
        &self,
        now_unix_ms: u64,
        max_age_ms: u64,
        max_rows: u64,
    ) -> Result<usize> {
        let cutoff = i64::try_from(now_unix_ms.saturating_sub(max_age_ms))
            .context("observation cutoff exceeds SQLite integer range")?;
        let rows = i64::try_from(max_rows).context("observation row cap is too large")?;
        Ok(self.connection.execute(
            "DELETE FROM observations WHERE id < MAX(
                (SELECT MAX(id) FROM observations) - ?2 + 1,
                COALESCE((SELECT id FROM observations WHERE observed_at_unix_ms >= ?1 ORDER BY id LIMIT 1),
                         (SELECT MAX(id) + 1 FROM observations)))",
            params![cutoff, rows],
        )?)
    }

    /// Newest-first, bounded by the caller; zero returns no observations.
    pub fn observations(&self, limit: usize) -> Result<Vec<serde_json::Value>> {
        let limit = i64::try_from(limit).context("observation limit is too large")?;
        let mut statement = self.connection.prepare(
            "SELECT id,snapshot_json,decision_json FROM observations ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut output = Vec::new();
        for row in rows {
            let (id, snapshot, decision) = row?;
            output.push(serde_json::json!({
                "id": id,
                "snapshot": serde_json::from_str::<serde_json::Value>(&snapshot)?,
                "decision": serde_json::from_str::<serde_json::Value>(&decision)?,
            }));
        }
        Ok(output)
    }

    /// Idempotent submission may not change the original replay-safety contract.
    pub fn submit(&self, task_id: &str, replay_safe: bool) -> Result<()> {
        ensure!(
            !self.profile.is_replayable() || replay_safe,
            "replayable local storage requires replay-safe tasks"
        );
        ensure!(!task_id.trim().is_empty(), "task ID must not be empty");
        let transaction = self.transaction()?;
        let existing = transaction
            .query_row(
                "SELECT replay_safe FROM tasks WHERE task_id=?1",
                [task_id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?;
        if let Some(existing) = existing {
            ensure!(
                existing == replay_safe,
                "task already exists with a different replay-safety contract"
            );
        } else {
            transaction.execute(
                "INSERT INTO tasks(task_id,replay_safe,status) VALUES (?1,?2,'queued')",
                params![task_id, replay_safe],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// A retried assignment request returns its existing active generation.
    /// Assignment IDs are globally unique and cannot be recycled after uncertainty.
    pub fn assign(&self, task_id: &str, assignment_id: &str) -> Result<u64> {
        ensure!(
            !assignment_id.trim().is_empty(),
            "assignment ID must not be empty"
        );
        let transaction = self.transaction()?;
        let current = read_task(&transaction, task_id)?;
        let existing: Option<(String, i64)> = transaction
            .query_row(
                "SELECT task_id,generation FROM assignments WHERE assignment_id=?1",
                [assignment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((existing_task, generation)) = existing {
            ensure!(
                existing_task == task_id
                    && generation as u64 == current.generation
                    && current.status == TaskStatus::Assigned,
                "assignment ID already belongs to another or inactive attempt"
            );
            transaction.commit()?;
            return Ok(current.generation);
        }
        let unreleased: i64 = transaction.query_row(
            "SELECT count(*) FROM executions e JOIN assignments a USING(assignment_id) WHERE a.task_id=?1 AND json_extract(e.record_json,'$.phase') IS NOT 'released'",
            [task_id], |row| row.get(0),
        )?;
        ensure!(
            unreleased == 0,
            "prior local allocation remains reserved; reconciliation required before replacement assignment"
        );
        ensure!(
            current.status == TaskStatus::Queued,
            "task is not queued: {:?}",
            current.status
        );
        let generation = i64::try_from(current.generation)?
            .checked_add(1)
            .context("attempt generation exhausted")?;
        transaction.execute(
            "INSERT INTO assignments(assignment_id,task_id,generation) VALUES (?1,?2,?3)",
            params![assignment_id, task_id, generation],
        )?;
        transaction.execute(
            "UPDATE tasks SET status='assigned',generation=?2,assignment_id=?3 WHERE task_id=?1",
            params![task_id, generation, assignment_id],
        )?;
        transaction.commit()?;
        Ok(generation as u64)
    }

    /// Loss of execution certainty queues only declared replay-safe tasks.
    /// Unsafe tasks require explicit operator reconciliation in a future executor.
    pub fn mark_uncertain(&self, task_id: &str, generation: u64) -> Result<TaskStatus> {
        let transaction = self.transaction()?;
        let status = mark_uncertain_in(&transaction, task_id, generation)?;
        transaction.commit()?;
        Ok(status)
    }

    /// Accepts a receipt only after the caller has durably published verified
    /// content. A lost-ACK resend of the same accepted generation/digest returns
    /// the same success receipt; any different or stale final result is rejected.
    pub fn accept_result(
        &self,
        task_id: &str,
        generation: u64,
        receipt_hash: &str,
    ) -> Result<ResultReceipt> {
        ensure!(
            !self.profile.is_replayable(),
            "final result acceptance requires strong authoritative storage; replayable local state cannot accept results"
        );
        ensure!(
            !receipt_hash.trim().is_empty(),
            "receipt hash must not be empty"
        );
        let transaction = self.transaction()?;
        let current = read_task(&transaction, task_id)?;
        ensure!(
            current.generation == generation && generation > 0,
            "stale or invalid attempt generation"
        );
        if current.status == TaskStatus::Completed {
            ensure!(
                current.receipt_hash.as_deref() == Some(receipt_hash),
                "task already completed with a different result receipt"
            );
        } else {
            ensure!(
                current.status == TaskStatus::Assigned,
                "task is not accepting results: {:?}",
                current.status
            );
            transaction.execute(
                "UPDATE tasks SET status='completed',receipt_hash=?2 WHERE task_id=?1",
                params![task_id, receipt_hash],
            )?;
        }
        transaction.commit()?;
        Ok(ResultReceipt {
            task_id: task_id.to_owned(),
            generation,
            receipt_hash: receipt_hash.to_owned(),
        })
    }

    pub fn task(&self, task_id: &str) -> Result<TaskRecord> {
        read_task(&self.connection, task_id)
    }

    pub fn status(&self, task_id: &str) -> Result<TaskStatus> {
        Ok(self.task(task_id)?.status)
    }
}

/// The host's allowance for unprotected (004 FR-015): one row in its own table of the
/// state database, set only by interactive setup. Every read fails closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Allowance {
    On {
        set_at_unix_ms: u64,
    },
    /// Off, with the reason when the record could not be read.
    Off {
        reason: Option<String>,
    },
}

const ALLOWANCE_SET_BY: &str = "interactive_setup";

/// Opens the existing database for the allowance only: a regular file, never through a link, on
/// a schema this build reads. A read opens it read-only, so it never rolls a journal back
/// before the schema is checked.
fn allowance_connection(state_dir: &Path, write: bool) -> Result<Connection> {
    ensure_existing_state(state_dir)?;
    // SQLite's no-follow refuses a link anywhere in the path, so the directory is resolved
    // first and only the database's own name is left to check.
    let directory = state_dir
        .canonicalize()
        .context("existing state directory cannot be resolved")?;
    let access = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let connection = Connection::open_with_flags(
        directory.join(DATABASE_FILENAME),
        access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_secs(2))?;
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        (IN_PLACE_SCHEMA_VERSION..=MAX_SCHEMA_VERSION).contains(&version),
        "state schema version {version} is not one this build reads"
    );
    Ok(connection)
}

/// Reads the allowance. A missing, corrupt or unreadable database, a missing table or row, a
/// schema this build does not read, or a row not set by interactive setup all read as off.
pub fn read_allowance(state_dir: &Path) -> Allowance {
    let read = || -> Result<Option<u64>> {
        let connection = allowance_connection(state_dir, false)?;
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='unprotected_allowance')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let row: Option<(i64, Option<i64>, String)> = connection
            .query_row(
                "SELECT enabled, set_at_unix_ms, set_by FROM unprotected_allowance WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        Ok(match row {
            Some((1, Some(at), by)) if by == ALLOWANCE_SET_BY && at >= 0 => Some(at as u64),
            _ => None,
        })
    };
    // No database yet means the allowance was never set: off, with nothing to report.
    if std::fs::symlink_metadata(state_dir.join(DATABASE_FILENAME))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Allowance::Off { reason: None };
    }
    match read() {
        Ok(Some(set_at_unix_ms)) => Allowance::On { set_at_unix_ms },
        Ok(None) => Allowance::Off { reason: None },
        Err(error) => Allowance::Off {
            reason: Some(format!("the allowance record cannot be read: {error:#}")),
        },
    }
}

/// Turns the allowance on. Only interactive setup calls this, after its two steps.
pub fn set_allowance(state_dir: &Path, at_unix_ms: u64) -> Result<()> {
    let mut connection = allowance_connection(state_dir, true)?;
    let at = i64::try_from(at_unix_ms).context("allowance time out of range")?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS unprotected_allowance (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            set_at_unix_ms INTEGER,
            set_by TEXT NOT NULL
        );",
    )?;
    transaction.execute(
        "INSERT OR REPLACE INTO unprotected_allowance (id, enabled, set_at_unix_ms, set_by) VALUES (1, 1, ?1, ?2)",
        params![at, ALLOWANCE_SET_BY],
    )?;
    transaction.commit()?;
    Ok(())
}

/// An unprotected grant that started on this host (004 data model). Later attempts of the same
/// run keep it, even once the allowance is off. It ends when an attempt of the run finishes
/// with its result taken, and when the allowance goes off while the run has nothing unreleased
/// here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveGrant {
    pub allowance_set_at_unix_ms: u64,
    pub started_unix_ms: u64,
}

/// Records that `task_id`'s grant, requested at `requested_unix_ms`, started here under the
/// allowance set at `allowance_set_at_unix_ms`. The first start's record stays.
pub fn record_grant(
    state_dir: &Path,
    task_id: &str,
    requested_unix_ms: u64,
    allowance_set_at_unix_ms: u64,
    started_unix_ms: u64,
) -> Result<()> {
    let connection = allowance_connection(state_dir, true)?;
    let time = |value: u64| i64::try_from(value).context("grant time out of range");
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS unprotected_grants (
            task_id TEXT NOT NULL,
            requested_unix_ms INTEGER NOT NULL,
            allowance_set_at_unix_ms INTEGER NOT NULL,
            started_unix_ms INTEGER NOT NULL,
            PRIMARY KEY (task_id, requested_unix_ms)
        );",
    )?;
    connection.execute(
        "INSERT OR IGNORE INTO unprotected_grants VALUES (?1, ?2, ?3, ?4)",
        params![
            task_id,
            time(requested_unix_ms)?,
            time(allowance_set_at_unix_ms)?,
            time(started_unix_ms)?
        ],
    )?;
    Ok(())
}

/// The record of `task_id`'s grant starting here, if any. Every read failure finds none.
pub fn active_grant(
    state_dir: &Path,
    task_id: &str,
    requested_unix_ms: u64,
) -> Option<ActiveGrant> {
    let read = || -> Result<Option<ActiveGrant>> {
        let connection = allowance_connection(state_dir, false)?;
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='unprotected_grants')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let row: Option<(i64, i64)> = connection
            .query_row(
                "SELECT allowance_set_at_unix_ms, started_unix_ms FROM unprotected_grants
                 WHERE task_id = ?1 AND requested_unix_ms = ?2",
                params![task_id, i64::try_from(requested_unix_ms)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((allowance, started)) => Some(ActiveGrant {
                allowance_set_at_unix_ms: u64::try_from(allowance)?,
                started_unix_ms: u64::try_from(started)?,
            }),
            None => None,
        })
    };
    if std::fs::symlink_metadata(state_dir.join(DATABASE_FILENAME)).is_err() {
        return None;
    }
    read().unwrap_or(None)
}

/// The allowance a grant's launch check reads (004 data model): the host's, or, where it is off,
/// the allowance a started run of this task began under here. An allowance that cannot be read
/// stays unreadable, so even a started run is refused.
pub fn allowance_for_run(state_dir: &Path, task_id: &str, requested_unix_ms: u64) -> Allowance {
    match read_allowance(state_dir) {
        Allowance::Off { reason: None } => active_grant(state_dir, task_id, requested_unix_ms)
            .map_or(Allowance::Off { reason: None }, |grant| Allowance::On {
                set_at_unix_ms: grant.allowance_set_at_unix_ms,
            }),
        allowance => allowance,
    }
}

/// The node's started, unreleased unprotected runs, read without the store's locks so `doctor`
/// can show them beside a running agent. No database yet has none.
pub fn read_unprotected_runs(
    state_dir: &Path,
) -> Result<Vec<crate::execution_model::UnprotectedRun>> {
    if std::fs::symlink_metadata(state_dir.join(DATABASE_FILENAME))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Vec::new());
    }
    crate::execution_state::unprotected_runs_on(&allowance_connection(state_dir, false)?)
}

/// Forgets every started grant; a restore calls this. A missing database or table has none.
pub fn clear_grants(state_dir: &Path) -> Result<()> {
    if std::fs::symlink_metadata(state_dir.join(DATABASE_FILENAME))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let connection = allowance_connection(state_dir, true)?;
    connection.execute_batch("DROP TABLE IF EXISTS unprotected_grants;")?;
    Ok(())
}

fn table_exists(connection: &Connection, name: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?)
}

/// Ends `task_id`'s started grant: an attempt of the run finished and its result was taken, so
/// a later launch under the same task is a new run and reads the host's allowance (004 data
/// model). A missing database or table has none.
pub fn end_grant(state_dir: &Path, task_id: &str) -> Result<()> {
    if std::fs::symlink_metadata(state_dir.join(DATABASE_FILENAME))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let connection = allowance_connection(state_dir, true)?;
    if table_exists(&connection, "unprotected_grants")? {
        connection.execute(
            "DELETE FROM unprotected_grants WHERE task_id = ?1",
            [task_id],
        )?;
    }
    Ok(())
}

/// Turns the allowance off. Any caller may; a missing database or table is already off. A
/// started grant stays only for a run with an attempt the journal has not released: that run
/// keeps running and keeps its grant for its later attempts, and every other grant ends with
/// the allowance.
pub fn clear_allowance(state_dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(state_dir.join(DATABASE_FILENAME)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    let mut connection = allowance_connection(state_dir, true)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if table_exists(&transaction, "unprotected_allowance")? {
        transaction.execute("DELETE FROM unprotected_allowance", [])?;
    }
    if table_exists(&transaction, "unprotected_grants")? {
        if table_exists(&transaction, "executions")? {
            // An attempt whose phase cannot be read counts as unreleased.
            transaction.execute(
                "DELETE FROM unprotected_grants WHERE task_id NOT IN (
                     SELECT json_extract(record_json, '$.task_id') FROM executions
                     WHERE json_extract(record_json, '$.phase') IS NOT 'released')",
                [],
            )?;
        } else {
            transaction.execute("DELETE FROM unprotected_grants", [])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

fn ensure_existing_state(state_dir: &Path) -> Result<()> {
    let directory =
        std::fs::symlink_metadata(state_dir).context("existing state directory is missing")?;
    ensure!(
        directory.is_dir() && !directory.file_type().is_symlink(),
        "existing state must be a real directory"
    );
    let database = std::fs::symlink_metadata(state_dir.join(DATABASE_FILENAME))
        .context("existing state database is missing")?;
    ensure!(
        database.is_file() && !database.file_type().is_symlink(),
        "existing database must be a regular file"
    );
    Ok(())
}

fn reject_legacy_before_mutation(state_dir: &Path) -> Result<()> {
    let path = state_dir.join(DATABASE_FILENAME);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "database must be a regular file"
    );
    if metadata.len() == 0 {
        return Ok(());
    }
    // Use SQLite's own inode bookkeeping. Opening and closing an independent
    // std::fs::File for the header could discard another connection's POSIX locks.
    let probe = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let version: i64 = match probe.pragma_query_value(None, "user_version", |r| r.get(0)) {
        Ok(version) => version,
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.extended_code == rusqlite::ffi::SQLITE_READONLY_ROLLBACK =>
        {
            inspect_hot_rollback_schema(&probe, state_dir)?
        }
        Err(error) => return Err(error.into()),
    };
    require_current_schema(version)
}

/// Read-only opens also accept schema 5: it differs only in a looser task CHECK.
fn require_current_schema(version: i64) -> Result<()> {
    ensure!(
        version <= SCHEMA_VERSION,
        "database schema {version} is newer than supported schema {SCHEMA_VERSION}"
    );
    ensure!(
        matches!(version, 0 | IN_PLACE_SCHEMA_VERSION | SCHEMA_VERSION),
        "state upgrade required: database schema {version}; supported schema is {SCHEMA_VERSION}; unsupported future schemas must not be modified"
    );
    Ok(())
}

/// A read-only PRAGMA cannot inspect a hot DELETE journal: it would need to
/// restore database pages first. Recover a private copy under the original
/// SQLite VFS's shared lock, then authorize ordinary recovery only after both
/// the on-disk header and the recovered schema pass the fence.
///
/// In particular, do not copy the main database through std::fs::File. Closing
/// an independent descriptor can discard POSIX locks held by other SQLite
/// connections in this process. xRead uses SQLite's existing managed handle.
fn inspect_hot_rollback_schema(probe: &Connection, state_dir: &Path) -> Result<i64> {
    use rusqlite::ffi;
    use std::io::{Read, Write};

    const INSPECTION_LIMIT: u64 = 16 * 1024 * 1024 * 1024;
    const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

    struct SharedVfsFile<'a> {
        file: *mut ffi::sqlite3_file,
        methods: &'a ffi::sqlite3_io_methods,
        _connection: &'a Connection,
    }
    impl SharedVfsFile<'_> {
        fn read(&self, offset: i64, bytes: &mut [u8]) -> Result<()> {
            let read = self
                .methods
                .xRead
                .context("SQLite VFS has no read method")?;
            // The connection owns file and its method table for this guard's
            // lifetime. The destination is valid for exactly bytes.len() bytes.
            let code = unsafe {
                read(
                    self.file,
                    bytes.as_mut_ptr().cast(),
                    i32::try_from(bytes.len())?,
                    offset,
                )
            };
            ensure!(code == ffi::SQLITE_OK, "cannot inspect SQLite file: {code}");
            Ok(())
        }
        fn size(&self) -> Result<i64> {
            let size = self
                .methods
                .xFileSize
                .context("SQLite VFS has no size method")?;
            let mut bytes = 0;
            let code = unsafe { size(self.file, &mut bytes) };
            ensure!(code == ffi::SQLITE_OK, "cannot size SQLite file: {code}");
            Ok(bytes)
        }
    }
    impl Drop for SharedVfsFile<'_> {
        fn drop(&mut self) {
            if let Some(unlock) = self.methods.xUnlock {
                // This read-only connection has no active transaction after
                // READONLY_ROLLBACK. Release only its manually acquired lock.
                unsafe { unlock(self.file, ffi::SQLITE_LOCK_NONE) };
            }
        }
    }
    struct InspectionDirectory(std::path::PathBuf);
    impl Drop for InspectionDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let mut file: *mut ffi::sqlite3_file = std::ptr::null_mut();
    // FILE_POINTER returns the sqlite3_file owned by this live connection.
    // No SQLite calls use the connection while the VFS lock is held.
    let code = unsafe {
        ffi::sqlite3_file_control(
            probe.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_FILE_POINTER,
            std::ptr::from_mut(&mut file).cast(),
        )
    };
    ensure!(
        code == ffi::SQLITE_OK && !file.is_null(),
        "SQLite VFS cannot safely inspect hot rollback state"
    );
    let methods = unsafe { (*file).pMethods.as_ref() }.context("missing SQLite VFS methods")?;
    let lock = methods.xLock.context("SQLite VFS has no lock method")?;
    ensure!(methods.xUnlock.is_some(), "SQLite VFS has no unlock method");
    let code = unsafe { lock(file, ffi::SQLITE_LOCK_SHARED) };
    ensure!(
        code == ffi::SQLITE_OK,
        "cannot lock hot rollback state for schema inspection: {code}"
    );
    let locked = SharedVfsFile {
        file,
        methods,
        _connection: probe,
    };
    let check_reserved = methods
        .xCheckReservedLock
        .context("SQLite VFS cannot verify writer exclusion")?;
    let mut reserved = 0;
    let code = unsafe { check_reserved(file, &mut reserved) };
    ensure!(
        code == ffi::SQLITE_OK && reserved == 0,
        "active writer prevents hot rollback schema inspection"
    );
    let size = locked.size()?;
    ensure!(
        size >= 100 && u64::try_from(size)? <= INSPECTION_LIMIT,
        "hot rollback schema inspection requires a database within the 16 GiB inspection bound"
    );
    let mut header = [0; 100];
    locked.read(0, &mut header)?;
    ensure!(
        &header[..16] == b"SQLite format 3\0" && header[18] == 1 && header[19] == 1,
        "hot rollback schema inspection requires a valid rollback database header"
    );
    require_current_schema(i64::from(i32::from_be_bytes(
        header[60..64].try_into().expect("four-byte schema field"),
    )))?;

    let directory = std::env::temp_dir().join(format!(
        "cedegrid-schema-inspection-{}",
        uuid::Uuid::new_v4()
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&directory)?;
    let directory = InspectionDirectory(directory.canonicalize()?);
    let copied_path = directory.0.join(DATABASE_FILENAME);
    let mut destination = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&copied_path)?;
    let mut buffer = vec![0; 1024 * 1024];
    let mut offset = 0;
    while offset < size {
        let count = usize::try_from((size - offset).min(buffer.len() as i64))?;
        locked.read(offset, &mut buffer[..count])?;
        destination.write_all(&buffer[..count])?;
        offset += count as i64;
    }
    drop(destination);
    ensure!(
        locked.size()? == size,
        "database changed during schema inspection"
    );

    let journal_name = format!("{DATABASE_FILENAME}-journal");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    match options.open(state_dir.join(&journal_name)) {
        Ok(mut source) => {
            let metadata = source.metadata()?;
            ensure!(
                metadata.is_file() && metadata.len() <= INSPECTION_LIMIT,
                "hot rollback journal exceeds inspection bound or is not regular"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    metadata.nlink() == 1 && metadata.uid() == unsafe { libc::geteuid() },
                    "rollback journal must be owned and singly linked"
                );
            }
            // Production state never uses ATTACH/multi-database transactions.
            // A super-journal tail could refer outside this private copy; do
            // not let inspection follow or remove an external super-journal.
            if metadata.len() >= JOURNAL_MAGIC.len() as u64 {
                use std::io::{Seek, SeekFrom};
                source.seek(SeekFrom::End(-(JOURNAL_MAGIC.len() as i64)))?;
                let mut tail = [0; 8];
                source.read_exact(&mut tail)?;
                ensure!(
                    tail != JOURNAL_MAGIC,
                    "super-journal requires explicit offline inspection"
                );
                source.seek(SeekFrom::Start(0))?;
            }
            let mut target = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(directory.0.join(journal_name))?;
            let copied = std::io::copy(
                &mut Read::by_ref(&mut source).take(INSPECTION_LIMIT + 1),
                &mut target,
            )?;
            ensure!(
                copied == metadata.len() && source.metadata()?.len() == metadata.len(),
                "rollback journal changed during schema inspection"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // The original stays locked and unchanged while SQLite interprets and
    // recovers its own journal format on this isolated copy.
    let recovered = Connection::open_with_flags(
        &copied_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let version: i64 = recovered.pragma_query_value(None, "user_version", |r| r.get(0))?;
    require_current_schema(version)?;
    Ok(version)
}

fn mark_uncertain_in(
    connection: &Connection,
    task_id: &str,
    generation: u64,
) -> Result<TaskStatus> {
    let current = read_task(connection, task_id)?;
    ensure!(
        current.generation == generation && generation > 0,
        "stale or invalid attempt generation"
    );
    if current.status != TaskStatus::Assigned {
        return Ok(current.status);
    }
    let (database_status, status) = if current.replay_safe {
        ("queued", TaskStatus::Queued)
    } else {
        ("needs_reconciliation", TaskStatus::NeedsReconciliation)
    };
    connection.execute(
        "UPDATE tasks SET status=?2 WHERE task_id=?1",
        params![task_id, database_status],
    )?;
    Ok(status)
}

/// Lease expiry inside the caller's transaction. When a newer attempt already
/// owns the task, only the old reservation is fenced and the task is unchanged.
pub(crate) fn expire_attempt(
    connection: &Connection,
    task_id: &str,
    generation: u64,
) -> Result<()> {
    if read_task(connection, task_id)?.generation == generation {
        mark_uncertain_in(connection, task_id, generation)?;
    }
    Ok(())
}

/// Brings `tasks` to schema 6, which admits the terminal `cancelled` status, in
/// the caller's transaction. The caller turns foreign keys off before the
/// transaction; a repeated run is a no-op.
pub(crate) fn migrate_task_statuses(tx: &Connection) -> Result<()> {
    let sql: String = tx.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table' AND name='tasks'",
        [],
        |r| r.get(0),
    )?;
    if sql.contains("'cancelled'") {
        return Ok(());
    }
    let enforced: bool = tx.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    ensure!(
        !enforced,
        "task table rebuild requires foreign keys off outside the transaction"
    );
    tx.execute_batch(
        "CREATE TABLE tasks_v6 (
            task_id TEXT PRIMARY KEY NOT NULL,
            replay_safe INTEGER NOT NULL CHECK(replay_safe IN (0, 1)),
            status TEXT NOT NULL CHECK(status IN ('queued','assigned','completed','needs_reconciliation','cancelled')),
            generation INTEGER NOT NULL DEFAULT 0 CHECK(generation >= 0),
            assignment_id TEXT,
            receipt_hash TEXT,
            CHECK((status = 'completed') = (receipt_hash IS NOT NULL))
        ) STRICT;
        INSERT INTO tasks_v6(task_id,replay_safe,status,generation,assignment_id,receipt_hash)
            SELECT task_id,replay_safe,status,generation,assignment_id,receipt_hash FROM tasks;
        DROP TABLE tasks;
        ALTER TABLE tasks_v6 RENAME TO tasks;",
    )?;
    let violations: i64 =
        tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?;
    ensure!(
        violations == 0,
        "task table rebuild left {violations} foreign key violations"
    );
    Ok(())
}

fn read_task(connection: &Connection, task_id: &str) -> Result<TaskRecord> {
    let raw = connection.query_row("SELECT replay_safe,status,generation,assignment_id,receipt_hash FROM tasks WHERE task_id=?1", [task_id], |row| {
        Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?, row.get::<_, Option<String>>(3)?, row.get::<_, Option<String>>(4)?))
    }).optional()?.with_context(|| format!("unknown task {task_id:?}"))?;
    Ok(TaskRecord {
        task_id: task_id.to_owned(),
        replay_safe: raw.0,
        status: TaskStatus::from_database(&raw.1)?,
        generation: u64::try_from(raw.2).context("negative task generation in database")?,
        assignment_id: raw.3,
        receipt_hash: raw.4,
    })
}

/// Reject unrelated existing targets before even synchronizing their directory.
#[cfg(unix)]
fn validate_private_state_leaf(requested: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let direct_requested: PathBuf = requested.components().collect();
    let metadata = match std::fs::symlink_metadata(&direct_requested) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("cannot inspect state leaf"),
    };
    ensure!(
        metadata.file_type().is_dir(),
        "writable state directory must be a direct directory, not a symlink"
    );
    // SAFETY: geteuid only reads this process's effective user identity.
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() },
        "state directory must belong to the effective user"
    );
    let directory = direct_requested.canonicalize()?;
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home)
            .canonicalize()
            .context("cannot verify runtime home boundary")?;
        ensure!(
            !home.starts_with(&directory),
            "state must use a dedicated directory, never home or its ancestors"
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_private_state_leaf(_requested: &Path) -> Result<()> {
    bail!("private durable state permissions are not implemented on this platform")
}

/// Permission changes use a verified directory handle and nofollow operations.
/// Existing state remains readable through the unchanged read-only API. Writers
/// require an owned dedicated leaf and singly linked, owned SQLite files.
/// What state preparation reads from one SQLite file's lstat.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
struct SqliteFileFacts {
    is_file: bool,
    uid: u32,
    links: u64,
}

/// Whether state preparation keeps a SQLite file: an owned, singly linked regular file. A
/// missing file is skipped, and so is one with no links: another connection's rollback journal
/// shows zero links for an instant while it is deleted, and an unlinked file is going away,
/// not a hard link. Anything else is refused.
#[cfg(unix)]
fn sqlite_file_kept(path: &Path, facts: Option<SqliteFileFacts>, owner: u32) -> Result<bool> {
    let Some(facts) = facts else {
        return Ok(false);
    };
    if facts.links == 0 {
        return Ok(false);
    }
    ensure!(
        facts.is_file && facts.uid == owner && facts.links == 1,
        "SQLite files must be owned singly linked regular files: {}",
        path.display()
    );
    Ok(true)
}

#[cfg(unix)]
fn prepare_private_state(requested: &Path, directory: &Path) -> Result<()> {
    use std::fs::{OpenOptions, Permissions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    validate_private_state_leaf(requested)?;
    let leaf = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)?;
    let leaf_metadata = leaf.metadata()?;
    // SAFETY: geteuid takes no pointers and does not alter credentials.
    let owner = unsafe { libc::geteuid() };
    ensure!(
        leaf_metadata.is_dir() && leaf_metadata.uid() == owner,
        "state directory must belong to the effective user"
    );
    let by_name = std::fs::symlink_metadata(directory)?;
    ensure!(
        by_name.dev() == leaf_metadata.dev()
            && by_name.ino() == leaf_metadata.ino()
            && by_name.file_type().is_dir(),
        "state directory identity changed during preparation"
    );
    let database = directory.join(DATABASE_FILENAME);
    if !database.exists() {
        // The caller holds and has verified the initialization lock. It is the
        // only permitted entry before first database publication; unrelated
        // files still fail before permission changes or database creation.
        for entry in std::fs::read_dir(directory)? {
            ensure!(
                entry?.file_name() == INITIALIZATION_LOCK_FILENAME,
                "new state requires an empty dedicated directory; refusing to change an unrelated directory"
            );
        }
    }
    let mut sqlite_files = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = directory.join(format!("{DATABASE_FILENAME}{suffix}"));
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(value) => Some(value),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("cannot inspect private SQLite file"),
        };
        let facts = metadata.as_ref().map(|metadata| SqliteFileFacts {
            is_file: metadata.file_type().is_file(),
            uid: metadata.uid(),
            links: metadata.nlink(),
        });
        if let (true, Some(metadata)) = (sqlite_file_kept(&path, facts, owner)?, metadata) {
            sqlite_files.push((path, metadata));
        }
    }
    // Validate every entry before changing permissions. Keep the directory
    // handle, but never open/close existing DB or SHM file handles outside SQLite:
    // close() would discard this process's existing SQLite POSIX locks.
    leaf.set_permissions(Permissions::from_mode(0o700))?;
    leaf.sync_all()?;
    for (path, metadata) in sqlite_files {
        if metadata.mode() & 0o7777 == 0o600 {
            continue;
        }
        let name = std::ffi::CString::new(
            path.file_name()
                .context("SQLite file has no name")?
                .as_encoded_bytes(),
        )?;
        // SAFETY: leaf is an open directory, name is NUL terminated, and the
        // nofollow flag prevents chmod from following a substituted symlink.
        let changed = unsafe {
            libc::fchmodat(
                leaf.as_raw_fd(),
                name.as_ptr(),
                0o600,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        ensure!(
            changed == 0,
            "runtime cannot securely tighten SQLite permissions without following links: {}",
            std::io::Error::last_os_error()
        );
        let after = std::fs::symlink_metadata(&path)?;
        ensure!(
            after.file_type().is_file()
                && after.uid() == owner
                && after.nlink() == 1
                && after.dev() == metadata.dev()
                && after.ino() == metadata.ino()
                && after.mode() & 0o7777 == 0o600,
            "SQLite identity or permissions changed during preparation"
        );
    }
    if !database.exists() {
        let temporary = directory.join(format!(".state-create-{}.tmp", uuid::Uuid::new_v4()));
        // Close the creation descriptor before exposing the inode under SQLite's
        // database name; even a concurrent opener cannot lose its database lock.
        {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temporary)?;
            file.sync_all()?;
        }
        let published = std::fs::hard_link(&temporary, &database);
        std::fs::remove_file(&temporary)?;
        leaf.sync_all()?;
        if let Err(error) = published {
            ensure!(
                error.kind() == std::io::ErrorKind::AlreadyExists,
                "cannot publish private SQLite file: {error}"
            );
        }
    }

    // SQLite's pinned Unix VFS derives WAL/journal/SHM modes from the main DB.
    // Verify rather than relying on the ambient umask for future sidecars.
    let private = std::fs::symlink_metadata(&database)?;
    ensure!(
        private.file_type().is_file()
            && private.uid() == owner
            && private.nlink() == 1
            && private.mode() & 0o7777 == 0o600,
        "private SQLite mode or identity not established"
    );
    Ok(())
}

#[cfg(not(unix))]
fn prepare_private_state(_requested: &Path, _directory: &Path) -> Result<()> {
    bail!("private durable state permissions are not implemented on this platform")
}

/// Metadata queries do not open/close another DB or SHM descriptor: closing an
/// unrelated descriptor would discard this process's SQLite POSIX locks.
#[cfg(unix)]
fn existing_private_state_identity(
    requested: &Path,
    directory: &Path,
) -> Result<((u64, u64), (u64, u64))> {
    use std::os::unix::fs::MetadataExt;
    let direct: PathBuf = requested.components().collect();
    let requested_meta =
        std::fs::symlink_metadata(&direct).context("existing state directory is missing")?;
    let leaf = std::fs::symlink_metadata(directory)?;
    // SAFETY: geteuid reads the current credential without side effects.
    let owner = unsafe { libc::geteuid() };
    ensure!(
        requested_meta.file_type().is_dir()
            && leaf.file_type().is_dir()
            && requested_meta.dev() == leaf.dev()
            && requested_meta.ino() == leaf.ino()
            && direct.canonicalize()? == directory
            && leaf.uid() == owner
            && leaf.mode() & 0o7777 == 0o700,
        "existing state requires an unchanged owned private directory with mode 0700"
    );
    let mut database_identity = None;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = directory.join(format!("{DATABASE_FILENAME}{suffix}"));
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if !suffix.is_empty() && error.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => {
                return Err(error).context("existing SQLite file is missing or inaccessible");
            }
        };
        ensure!(
            metadata.file_type().is_file()
                && metadata.uid() == owner
                && metadata.nlink() == 1
                && metadata.mode() & 0o7777 == 0o600,
            "existing SQLite files must be owned singly linked private regular files with mode 0600: {}",
            path.display()
        );
        if suffix.is_empty() {
            ensure!(
                metadata.len() > 0,
                "existing SQLite database is empty; initialization is forbidden"
            );
            database_identity = Some((metadata.dev(), metadata.ino()));
        }
    }
    Ok((
        (leaf.dev(), leaf.ino()),
        database_identity.context("existing SQLite database is missing")?,
    ))
}

#[cfg(not(unix))]
fn existing_private_state_identity(
    _requested: &Path,
    _directory: &Path,
) -> Result<((u64, u64), (u64, u64))> {
    bail!("existing private state verification is not implemented on this platform")
}

fn verify_sqlite_named_inode(connection: &Connection) -> Result<()> {
    let mut moved: std::os::raw::c_int = 1;
    // SAFETY: the connection owns a live SQLite handle; main and moved remain
    // valid for the synchronous file-control call, which only inspects its VFS.
    let result = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_HAS_MOVED,
            (&mut moved as *mut std::os::raw::c_int).cast(),
        )
    };
    ensure!(
        result == rusqlite::ffi::SQLITE_OK && moved == 0,
        "SQLite cannot verify that the existing database still names its opened inode"
    );
    Ok(())
}

fn reject_database_links(directory: &Path) -> Result<()> {
    for name in [
        DATABASE_FILENAME.to_owned(),
        format!("{DATABASE_FILENAME}-wal"),
        format!("{DATABASE_FILENAME}-shm"),
        format!("{DATABASE_FILENAME}-journal"),
    ] {
        let path = directory.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.file_type().is_file(),
                    "database and sidecars must be regular files: {}",
                    path.display()
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    ensure!(
                        metadata.nlink() == 1 && metadata.uid() == unsafe { libc::geteuid() },
                        "database and sidecars must be owned and singly linked: {}",
                        path.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("cannot inspect database file"),
        }
    }
    Ok(())
}

fn verify_assurance(connection: &Connection, profile: StorageProfile) -> Result<()> {
    if profile.is_replayable() {
        let (count, assurance): (i64, Option<String>) = connection
            .query_row(
                "SELECT count(*),min(assurance) FROM state_storage_assurance WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .context(
                "replayable local assurance metadata missing or invalid; refusing automatic repair",
            )?;
        ensure!(
            count == 1 && assurance.as_deref() == Some(profile.assurance().name()),
            "replayable local assurance metadata invalid; refusing automatic repair"
        );
        let total: i64 =
            connection.query_row("SELECT count(*) FROM state_storage_assurance", [], |row| {
                row.get(0)
            })?;
        ensure!(total == 1, "invalid persisted storage assurance row count");
    }
    Ok(())
}

/// Absence is the legacy WAL/FULL format, not permission to change journal mode.
fn persisted_profile(connection: &Connection) -> Result<Option<StorageProfile>> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='state_storage_profile')",
        [], |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let rows: i64 =
        connection.query_row("SELECT count(*) FROM state_storage_profile", [], |row| {
            row.get(0)
        })?;
    ensure!(rows == 1, "invalid persisted storage profile row count");
    let profile: String = connection.query_row(
        "SELECT profile FROM state_storage_profile WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    Ok(Some(StorageProfile::parse(&profile)?))
}

/// Serializes only initialization, not transactions. Its descriptor is separate
/// from SQLite inodes, so closing it cannot discard existing POSIX database locks.
struct InitializationLock {
    file: std::fs::File,
}
impl InitializationLock {
    #[cfg(unix)]
    fn acquire(directory: &Path, timeout: Duration) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let path = directory.join(INITIALIZATION_LOCK_FILENAME);
        let database = directory.join(DATABASE_FILENAME);
        // Reject an unrelated target before creating even our lock file. A
        // concurrent initializer may publish the lock/database during read_dir;
        // recheck those names, then serialize and verify the contents below.
        if !path.exists() && !database.exists() {
            let nonempty = std::fs::read_dir(directory)?.next().transpose()?.is_some();
            ensure!(
                !nonempty || path.exists() || database.exists(),
                "new state requires an empty dedicated directory; refusing to modify an unrelated directory"
            );
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no preconditions.
        let owner = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_file()
                && metadata.uid() == owner
                && metadata.nlink() == 1
                && metadata.mode() & 0o7777 == 0o600,
            "storage initialization lock must be a private owned regular file"
        );
        let started = std::time::Instant::now();
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => break,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < timeout =>
                {
                    std::thread::sleep(
                        Duration::from_millis(10).min(timeout.saturating_sub(started.elapsed())),
                    );
                }
                Err(error) => return Err(error).context("storage initialization lock unavailable"),
            }
        }
        // Recheck the named inode after locking. No namespace substitution is accepted.
        let named = std::fs::symlink_metadata(&path)?;
        ensure!(
            named.dev() == metadata.dev()
                && named.ino() == metadata.ino()
                && !named.file_type().is_symlink(),
            "storage initialization lock identity changed"
        );
        Ok(Self { file })
    }
    #[cfg(not(unix))]
    fn acquire(_directory: &Path, _timeout: Duration) -> Result<Self> {
        bail!("private storage initialization locking is unsupported on this platform")
    }
}
impl Drop for InitializationLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// Creates missing directories from the existing ancestor outward. Synchronizing
/// each child and its parent persists both the child inode and its directory entry
/// before a deeper child (or database) can be acknowledged. The callback permits
/// testing ordering/failures without pretending to simulate power loss.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn create_directory_durably(path: &Path, sync: &mut impl FnMut(&Path) -> Result<()>) -> Result<()> {
    create_directory_with_profile(path, StorageProfile::default(), sync)
}

fn create_directory_with_profile(
    path: &Path,
    profile: StorageProfile,
    sync: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut missing = Vec::new();
    let mut ancestor = absolute.as_path();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(ancestor.to_path_buf());
                ancestor = ancestor
                    .parent()
                    .context("state path has no existing ancestor")?;
            }
            Err(error) => {
                return Err(error).context("cannot inspect directory for durable creation");
            }
        }
    }
    // Also covers a previous interrupted/failed creation of the nearest ancestor.
    sync(ancestor)?;
    if let Some(parent) = ancestor.parent() {
        sync(parent)?;
    }
    for directory in missing.into_iter().rev() {
        let parent = directory
            .parent()
            .context("missing directory has no parent")?;
        let capability = preflight(parent)?;
        ensure!(capability.admitted_by(profile), "{}", capability.refusal());
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    directory.is_dir(),
                    "state path is not a directory: {}",
                    directory.display()
                );
            }
            Err(error) => return Err(error).context("cannot create state directory component"),
        }
        let capability = preflight(&directory)?;
        ensure!(capability.admitted_by(profile), "{}", capability.refusal());
        sync(&directory)?;
        sync(parent)?;
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .with_context(|| format!("cannot open directory for sync: {}", path.display()))?
        .sync_all()
        .with_context(|| format!("cannot sync directory: {}", path.display()))
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    bail!("durable directory synchronization is not implemented on this platform")
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod directory_tests {
    use super::*;

    #[test]
    fn nested_creation_syncs_each_directory_then_parent_before_next_child() {
        let directory = crate::namespace::TestStateDir(
            tempfile::Builder::new()
                .prefix(".directory-sync-test-")
                .tempdir_in(std::env::current_dir().unwrap())
                .unwrap(),
        );
        let root = directory.path();
        let child = root.join("a");
        let grandchild = child.join("b");
        let mut calls = Vec::new();
        create_directory_durably(&grandchild, &mut |path: &Path| {
            assert!(path.is_dir(), "sync may only follow directory creation");
            if path == child && !calls.contains(&child) {
                assert!(!grandchild.exists());
            }
            calls.push(path.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            calls,
            vec![
                root.to_owned(),
                root.parent().unwrap().to_owned(),
                child.clone(),
                root.to_owned(),
                grandchild,
                child
            ]
        );
    }

    #[test]
    fn failed_directory_sync_stops_before_creating_deeper_children() {
        let directory = crate::namespace::TestStateDir(
            tempfile::Builder::new()
                .prefix(".directory-sync-test-")
                .tempdir_in(std::env::current_dir().unwrap())
                .unwrap(),
        );
        let child = directory.path().join("a");
        let grandchild = child.join("b");
        let result = create_directory_durably(&grandchild, &mut |path: &Path| {
            if path == child {
                bail!("injected sync failure");
            }
            Ok(())
        });
        assert!(result.is_err());
        assert!(child.is_dir());
        assert!(!grandchild.exists());
    }

    #[test]
    fn replayable_directory_creation_still_propagates_sync_failure() {
        let directory = crate::namespace::TestStateDir(
            tempfile::Builder::new()
                .prefix(".replay-sync-test-")
                .tempdir_in(std::env::current_dir().unwrap())
                .unwrap(),
        );
        let child = directory.path().join("a");
        let grandchild = child.join("b");
        let result = create_directory_with_profile(
            &grandchild,
            StorageProfile::BurstReplayDeleteExtra,
            &mut |path: &Path| {
                if path == child {
                    bail!("injected I/O failure");
                }
                Ok(())
            },
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("injected I/O failure"));
        assert!(child.is_dir());
        assert!(!grandchild.exists());
    }
}

/// Whether an error is the journal's lock wait running out: transient, so the interval ends
/// and a pin's report waits (FR-077, FR-080). Matched by SQLite's code, never by text.
pub(crate) fn journal_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            == Some(rusqlite::ErrorCode::DatabaseBusy)
    })
}

/// One connection's wait on a locked journal (R73).
struct BusyWait {
    /// The wait for one lock; `StateStore::within` cuts it for one write.
    limit: std::cell::Cell<Duration>,
    /// Set when SQLite's count is 0, at the start of each wait.
    started: std::cell::Cell<Option<std::time::Instant>>,
    /// xorshift64 state, seeded per connection so writers started together do not share it.
    seed: std::cell::Cell<u64>,
    waits: std::cell::Cell<u64>,
    longest: std::cell::Cell<Duration>,
}

impl BusyWait {
    fn new(limit: Duration) -> Self {
        use std::hash::{BuildHasher, Hasher};
        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
            | 1;
        Self {
            limit: std::cell::Cell::new(limit),
            started: std::cell::Cell::new(None),
            seed: std::cell::Cell::new(seed),
            waits: std::cell::Cell::new(0),
            longest: std::cell::Cell::new(Duration::ZERO),
        }
    }

    /// The sleep before retry `count`, or `None` once the limit has passed.
    fn next(&self, count: u32) -> Option<Duration> {
        let now = std::time::Instant::now();
        let started = match self.started.get() {
            Some(started) if count > 0 => started,
            _ => {
                self.started.set(Some(now));
                self.waits.set(self.waits.get() + 1);
                now
            }
        };
        let mut random = self.seed.get();
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        self.seed.set(random);
        let waited = now.duration_since(started);
        let sleep = busy_sleep(count, waited, self.limit.get(), random);
        let total = waited + sleep.unwrap_or_default();
        if total > self.longest.get() {
            self.longest.set(total);
        }
        sleep
    }
}

/// The sleep before retry `count`, `waited` into the wait: 1 ms doubling to a 16 ms cap, each
/// sleep in the upper half of its step, cut to end at `limit`; `None` once the limit has passed.
fn busy_sleep(count: u32, waited: Duration, limit: Duration, random: u64) -> Option<Duration> {
    if waited >= limit {
        return None;
    }
    let step = (BUSY_FIRST_US << count.min(4)).min(BUSY_CAP_US);
    let half = step / 2;
    let sleep = Duration::from_micros(half + random % (half + 1));
    Some(sleep.min(limit - waited))
}

/// A journal connection and the context of its busy handler. The connection is the first field,
/// so it closes before the context is freed on every path; the context is held through a raw
/// pointer, so moving the journal never invalidates the pointer SQLite holds (R73).
pub(crate) struct Journal {
    connection: Connection,
    busy: Option<BusyContext>,
}

impl Journal {
    /// The connection with jittered, capped lock retries up to `limit`. Installing is the only
    /// step that can fail once the context exists, and a failed install leaves SQLite no pointer.
    fn with_wait(connection: Connection, limit: Duration) -> Result<Self> {
        ensure!(
            limit.as_millis() <= i32::MAX as u128,
            "SQLite busy timeout exceeds supported range"
        );
        let busy = BusyContext::new(limit);
        // SAFETY: the handle is this live connection's. The context is freed only when the
        // `Journal` built below drops, after its `connection` field has closed.
        let code = unsafe {
            rusqlite::ffi::sqlite3_busy_handler(
                connection.handle(),
                Some(busy_callback),
                busy.0.as_ptr().cast(),
            )
        };
        ensure!(
            code == rusqlite::ffi::SQLITE_OK,
            "cannot install the journal's busy handler: {code}"
        );
        #[cfg(test)]
        drop_order::watch_close(&connection);
        Ok(Self {
            connection,
            busy: Some(busy),
        })
    }

    /// A read-only connection, which keeps SQLite's own busy handler.
    fn without_wait(connection: Connection) -> Self {
        Self {
            connection,
            busy: None,
        }
    }

    fn busy_wait(&self) -> Option<&BusyWait> {
        self.busy.as_ref().map(BusyContext::get)
    }
}

impl std::ops::Deref for Journal {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl std::ops::DerefMut for Journal {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }
}

/// The busy handler's context, owned through the raw pointer `Box::into_raw` gives, and freed
/// when this drops.
struct BusyContext(std::ptr::NonNull<BusyWait>);

impl BusyContext {
    fn new(limit: Duration) -> Self {
        Self(std::ptr::NonNull::from(Box::leak(Box::new(BusyWait::new(
            limit,
        )))))
    }

    fn get(&self) -> &BusyWait {
        // SAFETY: the pointer came from `Box::leak` and is freed only by `drop`.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for BusyContext {
    fn drop(&mut self) {
        #[cfg(test)]
        drop_order::record("context freed");
        // SAFETY: the pointer came from `Box::leak` and nothing else frees it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

// SAFETY: the context is used by the connection's thread through SQLite's callback and through
// `&self`; like the `Connection` beside it, it moves between threads but is never shared.
unsafe impl Send for BusyContext {}

#[cfg(test)]
mod drop_order {
    use std::cell::RefCell;
    thread_local!(static EVENTS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) });
    pub(super) fn record(event: &'static str) {
        EVENTS.with(|events| events.borrow_mut().push(event));
    }
    pub(super) fn take() -> Vec<&'static str> {
        EVENTS.with(|events| std::mem::take(&mut *events.borrow_mut()))
    }
    unsafe extern "C" fn closed(
        _event: std::os::raw::c_uint,
        _context: *mut std::os::raw::c_void,
        _p: *mut std::os::raw::c_void,
        _x: *mut std::os::raw::c_void,
    ) -> std::os::raw::c_int {
        record("connection closed");
        0
    }
    /// Records the connection's close, from SQLite's own close trace.
    pub(super) fn watch_close(connection: &rusqlite::Connection) {
        // SAFETY: a live handle; the callback takes no context.
        let code = unsafe {
            rusqlite::ffi::sqlite3_trace_v2(
                connection.handle(),
                rusqlite::ffi::SQLITE_TRACE_CLOSE as std::os::raw::c_uint,
                Some(closed),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(code, rusqlite::ffi::SQLITE_OK);
    }
}

/// SQLite's busy callback: the context is the `BusyWait` its `Journal` owns, which is freed only
/// after the connection has closed. A panic gives up the wait, so the statement fails busy.
unsafe extern "C" fn busy_callback(
    context: *mut std::os::raw::c_void,
    count: std::os::raw::c_int,
) -> std::os::raw::c_int {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: SQLite passes back the pointer `Journal::with_wait` gave it; the context is
        // freed only after the connection that calls this has closed.
        let wait = unsafe { &*context.cast::<BusyWait>() };
        wait.next(u32::try_from(count).unwrap_or(u32::MAX))
    }));
    match outcome {
        Ok(Some(sleep)) => {
            std::thread::sleep(sleep);
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod busy_sleep_tests {
    use super::*;

    /// The busy handler's context is freed only after its connection has closed: when a store
    /// drops, and when an open fails after the handler was installed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_busy_context_outlives_its_connection_on_every_path() {
        let directory = crate::namespace::TestStateDir(
            tempfile::Builder::new()
                .prefix(".busy-context-test-")
                .tempdir_in(std::env::current_dir().unwrap())
                .unwrap(),
        );
        let root = directory.path().join("state");
        drop(StateStore::open(&root).unwrap());
        drop_order::take();
        let store = StateStore::open_existing_with_profile(&root, StorageProfile::WalFull).unwrap();
        drop(store);
        assert_eq!(drop_order::take(), ["connection closed", "context freed"]);
        // An open that fails after installing the handler: the schema check refuses.
        let raw = Connection::open(root.join(DATABASE_FILENAME)).unwrap();
        raw.pragma_update(None, "user_version", 99).unwrap();
        drop(raw);
        drop_order::take();
        assert!(StateStore::open_existing_with_profile(&root, StorageProfile::WalFull).is_err());
        assert_eq!(drop_order::take(), ["connection closed", "context freed"]);
    }

    /// A locked journal is retried after short, jittered sleeps that double to 16 ms and never
    /// pass the connection's limit (R73).
    #[test]
    fn a_locked_journal_is_retried_after_short_jittered_sleeps_until_its_limit() {
        let limit = Duration::from_secs(5);
        for random in [0, 1, 499, 500, 501, u64::MAX] {
            let first = busy_sleep(0, Duration::ZERO, limit, random).unwrap();
            assert!(first >= Duration::from_micros(500) && first <= Duration::from_millis(1));
            for count in [4, 5, 20, 1000] {
                let sleep = busy_sleep(count, Duration::from_secs(1), limit, random).unwrap();
                assert!(sleep >= Duration::from_millis(8) && sleep <= Duration::from_millis(16));
            }
        }
        assert_ne!(
            busy_sleep(3, Duration::ZERO, limit, 1),
            busy_sleep(3, Duration::ZERO, limit, 2)
        );
        assert_eq!(busy_sleep(4, limit, limit, 7), None);
        assert_eq!(
            busy_sleep(4, limit - Duration::from_millis(3), limit, 7),
            Some(Duration::from_millis(3))
        );
        let pin = Duration::from_millis(50);
        let mut waited = Duration::ZERO;
        let mut count = 0;
        while let Some(sleep) = busy_sleep(count, waited, pin, u64::from(count) * 7919) {
            waited += sleep;
            count += 1;
            assert!(waited <= pin);
        }
        assert_eq!(waited, pin);
    }

    /// A write inside `within` waits for a held lock only as long as it is given, and the
    /// store's own wait holds again after it (R84).
    #[cfg(unix)]
    #[test]
    fn a_write_within_a_short_wait_gives_up_at_that_wait() {
        let directory = crate::namespace::TestStateDir(
            tempfile::Builder::new()
                .prefix(".within-test-")
                .tempdir_in(std::env::current_dir().unwrap())
                .unwrap(),
        );
        let root = directory.path().join("state");
        let store = StateStore::open_with_profile(&root, StorageProfile::WalFull).unwrap();
        let rival = Connection::open(root.join(DATABASE_FILENAME)).unwrap();
        rival.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        let result = store.within(PIN_WAIT, || {
            store.connection.execute_batch("BEGIN IMMEDIATE; COMMIT")?;
            Ok(())
        });
        let waited = started.elapsed();
        let error = result.unwrap_err();
        assert!(journal_busy(&error), "{error:#}");
        assert!(waited < Duration::from_millis(500), "waited {waited:?}");
        assert_eq!(store.durability_settings().unwrap().busy_timeout_ms, 5_000);
        rival.execute_batch("ROLLBACK").unwrap();
        store
            .within(PIN_WAIT, || {
                store.connection.execute_batch("BEGIN IMMEDIATE; COMMIT")?;
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod lock_wait_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const WRITERS: usize = 40;
    const HOLD: Duration = Duration::from_millis(8);

    fn unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// One writer: opens the journal as the product does, waits for the shared start, then
    /// holds a write transaction for a fixed time. Launched by the test below.
    #[test]
    #[ignore = "subprocess fixture for processes_that_begin_a_transition_together_commit_within_the_bound"]
    fn lock_wait_fixture() {
        let dir = PathBuf::from(std::env::var("CEDEGRID_TEST_LOCK_WAIT_DIR").unwrap());
        let mut store =
            StateStore::open_with_profile(&dir.join("state"), StorageProfile::WalFull).unwrap();
        // The disk's sync cost is not what is measured: the hold is fixed below.
        store
            .connection
            .pragma_update(None, "synchronous", "OFF")
            .unwrap();
        #[cfg(target_os = "macos")]
        store
            .connection
            .pragma_update(None, "fullfsync", "OFF")
            .unwrap();
        std::fs::write(dir.join(format!("ready-{}", std::process::id())), b"").unwrap();
        let start = loop {
            if let Ok(text) = std::fs::read_to_string(dir.join("start"))
                && let Ok(start) = text.trim().parse::<u64>()
            {
                break start;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        while unix_ms() < start {
            std::hint::spin_loop();
        }
        let transaction = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let held = std::time::Instant::now();
        transaction
            .execute(
                "INSERT INTO lock_wait (pid) VALUES (?1)",
                [std::process::id()],
            )
            .unwrap();
        std::thread::sleep(HOLD);
        let hold = held.elapsed();
        transaction.commit().unwrap();
        println!("lock_wait {} {}", hold.as_micros(), unix_ms());
    }

    /// Processes that begin a journal transition together all commit within a bound: half as
    /// much again as the sum of their holds, plus 150 ms for polling. A writer that retries in
    /// step with the others, one commit per retry instant, cannot meet it (FR-077, R73).
    #[test]
    fn processes_that_begin_a_transition_together_commit_within_the_bound() {
        let directory = crate::namespace::TestStateDir(
            tempfile::Builder::new()
                .prefix(".lock-wait-test-")
                .tempdir_in(std::env::current_dir().unwrap())
                .unwrap(),
        );
        let root = directory.path().to_path_buf();
        let store =
            StateStore::open_with_profile(&root.join("state"), StorageProfile::WalFull).unwrap();
        store
            .connection
            .execute("CREATE TABLE lock_wait (pid INTEGER NOT NULL)", [])
            .unwrap();
        drop(store);
        let children: Vec<_> = (0..WRITERS)
            .map(|_| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--ignored",
                        "--exact",
                        "state::lock_wait_tests::lock_wait_fixture",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("CEDEGRID_TEST_LOCK_WAIT_DIR", &root)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let ready = std::fs::read_dir(&root)
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("ready-")
                })
                .count();
            if ready == WRITERS {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{ready} writers ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let start = unix_ms() + 300;
        std::fs::write(root.join("start"), start.to_string()).unwrap();
        let (mut holds, mut last) = (Duration::ZERO, 0);
        for child in children {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "a writer failed: {}",
                output.status
            );
            let text = String::from_utf8_lossy(&output.stdout);
            let line = text
                .lines()
                .find_map(|line| line.split_once("lock_wait ").map(|(_, rest)| rest))
                .unwrap_or_else(|| panic!("no result line: {text}"));
            let mut fields = line.split_whitespace().map(|f| f.parse::<u64>().unwrap());
            holds += Duration::from_micros(fields.next().unwrap());
            last = last.max(fields.next().unwrap());
        }
        let store =
            StateStore::open_with_profile(&root.join("state"), StorageProfile::WalFull).unwrap();
        let rows: i64 = store
            .connection
            .query_row("SELECT count(*) FROM lock_wait", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, WRITERS as i64);
        let took = Duration::from_millis(last.saturating_sub(start));
        let bound = holds.mul_f64(1.5) + Duration::from_millis(150);
        assert!(
            took <= bound,
            "the last of {WRITERS} writers committed {took:?} after the start, past {bound:?} (holds {holds:?})"
        );
    }
}

#[cfg(all(test, unix))]
mod sqlite_file_tests {
    use super::*;

    fn facts(is_file: bool, uid: u32, links: u64) -> Option<SqliteFileFacts> {
        Some(SqliteFileFacts {
            is_file,
            uid,
            links,
        })
    }

    /// A rollback journal that another connection is deleting can show zero links for an
    /// instant; it is going away, so state preparation skips it instead of refusing the state.
    #[test]
    fn a_journal_being_removed_is_skipped_and_a_linked_one_still_refused() {
        let path = Path::new("state.sqlite3-journal");
        assert!(!sqlite_file_kept(path, None, 501).unwrap());
        assert!(!sqlite_file_kept(path, facts(true, 501, 0), 501).unwrap());
        assert!(sqlite_file_kept(path, facts(true, 501, 1), 501).unwrap());
        for refused in [
            facts(true, 501, 2),
            facts(false, 501, 1),
            facts(true, 502, 1),
        ] {
            let error = sqlite_file_kept(path, refused, 501).unwrap_err();
            assert!(error.to_string().contains("singly linked"), "{error}");
        }
    }
}
