//! Search tools: glob_search, grep_search

use super::glob_walk::{ConfinedGlob, SearchPattern, display_string};
use super::project_root::{PathAccessError, ProjectRoot, ResolvedPath, outside_root_error};
use quorum_domain::tool::{
    entities::{RiskLevel, ToolCall, ToolDefinition, ToolParameter},
    value_objects::{ToolError, ToolResult, ToolResultMetadata},
};
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Tool name constants
pub const GLOB_SEARCH: &str = "glob_search";
pub const GREP_SEARCH: &str = "grep_search";

/// Maximum number of results to return
const MAX_RESULTS: usize = 1000;

/// Maximum file size for grep (5 MB)
const MAX_GREP_FILE_SIZE: u64 = 5 * 1024 * 1024;

/// Get the tool definition for glob_search
pub fn glob_search_definition() -> ToolDefinition {
    ToolDefinition::new(
        GLOB_SEARCH,
        "Search for files matching a glob pattern (e.g., '**/*.rs', 'src/*.txt'). Only paths inside the project root are searched.",
        RiskLevel::Low,
    )
    .with_parameter(
        ToolParameter::new("pattern", "Glob pattern to match files", true).with_type("string"),
    )
    .with_parameter(
        ToolParameter::new(
            "base_dir",
            "Base directory to search from (default: the project root; relative paths are relative to the project root)",
            false,
        )
        .with_type("path"),
    )
    .with_parameter(
        ToolParameter::new(
            "max_results",
            "Maximum number of results to return (default: 1000)",
            false,
        )
        .with_type("number"),
    )
}

/// Get the tool definition for grep_search
pub fn grep_search_definition() -> ToolDefinition {
    ToolDefinition::new(
        GREP_SEARCH,
        "Search for a pattern within file contents using regex. Only paths inside the project root are searched.",
        RiskLevel::Low,
    )
    .with_parameter(
        ToolParameter::new("pattern", "Regex pattern to search for", true).with_type("string"),
    )
    .with_parameter(
        ToolParameter::new(
            "path",
            "File or directory to search in (relative to the project root, or absolute inside it)",
            true,
        )
        .with_type("path"),
    )
    .with_parameter(
        ToolParameter::new(
            "file_pattern",
            "Glob pattern to filter files (e.g., '*.rs')",
            false,
        )
        .with_type("string"),
    )
    .with_parameter(
        ToolParameter::new(
            "context_lines",
            "Number of context lines before and after match",
            false,
        )
        .with_type("number"),
    )
    .with_parameter(
        ToolParameter::new("case_insensitive", "Perform case-insensitive search", false)
            .with_type("boolean"),
    )
}

/// Execute the glob_search tool.
///
/// The search is confined to the project root (Issue #372): a pattern or
/// `base_dir` that points outside is refused, and paths met during the walk
/// that lead outside are left out of the results.
pub fn execute_glob_search(call: &ToolCall, root: &ProjectRoot) -> ToolResult {
    let start = Instant::now();

    // Get the pattern argument
    let pattern = match call.require_string("pattern") {
        Ok(p) => p,
        Err(e) => return ToolResult::failure(GLOB_SEARCH, ToolError::invalid_argument(e)),
    };

    // Get optional base directory (relative to the project root)
    let given_base_dir = call.get_string("base_dir");
    let base_dir = given_base_dir.unwrap_or(".");

    // Get max results
    let max_results = call
        .get_i64("max_results")
        .map(|n| n as usize)
        .unwrap_or(MAX_RESULTS)
        .min(MAX_RESULTS);

    let parsed = match SearchPattern::parse(pattern, true) {
        Ok(parsed) => parsed,
        Err(issue) => return ToolResult::failure(GLOB_SEARCH, issue.to_tool_error(pattern, root)),
    };

    // A given base_dir is checked by itself, whatever the pattern's form:
    // an outside base_dir is refused even when the pattern does not use it
    // (`/`, `./`) or its fixed part leads back into the root. Any other
    // answer (a missing directory, ...) is left to the check of the search
    // path below.
    if let Some(dir) = given_base_dir {
        match root.resolve(Path::new(dir)) {
            Err(PathAccessError::OutsideRoot) => {
                return ToolResult::failure(
                    GLOB_SEARCH,
                    outside_root_error(&format!("base_dir '{}'", dir), root),
                );
            }
            Ok(_)
            | Err(
                PathAccessError::NotFound | PathAccessError::TooManyLinks | PathAccessError::Io(_),
            ) => {}
        }
    }

    // Where the pattern starts: as before, a pattern starting with `/` or
    // `./` ignores `base_dir`. `./` and relative `base_dir` values are now
    // relative to the project root instead of the current directory.
    let base = if parsed.is_absolute() {
        Path::new("/")
    } else if pattern.starts_with("./") {
        Path::new("")
    } else {
        Path::new(base_dir)
    };
    let fixed = parsed.fixed_path(base);

    let mut error_count = 0;
    let scope = match root.resolve(&fixed) {
        Ok(resolved) => Some(resolved),
        Err(PathAccessError::OutsideRoot) => {
            let subject = if parsed.is_absolute() || pattern.starts_with("./") {
                format!("Pattern '{}'", pattern)
            } else {
                format!(
                    "Search path '{}' (base_dir '{}', pattern '{}')",
                    fixed.display(),
                    base_dir,
                    pattern
                )
            };
            return ToolResult::failure(GLOB_SEARCH, outside_root_error(&subject, root));
        }
        // Like `glob`, a missing directory matches nothing.
        Err(PathAccessError::NotFound) => None,
        Err(PathAccessError::TooManyLinks | PathAccessError::Io(_)) => {
            error_count += 1;
            None
        }
    };
    let entries = ConfinedGlob::new(root, scope, parsed);

    let mut results = Vec::new();

    for entry in entries {
        if results.len() >= max_results {
            break;
        }

        match entry {
            Ok(found) => {
                results.push(display_string(&found.display));
            }
            Err(error) => {
                tracing::debug!(
                    "glob_search: cannot read '{}': {}",
                    error.path.display(),
                    error.error
                );
                error_count += 1;
            }
        }
    }

    let duration_ms = start.elapsed().as_millis() as u64;
    let match_count = results.len();

    let mut output = results.join("\n");
    if results.len() >= max_results {
        output.push_str(&format!("\n... (limited to {} results)", max_results));
    }
    if error_count > 0 {
        output.push_str(&format!("\n({} paths could not be accessed)", error_count));
    }

    if results.is_empty() {
        output = "No files found matching the pattern".to_string();
    }

    ToolResult::success(GLOB_SEARCH, output).with_metadata(ToolResultMetadata {
        duration_ms: Some(duration_ms),
        match_count: Some(match_count),
        ..Default::default()
    })
}

/// Execute the grep_search tool.
///
/// The search is confined to the project root (Issue #372): a `path` or
/// `file_pattern` that points outside is refused, and files met during the
/// walk that lead outside are skipped.
pub fn execute_grep_search(call: &ToolCall, root: &ProjectRoot) -> ToolResult {
    let start = Instant::now();

    // Get the pattern argument
    let pattern_str = match call.require_string("pattern") {
        Ok(p) => p,
        Err(e) => return ToolResult::failure(GREP_SEARCH, ToolError::invalid_argument(e)),
    };

    // Get the path argument
    let path_str = match call.require_string("path") {
        Ok(p) => p,
        Err(e) => return ToolResult::failure(GREP_SEARCH, ToolError::invalid_argument(e)),
    };

    let resolved = match root.resolve(Path::new(path_str)) {
        Ok(resolved) => resolved,
        Err(e) => return ToolResult::failure(GREP_SEARCH, e.to_tool_error(root, path_str)),
    };

    // Get optional parameters
    let file_pattern = call.get_string("file_pattern");
    let context_lines = call.get_i64("context_lines").unwrap_or(0) as usize;
    let case_insensitive = call.get_bool("case_insensitive").unwrap_or(false);

    // Build regex
    let regex_pattern = if case_insensitive {
        format!("(?i){}", pattern_str)
    } else {
        pattern_str.to_string()
    };

    let regex = match Regex::new(&regex_pattern) {
        Ok(r) => r,
        Err(e) => {
            return ToolResult::failure(
                GREP_SEARCH,
                ToolError::invalid_argument(format!("Invalid regex pattern: {}", e)),
            );
        }
    };

    // The path as shown in the output and the metadata: `.` and `..`
    // resolved, so that it names what is searched (`.` for the root).
    let shown_path = display_string(&resolved.display);

    // Collect files to search: (path as walked, real path to open)
    let files = if resolved.metadata.is_file() {
        // The file is searched by itself, but a given file_pattern gets the
        // same checks as for a directory, from the file's parent directory.
        if let Some(pattern) = file_pattern
            && let Err(e) = check_file_pattern(
                root,
                resolved.display.parent().unwrap_or(Path::new("")),
                pattern,
            )
        {
            return ToolResult::failure(GREP_SEARCH, e);
        }
        vec![(shown_path.clone(), resolved.real)]
    } else {
        match collect_files(root, resolved, file_pattern) {
            Ok(files) => files,
            Err(e) => return ToolResult::failure(GREP_SEARCH, e),
        }
    };

    let mut results = Vec::new();
    let mut total_matches = 0;

    for (file_display, file_path) in files {
        if results.len() >= MAX_RESULTS {
            break;
        }

        // Check file size
        if let Ok(metadata) = fs::metadata(&file_path)
            && metadata.len() > MAX_GREP_FILE_SIZE
        {
            continue;
        }

        // Read and search file
        if let Ok(content) = fs::read_to_string(&file_path) {
            let lines: Vec<&str> = content.lines().collect();

            for (line_num, line) in lines.iter().enumerate() {
                if results.len() >= MAX_RESULTS {
                    break;
                }

                if regex.is_match(line) {
                    total_matches += 1;

                    if context_lines > 0 {
                        // Add context
                        let start_line = line_num.saturating_sub(context_lines);
                        let end_line = (line_num + context_lines + 1).min(lines.len());

                        let mut context_result = format!("{}:", file_display);
                        for (i, ctx_line) in lines[start_line..end_line].iter().enumerate() {
                            let actual_line_num = start_line + i + 1;
                            let marker = if actual_line_num == line_num + 1 {
                                ">"
                            } else {
                                " "
                            };
                            context_result.push_str(&format!(
                                "\n{}{}: {}",
                                marker, actual_line_num, ctx_line
                            ));
                        }
                        results.push(context_result);
                    } else {
                        results.push(format!("{}:{}: {}", file_display, line_num + 1, line));
                    }
                }
            }
        }
    }

    let duration_ms = start.elapsed().as_millis() as u64;

    let mut output = results.join("\n");
    if total_matches >= MAX_RESULTS {
        output.push_str(&format!("\n... (limited to {} matches)", MAX_RESULTS));
    }

    if results.is_empty() {
        output = "No matches found".to_string();
    }

    ToolResult::success(GREP_SEARCH, output).with_metadata(ToolResultMetadata {
        duration_ms: Some(duration_ms),
        match_count: Some(total_matches),
        path: Some(shown_path),
        ..Default::default()
    })
}

/// Collect the files under `dir` that match `file_pattern` (default `**/*`),
/// as (path as walked, real path) pairs.
///
/// The directory and the pattern are not joined into one pattern string, so
/// characters such as `[` in the directory's path are never read as
/// wildcards.
fn collect_files(
    root: &ProjectRoot,
    dir: ResolvedPath,
    file_pattern: Option<&str>,
) -> Result<Vec<(String, PathBuf)>, ToolError> {
    let pattern = file_pattern.unwrap_or("**/*");
    let (parsed, fixed) = check_file_pattern(root, &dir.display, pattern)?;
    let scope = if parsed.has_fixed_part() {
        fixed
    } else {
        Some(dir)
    };

    let mut files = Vec::new();
    for found in ConfinedGlob::new(root, scope, parsed).flatten() {
        if files.len() >= MAX_RESULTS {
            break;
        }
        if !found.is_file {
            continue;
        }
        if let Some(real) = found.real {
            files.push((display_string(&found.display), real));
        }
    }

    Ok(files)
}

/// Parse `file_pattern` and resolve its fixed part under `base`, the
/// directory the pattern applies to: `grep_search`'s directory, or the
/// parent directory of its file.
///
/// Refuses a pattern that is not valid, that uses `..` after a wildcard, or
/// whose fixed part leads outside the project root. A single-file `path`
/// and a directory go through these same checks.
///
/// Returns the parsed pattern and `base` followed by the fixed part,
/// resolved. The resolved path is `None` when the pattern has no fixed part,
/// or when the path does not exist or cannot be examined (nothing matches).
fn check_file_pattern(
    root: &ProjectRoot,
    base: &Path,
    pattern: &str,
) -> Result<(SearchPattern, Option<ResolvedPath>), ToolError> {
    let parsed =
        SearchPattern::parse(pattern, false).map_err(|issue| issue.to_tool_error(pattern, root))?;
    if !parsed.has_fixed_part() {
        return Ok((parsed, None));
    }

    let fixed = parsed.fixed_path(base);
    let resolved = match root.resolve(&fixed) {
        Ok(resolved) => Some(resolved),
        Err(PathAccessError::OutsideRoot) => {
            return Err(outside_root_error(
                &format!(
                    "Search path '{}' (file_pattern '{}')",
                    display_string(&fixed),
                    pattern
                ),
                root,
            ));
        }
        Err(PathAccessError::NotFound | PathAccessError::TooManyLinks | PathAccessError::Io(_)) => {
            None
        }
    };
    Ok((parsed, resolved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir, tempdir};

    fn root_of(dir: &TempDir) -> ProjectRoot {
        ProjectRoot::new(dir.path()).unwrap()
    }

    #[test]
    fn test_glob_search_basic() {
        let temp_dir = tempdir().unwrap();
        let file1 = temp_dir.path().join("test1.txt");
        let file2 = temp_dir.path().join("test2.txt");
        fs::write(&file1, "content1").unwrap();
        fs::write(&file2, "content2").unwrap();

        let call = ToolCall::new(GLOB_SEARCH)
            .with_arg("pattern", "*.txt")
            .with_arg("base_dir", temp_dir.path().to_str().unwrap());
        let result = execute_glob_search(&call, &root_of(&temp_dir));

        assert!(result.is_success());
        let output = result.output().unwrap();
        assert!(output.contains("test1.txt"));
        assert!(output.contains("test2.txt"));
    }

    #[test]
    fn test_glob_search_no_matches() {
        let temp_dir = tempdir().unwrap();

        let call = ToolCall::new(GLOB_SEARCH)
            .with_arg("pattern", "*.xyz")
            .with_arg("base_dir", temp_dir.path().to_str().unwrap());
        let result = execute_glob_search(&call, &root_of(&temp_dir));

        assert!(result.is_success());
        assert!(result.output().unwrap().contains("No files found"));
    }

    #[test]
    fn test_grep_search_basic() {
        let temp_dir = tempdir().unwrap();
        let mut temp_file = NamedTempFile::new_in(temp_dir.path()).unwrap();
        writeln!(temp_file, "line one").unwrap();
        writeln!(temp_file, "line two with pattern").unwrap();
        writeln!(temp_file, "line three").unwrap();
        let path = temp_file.path().to_str().unwrap();

        let call = ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", "pattern")
            .with_arg("path", path);
        let result = execute_grep_search(&call, &root_of(&temp_dir));

        assert!(result.is_success());
        let output = result.output().unwrap();
        assert!(output.contains("line two with pattern"));
        assert!(output.contains(":2:"));
    }

    #[test]
    fn test_grep_search_case_insensitive() {
        let temp_dir = tempdir().unwrap();
        let mut temp_file = NamedTempFile::new_in(temp_dir.path()).unwrap();
        writeln!(temp_file, "Hello World").unwrap();
        writeln!(temp_file, "hello world").unwrap();
        let path = temp_file.path().to_str().unwrap();

        let call = ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", "HELLO")
            .with_arg("path", path)
            .with_arg("case_insensitive", true);
        let result = execute_grep_search(&call, &root_of(&temp_dir));

        assert!(result.is_success());
        let output = result.output().unwrap();
        // Should match both lines
        assert!(output.contains(":1:"));
        assert!(output.contains(":2:"));
    }

    #[test]
    fn test_grep_search_with_context() {
        let temp_dir = tempdir().unwrap();
        let mut temp_file = NamedTempFile::new_in(temp_dir.path()).unwrap();
        writeln!(temp_file, "before1").unwrap();
        writeln!(temp_file, "before2").unwrap();
        writeln!(temp_file, "MATCH").unwrap();
        writeln!(temp_file, "after1").unwrap();
        writeln!(temp_file, "after2").unwrap();
        let path = temp_file.path().to_str().unwrap();

        let call = ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", "MATCH")
            .with_arg("path", path)
            .with_arg("context_lines", 1i64);
        let result = execute_grep_search(&call, &root_of(&temp_dir));

        assert!(result.is_success());
        let output = result.output().unwrap();
        assert!(output.contains("before2"));
        assert!(output.contains("MATCH"));
        assert!(output.contains("after1"));
    }

    #[test]
    fn test_grep_search_directory() {
        let temp_dir = tempdir().unwrap();
        let file1 = temp_dir.path().join("file1.txt");
        let file2 = temp_dir.path().join("file2.txt");
        fs::write(&file1, "hello world").unwrap();
        fs::write(&file2, "goodbye world").unwrap();

        let call = ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", "world")
            .with_arg("path", temp_dir.path().to_str().unwrap())
            .with_arg("file_pattern", "*.txt");
        let result = execute_grep_search(&call, &root_of(&temp_dir));

        assert!(result.is_success());
        let output = result.output().unwrap();
        assert!(output.contains("hello world"));
        assert!(output.contains("goodbye world"));
    }

    #[test]
    fn test_grep_search_no_matches() {
        let temp_dir = tempdir().unwrap();
        let mut temp_file = NamedTempFile::new_in(temp_dir.path()).unwrap();
        writeln!(temp_file, "some content").unwrap();
        let path = temp_file.path().to_str().unwrap();

        let call = ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", "nonexistent")
            .with_arg("path", path);
        let result = execute_grep_search(&call, &root_of(&temp_dir));

        assert!(result.is_success());
        assert!(result.output().unwrap().contains("No matches found"));
    }

    #[test]
    fn test_grep_search_invalid_regex() {
        let temp_dir = tempdir().unwrap();
        let temp_file = NamedTempFile::new_in(temp_dir.path()).unwrap();
        let path = temp_file.path().to_str().unwrap();

        let call = ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", "[invalid")
            .with_arg("path", path);
        let result = execute_grep_search(&call, &root_of(&temp_dir));

        assert!(!result.is_success());
        assert_eq!(result.error().unwrap().code, "INVALID_ARGUMENT");
    }

    // ---- #372: confinement to the project root ----

    /// A project root `<tmp>/proj` next to `<tmp>/outside`. Every file holds
    /// the word `needle`; outside files also hold `SECRET-372`.
    struct Project {
        _tmp: TempDir,
        base: PathBuf,
        root: ProjectRoot,
    }

    impl Project {
        fn new() -> Self {
            let tmp = tempdir().unwrap();
            let base = fs::canonicalize(tmp.path()).unwrap();
            fs::create_dir_all(base.join("proj/src/sub")).unwrap();
            fs::write(base.join("proj/notes.txt"), "needle in notes\n").unwrap();
            fs::write(base.join("proj/src/lib.rs"), "fn needle() {}\n").unwrap();
            fs::write(base.join("proj/src/sub/deep.rs"), "needle deep\n").unwrap();
            fs::create_dir_all(base.join("outside/nested")).unwrap();
            fs::write(base.join("outside/secret.rs"), "needle SECRET-372\n").unwrap();
            fs::write(
                base.join("outside/nested/hidden.rs"),
                "needle SECRET-372 nested\n",
            )
            .unwrap();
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

        fn outside(&self) -> PathBuf {
            self.base.join("outside")
        }

        /// Links inside the root: two that lead outside, two that stay inside.
        #[cfg(unix)]
        fn with_symlinks(self) -> Self {
            use std::os::unix::fs::symlink;
            symlink(
                self.outside().join("secret.rs"),
                self.proj().join("to_file.rs"),
            )
            .unwrap();
            symlink(self.outside(), self.proj().join("to_dir")).unwrap();
            symlink("src", self.proj().join("link_dir")).unwrap();
            symlink("src/lib.rs", self.proj().join("lib_link.rs")).unwrap();
            self
        }

        fn glob(&self, pattern: &str, base_dir: Option<&str>) -> ToolResult {
            let mut call = ToolCall::new(GLOB_SEARCH).with_arg("pattern", pattern);
            if let Some(base_dir) = base_dir {
                call = call.with_arg("base_dir", base_dir);
            }
            execute_glob_search(&call, &self.root)
        }

        fn grep(&self, path: &str, file_pattern: Option<&str>) -> ToolResult {
            let mut call = ToolCall::new(GREP_SEARCH)
                .with_arg("pattern", "needle")
                .with_arg("path", path);
            if let Some(file_pattern) = file_pattern {
                call = call.with_arg("file_pattern", file_pattern);
            }
            execute_grep_search(&call, &self.root)
        }

        fn abs(&self, relative: &str) -> String {
            self.proj().join(relative).display().to_string()
        }
    }

    fn assert_outside(result: &ToolResult) {
        assert!(!result.is_success(), "succeeded: {:?}", result.output());
        let error = result.error().unwrap();
        assert_eq!(error.code, "INVALID_ARGUMENT", "{}", error.message);
        assert!(
            error.message.contains("outside the project root"),
            "{}",
            error.message
        );
    }

    fn lines(result: &ToolResult) -> Vec<String> {
        assert!(result.is_success(), "{:?}", result.error());
        result
            .output()
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn assert_no_secret(result: &ToolResult) {
        assert!(result.is_success(), "{:?}", result.error());
        let output = result.output().unwrap();
        assert!(!output.contains("SECRET-372"), "{output}");
        assert!(!output.contains("outside"), "{output}");
        assert!(!output.contains("to_dir"), "{output}");
        assert!(!output.contains("to_file"), "{output}");
    }

    #[test]
    fn test_glob_search_relative_pattern_uses_project_root() {
        let project = Project::new();
        assert_ne!(std::env::current_dir().unwrap(), project.proj());

        assert_eq!(lines(&project.glob("*.txt", None)), vec!["notes.txt"]);
        assert_eq!(lines(&project.glob("./src/*.rs", None)), vec!["src/lib.rs"]);
        assert_eq!(
            lines(&project.glob("*.rs", Some("src"))),
            vec!["src/lib.rs"]
        );
        // `Cargo.toml` is in the current directory, not in the root
        assert!(Path::new("Cargo.toml").exists());
        assert!(
            project
                .glob("Cargo.toml", None)
                .output()
                .unwrap()
                .contains("No files found")
        );
    }

    #[test]
    fn test_glob_search_absolute_paths_inside_root() {
        let project = Project::new();
        let proj = project.proj().display().to_string();
        assert_eq!(
            lines(&project.glob("**/*.rs", Some(&proj))),
            vec![project.abs("src/lib.rs"), project.abs("src/sub/deep.rs")]
        );
        assert_eq!(
            lines(&project.glob(&format!("{proj}/src/*.rs"), None)),
            vec![project.abs("src/lib.rs")]
        );
    }

    #[test]
    fn test_glob_search_refuses_explicit_outside_paths() {
        let project = Project::new();
        let outside = project.outside().display().to_string();
        // absolute pattern
        assert_outside(&project.glob(&format!("{outside}/*.rs"), None));
        assert_outside(&project.glob("/*", None));
        // base_dir
        assert_outside(&project.glob("*.rs", Some(&outside)));
        assert_outside(&project.glob("*.rs", Some("..")));
        assert_outside(&project.glob("*.rs", Some("../outside")));
        // `..` in the pattern
        assert_outside(&project.glob("../*.rs", None));
        assert_outside(&project.glob("../outside/*.rs", None));
        assert_outside(&project.glob("*/../../*.rs", None));
        assert_outside(&project.glob("**/../*.rs", None));
        // the same answer when the outside directory does not exist
        assert_outside(&project.glob("../no-such-dir/*.rs", None));
        assert_outside(&project.glob("missing/../../outside/*.rs", None));
    }

    #[test]
    fn test_glob_search_parent_dir_before_wildcard_stays_inside() {
        let project = Project::new();
        assert_eq!(
            lines(&project.glob("src/../*.txt", None)),
            vec!["notes.txt"]
        );
        assert_eq!(
            lines(&project.glob("sub/../*.rs", Some("src"))),
            vec!["src/lib.rs"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_glob_search_leaves_out_symlinks_leading_outside() {
        let project = Project::new().with_symlinks();
        let found = lines(&project.glob("**/*", None));
        assert!(found.contains(&"src/lib.rs".to_string()), "{found:?}");
        assert!(found.contains(&"link_dir/lib.rs".to_string()), "{found:?}");
        assert!(found.contains(&"lib_link.rs".to_string()), "{found:?}");
        for pattern in ["**/*", "*", "*.rs", "*/*", "**/*.rs"] {
            assert_no_secret(&project.glob(pattern, None));
        }
        // Naming the outside links explicitly is an error
        assert_outside(&project.glob("to_dir/*", None));
        assert_outside(&project.glob("to_file.rs", None));
        assert_outside(&project.glob("*.rs", Some("to_dir")));
    }

    #[cfg(unix)]
    #[test]
    fn test_glob_search_through_symlinks_inside_root() {
        let project = Project::new().with_symlinks();
        assert_eq!(
            lines(&project.glob("link_dir/*.rs", None)),
            vec!["link_dir/lib.rs"]
        );
        assert_eq!(lines(&project.glob("lib_*.rs", None)), vec!["lib_link.rs"]);
        let proj = project.proj().display().to_string();
        assert_eq!(
            lines(&project.glob("link_dir/*.rs", Some(&proj))),
            vec![project.abs("link_dir/lib.rs")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_glob_search_stops_at_symlink_loop() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        symlink("..", project.proj().join("src/sub/up")).unwrap();
        let found = lines(&project.glob("**/*.rs", None));
        assert_eq!(found, vec!["src/lib.rs", "src/sub/deep.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn test_glob_search_root_given_as_symlink() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        let link = project.base.join("proj_link");
        symlink(project.proj(), &link).unwrap();
        let root = ProjectRoot::new(&link).unwrap();
        let call = ToolCall::new(GLOB_SEARCH)
            .with_arg("pattern", "*.rs")
            .with_arg("base_dir", link.join("src").to_str().unwrap());
        let result = execute_glob_search(&call, &root);
        assert_eq!(
            lines(&result),
            vec![link.join("src/lib.rs").display().to_string()]
        );
    }

    #[test]
    fn test_grep_search_relative_path_uses_project_root() {
        let project = Project::new();
        assert_ne!(std::env::current_dir().unwrap(), project.proj());

        let found = lines(&project.grep(".", None));
        assert_eq!(
            found,
            vec![
                "notes.txt:1: needle in notes",
                "src/lib.rs:1: fn needle() {}",
                "src/sub/deep.rs:1: needle deep",
            ]
        );
        assert_eq!(
            lines(&project.grep("src/lib.rs", None)),
            vec!["src/lib.rs:1: fn needle() {}"]
        );
        assert_eq!(
            lines(&project.grep("./src", Some("*.rs"))),
            vec!["src/lib.rs:1: fn needle() {}"]
        );
        // `Cargo.toml` is in the current directory, not in the root
        assert_eq!(
            project.grep("Cargo.toml", None).error().unwrap().code,
            "NOT_FOUND"
        );
    }

    #[test]
    fn test_grep_search_absolute_path_inside_root() {
        let project = Project::new();
        let file = project.abs("src/lib.rs");
        assert_eq!(
            lines(&project.grep(&file, None)),
            vec![format!("{file}:1: fn needle() {{}}")]
        );
        let found = lines(&project.grep(&project.abs("src"), Some("**/*.rs")));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with(&project.abs("src/lib.rs")));
    }

    #[test]
    fn test_grep_search_refuses_explicit_outside_paths() {
        let project = Project::new();
        let secret = project.outside().join("secret.rs").display().to_string();
        assert_outside(&project.grep(&secret, None));
        assert_outside(&project.grep(&project.outside().display().to_string(), None));
        assert_outside(&project.grep("../outside/secret.rs", None));
        assert_outside(&project.grep("..", None));
        // `..` in file_pattern
        assert_outside(&project.grep(".", Some("../*.rs")));
        assert_outside(&project.grep(".", Some("../outside/*.rs")));
        assert_outside(&project.grep(".", Some("*/../../*.rs")));
        assert_outside(&project.grep("src", Some("../../outside/*.rs")));
    }

    #[test]
    fn test_grep_search_parent_dir_before_wildcard_stays_inside() {
        let project = Project::new();
        assert_eq!(
            lines(&project.grep(".", Some("sub/../*.txt"))),
            vec!["notes.txt:1: needle in notes"]
        );
        assert_eq!(
            lines(&project.grep("src", Some("sub/../*.rs"))),
            vec!["src/lib.rs:1: fn needle() {}"]
        );
    }

    #[test]
    fn test_grep_search_missing_inside_is_not_found_and_outside_is_outside() {
        let project = Project::new();
        assert_eq!(
            project.grep("no-such-dir", None).error().unwrap().code,
            "NOT_FOUND"
        );
        assert_outside(&project.grep("../no-such-dir", None));
        // The same answer whether or not the outside path exists
        let a = project.grep("missing/../../outside/secret.rs", None);
        let b = project.grep("missing/../../outside/no-such-file", None);
        assert_outside(&a);
        assert_outside(&b);
        assert_eq!(
            a.error()
                .unwrap()
                .message
                .replace("missing/../../outside/secret.rs", "<path>"),
            b.error()
                .unwrap()
                .message
                .replace("missing/../../outside/no-such-file", "<path>")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_grep_search_refuses_and_skips_symlinks_leading_outside() {
        let project = Project::new().with_symlinks();
        // named explicitly: error
        assert_outside(&project.grep("to_file.rs", None));
        assert_outside(&project.grep("to_dir", None));
        assert_outside(&project.grep("to_dir/secret.rs", None));
        assert_outside(&project.grep(".", Some("to_dir/*.rs")));
        // met during the walk: skipped
        for file_pattern in [None, Some("*.rs"), Some("*/*.rs"), Some("**/*.rs")] {
            assert_no_secret(&project.grep(".", file_pattern));
        }
    }

    /// #372: a link to an outside path gets the same answer whether or not
    /// its target exists.
    #[cfg(unix)]
    #[test]
    fn test_search_outside_symlink_answer_does_not_depend_on_target() {
        use std::os::unix::fs::symlink;
        let project = Project::new().with_symlinks();
        symlink(
            project.outside().join("missing.rs"),
            project.proj().join("to_missing.rs"),
        )
        .unwrap();
        symlink(
            project.base.join("no-such-dir"),
            project.proj().join("to_missing_dir"),
        )
        .unwrap();

        let message = |result: ToolResult, name: &str| {
            assert_outside(&result);
            result.error().unwrap().message.replace(name, "<link>")
        };
        assert_eq!(
            message(project.grep("to_file.rs", None), "to_file.rs"),
            message(project.grep("to_missing.rs", None), "to_missing.rs")
        );
        assert_eq!(
            message(project.glob("to_dir/*", None), "to_dir"),
            message(project.glob("to_missing_dir/*", None), "to_missing_dir")
        );
        // Neither link shows up in a walk
        let found = lines(&project.glob("*", None));
        assert!(
            found.iter().all(|path| !path.starts_with("to_")),
            "{found:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_grep_search_through_symlinks_inside_root() {
        let project = Project::new().with_symlinks();
        assert_eq!(
            lines(&project.grep(".", Some("link_dir/*.rs"))),
            vec!["link_dir/lib.rs:1: fn needle() {}"]
        );
        assert_eq!(
            lines(&project.grep("lib_link.rs", None)),
            vec!["lib_link.rs:1: fn needle() {}"]
        );
        assert_eq!(
            lines(&project.grep("link_dir", Some("*.rs"))),
            vec!["link_dir/lib.rs:1: fn needle() {}"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_grep_search_root_given_as_symlink() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        let link = project.base.join("proj_link");
        symlink(project.proj(), &link).unwrap();
        let root = ProjectRoot::new(&link).unwrap();
        let file = link.join("src/lib.rs").display().to_string();
        let call = ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", "needle")
            .with_arg("path", file.as_str());
        let result = execute_grep_search(&call, &root);
        assert_eq!(lines(&result), vec![format!("{file}:1: fn needle() {{}}")]);
    }

    #[test]
    fn test_grep_search_invalid_file_pattern() {
        let project = Project::new();
        let result = project.grep(".", Some("a**/b"));
        assert_eq!(result.error().unwrap().code, "INVALID_ARGUMENT");
        assert!(
            result
                .error()
                .unwrap()
                .message
                .contains("Invalid glob pattern")
        );
    }

    // ---- PR #386 review: base_dir, single-file path and file_pattern ----

    /// `glob_search`'s base_dir is checked by itself, whatever the pattern:
    /// an outside base_dir is refused even when joining the pattern's fixed
    /// part would lead back into the root.
    #[test]
    fn test_glob_search_refuses_outside_base_dir_leading_back_inside() {
        let project = Project::new();
        let base = project.base.display().to_string();
        let result = project.glob("proj/*.rs", Some(&base));
        assert_outside(&result);
        assert!(result.error().unwrap().message.contains("base_dir"));
    }

    /// A pattern starting with `./` does not use base_dir, but an outside
    /// base_dir is still refused.
    #[test]
    fn test_glob_search_refuses_outside_base_dir_with_dot_slash_pattern() {
        let project = Project::new();
        let base = project.base.display().to_string();
        let result = project.glob("./*.rs", Some(&base));
        assert_outside(&result);
        assert!(result.error().unwrap().message.contains("base_dir"));
    }

    /// A base_dir inside the root that does not exist does not end the search
    /// with no results: the pattern's `..` leading outside is still refused.
    #[test]
    fn test_glob_search_missing_base_dir_still_refuses_outside_pattern() {
        let project = Project::new();
        assert_outside(&project.glob("../../outside/*.rs", Some("no-such-dir")));
    }

    /// The file a single-file `path` is searched in and the path shown for it
    /// are the same file: `link/../target` is read as the root's `target`
    /// (`.` and `..` resolved lexically) and shown as `target`, not as the
    /// argument, which the file system resolves to `nested/target`.
    #[cfg(unix)]
    #[test]
    fn test_grep_search_single_file_shows_lexically_resolved_path() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        let proj = project.proj();
        fs::create_dir_all(proj.join("nested/child")).unwrap();
        fs::write(proj.join("target"), "ROOT-TARGET-MARK\n").unwrap();
        fs::write(proj.join("nested/target"), "NESTED-TARGET-MARK\n").unwrap();
        symlink("nested/child", proj.join("link")).unwrap();

        let grep = |pattern: &str| {
            let call = ToolCall::new(GREP_SEARCH)
                .with_arg("pattern", pattern)
                .with_arg("path", "link/../target");
            execute_grep_search(&call, &project.root)
        };

        let root_target = grep("ROOT-TARGET-MARK");
        assert_eq!(root_target.metadata.match_count, Some(1));
        assert_eq!(root_target.metadata.path.as_deref(), Some("target"));
        let found = lines(&root_target);
        assert_eq!(found, vec!["target:1: ROOT-TARGET-MARK"]);
        assert!(
            found.iter().all(|line| !line.starts_with("link/../target")),
            "{found:?}"
        );

        let nested_target = grep("NESTED-TARGET-MARK");
        assert_eq!(nested_target.metadata.match_count, Some(0));
        assert_eq!(lines(&nested_target), vec!["No matches found"]);
    }

    /// The path reported for a directory `path` is the one walked, with `.`
    /// and `..` resolved like the paths in the output (`.` for the root).
    #[test]
    fn test_grep_search_directory_reports_lexically_resolved_path() {
        let project = Project::new();
        let result = project.grep("src/../src", None);
        assert_eq!(result.metadata.path.as_deref(), Some("src"));
        assert_eq!(
            lines(&result),
            vec![
                "src/lib.rs:1: fn needle() {}",
                "src/sub/deep.rs:1: needle deep"
            ]
        );

        let result = project.grep("src/..", Some("*.txt"));
        assert_eq!(result.metadata.path.as_deref(), Some("."));
        assert_eq!(lines(&result), vec!["notes.txt:1: needle in notes"]);
    }

    /// A single-file `path` gets the same `file_pattern` checks as a
    /// directory: a pattern that is not valid is refused.
    #[test]
    fn test_grep_search_single_file_refuses_invalid_file_pattern() {
        let project = Project::new();
        let result = project.grep("src/lib.rs", Some("["));
        assert!(!result.is_success(), "succeeded: {:?}", result.output());
        let error = result.error().unwrap();
        assert_eq!(error.code, "INVALID_ARGUMENT", "{}", error.message);
        assert!(
            error.message.contains("Invalid glob pattern"),
            "{}",
            error.message
        );
    }

    /// A single-file `path` gets the same `file_pattern` checks as a
    /// directory: `..` after a wildcard is refused.
    #[test]
    fn test_grep_search_single_file_refuses_parent_dir_after_wildcard() {
        let project = Project::new();
        let result = project.grep("src/lib.rs", Some("*/../../*.rs"));
        assert!(!result.is_success(), "succeeded: {:?}", result.output());
        let error = result.error().unwrap();
        assert_eq!(error.code, "INVALID_ARGUMENT", "{}", error.message);
        assert!(
            error.message.contains("'..' after a wildcard"),
            "{}",
            error.message
        );
    }

    /// A single-file `path` gets the same `file_pattern` checks as a
    /// directory, from the file's parent directory: a fixed part leading
    /// outside the root is refused.
    #[test]
    fn test_grep_search_single_file_refuses_file_pattern_leading_outside() {
        let project = Project::new();
        assert_outside(&project.grep("src/lib.rs", Some("../../outside/*.rs")));
    }
}
