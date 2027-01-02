//! Search tools: glob_search, grep_search

use super::glob_walk::{ConfinedGlob, SearchPattern, display_string};
use super::output::{
    CUT_NOTE_ROOM, Fit, MAX_OUTPUT_BYTES, PartialLine, Skipped, join_within, notes_len, number_arg,
    with_notes,
};
use super::project_root::{
    PathAccessError, ProjectRoot, ResolvedPath, git_dir_error, outside_root_error,
};
use quorum_domain::tool::{
    entities::{RecordedToolArg, RiskLevel, ToolCall, ToolDefinition, ToolParameter},
    value_objects::{ToolError, ToolResult, ToolResultMetadata},
};
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Tool name constants
pub const GLOB_SEARCH: &str = "glob_search";
pub const GREP_SEARCH: &str = "grep_search";

/// Most `glob_search` results
const MAX_RESULTS: usize = 1000;

/// Most files that `grep_search` collects before it reads them
const MAX_CANDIDATE_FILES: usize = 1000;

/// Most matches that `grep_search` shows (all matches are counted; #394)
const MAX_SHOWN_MATCHES: usize = 100;

/// Most context lines before and after a match (#394)
const MAX_CONTEXT_LINES: i64 = 10;

/// Maximum file size for grep (5 MB)
const MAX_GREP_FILE_SIZE: u64 = 5 * 1024 * 1024;

/// Get the tool definition for glob_search
pub fn glob_search_definition() -> ToolDefinition {
    ToolDefinition::new(
        GLOB_SEARCH,
        "Search for files matching a glob pattern (e.g., '**/*.rs', 'src/*.txt'). Only paths inside the project root are searched. '.git' is never searched, and paths that .gitignore files leave out are skipped unless the pattern names them (a component without wildcards names a path, also right after '**'; '**' itself does not enter left-out directories). Shows at most max_results paths; lines at the end starting with [truncated], [skipped] or [adjusted] say what was cut, skipped or changed.",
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
            "Maximum number of results to return (1-1000, default: 1000)",
            false,
        )
        .with_type("number"),
    )
    // A headless review vote with read tools is given glob_search (#402).
    .with_review_read_mark(&[RecordedToolArg::Pattern, RecordedToolArg::BaseDir])
}

/// Get the tool definition for grep_search
pub fn grep_search_definition() -> ToolDefinition {
    ToolDefinition::new(
        GREP_SEARCH,
        "Search for a pattern within file contents using regex. Only paths inside the project root are searched. '.git' is never searched, and paths that .gitignore files leave out are skipped unless path or file_pattern names them (a component without wildcards names a path, also right after '**'). Each match is shown as '<path>:<line>: <text>' (with context_lines, as a '<path>:' block whose lines start with '>' for a match and ' ' for context). Shows at most 100 matches, 1000 files searched and 50000 bytes; lines at the end starting with [truncated], [skipped] or [adjusted] say what was cut, skipped or changed.",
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
            "Number of context lines before and after each match (0-10, default: 0)",
            false,
        )
        .with_type("number"),
    )
    .with_parameter(
        ToolParameter::new("case_insensitive", "Perform case-insensitive search", false)
            .with_type("boolean"),
    )
    // A headless review vote with read tools is given grep_search (#402).
    .with_review_read_mark(&[
        RecordedToolArg::Pattern,
        RecordedToolArg::Path,
        RecordedToolArg::FilePattern,
    ])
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
    let (max_results, max_results_note) = number_arg(
        "max_results",
        call.get_i64("max_results"),
        MAX_RESULTS,
        1,
        Some(MAX_RESULTS as i64),
        MAX_RESULTS,
    );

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
            Err(PathAccessError::GitDir) => {
                return ToolResult::failure(
                    GLOB_SEARCH,
                    git_dir_error(&format!("base_dir '{}'", dir)),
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
        Err(PathAccessError::GitDir) => {
            return ToolResult::failure(
                GLOB_SEARCH,
                git_dir_error(&format!("Pattern '{}'", pattern)),
            );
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
    let mut cut = false;

    for entry in entries {
        match entry {
            Ok(found) => {
                // One more path than shown: the results were cut
                if results.len() == max_results {
                    cut = true;
                    break;
                }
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

    let body = if results.is_empty() {
        "No files found matching the pattern".to_string()
    } else {
        results.join("\n")
    };
    let mut notes = Vec::new();
    if cut {
        notes.push(format!(
            "[truncated] Showing the first {} results; more paths match. Narrow `pattern` or `base_dir`.",
            max_results
        ));
    }
    let skipped = Skipped {
        unreadable: error_count,
        ..Default::default()
    };
    notes.extend(skipped.note());
    notes.extend(max_results_note);
    let output = with_notes(body, &notes);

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
    let (context_lines, context_note) = number_arg(
        "context_lines",
        call.get_i64("context_lines"),
        0,
        0,
        Some(MAX_CONTEXT_LINES),
        0,
    );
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
    let mut skipped = Skipped::default();
    let (files, files_cut) = if resolved.metadata.is_file() {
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
        (vec![(shown_path.clone(), resolved.real)], false)
    } else {
        match collect_files(root, resolved, file_pattern) {
            Ok(collected) => {
                skipped.unreadable += collected.errors;
                (collected.files, collected.cut)
            }
            Err(e) => return ToolResult::failure(GREP_SEARCH, e),
        }
    };

    // Lines of the output; every match is counted, MAX_SHOWN_MATCHES shown
    let mut out: Vec<String> = Vec::new();
    let mut total_matches = 0;
    let mut shown_matches = 0;

    for (file_display, file_path) in files {
        match fs::metadata(&file_path) {
            Ok(metadata) if metadata.len() > MAX_GREP_FILE_SIZE => {
                skipped.large += 1;
                continue;
            }
            Ok(_) => {}
            Err(_) => {
                skipped.unreadable += 1;
                continue;
            }
        }
        let content = match fs::read_to_string(&file_path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                skipped.not_utf8 += 1;
                continue;
            }
            Err(_) => {
                skipped.unreadable += 1;
                continue;
            }
        };
        let lines: Vec<&str> = content.lines().collect();
        let matched: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| regex.is_match(line))
            .map(|(index, _)| index)
            .collect();
        total_matches += matched.len();
        let shown = &matched[..matched.len().min(MAX_SHOWN_MATCHES - shown_matches)];
        shown_matches += shown.len();

        if context_lines == 0 {
            for &index in shown {
                out.push(format!("{}:{}: {}", file_display, index + 1, lines[index]));
            }
            continue;
        }
        // Nothing of this file is shown.
        if shown.is_empty() {
            continue;
        }
        // Context: matches whose ranges overlap or touch share one block.
        // A block ends before the first match that is not shown, so the
        // matches in a block are shown ones: only they are marked `>`.
        let is_match: HashSet<usize> = shown.iter().copied().collect();
        let limit = matched.get(shown.len()).copied().unwrap_or(lines.len());
        let mut blocks: Vec<(usize, usize)> = Vec::new();
        for &index in shown {
            let start = index.saturating_sub(context_lines);
            let end = index.saturating_add(context_lines + 1).min(limit);
            match blocks.last_mut() {
                Some(last) if start <= last.1 => last.1 = end,
                _ => blocks.push((start, end)),
            }
        }
        for (start, end) in blocks {
            out.push(format!("{}:", file_display));
            for (index, line) in lines.iter().enumerate().take(end).skip(start) {
                let marker = if is_match.contains(&index) { ">" } else { " " };
                out.push(format!("{}{}: {}", marker, index + 1, line));
            }
        }
    }

    let duration_ms = start.elapsed().as_millis() as u64;

    if out.is_empty() {
        out.push("No matches found".to_string());
    }
    let mut truncated = Vec::new();
    if files_cut {
        truncated.push(format!(
            "[truncated] Searched only the first {} files under '{}'; later files were not searched. Narrow the search with `path` or `file_pattern`.",
            MAX_CANDIDATE_FILES, shown_path
        ));
    }
    if total_matches > shown_matches {
        truncated.push(format!(
            "[truncated] Showing the first {} of {} matches. Narrow the search with `path`, `file_pattern` or `pattern`.",
            shown_matches, total_matches
        ));
    }
    let rest: Vec<String> = skipped.note().into_iter().chain(context_note).collect();
    let budget = MAX_OUTPUT_BYTES - notes_len(&truncated) - notes_len(&rest) - CUT_NOTE_ROOM;
    let (body, fit) = join_within(&out, budget, PartialLine::Keep);
    if fit != Fit::All {
        truncated.push(format!(
            "[truncated] Output cut at {} bytes; not all of the matches selected for output are shown. Narrow the search, or lower `context_lines`.",
            MAX_OUTPUT_BYTES
        ));
    }
    truncated.extend(rest);
    let output = with_notes(body, &truncated);

    ToolResult::success(GREP_SEARCH, output).with_metadata(ToolResultMetadata {
        duration_ms: Some(duration_ms),
        match_count: Some(total_matches),
        path: Some(shown_path),
        ..Default::default()
    })
}

/// The files [`collect_files`] found.
struct Collected {
    /// (path as walked, real path) pairs
    files: Vec<(String, PathBuf)>,
    /// More files matched than [`MAX_CANDIDATE_FILES`]
    cut: bool,
    /// Directories (or `.gitignore` files) that could not be read
    errors: usize,
}

/// Collect the files under `dir` that match `file_pattern` (default `**/*`).
///
/// The directory and the pattern are not joined into one pattern string, so
/// characters such as `[` in the directory's path are never read as
/// wildcards.
fn collect_files(
    root: &ProjectRoot,
    dir: ResolvedPath,
    file_pattern: Option<&str>,
) -> Result<Collected, ToolError> {
    let pattern = file_pattern.unwrap_or("**/*");
    let (parsed, fixed) = check_file_pattern(root, &dir.display, pattern)?;
    let scope = if parsed.has_fixed_part() {
        fixed
    } else {
        Some(dir)
    };

    let mut collected = Collected {
        files: Vec::new(),
        cut: false,
        errors: 0,
    };
    for found in ConfinedGlob::new(root, scope, parsed) {
        let found = match found {
            Ok(found) => found,
            Err(error) => {
                tracing::debug!(
                    "grep_search: cannot read '{}': {}",
                    error.path.display(),
                    error.error
                );
                collected.errors += 1;
                continue;
            }
        };
        if !found.is_file {
            continue;
        }
        if let Some(real) = found.real {
            // One more file than collected: the candidates were cut
            if collected.files.len() == MAX_CANDIDATE_FILES {
                collected.cut = true;
                break;
            }
            collected.files.push((display_string(&found.display), real));
        }
    }

    Ok(collected)
}

/// Parse `file_pattern` and resolve its fixed part under `base`, the
/// directory the pattern applies to: `grep_search`'s directory, or the
/// parent directory of its file.
///
/// Refuses a pattern that is not valid, that uses `..` after a wildcard, or
/// whose fixed part leads outside the project root or into `.git`. A fixed
/// part that cannot be resolved (a loop of symbolic links, an I/O error) is
/// the same error as for the same `path`. A single-file `path` and a
/// directory go through these same checks.
///
/// Returns the parsed pattern and `base` followed by the fixed part,
/// resolved. The resolved path is `None` when the pattern has no fixed part,
/// or when the path does not exist (nothing matches).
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
        Err(PathAccessError::GitDir) => {
            return Err(git_dir_error(&format!(
                "Search path '{}' (file_pattern '{}')",
                display_string(&fixed),
                pattern
            )));
        }
        // Nothing matches under a missing path.
        Err(PathAccessError::NotFound) => None,
        // The same error as for the same `path`, not `No matches found`.
        Err(e @ (PathAccessError::TooManyLinks | PathAccessError::Io(_))) => {
            return Err(e.to_tool_error(root, &display_string(&fixed)));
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

    // ---- #401 / #394: what the search tools leave out, and what they
    // say about what they cut ----

    /// A project root holding `files` (`(path, content)`).
    fn tree(files: &[(&str, &str)]) -> (TempDir, ProjectRoot) {
        let tmp = tempdir().unwrap();
        for (path, content) in files {
            let path = tmp.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let root = ProjectRoot::new(tmp.path()).unwrap();
        (tmp, root)
    }

    /// Write `count` files holding `content` under `base/dir`.
    fn fill(base: &Path, dir: &str, count: usize, content: &str) {
        let dir = base.join(dir);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..count {
            fs::write(dir.join(format!("f{i:05}")), content).unwrap();
        }
    }

    fn grep_call(pattern: &str, path: &str) -> ToolCall {
        ToolCall::new(GREP_SEARCH)
            .with_arg("pattern", pattern)
            .with_arg("path", path)
    }

    fn glob_call(pattern: &str) -> ToolCall {
        ToolCall::new(GLOB_SEARCH).with_arg("pattern", pattern)
    }

    fn assert_git_refused(result: &ToolResult) {
        assert!(!result.is_success(), "succeeded: {:?}", result.output());
        let error = result.error().unwrap();
        assert_eq!(error.code, "INVALID_ARGUMENT", "{}", error.message);
        assert!(error.message.contains("'.git'"), "{}", error.message);
    }

    #[test]
    fn test_grep_search_from_root_reaches_sources_past_git_and_ignored_dirs() {
        let (tmp, root) = tree(&[
            (".gitignore", "target/\n"),
            ("src/lib.rs", "fn needle() {}\n"),
            ("target/debug/out.rs", "needle in target\n"),
        ]);
        fill(tmp.path(), ".git/objects/aa", 1100, "needle in git\n");
        fill(tmp.path(), "target/debug/deps", 1100, "needle in deps\n");
        let result = execute_grep_search(&grep_call("needle", "."), &root);
        assert_eq!(lines(&result), vec!["src/lib.rs:1: fn needle() {}"]);
    }

    /// In a worktree made by `git worktree add`, `.git` is a file.
    #[test]
    fn test_search_leaves_out_git_file_of_a_worktree() {
        let (_tmp, root) = tree(&[
            (".git", "gitdir: /elsewhere/needle\n"),
            ("src/lib.rs", "fn needle() {}\n"),
        ]);
        let result = execute_grep_search(&grep_call("needle", "."), &root);
        assert_eq!(lines(&result), vec!["src/lib.rs:1: fn needle() {}"]);
        let result = execute_glob_search(&glob_call("**/*"), &root);
        assert_eq!(lines(&result), vec!["src", "src/lib.rs"]);
    }

    #[test]
    fn test_search_leaves_out_paths_ignored_by_gitignore() {
        let (_tmp, root) = tree(&[
            (".gitignore", "target/\n*.log\n!keep.log\n"),
            ("src/.gitignore", "gen/\n"),
            ("src/lib.rs", "needle\n"),
            ("src/gen/out.rs", "needle\n"),
            ("target/out.rs", "needle\n"),
            ("debug.log", "needle\n"),
            ("keep.log", "needle\n"),
        ]);
        let result = execute_glob_search(&glob_call("**/*"), &root);
        assert_eq!(
            lines(&result),
            vec![
                ".gitignore",
                "keep.log",
                "src",
                "src/.gitignore",
                "src/lib.rs"
            ]
        );
        let result = execute_grep_search(&grep_call("needle", "."), &root);
        assert_eq!(
            lines(&result),
            vec!["keep.log:1: needle", "src/lib.rs:1: needle"]
        );
        // From a subdirectory, the root's rules and the directory's own apply
        let result = execute_grep_search(&grep_call("needle", "src"), &root);
        assert_eq!(lines(&result), vec!["src/lib.rs:1: needle"]);
    }

    /// Paths that `.gitignore` leaves out are read when an argument names
    /// them; below a named ignored directory the rules are not applied.
    #[test]
    fn test_search_reads_ignored_paths_when_named() {
        let (_tmp, root) = tree(&[
            (".gitignore", "target/\nout/**\n"),
            ("target/debug/a.txt", "needle\n"),
            ("target/debug/b.log", "needle\n"),
            ("out/gen/c.txt", "needle\n"),
            ("src/target/x.txt", "needle\n"),
        ]);
        let glob = |pattern: &str| lines(&execute_glob_search(&glob_call(pattern), &root));
        assert_eq!(glob("target/**/*.txt"), vec!["target/debug/a.txt"]);
        assert_eq!(glob("target"), vec!["target"]);
        assert_eq!(glob("*/target/*.txt"), vec!["src/target/x.txt"]);
        assert_eq!(
            glob("**/*.txt"),
            vec!["No files found matching the pattern"]
        );
        let grep = |path: &str| lines(&execute_grep_search(&grep_call("needle", path), &root));
        assert_eq!(
            grep("target"),
            vec![
                "target/debug/a.txt:1: needle",
                "target/debug/b.log:1: needle"
            ]
        );
        assert_eq!(grep("out/gen"), vec!["out/gen/c.txt:1: needle"]);
        assert_eq!(
            grep("target/debug/a.txt"),
            vec!["target/debug/a.txt:1: needle"]
        );
    }

    /// `.git` is refused when an argument names it, and left out without an
    /// error when a wildcard matches it.
    #[test]
    fn test_search_refuses_arguments_naming_git() {
        let (tmp, root) = tree(&[
            (".git/config", "needle\n"),
            ("sub/.git/config", "needle\n"),
            ("src/lib.rs", "needle\n"),
        ]);
        let absolute = format!("{}/.git/*", tmp.path().display());
        for (pattern, base_dir) in [
            (".git/*", None),
            (".git", None),
            ("src/../.git/*", None),
            ("*/.git/config", None),
            ("**/.git", None),
            (absolute.as_str(), None),
            ("*", Some(".git")),
            ("*", Some("sub/.git")),
            ("/*", Some(".git")),
        ] {
            let mut call = glob_call(pattern);
            if let Some(base_dir) = base_dir {
                call = call.with_arg("base_dir", base_dir);
            }
            assert_git_refused(&execute_glob_search(&call, &root));
        }
        for (path, file_pattern) in [
            (".git", None),
            (".git/config", None),
            ("sub/.git", None),
            (".", Some(".git/*")),
            (".", Some("*/.git/*")),
            ("src/lib.rs", Some("../.git/*")),
        ] {
            let mut call = grep_call("needle", path);
            if let Some(file_pattern) = file_pattern {
                call = call.with_arg("file_pattern", file_pattern);
            }
            assert_git_refused(&execute_grep_search(&call, &root));
        }
        let result = execute_glob_search(&glob_call(".*"), &root);
        assert_eq!(lines(&result), vec!["No files found matching the pattern"]);
        let result = execute_glob_search(&glob_call("*/.g*"), &root);
        assert_eq!(lines(&result), vec!["No files found matching the pattern"]);
    }

    /// A symbolic link whose target is inside `.git` is left out of a walk
    /// and refused when named.
    #[cfg(unix)]
    #[test]
    fn test_search_treats_symlinks_into_git_like_git() {
        use std::os::unix::fs::symlink;
        let (tmp, root) = tree(&[(".git/config", "needle\n"), ("src/lib.rs", "needle\n")]);
        symlink(".git/config", tmp.path().join("cfg")).unwrap();
        symlink(".git", tmp.path().join("gitlink")).unwrap();
        let result = execute_glob_search(&glob_call("**/*"), &root);
        assert_eq!(lines(&result), vec!["src", "src/lib.rs"]);
        let result = execute_grep_search(&grep_call("needle", "."), &root);
        assert_eq!(lines(&result), vec!["src/lib.rs:1: needle"]);
        assert_git_refused(&execute_grep_search(&grep_call("needle", "cfg"), &root));
        assert_git_refused(&execute_grep_search(&grep_call("needle", "gitlink"), &root));
        assert_git_refused(&execute_glob_search(&glob_call("gitlink/*"), &root));
        let call = glob_call("*").with_arg("base_dir", "gitlink");
        assert_git_refused(&execute_glob_search(&call, &root));
    }

    /// Issue #400's plan C: a tree without `.git`, a worktree's tree (`.git`
    /// is a file) and a checkout (`.git` is a directory) give the same
    /// results from the same `.gitignore`.
    #[test]
    fn test_search_results_do_not_depend_on_the_git_entry() {
        let files = [
            (".gitignore", "target/\n"),
            ("src/lib.rs", "needle\n"),
            ("target/out.rs", "needle\n"),
        ];
        let mut seen = Vec::new();
        for git in ["none", "file", "dir"] {
            let (tmp, root) = tree(&files);
            match git {
                "file" => fs::write(tmp.path().join(".git"), "gitdir: x\n").unwrap(),
                "dir" => fill(tmp.path(), ".git/objects", 3, "needle\n"),
                _ => {}
            }
            let glob = lines(&execute_glob_search(&glob_call("**/*"), &root));
            let grep = lines(&execute_grep_search(&grep_call("needle", "."), &root));
            seen.push((glob, grep));
        }
        assert_eq!(seen[0].0, vec![".gitignore", "src", "src/lib.rs"]);
        assert_eq!(seen[0].1, vec!["src/lib.rs:1: needle"]);
        assert_eq!(seen[1], seen[0]);
        assert_eq!(seen[2], seen[0]);
    }

    #[test]
    fn test_glob_search_says_when_it_stops_before_the_end() {
        let (_tmp, root) = tree(&[("a.txt", ""), ("b.txt", ""), ("c.txt", "")]);
        let glob = |max: i64| {
            let call = glob_call("*.txt").with_arg("max_results", max);
            lines(&execute_glob_search(&call, &root))
        };
        // Exactly the limit: nothing was left out
        assert_eq!(glob(3), vec!["a.txt", "b.txt", "c.txt"]);
        let out = glob(2);
        assert_eq!(out.len(), 3, "{out:?}");
        assert_eq!(out[..2], ["a.txt", "b.txt"]);
        assert!(
            out[2].starts_with("[truncated] Showing the first 2 results"),
            "{out:?}"
        );
        let out = glob(0);
        assert_eq!(out[..3], ["a.txt", "b.txt", "c.txt"]);
        assert!(out[3].starts_with("[adjusted] max_results 0"), "{out:?}");
    }

    #[test]
    fn test_grep_search_says_when_it_stops_collecting_files() {
        // Exactly 1000 candidate files: all are searched, no note
        let (tmp, root) = tree(&[]);
        fill(tmp.path(), "src", 1000, "nothing here\n");
        let result = execute_grep_search(&grep_call("needle", "."), &root);
        assert_eq!(lines(&result), vec!["No matches found"]);
        // One more: the note is kept after the `No matches found` line
        fs::write(tmp.path().join("src/zz_last"), "needle\n").unwrap();
        let out = lines(&execute_grep_search(&grep_call("needle", "."), &root));
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0], "No matches found");
        assert!(
            out[1].starts_with("[truncated] Searched only the first 1000 files"),
            "{out:?}"
        );
    }

    #[test]
    fn test_grep_search_shows_up_to_100_matches_and_counts_all() {
        let (_tmp, root) = tree(&[("a.txt", &"needle\n".repeat(100))]);
        let result = execute_grep_search(&grep_call("needle", "a.txt"), &root);
        let out = lines(&result);
        assert_eq!(out.len(), 100);
        assert!(out.iter().all(|line| line.starts_with("a.txt:")));
        assert_eq!(result.metadata.match_count, Some(100));

        let (_tmp, root) = tree(&[("a.txt", &"needle\n".repeat(101))]);
        let result = execute_grep_search(&grep_call("needle", "a.txt"), &root);
        let out = lines(&result);
        assert_eq!(out.len(), 101);
        assert!(
            out[100].starts_with("[truncated] Showing the first 100 of 101 matches"),
            "{}",
            out[100]
        );
        assert_eq!(result.metadata.match_count, Some(101));
    }

    /// Long lines of multi-byte characters around overlapping matches: the
    /// output, notes included, stays within the limit.
    #[test]
    fn test_grep_search_output_stays_within_the_limit() {
        let long = "あ".repeat(3000);
        let mut content = String::new();
        for i in 0..40 {
            content.push_str(&format!("{long}\n"));
            if i % 2 == 0 {
                content.push_str(&format!("needle {long}\n"));
            }
        }
        let (_tmp, root) = tree(&[("big.txt", &content)]);
        let call = grep_call("needle", "big.txt").with_arg("context_lines", 3i64);
        let result = execute_grep_search(&call, &root);
        let out = lines(&result);
        let total: usize = out.iter().map(|line| line.len() + 1).sum::<usize>() - 1;
        assert!(total <= 50_000, "{total}");
        assert!(
            out.last()
                .unwrap()
                .starts_with("[truncated] Output cut at 50000 bytes"),
            "{:?}",
            out.last()
        );
        assert_eq!(result.metadata.match_count, Some(20));
    }

    #[test]
    fn test_grep_search_keeps_context_lines_in_range() {
        let content: String = (1..=60)
            .map(|n| match n {
                30 => "needle\n".to_string(),
                _ => format!("line {n}\n"),
            })
            .collect();
        let (_tmp, root) = tree(&[("a.txt", &content)]);
        let grep = |context: i64| {
            let call = grep_call("needle", "a.txt").with_arg("context_lines", context);
            lines(&execute_grep_search(&call, &root))
        };
        let out = grep(50);
        assert_eq!(out[0], "a.txt:");
        assert_eq!(out[1], " 20: line 20");
        assert_eq!(out[11], ">30: needle");
        assert_eq!(out[21], " 40: line 40");
        assert!(
            out[22].starts_with("[adjusted] context_lines 50"),
            "{out:?}"
        );
        assert_eq!(out.len(), 23);
        let out = grep(-1);
        assert_eq!(out[0], "a.txt:30: needle");
        assert!(out[1].starts_with("[adjusted] context_lines -1"), "{out:?}");
    }

    /// Matches in nearby lines share one block.
    #[test]
    fn test_grep_search_merges_overlapping_context() {
        let (_tmp, root) = tree(&[("a.txt", "a\nneedle 1\nb\nneedle 2\nc\nd\ne\nf\nneedle 3\n")]);
        let call = grep_call("needle", "a.txt").with_arg("context_lines", 1i64);
        let out = lines(&execute_grep_search(&call, &root));
        assert_eq!(
            out,
            vec![
                "a.txt:",
                " 1: a",
                ">2: needle 1",
                " 3: b",
                ">4: needle 2",
                " 5: c",
                "a.txt:",
                " 8: f",
                ">9: needle 3",
            ]
        );
    }

    #[test]
    fn test_grep_search_says_which_files_it_skipped() {
        let (tmp, root) = tree(&[("a.txt", "needle\n")]);
        fs::write(tmp.path().join("b.bin"), [0xff, 0xfe, b'n']).unwrap();
        fs::write(tmp.path().join("c.txt"), "needle\n".repeat(800_000)).unwrap();
        let out = lines(&execute_grep_search(&grep_call("needle", "."), &root));
        assert_eq!(
            out,
            vec![
                "a.txt:1: needle",
                "[skipped] 1 file larger than 5 MB, 1 file that is not UTF-8 text.",
            ]
        );
        let out = lines(&execute_grep_search(&grep_call("needle", "c.txt"), &root));
        assert_eq!(
            out,
            vec!["No matches found", "[skipped] 1 file larger than 5 MB."]
        );
    }

    // ---- PR #404 review: `.git` in any ASCII case, links through `.git`,
    // file_pattern errors, context past the shown matches, and fixed names
    // after `**` ----

    fn read_file(root: &ProjectRoot, path: &str) -> ToolResult {
        use crate::tools::file::{READ_FILE, execute_read_file};
        execute_read_file(&ToolCall::new(READ_FILE).with_arg("path", path), root)
    }

    /// `.git` is compared without regard to ASCII case: on a
    /// case-insensitive file system `.GIT/config` opens `.git/config`.
    #[test]
    fn test_search_treats_git_in_any_ascii_case_like_git() {
        let (_tmp, root) = tree(&[
            (".GIT/config", "needle\n"),
            ("sub/.Git/config", "needle\n"),
            ("src/lib.rs", "needle\n"),
        ]);
        for path in [
            ".GIT/config",
            ".GIT",
            "sub/.Git/config",
            "src/../.gIt/config",
        ] {
            assert_git_refused(&read_file(&root, path));
        }
        for (path, file_pattern) in [
            (".GIT", None),
            ("sub/.Git/config", None),
            (".", Some(".GIT/*")),
            (".", Some("*/.Git/*")),
        ] {
            let mut call = grep_call("needle", path);
            if let Some(file_pattern) = file_pattern {
                call = call.with_arg("file_pattern", file_pattern);
            }
            assert_git_refused(&execute_grep_search(&call, &root));
        }
        for (pattern, base_dir) in [
            (".GIT/*", None),
            ("*/.Git/config", None),
            ("**/.gIt", None),
            ("*", Some(".GIT")),
            ("*", Some("sub/.Git")),
        ] {
            let mut call = glob_call(pattern);
            if let Some(base_dir) = base_dir {
                call = call.with_arg("base_dir", base_dir);
            }
            assert_git_refused(&execute_glob_search(&call, &root));
        }
        let result = execute_glob_search(&glob_call("**/*"), &root);
        assert_eq!(lines(&result), vec!["src", "src/lib.rs", "sub"]);
        let result = execute_grep_search(&grep_call("needle", "."), &root);
        assert_eq!(lines(&result), vec!["src/lib.rs:1: needle"]);
    }

    /// A symbolic link whose target goes through `.git` is treated like
    /// `.git` even when `.git` is itself a link (the real path is then
    /// outside `.git`). `gitdata/` is not named `.git`, so it is read under
    /// its own name.
    #[cfg(unix)]
    #[test]
    fn test_search_refuses_symlinks_whose_target_goes_through_git() {
        use std::os::unix::fs::symlink;
        for git in [".git", ".GIT"] {
            let (tmp, root) = tree(&[("gitdata/config", "needle\n"), ("src/a.txt", "needle\n")]);
            symlink("gitdata", tmp.path().join(git)).unwrap();
            symlink(format!("{git}/config"), tmp.path().join("cfg")).unwrap();
            assert_git_refused(&read_file(&root, "cfg"));
            assert_git_refused(&execute_grep_search(&grep_call("needle", "cfg"), &root));
            let result = execute_glob_search(&glob_call("**/*"), &root);
            assert_eq!(
                lines(&result),
                vec!["gitdata", "gitdata/config", "src", "src/a.txt"],
                "{git}"
            );
            let result = execute_grep_search(&grep_call("needle", "."), &root);
            assert_eq!(
                lines(&result),
                vec!["gitdata/config:1: needle", "src/a.txt:1: needle"],
                "{git}"
            );
        }
    }

    /// A symbolic link to a missing path inside `.git` is refused as `.git`,
    /// not reported as missing, and is left out of a walk.
    #[cfg(unix)]
    #[test]
    fn test_search_refuses_symlinks_to_missing_paths_in_git() {
        use std::os::unix::fs::symlink;
        let (tmp, root) = tree(&[(".git/config", "needle\n"), ("src/a.txt", "needle\n")]);
        symlink(".git/missing", tmp.path().join("gone")).unwrap();
        assert_git_refused(&read_file(&root, "gone"));
        assert_git_refused(&execute_grep_search(&grep_call("needle", "gone"), &root));
        let result = execute_glob_search(&glob_call("*"), &root);
        assert_eq!(lines(&result), vec!["src"]);
    }

    /// A link target whose `..` leaves `.git` again never touches `.git`:
    /// it is read as the path it resolves to.
    #[cfg(unix)]
    #[test]
    fn test_symlink_target_leaving_git_by_parent_dir_is_read() {
        use std::os::unix::fs::symlink;
        let (tmp, root) = tree(&[(".git/config", "x\n"), ("src/a.txt", "needle\n")]);
        symlink(".git/../src/a.txt", tmp.path().join("ok")).unwrap();
        assert_eq!(lines(&read_file(&root, "ok")), vec!["1\tneedle"]);
        let result = execute_grep_search(&grep_call("needle", "ok"), &root);
        assert_eq!(lines(&result), vec!["ok:1: needle"]);
    }

    /// A `file_pattern` whose fixed part cannot be resolved (a loop of
    /// links) is an error, like the same `path`, not `No matches found`.
    #[cfg(unix)]
    #[test]
    fn test_grep_search_refuses_file_pattern_through_a_link_loop() {
        use std::os::unix::fs::symlink;
        let (tmp, root) = tree(&[("src/lib.rs", "needle\n")]);
        symlink("loop", tmp.path().join("loop")).unwrap();
        let path_error = execute_grep_search(&grep_call("needle", "loop"), &root);
        let path_code = path_error.error().unwrap().code.to_string();
        for (path, file_pattern) in [(".", "loop/*.rs"), ("src/lib.rs", "../loop/*.rs")] {
            let call = grep_call("needle", path).with_arg("file_pattern", file_pattern);
            let result = execute_grep_search(&call, &root);
            assert!(
                !result.is_success(),
                "{file_pattern}: {:?}",
                result.output()
            );
            let error = result.error().unwrap();
            assert_eq!(error.code.to_string(), path_code, "{}", error.message);
            assert!(
                error.message.contains("symbolic links") && error.message.contains("loop"),
                "{}",
                error.message
            );
        }
    }

    /// A `file_pattern` whose fixed part does not exist matches nothing.
    #[test]
    fn test_grep_search_file_pattern_in_missing_dir_matches_nothing() {
        let (_tmp, root) = tree(&[("src/lib.rs", "needle\n")]);
        let call = grep_call("needle", ".").with_arg("file_pattern", "missing/*.rs");
        let result = execute_grep_search(&call, &root);
        assert_eq!(lines(&result), vec!["No matches found"]);
    }

    /// With context, a block ends before the first match that is not shown:
    /// the `>` lines are the shown matches, as many as the note says.
    #[test]
    fn test_grep_search_context_leaves_out_matches_not_shown() {
        let (_tmp, root) = tree(&[("a.txt", &"needle\n".repeat(101))]);
        let call = grep_call("needle", "a.txt").with_arg("context_lines", 1i64);
        let result = execute_grep_search(&call, &root);
        let out = lines(&result);
        let marked = out.iter().filter(|line| line.starts_with('>')).count();
        assert_eq!(marked, 100, "{:?}", &out[out.len() - 3..]);
        assert!(!out.iter().any(|line| line.contains("101: needle")));
        assert_eq!(
            out.last().unwrap(),
            "[truncated] Showing the first 100 of 101 matches. Narrow the search with `path`, `file_pattern` or `pattern`."
        );
        assert_eq!(result.metadata.match_count, Some(101));
    }

    /// With context, no line of a file whose matches are not shown is shown.
    #[test]
    fn test_grep_search_context_shows_nothing_of_a_file_past_100_matches() {
        let (_tmp, root) = tree(&[
            ("a.txt", &"needle\n".repeat(100)),
            ("b.txt", "before\nneedle\nafter\n"),
        ]);
        let call = grep_call("needle", ".").with_arg("context_lines", 1i64);
        let result = execute_grep_search(&call, &root);
        let out = lines(&result);
        let marked = out.iter().filter(|line| line.starts_with('>')).count();
        assert_eq!(marked, 100);
        assert!(!out.iter().any(|line| line.starts_with("b.txt")), "{out:?}");
        assert_eq!(
            out.last().unwrap(),
            "[truncated] Showing the first 100 of 101 matches. Narrow the search with `path`, `file_pattern` or `pattern`."
        );
    }

    /// A fixed name after `**` names the path, as a fixed name elsewhere in
    /// the pattern does: it is not left out when `.gitignore` leaves it
    /// out, and no rules apply below it. `**` itself does not walk into a
    /// directory that the rules leave out (`build/`).
    #[test]
    fn test_search_names_a_fixed_name_after_double_star() {
        let (_tmp, root) = tree(&[
            (".gitignore", "target/\nbuild/\n*.env\n"),
            ("target/a.txt", "needle\n"),
            ("src/target/a.txt", "needle\n"),
            ("src/target/deep/b.txt", "needle\n"),
            ("build/target/x.txt", "needle\n"),
            ("conf/secret.env", "needle\n"),
            ("src/lib.txt", "needle\n"),
        ]);
        let glob = |pattern: &str| lines(&execute_glob_search(&glob_call(pattern), &root));
        assert_eq!(
            glob("**/target/*.txt"),
            vec!["src/target/a.txt", "target/a.txt"]
        );
        assert_eq!(
            glob("**/target/**/*.txt"),
            vec!["src/target/a.txt", "src/target/deep/b.txt", "target/a.txt"]
        );
        assert_eq!(glob("**/secret.env"), vec!["conf/secret.env"]);
        let call = grep_call("needle", ".").with_arg("file_pattern", "**/target/*.txt");
        assert_eq!(
            lines(&execute_grep_search(&call, &root)),
            vec!["src/target/a.txt:1: needle", "target/a.txt:1: needle"]
        );
    }

    /// `**` does not expand into a left-out directory that a fixed name
    /// after it names: `target/target/a.txt` would need `**` to walk into
    /// `target/`.
    #[test]
    fn test_double_star_does_not_expand_into_a_named_left_out_dir() {
        let (_tmp, root) = tree(&[
            (".gitignore", "target/\n"),
            ("target/a.txt", "needle\n"),
            ("target/target/a.txt", "needle\n"),
        ]);
        let result = execute_glob_search(&glob_call("**/target/*.txt"), &root);
        assert_eq!(lines(&result), vec!["target/a.txt"]);
    }

    /// When the byte limit cuts the output, its note says that not all of
    /// the selected matches are shown; the note on the selected matches
    /// stays as it is.
    #[test]
    fn test_grep_search_says_when_the_byte_limit_hides_selected_matches() {
        let line = format!("needle {}\n", "x".repeat(2000));
        let (_tmp, root) = tree(&[("wide.txt", &line.repeat(101))]);
        let result = execute_grep_search(&grep_call("needle", "wide.txt"), &root);
        let out = lines(&result);
        let (last, rest) = out.split_last().unwrap();
        assert_eq!(
            last,
            "[truncated] Output cut at 50000 bytes; not all of the matches selected for output are shown. Narrow the search, or lower `context_lines`."
        );
        assert!(last.len() <= CUT_NOTE_ROOM, "{}", last.len());
        assert_eq!(
            rest.last().unwrap(),
            "[truncated] Showing the first 100 of 101 matches. Narrow the search with `path`, `file_pattern` or `pattern`."
        );
        assert!(rest.iter().filter(|l| l.starts_with("wide.txt:")).count() < 100);
    }

    /// A `.gitignore` that cannot be located (a link to itself) is reported
    /// as a path that could not be read, and the walk goes on as if the
    /// directory had no rules; also when it is above the walk's start.
    #[cfg(unix)]
    #[test]
    fn test_search_reports_gitignore_that_cannot_be_located() {
        use std::os::unix::fs::symlink;
        let (tmp, root) = tree(&[
            ("src/lib.rs", "needle\n"),
            ("sub/a.txt", "needle\n"),
            ("sub/deep/b.txt", "needle\n"),
        ]);
        symlink(".gitignore", tmp.path().join("sub/.gitignore")).unwrap();
        let note = "[skipped] 1 path that could not be read.";
        let result = execute_grep_search(&grep_call("needle", "."), &root);
        assert_eq!(
            lines(&result),
            vec![
                "src/lib.rs:1: needle",
                "sub/a.txt:1: needle",
                "sub/deep/b.txt:1: needle",
                note,
            ]
        );
        let result = execute_glob_search(&glob_call("**/*"), &root);
        assert_eq!(
            lines(&result),
            vec![
                "src",
                "src/lib.rs",
                "sub",
                "sub/.gitignore",
                "sub/a.txt",
                "sub/deep",
                "sub/deep/b.txt",
                note,
            ]
        );
        let result = execute_grep_search(&grep_call("needle", "sub/deep"), &root);
        assert_eq!(lines(&result), vec!["sub/deep/b.txt:1: needle", note]);
    }
}
