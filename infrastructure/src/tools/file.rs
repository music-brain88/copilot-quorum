//! File operation tools: read_file, write_file

use super::glob_walk::display_string;
use super::project_root::ProjectRoot;
use quorum_domain::tool::{
    entities::{RiskLevel, ToolCall, ToolDefinition, ToolParameter},
    value_objects::{ToolError, ToolResult, ToolResultMetadata},
};
use std::fs;
use std::path::Path;
use std::time::Instant;

/// Tool name constants
pub const READ_FILE: &str = "read_file";
pub const WRITE_FILE: &str = "write_file";

/// Maximum file size to read (10 MB)
const MAX_READ_SIZE: u64 = 10 * 1024 * 1024;

/// Get the tool definition for read_file
pub fn read_file_definition() -> ToolDefinition {
    ToolDefinition::new(
        READ_FILE,
        "Read the contents of a file at the specified path. Only files inside the project root can be read.",
        RiskLevel::Low,
    )
    .with_parameter(
        ToolParameter::new(
            "path",
            "Path to the file to read (relative to the project root, or absolute inside it)",
            true,
        )
        .with_type("path"),
    )
    .with_parameter(
        ToolParameter::new(
            "offset",
            "Line number to start reading from (0-indexed)",
            false,
        )
        .with_type("number"),
    )
    .with_parameter(
        ToolParameter::new("limit", "Maximum number of lines to read", false).with_type("number"),
    )
}

/// Get the tool definition for write_file
pub fn write_file_definition() -> ToolDefinition {
    ToolDefinition::new(
        WRITE_FILE,
        "Write content to a file at the specified path. Creates the file if it doesn't exist, or overwrites if it does.",
        RiskLevel::High,
    )
    .with_parameter(ToolParameter::new("path", "Path to the file to write", true).with_type("path"))
    .with_parameter(ToolParameter::new("content", "Content to write to the file", true).with_type("string"))
    .with_parameter(
        ToolParameter::new("create_dirs", "Create parent directories if they don't exist", false)
            .with_type("boolean"),
    )
}

/// Execute the read_file tool.
///
/// The path is resolved against the project root by [`ProjectRoot::resolve`]
/// (Issue #372); a path outside the root is refused, and the real path it
/// returns is the one opened.
pub fn execute_read_file(call: &ToolCall, root: &ProjectRoot) -> ToolResult {
    let start = Instant::now();

    // Get the path argument
    let path_str = match call.require_string("path") {
        Ok(p) => p,
        Err(e) => return ToolResult::failure(READ_FILE, ToolError::invalid_argument(e)),
    };

    let resolved = match root.resolve(Path::new(path_str)) {
        Ok(resolved) => resolved,
        Err(e) => return ToolResult::failure(READ_FILE, e.to_tool_error(root, path_str)),
    };

    // Check if it's a file (not a directory)
    if !resolved.metadata.is_file() {
        return ToolResult::failure(
            READ_FILE,
            ToolError::invalid_argument(format!("'{}' is not a file", path_str)),
        );
    }

    // Check file size
    if resolved.metadata.len() > MAX_READ_SIZE {
        return ToolResult::failure(
            READ_FILE,
            ToolError::invalid_argument(format!(
                "File too large ({} bytes). Maximum size is {} bytes",
                resolved.metadata.len(),
                MAX_READ_SIZE
            )),
        );
    }

    // Read the file
    let content = match fs::read_to_string(&resolved.real) {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                return ToolResult::failure(READ_FILE, ToolError::permission_denied(path_str));
            }
            return ToolResult::failure(
                READ_FILE,
                ToolError::execution_failed(format!("Failed to read file: {}", e)),
            );
        }
    };

    // Handle offset and limit
    let offset = call.get_i64("offset").unwrap_or(0) as usize;
    let limit = call.get_i64("limit");

    let output = if offset > 0 || limit.is_some() {
        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        if offset >= total_lines {
            String::new()
        } else {
            let end = match limit {
                Some(l) => (offset + l as usize).min(total_lines),
                None => total_lines,
            };
            lines[offset..end].join("\n")
        }
    } else {
        content
    };

    let duration_ms = start.elapsed().as_millis() as u64;
    let bytes = output.len();

    ToolResult::success(READ_FILE, output).with_metadata(ToolResultMetadata {
        duration_ms: Some(duration_ms),
        bytes: Some(bytes),
        // `.` and `..` resolved, so that the path names the file that is read
        path: Some(display_string(&resolved.display)),
        ..Default::default()
    })
}

/// Execute the write_file tool
pub fn execute_write_file(call: &ToolCall) -> ToolResult {
    let start = Instant::now();

    // Get the path argument
    let path_str = match call.require_string("path") {
        Ok(p) => p,
        Err(e) => return ToolResult::failure(WRITE_FILE, ToolError::invalid_argument(e)),
    };

    // Get the content argument
    let content = match call.require_string("content") {
        Ok(c) => c,
        Err(e) => return ToolResult::failure(WRITE_FILE, ToolError::invalid_argument(e)),
    };

    let path = Path::new(path_str);

    // Create parent directories if requested
    let create_dirs = call.get_bool("create_dirs").unwrap_or(false);
    if create_dirs
        && let Some(parent) = path.parent()
        && !parent.exists()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return ToolResult::failure(
            WRITE_FILE,
            ToolError::execution_failed(format!("Failed to create parent directories: {}", e)),
        );
    }

    // Check if parent directory exists
    if let Some(parent) = path.parent()
        && !parent.exists()
    {
        return ToolResult::failure(
            WRITE_FILE,
            ToolError::not_found(format!(
                "Parent directory does not exist: {}",
                parent.display()
            )),
        );
    }

    // Write the file
    let bytes = content.len();
    if let Err(e) = fs::write(path, content) {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            return ToolResult::failure(WRITE_FILE, ToolError::permission_denied(path_str));
        }
        return ToolResult::failure(
            WRITE_FILE,
            ToolError::execution_failed(format!("Failed to write file: {}", e)),
        );
    }

    let duration_ms = start.elapsed().as_millis() as u64;

    ToolResult::success(
        WRITE_FILE,
        format!("Successfully wrote {} bytes to {}", bytes, path_str),
    )
    .with_metadata(ToolResultMetadata {
        duration_ms: Some(duration_ms),
        bytes: Some(bytes),
        path: Some(path_str.to_string()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use tempfile::{NamedTempFile, TempDir, tempdir};

    /// A project root `<tmp>/proj` with `notes.txt` and `src/lib.rs`, next to
    /// `<tmp>/outside/secret.txt`.
    struct Project {
        _tmp: TempDir,
        base: PathBuf,
        root: ProjectRoot,
    }

    impl Project {
        fn new() -> Self {
            let tmp = tempdir().unwrap();
            let base = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(base.join("proj/src")).unwrap();
            fs::write(base.join("proj/notes.txt"), "inside notes").unwrap();
            fs::write(base.join("proj/src/lib.rs"), "pub fn lib() {}").unwrap();
            fs::create_dir_all(base.join("outside")).unwrap();
            fs::write(base.join("outside/secret.txt"), "SECRET-372").unwrap();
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

        fn read(&self, path: impl AsRef<Path>) -> ToolResult {
            let call = ToolCall::new(READ_FILE).with_arg("path", path.as_ref().to_str().unwrap());
            execute_read_file(&call, &self.root)
        }
    }

    fn assert_outside(result: &ToolResult) {
        assert!(
            !result.is_success(),
            "read succeeded: {:?}",
            result.output()
        );
        let error = result.error().unwrap();
        assert_eq!(error.code, "INVALID_ARGUMENT", "{}", error.message);
        assert!(
            error.message.contains("outside the project root"),
            "{}",
            error.message
        );
    }

    #[test]
    fn test_read_file_success() {
        let temp_dir = tempdir().unwrap();
        let mut temp_file = NamedTempFile::new_in(temp_dir.path()).unwrap();
        writeln!(temp_file, "Hello, World!").unwrap();
        let path = temp_file.path().to_str().unwrap();
        let root = ProjectRoot::new(temp_dir.path()).unwrap();

        let call = ToolCall::new(READ_FILE).with_arg("path", path);
        let result = execute_read_file(&call, &root);

        assert!(result.is_success());
        assert!(result.output().unwrap().contains("Hello, World!"));
    }

    #[test]
    fn test_read_file_not_found() {
        let project = Project::new();
        let result = project.read("nonexistent/file.txt");

        assert!(!result.is_success());
        assert_eq!(result.error().unwrap().code, "NOT_FOUND");
    }

    #[test]
    fn test_read_file_with_offset_and_limit() {
        let temp_dir = tempdir().unwrap();
        let mut temp_file = NamedTempFile::new_in(temp_dir.path()).unwrap();
        writeln!(temp_file, "line1\nline2\nline3\nline4\nline5").unwrap();
        let path = temp_file.path().to_str().unwrap();
        let root = ProjectRoot::new(temp_dir.path()).unwrap();

        let call = ToolCall::new(READ_FILE)
            .with_arg("path", path)
            .with_arg("offset", 1i64)
            .with_arg("limit", 2i64);
        let result = execute_read_file(&call, &root);

        assert!(result.is_success());
        let output = result.output().unwrap();
        assert!(output.contains("line2"));
        assert!(output.contains("line3"));
        assert!(!output.contains("line1"));
        assert!(!output.contains("line4"));
    }

    /// #372: relative paths are resolved against the project root, not the
    /// process's current directory (the crate directory while testing).
    #[test]
    fn test_read_file_relative_path_uses_project_root() {
        let project = Project::new();
        assert_ne!(std::env::current_dir().unwrap(), project.proj());

        let result = project.read("notes.txt");
        assert!(result.is_success(), "{:?}", result.error());
        assert_eq!(result.output().unwrap(), "inside notes");

        let result = project.read("src/lib.rs");
        assert!(result.is_success(), "{:?}", result.error());

        // `Cargo.toml` exists in the current directory, not in the root
        assert!(Path::new("Cargo.toml").exists());
        let result = project.read("Cargo.toml");
        assert_eq!(result.error().unwrap().code, "NOT_FOUND");
    }

    #[test]
    fn test_read_file_absolute_path_inside_root() {
        let project = Project::new();
        let result = project.read(project.proj().join("src/lib.rs"));
        assert!(result.is_success(), "{:?}", result.error());
        assert_eq!(result.output().unwrap(), "pub fn lib() {}");
    }

    #[test]
    fn test_read_file_refuses_absolute_path_outside_root() {
        let project = Project::new();
        assert_outside(&project.read(project.base.join("outside/secret.txt")));
    }

    #[test]
    fn test_read_file_refuses_parent_dir_escape() {
        let project = Project::new();
        assert_outside(&project.read("../outside/secret.txt"));
        assert_outside(&project.read("src/../../outside/secret.txt"));
    }

    #[test]
    fn test_read_file_missing_inside_is_not_found_and_outside_is_outside() {
        let project = Project::new();
        assert_eq!(
            project.read("missing.txt").error().unwrap().code,
            "NOT_FOUND"
        );
        assert_outside(&project.read(project.base.join("outside/missing.txt")));
    }

    /// #372: the answer for an outside path does not depend on whether the
    /// outside file exists.
    #[test]
    fn test_read_file_outside_answer_does_not_depend_on_existence() {
        let project = Project::new();
        let pairs = [
            (
                "missing/../../outside/secret.txt",
                "missing/../../outside/no-such-file",
            ),
            (
                "../outside/../proj/notes.txt",
                "../outside/../proj/no-such-file",
            ),
        ];
        for (existing, absent) in pairs {
            let a = project.read(existing);
            let b = project.read(absent);
            assert_outside(&a);
            assert_outside(&b);
            assert_eq!(
                a.error().unwrap().message.replace(existing, "<path>"),
                b.error().unwrap().message.replace(absent, "<path>")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_read_file_refuses_symlinks_leading_outside() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        let outside = project.base.join("outside");
        symlink(outside.join("secret.txt"), project.proj().join("to_file")).unwrap();
        symlink(
            outside.join("missing.txt"),
            project.proj().join("to_missing"),
        )
        .unwrap();
        symlink(&outside, project.proj().join("to_dir")).unwrap();

        let existing = project.read("to_file");
        let absent = project.read("to_missing");
        assert_outside(&existing);
        assert_outside(&absent);
        assert_eq!(
            existing
                .error()
                .unwrap()
                .message
                .replace("to_file", "<path>"),
            absent
                .error()
                .unwrap()
                .message
                .replace("to_missing", "<path>")
        );
        assert_outside(&project.read("to_dir/secret.txt"));
        assert_outside(&project.read(project.proj().join("to_dir/secret.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn test_read_file_follows_symlink_inside_root() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        symlink("src/lib.rs", project.proj().join("lib_link.rs")).unwrap();
        symlink(project.proj().join("src"), project.proj().join("src_link")).unwrap();

        let result = project.read("lib_link.rs");
        assert!(result.is_success(), "{:?}", result.error());
        assert_eq!(result.output().unwrap(), "pub fn lib() {}");
        // The path reported is the one walked (with the link name)
        assert_eq!(result.metadata.path.as_deref(), Some("lib_link.rs"));

        let result = project.read("src_link/lib.rs");
        assert!(result.is_success(), "{:?}", result.error());
    }

    /// The path reported names the file that is read: `link/../target` is
    /// read as the root's `target` (`.` and `..` resolved lexically) and
    /// reported as `target`, not as the argument, which the file system
    /// resolves to `nested/target`.
    #[cfg(unix)]
    #[test]
    fn test_read_file_reports_lexically_resolved_path() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        let proj = project.proj();
        fs::create_dir_all(proj.join("nested/child")).unwrap();
        fs::write(proj.join("target"), "root target").unwrap();
        fs::write(proj.join("nested/target"), "nested target").unwrap();
        symlink("nested/child", proj.join("link")).unwrap();

        let result = project.read("link/../target");
        assert!(result.is_success(), "{:?}", result.error());
        assert_eq!(result.output().unwrap(), "root target");
        assert_eq!(result.metadata.path.as_deref(), Some("target"));
    }

    /// #372: a root given through a symbolic link accepts absolute paths that
    /// start with the link.
    #[cfg(unix)]
    #[test]
    fn test_read_file_root_given_as_symlink() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        let link = project.base.join("proj_link");
        symlink(project.proj(), &link).unwrap();
        let root = ProjectRoot::new(&link).unwrap();

        let path = link.join("notes.txt");
        let call = ToolCall::new(READ_FILE).with_arg("path", path.to_str().unwrap());
        let result = execute_read_file(&call, &root);
        assert!(result.is_success(), "{:?}", result.error());
        assert_eq!(result.output().unwrap(), "inside notes");

        let path = link.join("../outside/secret.txt");
        let call = ToolCall::new(READ_FILE).with_arg("path", path.to_str().unwrap());
        assert_outside(&execute_read_file(&call, &root));
    }

    #[test]
    fn test_read_file_directory_is_not_a_file() {
        let project = Project::new();
        let result = project.read("src");
        assert_eq!(result.error().unwrap().code, "INVALID_ARGUMENT");
        assert!(result.error().unwrap().message.contains("is not a file"));
    }

    #[test]
    fn test_write_file_success() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("test.txt");
        let path_str = path.to_str().unwrap();

        let call = ToolCall::new(WRITE_FILE)
            .with_arg("path", path_str)
            .with_arg("content", "Hello, World!");
        let result = execute_write_file(&call);

        assert!(result.is_success());
        assert_eq!(fs::read_to_string(&path).unwrap(), "Hello, World!");
    }

    #[test]
    fn test_write_file_create_dirs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("subdir").join("test.txt");
        let path_str = path.to_str().unwrap();

        let call = ToolCall::new(WRITE_FILE)
            .with_arg("path", path_str)
            .with_arg("content", "content")
            .with_arg("create_dirs", true);
        let result = execute_write_file(&call);

        assert!(result.is_success());
        assert!(path.exists());
    }

    #[test]
    fn test_write_file_parent_not_exists() {
        let call = ToolCall::new(WRITE_FILE)
            .with_arg("path", "/nonexistent/dir/file.txt")
            .with_arg("content", "content");
        let result = execute_write_file(&call);

        assert!(!result.is_success());
        assert_eq!(result.error().unwrap().code, "NOT_FOUND");
    }
}
