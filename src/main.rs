mod app;
mod audio;
mod cleanview;
mod companion;
mod config;
mod desktop;
mod history;
mod ipc;
mod llm;
mod shield;
mod speech;

use app::{App, Msg, SelfTest};
use config::Config;
use desktop::Desktop;
use history::History;
use iced::futures::StreamExt;
use iced::futures::channel::mpsc::unbounded;
use iced::{Subscription, Task, event, keyboard, window};
use shield::State;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

const HELP: &str = "\
AI overlay for Linux. Run without a command to start it.

Usage: luely [command]

Controlling the running overlay:
  toggle          open or close it (bind this to a key)
  show, hide      open it, close it
  ask <text>      ask a question
  screen [text]   attach a screenshot; with text, ask about it right away
  assist          help with whatever is on the screen and in the conversation
  listen          start or stop transcribing
  say             suggest what to say next
  followups       suggest follow-up questions
  recap           summarise the conversation
  new             start a new conversation (listening carries on)
  phone           start or stop the page for your phone, and print its link
  status          print question, answer, transcript and capture state as JSON
  quit            stop Luely

Other:
  doctor                check dependencies, and whether captures show the overlay
  cleanview [--managed] X11: open a window to share that shows the desktop without Luely
  setup-niri            add the capture rule to your niri config
  history [text]        print saved answers
  --help, --version";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map_or("", String::as_str);
    let rest = args.get(1..).unwrap_or_default().join(" ");
    let result = match command {
        "" => start(),
        "-h" | "--help" | "help" => {
            println!("{HELP}");
            Ok(())
        }
        "-V" | "--version" => {
            println!("luely {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "doctor" => return doctor(),
        "cleanview" => cleanview::run(rest == "--managed").map_err(|e| format!("Could not open the clean screen: {e}")),
        "setup-niri" => shield::setup_niri().map(|()| println!("Rule added. niri reloads its config by itself.")),
        "history" => print_history(&rest),
        "ask" if rest.is_empty() => Err("What should Luely answer? Usage: luely ask <text>".into()),
        "toggle" | "show" | "hide" | "ask" | "screen" | "assist" | "listen" | "say" | "followups" | "recap" | "new"
        | "phone" | "status" | "quit" => control(command, &rest),
        other => Err(format!("Unknown command {other}. See luely --help.")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn control(command: &str, text: &str) -> Result<(), String> {
    let reply = match ipc::send(command, text) {
        Some(reply) => reply,
        None if matches!(command, "toggle" | "show") => return start(),
        None => return Err("Luely is not running. Start it with: luely".into()),
    };
    if let Some(error) = reply["error"].as_str() {
        return Err(error.into());
    }
    match command {
        "status" => println!("{reply:#}"),
        "phone" => println!("{}", reply["url"].as_str().unwrap_or("Phone page stopped.")),
        _ => {}
    }
    Ok(())
}

fn print_history(term: &str) -> Result<(), String> {
    for (when, question, answer) in History::open()?.search(term).map_err(|e| e.to_string())? {
        println!("## {when}  {question}\n\n{answer}\n");
    }
    Ok(())
}

fn start() -> Result<(), String> {
    if ipc::send("show", "").is_some() {
        return Ok(());
    }
    run(Config::load()?, None)
}

fn run(cfg: Config, selftest: Option<SelfTest>) -> Result<(), String> {
    let desktop = Desktop::detect();
    let history = if cfg.save_history && selftest.is_none() { History::open()? } else { History::in_memory() };
    let (tx, rx) = unbounded();
    if selftest.is_none() {
        ipc::serve(tx.clone()).map_err(|e| format!("Cannot open {}: {e}", ipc::socket_path().display()))?;
    }
    if desktop.prefers_xwayland() {
        desktop::use_xwayland();
    }
    let start = Mutex::new(Some((App::new(cfg, desktop, history, tx, selftest), rx)));
    let boot = move || {
        let (app, rx) = start.lock().unwrap().take().expect("booted once");
        (app, Task::done(Msg::Start).chain(Task::stream(rx.map(|m| m))))
    };
    iced::daemon(boot, App::update, App::view)
        .title(|_: &App, _| "Luely".to_string())
        .theme(|_: &App, _| app::theme())
        .style(|_, theme| iced::theme::Style {
            background_color: iced::Color::TRANSPARENT,
            text_color: theme.palette().text,
        })
        .subscription(|_| {
            Subscription::batch([
                window::close_events().map(Msg::Closed),
                event::listen_with(|event, _, _| match event {
                    iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                        Some(Msg::Key(key, modifiers))
                    }
                    iced::Event::Keyboard(keyboard::Event::ModifiersChanged(m)) => Some(Msg::Modifiers(m)),
                    _ => None,
                }),
            ])
        })
        .run()
        .map_err(|e| format!("Could not open a window: {e}"))
}

fn doctor() -> ExitCode {
    let row = |label: &str, ok: bool, detail: &str| println!("{}  {label:<14} {detail}", if ok { "ok  " } else { "MISS" });
    let cfg = Config::load().unwrap_or_else(|e| {
        row("settings", false, &e);
        Config::default()
    });
    let desktop = Desktop::detect();
    row("desktop", true, &desktop.name());
    for (label, system) in [("microphone", false), ("system audio", true)] {
        let command = audio::capture_command(system);
        let hint = "install pulseaudio-utils (parec) or pipewire (pw-record)";
        row(label, command.is_some(), command.as_ref().map_or(hint, |c| c[0]));
    }
    let speech = if cfg.stt == "api" { "API" } else { "on this computer (whisper.cpp)" };
    let missing = "not in this build: rebuild with the speech feature, or use an API";
    let has_speech = cfg.stt == "api" || cfg!(feature = "speech");
    row("speech", has_speech, if has_speech { speech } else { missing });
    match llm::list_models(&cfg.base_url, &cfg.api_key) {
        Ok(models) => row("AI server", !models.is_empty(), &format!("{}: {} models", cfg.base_url, models.len())),
        Err(e) => row("AI server", false, &e),
    }
    if matches!(desktop, Desktop::Sway | Desktop::Gnome | Desktop::Wayland) {
        row("share watch", desktop::has("pw-dump"), "pw-dump (PipeWire tools)");
    }
    let result = SelfTest::default();
    if let Err(e) = run(cfg, Some(Arc::clone(&result))) {
        row("capture", false, &e);
        return ExitCode::FAILURE;
    }
    let result = result.lock().unwrap().take();
    let (hidden, detail) = match result {
        Some((_, e)) if !e.is_empty() => (false, format!("could not check. {e}")),
        Some((State::Hidden, _)) => (true, "hidden: a real capture did not contain Luely".into()),
        Some((State::Visible, _)) => (false, "visible: a real capture showed Luely".into()),
        _ => (false, "could not check".into()),
    };
    row("capture", hidden, &detail);
    if hidden { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
