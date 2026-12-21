use std::time::{Duration, Instant};

use nsh_core::{animation::AnimatedPropValue, prelude::*};
use nsh_engine::{EngineConfig, Root};
use nsh_gpu::{GpuFrame, GpuRenderer, GpuViewExt, wgpu};

use crate::{Surface, windows::readback};

struct Swatch(wgpu::Color);

impl GpuRenderer for Swatch {
    fn set_animated_number(&mut self, _: &str, value: f64) {
        self.0 = if value == 0.0 {
            wgpu::Color::RED
        } else {
            wgpu::Color::BLUE
        };
    }

    fn render(&mut self, frame: &mut GpuFrame<'_>) {
        let target = frame.target().clone();
        let _pass = frame
            .encoder()
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(self.0),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
    }
}

#[component]
fn Panel() -> impl IntoElement {
    view().flex_1().bg(rgb(0x643212)).child(
        gpu_view()
            .renderer(|| Swatch(wgpu::Color::RED))
            .w(px(720.0))
            .h(px(720.0))
            .child(view().w(px(10.0)).h(px(10.0)).bg(rgb(0x00ff00))),
    )
}

#[test]
#[ignore = "requires DX12 and DX11.4 on the same Windows adapter"]
fn shared_frames_preserve_channels_and_children_without_cpu_mapping() {
    let mut surface = Surface::new(EngineConfig::new(Root::of::<Panel>()), [1600, 860]).unwrap();
    for _ in 0..2 {
        let mut held = None;
        for i in 0..6 {
            if i != 0 {
                let id = surface.layers.as_ref().unwrap().0;
                surface
                    .gpu
                    .set_animated(id, "color", AnimatedPropValue::Number(f64::from(i % 2)));
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            let texture = loop {
                let changed = surface.prepare(Some(&|| Ok(0))).unwrap();
                assert!(!surface.sharing_failed, "GPU handles could not be shared");
                if changed && let Some(frame) = surface.texture(i == 0) {
                    break frame;
                }
                assert!(Instant::now() < deadline, "GPU stalled at frame {i}");
                std::thread::park_timeout(Duration::from_millis(5));
            };
            let id = surface.layers.as_ref().unwrap().0;
            let mapped = surface
                .gpu
                .with_frame(id, |frame| frame.pixels.len())
                .unwrap();
            assert_eq!(mapped, 0, "the GPU view was copied back to the CPU");
            // Read only the finished output to check what SteamVR would display.
            let image = readback(&texture).unwrap();
            let expected = if i % 2 == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            };
            assert_eq!(image.data()[100..104], expected);
            assert_eq!(image.data()[..4], [0, 255, 0, 255]);
            assert_eq!(image.data()[4000..4004], [100, 50, 18, 255]);
            if i == 0 {
                held = Some(texture);
            }
        }
        assert_eq!(
            readback(&held.unwrap()).unwrap().data()[100..104],
            [255, 0, 0, 255]
        );
        let snapshot = surface.snapshot(Duration::from_secs(10)).unwrap();
        assert_eq!(snapshot[100..104], [0, 0, 255, 255]);
        assert_eq!(snapshot[..4], [0, 255, 0, 255]);
        surface.suspend();
        assert!(surface.shared.is_none() && surface.layers.is_none());
    }
}
