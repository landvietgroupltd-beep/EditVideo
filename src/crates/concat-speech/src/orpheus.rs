// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Orpheus Mongolian: Dorjzodovsuren's MongolianTTS (v6), an Orpheus 3B
//! taught Mongolian, reading in its one voice, Bataa (a man's).
//!
//! Orpheus is a Llama 3.2 3B that writes speech as text: after the prompt
//! it writes SNAC codec codes, seven tokens a frame across SNAC's three
//! layers, until its end-of-speech token; SNAC's decoder makes them
//! sound. Measured by a Mongolian wav2vec2 recogniser on a five-sentence
//! advert it mishears 5.8% of characters at Q8_0, the clearest Mongolian
//! voice tried, where a person reading scores 9-10%.
//!
//! The language model runs in `llama-server` (llama.cpp, MIT), started
//! for the engine on a loopback port with a key of its own and stopped
//! with it: a static build with Metal carried in PAO.app beside the
//! binary, or one on the PATH or Homebrew's on a development machine.
//! Its sampling is the demo's (temperature 0.05, top-k 50, repetition
//! penalty 3.5 over the whole context). SNAC's decoder runs on ONNX
//! Runtime. The text is read a sentence at a time, as the demo reads it,
//! lowered and with numbers in words ([`crate::mn_text`]), 0.2 s between.
//! About 2.3 s of reading a second of speech on an M5.
//!
//! The folder - the model converted to GGUF at Q8_0 (3.5 GB), its
//! tokenizer (less one token past the model's vocabulary, `<|audio|>`,
//! which nothing uses), SNAC's decoder in ONNX - is PAO's own conversion
//! (`scripts/orpheus/`) and published nowhere: it is copied in by hand.
//!
//! **Licences and sources.** Its author licenses the model Apache-2.0
//! and says it was trained on synthetic speech only, made to match
//! ElevenLabs' Mongolian; ElevenLabs' terms do not allow their speech to
//! train models, so the settings say to check before using it to sell.
//! Orpheus is Canopy Labs' (Apache-2.0) on Meta's Llama 3.2 (Llama 3.2
//! Community License: Built with Llama). SNAC is MIT.

use std::path::{Path, PathBuf};

/// The model id, as the settings and a request name it.
pub const MODEL_ID: &str = "orpheus-mn-q8";

/// SNAC's rate.
pub const SAMPLE_RATE: u32 = 24_000;

/// The voices: the speech table's id, its name as the voice list reads it
/// (`m` Mongolian, `m` a man), and the name the prompt gives it.
pub const VOICES: &[(i32, &str, &str)] = &[(3400, "mm_bataa", "Bataa")];

/// Prompt and answer marks (the demo's): start and end of the human turn,
/// end of text, start and end of speech.
#[cfg_attr(not(feature = "orpheus"), allow(dead_code))]
const START_OF_HUMAN: i64 = 128_259;
#[cfg_attr(not(feature = "orpheus"), allow(dead_code))]
const END_OF_TEXT: i64 = 128_009;
#[cfg_attr(not(feature = "orpheus"), allow(dead_code))]
const END_OF_HUMAN: i64 = 128_260;
const START_OF_SPEECH: i64 = 128_257;
const END_OF_SPEECH: i64 = 128_258;
/// The first audio token: codes are tokens less this.
const AUDIO_BASE: i64 = 128_266;
/// One SNAC codebook's codes.
const CODEBOOK: i64 = 4096;

/// Silence between sentences.
#[cfg_attr(not(feature = "orpheus"), allow(dead_code))]
const GAP_SECONDS: f32 = 0.2;

/// One file of the folder.
pub struct KnownFile {
    /// Its name in the folder.
    pub local: &'static str,
    /// Its size.
    pub bytes: u64,
    /// Its SHA-256, as lowercase hex.
    pub sha256: &'static str,
}

/// The folder's files.
pub const FILES: &[KnownFile] = &[
    KnownFile {
        local: "tokenizer.json",
        bytes: 12_171_183,
        sha256: "a4c3bc6ba278ab86ed4b2a80bba46fbf9a180762710be54c050129c7be2e2392",
    },
    KnownFile {
        local: "snac_decoder.onnx",
        bytes: 52_579_436,
        sha256: "dd225f78391c3afd97979dffe6a0292f5a02983121304fce748cf6f88ddc697e",
    },
    KnownFile {
        local: "orpheus-mn-q8_0.gguf",
        bytes: 3_516_426_976,
        sha256: "6aa4b463170076b276e715f1a26aad2d5c9f138fd18cd4009955a06e7d31cf48",
    },
];

/// The whole folder's size, for the settings row.
pub const BUNDLE_BYTES: u64 = 12_171_183 + 52_579_436 + 3_516_426_976;

/// Whether every file is in `dir` at its size.
pub fn installed(dir: &Path) -> bool {
    FILES.iter().all(|file| {
        std::fs::metadata(dir.join(file.local))
            .is_ok_and(|meta| meta.is_file() && meta.len() == file.bytes)
    })
}

/// Each file's digest against the table: the files that do not match.
pub fn check(dir: &Path) -> Vec<&'static str> {
    FILES
        .iter()
        .filter(|file| concat_host::models::verify(&dir.join(file.local), file.sha256).is_err())
        .map(|file| file.local)
        .collect()
}

/// There is nowhere to download the folder from: says where it goes.
pub fn download(dir: &Path) -> Result<(), concat_core::Halt> {
    Err(concat_core::Halt::Failed(format!(
        "Orpheus is not published for download: copy the folder orpheus-mn-q8 from a Mac that has it (or from the handover folder's mo-hinh/tts-models) to {}",
        dir.display()
    )))
}

/// The server program's file name on this platform.
const SERVER_FILE: &str = if cfg!(windows) {
    "llama-server.exe"
} else {
    "llama-server"
};

/// Where `llama-server` is: `CONCAT_LLAMA_SERVER`, beside this program
/// (PAO.app carries one), then the PATH and Homebrew's.
pub fn server_program() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CONCAT_LLAMA_SERVER").map(PathBuf::from)
        && path.is_file()
    {
        return Some(path);
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(SERVER_FILE)));
    let on_path = std::env::var_os("PATH").into_iter().flat_map(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(SERVER_FILE))
            .collect::<Vec<_>>()
    });
    beside
        .into_iter()
        .chain(on_path)
        .chain(
            [
                "/opt/homebrew/bin/llama-server",
                "/usr/local/bin/llama-server",
            ]
            .into_iter()
            .map(PathBuf::from),
        )
        .find(|path| path.is_file())
}

/// The name the prompt gives voice `id`, if it is one of these.
pub fn voice_of(id: i32) -> Option<&'static str> {
    VOICES
        .iter()
        .find(|(voice, _, _)| *voice == id)
        .map(|(_, _, name)| *name)
}

/// The text in the pieces the demo reads: split after each run of `.`,
/// `!` or `?`, the marks kept.
pub fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        if matches!(c, '.' | '!' | '?')
            && !chars.peek().is_some_and(|n| matches!(n, '.' | '!' | '?'))
        {
            if !current.trim().is_empty() {
                out.push(current.trim().to_owned());
            }
            current.clear();
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_owned());
    }
    out
}

/// A sentence as the prompt carries it: numbers and signs in words, then
/// lowered, as the demo prepares it.
pub fn prepared(sentence: &str) -> String {
    crate::mn_text::normalize(sentence).to_lowercase()
}

/// The audio tokens of an answer as SNAC's three layers: the tokens after
/// the last start-of-speech, less end-of-speech, in whole frames of
/// seven, each frame's tokens shared out as the demo shares them. `None`
/// when a code falls outside SNAC's codebook - an answer gone wrong.
pub fn layers(tokens: &[i64]) -> Option<[Vec<i64>; 3]> {
    let from = tokens
        .iter()
        .rposition(|t| *t == START_OF_SPEECH)
        .map_or(0, |at| at + 1);
    let audio: Vec<i64> = tokens[from..]
        .iter()
        .copied()
        .filter(|t| *t != END_OF_SPEECH)
        .collect();
    let frames = audio.len() / 7;
    let mut out = [
        Vec::with_capacity(frames),
        Vec::with_capacity(2 * frames),
        Vec::with_capacity(4 * frames),
    ];
    for frame in audio.chunks_exact(7) {
        let c: Vec<i64> = frame.iter().map(|t| t - AUDIO_BASE).collect();
        out[0].push(c[0]);
        out[1].push(c[1] - CODEBOOK);
        out[2].push(c[2] - 2 * CODEBOOK);
        out[2].push(c[3] - 3 * CODEBOOK);
        out[1].push(c[4] - 4 * CODEBOOK);
        out[2].push(c[5] - 5 * CODEBOOK);
        out[2].push(c[6] - 6 * CODEBOOK);
    }
    let fits = out
        .iter()
        .all(|layer| layer.iter().all(|code| (0..CODEBOOK).contains(code)));
    (frames > 0 && fits).then_some(out)
}

#[cfg(feature = "orpheus")]
pub use engine::Engine;

#[cfg(feature = "orpheus")]
mod engine {
    use std::io::Read;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use ort::session::Session;
    use ort::value::Tensor;

    use super::*;
    use crate::tts::ReadError;

    /// The language model's server, the codec's decoder and the
    /// tokenizer. Dropping it stops the server.
    pub struct Engine {
        tokenizer: tokenizers::Tokenizer,
        decoder: Mutex<Session>,
        server: Mutex<Child>,
        address: String,
        key: String,
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            if let Ok(mut server) = self.server.lock() {
                let _ = server.kill();
                let _ = server.wait();
            }
        }
    }

    fn runtime(error: impl std::fmt::Display) -> ReadError {
        ReadError::Runtime(format!("orpheus: {error}"))
    }

    /// A key for the server, fresh for each start: the loopback port is
    /// any local program's to reach, and this keeps them out.
    fn fresh_key() -> String {
        use std::hash::{BuildHasher, Hasher};
        let state = std::collections::hash_map::RandomState::new();
        (0..4)
            .map(|part| {
                let mut hasher = state.build_hasher();
                hasher.write_u64(part);
                hasher.write_u128(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_nanos()),
                );
                hasher.write_u32(std::process::id());
                format!("{:016x}", hasher.finish())
            })
            .collect()
    }

    impl Engine {
        /// Loads the folder `dir`: starts `llama-server` on the model and
        /// waits for it to answer, and opens SNAC's decoder.
        pub fn load(dir: &Path) -> Result<Engine, String> {
            if !installed(dir) {
                return Err(
                    "the Orpheus folder is incomplete - copy it again from a Mac that has it"
                        .to_owned(),
                );
            }
            let program = server_program().ok_or(
                "Orpheus needs llama-server, which this PAO does not carry - install llama.cpp or a PAO built with it",
            )?;
            let started = Instant::now();
            let tokenizer = tokenizers::Tokenizer::from_file(dir.join("tokenizer.json"))
                .map_err(|error| format!("orpheus tokenizer: {error}"))?;
            concat_vision::runtime::ready()?;
            let decoder = Session::builder()
                .map_err(|error| format!("onnx runtime: {error}"))?
                .commit_from_file(dir.join("snac_decoder.onnx"))
                .map_err(|error| format!("snac_decoder.onnx: {error}"))?;
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|listener| listener.local_addr())
                .map_err(|error| format!("no loopback port for llama-server: {error}"))?
                .port();
            let key = fresh_key();
            let mut server = Command::new(&program)
                .arg("-m")
                .arg(dir.join("orpheus-mn-q8_0.gguf"))
                .args(["--host", "127.0.0.1", "--port", &port.to_string()])
                .args(["-ngl", "99", "-c", "4096", "-np", "1", "--no-webui"])
                .args(["--api-key", &key])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("could not start {}: {error}", program.display()))?;
            let address = format!("http://127.0.0.1:{port}");
            let agent = ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(2))
                .build();
            loop {
                if let Ok(Some(status)) = server.try_wait() {
                    return Err(format!("llama-server stopped as it started ({status})"));
                }
                if agent
                    .get(&format!("{address}/health"))
                    .call()
                    .is_ok_and(|reply| reply.status() == 200)
                {
                    break;
                }
                if started.elapsed() > Duration::from_secs(120) {
                    let _ = server.kill();
                    let _ = server.wait();
                    return Err("llama-server did not answer within two minutes".to_owned());
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            log::info!(
                "orpheus: llama-server ({}) on port {port}, loaded in {:.1}s",
                program.display(),
                started.elapsed().as_secs_f32()
            );
            Ok(Engine {
                tokenizer,
                decoder: Mutex::new(decoder),
                server: Mutex::new(server),
                address,
                key,
            })
        }

        /// The prompt for `sentence` in voice `name`: start of the human
        /// turn, the tokenizer's own ids of "name: text" (the
        /// begin-of-text mark first), end of text, end of the turn.
        pub fn prompt(&self, name: &str, sentence: &str) -> Result<Vec<i64>, ReadError> {
            let encoding = self
                .tokenizer
                .encode(format!("{name}: {}", prepared(sentence)), true)
                .map_err(|error| ReadError::Other(format!("orpheus tokenizer: {error}")))?;
            let mut ids = vec![START_OF_HUMAN];
            ids.extend(encoding.get_ids().iter().map(|&id| i64::from(id)));
            ids.extend([END_OF_TEXT, END_OF_HUMAN]);
            Ok(ids)
        }

        /// The server's answer to `prompt`: the token ids it wrote.
        fn complete(&self, prompt: &[i64], seed: u64) -> Result<Vec<i64>, ReadError> {
            let body = serde_json::json!({
                "prompt": prompt,
                "n_predict": 2500,
                "temperature": 0.05,
                "top_k": 50,
                "top_p": 1.0,
                "min_p": 0.0,
                "repeat_penalty": 3.5,
                "repeat_last_n": 4096,
                "samplers": ["penalties", "top_k", "top_p", "temperature"],
                "stop": ["<custom_token_2>"],
                "return_tokens": true,
                "cache_prompt": false,
                "seed": seed,
            });
            let agent = ureq::AgentBuilder::new()
                .timeout_read(Duration::from_secs(600))
                .build();
            let reply = agent
                .post(&format!("{}/completion", self.address))
                .set("Authorization", &format!("Bearer {}", self.key))
                .set("Content-Type", "application/json")
                .send_string(&body.to_string())
                .map_err(runtime)?;
            let mut text = String::new();
            reply
                .into_reader()
                .take(64 * 1024 * 1024)
                .read_to_string(&mut text)
                .map_err(runtime)?;
            let answer: serde_json::Value = serde_json::from_str(&text).map_err(runtime)?;
            Ok(answer["tokens"]
                .as_array()
                .map(|tokens| {
                    tokens
                        .iter()
                        .filter_map(serde_json::Value::as_i64)
                        .collect()
                })
                .unwrap_or_default())
        }

        /// SNAC's sound of three layers of codes.
        fn decode(&self, layers: [Vec<i64>; 3]) -> Result<Vec<f32>, ReadError> {
            let [first, second, third] = layers;
            let tensor = |codes: Vec<i64>| {
                let length = codes.len();
                Tensor::from_array((vec![1usize, length], codes))
                    .map(|tensor| tensor.into_dyn())
                    .map_err(runtime)
            };
            let inputs = vec![
                ("codes_0", tensor(first)?),
                ("codes_1", tensor(second)?),
                ("codes_2", tensor(third)?),
            ];
            let mut decoder = self
                .decoder
                .lock()
                .map_err(|_| ReadError::Other("orpheus: the decoder is poisoned".into()))?;
            let outputs = decoder.run(inputs).map_err(runtime)?;
            let audio = outputs
                .get("audio")
                .ok_or_else(|| runtime("SNAC gave no audio"))?;
            let (_, data) = audio.try_extract_tensor::<f32>().map_err(runtime)?;
            Ok(data.to_vec())
        }

        /// Reads `text` in voice `id`, a sentence at a time: mono samples
        /// at [`SAMPLE_RATE`]. `progress` hears `0..=1` after each
        /// sentence; `cancel` stops before the next.
        pub fn speak(
            &self,
            text: &str,
            id: i32,
            cancel: &AtomicBool,
            progress: &mut dyn FnMut(f32),
        ) -> Result<Vec<f32>, ReadError> {
            let name = voice_of(id).ok_or_else(|| format!("voice {id} is not an Orpheus voice"))?;
            let pieces = sentences(text);
            if pieces.is_empty() {
                return Err("nothing to say: the text is empty".into());
            }
            let started = Instant::now();
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(7, |elapsed| elapsed.as_nanos() as u64 & 0xFFFF_FFFF);
            let mut samples: Vec<f32> = Vec::new();
            let mut written = 0usize;
            for (index, piece) in pieces.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(ReadError::Cancelled);
                }
                let prompt = self.prompt(name, piece)?;
                let tokens = self.complete(&prompt, seed.wrapping_add(index as u64))?;
                written += tokens.len();
                match layers(&tokens) {
                    Some(codes) => {
                        if !samples.is_empty() {
                            samples.extend(std::iter::repeat_n(
                                0.0f32,
                                (GAP_SECONDS * SAMPLE_RATE as f32) as usize,
                            ));
                        }
                        samples.extend(self.decode(codes)?);
                    }
                    None => log::warn!(
                        "orpheus: sentence {} of {} came back with no speech ({} tokens)",
                        index + 1,
                        pieces.len(),
                        tokens.len()
                    ),
                }
                progress((index + 1) as f32 / pieces.len() as f32);
            }
            log::info!(
                "orpheus: {} sentence(s), {written} tokens, {:.1}s of speech in {:.1}s",
                pieces.len(),
                samples.len() as f32 / SAMPLE_RATE as f32,
                started.elapsed().as_secs_f32()
            );
            Ok(samples)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_read_a_sentence_at_a_time_as_the_demo_splits_it() {
        assert_eq!(
            sentences("Сайн байна уу? Тийм!!! Үнэ нь 5.  Сүүлийнх"),
            vec!["Сайн байна уу?", "Тийм!!!", "Үнэ нь 5.", "Сүүлийнх"]
        );
        assert!(sentences("  ").is_empty());
        assert_eq!(prepared("Үнэ нь 50000₮!"), "үнэ нь тавин мянган төгрөг!");
    }

    #[test]
    fn audio_tokens_are_shared_out_into_snac_s_three_layers() {
        // Two frames whose codes are their place, as Orpheus writes them:
        // each of the seven offset by its slot's 4096s.
        let frame = |base: i64| -> Vec<i64> {
            (0..7)
                .map(|slot| AUDIO_BASE + slot * CODEBOOK + base + slot)
                .collect()
        };
        let mut tokens = vec![1, 2, START_OF_SPEECH];
        tokens.extend(frame(10));
        tokens.extend(frame(20));
        tokens.extend([AUDIO_BASE, END_OF_SPEECH]);
        let [a, b, c] = layers(&tokens).unwrap();
        assert_eq!(a, vec![10, 20]);
        assert_eq!(b, vec![11, 14, 21, 24]);
        assert_eq!(c, vec![12, 13, 15, 16, 22, 23, 25, 26]);
        // Nothing to read, or a code past the codebook: no speech.
        assert!(layers(&[1, 2, 3]).is_none());
        let mut wild = vec![START_OF_SPEECH];
        wild.extend(frame(5000));
        assert!(layers(&wild).is_none());
        assert_eq!(voice_of(3400), Some("Bataa"));
        assert_eq!(voice_of(3300), None);
    }

    /// The prompt is the token ids transformers gives, and two sentences
    /// read back as speech. Needs the folder and llama-server:
    /// `CONCAT_TTS_ORPHEUS_DIR=… cargo test -p concat-speech --features orpheus -- --ignored orpheus`.
    #[cfg(feature = "orpheus")]
    #[test]
    #[ignore]
    fn orpheus_reads_mongolian_from_the_folder() {
        let dir = std::env::var("CONCAT_TTS_ORPHEUS_DIR").expect("CONCAT_TTS_ORPHEUS_DIR");
        let dir = std::path::Path::new(&dir);
        let engine = Engine::load(dir).unwrap();
        // transformers' tokenizer, on "Bataa: тийм.".
        assert_eq!(
            engine.prompt("Bataa", "Тийм.").unwrap(),
            vec![
                START_OF_HUMAN,
                128000,
                33,
                460,
                64,
                25,
                11047,
                44938,
                6578,
                13,
                END_OF_TEXT,
                END_OF_HUMAN
            ]
        );
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut last = 0.0;
        let samples = engine
            .speak(
                "Сайн байна уу. Үнэ нь 50000₮.",
                3400,
                &cancel,
                &mut |done| last = done,
            )
            .unwrap();
        let seconds = samples.len() as f32 / SAMPLE_RATE as f32;
        assert!((2.0..12.0).contains(&seconds), "{seconds}s");
        assert_eq!(last, 1.0);
        if let Ok(out) = std::env::var("CONCAT_TTS_ORPHEUS_OUT") {
            std::fs::write(
                std::path::Path::new(&out).join("mm_bataa.wav"),
                crate::tts::wav_bytes(&samples, SAMPLE_RATE),
            )
            .unwrap();
        }
    }
}
