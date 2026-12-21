use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nsh_core::prelude::*;
use nsh_gpu::{GpuFrame, GpuRenderer, GpuViewExt, wgpu};
use nsh_overlay::{
    Surface,
    engine::{EngineConfig, Root},
};

static RELEASED: AtomicUsize = AtomicUsize::new(0);
struct Red;

impl Drop for Red {
    fn drop(&mut self) {
        RELEASED.fetch_add(1, Ordering::Relaxed);
    }
}

impl GpuRenderer for Red {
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
                        load: wgpu::LoadOp::Clear(wgpu::Color::RED),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
    }
}

#[component]
fn Panel() -> impl IntoElement {
    gpu_view()
        .renderer(|| Red)
        .flex_1()
        .child(view().w(px(10.0)).h(px(10.0)).bg(rgb(0x00ff00)))
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn children_cover_the_gpu_image_before_and_after_suspend() {
    let config = EngineConfig::new(Root::of::<Panel>());
    let mut surface = Surface::new(config, [64, 32]).unwrap();
    for generation in 1..=2 {
        let timeout = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(frame) = surface.render().unwrap()
                && frame[100..104] == [255, 0, 0, 255]
            {
                assert_eq!(frame[0..4], [0, 255, 0, 255]);
                break;
            }
            assert!(Instant::now() < timeout, "no red GPU frame");
            std::thread::park_timeout(Duration::from_millis(10));
        }
        surface.suspend();
        assert_eq!(RELEASED.load(Ordering::Relaxed), generation);
    }
}
