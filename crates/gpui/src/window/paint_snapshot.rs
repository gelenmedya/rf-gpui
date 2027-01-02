//! What a region paints, kept as draw commands: painted scaled, moved or faded, and again after the views
//! that drew it are gone.
//!
//! It works on the primitives, on the CPU, before they reach the scene. No shader and no renderer knows
//! about it, and no glyph is rasterized for a scaled region: its tiles are stretched.

use super::{Window, WindowId, image_atlas::ImageTileKey};
use crate::{
    AtlasKey, AtlasTextureId, AtlasTile, Pixels, Point, RenderImageParams, TileId, point,
    scene::{PaintMap, PaintOperation, Primitive},
};

/// How [`Window::paint_snapshot`] draws a region.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaintTransform {
    /// The factor to scale by, about `origin`. At 0 and below nothing is seen.
    pub scale: f32,
    /// The point of the window that stays where it is when scaling.
    pub origin: Point<Pixels>,
    /// How far to move the region, after scaling. Without scaling it is rounded to whole device
    /// pixels, so that text stays sharp.
    pub offset: Point<Pixels>,
    /// Multiplies the opacity of each thing painted. Things that overlap show through each other.
    pub opacity: f32,
}

impl Default for PaintTransform {
    fn default() -> Self {
        Self {
            scale: 1.0,
            origin: Point::default(),
            offset: Point::default(),
            opacity: 1.0,
        }
    }
}

impl PaintTransform {
    fn is_finite(&self) -> bool {
        let Self {
            scale,
            origin,
            offset,
            opacity,
        } = self;
        [
            scale,
            &origin.x.0,
            &origin.y.0,
            &offset.x.0,
            &offset.y.0,
            opacity,
        ]
        .into_iter()
        .all(|value| value.is_finite())
    }
}

/// What a region paints, taken by [`Window::capture_paint`] and painted by [`Window::paint_snapshot`].
/// It holds draw commands, not pixels, and keeps no element or view alive.
pub struct PaintSnapshot {
    operations: Vec<PaintOperation>,
    images: Vec<(ImageTileKey, RenderImageParams, AtlasTile)>,
    window: WindowId,
    scale_factor: f32,
    atlas_epoch: u64,
}

impl Window {
    /// Takes what `f` paints instead of painting it. [`Self::paint_snapshot`] paints it, in this frame
    /// and in later ones.
    ///
    /// This is paint only: layout, hitboxes and hit testing are as if `f` had painted. Native views are
    /// not drawn by the window, so they are shown at once and not kept.
    ///
    /// A border keeps its thickness when it is scaled, unless it comes from a cached view that was
    /// painted before the capture: such a one can be a pixel thicker or thinner from step to step.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn capture_paint<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> (R, PaintSnapshot) {
        self.invalidator.debug_assert_paint();
        self.rendered_frame.records.begin_capture();
        let result = f(self);
        let (mut operations, keys) = self.rendered_frame.records.end_capture();
        operations.retain(|operation| match operation {
            PaintOperation::Primitive(Primitive::NativeView(view)) => {
                self.rendered_frame.insert_primitive(view.clone());
                false
            }
            _ => true,
        });
        let images = keys
            .into_iter()
            .filter_map(|key| {
                let (params, tile) = self.resident_image_tile(key)?;
                Some((key, params, tile))
            })
            .collect();
        let snapshot = PaintSnapshot {
            operations,
            images,
            window: self.handle.window_id(),
            scale_factor: self.scale_factor,
            atlas_epoch: self.atlas_epoch,
        };
        (result, snapshot)
    }

    /// Paints `snapshot` through `transform`, clipped to the current content mask. What the mask cut off
    /// when it was captured stays cut off, and the opacity of the elements around is not applied.
    ///
    /// It adds no hitboxes: the pointer reaches what lies under it. A self-animating SVG stands still
    /// while it is transformed.
    ///
    /// The images in it stay in the sprite atlas for as long as it is painted in every frame. One that
    /// has left the atlas is not drawn. In another window, after the scale factor has changed, or when
    /// the glyphs are gone, or with a `transform` that is not made of finite numbers, nothing is drawn
    /// and this returns false.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_snapshot(&mut self, snapshot: &PaintSnapshot, transform: PaintTransform) -> bool {
        self.invalidator.debug_assert_paint();
        if snapshot.window != self.handle.window_id()
            || snapshot.atlas_epoch != self.atlas_epoch
            || snapshot.scale_factor != self.scale_factor
            || !transform.is_finite()
        {
            return false;
        }
        // (by its identity: a cropped image shows a part of its tile)
        let mut stale: Vec<(AtlasTextureId, TileId)> = Vec::new();
        for (key, params, tile) in &snapshot.images {
            if self.resident_image_tile(*key) == Some((*params, *tile)) {
                self.rendered_frame.records.push_painted_image(*key);
            } else {
                stale.push((tile.texture_id, tile.tile_id));
            }
        }
        if transform.scale <= 0.0 {
            return true;
        }
        let map = self.paint_map(transform);
        for operation in &snapshot.operations {
            match operation {
                PaintOperation::Primitive(Primitive::PolychromeSprite(sprite))
                    if stale.contains(&(sprite.tile.texture_id, sprite.tile.tile_id)) => {}
                operation => self.paint_operation(operation.clone(), map.as_ref()),
            }
        }
        true
    }

    fn paint_operation(&mut self, operation: PaintOperation, map: Option<&PaintMap>) {
        let frame = &mut self.rendered_frame;
        match (operation, map) {
            (PaintOperation::Primitive(mut primitive), map) => {
                if let Some(map) = map {
                    primitive.map_paint(map);
                }
                frame.insert_primitive(primitive);
            }
            (PaintOperation::AnimatedSprite(sprite, animation), None) => {
                frame.insert_animated_sprite(sprite, animation)
            }
            (PaintOperation::AnimatedSprite(sprite, _), Some(map)) => {
                let mut primitive = Primitive::from(sprite);
                primitive.map_paint(map);
                frame.insert_primitive(primitive);
            }
            (PaintOperation::StartLayer | PaintOperation::FlatLayer(_), _) => frame.push_layer(),
            (PaintOperation::EndLayer, _) => frame.pop_layer(),
            (PaintOperation::Child(()), _) => {}
        }
    }

    /// None when `transform` changes nothing.
    fn paint_map(&self, transform: PaintTransform) -> Option<PaintMap> {
        let scale = transform.scale;
        let offset = transform.offset.scale(self.scale_factor);
        let offset = if scale == 1.0 {
            offset.map(|value| value.round())
        } else {
            let origin = transform.origin.scale(self.scale_factor);
            point(
                origin.x * (1.0 - scale) + offset.x,
                origin.y * (1.0 - scale) + offset.y,
            )
        };
        if scale == 1.0 && offset.x.0 == 0.0 && offset.y.0 == 0.0 && transform.opacity >= 1.0 {
            return None;
        }
        Some(PaintMap {
            scale,
            offset,
            opacity: transform.opacity,
            clip: self.snapped_content_mask().bounds,
        })
    }

    fn resident_image_tile(&self, key: ImageTileKey) -> Option<(RenderImageParams, AtlasTile)> {
        let params = self.image_atlas_cache.resident_params(key)?;
        let tile = self
            .sprite_atlas
            .get_or_insert_with(AtlasKey::from(params), &mut || Ok(None))
            .ok()
            .flatten()?;
        Some((params, tile))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Bounds, ContentMask, Corners, RenderImage, TestAppContext, canvas, fill, prelude::*, px,
        rgb, size,
    };
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    /// Paints with whatever closure the test puts in, on the full window.
    struct Stage(Rc<RefCell<Box<dyn FnMut(&mut Window)>>>);

    impl Render for Stage {
        fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
            let paint = self.0.clone();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| (paint.borrow_mut())(window),
            )
            .size_full()
        }
    }

    fn stage(
        cx: &mut TestAppContext,
    ) -> (
        Rc<RefCell<Box<dyn FnMut(&mut Window)>>>,
        crate::VisualTestContext,
    ) {
        let paint: Rc<RefCell<Box<dyn FnMut(&mut Window)>>> =
            Rc::new(RefCell::new(Box::new(|_: &mut Window| {})));
        let (_, cx) = cx.add_window_view({
            let paint = paint.clone();
            move |_, _| Stage(paint)
        });
        (paint, cx)
    }

    fn paint_through(
        window: &mut Window,
        transform: PaintTransform,
        f: impl FnOnce(&mut Window),
    ) -> PaintSnapshot {
        let snapshot = window.capture_paint(f).1;
        assert!(window.paint_snapshot(&snapshot, transform));
        snapshot
    }

    fn draw(cx: &mut crate::VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx)
        });
    }

    fn square() -> Bounds<Pixels> {
        Bounds::new(point(px(10.), px(20.)), size(px(40.), px(40.)))
    }

    fn image() -> Arc<RenderImage> {
        let buffer = image::ImageBuffer::from_pixel(8, 8, image::Rgba([1, 2, 3, 255]));
        Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
    }

    fn paint_image(window: &mut Window, image: &Arc<RenderImage>) {
        window
            .paint_image(
                square(),
                square(),
                Corners::default(),
                image.clone(),
                0,
                false,
            )
            .unwrap();
    }

    #[gpui::test]
    fn a_transform_scales_moves_and_fades_what_was_captured(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        *paint.borrow_mut() = Box::new(|window| {
            let transform = PaintTransform {
                scale: 0.5,
                origin: point(px(10.), px(20.)),
                offset: point(px(4.), px(0.)),
                opacity: 0.5,
            };
            paint_through(window, transform, |window| {
                window.paint_quad(fill(square(), rgb(0xff0000)).corner_radii(px(8.)));
            });
            window.paint_quad(fill(square(), rgb(0x00ff00)));
        });
        draw(cx);
        cx.update(|window, _| {
            let scale = window.scale_factor();
            // (a rounded quad is painted as its inside and four strips, each the whole quad behind a mask)
            let (plain, small): (Vec<&crate::Quad>, Vec<&crate::Quad>) = window
                .rendered_frame
                .scene
                .quads
                .iter()
                .partition(|quad| quad.background.solid.a == 1.);
            let expected =
                Bounds::new(point(px(14.), px(20.)), size(px(20.), px(20.))).scale(scale);
            let mut covered = 0.;
            for quad in &small {
                assert_eq!(quad.bounds, expected);
                assert_eq!(quad.background.solid.a, 0.5);
                let mask = quad.content_mask.bounds;
                assert_eq!(mask, mask.intersect(&expected));
                covered += mask.size.width.0 * mask.size.height.0;
            }
            // (rounding aside: the thinnest seam a GPU can tell, 1/256 pixel along one side, is 0.16 here)
            let whole = expected.size.width.0 * expected.size.height.0;
            assert!(
                (covered - whole).abs() < 0.01,
                "the parts still cover the whole shape once, with no seams: {covered} of {whole}"
            );
            assert!(
                small
                    .iter()
                    .any(|quad| quad.corner_radii.top_left.0 == 4. * scale)
            );
            let [plain] = plain[..] else {
                panic!("what is painted outside the capture stays as it is");
            };
            assert_eq!(plain.bounds, square().scale(scale));
        });
    }

    /// What a renderer that keeps the last frame has to draw again when a region moves, grows, fades
    /// and goes: the place it had and the place it has, and nothing when it stays.
    #[gpui::test]
    fn a_transformed_region_is_drawn_again_where_it_was_and_where_it_is(cx: &mut TestAppContext) {
        use crate::{SceneChange, SceneChanges};

        let (paint, ref mut cx) = stage(cx);
        let transform = Rc::new(std::cell::Cell::new(None));
        *paint.borrow_mut() = Box::new({
            let (transform, image) = (transform.clone(), image());
            move |window| {
                window.paint_quad(fill(
                    Bounds::new(point(px(0.), px(0.)), size(px(300.), px(300.))),
                    rgb(0xffffff),
                ));
                if let Some(transform) = transform.get() {
                    paint_through(window, transform, |window| {
                        window.paint_quad(fill(square(), rgb(0xff0000)).corner_radii(px(8.)));
                        paint_image(window, &image);
                    });
                }
            }
        });
        let at = |scale: f32, x: f32, opacity: f32| PaintTransform {
            scale,
            origin: square().origin,
            offset: point(px(x), px(0.)),
            opacity,
        };
        let place = |transform: PaintTransform| {
            Bounds::new(
                square().origin + transform.offset,
                square().size.map(|side| side * transform.scale),
            )
        };
        let mut changes = SceneChanges::default();
        draw(cx);
        cx.update(|window, _| changes.note(&window.rendered_frame.scene));
        let mut before = None;
        for now in [
            Some(at(1., 0., 1.)),
            Some(at(1.5, 0., 1.)),
            Some(at(0.5, 80., 1.)),
            Some(at(0.5, 80., 0.5)),
            Some(at(1., 80., 0.5)),
            None,
        ] {
            transform.set(now);
            draw(cx);
            let (change, factor) = cx.update(|window, _| {
                (
                    changes.note(&window.rendered_frame.scene),
                    window.scale_factor(),
                )
            });
            let expected = [before, now]
                .into_iter()
                .flatten()
                .map(|transform| place(transform).scale(factor))
                .reduce(|a, b| a.union(&b))
                .unwrap();
            assert_eq!(
                change,
                SceneChange::Within(expected),
                "{before:?} to {now:?}"
            );
            draw(cx);
            let still = cx.update(|window, _| changes.note(&window.rendered_frame.scene));
            assert_eq!(still, SceneChange::Nothing, "{now:?} once more");
            before = now;
        }
    }

    /// The runs of device pixels of `color` that are left to see along a line across the window, at
    /// `at` on the other axis, once all the quads are painted one over the other.
    fn runs(window: &Window, color: crate::Rgba, across: bool, at: f32) -> Vec<usize> {
        let axis = |point: crate::Point<crate::ScaledPixels>, along: bool| {
            if along == across {
                point.x.0
            } else {
                point.y.0
            }
        };
        let mut seen = vec![None; 600];
        for quad in &window.rendered_frame.scene.quads {
            let area = quad.bounds.intersect(&quad.content_mask.bounds);
            let (from, to) = (area.origin, area.bottom_right());
            if at < axis(from, false) || at >= axis(to, false) {
                continue;
            }
            let (start, end) = (
                axis(quad.bounds.origin, true),
                axis(quad.bounds.bottom_right(), true),
            );
            let widths = quad.border_widths;
            let (near, far) = if across {
                (widths.left.0, widths.right.0)
            } else {
                (widths.top.0, widths.bottom.0)
            };
            for (pixel, seen) in seen.iter_mut().enumerate() {
                let center = pixel as f32 + 0.5;
                if center < axis(from, true) || center >= axis(to, true) {
                    continue;
                }
                *seen = Some(if center < start + near || center >= end - far {
                    quad.border_color
                } else {
                    quad.background.solid
                });
            }
        }
        let color = Some(crate::Hsla::from(color));
        seen.chunk_by(|a, b| a == b)
            .filter(|run| run[0] == color)
            .map(|run| run.len())
            .collect()
    }

    #[gpui::test]
    fn thin_lines_keep_their_thickness_at_every_step_of_a_zoom(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        let step = Rc::new(std::cell::Cell::new((0., 0)));
        let (row, line) = (rgb(0x202020), rgb(0x0000ff));
        *paint.borrow_mut() = Box::new({
            let step = step.clone();
            move |window| {
                let (scale, thick) = step.get();
                let transform = PaintTransform {
                    scale,
                    origin: point(px(60. + scale * 7.3), px(77. - scale * 3.1)),
                    ..Default::default()
                };
                let thick = px(thick as f32 / window.scale_factor());
                let area =
                    |x: f32, y: f32| Bounds::new(point(px(x), px(y)), size(px(40.), px(20.)));
                paint_through(window, transform, |window| {
                    // two rows of a list with a line under each: the second row is painted over the first
                    for y in [20., 40.] {
                        let row_bounds = area(10., y);
                        window.paint_quad(fill(row_bounds, row));
                        let under = Bounds::from_corners(
                            point(row_bounds.left(), row_bounds.bottom() - thick),
                            row_bounds.bottom_right(),
                        );
                        window.paint_quad(fill(under, line));
                    }
                    // lines along all the edges of what clips them
                    let clip = area(60., 20.);
                    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                        for (from, to) in [
                            (clip.origin, point(clip.right(), clip.top() + thick)),
                            (
                                point(clip.left(), clip.bottom() - thick),
                                clip.bottom_right(),
                            ),
                            (clip.origin, point(clip.left() + thick, clip.bottom())),
                            (point(clip.right() - thick, clip.top()), clip.bottom_right()),
                        ] {
                            window.paint_quad(fill(Bounds::from_corners(from, to), line));
                        }
                    });
                    // a border around round corners and one around square ones
                    for (y, radius) in [(70., px(6.)), (100., px(0.))] {
                        window.paint_quad(crate::quad(
                            area(10., y),
                            radius,
                            row,
                            thick,
                            line,
                            Default::default(),
                        ));
                    }
                });
            }
        });
        // (never 1, which changes nothing)
        let scales = (0..100)
            .map(|at| 0.851 + at as f32 * 0.003)
            .chain((0..30).map(|at| 0.3 + at as f32 * 0.018));
        for scale in scales {
            for thick in [1, 2] {
                step.set((scale, thick));
                draw(cx);
                cx.update(|window, _| {
                    let factor = window.scale_factor();
                    let place = |x: f32, y: f32| {
                        let (from_x, from_y) = (60. + scale * 7.3, 77. - scale * 3.1);
                        (
                            (from_x + (x - from_x) * scale) * factor,
                            (from_y + (y - from_y) * scale) * factor,
                        )
                    };
                    let whole = (thick as f32 * scale).round().max(1.) as usize;
                    let two = vec![whole; 2];
                    let what = format!("{thick} pixels at {scale}");
                    assert_eq!(
                        runs(window, line, false, place(30., 0.).0),
                        [&two[..], &two, &two].concat(),
                        "down the rows and the borders, {what}"
                    );
                    assert_eq!(
                        runs(window, line, false, place(80., 0.).0),
                        two,
                        "down the clipped lines, {what}"
                    );
                    assert_eq!(
                        runs(window, line, true, place(0., 80.).1),
                        two,
                        "across the round border, {what}"
                    );
                    assert_eq!(
                        runs(window, line, true, place(0., 110.).1),
                        two,
                        "across the square border, {what}"
                    );
                    // (the row's own line is far from here)
                    assert_eq!(
                        runs(window, line, true, place(0., 30.).1),
                        two,
                        "across the clipped lines, {what}"
                    );
                });
            }
        }
    }

    #[gpui::test]
    fn a_circle_stays_within_its_own_roundness(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        let scale = Rc::new(std::cell::Cell::new(1.));
        *paint.borrow_mut() = Box::new({
            let scale = scale.clone();
            move |window| {
                let transform = PaintTransform {
                    scale: scale.get(),
                    ..Default::default()
                };
                let dot = Bounds::new(point(px(33.), px(47.)), size(px(8.), px(8.)));
                paint_through(window, transform, |window| {
                    window.paint_quad(fill(dot, rgb(0xff0000)).corner_radii(px(4.)));
                });
            }
        });
        for at in 0..60 {
            scale.set(0.853 + at as f32 * 0.005);
            draw(cx);
            cx.update(|window, _| {
                for quad in &window.rendered_frame.scene.quads {
                    let side = quad.bounds.size.width.min(quad.bounds.size.height);
                    assert!(quad.corner_radii.top_left.0 <= side.0 / 2.);
                }
            });
        }
    }

    #[gpui::test]
    fn nothing_is_drawn_at_scale_zero_or_with_numbers_that_are_not(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        let drawn = Rc::new(RefCell::new(Vec::new()));
        *paint.borrow_mut() = Box::new({
            let drawn = drawn.clone();
            move |window| {
                let picture = window
                    .capture_paint(|window| window.paint_quad(fill(square(), rgb(0xff0000))))
                    .1;
                let plain = PaintTransform::default();
                let nowhere = point(px(f32::NAN), px(0.));
                *drawn.borrow_mut() = [
                    PaintTransform { scale: 0., ..plain },
                    PaintTransform {
                        scale: -1.,
                        ..plain
                    },
                    PaintTransform {
                        scale: f32::NAN,
                        ..plain
                    },
                    PaintTransform {
                        scale: f32::INFINITY,
                        ..plain
                    },
                    PaintTransform {
                        origin: nowhere,
                        ..plain
                    },
                    PaintTransform {
                        offset: nowhere,
                        ..plain
                    },
                    PaintTransform {
                        opacity: f32::NAN,
                        ..plain
                    },
                ]
                .map(|transform| window.paint_snapshot(&picture, transform))
                .to_vec();
            }
        });
        draw(cx);
        assert_eq!(
            *drawn.borrow(),
            [true, true, false, false, false, false, false]
        );
        cx.update(|window, _| assert!(window.rendered_frame.scene.quads.is_empty()));
    }

    #[gpui::test]
    fn the_mask_inside_scales_and_the_one_outside_does_not(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        let outer = Bounds::new(point(px(0.), px(0.)), size(px(60.), px(60.)));
        let inner = Bounds::new(point(px(0.), px(0.)), size(px(20.), px(50.)));
        *paint.borrow_mut() = Box::new(move |window| {
            window.with_content_mask(Some(ContentMask { bounds: outer }), |window| {
                let transform = PaintTransform {
                    scale: 2.,
                    ..Default::default()
                };
                paint_through(window, transform, |window| {
                    window.with_content_mask(Some(ContentMask { bounds: inner }), |window| {
                        window.paint_quad(fill(square(), rgb(0xff0000)));
                    });
                });
            });
        });
        draw(cx);
        cx.update(|window, _| {
            let mask = window.rendered_frame.scene.quads[0].content_mask.bounds;
            let expected = Bounds::new(point(px(0.), px(0.)), size(px(40.), px(60.)));
            assert_eq!(mask, expected.scale(window.scale_factor()));
        });
    }

    #[gpui::test]
    fn a_snapshot_paints_again_what_is_gone_as_it_was_captured(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        let kept: Rc<RefCell<Option<PaintSnapshot>>> = Rc::default();
        *paint.borrow_mut() = Box::new({
            let kept = kept.clone();
            move |window| {
                let transform = PaintTransform {
                    opacity: 0.5,
                    ..Default::default()
                };
                *kept.borrow_mut() = Some(paint_through(window, transform, |window| {
                    window.paint_layer(|window| {
                        window.paint_quad(fill(square(), rgb(0xff0000)));
                    });
                }));
            }
        });
        draw(cx);
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.quads.len(), 1);
            assert_eq!(window.rendered_frame.scene.quads[0].background.solid.a, 0.5);
        });
        *paint.borrow_mut() = Box::new({
            let kept = kept.clone();
            move |window| {
                let kept = kept.borrow();
                assert!(window.paint_snapshot(kept.as_ref().unwrap(), Default::default()));
            }
        });
        draw(cx);
        cx.update(|window, _| {
            let quads = &window.rendered_frame.scene.quads;
            assert_eq!(quads.len(), 1);
            assert_eq!(
                quads[0].background.solid.a, 1.,
                "the first transform is not kept in it"
            );
        });
    }

    #[gpui::test]
    fn an_image_dropped_meanwhile_stays_until_the_snapshot_is_done(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        let old = image();
        let id = old.id;
        let kept: Rc<RefCell<Option<PaintSnapshot>>> = Rc::default();
        *paint.borrow_mut() = Box::new({
            let (kept, old) = (kept.clone(), old.clone());
            move |window| {
                *kept.borrow_mut() = Some(paint_through(window, Default::default(), |window| {
                    paint_image(window, &old)
                }));
            }
        });
        draw(cx);
        let tile = cx.update(|window, _| window.rendered_frame.scene.polychrome_sprites[0].tile);

        // the folder is left: its picture is dropped, and new ones ask for room
        let new = image();
        *paint.borrow_mut() = Box::new({
            let (kept, new) = (kept.clone(), new.clone());
            move |window| {
                if let Some(snapshot) = kept.borrow().as_ref() {
                    assert!(window.paint_snapshot(snapshot, Default::default()));
                }
                paint_image(window, &new);
            }
        });
        cx.update(|window, _| window.drop_image(old.clone()).unwrap());
        drop(old);
        for _ in 0..3 {
            draw(cx);
            cx.update(|window, _| {
                let sprites = &window.rendered_frame.scene.polychrome_sprites;
                assert_eq!(sprites.len(), 2);
                assert_eq!(
                    sprites.iter().filter(|sprite| sprite.tile == tile).count(),
                    1
                );
                assert!(window.has_image_frame_atlas_entry(id, 0));
            });
        }
        kept.borrow_mut().take();
        draw(cx);
        cx.update(|window, _| assert!(!window.has_image_frame_atlas_entry(id, 0)));
    }

    #[gpui::test]
    fn a_snapshot_not_painted_for_a_while_leaves_out_an_image_that_is_gone(
        cx: &mut TestAppContext,
    ) {
        let (paint, ref mut cx) = stage(cx);
        let old = image();
        let kept: Rc<RefCell<Option<PaintSnapshot>>> = Rc::default();
        *paint.borrow_mut() = Box::new({
            let (kept, old) = (kept.clone(), old.clone());
            move |window| {
                let snapshot = paint_through(window, Default::default(), |window| {
                    window.paint_quad(fill(square(), rgb(0xff0000)));
                    // whole, and cropped as `ObjectFit::Cover` does it
                    paint_image(window, &old);
                    let wider = Bounds::new(square().origin, size(px(80.), px(40.)));
                    window
                        .paint_image(square(), wider, Corners::default(), old.clone(), 0, false)
                        .unwrap();
                });
                *kept.borrow_mut() = Some(snapshot);
            }
        });
        draw(cx);
        *paint.borrow_mut() = Box::new(|_| {});
        draw(cx);
        cx.update(|window, _| window.drop_image(old.clone()).unwrap());
        // its place in the atlas goes to another picture
        let new = image();
        *paint.borrow_mut() = Box::new({
            let kept = kept.clone();
            move |window| {
                paint_image(window, &new);
                let kept = kept.borrow();
                assert!(window.paint_snapshot(kept.as_ref().unwrap(), Default::default()));
            }
        });
        draw(cx);
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.quads.len(), 1);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 1);
        });
    }

    #[gpui::test]
    fn a_snapshot_is_done_when_a_glyph_has_left_the_atlas(cx: &mut TestAppContext) {
        let (paint, ref mut cx) = stage(cx);
        let glyph = AtlasKey::from(crate::RenderGlyphParams {
            font_id: crate::FontId(0),
            glyph_id: crate::GlyphId(0),
            font_size: px(16.),
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji: false,
            subpixel_rendering: false,
            dilation: 0,
        });
        cx.update(|window, _| {
            window
                .sprite_atlas
                .get_or_insert_with(glyph, &mut || {
                    Ok(Some((
                        size(crate::DevicePixels(1), crate::DevicePixels(1)),
                        std::borrow::Cow::Borrowed(&[0]),
                    )))
                })
                .unwrap();
        });
        let kept: Rc<RefCell<Option<PaintSnapshot>>> = Rc::default();
        let painted = Rc::new(std::cell::Cell::new(None));
        *paint.borrow_mut() = Box::new({
            let (kept, painted) = (kept.clone(), painted.clone());
            move |window| {
                let mut kept = kept.borrow_mut();
                match kept.as_ref() {
                    Some(kept) => {
                        painted.set(Some(window.paint_snapshot(kept, Default::default())))
                    }
                    None => {
                        *kept = Some(paint_through(window, Default::default(), |window| {
                            window.paint_quad(fill(square(), rgb(0xff0000)));
                        }))
                    }
                }
            }
        });
        draw(cx);
        draw(cx);
        assert_eq!(painted.get(), Some(true));
        // (as a lost device does it)
        cx.update(|window, _| window.sprite_atlas.remove_where(&mut |_| true));
        draw(cx);
        assert_eq!(painted.get(), Some(false));
        cx.update(|window, _| assert!(window.rendered_frame.scene.quads.is_empty()));
    }

    #[gpui::test]
    fn a_snapshot_draws_nothing_in_another_window(cx: &mut TestAppContext) {
        let kept: Rc<RefCell<Option<PaintSnapshot>>> = Rc::default();
        let (paint, mut first) = stage(cx);
        *paint.borrow_mut() = Box::new({
            let kept = kept.clone();
            move |window| {
                *kept.borrow_mut() = Some(paint_through(window, Default::default(), |window| {
                    window.paint_quad(fill(square(), rgb(0xff0000)));
                }));
            }
        });
        draw(&mut first);
        let (paint, mut second) = stage(cx);
        *paint.borrow_mut() = Box::new(move |window| {
            let kept = kept.borrow();
            assert!(!window.paint_snapshot(kept.as_ref().unwrap(), Default::default()));
        });
        draw(&mut second);
        second.update(|window, _| assert!(window.rendered_frame.scene.quads.is_empty()));
    }

    /// A view that paints one image, to be painted from its cache.
    struct Picture(Arc<RenderImage>, Rc<std::cell::Cell<usize>>);

    impl Render for Picture {
        fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
            self.1.set(self.1.get() + 1);
            let image = self.0.clone();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| paint_image(window, &image),
            )
            .size_full()
        }
    }

    /// Paints `child` through a capture inside a capture, and keeps the outer one.
    struct Nested {
        child: Option<crate::AnyElement>,
        kept: Rc<RefCell<Option<PaintSnapshot>>>,
    }

    impl IntoElement for Nested {
        type Element = crate::AnyElement;
        fn into_element(self) -> crate::AnyElement {
            let kept = self.kept;
            let child = Rc::new(RefCell::new(self.child.unwrap()));
            let painted = child.clone();
            canvas(
                move |bounds, window, cx| {
                    child.borrow_mut().prepaint_as_root(
                        bounds.origin,
                        bounds.size.into(),
                        window,
                        cx,
                    )
                },
                move |_, _, window, cx| {
                    let outer = paint_through(window, Default::default(), |window| {
                        paint_through(window, Default::default(), |window| {
                            painted.borrow_mut().paint(window, cx)
                        });
                    });
                    *kept.borrow_mut() = Some(outer);
                },
            )
            .size_full()
            .into_any_element()
        }
    }

    struct Folder {
        picture: crate::Entity<Picture>,
        kept: Rc<RefCell<Option<PaintSnapshot>>>,
    }

    impl Render for Folder {
        fn render(&mut self, _: &mut Window, _: &mut crate::Context<Self>) -> impl IntoElement {
            Nested {
                child: Some(
                    self.picture
                        .clone()
                        .cached(crate::StyleRefinement::default().size(px(100.)))
                        .into_any_element(),
                ),
                kept: self.kept.clone(),
            }
        }
    }

    #[gpui::test]
    fn a_capture_inside_a_capture_knows_the_images_of_cached_views(cx: &mut TestAppContext) {
        let kept: Rc<RefCell<Option<PaintSnapshot>>> = Rc::default();
        let renders = Rc::new(std::cell::Cell::new(0));
        let (folder, ref mut cx) = cx.add_window_view({
            let (kept, renders) = (kept.clone(), renders.clone());
            move |_, cx| Folder {
                picture: cx.new(|_| Picture(image(), renders)),
                kept,
            }
        });
        for from_cache in [false, true] {
            if from_cache {
                folder.update(cx, |_, cx| cx.notify());
            }
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 1);
            });
            assert_eq!(kept.borrow().as_ref().unwrap().images.len(), 1);
        }
        assert_eq!(renders.get(), 1, "the second time it came from its cache");
    }
}
