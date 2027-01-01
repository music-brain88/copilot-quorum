//! Output limits and notes of the read tools (Issues #401, #394).
//!
//! A tool that cuts, skips or adjusts something says so in lines at the end
//! of its output, after the results (or after `No matches found`), in this
//! order: `[truncated] ...`, `[skipped] ...`, `[adjusted] ...`.

/// Most bytes of `grep_search` and `read_file` output, notes included.
pub(crate) const MAX_OUTPUT_BYTES: usize = 50_000;

/// Room kept for the note about cutting the output.
pub(crate) const CUT_NOTE_ROOM: usize = 256;

/// How [`join_within`] treats a line that does not fit.
#[derive(Clone, Copy)]
pub(crate) enum PartialLine {
    /// Keep the part of it that fits.
    Keep,
    /// Keep the part that fits only when no line fits whole.
    OnlyFirst,
}

/// Whether [`join_within`] kept every line.
#[derive(Debug, PartialEq)]
pub(crate) enum Fit {
    All,
    /// `whole` lines were kept whole; the rest is cut.
    Cut {
        whole: usize,
    },
}

/// Join `lines` with `\n` in at most `budget` bytes. Lines are kept whole
/// while they fit; a line that does not fit is cut at a character boundary
/// (see [`PartialLine`]), and nothing after it is kept.
pub(crate) fn join_within<S: AsRef<str>>(
    lines: &[S],
    budget: usize,
    partial: PartialLine,
) -> (String, Fit) {
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        let line = line.as_ref();
        let sep = usize::from(i > 0);
        if out.len() + sep + line.len() <= budget {
            if sep == 1 {
                out.push('\n');
            }
            out.push_str(line);
            continue;
        }
        let keep_part = match partial {
            PartialLine::Keep => true,
            PartialLine::OnlyFirst => i == 0,
        };
        let room = budget.saturating_sub(out.len() + sep);
        if keep_part && room > 0 {
            let mut end = room.min(line.len());
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            if end > 0 {
                if sep == 1 {
                    out.push('\n');
                }
                out.push_str(&line[..end]);
            }
        }
        return (out, Fit::Cut { whole: i });
    }
    (out, Fit::All)
}

/// `body` followed by `notes`, one per line.
pub(crate) fn with_notes(body: String, notes: &[String]) -> String {
    let mut out = body;
    for note in notes {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(note);
    }
    out
}

/// Bytes that `notes` take after a body.
pub(crate) fn notes_len(notes: &[String]) -> usize {
    notes.iter().map(|note| note.len() + 1).sum()
}

/// What a search left out, for its `[skipped]` note.
#[derive(Debug, Default)]
pub(crate) struct Skipped {
    pub(crate) large: usize,
    pub(crate) not_utf8: usize,
    pub(crate) unreadable: usize,
}

impl Skipped {
    pub(crate) fn note(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.large > 0 {
            parts.push(format!("{} larger than 5 MB", count(self.large, "file")));
        }
        if self.not_utf8 > 0 {
            let verb = if self.not_utf8 == 1 { "is" } else { "are" };
            parts.push(format!(
                "{} that {verb} not UTF-8 text",
                count(self.not_utf8, "file")
            ));
        }
        if self.unreadable > 0 {
            parts.push(format!(
                "{} that could not be read",
                count(self.unreadable, "path")
            ));
        }
        (!parts.is_empty()).then(|| format!("[skipped] {}.", parts.join(", ")))
    }
}

fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// A number argument kept in `min..=max` (`max: None` for no upper limit).
///
/// Missing: `default`. Below `min`: `below`. Above `max`: `max`. A value
/// that is changed comes with an `[adjusted]` note.
pub(crate) fn number_arg(
    name: &str,
    given: Option<i64>,
    default: usize,
    min: i64,
    max: Option<i64>,
    below: usize,
) -> (usize, Option<String>) {
    let Some(value) = given else {
        return (default, None);
    };
    let used = if value < min {
        below
    } else if let Some(max) = max.filter(|max| value > *max) {
        max as usize
    } else {
        return (value as usize, None);
    };
    let range = match max {
        Some(max) => format!("{min}-{max}"),
        None => format!("{min} or more"),
    };
    let note = format!("[adjusted] {name} {value} is out of range ({range}); used {used}.");
    (used, Some(note))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_join_within_cuts_at_char_boundary() {
        let lines = ["ab", "あいう"];
        assert_eq!(
            join_within(&lines, 8, PartialLine::Keep),
            ("ab\nあ".into(), Fit::Cut { whole: 1 })
        );
        assert_eq!(
            join_within(&lines, 8, PartialLine::OnlyFirst),
            ("ab".into(), Fit::Cut { whole: 1 })
        );
        assert_eq!(
            join_within(&lines, 12, PartialLine::Keep),
            ("ab\nあいう".into(), Fit::All)
        );
        assert_eq!(
            join_within(&["あいう"], 4, PartialLine::OnlyFirst),
            ("あ".into(), Fit::Cut { whole: 0 })
        );
    }
}
