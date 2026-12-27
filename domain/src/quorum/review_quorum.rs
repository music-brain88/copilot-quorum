//! Review quorum floor (#339)
//!
//! A *quorum* here is the minimum number of **cast** votes (approve or
//! reject) a headless `review` needs before its outcome counts at all.
//! It is a participation floor, separate from [`QuorumRule`](super::rule::QuorumRule),
//! which decides approval *among* the cast votes.
//!
//! 定足数(合議が成立するのに要る、投じられた票の数)の値オブジェクト。
//! 投じられた票の中で承認か否認かを決める `QuorumRule` とは別の概念で、
//! 定足数に満たない合議は承認とも否認とも扱わない。

use serde::{Deserialize, Serialize};

/// How many of the configured review models must cast a vote for a
/// headless `review` to reach a decision (config key `review.quorum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewQuorum {
    /// More than half of the configured review models must cast a vote
    /// (3 models → 2, 2 models → 2, 1 model → 1).
    #[default]
    Majority,
    /// Every configured review model must cast a vote.
    All,
}

impl ReviewQuorum {
    /// Number of cast votes required, given how many review models are configured.
    ///
    /// Always at least 1 when `configured > 0`, so a review with zero cast
    /// votes never meets the quorum.
    pub fn required_votes(&self, configured: usize) -> usize {
        match self {
            ReviewQuorum::Majority => configured / 2 + 1,
            ReviewQuorum::All => configured.max(1),
        }
    }

    /// Whether `cast` votes meet the quorum for `configured` review models.
    pub fn is_met(&self, cast: usize, configured: usize) -> bool {
        cast >= self.required_votes(configured)
    }
}

impl std::str::FromStr for ReviewQuorum {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "majority" => Ok(ReviewQuorum::Majority),
            "all" => Ok(ReviewQuorum::All),
            _ => Err(format!(
                "invalid review quorum '{}', valid: majority, all",
                s
            )),
        }
    }
}

impl std::fmt::Display for ReviewQuorum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewQuorum::Majority => write!(f, "majority"),
            ReviewQuorum::All => write!(f, "all"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_majority() {
        assert_eq!(ReviewQuorum::default(), ReviewQuorum::Majority);
    }

    #[test]
    fn majority_requires_more_than_half_of_configured_models() {
        let q = ReviewQuorum::Majority;
        assert_eq!(q.required_votes(1), 1);
        assert_eq!(q.required_votes(2), 2);
        assert_eq!(q.required_votes(3), 2);
        assert_eq!(q.required_votes(4), 3);
        assert_eq!(q.required_votes(5), 3);
    }

    #[test]
    fn all_requires_every_configured_model() {
        let q = ReviewQuorum::All;
        assert_eq!(q.required_votes(1), 1);
        assert_eq!(q.required_votes(2), 2);
        assert_eq!(q.required_votes(3), 3);
    }

    #[test]
    fn is_met_compares_cast_votes_against_required() {
        assert!(ReviewQuorum::Majority.is_met(2, 3));
        assert!(!ReviewQuorum::Majority.is_met(1, 3));
        assert!(!ReviewQuorum::Majority.is_met(1, 2));
        assert!(ReviewQuorum::Majority.is_met(1, 1));
        assert!(!ReviewQuorum::All.is_met(2, 3));
        assert!(ReviewQuorum::All.is_met(3, 3));
    }

    #[test]
    fn zero_cast_votes_never_meet_the_quorum() {
        for q in [ReviewQuorum::Majority, ReviewQuorum::All] {
            for configured in 1..=4 {
                assert!(!q.is_met(0, configured), "{q} with {configured} models");
            }
        }
    }

    #[test]
    fn parse_and_display_roundtrip() {
        for q in [ReviewQuorum::Majority, ReviewQuorum::All] {
            assert_eq!(q.to_string().parse::<ReviewQuorum>().unwrap(), q);
        }
        assert_eq!("ALL".parse::<ReviewQuorum>().unwrap(), ReviewQuorum::All);
        assert!("unanimous".parse::<ReviewQuorum>().is_err());
    }
}
