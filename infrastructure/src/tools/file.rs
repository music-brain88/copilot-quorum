//! File operation tools: read_file, write_file

use super::glob_walk::display_string;
use super::output::{
    CUT_NOTE_ROOM, Fit, MAX_OUTPUT_BYTES, PartialLine, join_within, notes_len, number_arg,
    with_notes,
};
use super::project_root::ProjectRoot;
use quorum_domain::tool::{
    entities::{RecordedToolArg, RiskLevel, ToolCall, ToolDefinition, ToolParameter},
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

/// Most lines that read_file shows (#401)
const MAX_READ_LINES: usize = 2000;

/// Get the tool definition for read_file
pub fn read_file_definition() -> ToolDefinition {
    ToolDefinition::new(
        READ_FILE,
        "Read a file inside the project root ('.git' is never read). Each line is shown as '<line number><TAB><line>'; line numbers start at 1 and the prefix is not part of the file. Shows at most 2000 lines and 50000 bytes; lines at the end starting with [truncated] or [adjusted] say what was cut or changed and how to read on with offset.",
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
            "Line number of the first line to show (1-based, default: 1)",
            false,
        )
        .with_type("number"),
    )
    .with_parameter(
        ToolParameter::new(
            "limit",
            "Maximum number of lines to show (1-2000, default: 2000)",
            false,
        )
        .with_type("number"),
    )
    .with_parameter(
        ToolParameter::new(
            "line_numbers",
            "Prefix each line with its line number and a tab (default: true). Pass false to get the text as it is, for example before rewriting the file with write_file",
            false,
        )
        .with_type("boolean"),
    )
    // A headless review vote with read tools is given read_file (#402).
    .with_review_read_mark(&[
        RecordedToolArg::Path,
        RecordedToolArg::Offset,
        RecordedToolArg::Limit,
    ])
}

/// The output of read_file for `content` (Issue #401): lines `offset..`
/// (1-based), at most `limit` of them and [`MAX_OUTPUT_BYTES`], numbered
/// unless `line_numbers` is false, with notes on what was cut or changed.
fn read_file_output(call: &ToolCall, content: &str) -> String {
    let line_numbers = call.get_bool("line_numbers").unwrap_or(true);
    let (offset, offset_note) = number_arg("offset", call.get_i64("offset"), 1, 1, None, 1);
    let (limit, limit_note) = number_arg(
        "limit",
        call.get_i64("limit"),
        MAX_READ_LINES,
        1,
        Some(MAX_READ_LINES as i64),
        MAX_READ_LINES,
    );
    let adjusted: Vec<String> = [offset_note, limit_note].into_iter().flatten().collect();

    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    if offset > total && offset > 1 {
        let note = format!("[empty] The file has {total} lines; offset {offset} is past the end.");
        return with_notes(note, &adjusted);
    }
    let start = offset - 1;
    let end = start.saturating_add(limit).min(total);

    // The whole file, unnumbered: the content as it is
    if !line_numbers
        && start == 0
        && end == total
        && content.len() <= MAX_OUTPUT_BYTES
        && adjusted.is_empty()
    {
        return content.to_string();
    }

    let shown: Vec<String> = lines[start..end]
        .iter()
        .enumerate()
        .map(|(i, line)| {
            if line_numbers {
                format!("{}\t{}", start + i + 1, line)
            } else {
                line.to_string()
            }
        })
        .collect();
    let budget = MAX_OUTPUT_BYTES - notes_len(&adjusted) - CUT_NOTE_ROOM;
    let (body, fit) = join_within(&shown, budget, PartialLine::OnlyFirst);
    let first = start + 1;
    let truncated = match fit {
        Fit::All if end < total => Some(format!(
            "[truncated] Showing lines {first}-{end} of {total}. Continue with offset={}.",
            end + 1
        )),
        Fit::All => None,
        // Only the head of a line longer than the limit is shown; read_file
        // has no argument to read on inside a line. With four numbers of at
        // most 20 digits, the note fits in CUT_NOTE_ROOM.
        Fit::Cut { whole: 0 } => Some(format!(
            "[truncated] Output cut at {MAX_OUTPUT_BYTES} bytes in line {first} of {total}; the rest of line {first} is not shown and cannot be read with read_file. Continue with offset={}.",
            first + 1
        )),
        Fit::Cut { whole } => Some(format!(
            "[truncated] Output cut at {MAX_OUTPUT_BYTES} bytes. Showing lines {first}-{last} of {total}. Continue with offset={}.",
            start + whole + 1,
            last = start + whole
        )),
    };
    let notes: Vec<String> = truncated.into_iter().chain(adjusted).collect();
    with_notes(body, &notes)
}

/// Get the tool definition for write_file
pub fn write_file_definition() -> ToolDefinition {
    ToolDefinition::new(
        WRITE_FILE,
        "Write content to a file at the specified path. Creates the file if it doesn't exist, or overwrites if it does. Do not include the line-number prefixes that read_file shows.",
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

    let output = read_file_output(call, &content);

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
            // 1-based since #401: line 2 is the first line shown
            .with_arg("offset", 2i64)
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
        assert_eq!(result.output().unwrap(), "1\tinside notes");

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
        assert_eq!(result.output().unwrap(), "1\tpub fn lib() {}");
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
        assert_eq!(result.output().unwrap(), "1\tpub fn lib() {}");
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
        assert_eq!(result.output().unwrap(), "1\troot target");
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
        assert_eq!(result.output().unwrap(), "1\tinside notes");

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

    // ---- #401: line numbers, what read_file cuts, and `.git` ----

    fn read_call(path: &str) -> ToolCall {
        ToolCall::new(READ_FILE).with_arg("path", path)
    }

    fn output(result: &ToolResult) -> String {
        assert!(result.is_success(), "{:?}", result.error());
        result.output().unwrap().to_string()
    }

    #[test]
    fn test_read_file_numbers_lines_from_one() {
        let project = Project::new();
        let five = "line1\nline2\nline3\nline4\nline5\n";
        fs::write(project.proj().join("five.txt"), five).unwrap();
        assert_eq!(
            output(&project.read("five.txt")),
            "1\tline1\n2\tline2\n3\tline3\n4\tline4\n5\tline5"
        );
        // `offset` is the number of the first line shown
        let call = read_call("five.txt")
            .with_arg("offset", 2i64)
            .with_arg("limit", 2i64);
        assert_eq!(
            output(&execute_read_file(&call, &project.root)),
            "2\tline2\n3\tline3\n[truncated] Showing lines 2-3 of 5. Continue with offset=4."
        );
        let call = read_call("five.txt")
            .with_arg("offset", 4i64)
            .with_arg("limit", 10i64);
        assert_eq!(
            output(&execute_read_file(&call, &project.root)),
            "4\tline4\n5\tline5"
        );
        // Without line numbers, a whole file is its content as it is
        let call = read_call("five.txt").with_arg("line_numbers", false);
        assert_eq!(output(&execute_read_file(&call, &project.root)), five);
        let call = read_call("five.txt")
            .with_arg("line_numbers", false)
            .with_arg("offset", 5i64);
        assert_eq!(output(&execute_read_file(&call, &project.root)), "line5");
    }

    #[test]
    fn test_read_file_shows_up_to_2000_lines() {
        let project = Project::new();
        let content: String = (1..=2500).map(|n| format!("l{n}\n")).collect();
        fs::write(project.proj().join("long.txt"), content).unwrap();
        let out = output(&project.read("long.txt"));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2001);
        assert_eq!(lines[1999], "2000\tl2000");
        assert_eq!(
            lines[2000],
            "[truncated] Showing lines 1-2000 of 2500. Continue with offset=2001."
        );
        let call = read_call("long.txt")
            .with_arg("offset", 2001i64)
            .with_arg("limit", 3000i64);
        let out = output(&execute_read_file(&call, &project.root));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 501);
        assert_eq!(lines[499], "2500\tl2500");
        assert!(
            lines[500].starts_with("[adjusted] limit 3000"),
            "{}",
            lines[500]
        );
    }

    #[test]
    fn test_read_file_output_stays_within_50000_bytes() {
        let project = Project::new();
        let long = "あ".repeat(1000);
        let content: String = (0..40).map(|_| format!("{long}\n")).collect();
        fs::write(project.proj().join("wide.txt"), content).unwrap();
        let out = output(&project.read("wide.txt"));
        assert!(out.len() <= 50_000, "{}", out.len());
        let lines: Vec<&str> = out.lines().collect();
        let (last, shown) = lines.split_last().unwrap();
        let n = shown.len();
        assert_eq!(
            *last,
            format!(
                "[truncated] Output cut at 50000 bytes. Showing lines 1-{n} of 40. Continue with offset={}.",
                n + 1
            )
        );
        for (i, line) in shown.iter().enumerate() {
            assert_eq!(*line, format!("{}\t{long}", i + 1));
        }
        // A single line longer than the limit is cut at a character boundary
        fs::write(project.proj().join("one.txt"), "あ".repeat(30_000)).unwrap();
        let out = output(&project.read("one.txt"));
        assert!(out.len() <= 50_000, "{}", out.len());
        assert!(out.starts_with("1\tあ"));
        assert!(
            out.lines()
                .last()
                .unwrap()
                .starts_with("[truncated] Output cut at 50000 bytes in line 1"),
            "{out:.100}"
        );
    }

    /// A line longer than the output limit is shown only in part, and the
    /// note says that the rest of the line cannot be read with read_file.
    #[test]
    fn test_read_file_says_the_rest_of_a_long_line_cannot_be_read() {
        let project = Project::new();
        let content = format!("first\n{}\nlast\n", "x".repeat(60_000));
        fs::write(project.proj().join("long.txt"), content).unwrap();
        let call = read_call("long.txt").with_arg("offset", 2i64);
        let out = output(&execute_read_file(&call, &project.root));
        assert!(out.len() <= 50_000, "{}", out.len());
        assert!(out.starts_with("2\txxx"), "{out:.100}");
        let note = out.lines().last().unwrap();
        assert_eq!(
            note,
            "[truncated] Output cut at 50000 bytes in line 2 of 3; the rest of line 2 is not shown and cannot be read with read_file. Continue with offset=3."
        );
        assert!(note.len() <= CUT_NOTE_ROOM, "{}", note.len());
    }

    #[test]
    fn test_read_file_keeps_offset_and_limit_in_range() {
        let project = Project::new();
        fs::write(project.proj().join("five.txt"), "a\nb\nc\nd\ne\n").unwrap();
        let read = |offset: i64, limit: Option<i64>| {
            let mut call = read_call("five.txt").with_arg("offset", offset);
            if let Some(limit) = limit {
                call = call.with_arg("limit", limit);
            }
            output(&execute_read_file(&call, &project.root))
        };
        assert_eq!(
            read(0, None),
            "1\ta\n2\tb\n3\tc\n4\td\n5\te\n[adjusted] offset 0 is out of range (1 or more); used 1."
        );
        assert!(
            read(-3, None).ends_with("[adjusted] offset -3 is out of range (1 or more); used 1.")
        );
        let out = read(2, Some(-1));
        assert!(out.starts_with("2\tb\n3\tc\n4\td\n5\te\n"), "{out}");
        assert!(
            out.ends_with("[adjusted] limit -1 is out of range (1-2000); used 2000."),
            "{out}"
        );
        assert_eq!(
            read(9, None),
            "[empty] The file has 5 lines; offset 9 is past the end."
        );
    }

    #[test]
    fn test_read_file_refuses_git_and_reads_ignored_files() {
        let project = Project::new();
        let proj = project.proj();
        fs::create_dir_all(proj.join(".git")).unwrap();
        fs::write(proj.join(".git/config"), "url = https://token@example.com").unwrap();
        fs::write(proj.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(proj.join("target")).unwrap();
        fs::write(proj.join("target/out.txt"), "built").unwrap();
        let absolute = proj.join(".git/config");
        for path in [
            Path::new(".git/config"),
            Path::new(".git"),
            Path::new("src/../.git/config"),
            Path::new(".git/missing"),
            absolute.as_path(),
        ] {
            let result = project.read(path);
            assert!(!result.is_success(), "read {path:?}");
            let error = result.error().unwrap();
            assert_eq!(error.code, "INVALID_ARGUMENT", "{}", error.message);
            assert!(error.message.contains("'.git'"), "{}", error.message);
        }
        assert_eq!(output(&project.read("target/out.txt")), "1\tbuilt");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(".git/config", proj.join("cfg")).unwrap();
            let error = project.read("cfg").error().cloned().unwrap();
            assert_eq!(error.code, "INVALID_ARGUMENT", "{}", error.message);
            assert!(error.message.contains("'.git'"), "{}", error.message);
        }
    }
}
