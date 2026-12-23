use nsh_core::{
    Borders, ClipPath, Color, CornerRadii, Corners, NodeId, ObjectPosition, Point, Points, ROOT_ID,
    ResizeMode, Size,
    shape::{self, Segment},
};
use nsh_engine::gpu::GpuViews;
use tiny_skia::{
    FillRule, FilterQuality, IntRect, Mask, Paint, PathBuilder, Pattern, Pixmap, PixmapPaint,
    PixmapRef, Rect, SpreadMode, Transform,
};

use super::{Frame, Node, Scene};

pub(crate) struct Layers {
    pub back: Pixmap,
    pub front: Pixmap,
    pub origin: [i32; 2],
    pub clip: IntRect,
}

enum Source<'a> {
    Live(&'a GpuViews),
    Split(NodeId),
    Behind {
        back: Pixmap,
        origin: [i32; 2],
        clip: IntRect,
    },
}

impl Scene {
    pub(crate) fn draw(&self, target: &mut Pixmap, scale: f32, gpu: &GpuViews) {
        Painter {
            scene: self,
            scale,
            source: Source::Live(gpu),
        }
        .draw_node(ROOT_ID, Point::default(), target);
    }

    pub(crate) fn split(&self, id: NodeId, scale: f32, pixels: [u32; 2]) -> Option<Layers> {
        let mut ancestor = id;
        loop {
            let node = self.node(ancestor)?;
            let style = &node.style;
            if !node.shown()
                || node.opacity() < 1.0
                || style.blend_mode != Default::default()
                || ((ancestor == id || style.overflow_hidden || node.image.is_some())
                    && !style.radii().fit(node.frame.size).is_zero())
                || style.effects.as_ref().is_some_and(|effects| {
                    !effects.filters.is_empty()
                        || !effects.backdrop_filters.is_empty()
                        || !effects.mask_images.is_empty()
                        || effects.clip_path.as_ref().is_some_and(needs_mask)
                })
            {
                return None;
            }
            if ancestor == ROOT_ID {
                break;
            }
            ancestor = node.parent?;
        }
        let mut front = Pixmap::new(pixels[0], pixels[1])?;
        let mut painter = Painter {
            scene: self,
            scale,
            source: Source::Split(id),
        };
        painter.draw_node(ROOT_ID, Point::default(), &mut front);
        let Source::Behind { back, origin, clip } = painter.source else {
            return None;
        };
        Some(Layers {
            back,
            front,
            origin,
            clip,
        })
    }
}

fn needs_mask(path: &ClipPath) -> bool {
    !matches!(path, ClipPath::Inset(inset) if inset.radii == Corners::default())
}

struct Painter<'a> {
    scene: &'a Scene,
    scale: f32,
    source: Source<'a>,
}

impl Painter<'_> {
    fn draw_node(&mut self, id: NodeId, parent: Point<Points>, target: &mut Pixmap) {
        let Some(node) = self.scene.node(id) else {
            return;
        };
        if !node.shown() {
            return;
        }
        let frame = node.placed(parent);
        let style = &node.style;
        let path = style.clip_path();
        let rounded = style.radii().fit(frame.size);
        let group = node.opacity() < 1.0
            && (!node.children.is_empty()
                || node.text.is_some()
                || node.image.is_some()
                || matches!(self.source, Source::Live(gpu) if gpu.has(id))
                || style.borders.is_visible());
        let clip_contents = (style.overflow_hidden && !node.children.is_empty())
            || (node.image.is_some() && !rounded.is_zero());
        if path.is_none() && !group && !clip_contents {
            self.contents(id, node, frame, target, node.opacity());
            return;
        }

        // A layer clips all descendants, including glyphs, and applies group opacity only once.
        let mut extent = if style.overflow_hidden {
            frame
        } else {
            node.overflow.map_or(frame, |area| area + frame.origin)
        };
        if let Some(clip) = path {
            extent = extent.intersect(&(clip.bounds(frame.size) + frame.origin));
        }
        let Some(area) = pixels(extent, self.scale, target) else {
            return;
        };
        let Some(mut layer) = Pixmap::new(area.width(), area.height()) else {
            return;
        };
        let origin = Point::new(
            Points(area.x() as f32 / self.scale),
            Points(area.y() as f32 / self.scale),
        );
        let local = frame - origin;
        let pending = matches!(self.source, Source::Split(_));
        self.contents(id, node, local, &mut layer, 1.0);
        if pending && let Source::Behind { back, origin, clip } = &mut self.source {
            // The view split this clip layer. Lift both halves into the parent coordinates.
            target.draw_pixmap(
                area.x(),
                area.y(),
                back.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            let front = Pixmap::new(target.width(), target.height()).unwrap();
            *back = std::mem::replace(target, front);
            origin[0] += area.x();
            origin[1] += area.y();
            *clip = clip.translate(area.x(), area.y()).unwrap();
        }
        if clip_contents && !rounded.is_zero() {
            let shape = outline(local, rounded, self.scale);
            mask_layer(&mut layer, shape, FillRule::Winding);
        }
        if let Some(clip) = path
            && needs_mask(clip)
        {
            let mut shape = PathBuilder::new();
            clip.outline(
                local.size,
                &mut segments(&mut shape, local.origin, self.scale),
            );
            let rule = match clip.fill_rule() {
                nsh_core::canvas::FillRule::NonZero => FillRule::Winding,
                nsh_core::canvas::FillRule::EvenOdd => FillRule::EvenOdd,
            };
            mask_layer(&mut layer, shape, rule);
        }
        let paint = PixmapPaint {
            opacity: node.opacity(),
            ..Default::default()
        };
        target.draw_pixmap(
            area.x(),
            area.y(),
            layer.as_ref(),
            &paint,
            Transform::identity(),
            None,
        );
    }

    fn contents(
        &mut self,
        id: NodeId,
        node: &Node,
        frame: Frame,
        target: &mut Pixmap,
        opacity: f32,
    ) {
        let scale = self.scale;
        let radii = node.style.radii().fit(frame.size);
        let visible = pixels(frame, scale, target);
        if let Some(clip) = visible {
            let color = node
                .animated
                .background
                .unwrap_or(node.style.background_color);
            if !color.is_transparent() {
                fill(target, frame, radii, scale, &solid(color, opacity));
            }
            if let Some(image) = &node.image {
                let source = image.pixels.as_ref();
                let natural = Size::new(
                    Points(source.width() as f32),
                    Points(source.height() as f32),
                );
                let fitted = ResizeMode::Contain.fit(natural, frame.size, ObjectPosition::CENTER)
                    + frame.origin;
                let transform = Transform::from_row(
                    fitted.size.width.0 * scale / natural.width.0,
                    0.0,
                    0.0,
                    fitted.size.height.0 * scale / natural.height.0,
                    fitted.left().0 * scale,
                    fitted.top().0 * scale,
                );
                let paint = PixmapPaint {
                    opacity,
                    quality: FilterQuality::Bilinear,
                    ..Default::default()
                };
                target.draw_pixmap(0, 0, source, &paint, transform, None);
            }
            if matches!(self.source, Source::Split(view) if id == view) {
                let x = frame.left().0 * scale;
                let y = frame.top().0 * scale;
                let edges = [x, y, frame.right().0 * scale, frame.bottom().0 * scale];
                if edges.iter().all(|v| v.round() == *v) {
                    let front = Pixmap::new(target.width(), target.height()).unwrap();
                    self.source = Source::Behind {
                        back: std::mem::replace(target, front),
                        origin: [x as i32, y as i32],
                        clip,
                    };
                }
            } else if let Source::Live(gpu) = self.source
                && gpu.has(id)
            {
                gpu.with_frame(id, |image| {
                    // The pattern includes padding columns. Sample only the live width.
                    let Some(source) =
                        PixmapRef::from_bytes(&image.pixels, image.stride / 4, image.height)
                    else {
                        return;
                    };
                    let transform = Transform::from_row(
                        frame.size.width.0 * scale / image.width as f32,
                        0.0,
                        0.0,
                        frame.size.height.0 * scale / image.height as f32,
                        frame.origin.x.0 * scale,
                        frame.origin.y.0 * scale,
                    );
                    let shader = Pattern::new(
                        source,
                        SpreadMode::Pad,
                        FilterQuality::Nearest,
                        opacity,
                        transform,
                    );
                    fill(
                        target,
                        frame,
                        radii,
                        scale,
                        &Paint {
                            shader,
                            ..Default::default()
                        },
                    );
                });
            }
            if let Some((layout, content)) = &node.text {
                let at = frame.origin + content.origin;
                crate::text::paint(
                    layout,
                    target,
                    [at.x.0 * scale, at.y.0 * scale],
                    clip,
                    opacity,
                );
            }
        }
        for &child in &node.children {
            self.draw_node(child, frame.origin, target);
        }
        let mut borders = node.style.borders;
        if let Some(color) = node.animated.border_color {
            borders.colors = [color; 4];
        }
        if visible.is_some() && borders.is_visible() {
            border(target, frame, radii, scale, borders, opacity);
        }
    }
}

fn pixels(frame: Frame, scale: f32, target: &Pixmap) -> Option<IntRect> {
    IntRect::from_ltrb(
        (frame.left().0 * scale).round().max(0.0) as i32,
        (frame.top().0 * scale).round().max(0.0) as i32,
        (frame.right().0 * scale).round().min(target.width() as f32) as i32,
        (frame.bottom().0 * scale)
            .round()
            .min(target.height() as f32) as i32,
    )
}

fn solid(color: Color, opacity: f32) -> Paint<'static> {
    let [r, g, b, a] = color.0.to_be_bytes();
    let mut paint = Paint::default();
    paint.set_color_rgba8(r, g, b, (a as f32 * opacity).round() as u8);
    paint
}

fn outline(frame: Frame, radii: CornerRadii, scale: f32) -> PathBuilder {
    let mut path = PathBuilder::new();
    let corners = radii.corners().map(|&r| Size::new(r, r));
    append(&mut path, frame, corners, radii.continuous, scale);
    path
}

fn append(
    path: &mut PathBuilder,
    frame: Frame,
    corners: Corners<Size<Points>>,
    continuous: bool,
    scale: f32,
) {
    shape::rounded_rect(
        frame,
        corners,
        continuous,
        false,
        &mut segments(path, Point::default(), scale),
    );
}

fn segments(path: &mut PathBuilder, origin: Point<Points>, scale: f32) -> impl FnMut(Segment) + '_ {
    let x = move |p: Point<Points>| (p.x.0 + origin.x.0) * scale;
    let y = move |p: Point<Points>| (p.y.0 + origin.y.0) * scale;
    move |segment| match segment {
        Segment::Move(p) => path.move_to(x(p), y(p)),
        Segment::Line(p) => path.line_to(x(p), y(p)),
        Segment::Cubic([a, b, p]) => path.cubic_to(x(a), y(a), x(b), y(b), x(p), y(p)),
        Segment::Close => path.close(),
    }
}

fn fill(target: &mut Pixmap, frame: Frame, radii: CornerRadii, scale: f32, paint: &Paint<'_>) {
    if radii.is_zero() {
        if let Some(rect) = Rect::from_xywh(
            frame.left().0 * scale,
            frame.top().0 * scale,
            frame.size.width.0 * scale,
            frame.size.height.0 * scale,
        ) {
            target.fill_rect(rect, paint, Transform::identity(), None);
        }
    } else if let Some(path) = outline(frame, radii, scale).finish() {
        target.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn mask_layer(layer: &mut Pixmap, shape: PathBuilder, rule: FillRule) {
    let mut mask = Mask::new(layer.width(), layer.height()).unwrap();
    if let Some(path) = shape.finish() {
        mask.fill_path(&path, rule, true, Transform::identity());
    }
    layer.apply_mask(&mask);
}

fn border(
    target: &mut Pixmap,
    frame: Frame,
    radii: CornerRadii,
    scale: f32,
    borders: Borders,
    opacity: f32,
) {
    let mut path = outline(frame, radii, scale);
    let w = borders.widths;
    let inner = Frame::from_corners(
        frame.origin + Point::new(w.left, w.top),
        frame.bottom_right() - Point::new(w.right, w.bottom),
    );
    if !inner.is_empty() {
        let corner = |r: Points, x: Points, y: Points| {
            Size::new((r - x).max(Points::ZERO), (r - y).max(Points::ZERO))
        };
        let corners = Corners {
            top_left: corner(radii.top_left, w.left, w.top),
            top_right: corner(radii.top_right, w.right, w.top),
            bottom_right: corner(radii.bottom_right, w.right, w.bottom),
            bottom_left: corner(radii.bottom_left, w.left, w.bottom),
        };
        append(&mut path, inner, corners, radii.continuous, scale);
    }
    let Some(path) = path.finish() else { return };
    let color = borders.colors[0];
    if borders.colors.iter().all(|&c| c == color) {
        target.fill_path(
            &path,
            &solid(color, opacity),
            FillRule::EvenOdd,
            Transform::identity(),
            None,
        );
        return;
    }
    let mut mask = Mask::new(target.width(), target.height()).unwrap();
    mask.fill_path(&path, FillRule::EvenOdd, true, Transform::identity());
    let corners = |r: Frame| [r.origin, r.top_right(), r.bottom_right(), r.bottom_left()];
    let outer = corners(frame);
    let inset = corners(inner);
    for (i, color) in borders.colors.into_iter().enumerate() {
        if color.is_transparent() || borders.width(i) <= Points::ZERO {
            continue;
        }
        let next = (i + 1) % 4;
        let mut side = PathBuilder::new();
        side.move_to(outer[i].x.0 * scale, outer[i].y.0 * scale);
        for point in [outer[next], inset[next], inset[i]] {
            side.line_to(point.x.0 * scale, point.y.0 * scale);
        }
        side.close();
        if let Some(side) = side.finish() {
            target.fill_path(
                &side,
                &solid(color, opacity),
                FillRule::Winding,
                Transform::identity(),
                Some(&mask),
            );
        }
    }
}
