//! Local speech: Silero voice detection and Whisper transcription, both through whisper.cpp.
use crate::audio::{Detector, Energy};
use crate::config::Config;

/// Capitalised words and jargon from the user's background text, so the engine spells them right.
#[cfg_attr(not(feature = "speech"), allow(dead_code))]
fn hints(context: &str) -> String {
    let mut words: Vec<&str> = vec![];
    for word in context.split(|c: char| !(c.is_alphanumeric() || "+#.-".contains(c))) {
        let word = word.trim_matches(['.', '-']);
        if word.chars().count() > 1 && word.contains(|c: char| c.is_uppercase() || "+#".contains(c)) && !words.contains(&word) {
            words.push(word);
        }
    }
    words.truncate(40);
    words.join(", ")
}

#[cfg(feature = "speech")]
mod engine {
    use super::*;
    use crate::audio::{FRAME, RATE};
    use crate::{config, llm};
    use std::path::PathBuf;
    use whisper_rs::*;

    const THREADS: i32 = 4;

    /// The path of a model, downloading it on first use.
    fn model(name: &str, url: &str, note: &dyn Fn(String)) -> Result<PathBuf, String> {
        let dir = config::data_dir().join("models");
        config::private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(name);
        if !path.exists() {
            note(format!("Downloading the speech model {name}. This happens once."));
            llm::download(&format!("https://huggingface.co/{url}/resolve/main/{name}"), &path)?;
            note(String::new());
        }
        Ok(path)
    }

    /// Silero's speech model: tells speech from typing, fans and music.
    struct Silero {
        context: WhisperVadContext,
        recent: Vec<f32>,
        pending: usize,
        speaking: bool,
    }

    impl Silero {
        const STEP: usize = 5; // frames between looks: 160 ms
        const WINDOW: usize = 45 * FRAME; // the model restarts on every look and needs a run-up
    }

    impl Detector for Silero {
        fn is_speech(&mut self, frame: &[f32]) -> bool {
            self.recent.extend(frame);
            self.pending += 1;
            if self.pending == Self::STEP {
                self.pending = 0;
                self.recent.drain(..self.recent.len().saturating_sub(Self::WINDOW));
                if self.context.detect_speech(&self.recent).is_ok() {
                    let all = self.context.probabilities();
                    let newest = &all[all.len().saturating_sub(Self::STEP)..];
                    // Harder to start than to continue, so soft word endings stay attached.
                    let threshold = if self.speaking { 0.35 } else { 0.5 };
                    self.speaking = newest.iter().any(|p| *p > threshold);
                }
            }
            self.speaking
        }
    }

    pub fn detector(cfg: &Config) -> Box<dyn Detector> {
        let _ = cfg;
        let load = || {
            let path = model("ggml-silero-v5.1.2.bin", "ggml-org/whisper-vad", &|_| {})?;
            let mut params = WhisperVadContextParams::new();
            params.set_n_threads(1);
            WhisperVadContext::new(&path.to_string_lossy(), params).map_err(|e| e.to_string())
        };
        match load() {
            Ok(context) => Box::new(Silero { context, recent: vec![], pending: 0, speaking: false }),
            Err(_) => Box::new(Energy::default()),
        }
    }

    pub struct Engine(WhisperContext);

    impl Engine {
        pub fn load(cfg: &Config, note: impl Fn(String)) -> Result<Self, String> {
            install_logging_hooks(); // whisper.cpp would otherwise print to the terminal
            let name = &cfg.stt_model;
            let path = if name.contains('/') {
                PathBuf::from(name)
            } else {
                let english = cfg.language == "en" && ["tiny", "base", "small", "medium"].contains(&&**name);
                let suffix = if english { ".en" } else { "" };
                model(&format!("ggml-{name}{suffix}.bin"), "ggerganov/whisper.cpp", &note)?
            };
            WhisperContext::new_with_params(&path, WhisperContextParameters::default())
                .map(Self)
                .map_err(|e| format!("{}: {e}", path.display()))
        }

        pub fn transcribe(&self, cfg: &Config, samples: &[f32]) -> Result<String, String> {
            let mut params = FullParams::new(SamplingStrategy::BeamSearch { beam_size: 5, patience: -1.0 });
            params.set_n_threads(THREADS);
            params.set_language(Some(if cfg.language.is_empty() { "auto" } else { &cfg.language }));
            params.set_no_context(true);
            params.set_no_timestamps(true);
            params.set_suppress_nst(true);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_special(false);
            params.set_print_timestamps(false);
            // Whisper always encodes 30 s. Shrinking that to the clip (50 steps a second, with room to
            // spare) makes short questions several times faster.
            params.set_audio_ctx(((samples.len() * 50 / RATE) as i32 + 256).clamp(640, 1500));
            let hints = hints(&cfg.context);
            if !hints.is_empty() {
                params.set_initial_prompt(&hints);
            }
            // Clips under a second are ignored by the engine, so pad with silence.
            let mut padded = samples.to_vec();
            padded.resize(samples.len().max(RATE) + RATE / 5, 0.0);
            let mut state = self.0.create_state().map_err(|e| e.to_string())?;
            state.full(params, &padded).map_err(|e| e.to_string())?;
            let text: String = state
                .as_iter()
                .filter(|s| s.no_speech_probability() < 0.6)
                .filter_map(|s| s.to_str_lossy().ok().map(|t| t.into_owned()))
                .collect();
            let text = text.trim();
            // Whisper marks silence and noises like [BLANK_AUDIO] or (music).
            let marker = (text.starts_with('[') && text.ends_with(']')) || (text.starts_with('(') && text.ends_with(')'));
            Ok(if marker { String::new() } else { text.to_string() })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Needs recordings and downloads models: LUELY_SPEECH_DIR=dir cargo test --release -- --ignored --nocapture
        #[test]
        #[ignore]
        fn real_audio() {
            let dir = std::env::var("LUELY_SPEECH_DIR").expect("folder with 16 kHz mono .raw files");
            let cfg = Config { language: "en".into(), ..Config::default() };
            let engine = Engine::load(&cfg, |n| println!("{n}")).unwrap();
            let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
            files.sort();
            for path in files.iter().filter(|p| p.extension().is_some_and(|e| e == "raw")) {
                let samples: Vec<f32> = std::fs::read(path)
                    .unwrap()
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                    .collect();
                let start = std::time::Instant::now();
                let mut segmenter = crate::audio::Segmenter::new(detector(&cfg));
                let mut found: Vec<_> = samples.chunks_exact(FRAME).filter_map(|f| segmenter.feed(f.to_vec())).collect();
                found.extend(segmenter.flush());
                let detection = start.elapsed();
                println!("{} utterances={} detection={detection:.1?}", path.file_name().unwrap().display(), found.len());
                for clip in found {
                    let start = std::time::Instant::now();
                    println!("   {:?} in {:.1?}", engine.transcribe(&cfg, &clip).unwrap(), start.elapsed());
                }
            }
        }
    }
}

#[cfg(not(feature = "speech"))]
mod engine {
    use super::*;

    pub fn detector(_: &Config) -> Box<dyn Detector> {
        Box::new(Energy::default())
    }

    pub struct Engine;

    impl Engine {
        pub fn load(_: &Config, _: impl Fn(String)) -> Result<Self, String> {
            Err("this build has none. Rebuild with the speech feature, or use a speech API in Settings.".into())
        }

        pub fn transcribe(&self, _: &Config, _: &[f32]) -> Result<String, String> {
            unreachable!("load always fails")
        }
    }
}

pub use engine::{Engine, detector};

#[cfg(test)]
mod tests {
    #[test]
    fn hints_pick_names_from_background() {
        let hints = super::hints("I built PayFlow with Kubernetes and C++ at Acme. PayFlow grew.");
        assert_eq!(hints, "PayFlow, Kubernetes, C++, Acme");
    }
}
