mod paint;

pub(crate) use paint::Layers;

use std::{collections::HashMap, sync::Arc};

use nsh_core::{
    Bounds, ClipInset, EventKind, EventMask, MountItem, NodeId, Point, PointerEvents, Points,
    ROOT_ID, Size, TextLayout, ViewKind, ViewProps, ViewStyle, animation::AnimValues, input,
};

use openvr_overlay::Hit;
use tiny_skia::Pixmap;

use crate::Target;

type ImageLoader = fn(&str) -> Result<Pixmap, String>;

struct Image {
    uri: Arc<str>,
    pixels: Pixmap,
}

impl crate::Surface {
    /// Install before mounting images. The loader receives the NSH source URI unchanged.
    pub fn set_image_loader(&mut self, load: fn(&str) -> Result<Pixmap, String>) {
        self.scene.image_loader = Some(load);
    }

    /// Pick a control or window drag region in normalized top-left coordinates.
    pub fn hit(&self, [u, v]: [f32; 2]) -> Hit {
        self.scene
            .pick([
                u * self.pixels[0] as f32 / self.scale,
                v * self.pixels[1] as f32 / self.scale,
            ])
            .1
    }
}

type Frame = Bounds<Points>;

#[derive(Default)]
pub(crate) struct Scene {
    root: Node,
    nodes: HashMap<NodeId, Node>,
    image_loader: Option<ImageLoader>,
}

#[derive(Default)]
struct Node {
    parent: Option<NodeId>,
    order: Option<usize>,
    children: Vec<NodeId>,
    frame: Frame,
    overflow: Option<Frame>,
    style: ViewStyle,
    animated: AnimValues,
    props: ViewProps,
    events: EventMask,
    tracked: u16,
    text: Option<(TextLayout, Frame)>,
    image: Option<Box<Image>>,
}

impl Node {
    fn opacity(&self) -> f32 {
        self.animated
            .opacity
            .unwrap_or(self.style.opacity)
            .clamp(0.0, 1.0)
    }

    fn shown(&self) -> bool {
        !self.style.hidden && self.opacity() > 0.0
    }

    fn placed(&self, parent: Point<Points>) -> Frame {
        let mut frame = self.frame + parent;
        if !self.style.transform.ops().is_empty() {
            let matrix = self.style.transform.matrix(|i| self.animated.transform[i]);
            frame.origin += Point::new(Points(matrix.0[12] as f32), Points(matrix.0[13] as f32));
        }
        frame
    }

    fn pointer_target(&self) -> bool {
        input::has_press(self.events)
            || self.events.contains(EventKind::Touch)
            || input::hoverable(self.tracked, self.events)
            || self.tracked != 0
    }
}

impl Scene {
    fn node(&self, id: NodeId) -> Option<&Node> {
        if id == ROOT_ID {
            Some(&self.root)
        } else {
            self.nodes.get(&id)
        }
    }

    fn node_mut(&mut self, id: NodeId) -> Result<&mut Node, String> {
        if id == ROOT_ID {
            Ok(&mut self.root)
        } else {
            self.nodes
                .get_mut(&id)
                .ok_or_else(|| format!("Unknown NSH view {id}"))
        }
    }

    fn detach(&mut self, id: NodeId) -> Result<bool, String> {
        let Some(parent) = self.node_mut(id)?.parent.take() else {
            return Ok(false);
        };
        self.node_mut(parent)?.children.retain(|child| *child != id);
        Ok(true)
    }

    pub(crate) fn apply(&mut self, item: MountItem) -> Result<bool, String> {
        match item {
            MountItem::Create { id, kind } => {
                if !matches!(kind, ViewKind::View | ViewKind::Text | ViewKind::Image) {
                    return Err(format!(
                        "NSH overlay does not support {kind:?} views (node {id})"
                    ));
                }
                if id != ROOT_ID {
                    self.nodes.insert(id, Node::default());
                }
            }
            MountItem::Insert {
                parent,
                child,
                before,
            } => {
                self.detach(child)?;
                let children = &mut self.node_mut(parent)?.children;
                let at = before
                    .and_then(|id| children.iter().position(|&sibling| sibling == id))
                    .unwrap_or(children.len());
                children.insert(at, child);
                self.node_mut(child)?.parent = Some(parent);
                return Ok(true);
            }
            MountItem::Remove { id } => return self.detach(id),
            MountItem::Delete { id } => {
                let dirty = self.detach(id)?;
                if let Some(node) = self.nodes.remove(&id) {
                    for child in node.children {
                        self.node_mut(child)?.parent = None;
                    }
                }
                return Ok(dirty);
            }
            MountItem::TreeOrder(order) => {
                for (rank, id) in order.into_iter().enumerate() {
                    if let Ok(node) = self.node_mut(id) {
                        node.order = Some(rank);
                    }
                }
            }
            MountItem::Frame { id, frame } => {
                let node = self.node_mut(id)?;
                return Ok(std::mem::replace(&mut node.frame, frame) != frame);
            }
            MountItem::Overflow { id, extent } => self.node_mut(id)?.overflow = extent,
            MountItem::ViewStyle { id, style } => {
                let node = self.node_mut(id)?;
                if node.style != *style {
                    node.style = *style;
                    return Ok(true);
                }
            }
            MountItem::ViewProps { id, props } => self.node_mut(id)?.props = *props,
            MountItem::Events { id, events } => self.node_mut(id)?.events = events,
            MountItem::TrackStates { id, states } => self.node_mut(id)?.tracked = states,
            MountItem::Text {
                id,
                layout,
                content,
                ..
            } => {
                self.node_mut(id)?.text = Some((layout, content));
                return Ok(true);
            }
            MountItem::Image { id, source, .. } => {
                let loader = self.image_loader;
                let image = &mut self.node_mut(id)?.image;
                let Some(source) = source else {
                    return Ok(image.take().is_some());
                };
                let uri = source.uri;
                if image.as_ref().is_some_and(|old| old.uri == uri) {
                    return Ok(false);
                }
                let load =
                    loader.ok_or_else(|| format!("No NSH image loader for {uri} (node {id})"))?;
                let pixels =
                    load(&uri).map_err(|err| format!("NSH image {uri} (node {id}): {err}"))?;
                *image = Some(Box::new(Image { uri, pixels }));
                return Ok(true);
            }
            MountItem::GpuView { .. } => return Ok(true),
            MountItem::Shader { id, layer: Some(_) }
            | MountItem::ShaderInput { id }
            | MountItem::NavShader {
                id,
                shader: Some(_),
            } => {
                return Err(format!("NSH overlay does not support shaders (node {id})"));
            }
            MountItem::Component { id, name } => {
                return Err(format!(
                    "NSH overlay does not support native component {name} (node {id})"
                ));
            }
            MountItem::Canvas { id, .. }
            | MountItem::Input { id, .. }
            | MountItem::NativeProps { id, .. } => {
                return Err(format!("Unsupported NSH overlay content on node {id}"));
            }
            _ => {}
        }
        Ok(false)
    }

    pub(crate) fn animate(&mut self, id: NodeId, values: AnimValues) -> bool {
        let Ok(node) = self.node_mut(id) else {
            return false;
        };
        std::mem::replace(&mut node.animated, values) != values
    }

    pub(crate) fn size(&self, id: NodeId) -> Option<Size<Points>> {
        Some(self.node(id)?.frame.size)
    }

    pub(crate) fn visible(&self, mut id: NodeId) -> bool {
        let Some(view) = self.node(id) else {
            return false;
        };
        let mut area = Frame::new(Point::default(), view.frame.size);
        while let Some(node) = self.node(id) {
            if !node.shown() {
                return false;
            }
            if node.style.overflow_hidden || id == ROOT_ID {
                area = area.intersect(&Frame::new(Point::default(), node.frame.size));
            }
            if let Some(clip) = node.style.clip_path() {
                area = area.intersect(&clip.bounds(node.frame.size));
            }
            if area.is_empty() {
                return false;
            }
            if id == ROOT_ID {
                return true;
            }
            let Some(parent) = node.parent else {
                return false;
            };
            area = area + node.placed(Point::default()).origin;
            id = parent;
        }
        false
    }

    pub(crate) fn hit(&self, point: [f32; 2]) -> Option<Target> {
        self.pick(point).0
    }

    pub(crate) fn touch_path(&self, mut id: NodeId) -> Vec<NodeId> {
        let mut path = Vec::new();
        while let Some(node) = self.node(id) {
            if node.events.contains(EventKind::Touch) {
                path.push(id);
            }
            match node.parent {
                Some(parent) if id != ROOT_ID => id = parent,
                _ => break,
            }
        }
        path
    }

    fn pick(&self, point: [f32; 2]) -> (Option<Target>, Hit) {
        let at = Point::new(Points(point[0]), Points(point[1]));
        let mut hit = None;
        let drag = self.visit(
            ROOT_ID,
            Point::default(),
            self.root.frame,
            Some(at),
            false,
            &mut |target| hit = Some(target),
        );
        let kind = if hit.is_some() {
            Hit::Control
        } else if drag == Some(true) {
            Hit::Drag
        } else {
            Hit::Empty
        };
        (hit, kind)
    }

    pub(crate) fn targets(&self) -> Vec<Target> {
        let mut targets = Vec::new();
        self.visit(
            ROOT_ID,
            Point::default(),
            self.root.frame,
            None,
            false,
            &mut |target| targets.push(target),
        );
        targets.sort_by_key(|t| self.node(t.id).and_then(|n| n.order));
        targets
    }

    fn visit(
        &self,
        id: NodeId,
        parent: Point<Points>,
        mut clip: Frame,
        point: Option<Point<Points>>,
        inherited_drag: bool,
        emit: &mut impl FnMut(Target),
    ) -> Option<bool> {
        let node = self.node(id)?;
        let props = &node.props;
        if !node.shown()
            || props.accessibility.state.disabled
            || props.pointer_events == PointerEvents::None
        {
            return None;
        }
        let frame = node.placed(parent);
        if let Some(path) = node.style.clip_path() {
            if point.is_some_and(|p| !path.contains(frame.size, p - frame.origin)) {
                return None;
            }
            clip = clip.intersect(&(path.bounds(frame.size) + frame.origin));
        }
        if clip.is_empty() || point.is_some_and(|p| !clip.contains(&p)) {
            return None;
        }
        let drag = props.window_drag.unwrap_or(inherited_drag);
        let mut picked = point
            .filter(|p| props.pointer_events != PointerEvents::BoxNone && frame.contains(p))
            .map(|_| drag);
        let eligible = match point {
            Some(p) => node.pointer_target() && frame.extend(props.hit_slop).contains(&p),
            None => props.focus_stop(input::has_press(node.events)),
        };
        if props.pointer_events != PointerEvents::BoxNone
            && eligible
            && !clip.intersect(&frame).is_empty()
        {
            emit(Target {
                id,
                origin: [frame.origin.x.0, frame.origin.y.0],
                size: [frame.size.width.0, frame.size.height.0],
                events: node.events,
                tracked: node.tracked,
            });
        }
        if props.pointer_events == PointerEvents::BoxOnly {
            return picked;
        }
        if node.style.overflow_hidden {
            if let Some(p) = point {
                let rounded = ClipInset::new().corner_radii(node.style.radii().corners());
                if !rounded.contains(frame.size, p - frame.origin) {
                    return picked;
                }
            }
            clip = clip.intersect(&frame);
        }
        for &child in &node.children {
            picked = self
                .visit(child, frame.origin, clip, point, drag, emit)
                .or(picked);
        }
        picked
    }
}

#[cfg(test)]
mod tests {
    use nsh_core::{Color, EventKind, ImageSource, ResizeMode};
    use nsh_engine::{gpu::GpuViews, shader::PixelFormat};

    use super::*;

    fn frame(x: f32, width: f32) -> Frame {
        Frame::new(
            Point::new(Points(x), Points(0.0)),
            Size::new(Points(width), Points(10.0)),
        )
    }

    fn mounted() -> Scene {
        let mut scene = Scene::default();
        scene
            .apply(MountItem::Frame {
                id: ROOT_ID,
                frame: frame(0.0, 30.0),
            })
            .unwrap();
        for (id, parent, x) in [(2, ROOT_ID, 5.0), (3, 2, 2.0), (4, 2, 4.0)] {
            scene
                .apply(MountItem::Create {
                    id,
                    kind: ViewKind::View,
                })
                .unwrap();
            scene
                .apply(MountItem::Frame {
                    id,
                    frame: frame(x, 10.0),
                })
                .unwrap();
            scene
                .apply(MountItem::Insert {
                    parent,
                    child: id,
                    before: None,
                })
                .unwrap();
            if id != 2 {
                let mut events = EventMask::default();
                events.set(EventKind::Press, true);
                scene.apply(MountItem::Events { id, events }).unwrap();
            }
        }
        scene
    }

    #[test]
    fn drag_follows_the_front_view_but_never_steals_a_button() {
        let mut scene = mounted();
        for (id, drag) in [(2, true), (4, false)] {
            scene
                .apply(MountItem::ViewProps {
                    id,
                    props: Box::new(ViewProps {
                        window_drag: Some(drag),
                        ..Default::default()
                    }),
                })
                .unwrap();
        }
        scene
            .apply(MountItem::Events {
                id: 4,
                events: EventMask::default(),
            })
            .unwrap();
        assert_eq!(scene.pick([10.0, 5.0]).1, Hit::Control);
        assert_eq!(scene.hit([10.0, 5.0]).unwrap().id, 3);
        scene
            .apply(MountItem::Events {
                id: 3,
                events: EventMask::default(),
            })
            .unwrap();
        assert_eq!(scene.pick([8.0, 5.0]).1, Hit::Drag);
        assert_eq!(scene.pick([10.0, 5.0]).1, Hit::Empty);
        scene.apply(MountItem::Remove { id: 4 }).unwrap();
        assert_eq!(scene.pick([10.0, 5.0]).1, Hit::Drag);
        assert_eq!(scene.pick([16.0, 5.0]).1, Hit::Drag);
        scene
            .apply(MountItem::ViewStyle {
                id: 2,
                style: Box::new(ViewStyle {
                    overflow_hidden: true,
                    ..Default::default()
                }),
            })
            .unwrap();
        assert_eq!(scene.pick([16.0, 5.0]).1, Hit::Empty);
    }

    #[test]
    fn local_image_is_contained_scaled_clipped_and_cleared() {
        let mut scene = mounted();
        scene
            .apply(MountItem::Create {
                id: 5,
                kind: ViewKind::Image,
            })
            .unwrap();
        scene
            .apply(MountItem::Frame {
                id: 5,
                frame: frame(2.0, 10.0),
            })
            .unwrap();
        scene
            .apply(MountItem::Insert {
                parent: 2,
                child: 5,
                before: None,
            })
            .unwrap();
        scene
            .apply(MountItem::ViewStyle {
                id: 2,
                style: Box::new(ViewStyle {
                    overflow_hidden: true,
                    opacity: 0.5,
                    ..Default::default()
                }),
            })
            .unwrap();
        let image = |uri: Option<&str>| MountItem::Image {
            id: 5,
            source: uri.map(|uri| ImageSource {
                uri: uri.into(),
                ..Default::default()
            }),
            resize_mode: ResizeMode::Contain,
            options: Default::default(),
        };
        let wide = Some("asset:/wide");
        assert!(scene.apply(image(wide)).is_err());
        scene.image_loader = Some(|uri| {
            if uri != "asset:/wide" {
                return Err("unknown asset".into());
            }
            let mut pixels = Pixmap::new(4, 2).unwrap();
            pixels.fill(tiny_skia::Color::WHITE);
            Ok(pixels)
        });
        assert!(scene.apply(image(wide)).unwrap());
        scene.image_loader = Some(|_| Err("missing".into()));
        assert!(!scene.apply(image(wide)).unwrap());
        assert!(scene.apply(image(Some("asset:/missing"))).is_err());

        let mut canvas = Pixmap::new(60, 20).unwrap();
        let gpu = GpuViews::new(PixelFormat::Rgba);
        scene.draw(&mut canvas, 2.0, &gpu);
        assert_eq!(canvas.pixel(13, 10).unwrap().alpha(), 0);
        assert_eq!(canvas.pixel(20, 4).unwrap().alpha(), 0);
        assert_eq!(canvas.pixel(20, 15).unwrap().alpha(), 0);
        assert!((127..=128).contains(&canvas.pixel(20, 10).unwrap().alpha()));
        assert!((127..=128).contains(&canvas.pixel(29, 10).unwrap().alpha()));
        assert_eq!(canvas.pixel(30, 10).unwrap().alpha(), 0);
        assert!(scene.apply(image(None)).unwrap());
        canvas.fill(tiny_skia::Color::TRANSPARENT);
        scene.draw(&mut canvas, 2.0, &gpu);
        assert_eq!(canvas.pixel(20, 10).unwrap().alpha(), 0);
    }

    #[test]
    fn clipped_pixels_follow_the_same_reorder_as_hits() {
        let mut scene = mounted();
        for (id, color) in [
            (2, Color::TRANSPARENT),
            (3, Color(0xff0000ff)),
            (4, Color(0x00ff00ff)),
        ] {
            let style = ViewStyle {
                overflow_hidden: id == 2,
                background_color: color,
                ..Default::default()
            };
            scene
                .apply(MountItem::ViewStyle {
                    id,
                    style: Box::new(style),
                })
                .unwrap();
        }
        assert_eq!(scene.hit([10.0, 5.0]).unwrap().id, 4);
        scene
            .apply(MountItem::Insert {
                parent: 2,
                child: 4,
                before: Some(3),
            })
            .unwrap();
        let hit = scene.hit([10.0, 5.0]).unwrap();
        assert_eq!((hit.id, hit.origin), (3, [7.0, 0.0]));
        assert!(scene.hit([15.0, 5.0]).is_none());

        let mut canvas = Pixmap::new(60, 20).unwrap();
        scene.draw(&mut canvas, 2.0, &GpuViews::new(PixelFormat::Rgba));
        assert_eq!(canvas.pixel(20, 10).unwrap().red(), 255);
        assert_eq!(canvas.pixel(30, 10).unwrap().alpha(), 0);
    }

    #[test]
    fn polygon_hole_clips_child_pixels_and_hits_and_requires_readback() {
        let mut scene = mounted();
        let mut style = nsh_core::Style::default();
        style
            .set(
                "clipPath",
                nsh_core::StyleValue::Str(
                    "polygon(evenodd, 10% 10%, 90% 10%, 90% 90%, 10% 90%, 10% 10%, \
                     30% 30%, 70% 30%, 70% 70%, 30% 70%, 30% 30%)",
                ),
            )
            .unwrap();
        scene.node_mut(2).unwrap().style = style.view;
        scene.node_mut(4).unwrap().style.background_color = Color(0xff0000ff);

        assert!(scene.split(4, 2.0, [60, 20]).is_none());
        let mut canvas = Pixmap::new(60, 20).unwrap();
        scene.draw(&mut canvas, 2.0, &GpuViews::new(PixelFormat::Rgba));
        assert_eq!(canvas.pixel(20, 4).unwrap().red(), 255);
        assert_eq!(scene.hit([10.0, 2.0]).unwrap().id, 4);
        assert_eq!(canvas.pixel(20, 10).unwrap().alpha(), 0);
        assert!(scene.hit([10.0, 5.0]).is_none());
    }

    #[test]
    fn split_preserves_clipped_gpu_children_and_siblings() {
        let mut scene = mounted();
        let parent = scene.node_mut(2).unwrap();
        parent.style.background_color = Color(0x0000ffff);
        parent.style.overflow_hidden = true;
        scene.node_mut(3).unwrap().frame = frame(-3.0, 18.0);
        scene.node_mut(4).unwrap().style.background_color = Color(0x00ff00ff);
        scene
            .apply(MountItem::Create {
                id: 5,
                kind: ViewKind::View,
            })
            .unwrap();
        scene
            .apply(MountItem::Insert {
                parent: 3,
                child: 5,
                before: None,
            })
            .unwrap();
        let child = scene.node_mut(5).unwrap();
        child.frame = frame(5.0, 4.0);
        child.style.background_color = Color(0xffff00ff);

        let Layers {
            mut back,
            front,
            origin,
            clip,
        } = scene.split(3, 2.0, [60, 20]).unwrap();
        assert_eq!(origin, [4, 0]);
        assert_eq!(clip, tiny_skia::IntRect::from_xywh(10, 0, 20, 20).unwrap());
        assert_eq!(back.pixel(20, 10).unwrap().blue(), 255);
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(255, 0, 0, 255);
        back.fill_rect(clip.to_rect(), &paint, Default::default(), None);
        back.draw_pixmap(
            0,
            0,
            front.as_ref(),
            &Default::default(),
            Default::default(),
            None,
        );

        scene.node_mut(3).unwrap().style.background_color = Color(0xff0000ff);
        let mut expected = Pixmap::new(60, 20).unwrap();
        scene.draw(&mut expected, 2.0, &GpuViews::new(PixelFormat::Rgba));
        assert_eq!(back.data(), expected.data());
    }

    #[test]
    fn split_rejects_group_opacity_and_rounded_clips() {
        let mut scene = mounted();
        scene.node_mut(2).unwrap().style.opacity = 0.5;
        assert!(scene.split(3, 1.0, [30, 10]).is_none());
        let parent = scene.node_mut(2).unwrap();
        parent.style.opacity = 1.0;
        parent.style.overflow_hidden = true;
        parent.style.border_radius = Points(3.0);
        assert!(scene.split(3, 1.0, [30, 10]).is_none());
    }

    #[test]
    fn detached_hidden_and_disabled_controls_leave_navigation() {
        let mut scene = mounted();
        scene.apply(MountItem::Remove { id: 2 }).unwrap();
        assert!(scene.targets().is_empty());
        assert!(!scene.visible(3));
        scene
            .apply(MountItem::Insert {
                parent: ROOT_ID,
                child: 2,
                before: None,
            })
            .unwrap();
        let mut props = ViewProps::default();
        props.accessibility.state.disabled = true;
        scene
            .apply(MountItem::ViewProps {
                id: 4,
                props: Box::new(props),
            })
            .unwrap();
        assert_eq!(scene.hit([10.0, 5.0]).unwrap().id, 3);
        assert_eq!(
            scene.targets().iter().map(|t| t.id).collect::<Vec<_>>(),
            [3]
        );
        let mut hidden = AnimValues::default();
        hidden.opacity = Some(0.0);
        scene.animate(2, hidden);
        assert!(!scene.visible(3));
        assert!(scene.targets().is_empty());
        assert!(scene.hit([10.0, 5.0]).is_none());
    }
}
