//! Project root confinement for the read tools (Issue #372).
//!
//! The read tools (`read_file`, `glob_search`, `grep_search`) only read paths
//! inside the **project root**: the `-w/--working-dir` value, or the current
//! directory at startup. The root is fixed when the executor is built
//! ([`ReadRoot::from_dir`]); a later change of the process's current
//! directory does not move it.
//!
//! [`ProjectRoot::locate`] is the single function that decides whether a path
//! is inside the root. Every read tool goes through it, both for the paths in
//! its arguments and for the entries it meets while searching.
//!
//! # Rules
//!
//! 1. A relative path is resolved against the root, not against the
//!    process's current directory.
//! 2. `.` and `..` are resolved lexically, without touching the file system.
//!    A path that goes above the root at any point is rejected, even if it
//!    comes back inside later (`../proj/Cargo.toml`).
//! 3. An absolute path must start with the root, either in the form it was
//!    given or in its canonical form. Components are compared, not strings,
//!    so `/proj-x` does not start with `/proj`.
//! 4. Below the root, components are looked up one at a time. For a symbolic
//!    link, the target is read and checked by rules 2 and 3 relative to the
//!    link's directory, without checking whether the target exists. A target
//!    outside the root is rejected; a target inside is walked the same way.
//! 5. Once a path is known to be outside, the error is the same whether or
//!    not the path exists, so error differences do not tell whether a file
//!    outside the root exists.
//! 6. A path that leads into `.git` (Issue #401) is refused.
//!    [`ProjectRoot::resolve`] refuses a tool argument with a `.git`
//!    component once `.` and `..` are resolved, and a real path with a
//!    `.git` component below the root. Both `resolve` and
//!    [`ProjectRoot::locate`] refuse a symbolic link whose target, with `.`
//!    and `..` resolved (rule 2), has a `.git` component, before anything
//!    the target names is touched: so a link through a `.git` that is
//!    itself a link, and a link to a missing path in `.git`, are refused
//!    too. The name is compared without regard to ASCII case
//!    ([`is_git_name`]).
//!
//! The check works on real (symlink-free) paths, and tools open the real path
//! it returns without resolving the given path again. A race in which another
//! process replaces a path component between the check and the read is out of
//! scope.

use super::ignore_rules::is_git_name;
use quorum_domain::tool::{
    entities::ToolCall,
    value_objects::{ToolError, ToolResult},
};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Maximum number of symbolic links followed while resolving one path
/// (the same limit as Linux's `MAXSYMLINKS`).
const MAX_SYMLINKS: usize = 40;

/// The directory the read tools are confined to.
#[derive(Debug, Clone)]
pub struct ProjectRoot {
    /// The root's real path (absolute, no symbolic links).
    canonical: PathBuf,
    /// The root as it was given, made absolute, when that differs from
    /// `canonical` (for example a path through a symbolic link). Absolute
    /// paths that start with this form are accepted too.
    given: Option<PathBuf>,
}

/// Why a path cannot be read.
#[derive(Debug)]
pub enum PathAccessError {
    /// The path is outside the project root. Returned without checking
    /// whether the path exists.
    OutsideRoot,
    /// The path is inside the project root but does not exist (or a
    /// non-directory is used as a directory).
    NotFound,
    /// More than [`MAX_SYMLINKS`] symbolic links on the way.
    TooManyLinks,
    /// Any other I/O error on a path inside the project root.
    Io(io::Error),
    /// The path leads into `.git` (rule 6): from [`ProjectRoot::resolve`]
    /// for a tool argument, and from both `resolve` and
    /// [`ProjectRoot::locate`] for a symbolic link whose target goes through
    /// `.git`. Checked after [`PathAccessError::OutsideRoot`].
    GitDir,
}

/// A path inside the project root, as found by [`ProjectRoot::locate`].
#[derive(Debug)]
pub(crate) struct Located {
    /// Real path: absolute, inside the root, no symbolic links.
    pub(crate) real: PathBuf,
    /// Metadata of `real`.
    pub(crate) metadata: fs::Metadata,
}

/// A tool argument path resolved by [`ProjectRoot::resolve`].
#[derive(Debug, Clone)]
pub struct ResolvedPath {
    /// The given path with `.` and `..` resolved lexically. A relative path
    /// stays relative to the root, an absolute one keeps the root's form it
    /// was given in. Symbolic link names are kept.
    pub display: PathBuf,
    /// Real path to open: absolute, inside the root, no symbolic links.
    pub real: PathBuf,
    /// Metadata of `real`.
    pub metadata: fs::Metadata,
}

impl ProjectRoot {
    /// Fix the project root at `dir`.
    ///
    /// A relative `dir` is taken relative to the current directory now.
    /// Fails when `dir` cannot be canonicalized or is not a directory.
    pub fn new(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref();
        let canonical = fs::canonicalize(dir)?;
        if !fs::metadata(&canonical)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("'{}' is not a directory", dir.display()),
            ));
        }
        // The given form is kept only without `..`: with `..`, its lexical
        // form may not name the root (`/a/link/..` is not `/a`).
        let given = std::path::absolute(dir)
            .ok()
            .map(|path| path.components().collect::<PathBuf>())
            .filter(|path| *path != canonical && !has_parent_dir(path));
        Ok(Self { canonical, given })
    }

    /// The root's real path.
    pub fn canonical(&self) -> &Path {
        &self.canonical
    }

    /// The root as shown in messages: the given form when there is one.
    pub fn display(&self) -> std::path::Display<'_> {
        self.given.as_deref().unwrap_or(&self.canonical).display()
    }

    /// Resolve a path given in a tool argument (relative to the root, or
    /// absolute).
    ///
    /// Refuses a path that leads into `.git` (rule 6), whether or not it
    /// exists.
    pub fn resolve(&self, path: &Path) -> Result<ResolvedPath, PathAccessError> {
        let full = self.lexical(&[], path)?;
        if full.iter().any(|name| is_git_name(name)) {
            return Err(PathAccessError::GitDir);
        }
        let located = self.walk(&[], full)?;
        if self.is_in_git_dir(&located.real) {
            return Err(PathAccessError::GitDir);
        }
        Ok(ResolvedPath {
            display: normalize_lexically(path),
            real: located.real,
            metadata: located.metadata,
        })
    }

    /// The single check of whether a path is inside the project root.
    ///
    /// `base` must be the root's real path or a real path returned by an
    /// earlier call; a relative `path` is taken relative to it. Returns the
    /// real path inside the root, or why it cannot be read (see the module
    /// documentation for the rules).
    ///
    /// Of rule 6, `locate` refuses only a symbolic link whose target goes
    /// through `.git` ([`PathAccessError::GitDir`]). A `.git` component of
    /// `path` itself, and a real path inside `.git`, are left to the caller
    /// ([`ProjectRoot::resolve`] refuses them; a walk skips the name `.git`
    /// and checks [`ProjectRoot::is_in_git_dir`]).
    pub(crate) fn locate(&self, base: &Path, path: &Path) -> Result<Located, PathAccessError> {
        let base_rel = self
            .relative_components(base)
            .ok_or(PathAccessError::OutsideRoot)?;
        let full = self.lexical(&base_rel, path)?;
        self.walk(&base_rel, full)
    }

    /// Whether the real path `real` has a `.git` component below the root.
    pub(crate) fn is_in_git_dir(&self, real: &Path) -> bool {
        self.relative_components(real)
            .is_some_and(|names| names.iter().any(|name| is_git_name(name)))
    }

    /// The components below the root of a path accepted by
    /// [`ProjectRoot::resolve`] (its `display`), as walked: relative to the
    /// root, or absolute in either of the root's forms.
    pub(crate) fn below_root(&self, display: &Path) -> PathBuf {
        self.lexical(&[], display)
            .map(|names| names.into_iter().collect())
            .unwrap_or_default()
    }

    /// Components of a real path below the root (empty for the root itself).
    fn relative_components(&self, real: &Path) -> Option<Vec<OsString>> {
        real.strip_prefix(&self.canonical)
            .ok()?
            .components()
            .map(|component| match component {
                Component::Normal(name) => Some(name.to_os_string()),
                Component::Prefix(_)
                | Component::RootDir
                | Component::CurDir
                | Component::ParentDir => None,
            })
            .collect()
    }

    /// The part of an absolute path after the root, compared by components.
    fn strip_root<'p>(&self, path: &'p Path) -> Option<&'p Path> {
        path.strip_prefix(&self.canonical).ok().or_else(|| {
            self.given
                .as_deref()
                .and_then(|given| path.strip_prefix(given).ok())
        })
    }

    /// Resolve `.` and `..` lexically (rules 1–3).
    ///
    /// A relative `path` continues from `base_rel` (components below the
    /// root). Returns the components below the root, or
    /// [`PathAccessError::OutsideRoot`] as soon as the path leaves the root.
    fn lexical(
        &self,
        base_rel: &[OsString],
        path: &Path,
    ) -> Result<Vec<OsString>, PathAccessError> {
        let (mut stack, rest) = if path.has_root() {
            let rest = self.strip_root(path).ok_or(PathAccessError::OutsideRoot)?;
            (Vec::new(), rest)
        } else {
            (base_rel.to_vec(), path)
        };
        for component in rest.components() {
            match component {
                Component::Normal(name) => stack.push(name.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir => {
                    if stack.pop().is_none() {
                        return Err(PathAccessError::OutsideRoot);
                    }
                }
                Component::Prefix(_) | Component::RootDir => {
                    return Err(PathAccessError::OutsideRoot);
                }
            }
        }
        Ok(stack)
    }

    /// Look the components up one at a time below the root (rule 4).
    ///
    /// The leading components shared with `base_rel` are known to be real
    /// directories and are not looked up again.
    fn walk(&self, base_rel: &[OsString], full: Vec<OsString>) -> Result<Located, PathAccessError> {
        let shared = common_prefix_len(base_rel, &full);
        let mut resolved: Vec<OsString> = full[..shared].to_vec();
        let mut real = self.canonical.clone();
        real.extend(&resolved);
        let mut pending: VecDeque<OsString> = full.into_iter().skip(shared).collect();
        let mut metadata = None;
        let mut links = 0;

        while let Some(name) = pending.pop_front() {
            let candidate = real.join(&name);
            let meta = fs::symlink_metadata(&candidate).map_err(PathAccessError::from_io)?;
            if meta.file_type().is_symlink() {
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(PathAccessError::TooManyLinks);
                }
                let target = fs::read_link(&candidate).map_err(PathAccessError::from_io)?;
                // The target is checked before anything it names is touched:
                // it must stay inside the root (rules 2 and 3) and must not
                // go through `.git` (rule 6), even when `.git` is itself a
                // link or the target is missing.
                let mut next = self.lexical(&resolved, &target)?;
                if next.iter().any(|name| is_git_name(name)) {
                    return Err(PathAccessError::GitDir);
                }
                next.extend(pending.drain(..));
                let shared = common_prefix_len(&resolved, &next);
                while resolved.len() > shared {
                    resolved.pop();
                    real.pop();
                }
                pending = next.into_iter().skip(shared).collect();
                metadata = None;
            } else {
                if !pending.is_empty() && !meta.is_dir() {
                    return Err(PathAccessError::NotFound);
                }
                real = candidate;
                resolved.push(name);
                metadata = Some(meta);
            }
        }

        let metadata = match metadata {
            Some(metadata) => metadata,
            None => fs::metadata(&real).map_err(PathAccessError::from_io)?,
        };
        Ok(Located { real, metadata })
    }
}

impl PathAccessError {
    fn from_io(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Self::NotFound,
            _ => Self::Io(error),
        }
    }

    /// The tool error for a path given in a tool argument.
    pub fn to_tool_error(&self, root: &ProjectRoot, path: &str) -> ToolError {
        match self {
            Self::OutsideRoot => outside_root_error(&format!("Path '{}'", path), root),
            Self::NotFound => ToolError::not_found(path),
            Self::TooManyLinks => {
                ToolError::execution_failed(format!("Too many levels of symbolic links: {}", path))
            }
            Self::Io(error) => match error.kind() {
                io::ErrorKind::PermissionDenied => ToolError::permission_denied(path),
                _ => ToolError::execution_failed(format!("Failed to access '{}': {}", path, error)),
            },
            Self::GitDir => git_dir_error(&format!("Path '{}'", path)),
        }
    }
}

/// The error for an argument that leads into `.git` (Issue #401).
pub(crate) fn git_dir_error(subject: &str) -> ToolError {
    ToolError::invalid_argument(format!(
        "{} leads into '.git'. Read tools never read '.git' (the git repository's own \
         data); read the project's files instead.",
        subject
    ))
}

/// The error for an argument that points outside the project root.
///
/// `subject` names what points outside (for example `Path 'x'`). The text
/// depends only on the arguments and the root, never on whether anything
/// outside the root exists.
pub(crate) fn outside_root_error(subject: &str, root: &ProjectRoot) -> ToolError {
    ToolError::invalid_argument(format!(
        "{} is outside the project root '{}'. Read tools only access paths inside the \
         project root: use a path relative to the project root, or an absolute path under it.",
        subject,
        root.display()
    ))
}

/// The read tools' project root as held by an executor or provider.
#[derive(Debug, Clone, Default)]
pub(crate) enum ReadRoot {
    /// No working directory was given: read tools are refused.
    #[default]
    Unset,
    /// The working directory could not be canonicalized: read tools are
    /// refused.
    Unresolved { dir: String, reason: String },
    /// Read tools are confined to this root.
    Resolved(ProjectRoot),
}

impl ReadRoot {
    /// Fix the root at the working directory `dir` (canonicalized now).
    pub(crate) fn from_dir(dir: &str) -> Self {
        match ProjectRoot::new(dir) {
            Ok(root) => Self::Resolved(root),
            Err(error) => {
                tracing::warn!(
                    "Read tools are disabled: project root '{}' could not be resolved: {}",
                    dir,
                    error
                );
                Self::Unresolved {
                    dir: dir.to_string(),
                    reason: error.to_string(),
                }
            }
        }
    }

    /// Run a read tool with the root, or refuse it when there is none.
    pub(crate) fn run(
        &self,
        call: &ToolCall,
        tool: fn(&ToolCall, &ProjectRoot) -> ToolResult,
    ) -> ToolResult {
        match self {
            Self::Resolved(root) => tool(call, root),
            Self::Unset => ToolResult::failure(
                &call.tool_name,
                ToolError::execution_failed(
                    "Read tools are disabled: the project root is not set (no working directory \
                     was given to the tool executor)",
                ),
            ),
            Self::Unresolved { dir, reason } => ToolResult::failure(
                &call.tool_name,
                ToolError::execution_failed(format!(
                    "Read tools are disabled: the project root '{}' could not be resolved ({})",
                    dir, reason
                )),
            ),
        }
    }
}

/// Resolve `.` and `..` in a path without touching the file system.
///
/// Only for paths already accepted by [`ProjectRoot::locate`], whose `..`
/// never go above the root.
pub(crate) fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component)
            }
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
        }
    }
    normalized
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::ParentDir => true,
        Component::Prefix(_) | Component::RootDir | Component::CurDir | Component::Normal(_) => {
            false
        }
    })
}

fn common_prefix_len(a: &[OsString], b: &[OsString]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};

    /// A project root `<tmp>/proj` with `src/main.rs`, next to
    /// `<tmp>/outside/secret.txt`.
    struct Fixture {
        _tmp: TempDir,
        base: PathBuf,
        root: ProjectRoot,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempdir().unwrap();
            let base = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(base.join("proj/src")).unwrap();
            fs::write(base.join("proj/src/main.rs"), "fn main() {}").unwrap();
            fs::create_dir_all(base.join("outside")).unwrap();
            fs::write(base.join("outside/secret.txt"), "SECRET").unwrap();
            let root = ProjectRoot::new(base.join("proj")).unwrap();
            Self {
                _tmp: tmp,
                base,
                root,
            }
        }

        fn proj(&self) -> PathBuf {
            self.base.join("proj")
        }

        fn resolve(&self, path: impl AsRef<Path>) -> Result<ResolvedPath, PathAccessError> {
            self.root.resolve(path.as_ref())
        }
    }

    fn assert_outside(result: Result<ResolvedPath, PathAccessError>) {
        match result {
            Err(PathAccessError::OutsideRoot) => {}
            other => panic!("expected OutsideRoot, got {other:?}"),
        }
    }

    fn assert_not_found(result: Result<ResolvedPath, PathAccessError>) {
        match result {
            Err(PathAccessError::NotFound) => {}
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn test_relative_path_resolves_against_root() {
        let f = Fixture::new();
        let resolved = f.resolve("src/main.rs").unwrap();
        assert_eq!(resolved.real, f.proj().join("src/main.rs"));
        assert_eq!(resolved.display, PathBuf::from("src/main.rs"));
        assert!(resolved.metadata.is_file());
    }

    #[test]
    fn test_dot_and_inner_parent_dir_are_resolved_lexically() {
        let f = Fixture::new();
        let resolved = f.resolve("./src/../src/./main.rs").unwrap();
        assert_eq!(resolved.real, f.proj().join("src/main.rs"));
        assert_eq!(resolved.display, PathBuf::from("src/main.rs"));
        // The root itself
        assert_eq!(f.resolve(".").unwrap().real, f.proj());
    }

    #[test]
    fn test_absolute_path_inside_root() {
        let f = Fixture::new();
        let path = f.proj().join("src/main.rs");
        let resolved = f.resolve(&path).unwrap();
        assert_eq!(resolved.real, path);
        assert_eq!(resolved.display, path);
    }

    #[test]
    fn test_absolute_path_outside_root() {
        let f = Fixture::new();
        assert_outside(f.resolve(f.base.join("outside/secret.txt")));
        assert_outside(f.resolve("/"));
    }

    #[test]
    fn test_sibling_with_root_name_as_prefix_is_outside() {
        let f = Fixture::new();
        fs::create_dir_all(f.base.join("proj-x")).unwrap();
        fs::write(f.base.join("proj-x/file.txt"), "x").unwrap();
        assert_outside(f.resolve(f.base.join("proj-x/file.txt")));
    }

    #[test]
    fn test_parent_dir_escaping_root() {
        let f = Fixture::new();
        assert_outside(f.resolve("../outside/secret.txt"));
        assert_outside(f.resolve(".."));
        assert_outside(f.resolve("src/../../outside/secret.txt"));
    }

    #[test]
    fn test_path_leaving_and_reentering_root_is_outside() {
        let f = Fixture::new();
        assert_outside(f.resolve("../proj/src/main.rs"));
        assert_outside(f.resolve("../outside/../proj/src/main.rs"));
        assert_outside(f.resolve(f.proj().join("../proj/src/main.rs")));
    }

    #[test]
    fn test_missing_component_followed_by_parent_dirs() {
        let f = Fixture::new();
        // The same answer whether or not the outside file exists
        assert_outside(f.resolve("missing/../../outside/secret.txt"));
        assert_outside(f.resolve("missing/../../outside/no-such-file"));
    }

    #[test]
    fn test_missing_path_inside_is_not_found_and_outside_is_outside() {
        let f = Fixture::new();
        assert_not_found(f.resolve("no-such-file"));
        assert_not_found(f.resolve("src/no-such-dir/file"));
        // A file used as a directory
        assert_not_found(f.resolve("src/main.rs/child"));
        assert_outside(f.resolve(f.base.join("outside/no-such-file")));
        assert_outside(f.resolve("../no-such-dir/file"));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_to_outside_file_is_outside_whether_or_not_target_exists() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink(f.base.join("outside/secret.txt"), f.proj().join("present")).unwrap();
        symlink(f.base.join("outside/missing.txt"), f.proj().join("absent")).unwrap();
        symlink("../outside/secret.txt", f.proj().join("relative")).unwrap();
        assert_outside(f.resolve("present"));
        assert_outside(f.resolve("absent"));
        assert_outside(f.resolve("relative"));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_to_outside_dir_is_outside() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink(f.base.join("outside"), f.proj().join("out_dir")).unwrap();
        assert_outside(f.resolve("out_dir"));
        assert_outside(f.resolve("out_dir/secret.txt"));
        assert_outside(f.resolve("out_dir/missing.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_target_leaving_and_reentering_root_is_outside() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink("../proj/src/main.rs", f.proj().join("roundtrip")).unwrap();
        assert_outside(f.resolve("roundtrip"));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_inside_root_is_followed() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink("src/main.rs", f.proj().join("main_link")).unwrap();
        symlink(f.proj().join("src"), f.proj().join("src_link")).unwrap();
        fs::create_dir_all(f.proj().join("a/b")).unwrap();
        symlink("../../src/main.rs", f.proj().join("a/b/up_link")).unwrap();

        let resolved = f.resolve("main_link").unwrap();
        assert_eq!(resolved.real, f.proj().join("src/main.rs"));
        assert_eq!(resolved.display, PathBuf::from("main_link"));

        let resolved = f.resolve("src_link/main.rs").unwrap();
        assert_eq!(resolved.real, f.proj().join("src/main.rs"));
        assert_eq!(resolved.display, PathBuf::from("src_link/main.rs"));

        let resolved = f.resolve("a/b/up_link").unwrap();
        assert_eq!(resolved.real, f.proj().join("src/main.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_loop_stops() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink("loop_b", f.proj().join("loop_a")).unwrap();
        symlink("loop_a", f.proj().join("loop_b")).unwrap();
        match f.resolve("loop_a") {
            Err(PathAccessError::TooManyLinks) => {}
            other => panic!("expected TooManyLinks, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_root_given_through_symlink_accepts_both_forms() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let link = f.base.join("proj_link");
        symlink(f.proj(), &link).unwrap();
        let root = ProjectRoot::new(&link).unwrap();

        assert_eq!(root.canonical(), f.proj());
        assert_eq!(root.display().to_string(), link.display().to_string());

        let via_link = root.resolve(&link.join("src/main.rs")).unwrap();
        assert_eq!(via_link.real, f.proj().join("src/main.rs"));
        assert_eq!(via_link.display, link.join("src/main.rs"));

        let via_real = root.resolve(&f.proj().join("src/main.rs")).unwrap();
        assert_eq!(via_real.real, f.proj().join("src/main.rs"));

        match root.resolve(&link.join("../outside/secret.txt")) {
            Err(PathAccessError::OutsideRoot) => {}
            other => panic!("expected OutsideRoot, got {other:?}"),
        }
    }

    #[test]
    fn test_root_must_be_an_existing_directory() {
        let f = Fixture::new();
        assert!(ProjectRoot::new(f.base.join("no-such-dir")).is_err());
        assert!(ProjectRoot::new(f.proj().join("src/main.rs")).is_err());
    }

    #[test]
    fn test_outside_error_message_names_the_root() {
        let f = Fixture::new();
        let error = PathAccessError::OutsideRoot.to_tool_error(&f.root, "../x");
        assert_eq!(error.code, "INVALID_ARGUMENT");
        assert!(
            error.message.contains("outside the project root"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains(&f.proj().display().to_string()),
            "{}",
            error.message
        );
    }

    #[test]
    fn test_read_root_refuses_without_root() {
        let call = ToolCall::new("read_file").with_arg("path", "x");
        let tool: fn(&ToolCall, &ProjectRoot) -> ToolResult =
            |call, _| ToolResult::success(&call.tool_name, "ran");

        let result = ReadRoot::Unset.run(&call, tool);
        assert!(!result.is_success());
        assert!(
            result
                .error()
                .unwrap()
                .message
                .contains("project root is not set")
        );

        let result = ReadRoot::from_dir("/no/such/dir/for/issue-372").run(&call, tool);
        assert!(!result.is_success());
        assert!(
            result
                .error()
                .unwrap()
                .message
                .contains("could not be resolved")
        );

        let f = Fixture::new();
        let result = ReadRoot::from_dir(f.proj().to_str().unwrap()).run(&call, tool);
        assert!(result.is_success());
    }
}
