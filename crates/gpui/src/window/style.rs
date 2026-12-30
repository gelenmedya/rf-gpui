#[cfg(debug_assertions)]
use crate::BorderStyle;
use crate::{App, Bounds, Edges, Fill, Hsla, Pixels, Style, Window, color::BackgroundTag, quad};

/// Use this struct for interfacing with the 'debug_below' styling from your own elements.
/// If a parent element has this style set on it, then this struct will be set as a global in
/// GPUI.
#[cfg(debug_assertions)]
pub struct DebugBelow;

#[cfg(debug_assertions)]
impl crate::Global for DebugBelow {}

impl Style {
    /// Paints the background of an element styled with this style.
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
        continuation: impl FnOnce(&mut Window, &mut App),
    ) {
        #[cfg(debug_assertions)]
        if self.debug_below {
            cx.set_global(DebugBelow)
        }

        #[cfg(debug_assertions)]
        if self.debug || cx.has_global::<DebugBelow>() {
            window.paint_quad(crate::outline(bounds, crate::red(), BorderStyle::default()));
        }

        let rem_size = window.rem_size();
        let corner_radii = self
            .corner_radii
            .to_pixels(rem_size)
            .clamp_radii_for_quad_size(bounds.size);

        window.paint_drop_shadows(bounds, corner_radii, &self.box_shadow);

        if let Some(blur) = self.backdrop_blur {
            window.paint_backdrop(bounds, corner_radii, blur);
        }

        let background_color = self.background.as_ref().and_then(Fill::color);
        if background_color.is_some_and(|color| !color.is_transparent()) {
            let mut border_color = match background_color {
                Some(color) => match color.tag {
                    BackgroundTag::Solid
                    | BackgroundTag::PatternSlash
                    | BackgroundTag::Checkerboard => color.solid,

                    BackgroundTag::LinearGradient => color
                        .colors
                        .first()
                        .map(|stop| stop.color)
                        .unwrap_or_default(),
                },
                None => Hsla::default(),
            };
            border_color.a = 0.;
            window.paint_quad(quad(
                bounds,
                corner_radii,
                background_color.unwrap_or_default(),
                Edges::default(),
                border_color,
                self.border_style,
            ));
        }

        window.paint_inset_shadows(bounds, corner_radii, &self.box_shadow);

        continuation(window, cx);

        if self.is_border_visible() {
            let border_widths = self.border_widths.to_pixels(rem_size);
            let mut background = self.border_color.unwrap_or_default();
            background.a = 0.;
            window.paint_quad(quad(
                bounds,
                corner_radii,
                background,
                border_widths,
                self.border_color.unwrap_or_default(),
                self.border_style,
            ));
        }

        #[cfg(debug_assertions)]
        if self.debug_below {
            cx.remove_global::<DebugBelow>();
        }
    }

    fn is_border_visible(&self) -> bool {
        self.border_color
            .is_some_and(|color| !color.is_transparent())
            && self.border_widths.any(|length| !length.is_zero())
    }
}

#[cfg(test)]
mod tests {
    use crate::{self as gpui, Styled as _, TestAppContext, div, point, px, size};

    #[gpui::test]
    fn backdrop_blur_paints_a_backdrop_and_no_blur_paints_none(cx: &mut TestAppContext) {
        let mut cx = cx.add_empty_window();
        for (blur, expected) in [(12., 1), (0., 0)] {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                div().size(px(40.)).rounded(px(8.)).backdrop_blur(px(blur))
            });
            cx.update(|window, _| {
                let backdrops = &window.rendered_frame.scene.backdrops;
                assert_eq!(backdrops.len(), expected, "blur {blur}");
                for backdrop in backdrops {
                    assert_eq!(backdrop.blur, blur * window.scale_factor());
                    assert_eq!(backdrop.opacity, 1.);
                    assert_eq!(backdrop.corner_radii.top_left.0, 8. * window.scale_factor());
                }
            });
        }
    }
}
