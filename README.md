# vr-overlay-rs

Rust libraries for SteamVR overlays on Windows and Linux. Submit your own textures, mirror a desktop window, or render a Native Shell (NSH) interface without opening a desktop window.

| Task | Crate |
| --- | --- |
| Display a floating panel or dashboard tab and handle controller rays | [`openvr-overlay`](crates/openvr-overlay/src/lib.rs) |
| Render an NSH interface to an overlay or a pixel buffer | [`nsh-overlay`](crates/nsh-overlay/src/lib.rs) |
| Capture a window and forward clicks and scrolling without moving the system cursor | [`openvr-desktop-mirror`](crates/openvr-desktop-mirror/src/lib.rs) |
| Handle digital actions in a background client or configure SteamVR auto-launch | [`openvr-actions`](crates/openvr-actions/src/lib.rs) |

## Add a crate

Run this in your Rust project, replacing `openvr-overlay` with the crate you need:

```sh
cargo add openvr-overlay --git https://github.com/DangoVR/vr-overlay-rs.git --tag v0.1.0
```

If you use more than one crate, keep them on the same Git tag so Cargo resolves a single copy of `openvr-overlay` and its OpenVR client guard.

Only `nsh-overlay` depends on NSH. It re-exports `nsh_overlay::engine` and `nsh_overlay::openvr` so you can use the matching APIs without adding separate dependencies.

## Try the timer without a headset

The [timer](crates/nsh-overlay/examples/timer/App.tsx) is a five-minute countdown with Start, Pause, Resume, and Reset controls. The [Rust host](crates/nsh-overlay/examples/panel.rs) can save its first frame as a PNG without loading OpenVR.

Use the [pinned Rust toolchain](rust-toolchain.toml) and put the [NSH CLI](https://nsh.dev/) 0.10.1 on `PATH`. Run these commands from the repository root:

```sh
nsh build crates/nsh-overlay/examples/timer --out target/timer
cargo run --locked -p nsh-overlay --example panel -- target/timer/bundle.js --preview target/timer.png
```

Open `target/timer.png` to see the 1200 × 640 panel at `05:00`. Replace `--preview` with `--light` for the light theme.

### Show the same panel in SteamVR

Run the preview commands above to build the bundle and the `panel` executable. Copy the client library for your architecture from the [OpenVR SDK](https://github.com/ValveSoftware/openvr/tree/v2.12.14/bin) next to `panel`, normally in `target/debug/examples/`. Use `openvr_api.dll` on Windows or `libopenvr_api.so` on Linux. Start SteamVR, then run:

```sh
cargo run --locked -p nsh-overlay --example panel -- target/timer/bundle.js --show
```

Point a controller at **Start** and select it. The button should change to **Pause** and the countdown should begin. The example loads its [action manifest and controller bindings](crates/nsh-overlay/examples/timer/input) from the checkout.

## Choose who owns OpenVR

- For one standalone panel, `Overlay::connect()` initializes OpenVR and requires the OpenVR client library next to your executable. Call `poll_input()` before reading pointer rays or presenting an interactive NSH surface.
- For multiple overlays, call `MultiOverlayHost::connect()` once and create surfaces on that host.
- If your application already owns a live OpenVR session, use `MultiOverlayHost::attach()` instead. It still acquires the exclusive client guard. Drop the host and every surface handle before the application shuts down OpenVR.
- For background input, `ActionSession` initializes its own client. It cannot run alongside `Overlay` or `MultiOverlayHost` in the same process. Call `service_requests()` and `poll_actions()` on its input thread. Use the overlay's own input bindings for panel interaction.

## Platform notes

**Window capture.** [Windows Graphics Capture](crates/openvr-desktop-mirror/src/windows.rs) requires a BGRA-capable D3D11 device. On [X11](crates/openvr-desktop-mirror/src/x11.rs), capture requires a cooperating parent process that owns the target window, registers the pointer atom, and handles forwarded events. The X server must support Composite, Damage, and XRes 1.2. There is no native Wayland capture backend.

**NSH surfaces.** Mount a plain root rather than a desktop `Window`. Drive `Surface` on the thread that created it. `render()` returns premultiplied RGBA8 when a frame changes. The renderer does not support scroll views, text inputs, web views, canvas, or shader layers.

## Reference

Build the local API documentation from the workspace root:

```sh
cargo doc --locked --workspace --no-deps
```

See the [maintenance guide](AGENTS.md) for platform checks and the [changelog](CHANGELOG.md) for releases.

## License

The crates are available under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Valve's OpenVR code and binaries carry a [separate license](LICENSE-OpenVR).
