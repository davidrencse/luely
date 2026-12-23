//! Capture mic + system audio, cut it into utterances, transcribe them.
use crate::config::Config;
use crate::desktop::has;
use crate::llm;
use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const RATE: usize = 16_000;
/// 32 ms, the window Silero expects.
pub const FRAME: usize = 512;

/// Command writing 16 kHz mono s16le to stdout. PipeWire and PulseAudio both serve parec.
pub fn capture_command(system: bool) -> Option<Vec<&'static str>> {
    let source = if system { "@DEFAULT_MONITOR@" } else { "@DEFAULT_SOURCE@" };
    if has("parec") {
        let format = ["--format=s16le", "--rate=16000", "--channels=1", "--latency-msec=60", "--client-name=luely"];
        return Some([&["parec", "-d", source][..], &format].concat());
    }
    if has("pw-record") {
        let sink: &[&str] = if system { &["-P", "{ stream.capture.sink = true }"] } else { &[] };
        return Some([&["pw-record"], sink, &["--format=s16", "--rate=16000", "--channels=1", "--raw", "-"]].concat());
    }
    if has("ffmpeg") {
        return Some(vec![
            "ffmpeg", "-loglevel", "error", "-f", "pulse", "-i", source, "-ac", "1", "-ar", "16000", "-f", "s16le", "-",
        ]);
    }
    (has("arecord") && !system).then(|| vec!["arecord", "-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1"])
}

/// Decides whether a frame is speech.
pub trait Detector: Send {
    fn is_speech(&mut self, frame: &[f32]) -> bool;
}

/// Loudness against an adaptive noise floor. Fallback when the neural detector is not available.
pub struct Energy {
    floor: f32,
}

impl Default for Energy {
    fn default() -> Self {
        Self { floor: 0.0025 }
    }
}

impl Detector for Energy {
    fn is_speech(&mut self, frame: &[f32]) -> bool {
        let level = (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
        let speech = level > (self.floor * 3.0).max(0.006);
        // The floor follows quiet at once and steady noise slowly.
        self.floor += (level - self.floor) * if speech { 0.002 } else { 0.05 };
        speech
    }
}

/// Cuts the stream into utterances at pauses.
pub struct Segmenter {
    detector: Box<dyn Detector>,
    before: VecDeque<Vec<f32>>,
    buffer: Vec<f32>,
    voiced: usize,
    quiet: usize,
}

const fn frames(ms: usize) -> usize {
    ms * RATE / 1000 / FRAME
}

impl Segmenter {
    const SILENCE: usize = frames(640);
    const MAX: usize = frames(20_000);
    const MIN: usize = frames(250);
    /// Kept so the first word is not clipped. The neural detector also decides ~5 frames late.
    const BEFORE: usize = frames(640);

    pub fn new(detector: Box<dyn Detector>) -> Self {
        Self { detector, before: VecDeque::new(), buffer: vec![], voiced: 0, quiet: 0 }
    }

    pub fn feed(&mut self, frame: Vec<f32>) -> Option<Vec<f32>> {
        let speech = self.detector.is_speech(&frame);
        if self.buffer.is_empty() {
            self.before.push_back(frame);
            if speech {
                self.buffer = self.before.drain(..).flatten().collect();
                (self.voiced, self.quiet) = (1, 0);
            } else if self.before.len() > Self::BEFORE {
                self.before.pop_front();
            }
            return None;
        }
        self.buffer.extend(frame);
        self.voiced += usize::from(speech);
        self.quiet = if speech { 0 } else { self.quiet + 1 };
        let length = self.buffer.len() / FRAME;
        // In a long monologue, take a shorter pause rather than cutting mid-word at the limit.
        let needed = if length < Self::MAX * 3 / 5 { Self::SILENCE } else { Self::SILENCE / 3 };
        if self.quiet >= needed || length >= Self::MAX { self.flush() } else { None }
    }

    pub fn flush(&mut self) -> Option<Vec<f32>> {
        let speech = std::mem::take(&mut self.buffer);
        let long_enough = self.voiced >= Self::MIN;
        (self.voiced, self.quiet) = (0, 0);
        (long_enough && !speech.is_empty()).then_some(speech)
    }
}

pub fn to_wav(samples: &[f32]) -> Vec<u8> {
    let size = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(size as usize + 44);
    out.extend(b"RIFF");
    out.extend((36 + size).to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    out.extend((RATE as u32).to_le_bytes());
    out.extend((RATE as u32 * 2).to_le_bytes());
    out.extend(b"\x02\0\x10\0data");
    out.extend(size.to_le_bytes());
    out.extend(samples.iter().flat_map(|s| ((s * 32768.0) as i16).to_le_bytes()));
    out
}

/// Speech engines often drop the question mark, so sentence openings count too.
pub fn is_question(text: &str) -> bool {
    let text = text.trim();
    if text.ends_with('?') {
        return true;
    }
    let last = text.trim_end_matches(['.', '!']).rsplit(['.', '!', '?']).next().unwrap_or_default().to_lowercase();
    let words: Vec<&str> = last.split_whitespace().map(|w| w.trim_matches(',')).collect();
    const FILLER: &str = " so and okay ok well now alright right then great but um uh ";
    const OPENERS: &str = " what why how when where who which can could would will do does did is are was were have has \
                           should explain describe compare define ";
    let start = words.iter().position(|w| !FILLER.contains(&format!(" {w} "))).unwrap_or(words.len());
    let body = &words[start..];
    words.len() >= 4
        && body.first().is_some_and(|w| {
            OPENERS.contains(&format!(" {w} "))
                || (["tell", "walk", "talk", "give", "show"].contains(w) && body.get(1) == Some(&"me"))
        })
}

/// Utterances waiting for transcription. Bounded: if the engine is too slow to be live, the oldest go.
#[derive(Default)]
struct Jobs {
    queue: Mutex<VecDeque<(&'static str, Vec<f32>)>>,
    ready: Condvar,
}

impl Jobs {
    const LIMIT: usize = 40;

    /// Returns false if something had to be skipped.
    fn push(&self, job: (&'static str, Vec<f32>)) -> bool {
        let mut queue = self.queue.lock().unwrap();
        queue.push_back(job);
        let kept = queue.len() <= Self::LIMIT;
        if !kept {
            queue.pop_front();
        }
        self.ready.notify_one();
        kept
    }

    fn pop(&self) -> Option<(&'static str, Vec<f32>)> {
        let queue = self.queue.lock().unwrap();
        self.ready.wait_timeout_while(queue, Duration::from_millis(500), |q| q.is_empty()).unwrap().0.pop_front()
    }
}

#[derive(Clone, Debug)]
pub enum Heard {
    Text(&'static str, String),
    Note(String),
}

type Sink = Arc<dyn Fn(Heard) + Send + Sync>;

pub struct Listener {
    stop: Arc<AtomicBool>,
    recorders: Vec<Arc<Mutex<Option<Child>>>>,
}

impl Listener {
    pub fn start(cfg: Config, sink: impl Fn(Heard) + Send + Sync + 'static) -> Option<Self> {
        let commands = [("You", capture_command(false)), ("Them", capture_command(true))];
        Self::with_commands(cfg, commands, Arc::new(sink))
    }

    fn with_commands(cfg: Config, commands: [(&'static str, Option<Vec<&'static str>>); 2], sink: Sink) -> Option<Self> {
        let (stop, jobs) = (Arc::new(AtomicBool::new(false)), Arc::new(Jobs::default()));
        let mut recorders = vec![];
        for (who, command) in commands {
            let Some(command) = command else {
                let what = if who == "You" { "the microphone" } else { "system audio" };
                sink(Heard::Note(format!("No recorder for {what}: install pulseaudio-utils (parec) or pipewire (pw-record).")));
                continue;
            };
            let child = Arc::new(Mutex::new(None));
            recorders.push(child.clone());
            let (stop, jobs, sink, cfg) = (stop.clone(), jobs.clone(), sink.clone(), cfg.clone());
            thread::spawn(move || record(who, &command, &cfg, &child, &stop, &jobs, &sink));
        }
        if recorders.is_empty() {
            return None;
        }
        let stopped = stop.clone();
        thread::spawn(move || transcribe(&cfg, &stopped, &jobs, &sink));
        Some(Self { stop, recorders })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for recorder in &self.recorders {
            if let Some(child) = recorder.lock().unwrap().as_mut() {
                let _ = child.kill();
            }
        }
    }
}

/// Restarts the recorder when it dies: unplugged headset, suspend, audio server restart.
fn record(
    who: &'static str,
    command: &[&str],
    cfg: &Config,
    slot: &Mutex<Option<Child>>,
    stop: &AtomicBool,
    jobs: &Jobs,
    sink: &Sink,
) {
    let queue = |speech: Option<Vec<f32>>| {
        if speech.is_some_and(|s| !jobs.push((who, s))) {
            sink(Heard::Note(
                "Transcription is falling behind, so some speech was skipped. Use a smaller speech model.".into(),
            ));
        }
    };
    let mut failures = 0u32;
    loop {
        let started = Instant::now();
        let stdout = {
            let mut slot = slot.lock().unwrap(); // held while spawning, so Drop cannot miss the child
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let child = Command::new(command[0]).args(&command[1..]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
            let mut child = child.ok();
            let stdout = child.as_mut().and_then(|c| c.stdout.take());
            *slot = child;
            stdout
        };
        if let Some(mut stdout) = stdout {
            let mut segmenter = Segmenter::new(crate::speech::detector(cfg));
            let mut bytes = [0u8; FRAME * 2];
            while stdout.read_exact(&mut bytes).is_ok() {
                let samples = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0);
                queue(segmenter.feed(samples.collect()));
            }
            queue(segmenter.flush());
        }
        if let Some(child) = slot.lock().unwrap().as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        failures = if started.elapsed() > Duration::from_secs(30) { 1 } else { failures + 1 };
        if failures == 3 && !stop.load(Ordering::SeqCst) {
            sink(Heard::Note(format!("Recording ({who}) keeps stopping. Still retrying; check your audio devices.")));
        }
        for _ in 0..2u32.pow(failures.min(4)) * 5 {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn transcribe(cfg: &Config, stop: &AtomicBool, jobs: &Jobs, sink: &Sink) {
    let mut engine = None;
    while !stop.load(Ordering::SeqCst) {
        if cfg.stt != "api" && engine.is_none() {
            match crate::speech::Engine::load(cfg, |note| sink(Heard::Note(note))) {
                Ok(loaded) => engine = Some(loaded),
                Err(e) => return sink(Heard::Note(format!("Local speech is not available: {e}"))),
            }
        }
        let Some((who, samples)) = jobs.pop() else { continue };
        let text = match &engine {
            Some(engine) => engine.transcribe(cfg, &samples),
            None => llm::transcribe(cfg, &to_wav(&samples)),
        };
        match text {
            _ if stop.load(Ordering::SeqCst) => {}
            Ok(text) if text.is_empty() => {}
            Ok(text) => sink(Heard::Text(who, text)),
            Err(e) => sink(Heard::Note(format!("Transcription failed: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ms: usize, amplitude: f32) -> impl Iterator<Item = f32> {
        (0..RATE * ms / 1000).map(move |i| amplitude * (i as f32 * 0.17).sin())
    }

    #[test]
    fn cuts_speech_at_silence_and_drops_clicks() {
        let audio: Vec<f32> = tone(900, 0.0006)
            .chain(tone(1500, 0.25))
            .chain(tone(1200, 0.0006))
            .chain(tone(90, 0.25))
            .chain(tone(1200, 0.0006))
            .collect();
        let mut segmenter = Segmenter::new(Box::new(Energy::default()));
        let found: Vec<_> = audio.chunks_exact(FRAME).filter_map(|f| segmenter.feed(f.to_vec())).collect();
        assert_eq!(found.len(), 1);
        let seconds = found[0].len() as f32 / RATE as f32;
        assert!((1.5..3.2).contains(&seconds), "{seconds}");
    }

    #[test]
    fn spots_questions() {
        for q in [
            "What is a mutex?",
            "So, how would you scale this service",
            "Tell me about a hard project.",
            "Thanks for coming. Can you walk me through your resume",
        ] {
            assert!(is_question(q), "{q}");
        }
        for s in ["I see.", "What a day.", "That is how we do it here.", "Great, thanks.", "", "?!."] {
            assert!(!is_question(s), "{s}");
        }
    }

    #[test]
    fn backlog_keeps_the_newest() {
        let jobs = Jobs::default();
        let kept = (0..Jobs::LIMIT + 5).filter(|i| jobs.push(("You", vec![*i as f32]))).count();
        assert_eq!((kept, jobs.pop().unwrap().1[0]), (Jobs::LIMIT, 5.0));
    }

    #[test]
    fn dead_recorder_is_restarted() {
        let runs = std::env::temp_dir().join(format!("luely-rec-{}", std::process::id()));
        let script: &'static str = format!("echo x >> {}", runs.display()).leak();
        let cfg = Config { stt: "api".into(), ..Config::default() };
        let commands = [("You", Some(vec!["sh", "-c", script])), ("Them", None)];
        let listener = Listener::with_commands(cfg, commands, Arc::new(|_| {})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        while std::fs::read(&runs).map_or(0, |b| b.len()) < 4 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        drop(listener);
        assert!(std::fs::read(&runs).unwrap().len() >= 4);
        std::fs::remove_file(runs).unwrap();
    }
}
