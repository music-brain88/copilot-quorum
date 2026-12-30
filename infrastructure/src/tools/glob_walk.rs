//! Glob search confined to the project root (Issue #372).
//!
//! `glob::glob()` follows symbolic links into any directory and cannot be
//! told where not to descend. [`ConfinedGlob`] walks the directories itself
//! and matches each path component with [`glob::Pattern`]. The walk is a port
//! of `glob` 0.3.3's `Paths` iterator (`Paths::next` and `fill_todo`), so the
//! matching rules and the order of results stay the same:
//!
//! - a pattern is split at `/` and each component is matched against one
//!   file name, so `*` does not cross `/`; `**` (a whole component) matches
//!   any number of directories;
//! - `*` also matches names that start with `.`;
//! - results come depth first, in byte order of file names at each level.
//!
//! What differs from `glob::glob()`:
//!
//! - every directory entry goes through [`ProjectRoot::locate`]; an entry that
//!   leads outside the root (a symbolic link to an outside path) is left out
//!   of the results, and the walk never reads an outside directory;
//! - `**` does not descend into a directory whose real path is already on
//!   the way down (a symbolic link loop), so the walk always ends;
//! - wildcards never match the special entries `.` and `..` (`glob` adds them
//!   for components that start with `.`, such as `.*`);
//! - the pattern's fixed part (the components before the first wildcard) is
//!   resolved lexically with the base path by the caller ([`SearchPattern`]),
//!   and `..` after the first wildcard is refused.

use super::project_root::{PathAccessError, ProjectRoot, ResolvedPath};
use glob::{MatchOptions, Pattern, PatternError};
use quorum_domain::tool::value_objects::ToolError;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Characters that start a wildcard in a glob pattern.
const WILDCARDS: [char; 3] = ['*', '?', '['];

/// `todo` index of a path that is already known to match.
const DONE: usize = usize::MAX;

/// A search pattern split into its fixed part and its wildcard part.
#[derive(Debug)]
pub(crate) struct SearchPattern {
    /// The pattern started with `/`.
    absolute: bool,
    /// Components before the first wildcard (may include `.`, `..` and
    /// empty components).
    fixed: Vec<String>,
    /// Components from the first wildcard on.
    parts: Vec<Part>,
    /// The pattern ended with `/`: only directories match.
    require_dir: bool,
}

#[derive(Debug)]
struct Part {
    pattern: Pattern,
    has_metachars: bool,
    recursive: bool,
}

/// Why a search pattern is refused.
#[derive(Debug)]
pub(crate) enum PatternIssue {
    /// Not a valid glob pattern.
    Invalid(PatternError),
    /// `..` after the first wildcard.
    ParentAfterWildcard,
}

impl PatternIssue {
    pub(crate) fn to_tool_error(&self, pattern: &str, root: &ProjectRoot) -> ToolError {
        match self {
            Self::Invalid(error) => {
                ToolError::invalid_argument(format!("Invalid glob pattern: {}", error))
            }
            Self::ParentAfterWildcard => ToolError::invalid_argument(format!(
                "Pattern '{}' uses '..' after a wildcard, which could lead outside the project \
                 root '{}'. Use '..' only before the first wildcard (*, ?, [) and keep the path \
                 inside the project root.",
                pattern,
                root.display()
            )),
        }
    }
}

impl SearchPattern {
    /// Parse a pattern.
    ///
    /// With `allow_absolute`, a leading `/` makes the pattern absolute
    /// (`glob_search`'s `pattern`). Without it, a leading `/` is an empty
    /// component and the pattern stays relative to its base (`grep_search`'s
    /// `file_pattern`, as before).
    pub(crate) fn parse(pattern: &str, allow_absolute: bool) -> Result<Self, PatternIssue> {
        Pattern::new(pattern).map_err(PatternIssue::Invalid)?;
        let (absolute, rest) = match pattern.strip_prefix(std::path::is_separator) {
            Some(rest) if allow_absolute => (true, rest),
            Some(_) | None => (false, pattern),
        };
        let components: Vec<&str> = rest.split_terminator(std::path::is_separator).collect();
        let first_wildcard = components
            .iter()
            .position(|component| component.contains(WILDCARDS))
            .unwrap_or(components.len());
        let (fixed, wild) = components.split_at(first_wildcard);

        let mut parts = Vec::with_capacity(wild.len());
        for component in wild {
            if *component == ".." {
                return Err(PatternIssue::ParentAfterWildcard);
            }
            parts.push(Part {
                pattern: Pattern::new(component).map_err(PatternIssue::Invalid)?,
                has_metachars: component.contains(WILDCARDS),
                recursive: *component == "**",
            });
        }

        Ok(Self {
            absolute,
            fixed: fixed
                .iter()
                .map(|component| component.to_string())
                .collect(),
            parts,
            require_dir: pattern.ends_with(std::path::is_separator),
        })
    }

    pub(crate) fn is_absolute(&self) -> bool {
        self.absolute
    }

    pub(crate) fn has_fixed_part(&self) -> bool {
        !self.fixed.is_empty()
    }

    /// `base` followed by the fixed part: the directory the walk starts from
    /// (or, for a pattern without wildcards, the only candidate). The caller
    /// resolves it with [`ProjectRoot::resolve`].
    pub(crate) fn fixed_path(&self, base: &Path) -> PathBuf {
        let mut path = base.to_path_buf();
        for component in &self.fixed {
            path.push(component);
        }
        path
    }
}

/// A path found by the walk.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    /// The path as walked: the base as given, then the names on the way
    /// (symbolic link names included). Empty for the root given as a
    /// relative path.
    pub(crate) display: PathBuf,
    /// Real path inside the root; `None` for a dangling symbolic link (or an
    /// entry that cannot be examined) inside the root.
    pub(crate) real: Option<PathBuf>,
    pub(crate) is_dir: bool,
    pub(crate) is_file: bool,
    /// Real paths of the directories above this node in the walk.
    ancestors: Option<Rc<Ancestor>>,
}

#[derive(Debug)]
struct Ancestor {
    real: PathBuf,
    parent: Option<Rc<Ancestor>>,
}

impl Node {
    fn from_resolved(resolved: ResolvedPath) -> Self {
        Self {
            display: resolved.display,
            is_dir: resolved.metadata.is_dir(),
            is_file: resolved.metadata.is_file(),
            real: Some(resolved.real),
            ancestors: None,
        }
    }

    /// Whether this directory's real path is already on the way down.
    fn is_in_loop(&self) -> bool {
        let Some(real) = &self.real else {
            return false;
        };
        let mut ancestor = self.ancestors.as_deref();
        while let Some(current) = ancestor {
            if current.real == *real {
                return true;
            }
            ancestor = current.parent.as_deref();
        }
        false
    }

    /// The ancestor chain for this node's children: this directory, then
    /// its own ancestors.
    fn child_ancestors(&self) -> Option<Rc<Ancestor>> {
        match &self.real {
            Some(real) => Some(Rc::new(Ancestor {
                real: real.clone(),
                parent: self.ancestors.clone(),
            })),
            None => self.ancestors.clone(),
        }
    }

    /// The same node shown with `suffix` appended (`.` or an empty component).
    fn with_suffix(&self, suffix: &str) -> Self {
        Self {
            display: self.display.join(suffix),
            ..self.clone()
        }
    }
}

/// A directory that could not be read during the walk.
#[derive(Debug)]
pub(crate) struct WalkError {
    pub(crate) path: PathBuf,
    pub(crate) error: io::Error,
}

/// What a directory entry (or a literal name in a directory) leads to.
enum Entry {
    Found {
        real: PathBuf,
        metadata: fs::Metadata,
    },
    /// A symbolic link inside the root whose target is missing (or that
    /// cannot be followed). Listed, like `glob` does, but not a directory.
    Dangling,
    Missing,
    /// Leads outside the root: left out.
    Outside,
}

type TodoItem = Result<(Node, usize), WalkError>;

struct Walker<'r> {
    root: &'r ProjectRoot,
    todo: Vec<TodoItem>,
    /// Real paths of the directories read, in order (tests check that no
    /// outside directory is read).
    #[cfg(test)]
    read_dirs: Vec<PathBuf>,
}

/// Iterator over the paths that match a [`SearchPattern`] inside the root.
pub(crate) struct ConfinedGlob<'r> {
    parts: Vec<Part>,
    require_dir: bool,
    scope: Option<Node>,
    walker: Walker<'r>,
}

impl<'r> ConfinedGlob<'r> {
    /// Start a walk at `scope`, the resolved [`SearchPattern::fixed_path`].
    /// `None` means the fixed path does not exist: nothing matches.
    pub(crate) fn new(
        root: &'r ProjectRoot,
        scope: Option<ResolvedPath>,
        pattern: SearchPattern,
    ) -> Self {
        Self {
            parts: pattern.parts,
            require_dir: pattern.require_dir,
            scope: scope.map(Node::from_resolved),
            walker: Walker {
                root,
                todo: Vec::new(),
                #[cfg(test)]
                read_dirs: Vec::new(),
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn read_dirs(&self) -> &[PathBuf] {
        &self.walker.read_dirs
    }
}

impl Iterator for ConfinedGlob<'_> {
    type Item = Result<Node, WalkError>;

    /// Port of `glob::Paths::next`.
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(scope) = self.scope.take() {
            if self.parts.is_empty() {
                // No wildcard: the fixed path is the only candidate.
                if self.require_dir && !scope.is_dir {
                    return None;
                }
                return Some(Ok(scope));
            }
            self.walker.fill_todo(&self.parts, 0, &scope);
        }

        let last = self.parts.len().checked_sub(1)?;
        loop {
            let (node, mut idx) = match self.walker.todo.pop()? {
                Ok(pair) => pair,
                Err(error) => return Some(Err(error)),
            };

            if idx == DONE {
                if self.require_dir && !node.is_dir {
                    continue;
                }
                return Some(Ok(node));
            }

            if self.parts[idx].recursive {
                let mut next = idx;
                // collapse consecutive recursive patterns
                while next + 1 < self.parts.len() && self.parts[next + 1].recursive {
                    next += 1;
                }

                if node.is_dir {
                    // A directory already on the way down is a loop: it still
                    // matches, but its contents are not walked again.
                    if !node.is_in_loop() {
                        self.walker.fill_todo(&self.parts, next, &node);
                    }
                    if next == last {
                        return Some(Ok(node));
                    }
                    idx = next + 1;
                } else if next == last {
                    continue;
                } else {
                    idx = next + 1;
                }
            }

            let name = match node.display.file_name().and_then(OsStr::to_str) {
                Some(name) => name,
                // Like `glob`, names that are not UTF-8 are not matched.
                None => continue,
            };
            if self.parts[idx]
                .pattern
                .matches_with(name, MatchOptions::new())
            {
                if idx == last {
                    if !self.require_dir || node.is_dir {
                        return Some(Ok(node));
                    }
                } else {
                    self.walker.fill_todo(&self.parts, idx + 1, &node);
                }
            }
        }
    }
}

impl Walker<'_> {
    /// Port of `glob`'s `fill_todo`: push the candidates for `parts[idx]`
    /// under `node`.
    fn fill_todo(&mut self, parts: &[Part], idx: usize, node: &Node) {
        let part = &parts[idx];
        match (part.has_metachars, node.is_dir) {
            (false, _) => {
                let literal = part.pattern.as_str();
                match literal {
                    // `.` (and an empty component from `//`) stay in the
                    // same directory.
                    "." | "" => {
                        if node.is_dir {
                            self.add(parts, idx, node.with_suffix(literal));
                        }
                    }
                    name => {
                        let Some(dir) = node.real.as_deref() else {
                            return;
                        };
                        let name = OsStr::new(name);
                        let found = match self.classify(dir, name) {
                            Entry::Found { real, metadata } => Some((real, metadata)),
                            Entry::Dangling => None,
                            Entry::Missing | Entry::Outside => return,
                        };
                        let child = child_node(node, name, found, node.child_ancestors());
                        self.add(parts, idx, child);
                    }
                }
            }
            (true, true) => self.push_children(idx, node),
            (true, false) => {
                // not a directory, nothing more to find
            }
        }
    }

    fn add(&mut self, parts: &[Part], idx: usize, next: Node) {
        if idx + 1 == parts.len() {
            self.todo.push(Ok((next, DONE)));
        } else {
            self.fill_todo(parts, idx + 1, &next);
        }
    }

    /// Read `node`'s directory and push its entries (in reverse name order,
    /// so they pop in name order) with index `idx`.
    fn push_children(&mut self, idx: usize, node: &Node) {
        let Some(dir) = node.real.as_deref() else {
            return;
        };
        #[cfg(test)]
        self.read_dirs.push(dir.to_path_buf());

        let names = fs::read_dir(dir).and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()
        });
        let names = match names {
            Ok(names) => names,
            Err(error) => {
                self.todo.push(Err(WalkError {
                    path: node.display.clone(),
                    error,
                }));
                return;
            }
        };

        let ancestors = node.child_ancestors();
        let mut children: Vec<Node> = names
            .iter()
            .filter_map(|name| {
                let found = match self.classify(dir, name) {
                    Entry::Found { real, metadata } => Some((real, metadata)),
                    Entry::Dangling => None,
                    Entry::Missing | Entry::Outside => return None,
                };
                Some(child_node(node, name, found, ancestors.clone()))
            })
            .collect();
        children.sort_by(|a, b| b.display.file_name().cmp(&a.display.file_name()));
        self.todo
            .extend(children.into_iter().map(|child| Ok((child, idx))));
    }

    /// What the name `name` in the real directory `dir` leads to.
    fn classify(&self, dir: &Path, name: &OsStr) -> Entry {
        match self.root.locate(dir, Path::new(name)) {
            Ok(located) => Entry::Found {
                real: located.real,
                metadata: located.metadata,
            },
            Err(PathAccessError::OutsideRoot) => Entry::Outside,
            // `dir/name` is inside the root, so looking at it is allowed.
            Err(PathAccessError::NotFound) => match fs::symlink_metadata(dir.join(name)) {
                Ok(_) => Entry::Dangling,
                Err(_) => Entry::Missing,
            },
            Err(PathAccessError::TooManyLinks | PathAccessError::Io(_)) => Entry::Dangling,
        }
    }
}

fn child_node(
    parent: &Node,
    name: &OsStr,
    found: Option<(PathBuf, fs::Metadata)>,
    ancestors: Option<Rc<Ancestor>>,
) -> Node {
    let (real, is_dir, is_file) = match found {
        Some((real, metadata)) => (Some(real), metadata.is_dir(), metadata.is_file()),
        None => (None, false, false),
    };
    Node {
        display: parent.display.join(name),
        real,
        is_dir,
        is_file,
        ancestors,
    }
}

/// A walked path as shown in tool output (`.` for the root given as a
/// relative path).
pub(crate) fn display_string(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        ".".to_string()
    } else {
        path.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};

    /// Walk `pattern` from the absolute directory `base` (how `glob_search`
    /// calls it with an absolute `base_dir`).
    fn walk<'r>(root: &'r ProjectRoot, base: &Path, pattern: &str) -> ConfinedGlob<'r> {
        let parsed = SearchPattern::parse(pattern, true).unwrap();
        let fixed = parsed.fixed_path(base);
        let scope = root.resolve(&fixed).ok();
        ConfinedGlob::new(root, scope, parsed)
    }

    fn walk_strings(root: &ProjectRoot, base: &Path, pattern: &str) -> Vec<String> {
        walk(root, base, pattern)
            .map(|found| display_string(&found.unwrap().display))
            .collect()
    }

    /// What `glob::glob` returns for the same pattern under `base`.
    fn glob_strings(base: &Path, pattern: &str) -> Vec<String> {
        let full = format!("{}/{}", Pattern::escape(base.to_str().unwrap()), pattern);
        glob::glob(&full)
            .unwrap()
            .map(|path| path.unwrap().display().to_string())
            .collect()
    }

    /// A tree with sources, nested directories, dot files and a file whose
    /// name sorts between directories.
    fn sample_tree() -> TempDir {
        let tmp = tempdir().unwrap();
        let p = tmp.path();
        for dir in [
            "src/sub/deep",
            "src/.hidden_dir",
            "tests",
            ".config",
            "b_dir",
        ] {
            fs::create_dir_all(p.join(dir)).unwrap();
        }
        for file in [
            "main.rs",
            "lib.rs",
            "README.md",
            ".env",
            ".hidden.rs",
            "a_file.txt",
            "src/main.rs",
            "src/mod.rs",
            "src/.dot.rs",
            "src/sub/a.rs",
            "src/sub/b.txt",
            "src/sub/deep/c.rs",
            "src/.hidden_dir/h.rs",
            "tests/t.rs",
            ".config/settings.toml",
            "b_dir/z.rs",
        ] {
            fs::write(p.join(file), file).unwrap();
        }
        tmp
    }

    #[test]
    fn test_matches_glob_crate_results_and_order() {
        let tmp = sample_tree();
        let base = tmp.path();
        let root = ProjectRoot::new(base).unwrap();
        for pattern in [
            "*.rs",
            "**/*.rs",
            "src/*",
            "src/**/*.rs",
            "*",
            "**/*",
            "**",
            "**/",
            "src/*/",
            "*/*.rs",
            "**/.*",
            "?ain.rs",
            "[a-m]*",
            "[!a-m]*",
            "**/sub/*.rs",
            "src/sub/deep/c.rs",
            "src/**",
            "**/**/*.rs",
            "*.xyz",
            "nonexistent/*.rs",
            // `.` after a wildcard: `glob` matches it against names after
            // `**` (so nothing), and keeps it in the paths after `*`.
            "**/./*.rs",
            "*/./*.rs",
        ] {
            assert_eq!(
                walk_strings(&root, base, pattern),
                glob_strings(base, pattern),
                "pattern {pattern}"
            );
        }
    }

    #[test]
    fn test_dot_patterns_match_like_glob_except_special_entries() {
        let tmp = sample_tree();
        let base = tmp.path();
        let root = ProjectRoot::new(base).unwrap();
        for pattern in [".*", "src/.*"] {
            // `glob` also returns `<dir>/.` and `<dir>/..` for these
            let expected: Vec<String> = glob_strings(base, pattern)
                .into_iter()
                .filter(|path| !path.ends_with("/.") && !path.ends_with("/.."))
                .collect();
            let got = walk_strings(&root, base, pattern);
            assert_eq!(got, expected, "pattern {pattern}");
            assert!(
                got.iter()
                    .any(|path| path.ends_with(".env") || path.ends_with(".dot.rs"))
            );
        }
    }

    #[test]
    fn test_star_does_not_cross_separator() {
        let tmp = sample_tree();
        let base = tmp.path();
        let root = ProjectRoot::new(base).unwrap();
        let got = walk_strings(&root, base, "*.rs");
        assert!(got.iter().all(|path| !path.contains("/src/")), "{got:?}");
        assert!(
            got.iter().any(|path| path.ends_with("/.hidden.rs")),
            "{got:?}"
        );
    }

    #[test]
    fn test_relative_base_gives_root_relative_paths() {
        let tmp = sample_tree();
        let root = ProjectRoot::new(tmp.path()).unwrap();
        assert_eq!(
            walk_strings(&root, Path::new(""), "src/*.rs"),
            vec!["src/.dot.rs", "src/main.rs", "src/mod.rs"]
        );
        assert_eq!(
            walk_strings(&root, Path::new("."), "*.rs"),
            vec![".hidden.rs", "lib.rs", "main.rs"]
        );
    }

    #[test]
    fn test_parent_dir_rules_in_patterns() {
        assert!(SearchPattern::parse("sub/../*.rs", true).is_ok());
        assert!(SearchPattern::parse("../*.rs", true).is_ok()); // refused when resolved
        match SearchPattern::parse("*/../../*.rs", true) {
            Err(PatternIssue::ParentAfterWildcard) => {}
            other => panic!("expected ParentAfterWildcard, got {other:?}"),
        }
        match SearchPattern::parse("src/**/..", true) {
            Err(PatternIssue::ParentAfterWildcard) => {}
            other => panic!("expected ParentAfterWildcard, got {other:?}"),
        }
        match SearchPattern::parse("a**/b", true) {
            Err(PatternIssue::Invalid(_)) => {}
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_to_outside_dir_is_neither_listed_nor_read() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let proj = base.join("proj");
        let outside = base.join("outside");
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::write(proj.join("src/lib.rs"), "").unwrap();
        fs::create_dir_all(outside.join("nested")).unwrap();
        fs::write(outside.join("secret.rs"), "").unwrap();
        fs::write(outside.join("nested/deep.rs"), "").unwrap();
        symlink(&outside, proj.join("out_dir")).unwrap();
        symlink(outside.join("secret.rs"), proj.join("out_file.rs")).unwrap();
        symlink("/", proj.join("fs_root")).unwrap();
        let root = ProjectRoot::new(&proj).unwrap();

        for pattern in ["**/*", "*", "*/*.rs", "out_dir/*", "**/*.rs"] {
            let mut confined = walk(&root, &proj, pattern);
            let found: Vec<String> = confined
                .by_ref()
                .map(|found| display_string(&found.unwrap().display))
                .collect();
            assert!(
                found.iter().all(|path| !path.contains("out_dir")
                    && !path.contains("out_file")
                    && !path.contains("fs_root")),
                "pattern {pattern}: {found:?}"
            );
            assert!(
                confined
                    .read_dirs()
                    .iter()
                    .all(|dir| dir.starts_with(&proj)),
                "pattern {pattern}: read {:?}",
                confined.read_dirs()
            );
        }
        // The inside file is still found
        assert_eq!(
            walk_strings(&root, &proj, "**/*.rs"),
            vec![proj.join("src/lib.rs").display().to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_loop_ends() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        fs::create_dir_all(base.join("a/b")).unwrap();
        fs::write(base.join("a/b/f.rs"), "").unwrap();
        symlink("..", base.join("a/b/up")).unwrap();
        symlink(".", base.join("self_link")).unwrap();
        let root = ProjectRoot::new(base).unwrap();

        let found = walk_strings(&root, base, "**/*.rs");
        let prefix = base.display().to_string();
        // `a/b/up` and `self_link` lead back to directories on the way down
        assert_eq!(found, vec![format!("{prefix}/a/b/f.rs")]);
        // `**/*` lists the loop links but does not walk them forever
        let all = walk_strings(&root, base, "**/*");
        assert!(all.contains(&format!("{prefix}/self_link")), "{all:?}");
        assert!(all.len() < 20, "{all:?}");
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_dir_inside_root_is_walked_with_link_name() {
        use std::os::unix::fs::symlink;
        let tmp = sample_tree();
        let base = tmp.path();
        symlink(base.join("src/sub"), base.join("link_dir")).unwrap();
        let root = ProjectRoot::new(base).unwrap();
        for pattern in ["link_dir/*.rs", "*/*.rs", "**/a.rs"] {
            assert_eq!(
                walk_strings(&root, base, pattern),
                glob_strings(base, pattern),
                "pattern {pattern}"
            );
        }
        let prefix = base.display().to_string();
        assert_eq!(
            walk_strings(&root, base, "link_dir/*.rs"),
            vec![format!("{prefix}/link_dir/a.rs")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_dangling_symlink_inside_root_is_listed_like_glob() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let base = tmp.path();
        fs::write(base.join("a.rs"), "").unwrap();
        symlink("missing.rs", base.join("dangling.rs")).unwrap();
        let root = ProjectRoot::new(base).unwrap();
        assert_eq!(
            walk_strings(&root, base, "*.rs"),
            glob_strings(base, "*.rs")
        );
        let found: Vec<Node> = walk(&root, base, "*.rs").map(Result::unwrap).collect();
        assert!(
            !found
                .iter()
                .find(|n| n.display.ends_with("dangling.rs"))
                .unwrap()
                .is_file
        );
    }
}
