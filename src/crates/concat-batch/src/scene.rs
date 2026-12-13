// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Scene cuts, and covers that start and end on them.
//!
//! A burned-in caption usually comes and goes with a shot. Gemini's times
//! and the plate search can leave a cover a few frames to half a second
//! off the cut, so one scene's plate shows over the next shot. [`cuts`]
//! finds the cuts the way ffmpeg's `select='gt(scene,0.25)'` does: the
//! mean absolute difference between neighbouring frames (MAFD), and the
//! score `min(mafd, |mafd - previous mafd|) / 100`. [`snap`] then moves a
//! cover's edges onto a cut within [`SNAP_SECONDS`], outward always, and
//! inward only where the picture shows the plate is gone.

use crate::edges;

/// Scene score above which a frame starts a new shot (ffmpeg's usual).
pub const SCENE_THRESHOLD: f64 = 0.25;
/// How far, in seconds, a cover's edge moves to meet a cut.
pub const SNAP_SECONDS: f64 = 0.6;

/// The mean absolute difference of two equal-sized frames' luma, 0..255;
/// `None` when they differ in size.
pub fn mafd(a: &edges::Frame, b: &edges::Frame) -> Option<f64> {
    if a.width != b.width || a.height != b.height || a.rgb.len() != b.rgb.len() {
        return None;
    }
    let luma =
        |p: &[u8]| 0.299 * f64::from(p[0]) + 0.587 * f64::from(p[1]) + 0.114 * f64::from(p[2]);
    let pixels = a.rgb.len() / 3;
    if pixels == 0 {
        return None;
    }
    let sum: f64 = a
        .rgb
        .chunks_exact(3)
        .zip(b.rgb.chunks_exact(3))
        .map(|(p, q)| (luma(p) - luma(q)).abs())
        .sum();
    Some(sum / pixels as f64)
}

/// The cut times from each frame's MAFD to the frame before it, in frame
/// order (the first frame has none): ffmpeg's scene score per frame, a
/// cut where it passes [`SCENE_THRESHOLD`], at the frame's own time.
pub fn cuts_from_mafd(mafds: &[(f64, f64)]) -> Vec<f64> {
    let mut cuts = Vec::new();
    let mut previous = 0.0_f64;
    for &(time, mafd) in mafds {
        let score = (mafd.min((mafd - previous).abs()) / 100.0).clamp(0.0, 1.0);
        if score > SCENE_THRESHOLD {
            cuts.push(time);
        }
        previous = mafd;
    }
    cuts
}

/// The cuts of a video whose frames `frames` gives in order, each with its
/// time, small: see [`cuts_from_mafd`].
pub fn cuts(frames: impl Iterator<Item = (f64, edges::Frame)>) -> Vec<f64> {
    let mut last: Option<edges::Frame> = None;
    let mut mafds = Vec::new();
    for (time, frame) in frames {
        if let Some(before) = &last
            && let Some(m) = mafd(before, &frame)
        {
            mafds.push((time, m));
        }
        last = Some(frame);
    }
    cuts_from_mafd(&mafds)
}

/// The cut in `cuts` nearest to `t` within [`SNAP_SECONDS`] that `allowed`
/// accepts.
fn nearest(cuts: &[f64], t: f64, allowed: impl Fn(f64) -> bool) -> Option<f64> {
    cuts.iter()
        .copied()
        .filter(|&c| (c - t).abs() <= SNAP_SECONDS && allowed(c))
        .min_by(|a, b| (a - t).abs().total_cmp(&(b - t).abs()))
}

/// `start..end` with each edge on the nearest cut within [`SNAP_SECONDS`],
/// kept inside `lower..=upper`. An edge moves outward (earlier start,
/// later end) onto a cut freely. It moves inward only when `shows` (is the
/// cover's plate on screen at a time) says the plate is up at `seed_mid`,
/// so the picture can be trusted, and is gone both just past the cut and
/// at the edge's own margin: a cover is never pulled off text that shows.
#[allow(clippy::too_many_arguments)]
pub fn snap(
    start: f64,
    end: f64,
    cuts: &[f64],
    lower: f64,
    upper: f64,
    fps: f64,
    seed_mid: f64,
    shows: &mut dyn FnMut(f64) -> bool,
) -> (f64, f64) {
    if cuts.is_empty() || end <= start {
        return (start, end);
    }
    let frame = 1.0 / fps.max(1.0);
    let mut trusted: Option<bool> = None;
    let mut trust =
        |shows: &mut dyn FnMut(f64) -> bool| *trusted.get_or_insert_with(|| shows(seed_mid));
    let (mut s, mut e) = (start, end);
    if let Some(c) = nearest(cuts, start, |c| c >= lower && c < end)
        // Outward freely; inward only off a plate that is gone.
        && (c <= start || (trust(shows) && !shows(start + 2.0 * frame) && !shows(c - frame)))
    {
        s = c;
    }
    if let Some(c) = nearest(cuts, end, |c| c <= upper && c > s)
        && (c >= end || (trust(shows) && !shows(c + frame) && !shows(end - 3.0 * frame)))
    {
        e = c;
    }
    if e - s < frame {
        return (start, end);
    }
    (s, e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(v: u8) -> edges::Frame {
        edges::Frame {
            width: 4,
            height: 4,
            rgb: vec![v; 48],
        }
    }

    #[test]
    fn a_hard_change_is_a_cut_and_a_fade_is_not() {
        // 30 fps: dark frames, a hard cut to bright at frame 10, then a
        // slow fade (2 levels a frame) that never jumps.
        let frames = (0..40).map(|i| {
            let v = match i {
                0..10 => 20,
                10..20 => 200,
                _ => 200 - 2 * (i - 20) as u8,
            };
            (f64::from(i) / 30.0, flat(v))
        });
        let found = cuts(frames);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!((found[0] - 10.0 / 30.0).abs() < 1e-9);
    }

    #[test]
    fn edges_move_outward_onto_cuts_within_the_reach() {
        let cuts = [1.0, 5.0, 9.0];
        let mut never = |_: f64| panic!("an outward snap reads no frame");
        // Start 1.4 snaps back to the cut at 1.0; end 4.7 forward to 5.0.
        let (s, e) = snap(1.4, 4.7, &cuts, 0.0, 10.0, 30.0, 3.0, &mut never);
        assert_eq!((s, e), (1.0, 5.0));
        // Too far: untouched.
        let (s, e) = snap(2.0, 4.0, &cuts, 0.0, 10.0, 30.0, 3.0, &mut never);
        assert_eq!((s, e), (2.0, 4.0));
    }

    #[test]
    fn an_edge_never_crosses_its_neighbours_limits() {
        let cuts = [1.0, 5.0];
        let mut no = |_: f64| false;
        // The cut at 5.0 lies past the next caption's limit at 4.9.
        let (s, e) = snap(1.2, 4.7, &cuts, 1.1, 4.9, 30.0, 3.0, &mut no);
        assert_eq!((s, e), (1.2, 4.7));
    }

    #[test]
    fn an_edge_moves_inward_only_where_the_plate_is_gone() {
        let cuts = [5.0];
        // The plate shows up to 5.0 and not after: the end that ran into
        // the next shot comes back to the cut.
        let mut until_cut = |t: f64| t < 5.0;
        let (_, e) = snap(2.0, 5.5, &cuts, 0.0, 10.0, 30.0, 3.0, &mut until_cut);
        assert_eq!(e, 5.0);
        // The plate still shows after the cut: the end stays.
        let mut longer = |t: f64| t < 5.6;
        let (_, e) = snap(2.0, 5.5, &cuts, 0.0, 10.0, 30.0, 3.0, &mut longer);
        assert_eq!(e, 5.5);
        // The plate is never seen (text over the picture): nothing is
        // trusted, so nothing moves inward.
        let mut blind = |_: f64| false;
        let (_, e) = snap(2.0, 5.5, &cuts, 0.0, 10.0, 30.0, 3.0, &mut blind);
        assert_eq!(e, 5.5);
    }

    #[test]
    fn a_start_before_its_shot_moves_up_to_the_cut() {
        let cuts = [2.0];
        // The plate first shows at 2.0; the cover began at 1.6.
        let mut from_cut = |t: f64| t >= 2.0;
        let (s, _) = snap(1.6, 4.0, &cuts, 0.0, 10.0, 30.0, 3.0, &mut from_cut);
        assert_eq!(s, 2.0);
    }
}
