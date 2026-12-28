//! Local file system context loader
//!
//! This module provides the [`LocalContextLoader`] implementation of
//! [`ContextLoaderPort`] that reads context files from the local file system.
//!
//! # Overview
//!
//! The local context loader handles:
//!
//! - Reading known context files from project directories
//! - Loading global Claude configuration from the home directory, only when
//!   the caller asks for it with `load_home_claude_md` (#367)
//! - Recursively loading documentation from the docs/ directory
//! - Writing generated context files to `.quorum/context.md`
//!
//! # File Detection
//!
//! `load_known_files` checks for files in this priority order:
//!
//! 1. `.quorum/context.md` - Generated quorum context
//! 2. `CLAUDE.md` - Local project instructions
//! 3. `README.md` - Project readme
//! 4. `docs/**/*.md` - All markdown in docs/ directory
//! 5. `Cargo.toml`, `package.json`, `pyproject.toml` - Build configs
//!
//! `~/.claude/CLAUDE.md` (global Claude configuration) is not a project file:
//! only `load_home_claude_md` reads it, and Agent context gathering calls that
//! only when `context.home_claude_md` is true (#367).
//!
//! # Example
//!
//! ```ignore
//! use quorum_infrastructure::LocalContextLoader;
//! use quorum_application::ContextLoaderPort;
//! use std::path::Path;
//!
//! let loader = LocalContextLoader::new();
//! let project_root = Path::new("/path/to/project");
//!
//! // Load all known files
//! let files = loader.load_known_files(project_root);
//! println!("Loaded {} context files", files.len());
//!
//! // Build project context
//! let context = loader.build_project_context(files);
//! if context.has_sufficient_context() {
//!     println!("Primary context from: {}", context.source_description());
//! }
//! ```

use quorum_application::ContextLoaderPort;
use quorum_domain::{KnownContextFile, LoadedContextFile};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// Context loader that reads from the local file system.
///
/// This struct implements [`ContextLoaderPort`] by reading files from
/// the local file system. It handles various context file types and
/// supports both project-local and global configuration files.
///
/// # Thread Safety
///
/// `LocalContextLoader` is `Send + Sync` and can be safely shared
/// across threads and used in async contexts.
///
/// # Examples
///
/// ```
/// use quorum_infrastructure::LocalContextLoader;
///
/// let loader = LocalContextLoader::new();
/// ```
#[derive(Debug, Clone)]
pub struct LocalContextLoader {
    /// Directory under which `load_home_claude_md` looks for
    /// `.claude/CLAUDE.md`; `None` when the home directory is unknown.
    home_dir: Option<PathBuf>,
}

impl Default for LocalContextLoader {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalContextLoader {
    /// Creates a new local context loader that looks for
    /// `~/.claude/CLAUDE.md` in the user's home directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_infrastructure::LocalContextLoader;
    ///
    /// let loader = LocalContextLoader::new();
    /// ```
    pub fn new() -> Self {
        Self {
            home_dir: dirs::home_dir(),
        }
    }

    /// Creates a loader that looks for `.claude/CLAUDE.md` under `home_dir`
    /// instead of the user's home directory.
    ///
    /// Tests use it to put a dummy file in a temporary directory without
    /// changing the `HOME` environment variable, which other tests running
    /// in parallel read.
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_infrastructure::LocalContextLoader;
    ///
    /// let loader = LocalContextLoader::with_home_dir("/tmp/fake-home");
    /// ```
    pub fn with_home_dir(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: Some(home_dir.into()),
        }
    }

    /// Attempts to load a single known project file type.
    ///
    /// Handles the docs/ directory specially, then delegates to the
    /// appropriate loading method. `ClaudeMdGlobal` is not a project file, so
    /// this returns `None` for it; only [`Self::load_global_claude_md`] reads
    /// it (#367).
    ///
    /// # Arguments
    ///
    /// * `project_root` - The project root directory
    /// * `file_type` - The type of file to load
    ///
    /// # Returns
    ///
    /// `Some(LoadedContextFile)` if the file exists and was loaded,
    /// `None` otherwise.
    fn try_load_file(
        &self,
        project_root: &Path,
        file_type: KnownContextFile,
        home_real: Option<&Path>,
    ) -> Option<LoadedContextFile> {
        match file_type {
            KnownContextFile::DocsMarkdown => self.load_docs_markdown(project_root, home_real),
            KnownContextFile::ClaudeMdGlobal => None,
            KnownContextFile::QuorumContext
            | KnownContextFile::ClaudeMdLocal
            | KnownContextFile::ReadmeMd
            | KnownContextFile::CargoToml
            | KnownContextFile::PackageJson
            | KnownContextFile::PyprojectToml => {
                let path = project_root.join(file_type.relative_path());
                if is_home_claude_md(&path, home_real) {
                    debug!("Skipping {:?}: it is ~/.claude/CLAUDE.md", path);
                    return None;
                }
                self.load_single_file(file_type, &path)
            }
        }
    }

    /// The real path (`std::fs::canonicalize`) of `.claude/CLAUDE.md` under
    /// the home directory, or `None` when it cannot be resolved.
    fn home_claude_md_real_path(&self) -> Option<PathBuf> {
        let home = self.home_dir.as_ref()?;
        fs::canonicalize(home.join(KnownContextFile::ClaudeMdGlobal.relative_path())).ok()
    }

    /// Loads a single file from a path.
    ///
    /// Reads the file content and creates a `LoadedContextFile` if
    /// the file exists and is non-empty.
    ///
    /// # Arguments
    ///
    /// * `file_type` - The type of file being loaded
    /// * `path` - The full path to the file
    ///
    /// # Returns
    ///
    /// `Some(LoadedContextFile)` if successful, `None` if:
    /// - The file doesn't exist
    /// - The file is not a regular file
    /// - The file is empty
    /// - Reading the file fails
    fn load_single_file(
        &self,
        file_type: KnownContextFile,
        path: &Path,
    ) -> Option<LoadedContextFile> {
        if path.exists() && path.is_file() {
            match fs::read_to_string(path) {
                Ok(content) => {
                    if content.trim().is_empty() {
                        debug!("Skipping empty file: {:?}", path);
                        None
                    } else {
                        debug!("Loaded context file: {:?}", path);
                        Some(LoadedContextFile::new(
                            file_type,
                            path.to_string_lossy(),
                            content,
                        ))
                    }
                }
                Err(e) => {
                    warn!("Failed to read file {:?}: {}", path, e);
                    None
                }
            }
        } else {
            None
        }
    }

    /// Loads the global CLAUDE.md from the home directory.
    ///
    /// Looks for `.claude/CLAUDE.md` under the home directory given at
    /// construction and loads it if present.
    ///
    /// # Returns
    ///
    /// `Some(LoadedContextFile)` if the global config exists and was loaded,
    /// `None` otherwise.
    fn load_global_claude_md(&self) -> Option<LoadedContextFile> {
        let home = self.home_dir.as_ref()?;
        let path = home.join(KnownContextFile::ClaudeMdGlobal.relative_path());
        self.load_single_file(KnownContextFile::ClaudeMdGlobal, &path)
    }

    /// Loads all markdown files from the docs/ directory.
    ///
    /// Recursively walks the `docs/` directory and aggregates all
    /// markdown files into a single `LoadedContextFile`. Each file's
    /// content is prefixed with its relative path.
    ///
    /// # Arguments
    ///
    /// * `project_root` - The project root directory
    ///
    /// # Returns
    ///
    /// `Some(LoadedContextFile)` containing all documentation if any
    /// markdown files were found, `None` otherwise.
    fn load_docs_markdown(
        &self,
        project_root: &Path,
        home_real: Option<&Path>,
    ) -> Option<LoadedContextFile> {
        let docs_dir = project_root.join("docs");
        if !docs_dir.exists() || !docs_dir.is_dir() {
            return None;
        }

        let mut all_content = String::new();
        let mut loaded_count = 0;

        // Walk the docs directory recursively
        if let Ok(entries) = walkdir(docs_dir) {
            for entry in entries {
                if is_home_claude_md(&entry, home_real) {
                    debug!("Skipping {:?}: it is ~/.claude/CLAUDE.md", entry);
                    continue;
                }
                if let Some(ext) = entry.extension()
                    && ext == "md"
                    && let Ok(content) = fs::read_to_string(&entry)
                    && !content.trim().is_empty()
                {
                    if !all_content.is_empty() {
                        all_content.push_str("\n\n---\n\n");
                    }
                    let relative = entry.strip_prefix(project_root).unwrap_or(&entry);
                    all_content.push_str(&format!("## {}\n\n{}", relative.display(), content));
                    loaded_count += 1;
                }
            }
        }

        if loaded_count > 0 {
            debug!("Loaded {} docs markdown files", loaded_count);
            Some(LoadedContextFile::new(
                KnownContextFile::DocsMarkdown,
                format!("{}/docs/**/*.md", project_root.display()),
                all_content,
            ))
        } else {
            None
        }
    }
}

/// Whether `path` is `~/.claude/CLAUDE.md` under another name: the working
/// directory is `~/.claude`, or the path is a symlink to the home file.
///
/// The home file is the user's personal setting, read only through
/// `load_home_claude_md` when the user opts in, so a project file with the
/// same real path is not read as a project file (#367). When either real path
/// cannot be resolved, the two are treated as different files.
fn is_home_claude_md(path: &Path, home_real: Option<&Path>) -> bool {
    match (home_real, fs::canonicalize(path)) {
        (Some(home_real), Ok(real)) => real == home_real,
        _ => false,
    }
}

/// Recursively walks a directory and returns all file paths.
///
/// # Arguments
///
/// * `dir` - The directory to walk
///
/// # Returns
///
/// A list of all file paths found, or an error if the directory
/// can't be read.
fn walkdir(dir: std::path::PathBuf) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    walkdir_recursive(&dir, &mut files)?;
    Ok(files)
}

/// Recursive helper for directory walking.
///
/// # Arguments
///
/// * `dir` - Current directory being walked
/// * `files` - Accumulator for found files
fn walkdir_recursive(dir: &Path, files: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
    if dir.is_dir() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                walkdir_recursive(&path, files)?;
            } else {
                files.push(path);
            }
        }
    }
    Ok(())
}

impl ContextLoaderPort for LocalContextLoader {
    /// Loads all known context files from the project root.
    ///
    /// Iterates through all [`KnownContextFile`] variants and attempts
    /// to load each one. Successfully loaded files are returned in
    /// priority order. `~/.claude/CLAUDE.md` is never among them: it is not
    /// a project file, and only [`ContextLoaderPort::load_home_claude_md`]
    /// reads it (#367).
    ///
    /// # Arguments
    ///
    /// * `project_root` - The root directory of the project
    ///
    /// # Returns
    ///
    /// A list of loaded context files, sorted by priority (highest first).
    fn load_known_files(&self, project_root: &Path) -> Vec<LoadedContextFile> {
        let mut files = Vec::new();
        // Never read the home file as a project file, whatever its path (#367)
        let home_real = self.home_claude_md_real_path();

        for file_type in KnownContextFile::all() {
            if let Some(loaded) = self.try_load_file(project_root, *file_type, home_real.as_deref())
            {
                files.push(loaded);
            }
        }

        // Sort by priority
        files.sort_by_key(|f| f.file_type.priority());

        debug!(
            "Loaded {} context files from {:?}",
            files.len(),
            project_root
        );
        files
    }

    /// Loads `~/.claude/CLAUDE.md` (under the home directory given at
    /// construction) as the user's global instructions.
    ///
    /// The caller decides whether to read it: Agent context gathering calls
    /// this only when `context.home_claude_md` is true (#367).
    fn load_home_claude_md(&self) -> Option<LoadedContextFile> {
        self.load_global_claude_md()
    }

    /// Checks if the quorum context file exists.
    ///
    /// # Arguments
    ///
    /// * `project_root` - The root directory of the project
    ///
    /// # Returns
    ///
    /// `true` if `.quorum/context.md` exists and is a file.
    fn context_file_exists(&self, project_root: &Path) -> bool {
        let path = self.context_file_path(project_root);
        path.exists() && path.is_file()
    }

    /// Writes the generated context file.
    ///
    /// Creates the `.quorum` directory if it doesn't exist, then
    /// writes the content to `context.md`.
    ///
    /// # Arguments
    ///
    /// * `project_root` - The root directory of the project
    /// * `content` - The content to write
    ///
    /// # Returns
    ///
    /// `Ok(())` on success, or an I/O error on failure.
    fn write_context_file(&self, project_root: &Path, content: &str) -> std::io::Result<()> {
        let path = self.context_file_path(project_root);

        // Create parent directory if it doesn't exist
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        fs::write(&path, content)?;
        debug!("Wrote context file: {:?}", path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_load_known_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Create some test files
        fs::write(root.join("CLAUDE.md"), "# Test Project").unwrap();
        fs::write(root.join("README.md"), "# README").unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();

        let loader = LocalContextLoader::new();
        let files = loader.load_known_files(root);

        assert!(files.len() >= 3);
        assert!(
            files
                .iter()
                .any(|f| f.file_type == KnownContextFile::ClaudeMdLocal)
        );
        assert!(
            files
                .iter()
                .any(|f| f.file_type == KnownContextFile::ReadmeMd)
        );
        assert!(
            files
                .iter()
                .any(|f| f.file_type == KnownContextFile::CargoToml)
        );
    }

    #[test]
    fn test_context_file_operations() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let loader = LocalContextLoader::new();

        // Initially doesn't exist
        assert!(!loader.context_file_exists(root));

        // Write context file
        loader
            .write_context_file(root, "# Generated Context")
            .unwrap();

        // Now exists
        assert!(loader.context_file_exists(root));

        // Can be loaded
        let files = loader.load_known_files(root);
        assert!(
            files
                .iter()
                .any(|f| f.file_type == KnownContextFile::QuorumContext)
        );
    }

    #[test]
    fn test_empty_file_skipped() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Create an empty file
        fs::write(root.join("CLAUDE.md"), "").unwrap();

        let loader = LocalContextLoader::new();
        let files = loader.load_known_files(root);

        // Empty file should be skipped
        assert!(
            files
                .iter()
                .all(|f| f.file_type != KnownContextFile::ClaudeMdLocal)
        );
    }

    #[test]
    fn test_build_project_context() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::write(root.join("CLAUDE.md"), "# Instructions").unwrap();
        fs::write(root.join("Cargo.toml"), "[package]").unwrap();

        let loader = LocalContextLoader::new();
        let files = loader.load_known_files(root);
        let ctx = loader.build_project_context(files);

        assert!(ctx.has_sufficient_context());
        assert_eq!(ctx.project_type, Some("rust".to_string()));
    }

    /// Writes `.claude/CLAUDE.md` under a temporary home directory.
    fn fake_home_with_claude_md(content: &str) -> tempfile::TempDir {
        let home = tempdir().unwrap();
        fs::create_dir_all(home.path().join(".claude")).unwrap();
        fs::write(home.path().join(".claude/CLAUDE.md"), content).unwrap();
        home
    }

    /// #367: `load_known_files` reads only project files. It does not read
    /// `.claude/CLAUDE.md` in the home directory, even when the file exists,
    /// so no caller reads it without asking for it.
    #[test]
    fn test_load_known_files_never_reads_home_claude_md() {
        let home = fake_home_with_claude_md("MARKER-HOME-CLAUDE-MD-367");
        let project = tempdir().unwrap();
        fs::write(project.path().join("README.md"), "# README").unwrap();

        let loader = LocalContextLoader::with_home_dir(home.path());
        let files = loader.load_known_files(project.path());

        assert!(
            files
                .iter()
                .all(|f| f.file_type != KnownContextFile::ClaudeMdGlobal)
        );
        assert!(
            files
                .iter()
                .all(|f| !f.content.contains("MARKER-HOME-CLAUDE-MD-367"))
        );
        assert!(
            files
                .iter()
                .any(|f| f.file_type == KnownContextFile::ReadmeMd)
        );
    }

    /// #367: `load_home_claude_md` reads `.claude/CLAUDE.md` under the home
    /// directory given to the loader.
    #[test]
    fn test_load_home_claude_md_reads_from_given_home_dir() {
        let home = fake_home_with_claude_md("MARKER-HOME-CLAUDE-MD-367");

        let loader = LocalContextLoader::with_home_dir(home.path());
        let loaded = loader
            .load_home_claude_md()
            .expect("the file in the given home directory is read");

        assert_eq!(loaded.file_type, KnownContextFile::ClaudeMdGlobal);
        assert_eq!(loaded.content, "MARKER-HOME-CLAUDE-MD-367");
        assert_eq!(
            Path::new(&loaded.path),
            home.path().join(".claude/CLAUDE.md")
        );
        assert!(!loaded.is_primary());
    }

    /// #367 review: when the project root is the home `.claude` directory,
    /// the home file is not read as the project `CLAUDE.md`.
    #[test]
    fn test_load_known_files_skips_home_claude_md_as_project_root() {
        let home = fake_home_with_claude_md("MARKER-HOME-CLAUDE-MD-367");
        let loader = LocalContextLoader::with_home_dir(home.path());

        let files = loader.load_known_files(&home.path().join(".claude"));

        assert!(
            files
                .iter()
                .all(|f| !f.content.contains("MARKER-HOME-CLAUDE-MD-367"))
        );
        assert!(
            files
                .iter()
                .all(|f| f.file_type != KnownContextFile::ClaudeMdLocal)
        );
        // Still read through its own entry point
        assert!(loader.load_home_claude_md().is_some());
    }

    /// #367 review: a project `CLAUDE.md` that is a symlink to the home file
    /// is not read as a project file.
    #[cfg(unix)]
    #[test]
    fn test_load_known_files_skips_project_symlink_to_home_claude_md() {
        let home = fake_home_with_claude_md("MARKER-HOME-CLAUDE-MD-367");
        let project = tempdir().unwrap();
        std::os::unix::fs::symlink(
            home.path().join(".claude/CLAUDE.md"),
            project.path().join("CLAUDE.md"),
        )
        .unwrap();

        let files = LocalContextLoader::with_home_dir(home.path()).load_known_files(project.path());

        assert!(files.is_empty(), "got {files:?}");
    }

    /// #367 review: a symlink under `docs/` that points to the home file is
    /// left out of the docs collection; other docs are still read.
    #[cfg(unix)]
    #[test]
    fn test_docs_collection_skips_symlink_to_home_claude_md() {
        let home = fake_home_with_claude_md("MARKER-HOME-CLAUDE-MD-367");
        let project = tempdir().unwrap();
        fs::create_dir_all(project.path().join("docs")).unwrap();
        fs::write(project.path().join("docs/guide.md"), "# Guide").unwrap();
        std::os::unix::fs::symlink(
            home.path().join(".claude/CLAUDE.md"),
            project.path().join("docs/personal.md"),
        )
        .unwrap();

        let files = LocalContextLoader::with_home_dir(home.path()).load_known_files(project.path());

        let docs = files
            .iter()
            .find(|f| f.file_type == KnownContextFile::DocsMarkdown)
            .expect("docs/guide.md is collected");
        assert!(docs.content.contains("# Guide"));
        assert!(!docs.content.contains("MARKER-HOME-CLAUDE-MD-367"));
    }

    #[test]
    fn test_load_home_claude_md_missing_or_empty_is_none() {
        let empty_home = tempdir().unwrap();
        assert!(
            LocalContextLoader::with_home_dir(empty_home.path())
                .load_home_claude_md()
                .is_none()
        );

        let blank_home = fake_home_with_claude_md("  \n");
        assert!(
            LocalContextLoader::with_home_dir(blank_home.path())
                .load_home_claude_md()
                .is_none()
        );
    }
}
