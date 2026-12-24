use tiny_skia::{
    BlendMode, FilterQuality, Paint, Pattern, Pixmap, PixmapRef, SpreadMode, Transform,
};

use crate::{Surface, scene::Layers};

#[cfg(all(windows, test))]
mod tests;

#[cfg(any(windows, target_os = "linux"))]
const FIRST_GPU_FRAME_WAIT: std::time::Duration = std::time::Duration::from_millis(120);

#[cfg(any(windows, target_os = "linux"))]
enum Frame<'a> {
    Rgba(&'a mut [u8]),
    #[cfg(windows)]
    Shared(::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D),
}

impl Layers {
    fn compose(&self, canvas: &mut Pixmap, frame: Option<&nsh_engine::shader::Frame>, full: bool) {
        let area = if full {
            tiny_skia::Rect::from_xywh(0.0, 0.0, canvas.width() as f32, canvas.height() as f32)
                .unwrap()
        } else {
            self.clip.to_rect()
        };
        let mut paint = Paint {
            anti_alias: false,
            blend_mode: BlendMode::Source,
            shader: Pattern::new(
                self.back.as_ref(),
                SpreadMode::Pad,
                FilterQuality::Nearest,
                1.0,
                Transform::identity(),
            ),
            ..Default::default()
        };
        canvas.fill_rect(area, &paint, Transform::identity(), None);
        paint.blend_mode = BlendMode::SourceOver;
        if let Some(image) = frame
            .and_then(|frame| PixmapRef::from_bytes(&frame.pixels, frame.stride / 4, frame.height))
        {
            let [x, y] = self.origin;
            paint.shader = Pattern::new(
                image,
                SpreadMode::Pad,
                FilterQuality::Nearest,
                1.0,
                Transform::from_translate(x as f32, y as f32),
            );
            canvas.fill_rect(self.clip.to_rect(), &paint, Transform::identity(), None);
        }
        paint.shader = Pattern::new(
            self.front.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Nearest,
            1.0,
            Transform::identity(),
        );
        canvas.fill_rect(area, &paint, Transform::identity(), None);
    }
}

impl Surface {
    /// Pump NSH and return changed premultiplied RGBA frames for offscreen consumers.
    pub fn render(&mut self) -> Result<Option<&mut [u8]>, String> {
        if !self.prepare(
            #[cfg(windows)]
            None,
        )? {
            return Ok(None);
        }
        self.rgba().map(Some)
    }

    fn rgba(&mut self) -> Result<&mut [u8], String> {
        let [width, height] = self.pixels;
        if self
            .canvas
            .as_ref()
            .is_none_or(|p| p.width() != width || p.height() != height)
        {
            self.canvas = Pixmap::new(width, height);
            self.dirty = true;
        }
        let canvas = self
            .canvas
            .as_mut()
            .ok_or("cannot allocate overlay frame")?;
        if let Some((id, layers)) = &self.layers {
            let full =
                self.dirty || self.cursor_dirty || self.input.tips.iter().any(Option::is_some);
            let drawn = self
                .gpu
                .with_frame(*id, |frame| layers.compose(canvas, Some(frame), full))
                .is_some();
            if !drawn {
                layers.compose(canvas, None, true);
            }
        } else {
            canvas.fill(tiny_skia::Color::TRANSPARENT);
            self.scene.draw(canvas, self.scale, &self.gpu);
        }
        self.input.draw(canvas, self.scale);
        self.dirty = false;
        self.cursor_dirty = false;
        Ok(canvas.data_mut())
    }

    /// Submit a changed frame only if its host revision is still current after rendering.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn submit_if(
        &mut self,
        overlay: &mut openvr_overlay::Overlay,
        dashboard: bool,
        current: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        self.resize(overlay.pixels())?;
        if !self.prepare(
            #[cfg(windows)]
            Some(&|| overlay.adapter_index()),
        )? {
            return Ok(false);
        }
        if let Some(transition) = self.awaiting_gpu_transition {
            let now = self.clock.now();
            if now.saturating_duration_since(transition.started_at()) < FIRST_GPU_FRAME_WAIT
                && self.sources.keys().any(|&id| self.scene.visible(id))
            {
                // Keep `dirty` set so the new UI and fresh GPU frame submit together.
                self.dirty = true;
                return Ok(false);
            }
            self.awaiting_gpu_transition = None;
        }
        #[cfg(windows)]
        let shared = self.texture(dashboard);
        let pending_gpu = {
            #[cfg(windows)]
            let ready = shared.is_some();
            #[cfg(not(windows))]
            let ready = false;
            !ready
                && self.layers.as_ref().is_some_and(|(id, _)| {
                    self.scene.visible(*id)
                        && self.gpu.wants_frame()
                        && self.gpu.with_frame(*id, |f| !f.pixels.is_empty()) != Some(true)
                })
        };
        if pending_gpu {
            let id = self.layers.as_ref().unwrap().0;
            let now = self.clock.now();
            let since = match self.awaiting_gpu {
                Some((prev, since)) if prev == id => since,
                _ => {
                    self.awaiting_gpu = Some((id, now));
                    now
                }
            };
            if now.saturating_duration_since(since) < FIRST_GPU_FRAME_WAIT {
                // Keep `dirty` set so the new prompt and first GPU frame submit together.
                return Ok(false);
            }
        } else {
            self.awaiting_gpu = None;
        }
        #[cfg(windows)]
        let frame = match shared {
            Some(texture) => Frame::Shared(texture),
            None => Frame::Rgba(self.rgba()?),
        };
        #[cfg(not(windows))]
        let frame = Frame::Rgba(self.rgba()?);
        if !current() {
            // Keep the GPU compositor and DX12 worker warm; re-composite on the newer revision.
            self.dirty = true;
            return Ok(false);
        }
        let result = match frame {
            Frame::Rgba(pixels) => overlay.submit_rgba(pixels, dashboard),
            #[cfg(windows)]
            Frame::Shared(texture) => overlay.submit(texture, dashboard),
        };
        if let Err(error) = result {
            self.suspend();
            return Err(error);
        }
        self.submitted_dashboard = Some(dashboard);
        Ok(true)
    }
}

#[cfg(windows)]
impl Surface {
    pub(super) fn stop_sharing(&mut self) {
        if let Some((id, _)) = self.shared.take() {
            self.gpu.show_on_surfaces(id, false);
            self.dirty = true;
        }
    }

    fn fallback(&mut self, error: String) {
        eprintln!("GpuView texture sharing unavailable, using RGBA: {error}");
        self.stop_sharing();
        self.sharing_failed = true;
    }

    pub(super) fn configure_sharing(&mut self, adapter: Option<&dyn Fn() -> Result<u32, String>>) {
        let (Some(adapter), Some((id, _))) = (adapter, &self.layers) else {
            self.stop_sharing();
            return;
        };
        if self.sharing_failed {
            return;
        }
        let id = *id;
        if let Some((old, compositor)) = &mut self.shared {
            if *old != id {
                self.gpu.show_on_surfaces(*old, false);
                compositor.reset_imported();
                *old = id;
                self.gpu.show_on_surfaces(id, true);
                self.dirty = true;
            }
        } else {
            match adapter().and_then(|a| crate::windows::Compositor::new(a, self.pixels)) {
                Ok(compositor) => {
                    self.gpu.show_on_surfaces(id, true);
                    self.shared = Some((id, compositor));
                    self.dirty = true;
                }
                Err(error) => return self.fallback(error),
            }
        }
        if self.dirty
            && let Some((_, compositor)) = &mut self.shared
        {
            let (_, layers) = self.layers.as_ref().unwrap();
            if let Err(error) = compositor.upload(&layers.back, &layers.front) {
                self.fallback(error);
            }
        }
    }

    fn texture(
        &mut self,
        dashboard: bool,
    ) -> Option<::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> {
        let (id, compositor) = self.shared.as_mut()?;
        let (_, layers) = self.layers.as_ref()?;
        let shared = self.gpu.surface(*id)?;
        match compositor.draw(
            shared,
            layers.origin,
            layers.clip,
            dashboard,
            self.input.tips,
            self.scale,
        ) {
            Ok(texture) => {
                self.dirty = false;
                self.cursor_dirty = false;
                Some(texture)
            }
            Err(error) => {
                self.fallback(error);
                None
            }
        }
    }
}

#[cfg(test)]
mod compose_tests {
    use tiny_skia::{Color, IntRect, Pixmap};

    use crate::scene::Layers;

    #[test]
    fn compose_without_gpu_frame_overwrites_previous_canvas_pixels() {
        let mut back = Pixmap::new(4, 4).unwrap();
        back.fill(Color::from_rgba8(10, 20, 30, 255));
        let mut front = Pixmap::new(4, 4).unwrap();
        front.fill(Color::TRANSPARENT);
        front.data_mut()[..4].copy_from_slice(&[200, 100, 50, 255]);
        let layers = Layers {
            back,
            front,
            origin: [0, 0],
            clip: IntRect::from_xywh(0, 0, 2, 2).unwrap(),
        };
        let mut canvas = Pixmap::new(4, 4).unwrap();
        canvas.fill(Color::from_rgba8(255, 0, 255, 255));

        layers.compose(&mut canvas, None, true);

        assert_eq!(&canvas.data()[..4], &[200, 100, 50, 255]);
        for pixel in canvas.data()[4..].as_chunks::<4>().0 {
            assert_eq!(*pixel, [10, 20, 30, 255]);
        }
    }
}
