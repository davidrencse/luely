//! The overlay. Everything is drawn inside one window: a popup, tooltip or dialog would be a separate
//! surface that the capture rules might not cover.
use crate::audio::{Heard, Listener, is_question};
use crate::companion::Companion;
use crate::config::{Config, PRESETS};
use crate::desktop::{self, Desktop};
use crate::history::{History, Line};
use crate::shield::{self, CaptureWatch, State};
use crate::{ipc, llm};
use iced::futures::channel::mpsc::UnboundedSender;
use iced::keyboard::{Key, Modifiers, key::Named};
use iced::widget::{
    button, checkbox, column, container, markdown, mouse_area, operation, row, rule, scrollable, space, text, text_editor,
    text_input,
};
use iced::{Border, Color, Element, Fill, Point, Shrink, Size, Task, Theme, window};
use image::RgbImage;
use serde_json::{Value, json};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

const WIDTH: f32 = 800.0;
/// Transcript lines between updates of the running notes.
const NOTES_EVERY: usize = 40;
const ACTIONS: [(&str, &str, &str); 3] = [
    (
        "say",
        "What should I say?",
        "Suggest what I (You) should say next, in two or three sentences I can speak aloud. If a question is open, answer it.",
    ),
    ("followups", "Follow-ups", "Suggest three sharp follow-up questions I could ask now, based on what was said."),
    (
        "recap",
        "Recap",
        "Recap this conversation: main points, decisions, open questions, and action items with owners. Leave out empty sections.",
    ),
];
const ASSIST: &str = "Work out what I need right now from my screen and the conversation, then help with it. If there is a \
                      question or problem, solve it: answer first, then a short explanation.";
const NOTE_TAKER: &str = "You keep the running notes of a live conversation. Merge the new lines into the notes and return \
    only the updated notes: people and roles, facts and numbers, decisions, open questions, commitments made by You. \
    Terse bullets, at most 300 words. Never invent anything.";

type Shot = Arc<Result<RgbImage, String>>;

#[derive(Clone, Debug)]
pub enum Msg {
    // from worker threads
    Piece(u64, String),
    Done(u64, Option<String>),
    Heard(Heard),
    Note(String),
    TakeShot,
    Shot(Shot),
    TakeProof,
    Proof(Shot),
    Capture(Option<bool>),
    Notes(i64, String, i64),
    Command(String, String, Sender<Value>),
    // from the window
    Start,
    Closed(window::Id),
    Drag,
    Key(Key, Modifiers),
    Modifiers(Modifiers),
    Input(String),
    Submit,
    Screenshot,
    Listen,
    AutoAnswer,
    Act(usize),
    Shield,
    Show(Page),
    ToggleSettings,
    Copy,
    New,
    Open(i64),
    Delete(i64),
    Edit(Field, String),
    EditLong(Field, text_editor::Action),
    Flip(Field, bool),
    Models,
    Phone,
    Save,
    Link,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    None,
    Answer,
    Settings,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Url,
    Key,
    Model,
    Context,
    Prompt,
    Stt,
    SttModel,
    SttUrl,
    SttKey,
    Language,
    HideWhileShared,
    LiveNotes,
    SaveHistory,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Typed,
    Heard,
}

pub type SelfTest = Arc<Mutex<Option<(State, String)>>>;

pub struct App {
    cfg: Config,
    draft: Config,
    draft_context: text_editor::Content,
    draft_prompt: text_editor::Content,
    desktop: Desktop,
    tx: UnboundedSender<Msg>,
    history: History,
    window: Option<window::Id>,
    height: f32,
    page: Page,
    input: String,
    note: String,
    modifiers: Modifiers,

    conversation: i64,
    transcript: Vec<Line>,
    chat: Vec<Value>,
    question: String,
    answer: String,
    rendered: markdown::Content,
    conversations: Vec<(i64, String, String)>,
    image: Option<Vec<u8>>,
    after_shot: Option<String>,
    reopen_after_shot: bool,

    generation: Arc<AtomicU64>,
    busy: Option<Kind>,
    pending: Option<String>,
    last_them: Option<(Instant, String)>,
    heard_question: Option<(Instant, String)>,
    noting: bool,
    since_note: usize,

    state: State,
    why: String,
    marker: bool,
    withdrawn: bool,
    reopen: bool,
    detectable: bool,
    watch: Option<CaptureWatch>,
    listener: Option<Listener>,
    companion: Option<Companion>,
    published: Arc<Mutex<Value>>,
    clean: Option<Child>,
    selftest: Option<SelfTest>,
}

impl App {
    pub fn new(cfg: Config, desktop: Desktop, history: History, tx: UnboundedSender<Msg>, selftest: Option<SelfTest>) -> Self {
        let conversation = history.start().unwrap_or_default();
        Self {
            draft: cfg.clone(),
            draft_context: text_editor::Content::with_text(&cfg.context),
            draft_prompt: text_editor::Content::with_text(&cfg.system_prompt),
            cfg,
            desktop,
            tx,
            history,
            window: None,
            height: 0.0,
            page: Page::None,
            input: String::new(),
            note: String::new(),
            modifiers: Modifiers::empty(),
            conversation,
            transcript: vec![],
            chat: vec![],
            question: String::new(),
            answer: String::new(),
            rendered: markdown::Content::new(),
            conversations: vec![],
            image: None,
            after_shot: None,
            reopen_after_shot: false,
            generation: Arc::default(),
            busy: None,
            pending: None,
            last_them: None,
            heard_question: None,
            noting: false,
            since_note: 0,
            state: State::Visible,
            why: String::new(),
            marker: cfg!(feature = "test-marker"),
            withdrawn: false,
            reopen: false,
            detectable: true,
            watch: None,
            listener: None,
            companion: None,
            published: Arc::default(),
            clean: None,
            selftest,
        }
    }

    pub fn update(&mut self, message: Msg) -> Task<Msg> {
        let task = self.handle(message);
        *self.published.lock().unwrap_or_else(|e| e.into_inner()) = self.status();
        let height = self.wanted_height();
        if height == self.height {
            return task;
        }
        self.height = height;
        match self.window {
            Some(id) => Task::batch([task, window::resize(id, Size::new(WIDTH, height))]),
            None => task,
        }
    }

    /// iced 0.14 does not notice its own resizes on Wayland and stretches the old picture. There the window
    /// keeps one size, and the unused part stays transparent.
    fn can_resize(&self) -> bool {
        self.desktop == Desktop::X11 || self.desktop.prefers_xwayland()
    }

    fn wanted_height(&self) -> f32 {
        if self.page != Page::None || !self.can_resize() {
            return 500.0;
        }
        let lines: usize = self.note.lines().map(|l| 1 + l.chars().count() / 100).sum();
        62.0 + if self.marker { 40.0 } else { 0.0 } + if lines > 0 { 10.0 + 20.0 * lines as f32 } else { 0.0 }
    }

    fn handle(&mut self, message: Msg) -> Task<Msg> {
        match message {
            Msg::Start => return self.start(),
            Msg::Piece(generation, piece) if generation == self.current() => {
                self.answer.push_str(&piece);
                self.rendered.push_str(&piece);
            }
            Msg::Done(generation, error) if generation == self.current() => self.done(error),
            Msg::Piece(..) | Msg::Done(..) | Msg::Link => {}
            Msg::Heard(Heard::Text(who, line)) => self.heard(who, &line),
            Msg::Heard(Heard::Note(note)) | Msg::Note(note) => self.note = note,
            Msg::TakeShot => self.capture(false, Msg::Shot),
            Msg::TakeProof => self.capture(true, Msg::Proof),
            Msg::Shot(shot) => return self.shot(&shot),
            Msg::Proof(shot) => return self.proof(&shot),
            Msg::Capture(running) => return self.capture_changed(running),
            Msg::Notes(conversation, notes, upto) => {
                self.noting = false;
                if !notes.is_empty() {
                    let notes: String = notes.chars().take(4000).collect();
                    let result = self.history.set_notes(conversation, &notes, upto);
                    self.ok(result);
                }
            }
            Msg::Command(command, text, reply) => {
                let (value, task) = self.command(&command, &text);
                *self.published.lock().unwrap_or_else(|e| e.into_inner()) = self.status();
                let _ = reply.send(value);
                return task;
            }
            Msg::Closed(id) => {
                if self.window == Some(id) {
                    self.window = None;
                }
            }
            Msg::Drag => return self.window.map_or(Task::none(), window::drag),
            Msg::Modifiers(modifiers) => self.modifiers = modifiers,
            Msg::Key(key, modifiers) => return self.key(&key, modifiers),
            Msg::Input(input) => self.input = input,
            Msg::Submit if self.modifiers.control() => return self.screenshot(Some(ASSIST.into())),
            Msg::Submit => {
                let typed = std::mem::take(&mut self.input);
                self.ask(&typed, Kind::Typed);
            }
            Msg::Screenshot => {
                if self.image.take().is_none() {
                    return self.screenshot(None);
                }
                self.note.clear();
            }
            Msg::Listen => self.toggle_listen(),
            Msg::AutoAnswer => {
                self.cfg.auto_answer = !self.cfg.auto_answer;
                self.draft.auto_answer = self.cfg.auto_answer;
                self.save_config();
            }
            Msg::Act(i) => self.act(i),
            Msg::Shield => return self.shield_pressed(),
            Msg::Show(page) => {
                if page == Page::History {
                    let result = self.history.conversations();
                    self.conversations = self.ok(result);
                }
                self.page = page;
            }
            Msg::ToggleSettings => {
                self.page = match self.page {
                    Page::Settings if self.answer.is_empty() && self.listener.is_none() => Page::None,
                    Page::Settings => Page::Answer,
                    _ => Page::Settings,
                }
            }
            Msg::Copy => return iced::clipboard::write(self.answer.clone()),
            Msg::New => self.new_conversation(),
            Msg::Open(id) => {
                self.load(id);
                self.page = Page::Answer;
            }
            Msg::Delete(id) => {
                let result = self.history.delete(id);
                self.ok(result);
                if id == self.conversation {
                    self.new_conversation();
                }
                return self.handle(Msg::Show(Page::History));
            }
            Msg::Edit(field, value) => *self.draft_text(field) = value,
            Msg::EditLong(Field::Context, action) => self.draft_context.perform(action),
            Msg::EditLong(_, action) => self.draft_prompt.perform(action),
            Msg::Flip(Field::HideWhileShared, on) => self.draft.hide_while_shared = on,
            Msg::Flip(Field::LiveNotes, on) => self.draft.live_notes = on,
            Msg::Flip(_, on) => self.draft.save_history = on,
            Msg::Models => {
                let (url, key, tx) = (self.draft.base_url.clone(), self.draft.api_key.clone(), self.tx.clone());
                thread::spawn(move || {
                    let note = match llm::list_models(&url, &key) {
                        Ok(models) if models.is_empty() => "The server has no models installed.".into(),
                        Ok(models) => format!("Models: {}", models.into_iter().take(30).collect::<Vec<_>>().join(", ")),
                        Err(e) => e,
                    };
                    tx.unbounded_send(Msg::Note(note))
                });
            }
            Msg::Phone => self.toggle_phone(),
            Msg::Save => self.save_settings(),
        }
        Task::none()
    }

    fn key(&mut self, key: &Key, modifiers: Modifiers) -> Task<Msg> {
        let message = match key.as_ref() {
            Key::Named(Named::Escape) => return self.close(),
            Key::Character(c) if modifiers.control() => match c {
                "n" => Msg::New,
                "o" => Msg::Show(Page::History),
                "s" => Msg::Screenshot,
                "m" => Msg::Listen,
                "g" => Msg::Act(0),
                "," => Msg::ToggleSettings,
                "q" => return self.quit(),
                _ => return Task::none(),
            },
            _ => return Task::none(),
        };
        self.handle(message)
    }

    /// Report a database error to the user and carry on.
    fn ok<T: Default>(&mut self, result: rusqlite::Result<T>) -> T {
        result.unwrap_or_else(|e| {
            self.note = format!("Could not use the conversation database: {e}");
            T::default()
        })
    }

    fn later(&self, ms: u64, message: Msg) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(ms));
            tx.unbounded_send(message)
        });
    }

    // --- the window ---------------------------------------------------------------

    /// Refuses while the screen is shared and this desktop cannot hide us.
    fn present(&mut self) -> Task<Msg> {
        if self.withdrawn {
            return Task::none();
        }
        let focus = operation::focus("question");
        if let Some(id) = self.window {
            return Task::batch([window::gain_focus(id), focus]);
        }
        self.height = self.wanted_height();
        let (id, open) = window::open(window::Settings {
            size: Size::new(WIDTH, self.height),
            position: window::Position::SpecificWith(|window, screen| Point::new((screen.width - window.width) / 2.0, 48.0)),
            resizable: false, // tiling window managers float windows of a fixed size
            decorations: false,
            transparent: true,
            level: window::Level::AlwaysOnTop,
            platform_specific: window::settings::PlatformSpecific { application_id: app_id(), override_redirect: false },
            ..Default::default()
        });
        self.window = Some(id);
        open.discard().chain(focus)
    }

    fn close(&mut self) -> Task<Msg> {
        self.window.take().map_or(Task::none(), window::close)
    }

    fn quit(&mut self) -> Task<Msg> {
        self.listener = None;
        self.companion = None;
        self.watch = None;
        self.stop_clean_screen();
        if self.selftest.is_none() {
            let _ = fs::remove_file(ipc::socket_path());
        }
        let close = self.close();
        shield::release(self.desktop);
        close.chain(iced::exit())
    }

    // --- staying out of captures ----------------------------------------------------

    /// Order matters: ask for exclusion, then look for a running capture, and only then open.
    fn start(&mut self) -> Task<Msg> {
        let granted = shield::apply(self.desktop);
        if granted.is_ok() || self.selftest.is_some() {
            self.state = if granted.is_ok() { State::Requested } else { State::Visible };
            self.why = granted.err().unwrap_or_default();
            return self.verify();
        }
        self.why = granted.unwrap_err();
        if self.desktop != Desktop::X11 {
            let _ = self.capture_changed(shield::capture_running());
        }
        self.watch_captures(true);
        self.present()
    }

    fn watch_captures(&mut self, on: bool) {
        if !on {
            self.watch = None;
        } else if self.watch.is_none() && self.desktop != Desktop::X11 {
            let tx = self.tx.clone();
            self.watch = Some(CaptureWatch::start(move |running| {
                let _ = tx.unbounded_send(Msg::Capture(running));
            }));
        }
    }

    /// Paint the marker, take a real capture, and look for the marker in it.
    fn verify(&mut self) -> Task<Msg> {
        self.marker = true;
        self.later(600, Msg::TakeProof);
        self.present()
    }

    fn capture(&self, whole: bool, message: fn(Shot) -> Msg) {
        let (desktop, tx) = (self.desktop, self.tx.clone());
        thread::spawn(move || tx.unbounded_send(message(Arc::new(desktop::screenshot(desktop, whole)))));
    }

    fn proof(&mut self, shot: &Result<RgbImage, String>) -> Task<Msg> {
        self.marker = cfg!(feature = "test-marker") && self.selftest.is_none();
        let mut error = String::new();
        match shot {
            // A marker that never reached the screen proves nothing.
            Ok(_) if self.window.is_none() => self.note = "Could not check: Luely was closed during the test.".into(),
            Ok(image) => self.state = if shield::marker_visible(image) { State::Visible } else { State::Hidden },
            Err(e) => {
                error.clone_from(e);
                self.note = format!("Could not check whether captures show Luely. {e}");
            }
        }
        if let Some(result) = &self.selftest {
            *result.lock().unwrap() = Some((self.state, error));
            return self.quit();
        }
        if self.state == State::Visible && self.why.is_empty() {
            self.why = "The desktop accepted the request to hide Luely, but a test capture still showed it.".into();
        }
        self.watch_captures(self.state != State::Hidden); // anything short of proof gets the fallback
        Task::none()
    }

    fn shield_pressed(&mut self) -> Task<Msg> {
        if self.desktop == Desktop::X11 {
            self.toggle_clean_screen();
            return Task::none();
        }
        if self.state == State::Hidden {
            self.note = "A test capture did not contain Luely. Checking again.".into();
            return self.verify();
        }
        match shield::apply(self.desktop) {
            Ok(()) => {
                self.why.clear();
                self.state = State::Requested;
                self.verify()
            }
            Err(why) => {
                self.why = why;
                let fallback = match (self.cfg.hide_while_shared, self.detectable) {
                    (true, true) => " Luely closes itself while the screen is shared.",
                    (true, false) => " It cannot detect screen sharing either: install pw-dump (PipeWire tools).",
                    _ => "",
                };
                self.note = format!("{}{fallback} Settings > Show on phone keeps answers off this screen.", self.why);
                Task::none()
            }
        }
    }

    fn capture_changed(&mut self, running: Option<bool>) -> Task<Msg> {
        if self.state == State::Hidden {
            return Task::none(); // a late event from a watch that has been stopped
        }
        self.detectable = running.is_some();
        let running = if self.cfg.hide_while_shared { running } else { Some(false) };
        match running {
            Some(true) if !self.withdrawn => {
                self.withdrawn = true;
                self.reopen = self.window.is_some() || self.height == 0.0;
                self.close()
            }
            Some(false) if self.withdrawn => {
                self.withdrawn = false;
                if self.reopen { self.present() } else { Task::none() }
            }
            _ => Task::none(),
        }
    }

    fn stop_clean_screen(&mut self) -> bool {
        self.clean.take().is_some_and(|mut child| {
            let running = matches!(child.try_wait(), Ok(None));
            let _ = child.kill();
            let _ = child.wait();
            running
        })
    }

    fn toggle_clean_screen(&mut self) {
        self.note = if self.stop_clean_screen() {
            "Clean screen closed.".into()
        } else {
            let started = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg("cleanview").spawn());
            match started {
                Ok(child) => {
                    self.clean = Some(child);
                    "Clean screen started. In your call, share the window \"Luely clean screen\", not the whole screen: \
                     X11 always shows Luely in whole-screen sharing."
                        .into()
                }
                Err(e) => format!("Could not start the clean screen: {e}"),
            }
        };
    }

    // --- screenshots ----------------------------------------------------------------

    /// Attach the screen to the next question, or ask `question` about it right away.
    fn screenshot(&mut self, question: Option<String>) -> Task<Msg> {
        if self.selftest.is_none() && !self.marker {
            self.after_shot = question;
            self.reopen_after_shot = self.window.is_some();
            self.later(250, Msg::TakeShot);
            return self.close(); // an excluded window is a black box in our own screenshot too
        }
        Task::none()
    }

    fn shot(&mut self, shot: &Result<RgbImage, String>) -> Task<Msg> {
        let question = self.after_shot.take();
        match shot.as_ref().map_err(String::clone).and_then(|image| desktop::jpeg(image.clone())) {
            Ok(jpeg) => {
                self.image = Some(jpeg);
                match question {
                    Some(q) => self.ask(&q, Kind::Typed),
                    None => self.note = "Screenshot attached to your next question.".into(),
                }
            }
            Err(e) => self.note = e,
        }
        if self.reopen_after_shot { self.present() } else { Task::none() }
    }

    // --- asking ---------------------------------------------------------------------

    fn current(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Orphans the answer being streamed: its thread stops, and what it already sent is ignored.
    fn supersede(&mut self) -> u64 {
        self.busy = None;
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn ask(&mut self, question: &str, kind: Kind) {
        let question = match question.trim() {
            "" if self.image.is_some() => "Help me with what is on my screen.",
            "" => return,
            q => q,
        };
        let id = self.supersede();
        self.busy = Some(kind);
        self.question = question.into();
        self.answer.clear();
        self.rendered = markdown::Content::new();
        self.note.clear();
        self.page = Page::Answer;
        let mut prompt = question.to_string();
        if kind == Kind::Heard {
            self.heard_question = Some((Instant::now(), prompt.clone()));
            prompt = format!(
                "The other person just asked: \"{question}\"\nAnswer it for me, in words I can say aloud. Start with the \
                 direct answer in one or two sentences, then up to three short supporting points."
            );
        }
        let messages = self.messages(&prompt, question);
        let (cfg, tx, generation) = (self.cfg.clone(), self.tx.clone(), self.generation.clone());
        thread::spawn(move || {
            let result = llm::stream_chat(&cfg, &messages, |piece| {
                let _ = tx.unbounded_send(Msg::Piece(id, piece.into()));
                generation.load(Ordering::Relaxed) == id
            });
            tx.unbounded_send(Msg::Done(id, result.err()))
        });
    }

    fn messages(&mut self, prompt: &str, question: &str) -> Vec<Value> {
        let mut system = self.cfg.system_prompt.clone();
        if !self.cfg.context.trim().is_empty() {
            system += &format!("\n\nBackground supplied by the user:\n{}", self.cfg.context.trim());
        }
        let transcript = self.prompt_transcript(question);
        let mut content = prompt.to_string();
        if !transcript.is_empty() {
            system += "\n\nThe transcript comes from speech recognition, so expect misheard words, above all technical terms \
                       and names. Work out what was meant from the context and answer that. You is the user; Them is \
                       everyone else.";
            content = format!("Live transcript so far:\n{transcript}\n\n{prompt}");
        }
        let content = match self.image.take() {
            Some(jpeg) => {
                let url = format!("data:image/jpeg;base64,{}", base64(&jpeg));
                json!([{"type": "text", "text": content}, {"type": "image_url", "image_url": {"url": url}}])
            }
            None => content.into(),
        };
        let mut messages = vec![json!({"role": "system", "content": system})];
        messages.extend(self.chat.iter().cloned());
        messages.push(json!({"role": "user", "content": content}));
        messages
    }

    /// The newest lines up to a size limit, older lines about the same thing, and the running notes. The
    /// prompt stays the same size in hour five as in minute five, which small local models depend on.
    fn prompt_transcript(&mut self, question: &str) -> String {
        let mut budget = 6000usize;
        let fits = self.transcript.iter().rev().take_while(|(_, text)| {
            let left = budget.checked_sub(text.len() + 6);
            budget = left.unwrap_or(0);
            left.is_some()
        });
        let count = fits.count();
        let related = self.history.related(self.conversation, question, count);
        let older = self.ok(related);
        let notes = self.history.notes(self.conversation);
        let (notes, _) = self.ok(notes);
        let mut parts = vec![];
        if !notes.is_empty() {
            parts.push(format!("Notes on the whole conversation:\n{notes}"));
        }
        if !older.is_empty() {
            parts.push(format!("Earlier in this conversation:\n{}", join(&older)));
        }
        let recent = join(&self.transcript[self.transcript.len() - count..]);
        if !recent.is_empty() {
            parts.push(if parts.is_empty() { recent } else { format!("Most recent:\n{recent}") });
        }
        parts.join("\n\n")
    }

    fn done(&mut self, error: Option<String>) {
        self.busy = None;
        if let Some(error) = error {
            self.note = error;
        }
        if !self.answer.is_empty() {
            self.chat.push(json!({"role": "user", "content": self.question}));
            self.chat.push(json!({"role": "assistant", "content": self.answer}));
            self.chat.drain(..self.chat.len().saturating_sub(12));
            let result = self.history.add_answer(self.conversation, &self.question, &self.answer);
            self.ok(result);
        }
        match self.pending.take() {
            Some(question) => self.ask(&question, Kind::Heard),
            None => self.update_notes(),
        }
    }

    // --- listening --------------------------------------------------------------------

    fn toggle_listen(&mut self) {
        if self.listener.take().is_none() {
            let tx = self.tx.clone();
            self.listener = Listener::start(self.cfg.clone(), move |heard| {
                let _ = tx.unbounded_send(Msg::Heard(heard));
            });
            if self.listener.is_some() {
                self.page = Page::Answer;
            }
        }
    }

    fn heard(&mut self, who: &str, line: &str) {
        let now = Instant::now();
        let recent = |since: Instant, seconds| now.duration_since(since) < Duration::from_secs(seconds);
        if who == "Them" {
            self.last_them = Some((now, line.into()));
        } else if self.last_them.as_ref().is_some_and(|(t, theirs)| recent(*t, 12) && similarity(theirs, line) > 0.75) {
            return; // the microphone picked up the speakers
        }
        self.transcript.push((who.into(), line.into()));
        self.transcript.drain(..self.transcript.len().saturating_sub(400)); // the database keeps all of it
        let result = self.history.add_line(self.conversation, who, line);
        self.ok(result);
        self.since_note += 1;

        let (mut asked, mut question) = (who == "Them" && is_question(line), line.to_string());
        if let Some((since, before)) = &self.heard_question
            && who == "Them"
            && recent(*since, 6)
            && (asked || line.split_whitespace().count() > 2)
        {
            // They paused mid-question: answer the whole of it.
            question = format!("{before} {line}");
            asked = true;
        }
        if !(asked && self.cfg.auto_answer) {
            self.update_notes();
        } else if self.busy == Some(Kind::Typed) {
            self.pending = Some(question); // never cut off an answer the user asked for
        } else {
            self.ask(&question, Kind::Heard);
        }
    }

    /// Fold new transcript lines into the notes in the background, never while an answer is pending.
    fn update_notes(&mut self) {
        if self.noting || self.busy.is_some() || !self.cfg.live_notes || self.since_note < NOTES_EVERY {
            return;
        }
        let id = self.conversation;
        let result = self.history.notes(id);
        let (notes, noted) = self.ok(result);
        let result = self.history.lines_after(id, noted, 120);
        let rows = self.ok(result);
        let Some(upto) = rows.last().map(|r| r.0) else { return };
        (self.noting, self.since_note) = (true, 0);
        let said: String = rows.iter().map(|(_, who, text)| format!("{who}: {text}\n")).collect();
        let current = if notes.is_empty() { "(none)" } else { &notes };
        let messages = [
            json!({"role": "system", "content": NOTE_TAKER}),
            json!({"role": "user", "content": format!("Current notes:\n{current}\n\nNew lines:\n{said}")}),
        ];
        let (cfg, tx) = (self.cfg.clone(), self.tx.clone());
        thread::spawn(move || {
            let mut text = String::new();
            let result = llm::stream_chat(&cfg, &messages, |piece| {
                text.push_str(piece);
                true
            });
            if result.is_err() {
                text.clear(); // the lines stay unnoted and are retried with the next batch
            }
            tx.unbounded_send(Msg::Notes(id, text.trim().into(), upto))
        });
    }

    fn act(&mut self, action: usize) {
        if self.transcript.is_empty() {
            self.note = "Nothing has been said yet. Start Listen first.".into();
        } else {
            self.ask(ACTIONS[action].2, Kind::Typed);
        }
    }

    // --- conversations ------------------------------------------------------------------

    /// Listening carries on; what is heard from now on belongs to the new conversation.
    fn new_conversation(&mut self) {
        let result = self.history.start();
        let id = self.ok(result);
        self.load(id);
        self.page = if self.listener.is_some() { Page::Answer } else { Page::None };
    }

    fn load(&mut self, id: i64) {
        self.supersede();
        self.conversation = id;
        (self.pending, self.image, self.heard_question, self.since_note) = (None, None, None, 0);
        self.note.clear();
        let result = self.history.lines(id, 400, 0);
        self.transcript = self.ok(result);
        let result = self.history.answers(id, 6);
        let answers = self.ok(result);
        self.chat = answers
            .iter()
            .flat_map(|(q, a)| [json!({"role": "user", "content": q}), json!({"role": "assistant", "content": a})])
            .collect();
        (self.question, self.answer) = answers.into_iter().next_back().unwrap_or_default();
        self.rendered = markdown::Content::parse(&self.answer);
    }

    // --- settings -------------------------------------------------------------------------

    fn draft_text(&mut self, field: Field) -> &mut String {
        let d = &mut self.draft;
        match field {
            Field::Key => &mut d.api_key,
            Field::Model => &mut d.model,
            Field::Stt => &mut d.stt,
            Field::SttModel => &mut d.stt_model,
            Field::SttUrl => &mut d.stt_base_url,
            Field::SttKey => &mut d.stt_api_key,
            Field::Language => &mut d.language,
            _ => &mut d.base_url,
        }
    }

    fn save_config(&mut self) {
        if let Err(e) = self.cfg.save() {
            self.note = format!("Could not save settings: {e}");
        }
    }

    fn save_settings(&mut self) {
        self.draft.context = self.draft_context.text().trim_end().into();
        self.draft.system_prompt = self.draft_prompt.text().trim_end().into();
        self.cfg = self.draft.clone();
        self.page = if self.answer.is_empty() && self.listener.is_none() { Page::None } else { Page::Answer };
        let restart = if self.listener.is_some() { " Restart Listen to use new speech settings." } else { "" };
        self.note = format!("Settings saved.{restart}");
        self.save_config();
    }

    fn toggle_phone(&mut self) {
        if self.companion.take().is_none() {
            match Companion::start(self.cfg.companion_port, self.published.clone()) {
                Ok(companion) => self.companion = Some(companion),
                Err(e) => self.note = format!("Could not open the phone page: {e}"),
            }
        }
    }

    // --- local API --------------------------------------------------------------------------

    fn status(&self) -> Value {
        json!({
            "question": self.question,
            "answer": self.answer,
            "transcript": join(&self.transcript[self.transcript.len().saturating_sub(60)..]),
            "note": self.note,
            "listening": self.listener.is_some(),
            "open": self.window.is_some(),
            "capture": self.state.name(),
            "withdrawn": self.withdrawn,
            "desktop": self.desktop.name(),
        })
    }

    fn command(&mut self, command: &str, text: &str) -> (Value, Task<Msg>) {
        let blocked = "The screen is being shared and this desktop cannot hide Luely, so it stays closed.";
        let opening = command == "show" || (command == "toggle" && self.window.is_none());
        let task = match command {
            _ if opening && self.withdrawn => return (json!({"error": blocked}), Task::none()),
            _ if opening => self.present(),
            "toggle" | "hide" => self.close(),
            "ask" => {
                self.ask(text, Kind::Typed);
                self.present() // stays closed while withdrawn; the answer still reaches the phone page
            }
            "screen" => {
                let task = self.screenshot((!text.is_empty()).then(|| text.into()));
                self.reopen_after_shot = true;
                task
            }
            "assist" => {
                let task = self.screenshot(Some(ASSIST.into()));
                self.reopen_after_shot = true;
                task
            }
            "listen" => self.handle(Msg::Listen),
            "new" => self.handle(Msg::New),
            "phone" => {
                let stopping = self.companion.is_some();
                self.toggle_phone();
                if !stopping && self.companion.is_none() {
                    return (json!({"error": self.note}), Task::none());
                }
                return (json!({"url": self.companion.as_ref().map(|c| &c.url)}), Task::none());
            }
            "quit" => self.quit(),
            "status" => Task::none(),
            _ => match ACTIONS.iter().position(|a| a.0 == command) {
                Some(action) => {
                    self.act(action);
                    self.present()
                }
                None => return (json!({"error": format!("unknown command {command}")}), Task::none()),
            },
        };
        (self.status(), task)
    }

    // --- drawing ------------------------------------------------------------------------------

    pub fn view(&self, _: window::Id) -> Element<'_, Msg> {
        let question = text_input("Ask anything", &self.input)
            .id("question")
            .on_input(Msg::Input)
            .on_submit(Msg::Submit)
            .padding([9, 11])
            .size(14)
            .style(input_style);
        let (label, colour) = match self.state {
            State::Hidden => ("Hidden", GREEN),
            State::Requested => ("Checking", AMBER),
            State::Visible => ("Not hidden", RED),
        };
        let bar = row![
            question,
            toggle("Screen", self.image.is_some(), Msg::Screenshot),
            toggle("Listen", self.listener.is_some(), Msg::Listen),
            button(text(label).size(14).color(colour)).padding([8, 12]).style(plain).on_press(Msg::Shield),
            toggle("Settings", self.page == Page::Settings, Msg::ToggleSettings),
        ]
        .spacing(8);
        let mut body = column![bar].spacing(10);
        if self.marker {
            let blocks = shield::MARKER.map(|[r, g, b]| {
                container(space()).width(60).height(30).style(move |_| Color::from_rgb8(r, g, b).into()).into()
            });
            body = body.push(row(blocks));
        }
        if !self.note.is_empty() {
            body = body.push(text(&self.note).size(14).color(AMBER));
        }
        match self.page {
            Page::None => {}
            Page::Answer => body = body.push(self.answer_page()),
            Page::Settings => body = body.push(self.settings_page()),
            Page::History => body = body.push(self.history_page()),
        }
        let height = if self.page == Page::None && !self.can_resize() { Shrink } else { Fill };
        let frame = container(body).padding([11, 12]).width(Fill).height(height).style(|_| container::Style {
            background: Some(Color::from_rgba8(24, 26, 29, 0.94).into()),
            border: Border { color: LINE, width: 1.0, radius: 14.0.into() },
            text_color: Some(TEXT),
            ..Default::default()
        });
        mouse_area(frame).on_press(Msg::Drag).into()
    }

    fn answer_page(&self) -> Element<'_, Msg> {
        let mut page = column![].spacing(10).height(Fill);
        if self.answer.is_empty() {
            let waiting = if self.busy.is_some() { "Thinking" } else { "" };
            page = page.push(container(text(waiting).size(14).color(MUTED)).height(Fill));
        } else {
            let style = markdown::Style::from_palette(theme().palette());
            let settings = markdown::Settings { code_size: 13.into(), ..markdown::Settings::with_text_size(14, style) };
            let answer = markdown::view(self.rendered.items(), settings).map(|_| Msg::Link);
            page = page.push(scrollable(container(answer).padding(4).width(Fill)).height(Fill).auto_scroll(true));
        }
        let listening = self.listener.is_some();
        if listening || !self.transcript.is_empty() {
            let shown = match self.transcript.len() {
                0 => "Listening to the microphone and system audio.".into(),
                n => join(&self.transcript[n.saturating_sub(80)..]),
            };
            page = page.push(rule::horizontal(1));
            page = page
                .push(scrollable(container(text(shown).size(13).color(MUTED)).padding(4).width(Fill)).height(118).anchor_bottom());
        }
        let mut foot = row![].spacing(6);
        if listening {
            foot = foot.push(toggle("Answer live", self.cfg.auto_answer, Msg::AutoAnswer));
            for (i, (_, label, _)) in ACTIONS.iter().enumerate() {
                foot = foot.push(toggle(label, false, Msg::Act(i)));
            }
        }
        foot = foot.push(space().width(Fill));
        foot = foot.push(toggle("Copy", false, Msg::Copy));
        foot = foot.push(toggle("History", false, Msg::Show(Page::History)));
        page.push(foot.push(toggle("New", false, Msg::New))).into()
    }

    fn history_page(&self) -> Element<'_, Msg> {
        let mut list = column![].spacing(4);
        if self.conversations.is_empty() {
            list = list.push(text("Conversations appear here once something has been asked or said.").size(14).color(MUTED));
        }
        for (id, when, title) in &self.conversations {
            let label = row![text(when).size(13).color(MUTED), text(title).size(14)].spacing(12);
            list = list.push(
                row![
                    button(label).padding([8, 12]).width(Fill).style(plain).on_press(Msg::Open(*id)),
                    toggle("Delete", false, Msg::Delete(*id)),
                ]
                .spacing(6),
            );
        }
        let back = row![space().width(Fill), toggle("Back", false, Msg::Show(Page::Answer))];
        column![scrollable(container(list).padding(iced::padding::right(12))).height(Fill), back].spacing(10).into()
    }

    fn settings_page(&self) -> Element<'_, Msg> {
        let d = &self.draft;
        let line = |label, field, value: &str, hint, secret| {
            let input = text_input(hint, value).on_input(move |v| Msg::Edit(field, v)).secure(secret).padding([7, 10]).size(14);
            labelled(label, input.style(input_style))
        };
        let long = |label, field, content| {
            let editor = text_editor(content).on_action(move |a| Msg::EditLong(field, a)).height(86).padding(9).size(14);
            labelled(
                label,
                editor.style(|theme, status| text_editor::Style {
                    background: DARK.into(),
                    border: field_border(matches!(status, text_editor::Status::Focused { .. })),
                    ..text_editor::default(theme, status)
                }),
            )
        };
        let flip = |label, field, on| {
            labelled("", checkbox(on).label(label).on_toggle(move |v| Msg::Flip(field, v)).size(16).text_size(14))
        };
        let presets = PRESETS.iter().map(|(name, url)| toggle(name, d.base_url == *url, Msg::Edit(Field::Url, url.to_string())));
        let phone = match &self.companion {
            Some(c) => format!(
                "{}\nAnyone on this network with the link can read your answers. The connection is not encrypted.",
                c.url
            ),
            None => "Opens a read-only page for devices on your network.".into(),
        };
        let form = column![
            labelled("AI server", row(presets).spacing(6)),
            line("Server URL", Field::Url, &d.base_url, "", false),
            line("API key", Field::Key, &d.api_key, "Not needed for local servers", true),
            line("Model", Field::Model, &d.model, "First available model", false),
            labelled("", toggle("List models", false, Msg::Models)),
            long("Background", Field::Context, &self.draft_context),
            long("Instructions", Field::Prompt, &self.draft_prompt),
            labelled(
                "Speech",
                row![
                    toggle("On this computer", d.stt != "api", Msg::Edit(Field::Stt, "local".into())),
                    toggle("API", d.stt == "api", Msg::Edit(Field::Stt, "api".into())),
                ]
                .spacing(6)
            ),
            line("Speech model", Field::SttModel, &d.stt_model, "base, small, a .bin path, or an API model", false),
            line("Speech URL", Field::SttUrl, &d.stt_base_url, "Same as the AI server", false),
            line("Speech API key", Field::SttKey, &d.stt_api_key, "Same as the AI server", true),
            line("Language", Field::Language, &d.language, "Detect automatically, or a code such as en", false),
            flip(
                "If this desktop cannot hide Luely, close it during screen sharing",
                Field::HideWhileShared,
                d.hide_while_shared
            ),
            flip("Keep running notes while listening (uses the AI in the background)", Field::LiveNotes, d.live_notes),
            flip("Save conversations on this computer (applies after a restart)", Field::SaveHistory, d.save_history),
            labelled(
                "Phone",
                row![
                    toggle("Show on phone", self.companion.is_some(), Msg::Phone),
                    text(phone).size(13).color(MUTED).width(Fill)
                ]
                .spacing(10)
            ),
        ]
        .spacing(10)
        .padding(iced::padding::right(14));
        let save = row![space().width(Fill), toggle("Save settings", true, Msg::Save)];
        column![scrollable(form).height(Fill), save].spacing(10).into()
    }
}

const TEXT: Color = Color::from_rgb8(236, 233, 226);
const MUTED: Color = Color::from_rgb8(170, 176, 182);
const LINE: Color = Color::from_rgb8(59, 64, 70);
const DARK: Color = Color::from_rgb8(16, 18, 20);
const AMBER: Color = Color::from_rgb8(240, 180, 90);
const GREEN: Color = Color::from_rgb8(127, 214, 162);
const RED: Color = Color::from_rgb8(255, 155, 133);

pub fn theme() -> Theme {
    Theme::custom(
        "Luely",
        iced::theme::Palette {
            background: Color::from_rgb8(24, 26, 29),
            text: TEXT,
            primary: AMBER,
            success: GREEN,
            warning: AMBER,
            danger: RED,
        },
    )
}

fn field_border(focused: bool) -> Border {
    Border { color: if focused { AMBER } else { LINE }, width: 1.0, radius: 8.0.into() }
}

fn input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    text_input::Style {
        background: DARK.into(),
        border: field_border(matches!(status, text_input::Status::Focused { .. })),
        value: TEXT,
        placeholder: Color::from_rgb8(132, 138, 144),
        ..text_input::default(theme, status)
    }
}

fn plain(_: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    let background = if hovered { Color::from_rgb8(54, 59, 65) } else { Color::from_rgb8(43, 47, 52) };
    button::Style { background: Some(background.into()), text_color: TEXT, border: field_border(false), ..Default::default() }
}

fn chosen(theme: &Theme, status: button::Status) -> button::Style {
    let text_color = Color::from_rgb8(27, 21, 8);
    button::Style { background: Some(AMBER.into()), text_color, border: field_border(true), ..plain(theme, status) }
}

fn toggle<'a>(label: &'a str, on: bool, message: Msg) -> Element<'a, Msg> {
    button(text(label).size(14)).padding([8, 12]).style(if on { chosen } else { plain }).on_press(message).into()
}

fn labelled<'a>(label: &'a str, field: impl Into<Element<'a, Msg>>) -> Element<'a, Msg> {
    row![container(text(label).size(14).color(MUTED)).width(110).padding([7, 0]), field.into()].spacing(10).into()
}

/// The capture rules match this name.
fn app_id() -> String {
    #[cfg(feature = "test-marker")]
    if let Ok(id) = std::env::var("LUELY_APP_ID") {
        return id;
    }
    "luely".into()
}

fn join(lines: &[Line]) -> String {
    lines.iter().map(|(who, text)| format!("{who}: {text}")).collect::<Vec<_>>().join("\n")
}

/// Share of letter pairs two texts have in common, 0 to 1.
fn similarity(a: &str, b: &str) -> f32 {
    let pairs = |s: &str| -> Vec<(char, char)> {
        let letters: Vec<char> = s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        letters.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (a, mut b) = (pairs(a), pairs(b));
    let total = a.len() + b.len();
    let shared = a.iter().filter(|p| b.iter().position(|q| q == *p).map(|i| b.swap_remove(i)).is_some()).count();
    if total == 0 { 0.0 } else { 2.0 * shared as f32 / total as f32 }
}

fn base64(data: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bits = chunk.iter().fold(0u32, |n, b| n << 8 | *b as u32) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            out.push(if i <= chunk.len() { SET[(bits >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::channel::mpsc::{UnboundedReceiver, unbounded};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// The real update loop against a stand-in AI server.
    struct Rig {
        app: App,
        rx: UnboundedReceiver<Msg>,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    fn rig() -> Rig {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = prompts.clone();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut line, mut length) = (String::new(), 0);
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    line.clear();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let reply = if body.contains("running notes") { "NOTES: budget is 40k" } else { "Answer." };
                seen.lock().unwrap().push(body);
                thread::sleep(Duration::from_millis(40));
                let event = json!({"choices": [{"delta": {"content": reply}}]});
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {event}\n\n: ping\n\ndata: {{\"choices\":[]}}\n\ndata: [DONE]\n\n"
                )
                .unwrap();
            }
        });
        let (tx, rx) = unbounded();
        let cfg = Config { base_url, model: "m".into(), save_history: false, ..Config::default() };
        Rig { app: App::new(cfg, Desktop::Wayland, History::in_memory(), tx, None), rx, prompts }
    }

    impl Rig {
        fn hear(&mut self, who: &'static str, line: &str) {
            let _ = self.app.update(Msg::Heard(Heard::Text(who, line.into())));
        }

        fn ask(&mut self, question: &str) {
            let _ = self.app.update(Msg::Input(question.into()));
            let _ = self.app.update(Msg::Submit);
        }

        fn settle(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while (self.app.busy.is_some() || self.app.noting) && Instant::now() < deadline {
                match self.rx.try_recv() {
                    Ok(message) => drop(self.app.update(message)),
                    Err(_) => thread::sleep(Duration::from_millis(2)),
                }
            }
            assert!(self.app.busy.is_none() && !self.app.noting, "{}", self.app.note);
        }

        fn last_prompt(&self) -> String {
            self.prompts.lock().unwrap().last().cloned().unwrap_or_default()
        }
    }

    #[test]
    fn answers_their_questions_only() {
        let mut r = rig();
        r.hear("You", "How are you?");
        r.hear("Them", "We moved to the new office.");
        assert!(r.app.busy.is_none());
        r.hear("Them", "What does a load balancer do?");
        r.settle();
        assert_eq!(r.app.answer, "Answer.");
        assert_eq!(r.prompts.lock().unwrap().len(), 1);
        assert!(r.last_prompt().contains("new office"));
    }

    #[test]
    fn question_split_by_a_pause_is_answered_whole() {
        let mut r = rig();
        r.hear("Them", "How would you scale a database?");
        r.hear("Them", "With ten million users.");
        r.settle();
        assert_eq!(r.app.question, "How would you scale a database? With ten million users.");
        assert_eq!(r.app.history.answers(r.app.conversation, 9).unwrap().len(), 1); // the superseded one is dropped
    }

    #[test]
    fn typed_question_is_not_interrupted() {
        let mut r = rig();
        r.ask("Mine");
        r.hear("Them", "What is your salary expectation?");
        assert_eq!(r.app.question, "Mine");
        r.settle();
        let asked: Vec<_> = r.app.history.answers(r.app.conversation, 9).unwrap().into_iter().map(|a| a.0).collect();
        assert_eq!(asked, ["Mine", "What is your salary expectation?"]);
    }

    #[test]
    fn speaker_echo_is_dropped() {
        let mut r = rig();
        r.hear("Them", "We ship every second Tuesday.");
        r.hear("You", "we ship every second tuesday");
        r.hear("You", "Good to know, thanks.");
        assert_eq!(r.app.transcript.len(), 2);
    }

    #[test]
    fn notes_reach_later_prompts_but_not_other_conversations() {
        let mut r = rig();
        for i in 0..NOTES_EVERY {
            r.hear("Them", &format!("Statement {i}."));
        }
        r.settle();
        r.ask("What was the budget?");
        r.settle();
        assert!(r.last_prompt().contains("budget is 40k"));
        let _ = r.app.update(Msg::New);
        r.ask("And now?");
        r.settle();
        assert!(!r.last_prompt().contains("40k") && !r.last_prompt().contains("Statement"));
    }

    #[test]
    fn hours_of_talk_keep_memory_and_prompts_flat() {
        let mut r = rig();
        r.app.cfg.live_notes = false;
        r.hear("Them", "The launch codename is Bluebird and it ships in March.");
        for i in 0..4500 {
            // Different wording per side, or the echo filter would rightly drop "You".
            match i % 2 {
                0 => r.hear("Them", &format!("Ordinary sentence number {i} about the weather today.")),
                _ => r.hear("You", &format!("Noted, that makes {i} remarks.")),
            }
        }
        r.ask("What was the launch codename?");
        r.settle();
        assert_eq!(r.app.transcript.len(), 400);
        assert!(r.last_prompt().contains("Bluebird") && r.last_prompt().len() < 12_000);
        assert_eq!(r.app.history.lines(r.app.conversation, -1, 0).unwrap().len(), 4501);
    }

    #[test]
    fn closes_while_shared_and_refuses_to_open() {
        let mut r = rig();
        let _ = r.app.present();
        let _ = r.app.update(Msg::Capture(Some(true)));
        assert!(r.app.window.is_none());
        assert!(r.app.command("show", "").0["error"].is_string());
        let _ = r.app.command("ask", "still works?");
        assert!(r.app.window.is_none());
        let _ = r.app.update(Msg::Capture(Some(false)));
        assert!(r.app.window.is_some());
    }

    #[test]
    fn encodes_base64() {
        assert_eq!(["", "f", "fo", "foo", "foob"].map(|s| base64(s.as_bytes())), ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg=="]);
    }
}
