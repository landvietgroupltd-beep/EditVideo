// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! ElevenLabs: Mongolian read on ElevenLabs' servers, in a woman's voice
//! or a man's.
//!
//! The text goes to `api.elevenlabs.io` and 24 kHz PCM comes back, a
//! request a piece of text, read by Eleven v4 with the language set to
//! Mongolian. It needs the person's own API key (it starts `sk_`), typed in
//! Settings › Speech and handed here with [`set_key`]; without one the
//! model is shown as not ready. ElevenLabs' terms, not PAO, say what the
//! sound may be used for: a paid plan allows selling with it, the free one
//! does not, and the settings say so.
//!
//! The key and the text are never logged, only their lengths.

use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::tts::ReadError;

/// The model id, as the settings and a request name it.
pub const MODEL_ID: &str = "elevenlabs-mn";

/// Where a read goes: the voice's id and the format follow.
pub const ENDPOINT: &str = "https://api.elevenlabs.io/v1/text-to-speech";

/// ElevenLabs' model that reads: Eleven v4, which reads Mongolian.
pub const API_MODEL: &str = "eleven_v4";

/// The rate the reads are asked for, as 16-bit mono PCM.
pub const SAMPLE_RATE: u32 = 24_000;

/// The voices: the speech table's id, its name as the voice list reads it
/// (`m` Mongolian, then `f` a woman or `m` a man), and ElevenLabs' id for
/// it, one of the stock voices every account has.
pub const VOICES: &[(i32, &str, &str)] = &[
    (3500, "mf_sarah", "EXAVITQu4vr4xnSDxMaL"),
    (3501, "mm_george", "JBFqnCBsd6RMkjVDRZzb"),
];

/// The most characters sent in one request: whole sentences up to this.
const CHUNK_CHARS: usize = 1000;

/// Silence between the pieces of a long read.
const GAP_SECONDS: f32 = 0.15;

/// The slowest and fastest pace ElevenLabs reads at.
const SLOWEST: f32 = 0.7;
const FASTEST: f32 = 1.2;

/// The most bytes a reply may be: minutes of 24 kHz audio.
const MAX_REPLY: u64 = 64 * 1024 * 1024;

static KEY: RwLock<String> = RwLock::new(String::new());

/// The key reads are sent with, as Settings has it; empty takes it away.
pub fn set_key(key: &str) {
    if let Ok(mut held) = KEY.write() {
        *held = key.trim().to_owned();
    }
}

/// The key, if one is set.
fn key() -> Option<String> {
    KEY.read()
        .ok()
        .map(|held| held.clone())
        .filter(|held| !held.is_empty())
}

/// Whether reads can be sent: a key is set.
pub fn has_key() -> bool {
    key().is_some()
}

/// ElevenLabs' id for voice `id`, if it is one of these.
pub fn voice_of(id: i32) -> Option<&'static str> {
    VOICES
        .iter()
        .find(|(voice, _, _)| *voice == id)
        .map(|(_, _, eleven)| *eleven)
}

/// The text in pieces of at most [`CHUNK_CHARS`]: whole sentences where
/// they fit, a long one cut after a comma or a space.
pub fn chunks(text: &str) -> Vec<String> {
    let mut sentences: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' || c == '\r' {
            if !current.trim().is_empty() {
                sentences.push(current.trim().to_owned());
            }
            current.clear();
            continue;
        }
        current.push(c);
        let ends = matches!(c, '.' | '!' | '?' | '…');
        if ends && chars.peek().is_none_or(|next| next.is_whitespace()) {
            sentences.push(current.trim().to_owned());
            current.clear();
        }
    }
    if !current.trim().is_empty() {
        sentences.push(current.trim().to_owned());
    }
    let mut pieces: Vec<String> = Vec::new();
    for sentence in sentences {
        let mut rest: Vec<char> = sentence.chars().collect();
        while !rest.is_empty() {
            let cut = if rest.len() <= CHUNK_CHARS {
                rest.len()
            } else {
                let window = &rest[..CHUNK_CHARS];
                window
                    .iter()
                    .rposition(|c| matches!(c, ',' | ';' | ':'))
                    .or_else(|| window.iter().rposition(|c| c.is_whitespace()))
                    .map_or(CHUNK_CHARS, |at| at + 1)
            };
            let part: String = rest.drain(..cut).collect();
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match pieces.last_mut() {
                Some(last) if last.chars().count() + 1 + part.chars().count() <= CHUNK_CHARS => {
                    last.push(' ');
                    last.push_str(part);
                }
                _ => pieces.push(part.to_owned()),
            }
        }
    }
    pieces
}

/// 16-bit little-endian PCM as samples; a stray odd byte is dropped.
pub fn decode_pcm(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(2)
        .map(|s| f32::from(i16::from_le_bytes([s[0], s[1]])) / 32768.0)
        .collect()
}

/// What ElevenLabs said went wrong, from its JSON answer: its `status`
/// (a word such as `quota_exceeded`) and its message, else the answer cut
/// short.
fn complaint(said: &str) -> (String, String) {
    let parsed: Option<serde_json::Value> = serde_json::from_str(said).ok();
    let detail = parsed.as_ref().and_then(|value| value.get("detail"));
    let status = detail
        .and_then(|detail| detail.get("status").or_else(|| detail.get("code")))
        .and_then(|status| status.as_str())
        .unwrap_or_default()
        .to_owned();
    let message = detail
        .and_then(|detail| detail.get("message").and_then(|m| m.as_str()))
        .map(str::to_owned)
        .or_else(|| detail.and_then(|detail| detail.as_str()).map(str::to_owned))
        .unwrap_or_else(|| said.chars().take(200).collect());
    (status, message)
}

/// A voice to read in: ElevenLabs' id for it, the language code and the
/// model the read is asked for.
pub struct Voice<'a> {
    /// ElevenLabs' id for the voice.
    pub voice_id: &'a str,
    /// The language the read is asked for, such as `fil`.
    pub language_code: &'a str,
    /// The ElevenLabs model that reads, such as `eleven_v3`.
    pub model_id: &'a str,
}

/// One request: `text` read in ElevenLabs' `voice` at `speed`, the PCM's
/// bytes.
fn request(
    endpoint: &str,
    key: &str,
    voice: &Voice,
    speed: f32,
    text: &str,
) -> Result<Vec<u8>, ReadError> {
    let voice_id = voice.voice_id;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .build();
    // To the hundredth, as a person would write it: 1.2, not 1.2000000476.
    let speed = (f64::from(speed) * 100.0).round() / 100.0;
    let body = serde_json::json!({
        "text": text,
        "model_id": voice.model_id,
        "language_code": voice.language_code,
        "voice_settings": { "speed": speed },
    });
    let reply = agent
        .post(&format!(
            "{endpoint}/{voice_id}?output_format=pcm_{SAMPLE_RATE}"
        ))
        .set("xi-api-key", key)
        .set("Content-Type", "application/json")
        .set("Accept", "audio/pcm")
        .send_string(&body.to_string());
    match reply {
        Ok(reply) => {
            use std::io::Read;
            let mut bytes = Vec::new();
            reply
                .into_reader()
                .take(MAX_REPLY)
                .read_to_end(&mut bytes)
                .map_err(|error| {
                    ReadError::Other(format!("ElevenLabs' answer broke off: {error}"))
                })?;
            Ok(bytes)
        }
        Err(ureq::Error::Status(code, reply)) => {
            let said = reply.into_string().unwrap_or_default();
            let (status, message) = complaint(&said);
            let missing = status == "voice_not_found" || said.contains("voice_not_found");
            Err(ReadError::Other(match (code, status.as_str()) {
                _ if missing || code == 404 => format!(
                    "ElevenLabs voice {voice_id} not found: add it to My Voices in ElevenLabs"
                ),
                (_, "quota_exceeded") => {
                    "ElevenLabs says the account has no characters left this month".to_owned()
                }
                (401, _) | (403, _) => format!(
                    "ElevenLabs refused the key ({code}): check it in Settings > Speech; it starts with sk_"
                ),
                (429, _) => {
                    "ElevenLabs is asking for fewer reads at once: try again in a moment".to_owned()
                }
                _ => format!("ElevenLabs could not read it ({code}): {message}"),
            }))
        }
        Err(error) => Err(ReadError::Other(format!(
            "ElevenLabs could not be reached: {error}"
        ))),
    }
}

/// Reads `text` in voice `id` at `speed`, a piece at a time, against
/// `endpoint`: mono samples at [`SAMPLE_RATE`]. `progress` hears `0..=1`
/// as each piece comes back; `cancel` stops before the next.
pub fn speak_at(
    endpoint: &str,
    text: &str,
    id: i32,
    speed: f32,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<Vec<f32>, ReadError> {
    let voice_id = voice_of(id).ok_or_else(|| format!("voice {id} is not an ElevenLabs voice"))?;
    let voice = Voice {
        voice_id,
        language_code: "mn",
        model_id: API_MODEL,
    };
    speak_voice(endpoint, text, &voice, speed, cancel, progress)
}

/// Reads `text` in `voice` (any language, any model) at `speed`, a piece at
/// a time, against `endpoint`: mono samples at [`SAMPLE_RATE`].
pub fn speak_voice(
    endpoint: &str,
    text: &str,
    voice: &Voice,
    speed: f32,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<Vec<f32>, ReadError> {
    let key = key().ok_or_else(|| {
        ReadError::Other("ElevenLabs needs your API key: paste it in Settings > Speech".to_owned())
    })?;
    let pieces = chunks(text);
    if pieces.is_empty() {
        return Err("nothing to say: the text is empty".into());
    }
    let speed = if speed.is_finite() {
        speed.clamp(SLOWEST, FASTEST)
    } else {
        1.0
    };
    let started = std::time::Instant::now();
    let mut samples: Vec<f32> = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ReadError::Cancelled);
        }
        let bytes = request(endpoint, &key, voice, speed, piece)?;
        if index > 0 {
            samples.extend(std::iter::repeat_n(
                0.0f32,
                (GAP_SECONDS * SAMPLE_RATE as f32) as usize,
            ));
        }
        samples.extend(decode_pcm(&bytes));
        progress((index + 1) as f32 / pieces.len() as f32);
    }
    log::info!(
        "elevenlabs: {} piece(s), {} characters, {:.1}s of speech in {:.1}s",
        pieces.len(),
        text.chars().count(),
        samples.len() as f32 / SAMPLE_RATE as f32,
        started.elapsed().as_secs_f32()
    );
    Ok(samples)
}

/// [`speak_at`] ElevenLabs' own address.
pub fn speak(
    text: &str,
    id: i32,
    speed: f32,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<Vec<f32>, ReadError> {
    speak_at(ENDPOINT, text, id, speed, cancel, progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    /// One test at a time touches the key.
    static GATE: Mutex<()> = Mutex::new(());

    #[test]
    fn pcm_is_read_back() {
        let bytes: Vec<u8> = [0i16, 16384, -16384]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert_eq!(decode_pcm(&bytes), vec![0.0, 0.5, -0.5]);
        assert!(decode_pcm(&[1]).is_empty());
    }

    #[test]
    fn text_is_sent_in_sentences_that_fit() {
        assert_eq!(
            chunks("Сайн байна уу? Энэ цүнх."),
            vec!["Сайн байна уу? Энэ цүнх."]
        );
        let long = "Энэ цүнх маш хөнгөн, бат бөх. ".repeat(50);
        let pieces = chunks(&long);
        assert!(pieces.len() > 1);
        assert!(
            pieces
                .iter()
                .all(|piece| piece.chars().count() <= CHUNK_CHARS)
        );
        assert_eq!(pieces.join(" "), long.trim());
        assert!(chunks(" \n ").is_empty());
    }

    #[test]
    fn a_complaint_is_read_from_its_json() {
        let (status, message) = complaint(
            r#"{"detail":{"status":"quota_exceeded","message":"You have 3 credits left"}}"#,
        );
        assert_eq!(status, "quota_exceeded");
        assert_eq!(message, "You have 3 credits left");
        let (status, message) = complaint("not json");
        assert!(status.is_empty());
        assert_eq!(message, "not json");
    }

    /// A stand-in for ElevenLabs: answers each request with a tenth of a
    /// second of PCM, or with `status` and `said`, and hands back what each
    /// request carried.
    fn stand_in(
        status: u16,
        said: &'static str,
        requests: usize,
    ) -> (String, std::thread::JoinHandle<Vec<(String, String)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!(
            "http://{}/v1/text-to-speech",
            listener.local_addr().unwrap()
        );
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..requests {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                seen.push((head, String::from_utf8(body).unwrap()));
                let mut stream = stream;
                if status == 200 {
                    let sound: Vec<u8> = [100i16; 2400]
                        .iter()
                        .flat_map(|s| s.to_le_bytes())
                        .collect();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", sound.len()).unwrap();
                    stream.write_all(&sound).unwrap();
                } else {
                    write!(stream, "HTTP/1.1 {status} No\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{said}", said.len()).unwrap();
                }
            }
            seen
        });
        (address, handle)
    }

    #[test]
    fn a_read_is_sent_as_elevenlabs_takes_it_and_joined() {
        let _gate = GATE.lock().unwrap();
        set_key("  sk_secret \n");
        let text = format!(
            "{} Тийм.",
            "Энэ цүнх маш хөнгөн, бат бөх. ".repeat(40).trim()
        );
        let pieces = chunks(&text).len();
        assert!(pieces >= 2);
        let (endpoint, server) = stand_in(200, "", pieces);
        let cancel = AtomicBool::new(false);
        let mut heard = Vec::new();
        let samples = speak_at(&endpoint, &text, 3500, 1.5, &cancel, &mut |done| {
            heard.push(done)
        })
        .unwrap();
        let seen = server.join().unwrap();
        set_key("");
        // Each piece's tenth of a second, and a gap between each.
        let expected = pieces * 2400 + (pieces - 1) * (GAP_SECONDS * 24_000.0) as usize;
        assert_eq!(samples.len(), expected);
        assert_eq!(heard.last(), Some(&1.0));
        assert_eq!(seen.len(), pieces);
        for ((head, body), piece) in seen.iter().zip(chunks(&text)) {
            let lower = head.to_ascii_lowercase();
            assert!(
                lower.starts_with(
                    "post /v1/text-to-speech/exavitqu4vr4xnsdxmal?output_format=pcm_24000 "
                ),
                "{head}"
            );
            assert!(lower.contains("xi-api-key: sk_secret\r\n"), "{head}");
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["text"], piece.as_str());
            assert_eq!(body["model_id"], API_MODEL);
            assert_eq!(body["language_code"], "mn");
            // Asked for 1.5, read at the fastest ElevenLabs reads.
            assert_eq!(body["voice_settings"]["speed"].as_f64(), Some(1.2));
        }
    }

    #[test]
    fn speak_voice_sends_language_and_model() {
        let _gate = GATE.lock().unwrap();
        set_key("sk_secret");
        let (endpoint, server) = stand_in(200, "", 1);
        let cancel = AtomicBool::new(false);
        let voice = Voice {
            voice_id: "XyQ3jGZPaU6opQOfUVJ6",
            language_code: "fil",
            model_id: "eleven_v3",
        };
        let samples =
            speak_voice(&endpoint, "Kumusta po.", &voice, 1.0, &cancel, &mut |_| {}).unwrap();
        let seen = server.join().unwrap();
        set_key("");
        assert_eq!(samples.len(), 2400);
        let (head, body) = &seen[0];
        assert!(
            head.starts_with(
                "POST /v1/text-to-speech/XyQ3jGZPaU6opQOfUVJ6?output_format=pcm_24000 "
            ),
            "{head}"
        );
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["language_code"], "fil");
        assert_eq!(body["model_id"], "eleven_v3");
    }

    #[test]
    fn a_missing_voice_is_said_plainly() {
        let _gate = GATE.lock().unwrap();
        set_key("sk_secret");
        let (endpoint, server) = stand_in(
            404,
            r#"{"detail":{"status":"voice_not_found","message":"A voice with the voice_id x was not found."}}"#,
            1,
        );
        let cancel = AtomicBool::new(false);
        let voice = Voice {
            voice_id: "XyQ3jGZPaU6opQOfUVJ6",
            language_code: "fil",
            model_id: "eleven_v3",
        };
        let error =
            speak_voice(&endpoint, "Kumusta po.", &voice, 1.0, &cancel, &mut |_| {}).unwrap_err();
        server.join().unwrap();
        set_key("");
        let text = error.to_string();
        assert!(
            text.contains("voice XyQ3jGZPaU6opQOfUVJ6 not found") && text.contains("My Voices"),
            "{text}"
        );
    }

    #[test]
    fn a_refused_key_and_an_empty_account_are_said_plainly() {
        let _gate = GATE.lock().unwrap();
        set_key("");
        let cancel = AtomicBool::new(false);
        let error = speak_at(
            "http://127.0.0.1:9/",
            "Тийм.",
            3500,
            1.0,
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.to_string().contains("needs your API key"), "{error}");
        set_key("wrong");
        let (endpoint, server) = stand_in(
            401,
            r#"{"detail":{"status":"invalid_api_key","message":"Invalid API key"}}"#,
            1,
        );
        let error = speak_at(&endpoint, "Тийм.", 3501, 1.0, &cancel, &mut |_| {}).unwrap_err();
        server.join().unwrap();
        assert!(error.to_string().contains("refused the key"), "{error}");
        let (endpoint, server) = stand_in(
            401,
            r#"{"detail":{"status":"quota_exceeded","message":"no credits"}}"#,
            1,
        );
        let error = speak_at(&endpoint, "Тийм.", 3501, 1.0, &cancel, &mut |_| {}).unwrap_err();
        server.join().unwrap();
        set_key("");
        assert!(error.to_string().contains("no characters left"), "{error}");
        assert!(voice_of(3100).is_none());
    }
}
