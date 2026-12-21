//! Mirror a local parent window using XComposite, XDamage and XRes 1.2.
//! Pointer events require a cooperating client; they never move the system cursor.

use x11rb::{
    NONE,
    connection::Connection,
    protocol::{
        Event,
        composite::{ConnectionExt as _, Redirect},
        damage::{ConnectionExt as _, ReportLevel},
        res::{ClientIdMask, ClientIdSpec, ConnectionExt as _},
        xproto::{
            AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeWindowAttributesAux,
            ClientMessageEvent, ConnectionExt as _, ENTER_NOTIFY_EVENT, EventMask,
            GetGeometryReply, ImageFormat, ImageOrder, LEAVE_NOTIFY_EVENT, MOTION_NOTIFY_EVENT,
            MapState, VisualClass,
        },
    },
    rust_connection::RustConnection,
};

/// Opaque, tightly packed RGBA8 pixels borrowed from the capture buffer.
pub struct Frame<'a> {
    /// Client width and height in pixels, excluding the X11 border.
    pub size: [u32; 2],
    /// Rows run from top to bottom.
    pub rgba: &'a [u8],
}

type XResult<T> = Result<T, Box<dyn std::error::Error>>;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        UTF8_STRING,
    }
}

/// A capture connection to a single window owned by the parent process.
pub struct Window {
    conn: RustConnection,
    atoms: Atoms,
    pid: u32,
    title: Box<str>,
    xid: u32,
    pointer_atom: u32,
    damage: u32,
    pixmap: u32,
    size: [u32; 2],
    border: u16,
    rgb: [usize; 3],
    image: Vec<u8>,
    hovering: bool,
    down: bool,
    scroll: f32,
}

impl Window {
    /// Find a visible window with this exact UTF-8 `_NET_WM_NAME` on `DISPLAY`.
    ///
    /// `pid` must be the caller's parent, the `_NET_WM_PID` and the XRes owner.
    /// The parent must already have interned `pointer_atom` for [`Self::pointer`].
    pub fn open(pid: u32, title: &str, pointer_atom: &str) -> Result<Self, String> {
        let status = std::fs::read_to_string("/proc/self/status").map_err(|e| e.to_string())?;
        let parent = status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:")?.trim().parse::<u32>().ok());
        if pid == 0 || parent != Some(pid) {
            return Err("The desktop process is not the overlay's parent".into());
        }
        Self::connect(pid, title, pointer_atom).map_err(|e| e.to_string())
    }

    fn connect(pid: u32, title: &str, pointer_atom: &str) -> XResult<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen];
        let atoms = Atoms::new(&conn)?.reply()?;
        let pointer_atom = conn
            .intern_atom(true, pointer_atom.as_bytes())?
            .reply()?
            .atom;
        if pointer_atom == NONE {
            return Err("The desktop has no X11 pointer bridge".into());
        }
        conn.composite_query_version(0, 4)?.reply()?;
        conn.damage_query_version(1, 1)?.reply()?;
        conn.res_query_version(1, 2)?.reply()?;
        let clients = conn
            .get_property(
                false,
                screen.root,
                atoms._NET_CLIENT_LIST,
                AtomEnum::WINDOW,
                0,
                u32::MAX,
            )?
            .reply()?;
        let candidates = match clients.value32() {
            Some(ids) => ids.collect(),
            None => conn.query_tree(screen.root)?.reply()?.children,
        };
        let xid = candidates
            .into_iter()
            .find(|&id| Self::matches(&conn, atoms, id, pid, title).unwrap_or(false))
            .ok_or("No matching X11 client window")?;
        conn.change_window_attributes(
            xid,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )?
        .check()?;
        let attrs = conn.get_window_attributes(xid)?.reply()?;
        let visual = screen
            .allowed_depths
            .iter()
            .find_map(|depth| depth.visuals.iter().find(|v| v.visual_id == attrs.visual))
            .ok_or("Unknown X11 visual")?;
        let depth = conn.get_geometry(xid)?.reply()?.depth;
        if visual.class != VisualClass::TRUE_COLOR
            || !conn
                .setup()
                .pixmap_formats
                .iter()
                .any(|f| f.depth == depth && f.bits_per_pixel == 32)
        {
            return Err("Unsupported X11 pixel format".into());
        }
        let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
        if masks
            .iter()
            .any(|&mask| !matches!(mask, 0xff | 0xff00 | 0xff0000 | 0xff000000))
        {
            return Err("Unsupported X11 channel masks".into());
        }
        let rgb = masks.map(|mask| {
            let byte = mask.trailing_zeros() as usize / 8;
            if conn.setup().image_byte_order == ImageOrder::LSB_FIRST {
                byte
            } else {
                3 - byte
            }
        });
        let damage = conn.generate_id()?;
        let pixmap = conn.generate_id()?;
        let window = Self {
            conn,
            atoms,
            pid,
            title: title.into(),
            xid,
            pointer_atom,
            damage,
            pixmap,
            rgb,
            size: [0, 0],
            border: 0,
            image: Vec::new(),
            hovering: false,
            down: false,
            scroll: 0.0,
        };
        window.visible()?;
        // This connection owns the redirection, damage object and named pixmap.
        window
            .conn
            .composite_redirect_window(xid, Redirect::AUTOMATIC)?
            .check()?;
        window
            .conn
            .damage_create(damage, xid, ReportLevel::NON_EMPTY)?
            .check()?;
        Ok(window)
    }

    fn matches(
        conn: &RustConnection,
        atoms: Atoms,
        xid: u32,
        pid: u32,
        title: &str,
    ) -> XResult<bool> {
        let property =
            conn.get_property(false, xid, atoms._NET_WM_PID, AtomEnum::CARDINAL, 0, 1)?;
        if property.reply()?.value32().and_then(|mut ids| ids.next()) != Some(pid) {
            return Ok(false);
        }
        // _NET_WM_PID is client-supplied. Check the X server's resource owner too.
        let owner = conn.res_query_client_ids(&[ClientIdSpec {
            client: xid,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        }])?;
        let name = conn.get_property(
            false,
            xid,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            0,
            u32::try_from(title.len().div_ceil(4))?,
        )?;
        if !owner.reply()?.ids.iter().any(|id| id.value == [pid]) {
            return Ok(false);
        }
        let name = name.reply()?;
        Ok(name.format == 8 && name.bytes_after == 0 && name.value == title.as_bytes())
    }

    fn visible(&self) -> XResult<GetGeometryReply> {
        let attrs = self.conn.get_window_attributes(self.xid)?;
        let geometry = self.conn.get_geometry(self.xid)?;
        let state = self.conn.get_property(
            false,
            self.xid,
            self.atoms._NET_WM_STATE,
            AtomEnum::ATOM,
            0,
            64,
        )?;
        if !self.matches_target()?
            || attrs.reply()?.map_state != MapState::VIEWABLE
            || state
                .reply()?
                .value32()
                .is_some_and(|mut s| s.any(|a| a == self.atoms._NET_WM_STATE_HIDDEN))
        {
            return Err("The target window is no longer visible".into());
        }
        Ok(geometry.reply()?)
    }

    fn matches_target(&self) -> XResult<bool> {
        Self::matches(&self.conn, self.atoms, self.xid, self.pid, &self.title)
    }

    /// Return the first frame and subsequent redraws or resizes, or `None` if
    /// unchanged. An unmapped window or a change of identity ends capture.
    pub fn frame(&mut self) -> Result<Option<Frame<'_>>, String> {
        self.capture().map_err(|e| e.to_string())
    }

    fn capture(&mut self) -> XResult<Option<Frame<'_>>> {
        let geometry = self.visible()?;
        let mut dirty = false;
        let mut resized = false;
        while let Some(event) = self.conn.poll_for_event()? {
            match event {
                Event::UnmapNotify(_) | Event::DestroyNotify(_) => {
                    return Err("Window closed".into());
                }
                Event::ConfigureNotify(e) => {
                    resized |= [u32::from(e.width), u32::from(e.height)] != self.size
                        || e.border_width != self.border;
                }
                Event::DamageNotify(_) => dirty = true,
                _ => {}
            }
        }
        let size = [u32::from(geometry.width), u32::from(geometry.height)];
        if resized || size != self.size || geometry.border_width != self.border {
            if !self.image.is_empty() {
                self.conn.free_pixmap(self.pixmap)?.check()?;
            }
            self.conn
                .composite_name_window_pixmap(self.xid, self.pixmap)?
                .check()?;
            self.size = size;
            self.border = geometry.border_width;
        } else if !dirty {
            return Ok(None);
        }
        let offset = i16::try_from(self.border)?;
        self.conn
            .damage_subtract(self.damage, NONE, NONE)?
            .check()?;
        // Keep the 32-byte X11 reply header to convert the ZPixmap in place.
        self.image = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.pixmap,
                offset,
                offset,
                geometry.width,
                geometry.height,
                u32::MAX,
            )?
            .raw_reply()?;
        let pixels = self.image.get_mut(32..).ok_or("Missing X11 image data")?;
        if pixels.len() != usize::from(geometry.width) * usize::from(geometry.height) * 4 {
            return Err("Unexpected X11 image stride".into());
        }
        let [r, g, b] = self.rgb;
        for p in pixels.as_chunks_mut::<4>().0 {
            *p = [p[r], p[g], p[b], 255];
        }
        Ok(Some(Frame { size, rgba: pixels }))
    }

    /// Send a normalized top-left-origin position, primary button state and
    /// vertical scroll delta. `None` releases the button and leaves the window.
    ///
    /// Each 32-bit `ClientMessage` carries five words: core X11 event code,
    /// button (1 primary, 4 up, 5 down, otherwise 0), signed client x and y
    /// in pixels, and the primary button state before the event (0 or 1).
    /// Leaving uses (-1, -1). Fractional wheel steps accumulate until leave.
    pub fn pointer(
        &mut self,
        point: Option<[f32; 2]>,
        down: bool,
        scroll: f32,
    ) -> Result<(), String> {
        self.dispatch(point, down, scroll)
            .map_err(|e| e.to_string())
    }

    fn dispatch(&mut self, point: Option<[f32; 2]>, down: bool, scroll: f32) -> XResult<()> {
        let Some([x, y]) = point else {
            if self.hovering && self.matches_target()? {
                if self.down {
                    self.send(BUTTON_RELEASE_EVENT, 1, [-1, -1])?;
                    self.down = false;
                }
                self.send(LEAVE_NOTIFY_EVENT, 0, [-1, -1])?;
            }
            self.hovering = false;
            self.scroll = 0.0;
            return Ok(());
        };
        let geometry = self.visible()?;
        let coord =
            |v: f32, extent: u16| (v * f32::from(extent)).clamp(0.0, f32::from(extent - 1)) as i32;
        let at = [coord(x, geometry.width), coord(y, geometry.height)];
        if !self.hovering {
            self.send(ENTER_NOTIFY_EVENT, 0, at)?;
            self.hovering = true;
        }
        self.send(MOTION_NOTIFY_EVENT, 0, at)?;
        if self.down != down {
            let kind = if down {
                BUTTON_PRESS_EVENT
            } else {
                BUTTON_RELEASE_EVENT
            };
            self.send(kind, 1, at)?;
            self.down = down;
        }
        if !scroll.is_finite() {
            return Err("Invalid dashboard scroll delta".into());
        }
        self.scroll += scroll.clamp(-32.0, 32.0);
        while self.scroll.abs() >= 1.0 {
            let button = if self.scroll > 0.0 { 4 } else { 5 };
            self.send(BUTTON_PRESS_EVENT, button, at)?;
            self.send(BUTTON_RELEASE_EVENT, button, at)?;
            self.scroll -= self.scroll.signum();
        }
        Ok(())
    }

    fn send(&self, kind: u8, button: u32, [x, y]: [i32; 2]) -> XResult<()> {
        // GTK4 requires XI2, which doesn't fit a core SendEvent. The parent
        // translates these five words locally, without moving the X pointer.
        let event = ClientMessageEvent::new(
            32,
            self.xid,
            self.pointer_atom,
            [
                u32::from(kind),
                button,
                x as u32,
                y as u32,
                u32::from(self.down),
            ],
        );
        self.conn
            .send_event(false, self.xid, EventMask::NO_EVENT, event)?
            .check()?;
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.dispatch(None, false, 0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{
        protocol::xproto::{ConfigureWindowAux, CreateWindowAux, PropMode, WindowClass},
        wrapper::ConnectionExt as _,
    };

    #[test]
    #[ignore = "requires an isolated 24-bit Xvfb with Composite, Damage and XRes"]
    fn x11_client_pixels_input_resize_and_unmap() -> XResult<()> {
        let (conn, screen) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen];
        let atoms = Atoms::new(&conn)?.reply()?;
        let pid = std::process::id();
        let xid = conn.generate_id()?;
        let title = "Mirror test client";
        let name = format!("_MIRROR_TEST_POINTER_{pid}");
        let pointer = conn.intern_atom(false, name.as_bytes())?.reply()?.atom;
        conn.create_window(
            screen.root_depth,
            xid,
            screen.root,
            0,
            0,
            60,
            40,
            1,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().background_pixel(0x123456),
        )?
        .check()?;
        conn.change_property8(
            PropMode::REPLACE,
            xid,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            title.as_bytes(),
        )?
        .check()?;
        conn.change_property32(
            PropMode::REPLACE,
            xid,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL,
            &[pid + 1],
        )?
        .check()?;
        conn.map_window(xid)?.check()?;
        assert!(!Window::matches(&conn, atoms, xid, pid + 1, title)?);
        conn.change_property32(
            PropMode::REPLACE,
            xid,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL,
            &[pid],
        )?
        .check()?;
        assert!(!Window::matches(&conn, atoms, xid, pid, "Mirror test ")?);
        assert!(Window::open(pid, title, &name).is_err());
        let mut window = Window::connect(pid, title, &name)?;
        conn.clear_area(false, xid, 0, 0, 0, 0)?.check()?;
        let frame = window.capture()?.unwrap();
        assert_eq!(frame.size, [60, 40]);
        assert!(
            frame
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [0x12, 0x34, 0x56, 255])
        );
        assert!(window.capture()?.is_none());

        window.dispatch(Some([0.5, 1.0]), true, 0.75)?;
        window.dispatch(Some([0.5, 1.0]), true, 0.25)?;
        window.dispatch(None, false, 0.0)?;
        let mut events = Vec::new();
        while let Some(event) = conn.poll_for_event()? {
            if let Event::ClientMessage(message) = event {
                assert_eq!((message.window, message.type_), (xid, pointer));
                events.push(message.data.as_data32());
            }
        }
        assert_eq!(
            events,
            [
                [7, 0, 30, 39, 0],
                [6, 0, 30, 39, 0],
                [4, 1, 30, 39, 0],
                [6, 0, 30, 39, 1],
                [4, 4, 30, 39, 1],
                [5, 4, 30, 39, 1],
                [5, 1, u32::MAX, u32::MAX, 1],
                [8, 0, u32::MAX, u32::MAX, 0],
            ]
        );
        conn.configure_window(xid, &ConfigureWindowAux::new().width(90))?
            .check()?;
        assert_eq!(window.capture()?.unwrap().size, [90, 40]);
        conn.unmap_window(xid)?.check()?;
        assert!(window.capture().is_err());
        assert!(window.dispatch(Some([0.0, 0.0]), true, 0.0).is_err());
        Ok(())
    }
}
