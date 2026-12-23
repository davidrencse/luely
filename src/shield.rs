//! Keep the overlay out of screen capture.
//!
//! A Wayland compositor decides which pixels a capture client gets, so exclusion is requested from the
//! compositor. No request is trusted until `marker_visible` has looked at a real capture. Where no such
//! request exists (GNOME, Sway, X11) the fallbacks are: close while a capture runs (`CaptureWatch`), the
//! clean screen (cleanview.rs), and the phone page (companion.rs).
use crate::config::config_home;
use crate::desktop::{Desktop, run};
use image::RgbImage;
use serde_json::Value;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{env, fs, thread};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Absent from a real capture.
    Hidden,
    /// The compositor accepted the request, no capture taken yet.
    Requested,
    /// Captures show the overlay.
    Visible,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::Requested => "requested",
            Self::Visible => "visible",
        }
    }
}

/// Ask the compositor to exclude us. Must run before the window first opens.
/// The error explains to the user why it cannot.
pub fn apply(desktop: Desktop) -> Result<(), String> {
    match desktop {
        Desktop::Hyprland => {
            if !hyprland_rules() {
                return Err("Hyprland refused the no_screen_share rule.".into());
            }
            watch_hyprland_reloads();
            Ok(())
        }
        Desktop::Kde => kwin_script(),
        Desktop::Niri => niri_rule_present()
            .then_some(())
            .ok_or("Run `luely setup-niri` once to add the rule to your niri config.".into()),
        Desktop::Sway => {
            run(
                "swaymsg",
                &["for_window [app_id=\"^luely$\"] floating enable, sticky enable, border none, \
                   move position center, move position 50 ppt 48 px, move left 400 px"],
            );
            Err("Sway has no capture exclusion.".into())
        }
        Desktop::X11 => Err("X11 lets every program read the whole screen.".into()),
        Desktop::Gnome | Desktop::Wayland => Err("This desktop has no way to exclude a window from capture.".into()),
    }
}

/// Undo what would outlive us.
pub fn release(desktop: Desktop) {
    if desktop == Desktop::Kde {
        let _ = kwin_unload();
    }
}

fn hyprland_rules() -> bool {
    // no_anim matters: the close animation renders from an unprotected snapshot.
    const LUA: &str = "hl.window_rule({ name = \"luely\", match = { class = \"^luely$\" }, float = true, pin = true, \
                       no_anim = true, no_screen_share = true, move = { \"(monitor_w-window_w)/2\", 48 } })";
    let ok = |args: &[&str]| run("hyprctl", args).is_some_and(|r| r.trim() == "ok");
    if ok(&["eval", LUA]) {
        return true;
    }
    // hyprlang configs: 0.53+ syntax, then the older one.
    let all = |keyword: &str, rules: [&str; 4], new: bool| {
        rules.iter().all(|r| {
            let rule = if new { format!("match:class ^(luely)$, {r} on") } else { format!("{r}, class:^(luely)$") };
            ok(&["keyword", keyword, &rule])
        })
    };
    let old = ["float", "pin", "noanim", "noscreenshare"];
    all("windowrule", ["float", "pin", "no_anim", "no_screen_share"], true)
        || all("windowrulev2", old, false)
        || all("windowrule", old, false)
}

/// A config reload drops runtime rules, so put ours back as soon as it happens.
fn watch_hyprland_reloads() {
    static WATCHING: AtomicBool = AtomicBool::new(false);
    if WATCHING.swap(true, Ordering::Relaxed) {
        return;
    }
    let runtime = env::var("XDG_RUNTIME_DIR").unwrap_or("/tmp".into());
    let instance = env::var("HYPRLAND_INSTANCE_SIGNATURE").unwrap_or_default();
    if let Ok(socket) = UnixStream::connect(format!("{runtime}/hypr/{instance}/.socket2.sock")) {
        thread::spawn(move || {
            for line in BufReader::new(socket).split(b'\n').map_while(Result::ok) {
                if line.starts_with(b"configreloaded") {
                    hyprland_rules();
                }
            }
        });
    }
}

const KWIN_SCRIPT: &str = r#"
function shield(w) {
    if (String(w.resourceClass).toLowerCase() !== "luely" && String(w.resourceName).toLowerCase() !== "luely") return;
    w.excludeFromCapture = true;
    w.keepAbove = true;
    w.onAllDesktops = true;
    w.skipTaskbar = true;
    w.skipSwitcher = true;
    const area = workspace.clientArea(KWin.PlacementArea, w);
    w.frameGeometry = { x: area.x + (area.width - w.width) / 2, y: area.y + 48, width: w.width, height: w.height };
}
workspace.windowAdded.connect(shield);
workspace.windowList().forEach(shield);
"#;

fn kwin_call<B, R>(path: &str, interface: &str, method: &str, body: &B) -> zbus::Result<R>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
    R: serde::de::DeserializeOwned + zbus::zvariant::Type,
{
    let bus = zbus::blocking::Connection::session()?;
    bus.call_method(Some("org.kde.KWin"), path, Some(interface), method, body)?.body().deserialize()
}

fn kwin_unload() -> zbus::Result<bool> {
    kwin_call("/Scripting", "org.kde.kwin.Scripting", "unloadScript", &("luely",))
}

fn kwin_script() -> Result<(), String> {
    let load = || -> zbus::Result<String> {
        let _ = kwin_unload();
        let file = env::temp_dir().join(format!("luely-{}.js", crate::companion::token()));
        fs::write(&file, KWIN_SCRIPT)?;
        let loaded: zbus::Result<i32> = kwin_call(
            "/Scripting",
            "org.kde.kwin.Scripting",
            "loadScript",
            &(file.to_string_lossy().as_ref(), "luely"),
        );
        let started =
            loaded.and_then(|id| kwin_call::<_, ()>(&format!("/Scripting/Script{id}"), "org.kde.kwin.Script", "run", &()));
        let _ = fs::remove_file(&file);
        started?;
        kwin_call("/KWin", "org.kde.KWin", "supportInformation", &())
    };
    let info = load().map_err(|e| format!("KWin scripting is not reachable: {e}"))?;
    let version = info.split("KWin version: ").nth(1).unwrap_or_default();
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    if (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (6, 6) {
        Ok(())
    } else {
        Err("KWin is older than 6.6, which introduced window exclusion.".into())
    }
}

const NIRI_RULE: &str = r#"// Written by `luely setup-niri`.
window-rule {
    match app-id="^luely$"
    open-floating true
    default-floating-position x=0 y=48 relative-to="top"
    block-out-from "screen-capture"
}
"#;
const NIRI_INCLUDE: &str = "include \"luely.kdl\"";

fn niri_config() -> PathBuf {
    env::var_os("NIRI_CONFIG").map_or_else(|| config_home().join("niri/config.kdl"), PathBuf::from)
}

/// niri has no runtime window rules, so we can only see whether the config carries ours.
fn niri_rule_present() -> bool {
    let config = niri_config();
    let reads = |path: PathBuf, needle: &str| fs::read_to_string(path).is_ok_and(|t| t.contains(needle));
    reads(config.with_file_name("luely.kdl"), "block-out-from") && reads(config, NIRI_INCLUDE)
}

/// Append one include line; restore the original if niri rejects the result.
pub fn setup_niri() -> Result<(), String> {
    let config = niri_config();
    let path = config.to_string_lossy().into_owned();
    setup_niri_at(&config, || run("niri", &["validate", "-c", &path]).is_some())
}

fn setup_niri_at(config: &std::path::Path, valid: impl Fn() -> bool) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", config.display());
    let original = fs::read_to_string(config).map_err(err)?;
    fs::write(config.with_file_name("luely.kdl"), NIRI_RULE).map_err(err)?;
    if !original.contains(NIRI_INCLUDE) {
        fs::copy(config, config.with_extension("kdl.before-luely")).map_err(err)?;
        fs::write(config, format!("{}\n\n{NIRI_INCLUDE}\n", original.trim_end())).map_err(err)?;
    }
    if !valid() {
        fs::write(config, original).map_err(err)?;
        return Err(format!(
            "niri rejected the config (includes need niri 25.11+), so it was restored. Paste this into {} yourself:\n\n{NIRI_RULE}",
            config.display()
        ));
    }
    Ok(())
}

fn is_screencast(object: &Value) -> bool {
    let props = &object["info"]["props"];
    matches!(props["media.class"].as_str(), Some("Video/Source" | "Stream/Output/Video"))
        && !matches!(props["device.api"].as_str(), Some("v4l2" | "libcamera"))
        && props["device.id"].is_null() // else a camera
}

/// Whether a screencast stream exists in PipeWire; None when we cannot tell.
pub fn capture_running() -> Option<bool> {
    let objects: Vec<Value> = serde_json::from_str(&run("pw-dump", &["-N"])?).ok()?;
    Some(objects.iter().any(is_screencast))
}

/// Reports the moment a screencast stream appears or goes away; None if we lose sight of PipeWire.
pub struct CaptureWatch(Option<Child>);

impl CaptureWatch {
    pub fn start(on_change: impl Fn(Option<bool>) + Send + 'static) -> Self {
        let child = Command::new("pw-dump").args(["-N", "-m"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
        let Ok(mut child) = child else {
            on_change(None);
            return Self(None);
        };
        let lines = BufReader::new(child.stdout.take().expect("piped")).lines().map_while(Result::ok);
        thread::spawn(move || {
            let mut last = None;
            for running in capture_updates(lines) {
                if last != Some(running) {
                    last = Some(running);
                    on_change(last);
                }
            }
            on_change(None);
        });
        Self(Some(child))
    }
}

impl Drop for CaptureWatch {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `pw-dump -m` prints one JSON array per change; a removed object comes back with `info: null`.
fn capture_updates(lines: impl Iterator<Item = String>) -> impl Iterator<Item = bool> {
    let (mut chunk, mut casts) = (String::new(), HashSet::new());
    lines.filter_map(move |line| {
        chunk.push_str(&line);
        chunk.push('\n');
        if line.trim_end() != "]" {
            return None;
        }
        let objects: Vec<Value> = serde_json::from_str(&chunk).ok()?;
        chunk.clear();
        for object in &objects {
            let id = object["id"].as_i64();
            if is_screencast(object) { casts.insert(id) } else { casts.remove(&id) };
        }
        Some(!casts.is_empty())
    })
}

/// Four colours in one row; no wallpaper has this sequence at this size by accident.
pub const MARKER: [[u8; 3]; 4] = [[255, 0, 212], [0, 255, 98], [255, 230, 0], [0, 72, 255]];

/// Look for MARKER, painted as four adjacent blocks of at least 24 px.
pub fn marker_visible(image: &RgbImage) -> bool {
    let near = |x: u32, y: u32, colour: [u8; 3]| {
        image.get_pixel(x, y).0.iter().zip(colour).all(|(a, b)| a.abs_diff(b) <= 40)
    };
    (0..image.height()).step_by(6).any(|y| {
        let mut found = 0;
        for x in (0..image.width()).step_by(6) {
            if near(x, y, MARKER[found]) {
                found += 1;
                if found == MARKER.len() {
                    return true;
                }
            } else if found > 0 && !near(x, y, MARKER[found - 1]) {
                found = usize::from(near(x, y, MARKER[0]));
            }
        }
        false
    })
}


#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use serde_json::json;

    fn painted(blocks: &[[u8; 3]]) -> bool {
        marker_visible(&RgbImage::from_fn(400, 120, |x, y| {
            let inside = (40..70).contains(&y) && x >= 50;
            Rgb(inside.then(|| blocks.get((x as usize - 50) / 60)).flatten().copied().unwrap_or([30; 3]))
        }))
    }

    #[test]
    fn marker_counts_only_when_whole_and_in_order() {
        let mut reversed = MARKER;
        reversed.reverse();
        assert!(painted(&MARKER));
        assert!(!painted(&[]) && !painted(&MARKER[..3]) && !painted(&reversed));
    }

    #[test]
    fn watch_follows_streams_and_ignores_cameras() {
        let cast = json!([{"id": 7, "info": {"props": {"media.class": "Video/Source"}}}]);
        let gnome = json!([{"id": 8, "info": {"props": {"media.class": "Stream/Output/Video"}}}]);
        let camera = json!([{"id": 9, "info": {"props": {"media.class": "Video/Source", "device.api": "v4l2"}}}]);
        let gone = |id| json!([{"id": id, "info": null}]);
        let text: String =
            [camera, cast, gone(7), gnome, gone(8)].iter().map(|v| serde_json::to_string_pretty(v).unwrap() + "\n").collect();
        let seen: Vec<bool> = capture_updates(text.lines().map(String::from)).collect();
        assert_eq!(seen, [false, true, false, true, false]);
    }

    #[test]
    fn niri_config_is_restored_when_rejected() {
        let dir = env::temp_dir().join(format!("luely-niri-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.kdl");
        fs::write(&config, "// mine\n").unwrap();
        assert!(setup_niri_at(&config, || false).is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), "// mine\n");
        for _ in 0..2 {
            setup_niri_at(&config, || true).unwrap();
        }
        assert_eq!(fs::read_to_string(&config).unwrap().matches("include").count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
