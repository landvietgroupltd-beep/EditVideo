// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Voice fitting: decides how a spoken line is made to fit its slot on the
//! timeline, in the order of spec section 5.7. Silence after the slot is
//! used first, then faster speech, then a small stretch, then a rewrite of
//! the line, and finally a review by a person.
//!
//! The batch voice step fits with [`fit_after_rewrite`]: every line too
//! long is rewritten once (all of them in one question), and what is still
//! too long is sped up by at most [`MAX_TEMPO`] or else reviewed.

/// The time window a spoken line must fit into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    /// Start of the slot, in seconds.
    pub start: f64,
    /// End of the slot, in seconds.
    pub end: f64,
    /// Silence after the slot, until the next segment or the video end.
    pub room_after: f64,
}

/// The outcome of fitting one spoken line.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The line fits; place it at `start`.
    Place {
        /// Where to place the line, in seconds.
        start: f64,
    },
    /// Speak the line faster.
    Speak {
        /// Speech speed to use.
        speed: f32,
    },
    /// Stretch the line's audio by `ratio` to fit.
    Stretch {
        /// Time ratio to apply to the audio.
        ratio: f64,
    },
    /// Ask for the line to be rewritten shorter.
    Rewrite,
    /// No automatic fit is left; a person must review the line.
    NeedsReview(String),
}

/// The longest a line in `slot` may be: the slot and the silence after it.
pub fn budget(slot: &Slot) -> f64 {
    (slot.end - slot.start) + slot.room_after
}

/// The fastest a line still too long after its rewrite is played: past a
/// quarter faster it sounds hurried.
pub const MAX_TEMPO: f64 = 1.25;

/// What a line needs to fit its slot once it has had its one rewrite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fit {
    /// It fits as it is.
    Fits,
    /// Played `tempo` times as fast, at most [`MAX_TEMPO`], it fits.
    SpeedUp {
        /// How many times as fast.
        tempo: f64,
    },
    /// Too long even at [`MAX_TEMPO`]: played that fast, and a person
    /// looks at it.
    TooLong,
}

/// How a line of `spoken` seconds is made to fit `slot` with no more
/// rewrites and no more reads.
pub fn fit_after_rewrite(slot: &Slot, spoken: f64) -> Fit {
    let budget = budget(slot);
    if spoken <= budget {
        Fit::Fits
    } else if budget > 0.0 && spoken / budget <= MAX_TEMPO {
        Fit::SpeedUp {
            tempo: spoken / budget,
        }
    } else {
        Fit::TooLong
    }
}

/// Decides how to fit a spoken line of `spoken` seconds into `slot`.
///
/// `speed_used` is the speech speed already used, `stretched` tells whether
/// the audio was already stretched, and `rewrites` counts the rewrites done.
pub fn decide(
    slot: &Slot,
    spoken: f64,
    speed_used: f32,
    stretched: bool,
    rewrites: u32,
) -> Decision {
    let budget = budget(slot);
    if spoken <= budget {
        return Decision::Place { start: slot.start };
    }
    if speed_used < 1.2 {
        let speed = (f64::from(speed_used) * spoken / budget).min(1.2) as f32;
        return Decision::Speak { speed };
    }
    if !stretched && spoken / budget <= 1.15 {
        return Decision::Stretch {
            ratio: budget / spoken,
        };
    }
    if rewrites < 2 {
        return Decision::Rewrite;
    }
    Decision::NeedsReview(format!("{} line does not fit", mmss(slot.start)))
}

/// Formats seconds as `mm:ss`.
fn mmss(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(start: f64, end: f64, room_after: f64) -> Slot {
        Slot {
            start,
            end,
            room_after,
        }
    }

    #[test]
    fn fits_in_slot() {
        let d = decide(&slot(0.0, 3.0, 0.0), 2.5, 1.0, false, 0);
        assert_eq!(d, Decision::Place { start: 0.0 });
    }

    #[test]
    fn uses_silence_after_before_speeding() {
        let d = decide(&slot(0.0, 3.0, 1.0), 3.8, 1.0, false, 0);
        assert_eq!(d, Decision::Place { start: 0.0 });
    }

    #[test]
    fn speeds_up_when_over() {
        let d = decide(&slot(0.0, 3.0, 0.0), 3.3, 1.0, false, 0);
        match d {
            Decision::Speak { speed } => assert!((speed - 1.1).abs() < 0.01, "speed {speed}"),
            other => panic!("expected Speak, got {other:?}"),
        }
    }

    #[test]
    fn stretches_within_15_percent() {
        let d = decide(&slot(0.0, 3.0, 0.0), 3.3, 1.2, false, 0);
        match d {
            Decision::Stretch { ratio } => {
                assert!((ratio - 3.0 / 3.3).abs() < 1e-9, "ratio {ratio}")
            }
            other => panic!("expected Stretch, got {other:?}"),
        }
    }

    #[test]
    fn rewrites_twice_then_review() {
        let s = slot(0.0, 3.0, 0.0);
        assert_eq!(decide(&s, 4.0, 1.2, true, 0), Decision::Rewrite);
        assert_eq!(decide(&s, 4.0, 1.2, true, 1), Decision::Rewrite);
        assert!(matches!(
            decide(&s, 4.0, 1.2, true, 2),
            Decision::NeedsReview(_)
        ));
    }

    #[test]
    fn after_the_rewrite_a_line_is_sped_up_a_quarter_at_most() {
        let s = slot(0.0, 3.0, 1.0);
        assert_eq!(fit_after_rewrite(&s, 4.0), Fit::Fits);
        assert_eq!(fit_after_rewrite(&s, 5.0), Fit::SpeedUp { tempo: 1.25 });
        assert_eq!(fit_after_rewrite(&s, 5.1), Fit::TooLong);
        assert_eq!(fit_after_rewrite(&slot(1.0, 1.0, 0.0), 0.5), Fit::TooLong);
    }

    #[test]
    fn no_room_left_is_needs_review() {
        let d = decide(&slot(0.0, 3.0, 0.0), 4.0, 1.2, true, 2);
        match d {
            Decision::NeedsReview(msg) => assert_eq!(msg, "00:00 line does not fit"),
            other => panic!("expected NeedsReview, got {other:?}"),
        }
    }
}
