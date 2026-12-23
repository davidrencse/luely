# Luely

An open-source AI overlay for Linux, written in Rust. It listens to your conversation, reads your screen when you ask, and
answers in a small floating window. It works with local models, and it stays out of screen sharing wherever the desktop
makes that possible.

> **Early release.** See [Status](#status) for what has been tested and what has not.

- **Live answers.** Transcribes your microphone and system audio, notices questions, and answers them as they are asked.
- **Knows the conversation.** Each answer sees the recent transcript, earlier lines on the same topic, running notes on the
  whole session, and your own background text (résumé, agenda, product facts).
- **Long sessions.** Prompt size and memory stay flat. Every line is saved as it arrives, in separate, searchable conversations.
- **Checks its own privacy.** Luely takes a real capture and looks for itself. The bar says **Hidden** only if that capture came back clean.
- **Your choice of AI.** Ollama, LM Studio, llama.cpp, Groq, OpenRouter, OpenAI, or any OpenAI-compatible server.
- **No account, telemetry or paid tier.**

## Install

```sh
git clone https://github.com/davidrencse/luely.git
cd luely
./install.sh --deps
```

This builds from source and installs to `~/.local/bin`. `--deps` installs system packages with `sudo`; leave it off to see
the list instead. Rust is installed through [rustup](https://rustup.rs) if yours is missing or older than 1.89.
`--no-speech` leaves out local speech recognition for a faster build.

The installer knows apt, dnf, zypper, pacman, apk and xbps.

## Quick start

1. Start a model server. With [Ollama](https://ollama.com), install a chat model with `ollama pull`. To ask about your screen, pick one that accepts images.
2. Run `luely doctor` to check audio, the AI server and screen capture.
3. Run `luely`, then press **Listen** or type a question. The first Listen downloads a speech model of about 150 MB.
4. Bind `luely toggle` to a key in your desktop's settings:

```sh
bindsym $mod+backslash exec luely toggle                      # Sway, i3
```
```lua
hl.bind("SUPER + backslash", hl.dsp.exec_cmd("luely toggle")) -- Hyprland
```

## Screen sharing

Linux has no universal way to hide a window from capture, so each desktop needs its own method.

| Desktop | What viewers see | How |
|---|---|---|
| **Hyprland** | A black box | `no_screen_share` rule, reapplied after config reloads |
| **KDE Plasma 6.7+** | Nothing | KWin's `excludeFromCapture`. Plasma 6.6 covers recordings but not screenshots |
| **niri 25.11+** | A black box | Run `luely setup-niri` once. It backs up your config first |
| **Sway, GNOME, other Wayland** | Nothing, because Luely closes | It closes when a portal screen share starts and reopens when it ends |
| **X11** | Nothing, if you share the *Luely clean screen* window | A live copy of your desktop without Luely. Sharing the whole screen does show Luely |

**On X11,** click **Not hidden** or run `luely cleanview`, then share the window named *Luely clean screen*. For OBS, add `--managed`.

**On any desktop,** `luely phone` shows the answers on a phone or second computer, which keeps them off the shared screen.

Limits:

- Programs on your computer can list processes and windows, so they can tell that Luely is running. It does not disguise itself.
- On Sway and GNOME, tools that capture without PipeWire (`grim`, `wf-recorder`) do not make Luely close.
- A camera pointed at your screen sees everything on it.

Recording people may require their consent, and many interviews, exams and workplaces restrict AI assistance. Following
those rules is up to you.

## Status

Measured with this version, counting the frames of a real portal screencast in which Luely was visible:

| Desktop | Protected | Protection turned off |
|---|---|---|
| Hyprland 0.57 | 0 of 49 | 44 of 44 |
| Sway 1.12 | 0 of 100 | 107 of 107 |

On X11, the clean screen left Luely out while a capture of the whole screen showed it.

Not tested yet with this version: KDE, niri, GNOME, tiling window managers on X11, live speech from end to end, the installer
on each distribution, and calls in Zoom, Meet or Teams themselves. Do a trial call with a second device before you rely on it.

Known issue: on Hyprland, Sway, KDE and niri the window keeps its full height even when only the bar is showing. The empty
part is transparent but still catches clicks.

## Using Luely

| Key | Action |
|---|---|
| `Enter` | Ask |
| `Ctrl+Enter` | Assist: help with the screen and the conversation |
| `Ctrl+S` | Attach a screenshot to the next question |
| `Ctrl+M` | Start or stop listening |
| `Ctrl+G` | What should I say? |
| `Ctrl+N` / `Ctrl+O` | New conversation / history |
| `Ctrl+,` | Settings |
| `Esc` / `Ctrl+Q` | Close / quit |

Every action is also a command, so you can bind or script it:

```sh
luely ask "Summarise the last point"
luely screen "What does this error mean?"
luely status          # JSON: question, answer, transcript, capture state
luely history redis   # search saved answers
luely --help          # everything else
```

## Privacy and security

- With a local AI server and local speech, conversations stay on your computer. The speech model comes from Hugging Face once.
- With a hosted AI, your questions, transcript, background text and attached screenshots go to that provider. With a speech API, so does the audio.
- Audio is never saved. Conversations are stored unencrypted in `~/.local/share/luely`, and settings with API keys in `~/.config/luely`. Only your user can read the files.
- No network port is open unless you start the phone page. That page is read-only and needs the random token in its link, but it uses plain HTTP, so use it only on networks you trust.

## Development

```sh
cargo test
cargo build --release
```

| File | Responsibility |
|---|---|
| `shield.rs` | Capture exclusion per desktop, self-test marker, share detection |
| `cleanview.rs` | X11 clean screen (Composite and Render) |
| `audio.rs`, `speech.rs` | Recording, voice detection, transcription |
| `llm.rs`, `history.rs`, `config.rs` | AI client, conversations, settings |
| `app.rs`, `ipc.rs`, `companion.rs` | Overlay, local commands, phone page |

For a change to capture behaviour, include `luely doctor` output from the desktop you tested.

## License

[GPL-3.0-or-later](LICENSE). Inspired by Cluely and Pluely, and not affiliated with either.
