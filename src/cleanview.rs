//! X11 only: a live copy of the desktop with Luely left out, in a window you can share.
//!
//! X11 gives any client the finished screen, so nothing can be hidden from a full-screen capture. This does
//! the next best thing: the Composite extension keeps each window's pixels separately, and Render draws all
//! of them except ours into one window. All copying stays inside the X server.
use std::collections::HashMap;
use std::error::Error;
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::render::{Color, ConnectionExt as _, CreatePictureAux, PictOp, Picture, Pictformat};
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

type Res<T> = Result<T, Box<dyn Error>>;

struct CleanView {
    conn: RustConnection,
    root: Window,
    window: Window,
    size: (u16, u16),
    formats: HashMap<Visualid, Pictformat>,
    root_format: Pictformat,
    back: Picture,
    front: Picture,
    wallpaper: Atom,
    delete: Atom,
}

fn atom(conn: &RustConnection, name: &str) -> Res<Atom> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

fn window_manager(conn: &RustConnection, root: Window) -> Res<Vec<u8>> {
    let check = conn.get_property(false, root, atom(conn, "_NET_SUPPORTING_WM_CHECK")?, AtomEnum::ANY, 0, 1)?.reply()?;
    let Some(owner) = check.value32().and_then(|mut v| v.next()) else { return Ok(vec![]) };
    Ok(conn.get_property(false, owner, atom(conn, "_NET_WM_NAME")?, AtomEnum::ANY, 0, 64)?.reply()?.value)
}

impl CleanView {
    fn new(managed: bool) -> Res<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let screen = conn.setup().roots[screen].clone();
        let (root, w, h) = (screen.root, screen.width_in_pixels, screen.height_in_pixels);
        conn.composite_query_version(0, 4)?.reply()?;
        conn.render_query_version(0, 11)?.reply()?;
        // Automatic: coexists with a running compositor.
        conn.composite_redirect_subwindows(root, Redirect::AUTOMATIC)?;
        let formats: HashMap<_, _> = conn
            .render_query_pict_formats()?
            .reply()?
            .screens
            .iter()
            .flat_map(|s| &s.depths)
            .flat_map(|d| &d.visuals)
            .map(|v| (v.visual, v.format))
            .collect();
        let root_format = *formats.get(&screen.root_visual).ok_or("the X server has no Render format for its screen")?;

        // Unmanaged, the window sits below everything and no tiling layout resizes it. Browsers and Electron
        // apps still list it because it carries WM_STATE. Tools that only list managed windows (OBS) need
        // `managed`, and so does metacity, which draws unmanaged windows above everything.
        let managed = managed || window_manager(&conn, root)? == b"Metacity";
        let window = conn.generate_id()?;
        // One row short of the screen: xfwm4 and others put an unmanaged window that covers the whole
        // screen straight on the display, on top of everything.
        let aux = CreateWindowAux::new().override_redirect(u32::from(!managed)).background_pixel(screen.black_pixel);
        conn.create_window(0, window, root, 0, 0, w, h - 1, 0, WindowClass::INPUT_OUTPUT, 0, &aux)?;
        conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, b"Luely clean screen")?;
        conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_CLASS, AtomEnum::STRING, b"luely-clean\0luely-clean\0")?;
        if !managed {
            let state = atom(&conn, "WM_STATE")?;
            conn.change_property32(PropMode::REPLACE, window, state, state, &[1, 0])?; // NormalState
        }
        let delete = atom(&conn, "WM_DELETE_WINDOW")?;
        conn.change_property32(PropMode::REPLACE, window, atom(&conn, "WM_PROTOCOLS")?, AtomEnum::ATOM, &[delete])?;
        let below = ConfigureWindowAux::new().stack_mode(StackMode::BELOW);
        conn.configure_window(window, &below)?;
        conn.map_window(window)?;
        conn.configure_window(window, &below)?;

        // Draw off-screen first, so a viewer never sees a half-built frame.
        let (buffer, back, front) = (conn.generate_id()?, conn.generate_id()?, conn.generate_id()?);
        conn.create_pixmap(screen.root_depth, buffer, root, w, h)?;
        conn.render_create_picture(back, buffer, root_format, &CreatePictureAux::new())?;
        conn.render_create_picture(front, window, root_format, &CreatePictureAux::new())?.check()?;
        let wallpaper = atom(&conn, "_XROOTPMAP_ID")?;
        Ok(Self { conn, root, window, size: (w, h), formats, root_format, back, front, wallpaper, delete })
    }

    /// Window managers reparent, so the class may sit on a descendant of the top-level frame.
    fn is_luely(&self, window: Window, depth: u8) -> Res<bool> {
        if window == self.window {
            return Ok(true);
        }
        let class = self.conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, 64)?.reply()?.value;
        if class.split(|b| *b == 0).any(|name| name.eq_ignore_ascii_case(b"luely")) {
            return Ok(true);
        }
        if depth > 0 {
            for child in self.conn.query_tree(window)?.reply()?.children {
                if self.is_luely(child, depth - 1)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn draw_window(&self, window: Window) -> Res<()> {
        let attributes = self.conn.get_window_attributes(window)?;
        let geometry = self.conn.get_geometry(window)?;
        let (a, g) = (attributes.reply()?, geometry.reply()?);
        if a.map_state != MapState::VIEWABLE || a.class != WindowClass::INPUT_OUTPUT || self.is_luely(window, 3)? {
            return Ok(());
        }
        let format = *self.formats.get(&a.visual).ok_or("no format")?;
        let (pixmap, picture) = (self.conn.generate_id()?, self.conn.generate_id()?);
        self.conn.composite_name_window_pixmap(window, pixmap)?;
        self.conn.render_create_picture(picture, pixmap, format, &CreatePictureAux::new())?;
        let (w, h) = (g.width + 2 * g.border_width, g.height + 2 * g.border_width);
        self.conn.render_composite(PictOp::OVER, picture, x11rb::NONE, self.back, 0, 0, 0, 0, g.x, g.y, w, h)?;
        self.conn.render_free_picture(picture)?;
        self.conn.free_pixmap(pixmap)?;
        Ok(())
    }

    fn draw(&self) -> Res<()> {
        let (w, h) = self.size;
        let grey = Color { red: 0x2000, green: 0x2200, blue: 0x2500, alpha: 0xffff };
        let all = Rectangle { x: 0, y: 0, width: w, height: h };
        self.conn.render_fill_rectangles(PictOp::SRC, self.back, grey, &[all])?;
        let wallpaper = self.conn.get_property(false, self.root, self.wallpaper, AtomEnum::PIXMAP, 0, 1)?.reply()?;
        if let Some(pixmap) = wallpaper.value32().and_then(|mut v| v.next()) {
            let picture = self.conn.generate_id()?;
            self.conn.render_create_picture(picture, pixmap, self.root_format, &CreatePictureAux::new())?;
            self.conn.render_composite(PictOp::SRC, picture, x11rb::NONE, self.back, 0, 0, 0, 0, 0, 0, w, h)?;
            self.conn.render_free_picture(picture)?;
        }
        for window in self.conn.query_tree(self.root)?.reply()?.children {
            let _ = self.draw_window(window); // windows vanish between listing and drawing
        }
        self.conn.render_composite(PictOp::SRC, self.back, x11rb::NONE, self.front, 0, 0, 0, 0, 0, 0, w, h)?;
        self.conn.sync()?;
        Ok(())
    }

    fn closed(&self) -> Res<bool> {
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::ClientMessage(m) = event
                && m.window == self.window
                && m.data.as_data32()[0] == self.delete
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub fn run(managed: bool) -> Res<()> {
    let view = CleanView::new(managed)?;
    while !view.closed()? {
        let start = Instant::now();
        view.draw()?;
        thread::sleep(Duration::from_millis(66).saturating_sub(start.elapsed()));
    }
    Ok(())
}
