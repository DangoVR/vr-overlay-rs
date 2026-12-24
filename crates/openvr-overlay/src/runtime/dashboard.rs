use std::ffi::{CStr, CString};
use std::mem::{offset_of, size_of};

use super::{DashboardConfig, Event, IS_PREMULTIPLIED, OverlayTable, Ray, Submitted, check};

#[repr(C)]
pub(super) struct Applications {
    add_manifest: unsafe extern "system" fn(*const std::ffi::c_char, bool) -> i32,
    _before_identify: [super::Slot; 10],
    identify: unsafe extern "system" fn(u32, *const std::ffi::c_char) -> i32,
}

impl Applications {
    pub(super) fn identify(&self, config: &DashboardConfig<'_>) -> Result<(), String> {
        let path = CString::new(config.manifest.to_string_lossy().as_bytes())
            .map_err(|e| e.to_string())?;
        // SAFETY: SteamVR borrows each C string only for this call. Registration ends with the session.
        unsafe {
            let error = (self.add_manifest)(path.as_ptr(), true);
            if error != 0 {
                return Err(format!("OpenVR AddApplicationManifest failed ({error})"));
            }
            let error = (self.identify)(std::process::id(), config.key.as_ptr());
            if error != 0 {
                return Err(format!("OpenVR IdentifyApplication failed ({error})"));
            }
        }
        Ok(())
    }
}

const INPUT_MOUSE: i32 = 1;
const SEND_DISCRETE_SCROLL: i32 = 1 << 6;
const LEFT_BUTTON: u32 = 1;
const MOUSE_MOVE: u32 = 300;
const MOUSE_DOWN: u32 = 301;
const MOUSE_UP: u32 = 302;
const FOCUS_LEAVE: u32 = 304;
const SCROLL_DISCRETE: u32 = 305;
const OVERLAY_HIDDEN: u32 = 501;
const DASHBOARD_DEACTIVATED: u32 = 503;
const PRIMARY_DEVICE_CHANGED: u32 = 525;
const KEYBOARD_CLOSED: u32 = 1200;
const KEYBOARD_CHAR_INPUT: u32 = 1201;
const KEYBOARD_DONE: u32 = 1202;

// OpenVR preserves four-byte packing for Linux events and eight-byte alignment on Windows.
#[repr(C)]
#[cfg_attr(windows, repr(align(8)))]
#[derive(Default)]
pub(super) struct EventData {
    x: f32,
    y: f32,
    button: u32,
    cursor_index: u32,
    _reserved: [u32; 8],
}

const _: () = {
    assert!(size_of::<EventData>() == 48);
    assert!(offset_of!(EventData, y) == 4);
    assert!(offset_of!(EventData, button) == 8);
    assert!(offset_of!(EventData, cursor_index) == 12);
};

pub(super) struct Dashboard {
    pub(super) main: u64,
    thumbnail: u64,
    pub(super) submitted: Submitted,
    scale: [f32; 2],
    mouse: Mouse,
}

impl Dashboard {
    pub(super) fn create(
        api: &OverlayTable,
        config: DashboardConfig<'_>,
        pixels: [u32; 2],
    ) -> Result<Self, String> {
        let icon = config.icon;
        let path = CString::new(icon.to_string_lossy().as_bytes())
            .map_err(|error| format!("dashboard icon path: {error}"))?;
        let mut main = 0;
        let mut thumbnail = 0;
        // SAFETY: OpenVR borrows both strings and writes two distinct handles.
        check("CreateDashboardOverlay", unsafe {
            (api.create_dashboard)(
                config.key.as_ptr(),
                config.name.as_ptr(),
                &mut main,
                &mut thumbnail,
            )
        })?;
        let tab = Self {
            main,
            thumbnail,
            submitted: Submitted::default(),
            scale: pixels.map(|side| side as f32),
            mouse: Mouse::default(),
        };
        if let Err(error) = tab.configure(api) {
            tab.destroy(api);
            return Err(error);
        }
        // SAFETY: The path is NUL-terminated and the thumbnail belongs to this session.
        if let Err(error) = check("SetOverlayFromFile", unsafe {
            (api.set_from_file)(thumbnail, path.as_ptr())
        }) {
            eprintln!("OpenVR dashboard icon {}: {error}", icon.display());
        }
        Ok(tab)
    }

    fn configure(&self, api: &OverlayTable) -> Result<(), String> {
        // SAFETY: The main handle is live and HmdVector2_t contains two floats.
        unsafe {
            check("SetOverlayWidthInMeters", (api.set_width)(self.main, 2.8))?;
            check(
                "SetOverlayFlag",
                (api.set_flag)(self.main, IS_PREMULTIPLIED, true),
            )?;
            check(
                "SetOverlayFlag",
                (api.set_flag)(self.main, SEND_DISCRETE_SCROLL, true),
            )?;
            check(
                "SetOverlayInputMethod",
                (api.set_input)(self.main, INPUT_MOUSE),
            )?;
            check(
                "SetOverlayMouseScale",
                (api.set_mouse_scale)(self.main, &self.scale),
            )
        }
    }

    pub(super) fn destroy(&self, api: &OverlayTable) {
        // SAFETY: The handles and any submitted texture outlive these calls.
        unsafe {
            (api.destroy)(self.thumbnail);
            (api.destroy)(self.main);
        }
    }

    pub(super) fn input(&mut self, api: &OverlayTable, open: bool) -> (Option<Ray>, f32) {
        let events = std::iter::from_fn(|| {
            let mut event = Event::default();
            // SAFETY: The event buffer matches the native VREvent_t size and alignment.
            let ready = unsafe {
                (api.poll_overlay_event)(self.main, &mut event, size_of::<Event>() as u32)
            };
            ready.then_some(event)
        });
        self.mouse.input(open, self.scale, events)
    }
}

#[derive(Default)]
pub(super) struct Keyboard {
    id: u64,
    open: bool,
}

impl Keyboard {
    pub(super) fn show(
        &mut self,
        api: &OverlayTable,
        handle: u64,
        description: &CStr,
        password: bool,
    ) -> Result<(), String> {
        const MINIMAL: u32 = 1;
        const MODAL: u32 = 2;
        const SHOW_ARROW_KEYS: u32 = 4;
        self.id = self.id.wrapping_add(1);
        // Minimal mode forwards Return to NSH, which decides between submit and newline.
        let multiline = !password;
        // SAFETY: SteamVR borrows both strings and associates events with this live overlay.
        check("ShowKeyboardForOverlay", unsafe {
            (api.show_keyboard_for_overlay)(
                handle,
                i32::from(password),
                i32::from(multiline),
                MINIMAL | MODAL | SHOW_ARROW_KEYS,
                description.as_ptr(),
                16384,
                c"".as_ptr(),
                self.id,
            )
        })?;
        self.open = true;
        Ok(())
    }

    pub(super) fn hide(&mut self, api: &OverlayTable) {
        if std::mem::take(&mut self.open) {
            // SAFETY: Only close a keyboard opened by this live overlay.
            unsafe { (api.hide_keyboard)() };
        }
    }

    pub(super) fn input(&mut self, event: &Event, mut send: impl FnMut(Option<&str>)) {
        if !self.open
            || !matches!(
                event.kind,
                KEYBOARD_CHAR_INPUT | KEYBOARD_DONE | KEYBOARD_CLOSED
            )
        {
            return;
        }
        // SAFETY: VREvent_Keyboard_t starts with eight UTF-8 bytes and a native u64.
        // EventData has no padding in that range, even on four-byte-aligned Linux.
        let [text, id] = unsafe { *std::ptr::from_ref(&event.data).cast::<[[u8; 8]; 2]>() };
        if u64::from_ne_bytes(id) != self.id {
            return;
        }
        if event.kind == KEYBOARD_CHAR_INPUT {
            let len = text.iter().position(|&b| b == 0).unwrap_or(text.len());
            if let Ok(key) = std::str::from_utf8(&text[..len])
                && !key.is_empty()
            {
                send(Some(key));
            }
        } else {
            self.open = false;
            send(None);
        }
    }
}

#[derive(Default)]
pub(super) struct Mouse {
    state: MouseState,
}

#[derive(Default)]
enum MouseState {
    #[default]
    Away,
    Hover([f32; 2]),
    PendingPress([f32; 2]),
    Pressed([f32; 2]),
}

impl Mouse {
    pub(super) fn poll(
        &mut self,
        api: &OverlayTable,
        handle: u64,
        open: bool,
        scale: [f32; 2],
        inspect: impl FnMut(&Event),
    ) -> (Option<Ray>, f32) {
        let events = std::iter::from_fn(|| {
            let mut event = Event::default();
            // SAFETY: The event buffer matches the native VREvent_t size and alignment.
            let ready =
                unsafe { (api.poll_overlay_event)(handle, &mut event, size_of::<Event>() as u32) };
            ready.then_some(event)
        });
        self.input(open, scale, events.inspect(inspect))
    }

    pub(super) fn input(
        &mut self,
        open: bool,
        scale: [f32; 2],
        events: impl Iterator<Item = Event>,
    ) -> (Option<Ray>, f32) {
        let mut scroll = 0.0;
        let ray = self.sample(
            open,
            scale,
            events.inspect(|event| {
                if event.kind == SCROLL_DISCRETE {
                    // VREvent_Scroll_t::ydelta shares mouse.y's offset in VREvent_Data_t.
                    scroll += event.data.y;
                }
            }),
        );
        (ray, if ray.is_some() { scroll } else { 0.0 })
    }

    fn sample(
        &mut self,
        open: bool,
        scale: [f32; 2],
        events: impl Iterator<Item = Event>,
    ) -> Option<Ray> {
        if !open {
            self.state = MouseState::Away;
            events.for_each(drop);
            return None;
        }
        // Pointer requires a released sample before a new controller can press.
        let fresh = matches!(self.state, MouseState::Away);
        if let MouseState::PendingPress(point) = self.state {
            self.state = MouseState::Pressed(point);
        } else {
            // Leave later edges in OpenVR's queue so a fast down/up spans two samples.
            for event in events {
                let mouse = event.data;
                let point = || [mouse.x / scale[0], (scale[1] - mouse.y) / scale[1]];
                match event.kind {
                    FOCUS_LEAVE
                    | OVERLAY_HIDDEN
                    | DASHBOARD_DEACTIVATED
                    | PRIMARY_DEVICE_CHANGED => {
                        self.state = MouseState::Away;
                        return None;
                    }
                    SCROLL_DISCRETE => break,
                    MOUSE_MOVE => {
                        self.state = if matches!(self.state, MouseState::Pressed(_)) {
                            MouseState::Pressed(point())
                        } else {
                            MouseState::Hover(point())
                        };
                    }
                    MOUSE_DOWN if mouse.button == LEFT_BUTTON => {
                        self.state = if fresh {
                            MouseState::PendingPress(point())
                        } else {
                            MouseState::Pressed(point())
                        };
                        break;
                    }
                    MOUSE_UP
                        if mouse.button == LEFT_BUTTON
                            && matches!(self.state, MouseState::Pressed(_)) =>
                    {
                        self.state = MouseState::Hover(point());
                        break;
                    }
                    _ => {}
                }
            }
        }
        let (point, down) = match self.state {
            MouseState::Away => return None,
            MouseState::Hover(point) | MouseState::PendingPress(point) => (point, false),
            MouseState::Pressed(point) => (point, true),
        };
        Some(Ray {
            point: Some(point),
            down,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALE: [f32; 2] = [800.0, 600.0];

    fn event(kind: u32) -> Event {
        Event {
            kind,
            data: EventData {
                x: SCALE[0] * 0.25,
                y: SCALE[1] * 0.75,
                button: LEFT_BUTTON,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn keyboard_ignores_previous_sessions_and_finishes_once() {
        let mut keyboard = Keyboard { id: 7, open: true };
        let mut input = event(KEYBOARD_CHAR_INPUT);
        input.data.x = f32::from_ne_bytes(*b"\xe7\x8c\xab\0");
        input.data.button = 6;
        input.data.cursor_index = 0;
        let mut keys = Vec::new();
        let mut send = |key: Option<&str>| keys.push(key.map(str::to_owned));
        keyboard.input(&input, &mut send);
        input.data.button = 7;
        keyboard.input(&input, &mut send);
        input.kind = KEYBOARD_DONE;
        keyboard.input(&input, &mut send);
        input.kind = KEYBOARD_CLOSED;
        keyboard.input(&input, &mut send);
        input.kind = KEYBOARD_CHAR_INPUT;
        keyboard.input(&input, &mut send);
        assert_eq!(keys, [Some("猫".to_owned()), None]);
    }

    #[test]
    fn maps_pixels_to_top_left_and_retains_hover() {
        let mut mouse = Mouse::default();
        let mut events = [event(MOUSE_MOVE)].into_iter();
        for _ in 0..2 {
            let ray = mouse.sample(true, SCALE, &mut events).unwrap();
            assert_eq!(ray.point, Some([0.25, 0.25]));
            assert!(!ray.down);
        }
    }

    #[test]
    fn wheel_uses_the_hover_at_the_event_and_does_not_repeat() {
        let mut mouse = Mouse::default();
        let mut wheel = event(SCROLL_DISCRETE);
        wheel.data.y = -1.0;
        let mut events = [event(MOUSE_MOVE), wheel, event(FOCUS_LEAVE)].into_iter();
        let (ray, scroll) = mouse.input(true, SCALE, &mut events);
        assert_eq!(ray.unwrap().point, Some([0.25, 0.25]));
        assert_eq!(scroll, -1.0);
        let (ray, scroll) = mouse.input(true, SCALE, &mut events);
        assert!(ray.is_none());
        assert_eq!(scroll, 0.0);
    }

    #[test]
    fn first_click_between_polls_has_one_press_and_one_release() {
        let mut mouse = Mouse::default();
        let mut events = [event(MOUSE_MOVE), event(MOUSE_DOWN), event(MOUSE_UP)].into_iter();
        for down in [false, true, false, false] {
            assert_eq!(mouse.sample(true, SCALE, &mut events).unwrap().down, down);
        }
    }

    #[test]
    fn losing_focus_cancels_before_any_release_or_new_hover() {
        let mut mouse = Mouse::default();
        let mut events = [
            event(MOUSE_DOWN),
            event(FOCUS_LEAVE),
            event(MOUSE_UP),
            event(MOUSE_MOVE),
        ]
        .into_iter();
        assert!(!mouse.sample(true, SCALE, &mut events).unwrap().down);
        assert!(mouse.sample(true, SCALE, &mut events).unwrap().down);
        assert!(mouse.sample(true, SCALE, &mut events).is_none());
        assert!(!mouse.sample(true, SCALE, &mut events).unwrap().down);
    }

    #[test]
    fn closing_tab_discards_pending_press_and_queued_events() {
        let mut mouse = Mouse::default();
        let mut events = [event(MOUSE_DOWN), event(MOUSE_UP), event(MOUSE_MOVE)].into_iter();
        assert!(!mouse.sample(true, SCALE, &mut events).unwrap().down);
        assert!(mouse.sample(false, SCALE, &mut events).is_none());
        assert!(mouse.sample(true, SCALE, &mut events).is_none());
    }
}
