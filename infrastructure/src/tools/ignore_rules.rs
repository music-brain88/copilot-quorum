//! What the search tools leave out of a walk (Issue #401).
//!
//! - **`.git`**: an entry named `.git` at any depth (the repository's
//!   directory, or the file that `git worktree add` writes), and an entry
//!   whose real path is inside one. The name decides, not the kind of
//!   entry, so a tree without `.git` (from `git archive`), a worktree and a
//!   checkout give the same results. Git never tracks a path with a `.git`
//!   component, so no tracked file is left out. Tool arguments that name
//!   `.git` are refused ([`super::project_root::ProjectRoot::resolve`]).
//!   The name is compared without regard to ASCII case (`.GIT` and `.Git`
//!   are `.git`), because a case-insensitive file system opens `.git` for
//!   them. Only ASCII case is ignored: names that HFS+ takes for `.git`
//!   because it ignores some characters, and NTFS short names (`GIT~1`),
//!   are not recognized.
//! - **`.gitignore`**: a path that a `.gitignore` file inside the project
//!   root leaves out. Only `.gitignore` files inside the root are read: not
//!   those above it, not the user's global excludes, not
//!   `.git/info/exclude`. The rules apply whether or not the tree has
//!   `.git` (only the matcher of the `ignore` crate is used, never its
//!   walker, whose default applies `.gitignore` only inside a git
//!   repository). A path that a tool argument names is not left out, and
//!   below a named directory that the rules leave out no rules apply.

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The name that is never walked or read.
pub(crate) const GIT_DIR: &str = ".git";

/// The name of the rule files that are read.
pub(crate) const GITIGNORE: &str = ".gitignore";

/// Whether `name` is `.git`, compared without regard to ASCII case (see
/// the module documentation). Every comparison with `.git` goes through
/// this function.
pub(crate) fn is_git_name(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .eq_ignore_ascii_case(GIT_DIR.as_bytes())
}

/// The `.gitignore` rules for the entries of a walked directory.
#[derive(Debug, Clone)]
pub(crate) enum IgnoreRules {
    /// The rules of the `.gitignore` files on the way down, deepest first
    /// (`None`: no rules yet).
    Apply(Option<Rc<Level>>),
    /// Below a directory that the rules leave out but an argument named:
    /// no rules apply.
    Off,
}

/// The rules of one `.gitignore` file.
#[derive(Debug)]
pub(crate) struct Level {
    matcher: Gitignore,
    /// Real path of the directory that holds the file (the matcher's root).
    dir: PathBuf,
    /// Number of walked components from the project root to that
    /// directory.
    depth: usize,
    parent: Option<Rc<Level>>,
}

impl IgnoreRules {
    /// No rules yet (the rules of the root are added when it is listed).
    pub(crate) fn none() -> Self {
        Self::Apply(None)
    }

    /// Whether the rules leave out the entry walked as `rel` (components
    /// below the project root, symbolic link names included).
    ///
    /// Like git, the deepest `.gitignore` with a matching rule decides, and
    /// within a file the last matching rule (`!` re-includes).
    pub(crate) fn is_ignored(&self, rel: &Path, is_dir: bool) -> bool {
        let Self::Apply(level) = self else {
            return false;
        };
        let names: Vec<&OsStr> = rel.iter().collect();
        let mut level = level.as_deref();
        while let Some(current) = level {
            // The matcher strips its root from the path: give it the path
            // below the rule file's directory, as walked.
            let mut path = current.dir.clone();
            path.extend(names.iter().skip(current.depth));
            match current.matcher.matched(&path, is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => level = current.parent.as_deref(),
            }
        }
        false
    }

    /// These rules followed by those of the `.gitignore` file `file` (a
    /// real path inside the root) in the directory `dir` (real path), which
    /// is `depth` walked components below the root.
    ///
    /// Returns the error of a file that cannot be read or has invalid
    /// lines; the lines that can be read still apply.
    pub(crate) fn with_file(
        &self,
        dir: &Path,
        depth: usize,
        file: &Path,
    ) -> (Self, Option<io::Error>) {
        let Self::Apply(parent) = self else {
            return (Self::Off, None);
        };
        let mut builder = GitignoreBuilder::new(dir);
        let error = builder.add(file).map(to_io_error);
        match builder.build() {
            Ok(matcher) if !matcher.is_empty() => (
                Self::Apply(Some(Rc::new(Level {
                    matcher,
                    dir: dir.to_path_buf(),
                    depth,
                    parent: parent.clone(),
                }))),
                error,
            ),
            Ok(_) => (self.clone(), error),
            Err(build_error) => (self.clone(), Some(to_io_error(build_error))),
        }
    }
}

fn to_io_error(error: ignore::Error) -> io::Error {
    io::Error::other(error.to_string())
}
