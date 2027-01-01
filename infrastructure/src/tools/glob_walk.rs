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
//!   and `..` after the first wildcard is refused;
//! - entries named `.git` (in any ASCII case), entries whose real path is
//!   inside `.git`, and symbolic links whose target goes through `.git` are
//!   left out and never read; a pattern whose component after the first
//!   wildcard is the literal name `.git` is refused (Issue #401);
//! - entries that a wildcard lists are left out when a `.gitignore` inside
//!   the root leaves them out, and such directories are not read. Names that
//!   the pattern gives literally (also right after `**`) are not left out,
//!   and below a named directory that the rules leave out no rules apply
//!   (see [`super::ignore_rules`]). `**` itself does not walk into a
//!   directory that the rules leave out.
//!
//! On a tree without `.git` and `.gitignore`, the results and their order
//! are exactly those of `glob()`; otherwise they are `glob()`'s without the
//! entries left out.

use super::ignore_rules::{GITIGNORE, IgnoreRules, is_git_name};
use super::project_root::{PathAccessError, ProjectRoot, ResolvedPath, git_dir_error};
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
    /// The literal name `.git` after the first wildcard (Issue #401).
    NamesGitDir,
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
            Self::NamesGitDir => git_dir_error(&format!("Pattern '{}'", pattern)),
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
            if is_git_name(OsStr::new(component)) {
                return Err(PatternIssue::NamesGitDir);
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
    /// The walked components below the root (link names included).
    rel: PathBuf,
    /// The `.gitignore` rules for this directory's entries, without those
    /// of its own `.gitignore` (added when it is read).
    rules: IgnoreRules,
}

#[derive(Debug)]
struct Ancestor {
    real: PathBuf,
    parent: Option<Rc<Ancestor>>,
}

impl Node {
    fn from_resolved(resolved: ResolvedPath, rel: PathBuf, rules: IgnoreRules) -> Self {
        Self {
            display: resolved.display,
            is_dir: resolved.metadata.is_dir(),
            is_file: resolved.metadata.is_file(),
            real: Some(resolved.real),
            ancestors: None,
            rel,
            rules,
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
    /// Its real path is inside `.git`: left out.
    InsideGit,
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
        let mut walker = Walker {
            root,
            todo: Vec::new(),
            #[cfg(test)]
            read_dirs: Vec::new(),
        };
        let scope = scope.map(|resolved| {
            let rel = root.below_root(&resolved.display);
            let rules = walker.scope_rules(&rel, resolved.metadata.is_dir());
            Node::from_resolved(resolved, rel, rules)
        });
        Self {
            parts: pattern.parts,
            require_dir: pattern.require_dir,
            scope,
            walker,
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
                        if is_git_name(name) {
                            return;
                        }
                        let found = match self.classify(dir, name) {
                            Entry::Found { real, metadata } => Some((real, metadata)),
                            Entry::Dangling => None,
                            Entry::Missing | Entry::Outside | Entry::InsideGit => return,
                        };
                        let rules = self.dir_rules(node);
                        let mut child =
                            child_node(node, name, found, node.child_ancestors(), rules);
                        // A literal name is named: not left out, and below
                        // it, when the rules leave it out, no rules apply.
                        if child.rules.is_ignored(&child.rel, child.is_dir) {
                            child.rules = IgnoreRules::Off;
                        }
                        self.add(parts, idx, child);
                    }
                }
            }
            (true, true) => self.push_children(parts, idx, node),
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
    ///
    /// The rules leave entries out, except one that the pattern names: when
    /// `parts[idx]` is `**` followed by a fixed name, an entry with that
    /// name is kept, with no rules below it, and pushed with the fixed
    /// name's index, so that `**` itself does not walk into it.
    fn push_children(&mut self, parts: &[Part], idx: usize, node: &Node) {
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

        let rules = self.dir_rules(node);
        let ancestors = node.child_ancestors();
        let named = named_after_recursive(parts, idx);
        let mut children: Vec<(Node, usize)> = names
            .iter()
            .filter_map(|name| {
                if is_git_name(name) {
                    return None;
                }
                let found = match self.classify(dir, name) {
                    Entry::Found { real, metadata } => Some((real, metadata)),
                    Entry::Dangling => None,
                    Entry::Missing | Entry::Outside | Entry::InsideGit => return None,
                };
                let mut child = child_node(node, name, found, ancestors.clone(), rules.clone());
                if !rules.is_ignored(&child.rel, child.is_dir) {
                    return Some((child, idx));
                }
                let (named_idx, _) = named.filter(|(_, fixed)| name.as_os_str() == *fixed)?;
                child.rules = IgnoreRules::Off;
                Some((child, named_idx))
            })
            .collect();
        children.sort_by(|(a, _), (b, _)| b.display.file_name().cmp(&a.display.file_name()));
        self.todo.extend(children.into_iter().map(Ok));
    }

    /// What the name `name` in the real directory `dir` leads to.
    fn classify(&self, dir: &Path, name: &OsStr) -> Entry {
        match self.root.locate(dir, Path::new(name)) {
            Ok(located) if self.root.is_in_git_dir(&located.real) => Entry::InsideGit,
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
            // `locate` refuses a symbolic link whose target goes through
            // `.git` (the name `.git` itself is skipped by the callers).
            Err(PathAccessError::GitDir) => Entry::InsideGit,
        }
    }

    /// The rules for the entries of the directory `node`: its own rules and
    /// those of its `.gitignore`, if it has one.
    fn dir_rules(&mut self, node: &Node) -> IgnoreRules {
        match (&node.rules, node.real.as_deref()) {
            (IgnoreRules::Apply(_), Some(dir)) => {
                let depth = node.rel.iter().count();
                self.with_gitignore(&node.rules, dir, depth)
            }
            _ => node.rules.clone(),
        }
    }

    /// `rules` followed by those of the `.gitignore` in the real directory
    /// `dir`, if it has one. A file that cannot be located (a loop of
    /// symbolic links, an I/O error) or read is reported as a walk error.
    fn with_gitignore(&mut self, rules: &IgnoreRules, dir: &Path, depth: usize) -> IgnoreRules {
        let located = match self.root.locate(dir, Path::new(GITIGNORE)) {
            Ok(located) => located,
            // No rule file here: missing, outside the root, or through
            // `.git`.
            Err(
                PathAccessError::NotFound | PathAccessError::OutsideRoot | PathAccessError::GitDir,
            ) => return rules.clone(),
            // A rule file that cannot be located is reported like one that
            // cannot be read, and the walk goes on without its rules.
            Err(PathAccessError::TooManyLinks) => {
                self.todo.push(Err(WalkError {
                    path: dir.join(GITIGNORE),
                    error: io::Error::other("too many levels of symbolic links"),
                }));
                return rules.clone();
            }
            Err(PathAccessError::Io(error)) => {
                self.todo.push(Err(WalkError {
                    path: dir.join(GITIGNORE),
                    error,
                }));
                return rules.clone();
            }
        };
        if !located.metadata.is_file() || self.root.is_in_git_dir(&located.real) {
            return rules.clone();
        }
        let (rules, error) = rules.with_file(dir, depth, &located.real);
        if let Some(error) = error {
            self.todo.push(Err(WalkError {
                path: dir.join(GITIGNORE),
                error,
            }));
        }
        rules
    }

    /// The rules for the entries of the walk's starting directory, which is
    /// `rel` below the root: those of the `.gitignore` files from the root
    /// down to its parent. When the rules leave out the starting path or a
    /// directory above it, it was named, and no rules apply below it.
    fn scope_rules(&mut self, rel: &Path, is_dir: bool) -> IgnoreRules {
        let names: Vec<&OsStr> = rel.iter().collect();
        let mut rules = IgnoreRules::none();
        let mut dir = self.root.canonical().to_path_buf();
        for (i, name) in names.iter().enumerate() {
            rules = self.with_gitignore(&rules, &dir, i);
            let here: PathBuf = names[..=i].iter().collect();
            if rules.is_ignored(&here, i + 1 < names.len() || is_dir) {
                return IgnoreRules::Off;
            }
            match self.root.locate(&dir, Path::new(name)) {
                Ok(located) => dir = located.real,
                Err(_) => break,
            }
        }
        rules
    }
}

/// When `parts[idx]` is `**` (one or more in a row) followed by a fixed
/// name, the index of that name and the name. A fixed name there names the
/// path, as a fixed name elsewhere in the pattern does.
fn named_after_recursive(parts: &[Part], idx: usize) -> Option<(usize, &OsStr)> {
    if !parts[idx].recursive {
        return None;
    }
    let mut last = idx;
    while last + 1 < parts.len() && parts[last + 1].recursive {
        last += 1;
    }
    let part = parts.get(last + 1)?;
    match part.pattern.as_str() {
        _ if part.has_metachars => None,
        // `.` (and an empty component) stay in the same directory.
        "." | "" => None,
        name => Some((last + 1, OsStr::new(name))),
    }
}

fn child_node(
    parent: &Node,
    name: &OsStr,
    found: Option<(PathBuf, fs::Metadata)>,
    ancestors: Option<Rc<Ancestor>>,
    rules: IgnoreRules,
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
        rel: parent.rel.join(name),
        rules,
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

    // ---- #401: `.git` and paths left out by `.gitignore` ----

    fn has_name(path: &Path, name: &str) -> bool {
        path.components().any(|c| c.as_os_str() == name)
    }

    /// `.git` (a directory, or a worktree's file) and directories that
    /// `.gitignore` leaves out are not read.
    #[test]
    fn test_walk_does_not_read_git_or_ignored_dirs() {
        for git_is_dir in [true, false] {
            let tmp = sample_tree();
            let p = tmp.path();
            fs::write(p.join(".gitignore"), "b_dir/\n*.txt\n").unwrap();
            if git_is_dir {
                fs::create_dir_all(p.join(".git/objects")).unwrap();
                fs::write(p.join(".git/config"), "").unwrap();
            } else {
                fs::write(p.join(".git"), "gitdir: elsewhere\n").unwrap();
            }
            // A nested repository
            fs::create_dir_all(p.join("src/sub/.git/refs")).unwrap();
            let root = ProjectRoot::new(p).unwrap();
            let mut walk = walk(&root, p, "**/*");
            let found: Vec<PathBuf> = walk.by_ref().map(|f| f.unwrap().display).collect();
            assert!(!walk.read_dirs().is_empty());
            for dir in walk.read_dirs() {
                let rel = dir.strip_prefix(root.canonical()).unwrap();
                assert!(
                    !has_name(rel, ".git") && !has_name(rel, "b_dir"),
                    "read {dir:?}"
                );
            }
            for path in &found {
                let rel = path.strip_prefix(p).unwrap();
                assert!(
                    !has_name(rel, ".git")
                        && !has_name(rel, "b_dir")
                        && rel.extension().is_none_or(|ext| ext != "txt"),
                    "found {path:?}"
                );
            }
            assert!(found.iter().any(|path| path.ends_with("src/sub/deep/c.rs")));
            assert!(found.iter().any(|path| path.ends_with(".gitignore")));
        }
    }

    /// With `.git` and `.gitignore` in the tree, the results are `glob()`'s,
    /// in the same order, without the paths that are left out.
    #[test]
    fn test_matches_glob_crate_results_without_left_out_paths() {
        let tmp = sample_tree();
        let base = tmp.path();
        fs::write(base.join(".gitignore"), "*.txt\n/tests/\n").unwrap();
        fs::write(base.join("src/.gitignore"), "deep/\n!b.txt\n").unwrap();
        fs::create_dir_all(base.join(".git/refs")).unwrap();
        fs::write(base.join(".git/HEAD"), "ref: x\n").unwrap();
        fs::write(base.join("b_dir/.git"), "gitdir: x\n").unwrap();
        let root = ProjectRoot::new(base).unwrap();
        let left_out = |path: &str| {
            let rel = Path::new(path).strip_prefix(base).unwrap();
            has_name(rel, ".git")
                || rel.starts_with("tests")
                || rel.starts_with("src/sub/deep")
                || (rel.extension().is_some_and(|ext| ext == "txt")
                    && rel != Path::new("src/sub/b.txt"))
        };
        for pattern in [
            "**/*", "**", "*", "**/*.rs", "**/*.txt", "src/**", "**/.*", "*/*", "src/*/",
        ] {
            let expected: Vec<String> = glob_strings(base, pattern)
                .into_iter()
                .filter(|path| !left_out(path))
                .collect();
            assert_eq!(
                walk_strings(&root, base, pattern),
                expected,
                "pattern {pattern}"
            );
        }
    }

    /// `**` does not walk into directories that the rules leave out: not
    /// with a wildcard after it, and not into one that a fixed name after
    /// it does not name (`build/` for `**/target/*.txt`).
    #[test]
    fn test_double_star_stays_out_of_left_out_dirs() {
        let tmp = tempdir().unwrap();
        let p = tmp.path();
        for (path, content) in [
            (".gitignore", "target/\nbuild/\n"),
            ("target/a.txt", ""),
            ("src/target/a.txt", ""),
            ("build/target/x.txt", ""),
            ("src/lib.txt", ""),
        ] {
            let path = p.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let root = ProjectRoot::new(p).unwrap();
        let rel = |path: &Path| path.strip_prefix(root.canonical()).unwrap().to_path_buf();

        let mut all_txt = walk(&root, p, "**/*.txt");
        let found: Vec<PathBuf> = all_txt.by_ref().map(|f| f.unwrap().display).collect();
        let found: Vec<PathBuf> = found
            .iter()
            .map(|path| path.strip_prefix(p).unwrap().to_path_buf())
            .collect();
        assert_eq!(found, vec![PathBuf::from("src/lib.txt")]);
        for dir in all_txt.read_dirs() {
            let dir = rel(dir);
            assert!(
                !has_name(&dir, "target") && !has_name(&dir, "build"),
                "read {dir:?}"
            );
        }

        let mut named = walk(&root, p, "**/target/*.txt");
        let found: Vec<String> = named
            .by_ref()
            .map(|f| display_string(&f.unwrap().display))
            .collect();
        assert!(
            !found.iter().any(|path| path.contains("build")),
            "{found:?}"
        );
        for dir in named.read_dirs() {
            let dir = rel(dir);
            assert!(!has_name(&dir, "build"), "read {dir:?}");
        }
    }
}
