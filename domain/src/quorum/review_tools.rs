//! Review tools (#388)
//!
//! Which tools the voting models of a headless `review` may use to read the
//! repository before they vote (config key `review.tools`).
//!
//! headless の `review` の投票するモデルが、票を投じる前にリポジトリを
//! 読むために使える道具の指定。既定の `none` は道具を渡さない今までの審査で、
//! `read` は、定義に審査の票に渡してよい印(`ReviewReadMark`)が付いた道具を
//! 全部渡す(#402)。印が付いているのは、既定で copilot-quorum 自前の読み取りの
//! 道具(`read_file`・`glob_search`・`grep_search`)だけである。統合役は、
//! どちらの値でも道具を持たない。

use serde::{Deserialize, Serialize};

/// The tools the voting models of a headless `review` may use
/// (config key `review.tools`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewTools {
    /// No tools: each vote is one request in a text-only session that sees
    /// only the review material (the diff and the PR title).
    #[default]
    None,
    /// Every tool whose definition carries the review-read mark (#402; by
    /// default quorum's own read-only tools `read_file`, `glob_search` and
    /// `grep_search`), which read the working directory (`-w`), in a
    /// session that may use only the tools passed to it.
    Read,
}

impl std::str::FromStr for ReviewTools {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "none" => Ok(ReviewTools::None),
            "read" => Ok(ReviewTools::Read),
            _ => Err(format!("invalid review tools '{}', valid: none, read", s)),
        }
    }
}

impl std::fmt::Display for ReviewTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewTools::None => write!(f, "none"),
            ReviewTools::Read => write!(f, "read"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_none() {
        assert_eq!(ReviewTools::default(), ReviewTools::None);
    }

    #[test]
    fn parse_and_display_roundtrip() {
        for t in [ReviewTools::None, ReviewTools::Read] {
            assert_eq!(t.to_string().parse::<ReviewTools>().unwrap(), t);
        }
        assert_eq!("READ".parse::<ReviewTools>().unwrap(), ReviewTools::Read);
        assert!("write".parse::<ReviewTools>().is_err());
        assert!("".parse::<ReviewTools>().is_err());
    }
}
