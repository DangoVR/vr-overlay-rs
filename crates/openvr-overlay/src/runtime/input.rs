use std::cell::Cell;
use std::ffi::{CStr, CString, c_char};
use std::mem::{offset_of, size_of};
use std::time::Duration;

use super::{Geometry, InputConfig, Ray, STANDING, Slot};
use crate::{Matrix, project};

const IPC_ERROR: i32 = 7;
const TRACKING_RESULT_RUNNING_OK: i32 = 200;

type GetHandle = unsafe extern "system" fn(*const c_char, *mut u64) -> i32;

// ValveSoftware/openvr v2.12.14, headers/openvr_capi.h: VR_IVRInput_FnTable (010).
#[repr(C)]
pub(super) struct InputTable {
    set_manifest: unsafe extern "system" fn(*const c_char) -> i32,
    action_set: GetHandle,
    action: GetHandle,
    source: GetHandle,
    update: unsafe extern "system" fn(*mut ActiveSet, u32, u32) -> i32,
    digital: unsafe extern "system" fn(u64, *mut Digital, u32, u64) -> i32,
    analog: unsafe extern "system" fn(u64, *mut Analog, u32, u64) -> i32,
    pose_relative_to_now:
        unsafe extern "system" fn(u64, i32, f32, *mut PoseAction, u32, u64) -> i32,
    _before_haptic: [Slot; 13],
    haptic: unsafe extern "system" fn(u64, f32, f32, f32, f32, u64) -> i32,
}

#[repr(C)]
#[derive(Default)]
struct ActiveSet {
    set: u64,
    device: u64,
    secondary: u64,
    padding: u32,
    priority: i32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct TrackedPose {
    transform: Matrix,
    velocity: [f32; 3],
    angular_velocity: [f32; 3],
    result: i32,
    valid: bool,
    connected: bool,
}

impl TrackedPose {
    pub(super) fn matrix(&self) -> Option<&Matrix> {
        (self.valid && self.connected).then_some(&self.transform)
    }

    pub(super) fn matrix_running_ok(&self) -> Option<&Matrix> {
        (self.valid && self.connected && self.result == TRACKING_RESULT_RUNNING_OK)
            .then_some(&self.transform)
    }
}

pub(super) fn dashboard_poses(
    indices: [u32; 2],
    sample: impl FnOnce(&mut [TrackedPose]),
) -> (Option<Matrix>, [Option<Matrix>; 2]) {
    let hands = indices.map(|idx| {
        (1..super::MAX_TRACKED_DEVICES as u32)
            .contains(&idx)
            .then_some(idx as usize)
    });
    let last = hands.into_iter().flatten().max().unwrap_or(0);
    let mut poses: [TrackedPose; super::MAX_TRACKED_DEVICES] =
        std::array::from_fn(|_| TrackedPose::default());
    sample(&mut poses[..=last]);
    let head = poses[0].matrix().copied();
    let hands = hands.map(|idx| poses[idx?].matrix_running_ok().copied());
    (head, hands)
}

#[derive(Clone, Copy)]
pub(super) struct Hand {
    pub tip: Matrix,
    pub down: bool,
    pub changed: bool,
    pub scroll: f32,
}

#[repr(C)]
#[derive(Default)]
struct PoseAction {
    active: bool,
    origin: u64,
    pose: TrackedPose,
}

#[repr(C)]
#[derive(Default)]
struct Digital {
    active: bool,
    origin: u64,
    down: bool,
    changed: bool,
    time: f32,
}

#[repr(C)]
#[derive(Default)]
struct Analog {
    active: bool,
    origin: u64,
    x: f32,
    y: f32,
    z: f32,
    dx: f32,
    dy: f32,
    dz: f32,
    time: f32,
}

const _: () = {
    assert!(offset_of!(InputTable, update) == 4 * size_of::<Slot>());
    assert!(offset_of!(InputTable, digital) == 5 * size_of::<Slot>());
    assert!(offset_of!(InputTable, analog) == 6 * size_of::<Slot>());
    assert!(offset_of!(InputTable, pose_relative_to_now) == 7 * size_of::<Slot>());
    assert!(offset_of!(InputTable, haptic) == 21 * size_of::<Slot>());
    assert!(offset_of!(Digital, changed) == 17 && offset_of!(Digital, time) == 20);
    assert!(size_of::<ActiveSet>() == 32 && size_of::<TrackedPose>() == 80);
    assert!(size_of::<PoseAction>() == 96 && offset_of!(PoseAction, pose) == 16);
    assert!(size_of::<Digital>() == 24 && offset_of!(Digital, down) == 16);
    assert!(size_of::<Analog>() == 48 && offset_of!(Analog, origin) == 8);
    assert!(offset_of!(Analog, x) == 16 && offset_of!(Analog, y) == 20);
    assert!(offset_of!(Analog, dy) == 32 && offset_of!(Analog, time) == 40);
};

pub(super) struct Input {
    api: *const InputTable,
    set: u64,
    aim: u64,
    click: u64,
    menu: Option<u64>,
    haptic: Option<u64>,
    scroll: Option<u64>,
    hands: [u64; 2],
    updated: Cell<bool>,
    menu_released: Cell<bool>,
}

impl Input {
    /// # Safety
    /// `api` must be a live IVRInput_010 table until this input is dropped.
    pub(super) unsafe fn connect(
        api: *const InputTable,
        config: InputConfig<'_>,
    ) -> Result<Self, String> {
        let manifest = config.manifest;
        let path =
            CString::new(manifest.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: The caller keeps the table alive for the session.
        let table = unsafe { &*api };
        // SteamVR's input service can still be starting when the overlay connects.
        for attempt in 0..3 {
            // SAFETY: OpenVR borrows this absolute UTF-8 path for the call.
            let error = unsafe { (table.set_manifest)(path.as_ptr()) };
            if error == 0 {
                break;
            }
            if error != IPC_ERROR || attempt == 2 {
                return Err(format!(
                    "SetActionManifestPath({}) failed (EVRInputError {error})",
                    manifest.display()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let handle = |get: GetHandle, name: &CStr| {
            let mut value = 0;
            // SAFETY: Each lookup takes a NUL-terminated path and writes one handle.
            let error = unsafe { get(name.as_ptr(), &mut value) };
            if error != 0 || value == 0 {
                return Err(format!(
                    "OpenVR handle {name:?} unavailable (EVRInputError {error})"
                ));
            }
            Ok(value)
        };
        Ok(Self {
            api,
            set: handle(table.action_set, config.set)?,
            aim: handle(table.action, config.aim)?,
            click: handle(table.action, config.click)?,
            menu: config.menu.and_then(|name| handle(table.action, name).ok()),
            haptic: config
                .haptic
                .and_then(|name| handle(table.action, name).ok()),
            scroll: config
                .scroll
                .and_then(|name| handle(table.action, name).ok()),
            updated: Cell::new(false),
            menu_released: Cell::new(false),
            hands: [
                handle(table.source, c"/user/hand/left")?,
                handle(table.source, c"/user/hand/right")?,
            ],
        })
    }

    /// Refresh once per tick, even when no panel needs pointer samples.
    pub(super) fn menu_pressed(&self) -> bool {
        // Priority zero leaves the game's bindings active.
        let mut set = ActiveSet {
            set: self.set,
            ..Default::default()
        };
        // SAFETY: The overlay's session still owns this table.
        let api = unsafe { &*self.api };
        // SAFETY: The byte count and set count match the writable buffer.
        let updated = unsafe { (api.update)(&mut set, size_of::<ActiveSet>() as u32, 1) } == 0;
        self.updated.set(updated);

        let mut state = Digital::default();
        if updated && let Some(menu) = self.menu {
            // SAFETY: Zero accepts either hand. The output matches InputDigitalActionData_t.
            if unsafe { (api.digital)(menu, &mut state, size_of::<Digital>() as u32, 0) } != 0 {
                state.active = false;
            }
        }
        fresh_press(&self.menu_released, &state)
    }

    pub(super) fn pulse(&self, hand: usize, click: bool) {
        let (Some(action), Some(&source)) = (self.haptic, self.hands.get(hand)) else {
            return;
        };
        if !self.updated.get() {
            return;
        }
        let (duration, amplitude) = if click { (0.035, 0.55) } else { (0.012, 0.18) };
        // SAFETY: The nonzero source limits delivery to that hand's bound actuator.
        unsafe { ((*self.api).haptic)(action, 0.0, duration, 150.0, amplitude, source) };
    }

    pub(super) fn sample(&self) -> Option<[Option<Hand>; 2]> {
        if !self.updated.get() {
            return None;
        }
        // SAFETY: The overlay's session still owns this table.
        let api = unsafe { &*self.api };
        Some(self.hands.map(|hand| {
            let mut aim = PoseAction::default();
            let mut click = Digital::default();
            let mut scroll = Analog::default();
            // SAFETY: Buffers match the declared action types and use the same hand source.
            unsafe {
                if (api.pose_relative_to_now)(
                    self.aim,
                    STANDING,
                    0.0,
                    &mut aim,
                    size_of::<PoseAction>() as u32,
                    hand,
                ) != 0
                    || (api.digital)(self.click, &mut click, size_of::<Digital>() as u32, hand) != 0
                {
                    return None;
                }
                if let Some(action) = self.scroll
                    && (api.analog)(action, &mut scroll, size_of::<Analog>() as u32, hand) != 0
                {
                    scroll.active = false;
                }
            }
            Hand::from_actions(aim, click, scroll)
        }))
    }
}

fn fresh_press(released: &Cell<bool>, state: &Digital) -> bool {
    let was_released = released.replace(state.active && !state.down);
    was_released && state.active && state.down && state.changed
}

impl Hand {
    fn from_actions(aim: PoseAction, click: Digital, scroll: Analog) -> Option<Self> {
        if !aim.active || !click.active {
            return None;
        }
        let scroll = if scroll.active && scroll.y.is_finite() {
            scroll.y.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        Some(Self {
            tip: *aim.pose.matrix()?,
            down: click.down,
            changed: click.changed,
            scroll,
        })
    }

    pub(super) fn ray(&self, pose: &Matrix, panel: Geometry) -> Ray {
        Ray {
            point: project(pose, &self.tip, panel),
            down: self.down,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_uses_one_snapshot_and_rejects_invalid_hand_tracking() {
        let head = [[1.0; 4]; 3];
        let right = [[2.0; 4]; 3];
        let (hmd, hands) = dashboard_poses([4, 2], |poses| {
            for pose in poses.iter_mut() {
                pose.valid = true;
                pose.connected = true;
            }
            poses[0].transform = head;
            poses[2].transform = right;
            poses[2].result = TRACKING_RESULT_RUNNING_OK;
        });
        assert_eq!(hmd, Some(head));
        assert_eq!(hands, [None, Some(right)]);

        let (_, missing) = dashboard_poses([0, u32::MAX], |poses| {
            poses[0].valid = true;
            poses[0].connected = true;
            poses[0].result = TRACKING_RESULT_RUNNING_OK;
        });
        assert_eq!(missing, [None, None]);
    }

    #[test]
    fn menu_requires_a_fresh_press_after_startup_or_input_loss() {
        let released = Cell::new(false);
        let poll = |active, down, changed| {
            fresh_press(
                &released,
                &Digital {
                    active,
                    down,
                    changed,
                    ..Default::default()
                },
            )
        };
        assert!(!poll(true, true, true));
        assert!(!poll(true, false, true));
        assert!(poll(true, true, true));
        assert!(!poll(true, true, true));
        assert!(!poll(true, false, true));
        assert!(!poll(false, false, false));
        assert!(!poll(true, true, true));
        assert!(!poll(true, false, true));
        assert!(!poll(true, true, false));
        assert!(!poll(true, false, true));
        assert!(poll(true, true, true));
    }

    // Facing world -X with a translated tracking origin.
    const HEAD: Matrix = [
        [0.0, 0.0, 1.0, 2.0],
        [0.0, 1.0, 0.0, 1.6],
        [-1.0, 0.0, 0.0, 3.0],
    ];

    #[test]
    fn losing_the_click_binding_during_a_press_requires_a_new_press() {
        let mut pointer = crate::Pointer::default();
        let panel = Geometry {
            width: 1.0,
            height: 0.5,
            y: 0.0,
            z: -1.0,
        };
        let pose = panel.pose(&HEAD);
        let mut sample = |active, down| {
            let aim = PoseAction {
                active: true,
                pose: TrackedPose {
                    valid: true,
                    connected: true,
                    transform: HEAD,
                    ..Default::default()
                },
                ..Default::default()
            };
            let click = Digital {
                active,
                down,
                ..Default::default()
            };
            let ray = Hand::from_actions(aim, click, Analog::default())
                .map(|hand| hand.ray(&pose, panel));
            pointer.sample([None, ray], [400, 200], |_| Some((0, "start")))
        };
        assert_eq!(sample(true, false).0.hand, Some(1));
        assert!(sample(true, true).0.pressed);
        assert_eq!(sample(false, false), (crate::Cursor::default(), None));
        assert!(!sample(true, true).0.pressed);
        assert_eq!(sample(true, false).1, None);
        assert!(sample(true, true).0.pressed);
        assert_eq!(sample(true, false).1, Some(0));
    }

    #[test]
    fn a_miss_preserves_pressed_state_but_input_loss_never_reports_release() {
        let sample = |valid, active| {
            let mut aim = PoseAction {
                active: true,
                pose: TrackedPose {
                    valid,
                    connected: true,
                    transform: HEAD,
                    ..Default::default()
                },
                ..Default::default()
            };
            aim.pose.transform[1][3] = 1.9;
            let click = Digital {
                active,
                down: active,
                ..Default::default()
            };
            Hand::from_actions(aim, click, Analog::default())
        };
        let panel = Geometry {
            width: 1.0,
            height: 0.5,
            y: -0.25,
            z: -1.0,
        };
        let miss = sample(true, true).unwrap().ray(&panel.pose(&HEAD), panel);
        assert!(miss.down && miss.point.is_none());
        assert!(sample(true, false).is_none());
        assert!(sample(false, true).is_none());
    }

    #[test]
    fn tracked_pose_running_ok_rejects_out_of_range_while_matrix_allows_rotation_fallback() {
        let mut pose = TrackedPose {
            transform: HEAD,
            result: TRACKING_RESULT_RUNNING_OK,
            valid: true,
            connected: true,
            ..Default::default()
        };
        assert_eq!(pose.matrix(), Some(&HEAD));
        assert_eq!(pose.matrix_running_ok(), Some(&HEAD));

        // Running_OutOfRange = 201
        pose.result = 201;
        assert_eq!(pose.matrix(), Some(&HEAD));
        assert_eq!(pose.matrix_running_ok(), None);

        // Fallback_RotationOnly = 202 (dark bedroom 3DoF HMD)
        pose.result = 202;
        assert_eq!(pose.matrix(), Some(&HEAD));
        assert_eq!(pose.matrix_running_ok(), None);

        pose.result = TRACKING_RESULT_RUNNING_OK;
        pose.valid = false;
        assert_eq!(pose.matrix_running_ok(), None);
        pose.valid = true;
        pose.connected = false;
        assert_eq!(pose.matrix_running_ok(), None);
    }

    #[test]
    fn analog_scroll_clamps_active_values_and_ignores_inactive_or_non_finite() {
        let aim = PoseAction {
            active: true,
            pose: TrackedPose {
                valid: true,
                connected: true,
                transform: HEAD,
                ..Default::default()
            },
            ..Default::default()
        };
        let click = Digital {
            active: true,
            ..Default::default()
        };
        let active = |y| Analog {
            active: true,
            y,
            ..Default::default()
        };
        assert_eq!(
            Hand::from_actions(aim, click, Analog::default())
                .unwrap()
                .scroll,
            0.0
        );
        let aim = PoseAction {
            active: true,
            pose: TrackedPose {
                valid: true,
                connected: true,
                transform: HEAD,
                ..Default::default()
            },
            ..Default::default()
        };
        let click = Digital {
            active: true,
            ..Default::default()
        };
        assert_eq!(
            Hand::from_actions(aim, click, active(1.5)).unwrap().scroll,
            1.0
        );
        let aim = PoseAction {
            active: true,
            pose: TrackedPose {
                valid: true,
                connected: true,
                transform: HEAD,
                ..Default::default()
            },
            ..Default::default()
        };
        let click = Digital {
            active: true,
            ..Default::default()
        };
        assert_eq!(
            Hand::from_actions(aim, click, active(f32::NAN))
                .unwrap()
                .scroll,
            0.0
        );
    }
}
