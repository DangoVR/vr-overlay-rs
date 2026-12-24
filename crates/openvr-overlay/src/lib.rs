//! OpenVR floating panels and dashboard tabs for Windows and Linux.
//! Package `openvr_api.dll` or `libopenvr_api.so` beside the executable. Use `Overlay`
//! for a standalone panel or `MultiOverlayHost` for several surfaces in one session.
//! Drop the host and all its surfaces before reconnecting.
//!
//! A texture needs no input bindings. For interactive panels, call `poll_input`
//! before `pointers`, then pass the rays to [`Pointer::sample`] with a pixel hit test.
//!
//! ```no_run
//! # #[cfg(any(windows, target_os = "linux"))]
//! # fn open() -> Result<openvr_overlay::Overlay, String> {
//! use openvr_overlay::{Config, Geometry, Overlay};
//!
//! let config = Config {
//!     key: c"org.example.clock", name: c"Clock", pixels: [800, 400],
//!     dashboard: None, input: None,
//! };
//! let panel = Geometry { width: 0.8, height: 0.4, y: -0.2, z: -1.5 };
//! Overlay::connect(config, panel, false)
//! # }
//! ```

use std::ffi::CStr;
use std::path::Path;

mod pointer;
pub use pointer::{Cursor, Pointer};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ray {
    pub point: Option<[f32; 2]>,
    pub down: bool,
}

/// Controller raycast sample against a floated dashboard overlay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatingRay {
    pub ray: Ray,
    pub distance: f32,
    pub scroll: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hit {
    Control,
    Drag,
    Empty,
}

/// Dimensions and head-relative offsets in meters. Forward is negative Z.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub width: f32,
    pub height: f32,
    pub y: f32,
    pub z: f32,
}

pub struct Config<'a> {
    pub key: &'a CStr,
    pub name: &'a CStr,
    pub pixels: [u32; 2],
    pub dashboard: Option<DashboardConfig<'a>>,
    pub input: Option<InputConfig<'a>>,
}

pub struct DashboardConfig<'a> {
    pub key: &'a CStr,
    pub name: &'a CStr,
    pub manifest: &'a Path,
    pub icon: &'a Path,
}

pub struct InputConfig<'a> {
    pub manifest: &'a Path,
    pub set: &'a CStr,
    pub aim: &'a CStr,
    pub click: &'a CStr,
    pub menu: Option<&'a CStr>,
    pub haptic: Option<&'a CStr>,
    pub scroll: Option<&'a CStr>,
}

impl<'a> InputConfig<'a> {
    #[must_use]
    pub const fn new(manifest: &'a Path, set: &'a CStr, aim: &'a CStr, click: &'a CStr) -> Self {
        Self {
            manifest,
            set,
            aim,
            click,
            menu: None,
            haptic: None,
            scroll: None,
        }
    }

    #[must_use]
    pub const fn with_menu(mut self, menu: &'a CStr) -> Self {
        self.menu = Some(menu);
        self
    }

    #[must_use]
    pub const fn with_haptic(mut self, haptic: &'a CStr) -> Self {
        self.haptic = Some(haptic);
        self
    }

    #[must_use]
    pub const fn with_scroll(mut self, scroll: &'a CStr) -> Self {
        self.scroll = Some(scroll);
        self
    }
}

/// Row-major 3x4 OpenVR transform matrix (`HmdMatrix34_t`).
pub type HmdMatrix34 = [[f32; 4]; 3];

/// OpenVR seated tracking universe (`TrackingUniverseSeated`).
pub const TRACKING_UNIVERSE_SEATED: i32 = 0;
/// OpenVR standing tracking universe (`TrackingUniverseStanding`).
pub const TRACKING_UNIVERSE_STANDING: i32 = 1;
/// OpenVR overlay flag for premultiplied alpha textures (`VROverlayFlags_IsPremultiplied`).
pub const OVERLAY_FLAG_IS_PREMULTIPLIED: i32 = 1 << 21;
/// OpenVR overlay flag for discrete wheel scroll events (`VROverlayFlags_SendVRDiscreteScrollEvents`).
pub const OVERLAY_FLAG_SEND_DISCRETE_SCROLL: i32 = 1 << 6;
/// OpenVR overlay input method: none (`VROverlayInputMethod_None`).
pub const OVERLAY_INPUT_METHOD_NONE: i32 = 0;
/// OpenVR overlay input method: mouse (`VROverlayInputMethod_Mouse`).
pub const OVERLAY_INPUT_METHOD_MOUSE: i32 = 1;

/// OpenVR tracked controller hand role (`ETrackedControllerRole`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum ControllerRole {
    Left = 1,
    Right = 2,
}

/// Parameters for `IVROverlay::ComputeOverlayIntersection` (`VROverlayIntersectionParams_t`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IntersectionParams {
    pub source: [f32; 3],
    pub direction: [f32; 3],
    pub origin: i32,
}

impl Default for IntersectionParams {
    fn default() -> Self {
        Self {
            source: [0.0; 3],
            direction: [0.0, 0.0, -1.0],
            origin: TRACKING_UNIVERSE_STANDING,
        }
    }
}

impl IntersectionParams {
    /// Build a standing-space ray pointing along the controller pose's `-Z` axis.
    #[must_use]
    pub fn from_pose(pose: &HmdMatrix34) -> Self {
        Self {
            source: [pose[0][3], pose[1][3], pose[2][3]],
            direction: [-pose[0][2], -pose[1][2], -pose[2][2]],
            origin: TRACKING_UNIVERSE_STANDING,
        }
    }
}

/// Output of `IVROverlay::ComputeOverlayIntersection` (`VROverlayIntersectionResults_t`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IntersectionResult {
    pub point: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
    pub distance: f32,
}

impl IntersectionResult {
    /// Convert OpenVR's bottom-left overlay UVs to validated top-left normalized coordinates.
    #[must_use]
    pub fn top_left_uv(&self) -> Option<[f32; 2]> {
        if !self.distance.is_finite() || self.distance <= 0.0 {
            return None;
        }
        let u = self.uv[0];
        let v = 1.0 - self.uv[1];
        ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some([u, v])
    }
}

type Matrix = HmdMatrix34;

impl Geometry {
    fn validate(&self) -> Result<(), &'static str> {
        if self.width.is_finite()
            && self.width > 0.0
            && self.height.is_finite()
            && self.height > 0.0
            && self.y.is_finite()
            && self.z.is_finite()
        {
            Ok(())
        } else {
            Err("invalid OpenVR overlay geometry")
        }
    }

    /// Returns normalized coordinates measured from the top left.
    pub fn project(&self, head: &Matrix, tip: &Matrix) -> Option<[f32; 2]> {
        self.validate().ok()?;
        project(&self.pose(head), tip, *self)
    }

    fn pose(self, head: &Matrix) -> Matrix {
        head.map(|[x, y, z, t]| [x, y, z, t + y * self.y + z * self.z])
    }
}

fn project(pose: &Matrix, tip: &Matrix, panel: Geometry) -> Option<[f32; 2]> {
    // Project onto the panel's basis columns. The controller points down -Z.
    let local = |axis: usize| {
        let mut origin = 0.0;
        let mut direction = 0.0;
        for (h, t) in pose.iter().zip(tip) {
            origin += h[axis] * (t[3] - h[3]);
            direction -= h[axis] * t[2];
        }
        (origin, direction)
    };
    let (z, dz) = local(2);
    if dz >= 0.0 || z <= 0.0 {
        return None;
    }
    let distance = -z / dz;
    let (x, dx) = local(0);
    let (y, dy) = local(1);
    let u = 0.5 + (x + distance * dx) / panel.width;
    let v = 0.5 - (y + distance * dy) / panel.height;
    ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some([u, v])
}

#[cfg(any(windows, target_os = "linux"))]
pub use runtime::{Application, ClientGuard, MultiOverlayHost, Overlay, OverlaySurfaceHandle};

#[cfg(windows)]
pub use runtime::{D3d11Mirror, D3d11Uploader, create_d3d11_device};

#[cfg(any(windows, target_os = "linux"))]
mod runtime;

#[cfg(test)]
mod tests {
    use super::*;

    const PANEL: Geometry = Geometry {
        width: 1.5,
        height: 1.0,
        y: -0.2,
        z: -1.0,
    };

    #[test]
    fn projection_includes_edges_but_excludes_misses_and_invalid_geometry() {
        let head = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ];
        let mut tip = head;
        tip[1][3] = PANEL.y;
        for side in [-1.0, 1.0] {
            tip[0][3] = side * PANEL.width * 0.5;
            assert_eq!(PANEL.project(&head, &tip), Some([0.5 + side * 0.5, 0.5]));
            tip[0][3] += side * 0.001;
            assert!(PANEL.project(&head, &tip).is_none());
        }
        tip[0][3] = 0.0;
        tip[2][3] = PANEL.z;
        assert!(PANEL.project(&head, &tip).is_none());
        for width in [0.0, -1.0, f32::INFINITY, f32::NAN] {
            let panel = Geometry { width, ..PANEL };
            assert!(panel.project(&head, &head).is_none());
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn rejects_empty_and_overflowing_images_before_loading_openvr() {
        for pixels in [[0, 1], [1, 0], [65536, 65536], [32768, 32768]] {
            let config = Config {
                key: c"test",
                name: c"test",
                pixels,
                dashboard: None,
                input: None,
            };
            let result = Overlay::connect(config, PANEL, false);
            assert!(matches!(result, Err(error) if error.contains("texture")));
        }
    }

    #[test]
    fn intersection_helpers_convert_pose_and_top_left_uv() {
        let pose = [
            [0.0, 0.0, 1.0, 2.0],
            [0.0, 1.0, 0.0, 1.6],
            [-1.0, 0.0, 0.0, 3.0],
        ];
        let params = IntersectionParams::from_pose(&pose);
        assert_eq!(params.source, [2.0, 1.6, 3.0]);
        assert_eq!(params.direction, [-1.0, 0.0, 0.0]);
        assert_eq!(params.origin, TRACKING_UNIVERSE_STANDING);

        let hit = IntersectionResult {
            uv: [0.25, 0.75],
            distance: 1.2,
            ..Default::default()
        };
        assert_eq!(hit.top_left_uv(), Some([0.25, 0.25]));
        assert_eq!(
            IntersectionResult {
                distance: 0.0,
                ..hit
            }
            .top_left_uv(),
            None
        );
        assert_eq!(
            IntersectionResult {
                uv: [1.1, 0.5],
                ..hit
            }
            .top_left_uv(),
            None
        );
    }

    #[test]
    fn input_config_builders_populate_optional_actions() {
        let cfg = InputConfig::new(
            Path::new("actions.json"),
            c"/actions/main",
            c"/actions/main/in/aim",
            c"/actions/main/in/click",
        )
        .with_menu(c"/actions/main/in/menu")
        .with_haptic(c"/actions/main/out/haptic")
        .with_scroll(c"/actions/main/in/scroll");
        assert_eq!(cfg.menu, Some(c"/actions/main/in/menu"));
        assert_eq!(cfg.haptic, Some(c"/actions/main/out/haptic"));
        assert_eq!(cfg.scroll, Some(c"/actions/main/in/scroll"));
    }
}
