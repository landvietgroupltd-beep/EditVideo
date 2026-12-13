// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Frame-accurate caption edges.
//!
//! Gemini's times for a piece of on-screen text are good to a second or so;
//! a cover that starts late shows the old words for a beat. The box behind
//! the words is the tell: where its background colour fills the box's
//! border band, the caption is up. [`refine`] walks the frames around
//! Gemini's times and puts the edges on the frames where the box appears
//! and goes, with a little margin, never inside Gemini's own span.
//! [`locate_box`] finds the plate itself, which Gemini's box often misses.
//!
//! Nothing here decodes video: the frames come from the caller's closure,
//! so every function is pure and testable with synthetic frames.

/// One decoded frame, `width` by `height`, RGB, row-major.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// Pixels across.
    pub width: u32,
    /// Pixels down.
    pub height: u32,
    /// `width * height * 3` bytes, RGB.
    pub rgb: Vec<u8>,
}

/// The share of the box's size, on each side, that its border band is.
const BAND: f64 = 0.12;
/// How much of the band has to be the background for the box to be up.
const PRESENT_SHARE: f64 = 0.6;
/// Euclidean RGB distance under which a pixel is the background colour,
/// about ΔE 12.
const NEAR: f64 = 30.0;
/// The longest [`refine`] walks from the seed either way, in seconds.
const WALK_CAP: f64 = 30.0;
/// Frames of margin before the first frame the box shows.
const LEAD_FRAMES: f64 = 2.0;
/// Frames after the last frame the box shows: that frame itself and two
/// of margin.
const TAIL_FRAMES: f64 = 3.0;
/// Seconds added either side of Gemini's times when the box is never seen.
const FALLBACK: f64 = 0.5;

/// The pixels of `frame`'s border band of `box_permille` (the outer 12 %
/// of the box on each side), in reading order. Empty for a box with no
/// pixels in the frame.
fn band(frame: &Frame, box_permille: [u16; 4]) -> Vec<[u8; 3]> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    if frame.rgb.len() < w * h * 3 {
        return Vec::new();
    }
    let edge = |permille: u32, size: usize| -> usize {
        ((u64::from(permille) * size as u64) / 1000).min(size as u64) as usize
    };
    let [x, y, bw, bh] = box_permille.map(u32::from);
    let (x0, x1) = (edge(x, w), edge(x + bw, w));
    let (y0, y1) = (edge(y, h), edge(y + bh, h));
    if x1 <= x0 || y1 <= y0 {
        return Vec::new();
    }
    let thick = |span: usize| ((span as f64 * BAND).round() as usize).max(1);
    let (tx, ty) = (thick(x1 - x0), thick(y1 - y0));
    let mut pixels = Vec::new();
    for row in y0..y1 {
        let edge_row = row < y0 + ty || row + ty >= y1;
        for col in x0..x1 {
            if edge_row || col < x0 + tx || col + tx >= x1 {
                let at = (row * w + col) * 3;
                pixels.push([frame.rgb[at], frame.rgb[at + 1], frame.rgb[at + 2]]);
            }
        }
    }
    pixels
}

/// Whether `a` and `b` are one colour to the eye: within ΔE ≈ 12
/// (Euclidean RGB under 30).
pub fn same_colour(a: [u8; 3], b: [u8; 3]) -> bool {
    let distance: f64 = a
        .iter()
        .zip(b)
        .map(|(&a, b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    distance.sqrt() < NEAR
}

/// Whether the box `box_permille` (`[x, y, w, h]`, 0..=1000 of the frame,
/// origin top-left) is on screen in `frame`: at least 60 % of its border
/// band is within ΔE ≈ 12 (Euclidean RGB under 30) of `bg`.
pub fn box_present(frame: &Frame, box_permille: [u16; 4], bg: [u8; 3]) -> bool {
    let pixels = band(frame, box_permille);
    if pixels.is_empty() {
        return false;
    }
    let near = pixels
        .iter()
        .filter(|&&pixel| same_colour(pixel, bg))
        .count();
    near as f64 >= PRESENT_SHARE * pixels.len() as f64
}

/// The first and last frames, as times, where the box shows, with margin:
/// `(first - 2/fps, last + 3/fps)`, kept inside `lower..=upper` and
/// floored at 0.
///
/// `lower` and `upper` are hard limits: the caller passes the previous
/// caption's seed end and the next caption's seed start (or 0 and the
/// video's length), so a caption in the same box just before or after is
/// never taken for this one. Inside them the answer is the run of frames
/// with the box that holds the seed: a frame with the box is looked for in
/// `seed_start..=seed_end`, from its middle outward, and the run is walked
/// frame by frame backward and forward from there while the box stays (at
/// most 30 s either way). A frame the closure has no picture for (past the
/// video's end) counts as one without the box. When no frame of the seed
/// has the box, the answer is the seed widened by half a second either
/// side, inside the limits.
///
/// The answer never shrinks the seed: it holds at least
/// `seed_start..=seed_end`, inside the limits. A small logo the band test
/// sees for a moment, or a plate that grows in before its border matches,
/// keeps Gemini's span rather than flashing the old words.
#[allow(clippy::too_many_arguments)]
pub fn refine(
    frames: &mut dyn FnMut(f64) -> Option<Frame>,
    fps: f64,
    seed_start: f64,
    seed_end: f64,
    box_permille: [u16; 4],
    bg: [u8; 3],
    lower: f64,
    upper: f64,
) -> (f64, f64) {
    let lower = lower.max(0.0);
    let upper = upper.max(lower);
    let inside = |(start, end): (f64, f64)| (start.clamp(lower, upper), end.clamp(lower, upper));
    let fallback = inside((seed_start - FALLBACK, seed_end + FALLBACK));
    if !(fps.is_finite() && fps > 0.0) || seed_end < seed_start {
        return fallback;
    }
    // Frame indices: the first and last frames inside the limits, and the
    // seed's, kept inside them.
    let (low, high) = ((lower * fps).ceil() as u64, (upper * fps).floor() as u64);
    if high < low {
        return fallback;
    }
    let index = |seconds: f64| ((seconds * fps).round().max(0.0) as u64).clamp(low, high);
    let (seed_low, seed_high) = (index(seed_start), index(seed_end));
    let mut present =
        |i: u64| frames(i as f64 / fps).is_some_and(|frame| box_present(&frame, box_permille, bg));
    // From the seed's middle outward: middle, one before, one after, ...
    let middle = (seed_low + seed_high) / 2;
    let reach = (middle - seed_low).max(seed_high - middle);
    let anchor = (0..=reach)
        .flat_map(|step| [middle.checked_sub(step), (step > 0).then(|| middle + step)])
        .flatten()
        .filter(|&i| (seed_low..=seed_high).contains(&i))
        .find(|&i| present(i));
    let Some(anchor) = anchor else {
        return fallback;
    };
    let cap = (WALK_CAP * fps).ceil() as u64;
    let mut first = anchor;
    while first > low && anchor - first < cap && present(first - 1) {
        first -= 1;
    }
    let mut last = anchor;
    while last < high && last - anchor < cap && present(last + 1) {
        last += 1;
    }
    inside((
        ((first as f64 - LEAD_FRAMES) / fps).min(seed_start),
        ((last as f64 + TAIL_FRAMES) / fps).max(seed_end),
    ))
}

/// How far around Gemini's box [`locate_box`] looks for the plate: this
/// share of the box's width left and right of it.
const SEARCH_X: f64 = 0.5;
/// ... and this share of its height above and below it.
const SEARCH_Y: f64 = 2.0;
/// The least share of the plate's bounding box its colour fills (the rest
/// is the words on it and its rounded corners).
const PLATE_FILL: f64 = 0.4;
/// The plate's size against Gemini's box: at least this share of it ...
const PLATE_MIN: f64 = 0.25;
/// ... and at most this many times it.
const PLATE_MAX: f64 = 3.0;

/// Where [`locate_box`] looks for the plate of `box_permille`, in
/// per-mille, inside the frame: half the box's width either side of it and
/// twice its height above and below.
pub fn search_area(box_permille: [u16; 4]) -> [u16; 4] {
    let [x, y, w, h] = box_permille.map(f64::from);
    let edge = |v: f64| v.clamp(0.0, 1000.0).round() as u16;
    let (x0, x1) = (edge(x - SEARCH_X * w), edge(x + w + SEARCH_X * w));
    let (y0, y1) = (edge(y - SEARCH_Y * h), edge(y + h + SEARCH_Y * h));
    [x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)]
}

/// The plate behind a caption as the frame shows it, `[x, y, w, h]` in
/// per-mille like `box_permille`: Gemini's boxes are often smaller than
/// the plate or beside it, and a cover on Gemini's box leaves the plate's
/// edges, or covers the picture next to it.
///
/// The plate is the patch of `bg` holding the pixel of that colour
/// nearest the box's centre, looked for within half the box's width
/// either side of it and twice its height above and below. It is no plate
/// (`None`) when the patch runs into a side of that search area that is
/// not the frame's edge (the colour is the scene's, not a plate's), fills
/// under 40 % of its bounding box, or is under a quarter or over three
/// times the size of Gemini's box.
pub fn locate_box(frame: &Frame, box_permille: [u16; 4], bg: [u8; 3]) -> Option<[u16; 4]> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    if w == 0 || h == 0 || frame.rgb.len() < w * h * 3 {
        return None;
    }
    let [x, y, bw, bh] = box_permille.map(f64::from);
    if bw <= 0.0 || bh <= 0.0 {
        return None;
    }
    let pixel = |permille: u16, size: usize| (usize::from(permille) * size / 1000).min(size);
    let [ax, ay, aw, ah] = search_area(box_permille);
    let (x0, x1) = (pixel(ax, w), pixel(ax + aw, w));
    let (y0, y1) = (pixel(ay, h), pixel(ay + ah, h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let near = |col: usize, row: usize| {
        let at = (row * w + col) * 3;
        same_colour([frame.rgb[at], frame.rgb[at + 1], frame.rgb[at + 2]], bg)
    };
    let (cx, cy) = (
        (x + bw / 2.0) / 1000.0 * w as f64,
        (y + bh / 2.0) / 1000.0 * h as f64,
    );
    let mut seed = None;
    let mut best = f64::MAX;
    for row in y0..y1 {
        for col in x0..x1 {
            let d = (col as f64 + 0.5 - cx).powi(2) + (row as f64 + 0.5 - cy).powi(2);
            if d < best && near(col, row) {
                best = d;
                seed = Some((col, row));
            }
        }
    }
    let seed = seed?;
    // The patch: four-connected pixels of the colour, inside the area.
    let rw = x1 - x0;
    let mut seen = vec![false; rw * (y1 - y0)];
    let mut stack = vec![seed];
    seen[(seed.1 - y0) * rw + seed.0 - x0] = true;
    let (mut count, mut left, mut right, mut top, mut bottom) =
        (0usize, seed.0, seed.0, seed.1, seed.1);
    while let Some((col, row)) = stack.pop() {
        count += 1;
        left = left.min(col);
        right = right.max(col);
        top = top.min(row);
        bottom = bottom.max(row);
        let steps = [
            (col > x0).then(|| (col - 1, row)),
            (col + 1 < x1).then(|| (col + 1, row)),
            (row > y0).then(|| (col, row - 1)),
            (row + 1 < y1).then(|| (col, row + 1)),
        ];
        for (c, r) in steps.into_iter().flatten() {
            let i = (r - y0) * rw + c - x0;
            if !seen[i] && near(c, r) {
                seen[i] = true;
                stack.push((c, r));
            }
        }
    }
    let runs_off = (left == x0 && x0 > 0)
        || (right + 1 == x1 && x1 < w)
        || (top == y0 && y0 > 0)
        || (bottom + 1 == y1 && y1 < h);
    let bounding = (right - left + 1) * (bottom - top + 1);
    if runs_off || (count as f64) < PLATE_FILL * bounding as f64 {
        return None;
    }
    let permille = |px: usize, size: usize| (px * 1000).div_ceil(size).min(1000) as u16;
    let floor = |px: usize, size: usize| (px * 1000 / size).min(1000) as u16;
    let (px0, py0) = (floor(left, w), floor(top, h));
    let (px1, py1) = (permille(right + 1, w), permille(bottom + 1, h));
    let found = [px0, py0, px1 - px0, py1 - py0];
    let size = f64::from(found[2]) * f64::from(found[3]);
    let given = bw * bh;
    (PLATE_MIN * given..=PLATE_MAX * given)
        .contains(&size)
        .then_some(found)
}

/// The median colour of the box's border band, channel by channel: the
/// background to look for when Gemini's colour is not on solid ground.
/// Black for a box with no pixels in the frame.
pub fn sample_bg(frame: &Frame, box_permille: [u16; 4]) -> [u8; 3] {
    let pixels = band(frame, box_permille);
    if pixels.is_empty() {
        return [0, 0, 0];
    }
    let mut out = [0u8; 3];
    for (channel, slot) in out.iter_mut().enumerate() {
        let mut values: Vec<u8> = pixels.iter().map(|pixel| pixel[channel]).collect();
        values.sort_unstable();
        *slot = values[values.len() / 2];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREEN: [u8; 3] = [20, 200, 40];

    /// A `w` by `h` frame of `base` with `fill` over `box_permille`.
    fn frame_with(w: u32, h: u32, base: [u8; 3], fill: Option<([u16; 4], [u8; 3])>) -> Frame {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for row in 0..h {
            for col in 0..w {
                let inside = fill.is_some_and(|([x, y, bw, bh], _)| {
                    let (px, py) = (col * 1000 / w, row * 1000 / h);
                    px >= u32::from(x)
                        && px < u32::from(x + bw)
                        && py >= u32::from(y)
                        && py < u32::from(y + bh)
                });
                let colour = match fill {
                    Some((_, colour)) if inside => colour,
                    _ => base,
                };
                rgb.extend_from_slice(&colour);
            }
        }
        Frame {
            width: w,
            height: h,
            rgb,
        }
    }

    #[test]
    fn box_present_on_solid_green() {
        let at = [200, 600, 600, 200];
        let mut green = frame_with(100, 100, [0, 0, 0], Some((at, GREEN)));
        // White words in the middle of the box do not hide it.
        for row in 64..76 {
            for col in 30..70 {
                let i = (row * 100 + col) * 3;
                green.rgb[i..i + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
        assert!(box_present(&green, at, GREEN));
        // A shade off still counts.
        assert!(box_present(&green, at, [30, 190, 50]));
        let black = frame_with(100, 100, [0, 0, 0], None);
        assert!(!box_present(&black, at, GREEN));
    }

    #[test]
    fn refine_finds_exact_frames() {
        let fps = 30.0;
        let at = [100, 700, 800, 100];
        let with = frame_with(64, 64, [0, 0, 0], Some((at, GREEN)));
        let without = frame_with(64, 64, [0, 0, 0], None);
        let mut asked = Vec::new();
        let mut frames = |t: f64| {
            let i = (t * fps).round() as i64;
            asked.push(i);
            (i < 150).then(|| {
                if (31..=89).contains(&i) {
                    with.clone()
                } else {
                    without.clone()
                }
            })
        };
        let (start, end) = refine(&mut frames, fps, 1.4, 2.6, at, GREEN, 0.0, 5.0);
        assert!((start - 29.0 / 30.0).abs() < 1e-9, "{start}");
        assert!((end - 92.0 / 30.0).abs() < 1e-9, "{end}");
        assert!(asked.iter().all(|i| (0..=123).contains(i)), "{asked:?}");
    }

    #[test]
    fn refine_falls_back_when_the_box_never_shows() {
        let without = frame_with(32, 32, [0, 0, 0], None);
        let mut frames = |_t: f64| Some(without.clone());
        let (start, end) = refine(
            &mut frames,
            30.0,
            0.2,
            2.0,
            [0, 0, 500, 500],
            GREEN,
            0.0,
            10.0,
        );
        assert_eq!((start, end), (0.0, 2.5));
    }

    #[test]
    fn refine_floors_the_start_at_zero() {
        let at = [0, 0, 1000, 1000];
        let green = frame_with(16, 16, GREEN, None);
        let mut frames = |_t: f64| Some(green.clone());
        let (start, _) = refine(&mut frames, 30.0, 0.5, 1.0, at, GREEN, 0.0, 10.0);
        assert_eq!(start, 0.0);
    }

    /// Frames at 30 fps up to frame `len`, with the green box on frames
    /// `first..=last` and without it elsewhere.
    fn sequence((first, last): (i64, i64), len: i64) -> impl FnMut(f64) -> Option<Frame> {
        let at = [100, 700, 800, 100];
        let with = frame_with(100, 100, [0, 0, 0], Some((at, GREEN)));
        let without = frame_with(100, 100, [0, 0, 0], None);
        move |t: f64| {
            let i = (t * 30.0).round() as i64;
            (0..len).contains(&i).then(|| {
                if (first..=last).contains(&i) {
                    with.clone()
                } else {
                    without.clone()
                }
            })
        }
    }

    #[test]
    fn refine_stops_at_neighbour() {
        // Two captions in the same box, back to back: the box never leaves.
        let at = [100, 700, 800, 100];
        let mut frames = sequence((0, 119), 200);
        let (a_start, a_end) = refine(&mut frames, 30.0, 0.5, 1.8, at, GREEN, 0.0, 2.2);
        let (b_start, b_end) = refine(&mut frames, 30.0, 2.2, 3.8, at, GREEN, 1.8, 10.0);
        assert_eq!(a_start, 0.0);
        assert!(a_end <= 2.2, "{a_end}");
        assert!(b_start >= 1.8, "{b_start}");
        assert!((b_end - 122.0 / 30.0).abs() < 1e-9, "{b_end}");
        // The fallback keeps to the bounds too.
        let mut blank = sequence((1, 0), 200);
        let (start, end) = refine(&mut blank, 30.0, 2.2, 3.8, at, GREEN, 2.0, 4.0);
        assert_eq!((start, end), (2.0, 4.0));
    }

    #[test]
    fn refine_walks_past_old_reach() {
        // Up 2.5 s before Gemini says, and on to the end of the seed.
        let at = [100, 700, 800, 100];
        let mut frames = sequence((30, 150), 300);
        let (start, end) = refine(&mut frames, 30.0, 3.5, 5.0, at, GREEN, 0.0, 10.0);
        assert!((start - 28.0 / 30.0).abs() < 1e-9, "{start}");
        assert!((end - 153.0 / 30.0).abs() < 1e-9, "{end}");
    }

    #[test]
    fn refine_never_shrinks_the_seed() {
        // A small logo the band test sees for a moment only (f032's 快手):
        // the cover keeps at least Gemini's span.
        let at = [100, 700, 800, 100];
        let mut frames = sequence((40, 50), 300);
        let (start, end) = refine(&mut frames, 30.0, 1.0, 2.0, at, GREEN, 0.0, 10.0);
        assert_eq!((start, end), (1.0, 2.0));
        // Inside the neighbours' limits still.
        let (start, end) = refine(&mut frames, 30.0, 1.0, 2.0, at, GREEN, 1.2, 1.9);
        assert_eq!((start, end), (1.2, 1.9));
    }

    #[test]
    fn locate_box_finds_the_plate_beside_geminis_box() {
        let pink = [0x9d, 0x73, 0x72];
        let plate = [60, 690, 880, 130];
        let mut frame = frame_with(240, 426, pink, Some((plate, GREEN)));
        // White words across the plate's middle.
        for row in 300..320 {
            for col in 40..200 {
                let i = (row * 240 + col) * 3;
                frame.rgb[i..i + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
        // Gemini's box below the plate, half on the pink.
        let found = locate_box(&frame, [132, 845, 736, 97], GREEN).expect("a plate");
        let [x, y, w, h] = found.map(i32::from);
        for (got, want) in [(x, 60), (y, 690), (x + w, 940), (y + h, 820)] {
            assert!((got - want).abs() <= 5, "{found:?}");
        }
        // The scene's colour is no plate: its patch runs off the search.
        assert_eq!(locate_box(&frame, [132, 845, 736, 97], pink), None);
        // Nothing of the colour, nothing found.
        assert_eq!(locate_box(&frame, plate, [0, 0, 255]), None);
    }

    #[test]
    fn locate_box_refuses_an_outline_and_the_wrong_size() {
        let pink = [0x9d, 0x73, 0x72];
        let gemini = [400, 500, 100, 50];
        // A thin green outline fills under 40 % of its bounding box.
        let mut frame = frame_with(240, 426, pink, None);
        let (w, h) = (240usize, 426usize);
        let (c0, c1, r0, r1) = (96usize, 119usize, 207usize, 240usize);
        for row in r0..=r1 {
            for col in c0..=c1 {
                if row == r0 || row == r1 || col == c0 || col == c1 {
                    let i = (row * w + col) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&GREEN);
                }
            }
        }
        assert!(r1 < h);
        assert_eq!(locate_box(&frame, gemini, GREEN), None);
        // A solid plate over three times Gemini's box, inside the search.
        let big = frame_with(240, 426, pink, Some(([360, 440, 180, 160], GREEN)));
        assert_eq!(locate_box(&big, gemini, GREEN), None);
        // A speck under a quarter of it.
        let speck = frame_with(240, 426, pink, Some(([440, 515, 25, 12], GREEN)));
        assert_eq!(locate_box(&speck, gemini, GREEN), None);
        // The right size is found.
        let right = frame_with(240, 426, pink, Some(([390, 490, 120, 70], GREEN)));
        assert!(locate_box(&right, gemini, GREEN).is_some());
        assert_eq!(search_area(gemini), [350, 400, 200, 250]);
    }

    #[test]
    fn sample_bg_is_the_band_median() {
        let at = [200, 200, 600, 600];
        let mut frame = frame_with(100, 100, [0, 0, 0], Some((at, GREEN)));
        // A few odd pixels on the band do not move the median.
        for col in 20..30 {
            let i = (20 * 100 + col) * 3;
            frame.rgb[i..i + 3].copy_from_slice(&[255, 0, 255]);
        }
        assert_eq!(sample_bg(&frame, at), GREEN);
        assert_eq!(sample_bg(&frame, [0, 0, 0, 0]), [0, 0, 0]);
    }
}
