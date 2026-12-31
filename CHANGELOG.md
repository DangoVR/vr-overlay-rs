# Changelog

## [v0.2.2](https://github.com/DangoVR/vr-overlay-rs/releases/tag/v0.2.2) (2026-12-31)

- `nsh-overlay` supports Native Shell 0.12.0.

## [v0.2.1](https://github.com/DangoVR/vr-overlay-rs/releases/tag/v0.2.1) (2026-12-28)

- `nsh-overlay` supports Native Shell 0.11.1.

## [v0.2.0](https://github.com/DangoVR/vr-overlay-rs/releases/tag/v0.2.0) (2026-12-24)

- `openvr-overlay`: upgrade D3D11 texture upload, mirror conversion, and OpenVR texture retention to 4-slot / 3-in-flight rings to eliminate compositor double-buffer races; tighten `dashboard_overlay_visible()` during dashboard close; add `dashboard_floating_visible()`, `dashboard_floating_rays()`, optional analog `scroll` action on `InputConfig`, `IntersectionParams::from_pose()`, and `IntersectionResult::top_left_uv()`.
- `nsh-overlay`: upgrade Windows Direct2D `Compositor` to a 4-slot output ring; add `Surface::wait_for_gpu_frame()` so host-driven GPU scene changes wait briefly instead of flashing a stale GPU texture; keep the GPU compositor warm instead of calling `suspend()` when `submit_if` rejects a stale revision; route closed-dashboard floating rays automatically in `Surface::present()`.
- `openvr-desktop-mirror`: ignore transient empty WGC frames and mid-animation DWM client bounds mismatches while the target window remains visible.

## [v0.1.1](https://github.com/DangoVR/vr-overlay-rs/releases/tag/v0.1.1) (2026-12-23)

- `nsh-overlay` supports Native Shell 0.11.0, including polygon clips on windowless surfaces.

## [v0.1.0](https://github.com/DangoVR/vr-overlay-rs/releases/tag/v0.1.0) (2026-12-21)

Initial release for SteamVR on Windows and Linux.

- `openvr-overlay` creates floating panels and dashboard tabs, submits textures, and handles controller input. It can start an OpenVR session or attach to a host application's existing session.
- `nsh-overlay` renders a windowless Native Shell 0.10.1 interface and routes controller and keyboard input to it.
- `openvr-desktop-mirror` captures a window and forwards pointer events without moving the system cursor. It supports Windows Graphics Capture and, on X11, a cooperating parent application's window.
- `openvr-actions` polls digital actions in the background and configures applications to launch when SteamVR starts.

The [timer example](crates/nsh-overlay/examples/timer) demonstrates an interactive floating panel in SteamVR and can save a PNG preview without loading OpenVR.
