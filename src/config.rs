//! Settings: JSON, readable only by the user because it can hold API keys.
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs, io};

pub const PRESETS: [(&str, &str); 5] = [
    ("Ollama", "http://localhost:11434/v1"),
    ("LM Studio", "http://localhost:1234/v1"),
    ("Groq", "https://api.groq.com/openai/v1"),
    ("OpenRouter", "https://openrouter.ai/api/v1"),
    ("OpenAI", "https://api.openai.com/v1"),
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub base_url: String,
    pub api_key: String,
    /// Empty: the first model the server lists.
    pub model: String,
    pub system_prompt: String,
    /// Résumé, agenda, notes: sent with every question.
    pub context: String,
    /// "local" or "api".
    pub stt: String,
    /// whisper.cpp model name or .bin path, or an API model id.
    pub stt_model: String,
    /// Empty: same server as `base_url`.
    pub stt_base_url: String,
    pub stt_api_key: String,
    /// Empty: detect.
    pub language: String,
    pub auto_answer: bool,
    /// Let the AI keep running notes, so late answers know early facts.
    pub live_notes: bool,
    /// Close during screen sharing if the desktop cannot exclude us.
    pub hide_while_shared: bool,
    pub save_history: bool,
    pub companion_port: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: PRESETS[0].1.into(),
            api_key: String::new(),
            model: String::new(),
            system_prompt: "You are a concise assistant in a small overlay window. Lead with the answer. \
                            Use short paragraphs or bullets. Say so when you are unsure."
                .into(),
            context: String::new(),
            stt: "local".into(),
            stt_model: "base".into(),
            stt_base_url: String::new(),
            stt_api_key: String::new(),
            language: String::new(),
            auto_answer: true,
            live_notes: true,
            hide_while_shared: true,
            save_history: true,
            companion_port: 8765,
        }
    }
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(fallback))
}

pub fn config_home() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("luely")
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

impl Config {
    fn path() -> PathBuf {
        config_home().join("luely/config.json")
    }

    /// A missing file means defaults. A broken one is an error: overwriting it would lose keys.
    pub fn load() -> Result<Self, String> {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        private_dir(path.parent().unwrap_or(Path::new(".")))?;
        let tmp = path.with_extension("tmp");
        let _ = fs::remove_file(&tmp);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.sync_all()?;
        fs::rename(tmp, path)
    }
}
