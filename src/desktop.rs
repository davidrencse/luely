//! Which desktop are we on, and how do we take a screenshot there?
use image::RgbImage;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    X11,
    Hyprland,
    Niri,
    Sway,
    Kde,
    Gnome,
    Wayland,
}

impl Desktop {
    pub fn detect() -> Self {
        Self::from_env(|k| env::var(k).ok().filter(|v| !v.is_empty()))
    }

    fn from_env(var: impl Fn(&str) -> Option<String>) -> Self {
        if var("WAYLAND_DISPLAY").is_none() {
            return Self::X11;
        }
        for (key, desktop) in
            [("HYPRLAND_INSTANCE_SIGNATURE", Self::Hyprland), ("NIRI_SOCKET", Self::Niri), ("SWAYSOCK", Self::Sway)]
        {
            if var(key).is_some() {
                return desktop;
            }
        }
        let current = var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
        if current.contains("kde") {
            Self::Kde
        } else if current.contains("gnome") {
            Self::Gnome
        } else {
            Self::Wayland
        }
    }

    pub fn name(self) -> String {
        format!("{self:?}").to_lowercase()
    }

    /// Wayland has no always-on-top request. Where no compositor rule of ours provides it, go through
    /// XWayland, whose windows can ask for it and place themselves.
    pub fn prefers_xwayland(self) -> bool {
        matches!(self, Self::Gnome | Self::Wayland) && env::var_os("DISPLAY").is_some()
    }
}

static WAYLAND: OnceLock<std::ffi::OsString> = OnceLock::new();

/// Make the window system library pick X11. Helper programs still get the Wayland display.
pub fn use_xwayland() {
    if let Some(display) = env::var_os("WAYLAND_DISPLAY") {
        let _ = WAYLAND.set(display);
        // SAFETY: called once at startup. The only other thread is the control socket's, which waits for
        // connections and does not read the environment.
        unsafe { env::remove_var("WAYLAND_DISPLAY") };
    }
}

/// Standard output of a command that succeeded within the time limit.
pub fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    if let Some(display) = WAYLAND.get() {
        command.env("WAYLAND_DISPLAY", display);
    }
    let mut child = command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait().ok()? {
            Some(status) => return status.success().then(|| reader.join().ok())?,
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
}

pub fn has(program: &str) -> bool {
    env::var_os("PATH").is_some_and(|p| env::split_paths(&p).any(|d| d.join(program).is_file()))
}

fn focused_output(desktop: Desktop) -> Option<String> {
    let (program, args): (_, &[&str]) = match desktop {
        Desktop::Hyprland => ("hyprctl", &["monitors", "-j"]),
        Desktop::Sway => ("swaymsg", &["-t", "get_outputs"]),
        Desktop::Niri => ("niri", &["msg", "-j", "focused-output"]),
        _ => return None,
    };
    let reply: Value = serde_json::from_str(&run(program, args)?).ok()?;
    let output = match reply.as_array() {
        Some(all) => all.iter().find(|o| o["focused"] == true)?,
        None => &reply,
    };
    output["name"].as_str().map(String::from)
}

/// org.freedesktop.portal.Screenshot: works on GNOME, COSMIC and most others. It may ask the user.
fn portal_screenshot() -> Result<Vec<u8>, String> {
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as V};
    fn ask() -> zbus::Result<(u32, HashMap<String, OwnedValue>)> {
        let bus = zbus::blocking::Connection::session()?;
        let token = format!("luely{}", crate::companion::token());
        let sender = bus.unique_name().map(|n| n[1..].replace('.', "_")).unwrap_or_default();
        let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
        let name = "org.freedesktop.portal.Desktop";
        let request = zbus::blocking::Proxy::new(&bus, name, path, "org.freedesktop.portal.Request")?;
        let mut responses = request.receive_signal("Response")?;
        let options = HashMap::from([("handle_token", V::from(token.as_str())), ("interactive", V::from(false))]);
        let _: OwnedObjectPath = zbus::blocking::Proxy::new(
            &bus,
            name,
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Screenshot",
        )?
        .call("Screenshot", &("", options))?;
        responses.next().ok_or(zbus::Error::InvalidReply)?.body().deserialize()
    }
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || tx.send(ask()));
    let (code, results) =
        rx.recv_timeout(Duration::from_secs(60)).map_err(|_| "no reply")?.map_err(|e| e.to_string())?;
    if code != 0 {
        return Err("the request was declined".into());
    }
    let uri: String =
        results.get("uri").and_then(|v| v.downcast_ref::<String>().ok()).ok_or("the reply has no file")?;
    let path = percent_decode(uri.strip_prefix("file://").unwrap_or(&uri));
    let data = fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
    let _ = fs::remove_file(path); // the portal leaves a copy in ~/Pictures
    Ok(data)
}

pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| text.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(bytes[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The focused output, or every output if `whole`.
pub fn screenshot(desktop: Desktop, whole: bool) -> Result<RgbImage, String> {
    if desktop == Desktop::X11 {
        return x11_screenshot().map_err(|e| format!("Could not take a screenshot: {e}"));
    }
    let decode = |data: &[u8]| image::load_from_memory(data).map(|i| i.into_rgb8()).map_err(|e| e.to_string());
    let file = env::temp_dir().join(format!("luely-{}.png", crate::companion::token()));
    let path = file.to_string_lossy().into_owned();
    let grabbed = match desktop {
        Desktop::Kde => run("spectacle", &["-b", "-n", if whole { "-f" } else { "-m" }, "-o", &path]),
        Desktop::Gnome => None,
        _ => match (whole, focused_output(desktop)) {
            (false, Some(output)) => run("grim", &["-l", "1", "-o", &output, &path]),
            _ => run("grim", &["-l", "1", &path]),
        },
    };
    let data = grabbed.and_then(|_| fs::read(&file).ok());
    let _ = fs::remove_file(&file);
    if let Some(data) = data {
        return decode(&data);
    }
    let tool = match desktop {
        Desktop::Kde => "spectacle",
        Desktop::Gnome => "xdg-desktop-portal-gnome",
        _ => "grim",
    };
    portal_screenshot()
        .and_then(|d| decode(&d))
        .map_err(|e| format!("Could not take a screenshot ({e}). Installing {tool} usually fixes this."))
}

fn x11_screenshot() -> Result<RgbImage, Box<dyn std::error::Error>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
    let (conn, screen) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen];
    let (w, h) = (screen.width_in_pixels, screen.height_in_pixels);
    let image = conn.get_image(ImageFormat::Z_PIXMAP, screen.root, 0, 0, w, h, !0)?.reply()?;
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == image.visual)
        .ok_or("unknown visual")?;
    if image.data.len() < w as usize * h as usize * 4 {
        return Err("only 24-bit colour screens are supported".into());
    }
    let shifts = [visual.red_mask, visual.green_mask, visual.blue_mask].map(u32::trailing_zeros);
    let little = conn.setup().image_byte_order == x11rb::protocol::xproto::ImageOrder::LSB_FIRST;
    let pixels = image.data.chunks_exact(4).flat_map(|p| {
        let p = [p[0], p[1], p[2], p[3]];
        let v = if little { u32::from_le_bytes(p) } else { u32::from_be_bytes(p) };
        shifts.map(|s| (v >> s) as u8)
    });
    Ok(RgbImage::from_raw(w as u32, h as u32, pixels.collect()).ok_or("short image")?)
}

/// Scaled down and compressed for a vision model.
pub fn jpeg(image: RgbImage) -> Result<Vec<u8>, String> {
    let image = image::DynamicImage::from(image);
    let image = if image.width().max(image.height()) > 1600 {
        image.resize(1600, 1600, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let mut out = Vec::new();
    image
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85))
        .map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_desktops() {
        let detect = |vars: &[(&str, &str)]| {
            Desktop::from_env(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
        };
        let w = ("WAYLAND_DISPLAY", "wayland-1");
        assert_eq!(detect(&[("XDG_CURRENT_DESKTOP", "KDE")]), Desktop::X11);
        assert_eq!(detect(&[w, ("XDG_CURRENT_DESKTOP", "KDE")]), Desktop::Kde);
        assert_eq!(detect(&[w, ("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")]), Desktop::Gnome);
        assert_eq!(detect(&[w, ("XDG_CURRENT_DESKTOP", "COSMIC")]), Desktop::Wayland);
        assert_eq!(detect(&[w, ("HYPRLAND_INSTANCE_SIGNATURE", "x")]), Desktop::Hyprland);
    }

    #[test]
    fn decodes_portal_paths() {
        assert_eq!(percent_decode("/home/a%20b/%C3%A9%zz"), "/home/a b/é%zz");
    }
}
