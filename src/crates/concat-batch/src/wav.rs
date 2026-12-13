// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Small things read from PCM WAV files: their samples, where speech is,
//! and the AI's voice times set on the speech the file really holds.

/// The samples of `wav`, a 16-bit PCM RIFF/WAVE file, mixed to one
/// channel, and its rate; `None` when it is not such a file.
pub fn mono_samples(wav: &[u8]) -> Option<(Vec<f32>, u32)> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let mut at = 12;
    let mut format: Option<(u32, usize, u16)> = None;
    while at + 8 <= wav.len() {
        let size = u32::from_le_bytes(wav[at + 4..at + 8].try_into().ok()?) as usize;
        let body = at + 8;
        match &wav[at..at + 4] {
            b"fmt " if body + 16 <= wav.len() => {
                let channels = u16::from_le_bytes(wav[body + 2..body + 4].try_into().ok()?);
                let rate = u32::from_le_bytes(wav[body + 4..body + 8].try_into().ok()?);
                let bits = u16::from_le_bytes(wav[body + 14..body + 16].try_into().ok()?);
                format = Some((rate, usize::from(channels), bits));
            }
            b"data" => {
                let (rate, channels, bits) = format?;
                if bits != 16 || channels == 0 || rate == 0 {
                    return None;
                }
                let end = (body + size).min(wav.len());
                let mono = wav[body..end]
                    .chunks_exact(2 * channels)
                    .map(|frame| {
                        frame
                            .chunks_exact(2)
                            .map(|s| f32::from(i16::from_le_bytes([s[0], s[1]])))
                            .sum::<f32>()
                            / (channels as f32 * 32768.0)
                    })
                    .collect();
                return Some((mono, rate));
            }
            _ => {}
        }
        at = body + size + (size & 1);
    }
    None
}

/// Level over which a 20 ms window holds speech: -35 dBFS.
const SPEECH_LEVEL: f32 = 0.017_782_8;
/// The window the level is measured over, in seconds.
const SPEECH_WINDOW: f64 = 0.02;
/// Gaps shorter than this, in seconds, are inside one stretch of speech.
const SPEECH_GAP: f64 = 0.15;
/// Stretches shorter than this, in seconds, are clicks, not speech.
const SPEECH_MIN: f64 = 0.1;

/// The stretches of speech in `samples` at `rate`, as `(start, end)`
/// seconds: 20 ms windows over -35 dBFS, gaps under 0.15 s bridged,
/// pieces under 0.1 s dropped. Meant for the isolated voice stem.
pub fn speech_spans(samples: &[f32], rate: u32) -> Vec<(f64, f64)> {
    if rate == 0 {
        return Vec::new();
    }
    let step = ((f64::from(rate) * SPEECH_WINDOW).round() as usize).max(1);
    let seconds = |i: usize| (i * step) as f64 / f64::from(rate);
    let mut spans: Vec<(f64, f64)> = Vec::new();
    let mut open: Option<usize> = None;
    let windows = samples.len().div_ceil(step);
    for i in 0..=windows {
        let loud = samples
            .get(i * step..((i + 1) * step).min(samples.len()))
            .is_some_and(|w| {
                !w.is_empty()
                    && (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt()
                        >= SPEECH_LEVEL
            });
        match (loud, open) {
            (true, None) => open = Some(i),
            (false, Some(from)) => {
                let (s, e) = (seconds(from), seconds(i));
                match spans.last_mut() {
                    Some(last) if s - last.1 < SPEECH_GAP => last.1 = e,
                    _ => spans.push((s, e)),
                }
                open = None;
            }
            _ => {}
        }
    }
    spans.retain(|(s, e)| e - s >= SPEECH_MIN);
    spans
}

/// How far, in seconds, a voice segment's start moves to meet speech.
const ALIGN_REACH: f64 = 1.2;

/// `segments` (`(start, end)` seconds, in order) moved onto the speech in
/// `spans`: each start onto the nearest start of speech within
/// [`ALIGN_REACH`] that comes after the segment before, and each end onto
/// the end of the last stretch of speech that starts inside the segment,
/// before the next one. A segment with no speech near is left where it
/// is. Ends never pass the next segment's start nor `duration`.
pub fn align_voice(
    segments: &[(f64, f64)],
    spans: &[(f64, f64)],
    duration: f64,
) -> Vec<(f64, f64)> {
    let mut starts = Vec::with_capacity(segments.len());
    let mut floor = 0.0_f64;
    let mut used = 0;
    for &(start, _) in segments {
        let pick = spans
            .iter()
            .enumerate()
            .skip(used)
            .filter(|(_, s)| s.0 >= floor && (s.0 - start).abs() <= ALIGN_REACH)
            .min_by(|a, b| (a.1.0 - start).abs().total_cmp(&(b.1.0 - start).abs()));
        let new = match pick {
            Some((i, s)) => {
                used = i + 1;
                s.0
            }
            None => start.max(floor),
        };
        starts.push(new);
        floor = new + 0.05;
    }
    let mut out = Vec::with_capacity(segments.len());
    for (i, &(start, end)) in segments.iter().enumerate() {
        let new_start = starts[i];
        let upper = starts.get(i + 1).copied().unwrap_or(duration).min(duration);
        let heard = spans
            .iter()
            .filter(|s| s.0 >= new_start - 1e-6 && s.0 < upper)
            .map(|s| s.1.min(upper))
            .fold(None, |best: Option<f64>, e| {
                Some(best.map_or(e, |b| b.max(e)))
            });
        let new_end = match heard {
            Some(e) if (e - end).abs() <= 2.0 * ALIGN_REACH && e > new_start => e,
            _ => (end - start + new_start).min(upper),
        };
        out.push((
            new_start,
            new_end
                .max(new_start + 0.05)
                .min(upper.max(new_start + 0.05)),
        ));
    }
    out
}

/// `wav`, a RIFF/WAVE file, padded with silence or cut so its sound lasts
/// `seconds`; `None` when it is within a sample frame already, or is not a
/// WAV this understands. Chunks after the sound are dropped.
pub fn fit_length(wav: &[u8], seconds: f64) -> Option<Vec<u8>> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" || !seconds.is_finite() {
        return None;
    }
    let mut at = 12;
    let mut format: Option<(u32, u16)> = None;
    while at + 8 <= wav.len() {
        let id = &wav[at..at + 4];
        let size = u32::from_le_bytes(wav[at + 4..at + 8].try_into().ok()?) as usize;
        let body = at + 8;
        if id == b"fmt " && body + 16 <= wav.len() {
            let rate = u32::from_le_bytes(wav[body + 4..body + 8].try_into().ok()?);
            let align = u16::from_le_bytes(wav[body + 12..body + 14].try_into().ok()?);
            format = Some((rate, align));
        } else if id == b"data" {
            let (rate, align) = format?;
            if rate == 0 || align == 0 {
                return None;
            }
            let align = usize::from(align);
            let have = size.min(wav.len() - body) / align * align;
            let want = (seconds.max(0.0) * f64::from(rate)).round() as usize * align;
            if have.abs_diff(want) <= align {
                return None;
            }
            let mut out = Vec::with_capacity(body + want);
            out.extend_from_slice(&wav[..body]);
            out.extend_from_slice(&wav[body..body + have.min(want)]);
            out.resize(body + want, 0);
            out[at + 4..at + 8].copy_from_slice(&(want as u32).to_le_bytes());
            let riff = (out.len() - 8) as u32;
            out[4..8].copy_from_slice(&riff.to_le_bytes());
            return Some(out);
        }
        at = body + size + (size & 1);
    }
    None
}

/// Seconds of sound in `wav`, a RIFF/WAVE file; `None` when it is not one.
pub fn seconds_of(wav: &[u8]) -> Option<f64> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let mut at = 12;
    let mut format: Option<(u32, u16)> = None;
    while at + 8 <= wav.len() {
        let size = u32::from_le_bytes(wav[at + 4..at + 8].try_into().ok()?) as usize;
        let body = at + 8;
        match &wav[at..at + 4] {
            b"fmt " if body + 16 <= wav.len() => {
                let rate = u32::from_le_bytes(wav[body + 4..body + 8].try_into().ok()?);
                let align = u16::from_le_bytes(wav[body + 12..body + 14].try_into().ok()?);
                format = Some((rate, align));
            }
            b"data" => {
                let (rate, align) = format?;
                if rate == 0 || align == 0 {
                    return None;
                }
                let frames = size.min(wav.len() - body) / usize::from(align);
                return Some(frames as f64 / f64::from(rate));
            }
            _ => {}
        }
        at = body + size + (size & 1);
    }
    None
}

/// Level under which a 10 ms window is silence: -30 dBFS.
const SILENCE: f32 = 0.031_622_8;
/// The shortest pause, in seconds, that can part two lines.
const MIN_PAUSE: f64 = 0.12;
/// The window the level is measured over, in seconds.
const WINDOW: f64 = 0.01;

/// Where each of `lines` is said in `samples`, one read of all of them in
/// order at `rate`: `(start, end)` seconds per line, the lines parted at
/// pauses (under -30 dBFS for at least 0.12 s, as ffmpeg's `silencedetect
/// -30dB d=0.12` finds them). The pauses kept are those nearest where the
/// lines' share of the words puts each change. `None` when there are fewer
/// pauses than changes, or no sound.
pub fn line_spans(samples: &[f32], rate: u32, lines: &[&str]) -> Option<Vec<(f64, f64)>> {
    if lines.is_empty() || rate == 0 {
        return None;
    }
    let step = ((f64::from(rate) * WINDOW).round() as usize).max(1);
    let loud: Vec<bool> = samples
        .chunks(step)
        .map(|w| {
            let power = w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32;
            power.sqrt() >= SILENCE
        })
        .collect();
    let first = loud.iter().position(|&l| l)?;
    let last = loud.iter().rposition(|&l| l)?;
    let at = |i: usize| i as f64 * step as f64 / f64::from(rate);
    let (speech_start, speech_end) = (at(first), at(last + 1));
    // Pauses inside the speech, as (start, end).
    let mut pauses = Vec::new();
    let mut i = first;
    while i <= last {
        if loud[i] {
            i += 1;
            continue;
        }
        let from = i;
        while i <= last && !loud[i] {
            i += 1;
        }
        if at(i) - at(from) >= MIN_PAUSE {
            pauses.push((at(from), at(i)));
        }
    }
    let changes = lines.len() - 1;
    if pauses.len() < changes {
        return None;
    }
    let weight = |s: &str| s.chars().filter(|c| !c.is_whitespace()).count().max(1) as f64;
    let total: f64 = lines.iter().map(|l| weight(l)).sum();
    let mut chosen: Vec<(f64, f64)> = Vec::with_capacity(changes);
    let mut next = 0;
    let mut said = 0.0;
    for (j, line) in lines.iter().take(changes).enumerate() {
        said += weight(line);
        let expected = speech_start + (speech_end - speech_start) * said / total;
        // Leave enough pauses for the changes still to come.
        let last_usable = pauses.len() - (changes - j);
        let pick = (next..=last_usable).min_by(|&a, &b| {
            let mid = |p: (f64, f64)| (p.0 + p.1) / 2.0;
            (mid(pauses[a]) - expected)
                .abs()
                .total_cmp(&(mid(pauses[b]) - expected).abs())
        })?;
        chosen.push(pauses[pick]);
        next = pick + 1;
    }
    let mut spans = Vec::with_capacity(lines.len());
    let mut from = speech_start;
    for pause in &chosen {
        spans.push((from, pause.0));
        from = pause.1;
    }
    spans.push((from, speech_end));
    Some(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav16(rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
        let data = samples.len() * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2 * u32::from(channels)).to_le_bytes());
        out.extend_from_slice(&(2 * channels).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data as u32).to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn stereo_is_mixed_to_one_channel() {
        let wav = wav16(8000, 2, &[16384, 0, -16384, -16384]);
        let (mono, rate) = mono_samples(&wav).unwrap();
        assert_eq!(rate, 8000);
        assert_eq!(mono.len(), 2);
        assert!((mono[0] - 0.25).abs() < 1e-6 && (mono[1] + 0.5).abs() < 1e-6);
        assert!(mono_samples(b"RIFF....WAVEjunk").is_none());
    }

    #[test]
    fn speech_is_found_between_silences() {
        let rate = 16_000;
        let mut s = vec![0.0f32; rate as usize / 2];
        s.extend((0..rate as usize).map(|i| 0.3 * (i as f32 * 0.1).sin()));
        s.extend(vec![0.0; rate as usize / 2]);
        s.extend((0..rate as usize / 2).map(|i| 0.3 * (i as f32 * 0.1).sin()));
        let spans = speech_spans(&s, rate);
        assert_eq!(spans.len(), 2, "{spans:?}");
        assert!((spans[0].0 - 0.5).abs() < 0.03 && (spans[0].1 - 1.5).abs() < 0.03);
        assert!((spans[1].0 - 2.0).abs() < 0.03 && (spans[1].1 - 2.5).abs() < 0.03);
    }

    /// The speech in the 29e9 reference's voice stem, and the times a fast
    /// model gave its first segments: up to a second early.
    #[test]
    fn early_model_times_move_onto_the_speech() {
        let spans = [
            (0.24, 2.64),
            (3.38, 5.2),
            (5.94, 8.58),
            (9.28, 10.76),
            (11.5, 12.66),
            (13.42, 14.22),
            (14.96, 17.96),
        ];
        let model = [
            (0.1, 2.7),
            (2.9, 5.3),
            (5.6, 8.4),
            (8.7, 10.3),
            (10.6, 12.3),
            (12.6, 13.8),
            (14.1, 17.5),
        ];
        let got = align_voice(&model, &spans, 20.0);
        for (g, s) in got.iter().zip(&spans) {
            assert!((g.0 - s.0).abs() < 1e-9, "{got:?}");
            assert!((g.1 - s.1).abs() < 1e-9, "{got:?}");
        }
    }

    #[test]
    fn a_segment_with_no_speech_near_stays_and_ends_stay_inside() {
        let spans = [(0.5, 2.0), (9.0, 10.0)];
        let got = align_voice(&[(0.3, 1.9), (4.0, 6.0), (8.5, 12.0)], &spans, 11.0);
        assert_eq!(got[0], (0.5, 2.0));
        // Nothing within reach of 4.0: kept, with its length.
        assert_eq!(got[1], (4.0, 6.0));
        assert_eq!(got[2], (9.0, 10.0));
        // Ends never run past the next start nor the video.
        let tight = align_voice(&[(0.0, 5.0), (3.0, 4.0)], &[(0.0, 4.5), (3.1, 3.9)], 4.2);
        assert!(tight[0].1 <= tight[1].0 + 1e-9, "{tight:?}");
        assert!(tight[1].1 <= 4.2 + 1e-9, "{tight:?}");
    }

    fn wav(rate: u32, channels: u16, frames: usize) -> Vec<u8> {
        let align = 2 * channels;
        let data = frames * usize::from(align);
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        out.extend_from_slice(&align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data as u32).to_le_bytes());
        out.extend(std::iter::repeat_n(7u8, data));
        out
    }

    #[test]
    fn music_longer_than_the_video_is_cut_to_it() {
        // 37.0 s of stereo at 44.1 kHz for a 36.071 s video.
        let long = wav(44_100, 2, 44_100 * 37);
        let fitted = fit_length(&long, 36.071).expect("fitted");
        let secs = seconds_of(&fitted).unwrap();
        assert!((secs - 36.071).abs() < 1.0 / 44_100.0 + 1e-9, "{secs}");
        assert_eq!(
            u32::from_le_bytes(fitted[4..8].try_into().unwrap()) as usize,
            fitted.len() - 8
        );
        // The sound kept is the sound that was there.
        assert!(fitted[44..].iter().all(|&b| b == 7));
    }

    #[test]
    fn music_shorter_than_the_video_is_padded_with_silence() {
        let short = wav(48_000, 1, 48_000 * 2);
        let fitted = fit_length(&short, 2.5).expect("fitted");
        assert!((seconds_of(&fitted).unwrap() - 2.5).abs() < 1e-6);
        assert!(fitted[44 + 48_000 * 2 * 2..].iter().all(|&b| b == 0));
        // Already right: nothing to do.
        assert!(fit_length(&fitted, 2.5).is_none());
        assert!(fit_length(b"not a wav file", 1.0).is_none());
    }

    fn tone(seconds: f64, rate: u32) -> Vec<f32> {
        (0..(seconds * f64::from(rate)) as usize)
            .map(|i| 0.5 * (i as f32 * 0.05).sin())
            .collect()
    }

    fn quiet(seconds: f64, rate: u32) -> Vec<f32> {
        vec![0.0; (seconds * f64::from(rate)) as usize]
    }

    #[test]
    fn lines_are_found_at_the_pauses_between_them() {
        let rate = 24_000;
        // 0.3 s lead-in, line 1 (2 s), pause 0.4, line 2 (1 s), a short
        // breath 0.05 inside it, line 3 (1.5 s), pause 0.3.
        let mut s = quiet(0.3, rate);
        s.extend(tone(2.0, rate));
        s.extend(quiet(0.4, rate));
        s.extend(tone(0.5, rate));
        s.extend(quiet(0.05, rate));
        s.extend(tone(0.5, rate));
        s.extend(quiet(0.3, rate));
        s.extend(tone(1.5, rate));
        s.extend(quiet(0.3, rate));
        let lines = [
            "Twenty characters a line.",
            "Ten chars.",
            "Fifteen chars here.",
        ];
        let spans = line_spans(&s, rate, &lines).expect("spans");
        assert_eq!(spans.len(), 3);
        let near = |a: f64, b: f64| (a - b).abs() < 0.03;
        assert!(near(spans[0].0, 0.3), "{spans:?}");
        assert!(near(spans[0].1, 2.3), "{spans:?}");
        assert!(near(spans[1].0, 2.7), "{spans:?}");
        assert!(near(spans[1].1, 3.75), "{spans:?}");
        assert!(near(spans[2].0, 4.05), "{spans:?}");
        assert!(near(spans[2].1, 5.55), "{spans:?}");
    }

    #[test]
    fn too_few_pauses_is_no_answer() {
        let rate = 24_000;
        let s = tone(3.0, rate);
        assert!(line_spans(&s, rate, &["one", "two"]).is_none());
        assert_eq!(line_spans(&s, rate, &["one"]).unwrap().len(), 1);
        assert!(line_spans(&quiet(1.0, rate), rate, &["one"]).is_none());
    }
}
