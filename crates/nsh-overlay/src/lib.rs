//! Windowless NSH roots for SteamVR overlays and custom offscreen presenters.
//!
//! Drive [`Surface::render`] (or `Surface::present` with `openvr::Overlay`) from the
//! thread that created the surface: on input, at [`Surface::deadline`], and when that
//! thread is unparked.
//!
//! # Running the standalone timer example
//!
//! From the repository root with NSH CLI 0.11.0 on `PATH`:
//!
//! ```sh
//! nsh build crates/nsh-overlay/examples/timer --out target/timer
//! cargo run -p nsh-overlay --example panel -- target/timer/bundle.js --preview target/timer/dark.png
//! cargo run -p nsh-overlay --example panel -- target/timer/bundle.js --light target/timer/light.png
//! ```
//!
//! Place `openvr_api.dll` or `libopenvr_api.so` beside the `panel` example binary and pass
//! `--show` while SteamVR is running to test floating controller interaction.
//!
//! # Integrating into another host
//!
//! Use the [`engine`] and [`openvr`] re-exports from `nsh-overlay` so dependency versions match:
//!
//! - [`Surface::new`] accepts an [`engine::EngineConfig`] and physical pixel dimensions
//!   (registering `nsh_base::registry()` automatically when `ui_sets` is empty).
//! - Set `EngineConfig.environment.locale` before creating the surface; CJK default sans
//!   families follow the locale, and changing languages recreates the surface.
//! - Use [`Surface::set_image_loader`] for bundled images and [`Surface::register_font`]
//!   (or [`Surface::with_font_files`]) for packaged typefaces.
//! - For SteamVR, call `Overlay::poll_input` and `Surface::present` (`false` for floating,
//!   `true` for a dashboard tab) on the creating thread, or `Surface::submit_if` to reject
//!   stale host revisions after rendering. For non-OpenVR presenters, feed normalized rays
//!   to [`Surface::point`] and read premultiplied RGBA8 frames from [`Surface::render`].
//!   Map keyboard navigation to [`Surface::focus_next`] and [`Surface::activate`].
//! - While hidden, call `Overlay::hide_panel` or `Overlay::clear_dashboard` for the target
//!   and [`Surface::suspend`] to release rendering resources while retaining mounted JS state.
//!   `Overlay::hide` clears both targets.
//! - [`Surface::snapshot`] blocks until visible GPU views produce a readback frame.
//!   Scroll views, text inputs, web views, canvas, and shader layers are not supported.
//!
//! # Platform GPU paths & tests
//!
//! - **Windows:** A single rectangular `GpuView` shares its DX12 texture with Direct2D on
//!   SteamVR's D3D11 device (falling back to RGBA readback when sharing is unsupported or
//!   multiple/clipped GPU views are active). Verify with
//!   `cargo test --lib shared_frames -- --ignored`.
//! - **Linux:** Changed GPU frames read back into cached UI layers and upload premultiplied
//!   RGBA via `SetOverlayRaw`.
//! - **Integration tests (from `crates/nsh-overlay`):** `cargo test --test timer -- --ignored`
//!   and `cargo test --test gpu -- --ignored`.

mod composite;
mod input;
mod scene;
mod text;
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;

use std::collections::HashMap;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use nsh_core::{
    Bounds, EventKind, EventMask, EventPayload, MountBatch, MountItem, NodeId, Points, ROOT_ID,
    Size, animation::Animator, gpu::GpuSource,
};
use nsh_engine::{
    Clock, EngineConfig, EngineControl, Idiom, LocalEngine, MountSink, Os, gpu::GpuViews,
    shader::PixelFormat,
};
use tiny_skia::Pixmap;

use input::Input;
pub use nsh_engine as engine;
pub use openvr_overlay as openvr;
use scene::Scene;
use text::Fonts;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Target {
    id: NodeId,
    origin: [f32; 2],
    size: [f32; 2],
    events: EventMask,
    tracked: u16,
}

enum Update {
    Mount(MountBatch),
    Frame,
    Error(String),
}

struct Sink(mpsc::Sender<Update>);

impl MountSink for Sink {
    fn submit(&self, batch: MountBatch) {
        let _ = self.0.send(Update::Mount(batch));
    }

    fn request_frame(&self) {
        let _ = self.0.send(Update::Frame);
    }

    fn report_error(&self, message: &str) {
        let _ = self.0.send(Update::Error(message.to_owned()));
    }
}

fn logical([width, height]: [u32; 2], scale: f32) -> Result<Size<Points>, String> {
    if !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || !scale.is_finite()
        || scale <= 0.0
    {
        return Err("expected 1–4096 pixels per side and a positive pixel ratio".into());
    }
    Ok(Size::new(
        Points(width as f32 / scale),
        Points(height as f32 / scale),
    ))
}

fn gpu_views() -> GpuViews {
    let gpu = GpuViews::new(PixelFormat::Rgba);
    let thread = std::thread::current();
    gpu.on_ready(move || thread.unpark());
    gpu
}

#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GpuTransition {
    NeedDispatch(Instant),
    WaitingFrame(Instant),
}

#[cfg(any(windows, target_os = "linux"))]
impl GpuTransition {
    fn started_at(self) -> Instant {
        match self {
            Self::NeedDispatch(since) | Self::WaitingFrame(since) => since,
        }
    }

    fn advance(self, dispatched: bool, gpu_updated: bool, has_visible_gpu: bool) -> Option<Self> {
        if !has_visible_gpu {
            return None;
        }
        match self {
            Self::NeedDispatch(since) => Some(if dispatched {
                Self::WaitingFrame(since)
            } else {
                Self::NeedDispatch(since)
            }),
            Self::WaitingFrame(since) => (!gpu_updated).then_some(Self::WaitingFrame(since)),
        }
    }
}

/// One inline NSH root, its input focus and a reusable premultiplied RGBA8 frame.
pub struct Surface {
    engine: LocalEngine<Fonts>,
    control: EngineControl,
    updates: mpsc::Receiver<Update>,
    scene: Scene,
    input: Input,
    gpu: GpuViews,
    sources: HashMap<NodeId, GpuSource>,
    animator: Animator,
    clock: Clock,
    start: Instant,
    deadline: Option<Instant>,
    request_frame: bool,
    scale: f32,
    pixels: [u32; 2],
    canvas: Option<Pixmap>,
    layers: Option<(NodeId, scene::Layers)>,
    #[cfg(windows)]
    shared: Option<(NodeId, windows::Compositor)>,
    #[cfg(windows)]
    sharing_failed: bool,
    #[cfg(any(windows, target_os = "linux"))]
    awaiting_gpu: Option<(NodeId, Instant)>,
    #[cfg(any(windows, target_os = "linux"))]
    awaiting_gpu_transition: Option<GpuTransition>,
    cursor_dirty: bool,
    submitted_dashboard: Option<bool>,
    dirty: bool,
}

impl Surface {
    /// `config.environment.pixel_ratio` converts layout points to physical pixels.
    /// A JS bundle mounts a plain root, not a desktop `Window`. With no custom
    /// registries this supplies `nsh/base` automatically.
    pub fn new(config: EngineConfig, pixels: [u32; 2]) -> Result<Self, String> {
        Self::with_font_files(config, pixels, &[])
    }

    /// Load local TrueType or OpenType files before the root's first text measurement.
    pub fn with_font_files(
        mut config: EngineConfig,
        pixels: [u32; 2],
        files: &[&std::path::Path],
    ) -> Result<Self, String> {
        let scale = config.environment.pixel_ratio;
        let size = logical(pixels, scale)?;
        config.viewport = size;
        config.environment.window = size;
        config.environment.idiom = Idiom::Desktop;
        config.environment.os = if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        };
        config.environment.platform = Some("overlay");
        config.environment.web_views = false;
        config.environment.shaders = false;
        config.header_heights = nsh_core::NO_NATIVE_HEADER;
        config.context = nsh_engine::with_inline_root(config.context);
        if config.ui_sets.is_empty() {
            config.ui_sets.push(nsh_base::registry());
        }
        let (tx, updates) = mpsc::channel();
        let clock = config.clock.clone();
        let start = clock.now();
        let fonts = Fonts::new(scale, config.environment.locale, files)?;
        let mut engine = LocalEngine::start(config, fonts, Sink(tx)).ok_or_else(|| {
            updates
                .try_iter()
                .find_map(|update| match update {
                    Update::Error(error) => Some(error),
                    _ => None,
                })
                .unwrap_or_else(|| "NSH root failed to start".into())
        })?;
        let thread = std::thread::current();
        engine.set_wake(Arc::new(move || thread.unpark()));
        let mut scene = Scene::default();
        scene.apply(MountItem::Frame {
            id: ROOT_ID,
            frame: Bounds::new(Default::default(), size),
        })?;
        let mut surface = Self {
            control: engine.control(),
            engine,
            updates,
            scene,
            input: Input::default(),
            gpu: gpu_views(),
            sources: HashMap::new(),
            animator: Animator::default(),
            clock,
            start,
            deadline: None,
            request_frame: false,
            scale,
            pixels,
            canvas: None,
            layers: None,
            #[cfg(windows)]
            shared: None,
            #[cfg(windows)]
            sharing_failed: false,
            #[cfg(any(windows, target_os = "linux"))]
            awaiting_gpu: None,
            #[cfg(any(windows, target_os = "linux"))]
            awaiting_gpu_transition: None,
            cursor_dirty: false,
            submitted_dashboard: None,
            dirty: true,
        };
        surface.mount()?;
        Ok(surface)
    }

    fn mount(&mut self) -> Result<(), String> {
        let mut removed_gpu = false;
        for update in self.updates.try_iter() {
            let batch = match update {
                Update::Frame => {
                    self.request_frame = true;
                    continue;
                }
                Update::Error(error) => return Err(error),
                Update::Mount(batch) => batch,
            };
            for item in batch.items {
                self.animator.apply(&item);
                match &item {
                    MountItem::GpuView {
                        id,
                        source: Some(source),
                    } => {
                        self.sources.insert(*id, source.clone());
                        self.gpu.set(*id, Some(source.clone()));
                    }
                    MountItem::Delete { id } | MountItem::GpuView { id, source: None } => {
                        if matches!(item, MountItem::Delete { .. }) {
                            self.input.deleted(*id, &self.control, self.timestamp_ms());
                        }
                        #[cfg(any(windows, target_os = "linux"))]
                        if self.awaiting_gpu.is_some_and(|(waiting, _)| waiting == *id) {
                            self.awaiting_gpu = None;
                        }
                        if self.sources.remove(id).is_some() {
                            self.gpu.remove(*id);
                            removed_gpu = true;
                        }
                    }
                    MountItem::ComponentProps { id, props } => self.gpu.set_props(*id, props),
                    _ => {}
                }
                self.dirty |= self.scene.apply(item)?;
            }
        }
        if removed_gpu && self.sources.is_empty() {
            self.gpu = gpu_views();
        }
        Ok(())
    }

    /// Register a bundled typeface with this root's text engine.
    pub fn register_font(&self, data: Vec<u8>) {
        self.control.register_font(data);
    }

    /// Capture a still, waiting for the first readback of each visible GPU view.
    /// Interactive presenters should use `render` instead of blocking on the GPU.
    pub fn snapshot(&mut self, timeout: std::time::Duration) -> Result<&[u8], String> {
        let end = Instant::now() + timeout;
        loop {
            self.render()?;
            if self.sources.keys().all(|&id| {
                !self.scene.visible(id)
                    || self.gpu.with_frame(id, |frame| !frame.pixels.is_empty()) == Some(true)
            }) {
                return Ok(self.canvas.as_ref().expect("rendered surface").data());
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("GPU view did not produce a frame before the snapshot deadline".into());
            }
            std::thread::park_timeout(remaining.min(nsh_core::time::FRAME));
        }
    }

    /// The engine's next timer or requested frame. Input and wakeups can arrive earlier.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Defer the next OpenVR submission briefly until active GPU views produce a fresh frame.
    ///
    /// Call this when host-driven GPU renderer state changes alongside a UI transition so the
    /// previous scene is not flashed on the first frame of the new screen.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn wait_for_gpu_frame(&mut self) {
        self.awaiting_gpu_transition = Some(GpuTransition::NeedDispatch(self.clock.now()));
        self.dirty = true;
    }

    /// Resize without resetting the mounted application's state.
    pub fn resize(&mut self, pixels: [u32; 2]) -> Result<(), String> {
        if pixels != self.pixels {
            let size = logical(pixels, self.scale)?;
            self.cancel_input();
            self.scene.apply(MountItem::Frame {
                id: ROOT_ID,
                frame: Bounds::new(Default::default(), size),
            })?;
            self.control.resize(size);
            #[cfg(windows)]
            self.stop_sharing();
            #[cfg(any(windows, target_os = "linux"))]
            {
                self.awaiting_gpu = None;
                self.awaiting_gpu_transition = None;
            }
            self.pixels = pixels;
            self.dirty = true;
        }
        Ok(())
    }

    /// Stop pumping while hidden. Keep JS state but discard the frame, GPU worker
    /// and its textures. The next render recreates views from their NSH sources.
    pub fn suspend(&mut self) {
        self.cancel_input();
        self.canvas = None;
        self.layers = None;
        #[cfg(windows)]
        {
            self.shared = None;
            self.sharing_failed = false;
        }
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.awaiting_gpu = None;
            self.awaiting_gpu_transition = None;
        }
        self.submitted_dashboard = None;
        self.deadline = None;
        if !self.sources.is_empty() {
            self.gpu = gpu_views();
        }
        self.dirty = true;
    }

    fn timestamp_ms(&self) -> f64 {
        self.clock
            .now()
            .saturating_duration_since(self.start)
            .as_secs_f64()
            * 1000.0
    }

    fn prepare(
        &mut self,
        #[cfg(windows)] adapter: Option<&dyn Fn() -> Result<u32, String>>,
    ) -> Result<bool, String> {
        if self.sources.keys().any(|&id| !self.gpu.has(id)) {
            // Remount replays component props, but not the renderer factories.
            for (&id, source) in &self.sources {
                self.gpu.set(id, Some(source.clone()));
            }
            self.control.remount();
        }
        if std::mem::take(&mut self.request_frame) {
            self.control.frame();
        }
        for (id, name, data) in self.gpu.take_events() {
            self.control.dispatch_event(
                id,
                EventKind::NativeEvent,
                EventPayload::Native { name, data },
            );
        }
        self.deadline = self.engine.pump();
        self.mount()?;
        let now = self.clock.now();
        self.animator
            .tick_frame(now.saturating_duration_since(self.start).as_secs_f64());
        self.animator.write_dirty(Some, |id, values, _| {
            self.dirty |= self.scene.animate(id, values)
        });
        self.animator.write_components(Some, |id, name, value| {
            self.gpu.set_animated(id, name, value)
        });
        if !self.animator.finished.is_empty() {
            self.control
                .animations_finished(std::mem::take(&mut self.animator.finished));
            self.deadline = Some(now);
        }
        if self.dirty {
            for &id in self.sources.keys() {
                if let Some(size) = self.scene.size(id) {
                    self.gpu.set_size(id, size, self.scale);
                }
                self.gpu.set_hidden(id, !self.scene.visible(id));
            }
            self.layers = if self.sources.len() == 1 {
                let id = *self.sources.keys().next().unwrap();
                self.scene
                    .split(id, self.scale, self.pixels)
                    .map(|layers| (id, layers))
            } else {
                None
            };
        }
        #[cfg(windows)]
        self.configure_sharing(adapter);
        let mut changed = self.dirty || self.cursor_dirty;
        #[cfg(any(windows, target_os = "linux"))]
        let mut gpu_updated = false;
        let gpu_dispatched = self.gpu.wants_frame();
        if gpu_dispatched {
            self.gpu.tick(|_| {
                changed = true;
                #[cfg(any(windows, target_os = "linux"))]
                {
                    gpu_updated = true;
                }
            });
        }
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(transition) = self.awaiting_gpu_transition {
            let has_visible_gpu = self.sources.keys().any(|&id| self.scene.visible(id));
            self.awaiting_gpu_transition =
                transition.advance(gpu_dispatched, gpu_updated, has_visible_gpu);
        }
        #[cfg(any(windows, target_os = "linux"))]
        let waiting_gpu_transition = self.awaiting_gpu_transition.is_some();
        #[cfg(not(any(windows, target_os = "linux")))]
        let waiting_gpu_transition = false;
        if self.request_frame
            || self.animator.wants_frames(|_| true)
            || self.gpu.wants_frame()
            || waiting_gpu_transition
        {
            let next = now + nsh_core::time::FRAME;
            self.deadline = Some(self.deadline.map_or(next, |at| at.min(next)));
        }
        Ok(changed)
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod transition_tests {
    use super::GpuTransition;
    use std::time::Instant;

    #[test]
    fn transition_ignores_pre_dispatch_stale_frame_and_clears_on_post_dispatch_frame() {
        let start = Instant::now();
        let state = GpuTransition::NeedDispatch(start);

        // Tick 1 collects a previously queued frame before dispatching the new render.
        let after_dispatch = state.advance(true, true, true);
        assert_eq!(after_dispatch, Some(GpuTransition::WaitingFrame(start)));

        // Still waiting while the worker renders the new pose.
        let still_waiting = after_dispatch.unwrap().advance(true, false, true);
        assert_eq!(still_waiting, Some(GpuTransition::WaitingFrame(start)));

        // Worker finished and tick collected the fresh frame.
        assert_eq!(still_waiting.unwrap().advance(false, true, true), None);
    }

    #[test]
    fn transition_clears_immediately_when_no_gpu_view_is_visible() {
        let start = Instant::now();
        assert_eq!(
            GpuTransition::NeedDispatch(start).advance(false, false, false),
            None
        );
        assert_eq!(
            GpuTransition::WaitingFrame(start).advance(false, false, false),
            None
        );
    }

    #[test]
    fn transition_waits_for_dispatch_when_gpu_is_not_ready_yet() {
        let start = Instant::now();
        assert_eq!(
            GpuTransition::NeedDispatch(start).advance(false, false, true),
            Some(GpuTransition::NeedDispatch(start))
        );
    }
}
