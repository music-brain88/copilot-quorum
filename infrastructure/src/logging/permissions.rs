//! Owner-only permissions for log directories and log files (#373).
//!
//! Log files contain the full text of prompts (the conversation JSONL, and the
//! plain `.log` at the default `debug` level), so copilot-quorum creates them
//! readable by the owner only:
//!
//! - log files are created with mode `0600`, at creation time (`O_CREAT|O_EXCL`
//!   with an explicit mode), never chmod-ed afterwards;
//! - log directories are created with mode `0700`;
//! - copilot-quorum's own default log directory is tightened to `0700` when it
//!   already exists with broader permissions (older versions created it `0755`);
//! - a directory the user chose with `--log-dir` is never chmod-ed; broad
//!   permissions there are reported so the caller can warn.
//!
//! Limitation: only the permission bits (mode) are checked and fixed. ACLs
//! (e.g. macOS ACLs, POSIX ACLs) are neither checked nor changed — neither on
//! the log directory nor ACLs a new log file inherits from its parent. Where
//! an ACL grants other users access, the logs may be readable by them.
//!
//! ログのファイルにはプロンプトの全文が入るため、持ち主だけが読める権限で作る。
//! ファイルは作るときに 0600 を指定し、ディレクトリは 0700 で作る。既定の置き場は
//! 既に在って権限が広ければ 0700 に直し、`--log-dir` で指定された置き場は権限を
//! 変えずに、広ければ呼び出し側が警告できるよう戻り値で知らせる。
//!
//! 限界: copilot-quorum が確かめて直すのは、権限のビット(mode)だけである。ACL
//! (macOS の ACL など)は確かめず、変えない。ログのディレクトリに付いた ACL も、
//! 新しいログのファイルが親のディレクトリから継ぐ ACL も、確かめない範囲に入る。
//! ACL がほかの利用者に許可を与えているディレクトリでは、ログがその利用者に読めうる。

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Mode for newly created log directories (owner-only).
pub const LOG_DIR_MODE: u32 = 0o700;
/// Mode for newly created log files (owner read/write only).
pub const LOG_FILE_MODE: u32 = 0o600;

/// Group/other permission bits. Any of them set means "broad".
const GROUP_OTHER_BITS: u32 = 0o077;

/// Whose directory the log directory is, which decides whether
/// copilot-quorum may change its permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogDirKind {
    /// copilot-quorum's own default location (under the data dir, or the
    /// relative fallback). Broad permissions are tightened to `0700`.
    Default,
    /// A directory the user specified (`--log-dir`). Permissions of an
    /// existing directory are left as they are.
    UserSpecified,
}

/// What [`prepare_log_dir`] found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogDirOutcome {
    /// The directory did not exist and was created with mode `0700`.
    Created,
    /// The directory (or, for a symlink, its target) already existed and
    /// had no group/other permission bits.
    AlreadyPrivate,
    /// The default directory existed with broad permissions and was
    /// changed to `0700`. `previous_mode` holds the old permission bits.
    Tightened { previous_mode: u32 },
    /// The directory (or, for a symlink, its target) existed with broad
    /// permissions and was left unchanged. The caller should warn.
    LeftBroad { mode: u32 },
}

impl LogDirOutcome {
    /// Whether the caller should warn that other users may read the logs.
    pub fn needs_warning(&self) -> bool {
        match self {
            LogDirOutcome::Created
            | LogDirOutcome::AlreadyPrivate
            | LogDirOutcome::Tightened { .. } => false,
            LogDirOutcome::LeftBroad { .. } => true,
        }
    }
}

/// Whether the permission bits allow any access to group or other.
///
/// Decided by bits, not by numeric comparison: `0o555` is numerically
/// smaller than `0o700` but is still broad, and write-only bits count too.
pub fn is_broad(mode: u32) -> bool {
    mode & GROUP_OTHER_BITS != 0
}

/// Prepare the log directory with owner-only permissions.
///
/// The path is normalized first: a trailing separator and `.` components are
/// dropped (`logs/` and `logs/.` become `logs`), and every step below uses the
/// normalized path. Without this, `O_NOFOLLOW` would not apply to a symlink
/// at `logs` when given `logs/` or `logs/.`, because the kernel resolves the
/// link before reaching the (empty or `.`) last component.
///
/// - Missing parents are created with mode `0700` (recursively); the final
///   directory is created non-recursively with mode `0700` so that an
///   existing entry is detected via `AlreadyExists`.
/// - An existing [`LogDirKind::Default`] directory is opened without
///   following a symlink in the last component (`O_NOFOLLOW|O_DIRECTORY`),
///   and its mode is read and fixed through that same descriptor. If the
///   last component is a symlink, the target is treated like a
///   user-specified directory: never chmod-ed, only reported.
/// - An existing [`LogDirKind::UserSpecified`] directory is never chmod-ed.
///
/// Returns `Err` when the directory cannot be created, is not a directory,
/// or the default directory's permissions cannot be fixed. A default
/// directory the owner cannot read (e.g. mode `0300`) cannot be opened, so it
/// also returns `Err` and is left unchanged. The caller should then continue
/// without file logging.
pub fn prepare_log_dir(path: &Path, kind: LogDirKind) -> io::Result<LogDirOutcome> {
    // Drop a trailing separator and `.` components (see above).
    let normalized: PathBuf = path.components().collect();
    let path = normalized.as_path();

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        DirBuilder::new()
            .recursive(true)
            .mode(LOG_DIR_MODE)
            .create(parent)?;
    }

    match DirBuilder::new()
        .recursive(false)
        .mode(LOG_DIR_MODE)
        .create(path)
    {
        Ok(()) => return Ok(LogDirOutcome::Created),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }

    match kind {
        LogDirKind::Default => prepare_existing_default_dir(path),
        LogDirKind::UserSpecified => inspect_existing_dir(path),
    }
}

/// Open the existing default directory without following a final symlink,
/// then read and fix its mode through the same descriptor.
fn prepare_existing_default_dir(path: &Path) -> io::Result<LogDirOutcome> {
    let dir = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
    {
        Ok(dir) => dir,
        Err(e) => {
            // ELOOP: the last component is a symlink (O_NOFOLLOW).
            // ENOTDIR: some systems report a symlink under O_DIRECTORY this way;
            // a regular file also lands here and is rejected below.
            let maybe_symlink = match e.raw_os_error() {
                Some(libc::ELOOP | libc::ENOTDIR) => true,
                Some(_) | None => false,
            };
            if maybe_symlink && std::fs::symlink_metadata(path)?.file_type().is_symlink() {
                // Do not touch the link target: treat it like a user-specified dir.
                return inspect_existing_dir(path);
            }
            return Err(e);
        }
    };

    let mode = dir.metadata()?.permissions().mode() & 0o7777;
    if !is_broad(mode) {
        return Ok(LogDirOutcome::AlreadyPrivate);
    }
    dir.set_permissions(std::fs::Permissions::from_mode(LOG_DIR_MODE))?;
    Ok(LogDirOutcome::Tightened {
        previous_mode: mode,
    })
}

/// Inspect an existing directory (following symlinks) without changing it.
fn inspect_existing_dir(path: &Path) -> io::Result<LogDirOutcome> {
    // `metadata` follows symlinks, so this reads the target's mode
    // (`symlink_metadata` would return the link's own, meaningless mode).
    let meta = std::fs::metadata(path)?;
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "{} exists and is not a directory",
            path.display()
        )));
    }
    let mode = meta.permissions().mode() & 0o7777;
    if is_broad(mode) {
        Ok(LogDirOutcome::LeftBroad { mode })
    } else {
        Ok(LogDirOutcome::AlreadyPrivate)
    }
}

/// Create a new log file with mode `0600`.
///
/// The file is opened with `create_new` (`O_CREAT|O_EXCL`), so the mode is
/// applied at creation time. If any entry with that name already exists — a
/// regular file or a symlink (dangling or not) — the call fails with
/// `AlreadyExists` and nothing is opened, truncated or chmod-ed.
pub fn create_private_log_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(LOG_FILE_MODE)
        .open(path)
}

/// Create missing parent directories of a log file with mode `0700`.
///
/// Existing directories are left unchanged.
pub fn create_private_parent_dirs(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => DirBuilder::new()
            .recursive(true)
            .mode(LOG_DIR_MODE)
            .create(parent),
        Some(_) | None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn mkdir_with_mode(path: &Path, mode: u32) {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn is_broad_uses_bits_not_magnitude() {
        assert!(!is_broad(0o700));
        assert!(!is_broad(0o500));
        assert!(is_broad(0o755));
        assert!(is_broad(0o750));
        assert!(is_broad(0o705));
        assert!(is_broad(0o555)); // numerically < 0o700 but broad
        assert!(is_broad(0o720)); // group write only
        assert!(is_broad(0o702)); // other write only
    }

    #[test]
    fn default_dir_is_created_with_0700_including_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("copilot-quorum").join("logs");

        let outcome = prepare_log_dir(&dir, LogDirKind::Default).unwrap();

        assert_eq!(outcome, LogDirOutcome::Created);
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(mode_of(dir.parent().unwrap()), 0o700);
        assert!(!outcome.needs_warning());
    }

    #[test]
    fn existing_broad_default_dir_is_tightened_to_0700() {
        for previous in [0o755, 0o750, 0o705, 0o555] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("logs");
            mkdir_with_mode(&dir, previous);

            let outcome = prepare_log_dir(&dir, LogDirKind::Default).unwrap();

            assert_eq!(
                outcome,
                LogDirOutcome::Tightened {
                    previous_mode: previous
                },
                "previous mode {previous:o}"
            );
            assert_eq!(mode_of(&dir), 0o700, "previous mode {previous:o}");
            assert!(!outcome.needs_warning());
        }
    }

    #[test]
    fn existing_private_default_dir_is_left_as_is() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("logs");
        mkdir_with_mode(&dir, 0o700);

        let outcome = prepare_log_dir(&dir, LogDirKind::Default).unwrap();

        assert_eq!(outcome, LogDirOutcome::AlreadyPrivate);
        assert_eq!(mode_of(&dir), 0o700);
    }

    #[test]
    fn default_dir_symlink_to_broad_target_is_not_changed_and_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("real-logs");
        mkdir_with_mode(&target, 0o755);
        let link = tmp.path().join("logs");
        symlink(&target, &link).unwrap();

        let outcome = prepare_log_dir(&link, LogDirKind::Default).unwrap();

        assert_eq!(outcome, LogDirOutcome::LeftBroad { mode: 0o755 });
        assert!(outcome.needs_warning());
        assert_eq!(mode_of(&target), 0o755);
    }

    /// A symlink path with a trailing `/` or `/.` must not be followed by the
    /// `O_NOFOLLOW` open (the kernel resolves the link before the last
    /// component then). The path is normalized first, so the target stays 0755.
    fn assert_symlink_with_suffix_is_not_changed(suffix: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("real-logs");
        mkdir_with_mode(&target, 0o755);
        let link = tmp.path().join("logs");
        symlink(&target, &link).unwrap();
        let path = PathBuf::from(format!("{}{suffix}", link.display()));

        let outcome = prepare_log_dir(&path, LogDirKind::Default).unwrap();

        assert_eq!(outcome, LogDirOutcome::LeftBroad { mode: 0o755 });
        assert_eq!(mode_of(&target), 0o755);
    }

    #[test]
    fn default_dir_symlink_with_trailing_separator_is_not_changed() {
        assert_symlink_with_suffix_is_not_changed("/");
    }

    #[test]
    fn default_dir_symlink_with_trailing_dot_is_not_changed() {
        assert_symlink_with_suffix_is_not_changed("/.");
    }

    #[test]
    fn default_dir_symlink_to_private_target_does_not_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("real-logs");
        mkdir_with_mode(&target, 0o700);
        let link = tmp.path().join("logs");
        symlink(&target, &link).unwrap();

        let outcome = prepare_log_dir(&link, LogDirKind::Default).unwrap();

        assert_eq!(outcome, LogDirOutcome::AlreadyPrivate);
        assert!(!outcome.needs_warning());
        assert_eq!(mode_of(&target), 0o700);
    }

    #[test]
    fn default_dir_that_is_a_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs");
        fs::write(&path, "not a dir").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(prepare_log_dir(&path, LogDirKind::Default).is_err());
        assert_eq!(mode_of(&path), 0o644);
    }

    #[test]
    fn user_dir_is_created_with_0700() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mine");

        let outcome = prepare_log_dir(&dir, LogDirKind::UserSpecified).unwrap();

        assert_eq!(outcome, LogDirOutcome::Created);
        assert_eq!(mode_of(&dir), 0o700);
    }

    #[test]
    fn existing_broad_user_dir_is_not_changed_and_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mine");
        mkdir_with_mode(&dir, 0o755);

        let outcome = prepare_log_dir(&dir, LogDirKind::UserSpecified).unwrap();

        assert_eq!(outcome, LogDirOutcome::LeftBroad { mode: 0o755 });
        assert!(outcome.needs_warning());
        assert_eq!(mode_of(&dir), 0o755);
    }

    #[test]
    fn existing_private_user_dir_does_not_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mine");
        mkdir_with_mode(&dir, 0o700);

        let outcome = prepare_log_dir(&dir, LogDirKind::UserSpecified).unwrap();

        assert_eq!(outcome, LogDirOutcome::AlreadyPrivate);
        assert_eq!(mode_of(&dir), 0o700);
    }

    #[test]
    fn log_file_is_created_with_0600() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session.log");

        let file = create_private_log_file(&path).unwrap();
        drop(file);

        assert_eq!(mode_of(&path), 0o600);
    }

    #[test]
    fn existing_log_file_is_not_opened_nor_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session.log");
        fs::write(&path, "previous content").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let err = create_private_log_file(&path).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&path).unwrap(), "previous content");
        assert_eq!(mode_of(&path), 0o644);
    }

    #[test]
    fn symlink_at_log_file_path_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("victim.txt");
        fs::write(&target, "victim content").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let link = tmp.path().join("session.log");
        symlink(&target, &link).unwrap();

        let err = create_private_log_file(&link).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&target).unwrap(), "victim content");
        assert_eq!(mode_of(&target), 0o644);
    }

    #[test]
    fn dangling_symlink_at_log_file_path_does_not_create_target() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("would-be-created.txt");
        let link = tmp.path().join("session.log");
        symlink(&target, &link).unwrap();

        let err = create_private_log_file(&link).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!target.exists());
    }
}
