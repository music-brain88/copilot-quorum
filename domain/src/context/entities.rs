//! Entities for context management
//!
//! Uses [`crate::core::string::truncate`] for UTF-8 safe truncation.
//!
//! This module provides the `ProjectContext` entity which aggregates
//! context information from multiple sources into a unified view.
//!
//! # Overview
//!
//! The `ProjectContext` entity is built from loaded context files and
//! provides:
//!
//! - Primary context (from CLAUDE.md or .quorum/context.md)
//! - README content
//! - Detected project type
//! - Aggregated documentation
//! - The user's global instructions (from ~/.claude/CLAUDE.md, only when the
//!   user opts in), kept apart from the project's context (#367)
//!
//! # Example
//!
//! ```
//! use quorum_domain::context::{KnownContextFile, LoadedContextFile, ProjectContext};
//!
//! let files = vec![
//!     LoadedContextFile::new(
//!         KnownContextFile::ClaudeMdLocal,
//!         "/project/CLAUDE.md",
//!         "# Instructions",
//!     ),
//!     LoadedContextFile::new(
//!         KnownContextFile::CargoToml,
//!         "/project/Cargo.toml",
//!         "[package]\nname = \"my-crate\"",
//!     ),
//! ];
//!
//! let ctx = ProjectContext::from_files(files);
//! assert!(ctx.has_sufficient_context());
//! assert_eq!(ctx.project_type, Some("rust".to_string()));
//! ```

use super::value_objects::{KnownContextFile, LoadedContextFile};
use crate::core::string::truncate;

/// Heading under which [`ProjectContext::to_summary`] puts the user's global
/// instructions (`~/.claude/CLAUDE.md`).
///
/// The file is the user's personal setting for all projects, so the heading
/// tells the model that it is not context about the project (#367).
pub const USER_GLOBAL_INSTRUCTIONS_HEADING: &str = "User's Global Instructions \
     (the user's personal settings for all projects, read from ~/.claude/CLAUDE.md; \
     this is not context about this project)";

/// Maximum length of the user's global instructions put in a prompt, as
/// [`truncate`] counts it (the same limit as the README).
const USER_GLOBAL_INSTRUCTIONS_MAX_CHARS: usize = 1000;

/// Aggregated project context from multiple sources.
///
/// This entity combines information from various context files into a
/// single, unified view of the project. It's used during agent execution
/// to provide the AI with relevant project information.
///
/// # Building Context
///
/// Context is typically built using [`ProjectContext::from_files`], which
/// processes loaded files in priority order and extracts relevant information.
///
/// # Sufficiency Check
///
/// The [`has_sufficient_context`](ProjectContext::has_sufficient_context) method
/// determines whether the context is sufficient to skip the exploration phase.
/// This is true when a primary context file (CLAUDE.md or .quorum/context.md)
/// is available.
#[derive(Debug, Clone, Default)]
pub struct ProjectContext {
    /// Primary context content (from CLAUDE.md or .quorum/context.md).
    ///
    /// This is the main context that provides project-specific instructions
    /// and information for the AI assistant.
    pub primary_context: Option<String>,

    /// The source of the primary context.
    ///
    /// Indicates which file provided the primary context, useful for
    /// logging and debugging.
    pub context_source: Option<KnownContextFile>,

    /// README content.
    ///
    /// The project's README.md content, providing general project overview.
    pub readme: Option<String>,

    /// Detected project type (rust, nodejs, python, etc.).
    ///
    /// Automatically detected from build configuration files.
    pub project_type: Option<String>,

    /// Documentation content (aggregated from docs/).
    ///
    /// Combined content from all markdown files in the docs/ directory.
    pub documentation: Option<String>,

    /// The user's global instructions (from `~/.claude/CLAUDE.md`).
    ///
    /// The file is the user's personal setting for all projects, not context
    /// about this project. It is present only when the user opted in with
    /// `context.home_claude_md`, it never becomes the primary context, and it
    /// does not make the context sufficient (#367).
    pub user_global_instructions: Option<String>,

    /// All loaded files.
    ///
    /// Keeps track of which files were loaded to build this context.
    loaded_files: Vec<LoadedContextFile>,
}

impl ProjectContext {
    /// Creates a new empty project context.
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_domain::context::ProjectContext;
    ///
    /// let ctx = ProjectContext::new();
    /// assert!(ctx.is_empty());
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds project context from loaded files.
    ///
    /// This method processes the provided files in priority order and
    /// extracts:
    ///
    /// - Primary context from the highest-priority primary file
    /// - README content
    /// - Project type from build configuration files
    /// - Aggregated documentation from docs/ files
    /// - The user's global instructions from `~/.claude/CLAUDE.md`, kept
    ///   apart from the primary context (#367)
    ///
    /// # Arguments
    ///
    /// * `files` - List of loaded context files to process
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_domain::context::{KnownContextFile, LoadedContextFile, ProjectContext};
    ///
    /// let files = vec![
    ///     LoadedContextFile::new(
    ///         KnownContextFile::ReadmeMd,
    ///         "/project/README.md",
    ///         "# My Project",
    ///     ),
    ///     LoadedContextFile::new(
    ///         KnownContextFile::CargoToml,
    ///         "/project/Cargo.toml",
    ///         "[package]\nname = \"test\"",
    ///     ),
    /// ];
    ///
    /// let ctx = ProjectContext::from_files(files);
    /// assert_eq!(ctx.project_type, Some("rust".to_string()));
    /// ```
    pub fn from_files(files: Vec<LoadedContextFile>) -> Self {
        let mut ctx = Self::new();
        ctx.loaded_files = files.clone();

        // Sort by priority
        let mut sorted_files = files;
        sorted_files.sort_by_key(|f| f.file_type.priority());

        for file in &sorted_files {
            match file.file_type {
                // Set primary context from highest priority file
                KnownContextFile::QuorumContext | KnownContextFile::ClaudeMdLocal => {
                    if ctx.primary_context.is_none() {
                        ctx.primary_context = Some(file.content.clone());
                        ctx.context_source = Some(file.file_type);
                    }
                }
                // The user's personal setting for all projects: kept apart
                // from the primary context so it never skips exploration (#367)
                KnownContextFile::ClaudeMdGlobal => {
                    if ctx.user_global_instructions.is_none() {
                        ctx.user_global_instructions = Some(file.content.clone());
                    }
                }
                KnownContextFile::ReadmeMd => {
                    if ctx.readme.is_none() {
                        ctx.readme = Some(file.content.clone());
                    }
                }
                KnownContextFile::DocsMarkdown => {
                    let docs = ctx.documentation.get_or_insert_with(String::new);
                    if !docs.is_empty() {
                        docs.push_str("\n\n---\n\n");
                    }
                    docs.push_str(&format!("## {}\n\n{}", file.filename(), file.content));
                }
                KnownContextFile::CargoToml
                | KnownContextFile::PackageJson
                | KnownContextFile::PyprojectToml => {
                    if let Some(pt) = file.project_type()
                        && ctx.project_type.is_none()
                    {
                        ctx.project_type = Some(pt.to_string());
                    }
                }
            }
        }

        ctx
    }

    /// Checks if the context has sufficient information to proceed without exploration.
    ///
    /// This returns `true` when a primary context file (CLAUDE.md or
    /// .quorum/context.md) has been loaded. These files are considered
    /// sufficient to skip the exploration phase during agent execution.
    /// The user's global instructions (`~/.claude/CLAUDE.md`) are not context
    /// about the project, so they alone never make the context sufficient
    /// (#367).
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_domain::context::{KnownContextFile, LoadedContextFile, ProjectContext};
    ///
    /// // Without primary context
    /// let ctx = ProjectContext::new();
    /// assert!(!ctx.has_sufficient_context());
    ///
    /// // With primary context
    /// let files = vec![LoadedContextFile::new(
    ///     KnownContextFile::ClaudeMdLocal,
    ///     "/CLAUDE.md",
    ///     "# Instructions",
    /// )];
    /// let ctx = ProjectContext::from_files(files);
    /// assert!(ctx.has_sufficient_context());
    /// ```
    pub fn has_sufficient_context(&self) -> bool {
        self.primary_context.is_some()
    }

    /// Checks if the context is completely empty.
    ///
    /// Returns `true` if no context information has been gathered from
    /// any source.
    pub fn is_empty(&self) -> bool {
        self.primary_context.is_none()
            && self.readme.is_none()
            && self.project_type.is_none()
            && self.documentation.is_none()
            && self.user_global_instructions.is_none()
    }

    /// Gets a description of the context source for logging.
    ///
    /// # Returns
    ///
    /// The relative path of the primary context source, or "none" if
    /// no primary context is available.
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_domain::context::{KnownContextFile, LoadedContextFile, ProjectContext};
    ///
    /// let files = vec![LoadedContextFile::new(
    ///     KnownContextFile::ClaudeMdLocal,
    ///     "/CLAUDE.md",
    ///     "# Instructions",
    /// )];
    /// let ctx = ProjectContext::from_files(files);
    /// assert_eq!(ctx.source_description(), "CLAUDE.md");
    /// ```
    pub fn source_description(&self) -> String {
        match &self.context_source {
            Some(src) => src.to_string(),
            None => "none".to_string(),
        }
    }

    /// Gets all loaded files.
    ///
    /// Returns a reference to the list of files that were used to
    /// build this context.
    pub fn loaded_files(&self) -> &[LoadedContextFile] {
        &self.loaded_files
    }

    /// Converts the context to a summary string suitable for prompts.
    ///
    /// This method formats the context information into a human-readable
    /// string that can be included in prompts to the AI.
    ///
    /// # Content Order
    ///
    /// 1. Project type (if detected)
    /// 2. Primary context (truncated to 2000 chars)
    /// 3. README (truncated to 1000 chars)
    /// 4. Documentation (truncated to 1000 chars)
    /// 5. The user's global instructions, under
    ///    [`USER_GLOBAL_INSTRUCTIONS_HEADING`] (truncated to 1000 bytes,
    ///    including the `...` marker, like the README; see
    ///    [`Self::user_global_instructions_section`])
    ///
    /// # Returns
    ///
    /// A formatted string summarizing the context, or "No context available."
    /// if the context is empty.
    pub fn to_summary(&self) -> String {
        let mut parts = Vec::new();

        if let Some(pt) = &self.project_type {
            parts.push(format!("Project Type: {}", pt));
        }

        if let Some(ctx) = &self.primary_context {
            parts.push(format!("Primary Context:\n{}", truncate(ctx, 2000)));
        }

        if let Some(readme) = &self.readme {
            parts.push(format!("README:\n{}", truncate(readme, 1000)));
        }

        if let Some(docs) = &self.documentation {
            parts.push(format!("Documentation:\n{}", truncate(docs, 1000)));
        }

        if let Some(section) = self.user_global_instructions_section() {
            parts.push(section);
        }

        if parts.is_empty() {
            "No context available.".to_string()
        } else {
            parts.join("\n\n")
        }
    }

    /// The prompt section for the user's global instructions, or `None` when
    /// they were not loaded.
    ///
    /// The section is [`USER_GLOBAL_INSTRUCTIONS_HEADING`] followed by
    /// `~/.claude/CLAUDE.md`, truncated with the same limit as the README. [`Self::to_summary`]
    /// ends with it, and context gathering adds it again to the context that
    /// exploration builds, so it is kept when exploration runs (#367).
    ///
    /// # Examples
    ///
    /// ```
    /// use quorum_domain::context::entities::USER_GLOBAL_INSTRUCTIONS_HEADING;
    /// use quorum_domain::context::{KnownContextFile, LoadedContextFile, ProjectContext};
    ///
    /// let files = vec![LoadedContextFile::new(
    ///     KnownContextFile::ClaudeMdGlobal,
    ///     "/home/user/.claude/CLAUDE.md",
    ///     "Answer in Japanese.",
    /// )];
    /// let ctx = ProjectContext::from_files(files);
    /// let section = ctx.user_global_instructions_section().unwrap();
    /// assert!(section.starts_with(USER_GLOBAL_INSTRUCTIONS_HEADING));
    /// assert!(section.ends_with("Answer in Japanese."));
    /// ```
    pub fn user_global_instructions_section(&self) -> Option<String> {
        self.user_global_instructions.as_ref().map(|content| {
            format!(
                "{}:\n{}",
                USER_GLOBAL_INSTRUCTIONS_HEADING,
                truncate(content, USER_GLOBAL_INSTRUCTIONS_MAX_CHARS)
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_project_context_from_files() {
        let files = vec![
            LoadedContextFile::new(
                KnownContextFile::ClaudeMdLocal,
                "/project/CLAUDE.md",
                "# Project Instructions\nThis is a Rust project.",
            ),
            LoadedContextFile::new(
                KnownContextFile::CargoToml,
                "/project/Cargo.toml",
                "[package]\nname = \"test\"",
            ),
            LoadedContextFile::new(
                KnownContextFile::ReadmeMd,
                "/project/README.md",
                "# My Project\nA great project.",
            ),
        ];

        let ctx = ProjectContext::from_files(files);

        assert!(ctx.has_sufficient_context());
        assert!(ctx.primary_context.is_some());
        assert_eq!(ctx.context_source, Some(KnownContextFile::ClaudeMdLocal));
        assert_eq!(ctx.project_type, Some("rust".to_string()));
        assert!(ctx.readme.is_some());
    }

    #[test]
    fn test_project_context_empty() {
        let ctx = ProjectContext::new();
        assert!(!ctx.has_sufficient_context());
        assert!(ctx.is_empty());
    }

    #[test]
    fn test_project_context_priority() {
        // QuorumContext should have higher priority than ClaudeMdLocal
        let files = vec![
            LoadedContextFile::new(
                KnownContextFile::ClaudeMdLocal,
                "/project/CLAUDE.md",
                "Local context",
            ),
            LoadedContextFile::new(
                KnownContextFile::QuorumContext,
                "/project/.quorum/context.md",
                "Quorum context",
            ),
        ];

        let ctx = ProjectContext::from_files(files);

        assert_eq!(ctx.primary_context, Some("Quorum context".to_string()));
        assert_eq!(ctx.context_source, Some(KnownContextFile::QuorumContext));
    }

    fn home_claude_md(content: &str) -> LoadedContextFile {
        LoadedContextFile::new(
            KnownContextFile::ClaudeMdGlobal,
            "/home/user/.claude/CLAUDE.md",
            content,
        )
    }

    /// #367: a context built only from `~/.claude/CLAUDE.md` holds it as the
    /// user's global instructions, has no primary context, and is not
    /// sufficient, so context gathering still explores the project.
    #[test]
    fn test_home_claude_md_alone_is_supplementary_and_not_sufficient() {
        let ctx = ProjectContext::from_files(vec![home_claude_md("Answer in Japanese.")]);

        assert_eq!(
            ctx.user_global_instructions.as_deref(),
            Some("Answer in Japanese.")
        );
        assert!(ctx.primary_context.is_none());
        assert!(ctx.context_source.is_none());
        assert!(!ctx.has_sufficient_context());
        assert!(!ctx.is_empty());
        assert_eq!(ctx.source_description(), "none");
    }

    /// #367: next to a project `CLAUDE.md`, the home file does not take or
    /// share the primary context; the project file stays the primary context.
    #[test]
    fn test_project_claude_md_stays_primary_next_to_home_claude_md() {
        let ctx = ProjectContext::from_files(vec![
            home_claude_md("Personal settings"),
            LoadedContextFile::new(
                KnownContextFile::ClaudeMdLocal,
                "/project/CLAUDE.md",
                "Project instructions",
            ),
        ]);

        assert!(ctx.has_sufficient_context());
        assert_eq!(ctx.primary_context.as_deref(), Some("Project instructions"));
        assert_eq!(ctx.context_source, Some(KnownContextFile::ClaudeMdLocal));
        assert_eq!(
            ctx.user_global_instructions.as_deref(),
            Some("Personal settings")
        );
    }

    /// #367: `to_summary` puts the home file under its own heading, which says
    /// it is not context about the project, and not under `Primary Context:`.
    #[test]
    fn test_to_summary_puts_home_claude_md_under_its_own_heading() {
        let marker = "MARKER-HOME-CLAUDE-MD-367";
        let ctx = ProjectContext::from_files(vec![
            home_claude_md(marker),
            LoadedContextFile::new(
                KnownContextFile::ClaudeMdLocal,
                "/project/CLAUDE.md",
                "Project instructions",
            ),
        ]);

        let summary = ctx.to_summary();
        let heading = format!("{}:\n", USER_GLOBAL_INSTRUCTIONS_HEADING);
        let heading_at = summary
            .find(&heading)
            .expect("the summary must carry the user's global instructions heading");
        assert_eq!(
            &summary[heading_at + heading.len()..],
            marker,
            "the home file follows its own heading, at the end of the summary"
        );
        assert_eq!(summary.matches(marker).count(), 1);

        let primary_at = summary.find("Primary Context:\n").unwrap();
        let primary_section = &summary[primary_at..heading_at];
        assert!(primary_section.contains("Project instructions"));
        assert!(
            !primary_section.contains(marker),
            "the home file must not be under Primary Context"
        );

        assert!(USER_GLOBAL_INSTRUCTIONS_HEADING.contains("~/.claude/CLAUDE.md"));
        assert!(USER_GLOBAL_INSTRUCTIONS_HEADING.contains("not context about this project"));
    }

    /// #367: without a primary context, the home file still gets only its own
    /// heading, and it is truncated like the README.
    #[test]
    fn test_to_summary_home_claude_md_alone_has_no_primary_context() {
        let long = "x".repeat(5000);
        let ctx = ProjectContext::from_files(vec![home_claude_md(&long)]);

        let summary = ctx.to_summary();
        assert!(!summary.contains("Primary Context:"));
        assert!(summary.starts_with(USER_GLOBAL_INSTRUCTIONS_HEADING));
        assert_eq!(
            ctx.user_global_instructions_section().unwrap(),
            format!(
                "{}:\n{}",
                USER_GLOBAL_INSTRUCTIONS_HEADING,
                truncate(&long, 1000)
            )
        );
        assert!(summary.len() < 1000 + USER_GLOBAL_INSTRUCTIONS_HEADING.len() + 10);
    }

    /// #367 review: the limit counts bytes, not characters. A 3-byte
    /// character repeated 1000 times is cut to at most 1000 bytes (about 330
    /// characters, ending with `...`), on a character boundary.
    #[test]
    fn test_user_global_instructions_limit_counts_bytes() {
        let ctx = ProjectContext::from_files(vec![home_claude_md(&"あ".repeat(1000))]);
        let section = ctx.user_global_instructions_section().unwrap();
        let body = section
            .strip_prefix(&format!("{}:\n", USER_GLOBAL_INSTRUCTIONS_HEADING))
            .unwrap();
        assert!(body.len() <= 1000, "{} bytes", body.len());
        assert!(body.ends_with("..."));
        assert_eq!(body.trim_end_matches("...").chars().count(), 332);
    }

    /// The match in `from_files` and `is_primary_context` agree: a file sets
    /// the primary context exactly when its type is primary.
    #[test]
    fn test_from_files_primary_matches_is_primary_context() {
        for file_type in KnownContextFile::all() {
            let ctx = ProjectContext::from_files(vec![LoadedContextFile::new(
                *file_type,
                format!("/project/{}", file_type.relative_path()),
                "content",
            )]);
            assert_eq!(
                ctx.has_sufficient_context(),
                file_type.is_primary_context(),
                "{file_type}"
            );
        }
    }
}
