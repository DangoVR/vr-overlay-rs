# Maintaining vr-overlay-rs

## Where changes belong

- `openvr-overlay` owns the OpenVR client guard, floating panels, dashboard tabs, controller rays, and texture submission. Poll input before reading rays. `Pointer::sample()` converts normalized top-left coordinates to pixels for hit testing. It captures the hand, slot, and action together so a replacement action cannot inherit a press.
- `openvr-actions` handles background digital actions and application auto-launch. Keep `ActionSession` on the input thread. Use the overlay input API for interactive panels.
- `openvr-desktop-mirror` captures windows and forwards input without moving the system cursor. On Windows, keep the WinRT apartment alive across capture restarts and copy the client region before releasing the frame. X11 capture requires a cooperating parent process that registers the pointer atom and handles forwarded events.
- `nsh-overlay` renders windowless NSH surfaces. Drive `Surface` on its creating thread. Preserve premultiplied RGBA8 on the CPU path. Keep the readback fallback when Windows texture sharing fails, a GPU view is clipped, or multiple GPU views are present.

## OpenVR ownership and ABI

`ActionSession`, `Overlay`, and `MultiOverlayHost` share one exclusive `ClientGuard`, even when attaching. `Overlay::connect()` expects the OpenVR client library next to the executable. Use one `MultiOverlayHost` for multiple surfaces and drop all surface handles and the host before reconnecting.

`MultiOverlayHost::attach()` requires a live external session and never initializes or shuts down OpenVR. The external owner must keep OpenVR initialized until both the host and its last surface handle have been dropped.

Pair each successful owned initialization with one shutdown, including on interface lookup failure. Keep the library loaded through shutdown. When changing a function table, verify the exact interface version, slot order, calling convention, and struct layout against the matching OpenVR headers. Document pointer validity and lifetimes at each `unsafe` call.

## Checks

Run all commands from the workspace root. `rust-toolchain.toml` selects stable Rust with `rustfmt` and Clippy. To test a single crate, replace `--workspace` in the test command with `-p <crate>`.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

[CI](.github/workflows/checks.yml) also runs these checks on Linux and Windows with NSH CLI 0.11.0 on `PATH`. Install `fonts-noto-cjk` on Ubuntu for regional shaping coverage. The font test skips missing families.

```sh
nsh check crates/nsh-overlay/examples/timer
nsh test crates/nsh-overlay/examples/timer
cargo test --locked -p nsh-overlay --lib --test timer -- --ignored --skip shared_frames
```

Linux CI also installs `xvfb` and `xauth` and runs the X11 capture test on an isolated 24-bit display with Composite, Damage, and XRes 1.2:

```sh
xvfb-run -a cargo test --locked -p openvr-desktop-mirror -- --ignored
```

### Local checks outside CI

- With a working `wgpu` adapter, `cargo test --locked -p nsh-overlay --test gpu -- --ignored` checks composition across suspend and resume.
- On Windows with DX12 and DX11.4 on the same adapter, `cargo test --locked -p nsh-overlay --lib shared_frames -- --ignored` checks texture sharing without CPU mapping.

For live controller or texture changes, use the [timer example](README.md#show-the-same-panel-in-steamvr) with SteamVR. The automated checks do not exercise headset interaction.

## Releases

Keep NSH dependency pins, `NSH_VERSION` in CI, and the timer instructions in sync. For a release, update `workspace.package.version`, internal path dependency versions, `Cargo.lock`, the Git tag in `README.md`, and the dated [changelog](CHANGELOG.md) entry together. Update crate docs and examples when public behavior changes.
