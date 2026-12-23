# Changelog

## [v0.1.1](https://github.com/DangoVR/vr-overlay-rs/releases/tag/v0.1.1) (2026-12-23)

- `nsh-overlay` supports Native Shell 0.11.0, including polygon clips on windowless surfaces.

## [v0.1.0](https://github.com/DangoVR/vr-overlay-rs/releases/tag/v0.1.0) (2026-12-21)

Initial release for SteamVR on Windows and Linux.

- `openvr-overlay` creates floating panels and dashboard tabs, submits textures, and handles controller input. It can start an OpenVR session or attach to a host application's existing session.
- `nsh-overlay` renders a windowless Native Shell 0.10.1 interface and routes controller and keyboard input to it.
- `openvr-desktop-mirror` captures a window and forwards pointer events without moving the system cursor. It supports Windows Graphics Capture and, on X11, a cooperating parent application's window.
- `openvr-actions` polls digital actions in the background and configures applications to launch when SteamVR starts.

The [timer example](crates/nsh-overlay/examples/timer) demonstrates an interactive floating panel in SteamVR and can save a PNG preview without loading OpenVR.
