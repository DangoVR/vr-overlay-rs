use nsh_core::{
    EventKind, EventPayload, MouseEvent, NodeId, Point, PointerType, Points, PressEvent, ROOT_ID,
    TouchEvent, TouchPhase, TouchPoint,
    input::reported_states,
    platform::InputModality,
    tailwind::state::{FOCUSED, HOVERED, PRESSED},
};
use nsh_engine::EngineControl;
use openvr_overlay::{Pointer, Ray};
use tiny_skia::{Paint, PathBuilder, Pixmap, Transform};

use crate::{Surface, Target};

struct TouchCapture {
    hand: usize,
    finger_id: u32,
    target: NodeId,
    origin: [f32; 2],
    path: Vec<NodeId>,
    last_page: Point<Points>,
}

#[derive(Default)]
pub(super) struct Input {
    pointer: Pointer,
    hover: Option<Target>,
    pressed: bool,
    focused: Option<Target>,
    touch: Option<TouchCapture>,
    next_finger_id: u32,
    pub(super) tips: [Option<[u32; 2]>; 2],
    page: Point<Points>,
}

fn dispatch_touch(
    control: &EngineControl,
    capture: &TouchCapture,
    phase: TouchPhase,
    page: Point<Points>,
    timestamp: f64,
) {
    let location = Point::new(
        Points(page.x.0 - capture.origin[0]),
        Points(page.y.0 - capture.origin[1]),
    );
    let event = TouchEvent {
        phase,
        timestamp,
        points: vec![TouchPoint {
            id: capture.finger_id,
            target: capture.target,
            path: if phase == TouchPhase::Start {
                capture.path.clone()
            } else {
                Vec::new()
            },
            page,
            location,
            changed: true,
            pointer_type: PointerType::Mouse,
            pressure: TouchPoint::default_pressure(phase, true),
            tilt_x: 0.0,
            tilt_y: 0.0,
            coalesced: Vec::new(),
            eraser: false,
            barrel: false,
        }],
        activated: None,
        modifiers: Default::default(),
    };
    control.dispatch_event(
        ROOT_ID,
        EventKind::Touch,
        EventPayload::Touch(Box::new(event)),
    );
}

impl Target {
    fn event(self, control: &EngineControl, kind: EventKind, page: Point<Points>, clicks: u32) {
        if !self.events.contains(kind) {
            return;
        }
        let position = Point::new(
            Points(page.x.0 - self.origin[0]),
            Points(page.y.0 - self.origin[1]),
        );
        let payload = match kind {
            EventKind::MouseEnter | EventKind::MouseLeave | EventKind::MouseMove => {
                EventPayload::Mouse(MouseEvent::new(position, page, Default::default(), None))
            }
            EventKind::Focus | EventKind::Blur => EventPayload::None,
            _ => EventPayload::Press(PressEvent {
                position,
                page_position: page,
                clicks,
                ..Default::default()
            }),
        };
        control.dispatch_event(self.id, kind, payload);
    }
}

impl Input {
    fn states(&self, target: Target, control: &EngineControl) {
        let mut bits = 0;
        if self.hover.is_some_and(|t| t.id == target.id) {
            bits |= HOVERED;
            if self.pressed {
                bits |= PRESSED;
            }
        }
        if self.focused.is_some_and(|t| t.id == target.id) {
            bits |= FOCUSED;
        }
        control.set_states(target.id, bits & reported_states(target.tracked));
    }

    fn focus(&mut self, next: Option<Target>, control: &EngineControl) {
        let old = std::mem::replace(&mut self.focused, next);
        if old.map(|t| t.id) == next.map(|t| t.id) {
            return;
        }
        if let Some(target) = old {
            self.states(target, control);
            target.event(control, EventKind::Blur, self.page, 0);
        }
        if let Some(target) = next {
            self.states(target, control);
            target.event(control, EventKind::Focus, self.page, 0);
        }
    }

    fn update(
        &mut self,
        control: &EngineControl,
        hover: Option<Target>,
        pressed: bool,
        click: bool,
        page: Point<Points>,
    ) -> bool {
        let changed = self.hover.map(|t| t.id) != hover.map(|t| t.id);
        let moved = self.page != page;
        let old = std::mem::replace(&mut self.hover, hover);
        let was_pressed = std::mem::replace(&mut self.pressed, pressed);
        if let Some(target) = old {
            if was_pressed && (!pressed || changed) {
                target.event(control, EventKind::PressUp, page, 1);
            }
            if changed {
                target.event(control, EventKind::MouseLeave, self.page, 0);
                self.states(target, control);
            }
        }
        self.page = page;
        if let Some(target) = hover {
            if changed {
                target.event(control, EventKind::MouseEnter, page, 0);
            }
            if moved {
                target.event(control, EventKind::MouseMove, page, 0);
            }
            if pressed && !was_pressed {
                control.set_input_modality(InputModality::Pointer);
                self.focus(Some(target), control);
                target.event(control, EventKind::PressDown, page, 1);
            }
            if changed || pressed != was_pressed {
                self.states(target, control);
            }
            if click {
                target.event(control, EventKind::Press, page, 1);
            }
        }
        changed
    }

    pub(super) fn deleted(&mut self, id: NodeId, control: &EngineControl, timestamp: f64) {
        if self.focused.is_some_and(|t| t.id == id) {
            self.focused = None;
        }
        if self
            .touch
            .as_ref()
            .is_some_and(|capture| capture.target == id || capture.path.contains(&id))
            && let Some(capture) = self.touch.take()
        {
            dispatch_touch(
                control,
                &capture,
                TouchPhase::Cancel,
                capture.last_page,
                timestamp,
            );
        }
        if self.hover.is_some_and(|t| t.id == id) {
            self.hover = None;
            self.pressed = false;
            self.pointer = Pointer::default();
        }
    }

    pub(super) fn clear(&mut self, control: &EngineControl, timestamp: f64) {
        if let Some(capture) = self.touch.take() {
            dispatch_touch(
                control,
                &capture,
                TouchPhase::Cancel,
                capture.last_page,
                timestamp,
            );
        }
        self.update(control, None, false, false, self.page);
        self.focus(None, control);
        let next_finger_id = self.next_finger_id;
        *self = Self::default();
        self.next_finger_id = next_finger_id;
    }

    pub(super) fn draw(&self, canvas: &mut Pixmap, scale: f32) {
        for [x, y] in self.tips.into_iter().flatten() {
            for (radius, value) in [(7.0, 0), (5.0, 255)] {
                if let Some(path) = PathBuilder::from_circle(x as f32, y as f32, radius * scale) {
                    let mut paint = Paint::default();
                    paint.set_color_rgba8(value, value, value, 255);
                    canvas.fill_path(
                        &path,
                        &paint,
                        Default::default(),
                        Transform::identity(),
                        None,
                    );
                }
            }
        }
    }
}

impl Surface {
    /// Release capture when a new screen reuses a button for a different command.
    pub fn cancel_input(&mut self) {
        self.cursor_dirty |= self.input.tips.iter().any(Option::is_some);
        let timestamp = self.timestamp_ms();
        self.input.clear(&self.control, timestamp);
    }

    /// Normalized top-left rays. Hide tips when the dashboard draws its own pointer.
    /// A new hover or a click returns the originating hand and whether it clicked.
    pub fn point(&mut self, rays: [Option<Ray>; 2], show_tips: bool) -> Option<(usize, bool)> {
        let timestamp = self.timestamp_ms();
        let scale = self.scale;
        let pixels = self.pixels;
        let to_page = |[u, v]: [f32; 2]| {
            Point::new(
                Points(u * pixels[0] as f32 / scale),
                Points(v * pixels[1] as f32 / scale),
            )
        };
        let (cursor, click) = {
            let scene = &self.scene;
            self.input.pointer.sample(rays, pixels, |[x, y]| {
                scene
                    .hit([x / scale, y / scale])
                    .map(|t| (t.id as usize, "press"))
            })
        };
        let tips = if show_tips { cursor.points } else { [None; 2] };
        self.cursor_dirty |= self.input.tips != tips;
        self.input.tips = tips;

        if let Some(mut capture) = self.input.touch.take() {
            match rays[capture.hand] {
                Some(ray) if ray.down => {
                    if let Some(uv) = ray.point {
                        let page = to_page(uv);
                        if page != capture.last_page {
                            capture.last_page = page;
                            self.input.page = page;
                            dispatch_touch(
                                &self.control,
                                &capture,
                                TouchPhase::Move,
                                page,
                                timestamp,
                            );
                        }
                    }
                    self.input.touch = Some(capture);
                    return None;
                }
                Some(ray) => {
                    let page = ray.point.map_or(capture.last_page, to_page);
                    if page != capture.last_page {
                        capture.last_page = page;
                        dispatch_touch(&self.control, &capture, TouchPhase::Move, page, timestamp);
                    }
                    self.input.page = page;
                    dispatch_touch(&self.control, &capture, TouchPhase::End, page, timestamp);
                    let target = ray.point.and_then(|uv| {
                        self.scene.hit([
                            uv[0] * pixels[0] as f32 / scale,
                            uv[1] * pixels[1] as f32 / scale,
                        ])
                    });
                    let entered =
                        self.input
                            .update(&self.control, target, false, click.is_some(), page);
                    return cursor
                        .hand
                        .filter(|_| entered || click.is_some())
                        .map(|hand| (hand, click.is_some()));
                }
                None => {
                    dispatch_touch(
                        &self.control,
                        &capture,
                        TouchPhase::Cancel,
                        capture.last_page,
                        timestamp,
                    );
                    self.input
                        .update(&self.control, None, false, false, capture.last_page);
                    return None;
                }
            }
        }

        let position = cursor
            .hand
            .and_then(|hand| rays[hand]?.point)
            .map(|[u, v]| [u * pixels[0] as f32 / scale, v * pixels[1] as f32 / scale]);
        let target = position.and_then(|p| self.scene.hit(p));
        let page = position.map_or(self.input.page, |[x, y]| Point::new(Points(x), Points(y)));
        let was_pressed = self.input.pressed;
        let entered =
            self.input
                .update(&self.control, target, cursor.pressed, click.is_some(), page);
        if cursor.pressed
            && !was_pressed
            && let (Some(hand), Some(target)) = (cursor.hand, target)
        {
            let path = self.scene.touch_path(target.id);
            if !path.is_empty() {
                self.input.next_finger_id = self.input.next_finger_id.wrapping_add(1).max(1);
                let capture = TouchCapture {
                    hand,
                    finger_id: self.input.next_finger_id,
                    target: target.id,
                    origin: target.origin,
                    path,
                    last_page: page,
                };
                dispatch_touch(&self.control, &capture, TouchPhase::Start, page, timestamp);
                self.input.touch = Some(capture);
            }
        }
        cursor
            .hand
            .filter(|_| entered || click.is_some())
            .map(|hand| (hand, click.is_some()))
    }

    /// Move keyboard focus in the visible tree's tab order.
    pub fn focus_next(&mut self, backwards: bool) {
        self.control.set_input_modality(InputModality::Keyboard);
        let mut targets = self.scene.targets();
        if backwards {
            targets.reverse();
        }
        let next = self
            .input
            .focused
            .and_then(|old| targets.iter().position(|t| t.id == old.id))
            .and_then(|i| targets.get(i + 1))
            .or_else(|| targets.first());
        self.input.focus(next.copied(), &self.control);
    }

    /// Enter or Space on the current button. A removed or disabled control cannot fire.
    pub fn activate(&mut self) {
        if let Some(focused) = self.input.focused
            && let Some(target) = self
                .scene
                .targets()
                .into_iter()
                .find(|t| t.id == focused.id)
        {
            self.control.set_input_modality(InputModality::Keyboard);
            let page = Point::new(
                Points(target.origin[0] + target.size[0] * 0.5),
                Points(target.origin[1] + target.size[1] * 0.5),
            );
            for kind in [EventKind::PressDown, EventKind::PressUp, EventKind::Press] {
                target.event(&self.control, kind, page, 0);
            }
        }
    }

    /// Call after `Overlay::poll_input`. The host owns menu bindings and visibility.
    /// Returns whether OpenVR received a new image.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn present(
        &mut self,
        overlay: &mut openvr_overlay::Overlay,
        dashboard: bool,
    ) -> Result<bool, String> {
        self.resize(overlay.pixels())?;
        let floating = dashboard && overlay.dashboard_floating_visible();
        let open = if dashboard {
            overlay.dashboard_overlay_visible()
        } else {
            !overlay.dashboard_visible()
        };
        if let Some(old) = self.submitted_dashboard
            && (!open || old != dashboard)
        {
            if old {
                overlay.clear_dashboard();
            } else {
                overlay.hide_panel();
            }
            if open {
                self.cancel_input();
                self.submitted_dashboard = None;
            } else {
                self.suspend();
            }
        }
        let rays = if dashboard && !floating {
            [overlay.dashboard_ray(open), None]
        } else if floating {
            let _ = overlay.dashboard_input(false);
            overlay
                .dashboard_floating_rays()
                .map(|hands| hands.map(|hit| hit.map(|h| h.ray)))
                .unwrap_or_default()
        } else if open {
            overlay
                .pointers(|point| self.hit(point))
                .unwrap_or_default()
        } else {
            [None; 2]
        };
        if !open {
            return Ok(false);
        }
        let show_tips = !dashboard || floating;
        if let Some((hand, click)) = self.point(rays, show_tips)
            && let Some(hand) = if dashboard && !floating {
                overlay.dashboard_hand()
            } else {
                Some(hand)
            }
        {
            overlay.pulse(hand, click);
        }
        self.dirty |= self.submitted_dashboard.is_none();
        self.submit_if(overlay, dashboard, || true)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use nsh_base::{SliderValue, slider};
    use nsh_core::{element::engine_context, prelude::*};
    use nsh_engine::{EngineConfig, Root};
    use openvr_overlay::{Hit, Ray};

    use crate::Surface;

    #[derive(Clone)]
    struct SliderLog {
        changes: Arc<Mutex<Vec<f64>>>,
        ends: Arc<Mutex<Vec<f64>>>,
    }

    #[derive(Clone, PartialEq, Props)]
    struct SliderHarnessProps {
        initial: f64,
    }

    #[component]
    fn SliderHarness(props: SliderHarnessProps) -> impl IntoElement {
        let log = engine_context::<SliderLog>().expect("SliderLog in EngineContext");
        let value = signal(SliderValue::Single(props.initial));
        let log_change = Arc::clone(&log);
        let log_end = Arc::clone(&log);
        view().w(px(400.0)).h(px(200.0)).p(px(50.0)).child(
            slider()
                .min(0.0)
                .max(100.0)
                .step(5.0)
                .value(move || value.get())
                .track_style(|s| s.w(px(200.0)).h(px(20.0)).justify_center())
                .indicator_style(|s| s.h(px(4.0)))
                .thumb_style(|s| s.size(px(12.0)))
                .on_change(move |next: &SliderValue| {
                    value.set(*next);
                    log_change.changes.lock().unwrap().push(next.end());
                })
                .on_change_end(move |next: &SliderValue| {
                    log_end.ends.lock().unwrap().push(next.end());
                }),
        )
    }

    fn slider_surface(initial: f64) -> (Surface, SliderLog) {
        let log = SliderLog {
            changes: Arc::new(Mutex::new(Vec::new())),
            ends: Arc::new(Mutex::new(Vec::new())),
        };
        let props = SliderHarnessProps { initial };
        let mut config = EngineConfig::new(Root::new::<SliderHarness>(move || props.clone()));
        config.context = config.context.with(log.clone());
        let mut surface = Surface::new(config, [400, 200]).unwrap();
        // Pump initial layout so the slider indicator's on_layout populates rail width.
        surface.render().unwrap();
        surface.render().unwrap();
        (surface, log)
    }

    fn ray(x_px: f32, y_px: f32, down: bool) -> [Option<Ray>; 2] {
        [
            None,
            Some(Ray {
                point: Some([x_px / 400.0, y_px / 200.0]),
                down,
            }),
        ]
    }

    #[test]
    fn dragging_laser_ray_across_slider_fires_on_change_and_on_change_end_even_off_track() {
        let (mut surface, log) = slider_surface(0.0);
        // Track spans x = 50..250, y = 50..70 in logical points (= pixels at scale 1.0).
        assert_eq!(surface.hit([100.0 / 400.0, 60.0 / 200.0]), Hit::Control);

        // Hover first (Pointer requires a released sample before accepting press).
        surface.point(ray(100.0, 60.0, false), false);
        surface.render().unwrap();

        // Press down at 25% of the 200pt track (x = 50 + 50 = 100).
        surface.point(ray(100.0, 60.0, true), false);
        surface.render().unwrap();

        // Drag along the track to 50% (x = 150, y = 60).
        surface.point(ray(150.0, 60.0, true), false);
        surface.render().unwrap();

        // Slide laterally far below the narrow track (y = 180) to 80% (x = 210) while held.
        surface.point(ray(210.0, 180.0, true), false);
        surface.render().unwrap();

        // Release while still off-track.
        surface.point(ray(210.0, 180.0, false), false);
        surface.render().unwrap();

        // Moving after release must not drag the slider further.
        surface.point(ray(250.0, 180.0, false), false);
        surface.render().unwrap();

        assert_eq!(*log.changes.lock().unwrap(), vec![25.0, 50.0, 80.0]);
        assert_eq!(*log.ends.lock().unwrap(), vec![80.0]);
    }

    #[test]
    fn cancel_input_terminates_active_slider_touch_capture() {
        let (mut surface, log) = slider_surface(50.0);
        // Hover and press on the thumb at 50% (x = 150, y = 60).
        surface.point(ray(150.0, 60.0, false), false);
        surface.render().unwrap();
        surface.point(ray(150.0, 60.0, true), false);
        surface.render().unwrap();

        // Drag to 75% (x = 200) off-track.
        surface.point(ray(200.0, 160.0, true), false);
        surface.render().unwrap();
        assert_eq!(*log.changes.lock().unwrap(), vec![75.0]);

        // Cancel input mid-drag: TouchPhase::Cancel terminates the responder cleanly.
        surface.cancel_input();
        surface.render().unwrap();
        assert_eq!(*log.ends.lock().unwrap(), vec![75.0]);

        // Continued motion with trigger still held must not move the slider.
        surface.point(ray(250.0, 160.0, true), false);
        surface.render().unwrap();
        assert_eq!(*log.changes.lock().unwrap(), vec![75.0]);
        assert_eq!(*log.ends.lock().unwrap(), vec![75.0]);
    }
}
