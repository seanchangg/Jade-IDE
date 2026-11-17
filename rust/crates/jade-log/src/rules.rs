//! The rules that decide a closed incident without a model.

use crate::incident::Incident;

/// One attempt, closed faster than this, with a small fix: a typo.
pub const TRIVIAL_MAX_S: i64 = 120;
/// The largest fix (added plus removed lines) that still counts as a typo.
pub const TRIVIAL_MAX_LINES: usize = 3;
/// This many attempts make an incident notable.
pub const KEEP_ATTEMPTS: u32 = 3;
/// An incident that stayed open this long is notable.
pub const KEEP_MIN_S: i64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Not worth a page.
    Discard,
    /// Notable.
    Keep,
    /// The rules do not know: ask the model, then the user.
    Ask,
}

/// Judge an incident that closed at `closed_epoch`. `diff_lines` is the size
/// of the fix, `None` when there is no git diff to measure.
///
/// A crash by signal is never discarded, however fast the fix was.
pub fn judge(inc: &Incident, closed_epoch: i64, diff_lines: Option<usize>) -> Verdict {
    let open_s = closed_epoch - inc.opened_epoch;
    if inc.signal.is_some() || inc.attempts >= KEEP_ATTEMPTS || open_s >= KEEP_MIN_S {
        return Verdict::Keep;
    }
    let small_fix = diff_lines.is_some_and(|n| n <= TRIVIAL_MAX_LINES);
    if inc.attempts == 1 && open_s < TRIVIAL_MAX_S && small_fix {
        return Verdict::Discard;
    }
    Verdict::Ask
}

/// An incident that never passed is worth an "open problem" page only when
/// the user fought it.
pub fn keep_abandoned(inc: &Incident) -> bool {
    inc.attempts >= KEEP_ATTEMPTS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::incident::Phase;

    fn inc(attempts: u32, signal: Option<i32>) -> Incident {
        Incident {
            signature: String::new(),
            phase: Phase::Build,
            headline: String::new(),
            file: None,
            line: None,
            error_text: String::new(),
            output_tail: String::new(),
            signal,
            opened_epoch: 1000,
            last_epoch: 1000,
            attempts,
            open_sha: None,
            excerpt: None,
            questions: Vec::new(),
        }
    }

    #[test]
    fn a_fast_small_fix_is_discarded() {
        assert_eq!(judge(&inc(1, None), 1060, Some(2)), Verdict::Discard);
    }

    #[test]
    fn effort_or_a_crash_is_kept() {
        assert_eq!(judge(&inc(3, None), 1060, Some(2)), Verdict::Keep);
        assert_eq!(judge(&inc(1, None), 1000 + KEEP_MIN_S, Some(1)), Verdict::Keep);
        assert_eq!(judge(&inc(1, Some(11)), 1030, Some(1)), Verdict::Keep);
    }

    #[test]
    fn the_middle_goes_to_the_model() {
        assert_eq!(judge(&inc(2, None), 1060, Some(2)), Verdict::Ask);
        assert_eq!(judge(&inc(1, None), 1060, Some(40)), Verdict::Ask);
        assert_eq!(judge(&inc(1, None), 1060, None), Verdict::Ask, "no diff to measure");
    }
}
