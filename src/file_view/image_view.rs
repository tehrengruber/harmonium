//! The tab an image is shown in: shrunk to fit at first, then zoomed with the
//! wheel or the buttons, moved by dragging, and back to fit with a
//! double-click or "Fit".

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    canvas, div, img, point, px, size, Bounds, ClickEvent, Context, CursorStyle, Image,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit,
    ParentElement as _, Pixels, Point, Render, ScrollEvent, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window,
};

use crate::{theme, ui};

/// Scales the view may be zoomed to, in screen pixels per image pixel.
const MIN_SCALE: f32 = 0.02;
const MAX_SCALE: f32 = 32.0;

/// What one step of the buttons multiplies the scale by.
const STEP: f32 = 1.25;

/// How strongly the wheel zooms, per pixel it scrolls: about 1.2× for a
/// notch of a mouse wheel.
const WHEEL_RATE: f32 = 0.001;

/// Where the image sits in the tab.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Placement {
    /// Shrunk to fit and centred, never enlarged: until the user zooms or
    /// moves it, and again after a double-click or "Fit".
    Fit,
    /// `scale` screen pixels per image pixel, the image's centre `pan` away
    /// from the viewport's.
    Free { scale: f32, pan: Point<f32> },
}

impl Placement {
    /// The scale and pan this placement comes to in `viewport`.
    fn resolve(self, image: Size<f32>, viewport: Size<f32>) -> (f32, Point<f32>) {
        match self {
            Self::Fit => (fit_scale(image, viewport), point(0., 0.)),
            Self::Free { scale, pan } => (scale, pan),
        }
    }

    /// Zoomed by `factor`, keeping the image point under `anchor` — relative
    /// to the viewport's centre — where it is.
    fn zoom(self, factor: f32, anchor: Point<f32>, image: Size<f32>, viewport: Size<f32>) -> Self {
        let (scale, pan) = self.resolve(image, viewport);
        let to = (scale * factor).clamp(MIN_SCALE, MAX_SCALE);
        let kept = to / scale;
        Self::Free {
            scale: to,
            pan: point(
                anchor.x - (anchor.x - pan.x) * kept,
                anchor.y - (anchor.y - pan.y) * kept,
            ),
        }
    }

    fn moved(self, by: Point<f32>, image: Size<f32>, viewport: Size<f32>) -> Self {
        let (scale, pan) = self.resolve(image, viewport);
        Self::Free {
            scale,
            pan: point(pan.x + by.x, pan.y + by.y),
        }
    }
}

/// The scale that shows all of `image` in `viewport`, but no larger than 1.
fn fit_scale(image: Size<f32>, viewport: Size<f32>) -> f32 {
    if image.width <= 0. || image.height <= 0. || viewport.width <= 0. || viewport.height <= 0. {
        return 1.;
    }
    (viewport.width / image.width)
        .min(viewport.height / image.height)
        .min(1.)
}

pub struct ImageView {
    path: String,
    image: Arc<Image>,
    /// Its size in pixels.
    natural: Size<f32>,
    placement: Placement,
    /// Where the pointer was at the last step of a drag, while one is going.
    dragging: Option<Point<Pixels>>,
    /// The viewport as last painted: what zooming and fitting measure by.
    viewport: Rc<Cell<Bounds<Pixels>>>,
}

impl ImageView {
    pub fn new(path: String, image: Arc<Image>, (width, height): (u32, u32)) -> Self {
        Self {
            path,
            image,
            natural: size(width as f32, height as f32),
            placement: Placement::Fit,
            dragging: None,
            viewport: Rc::new(Cell::new(Bounds::default())),
        }
    }

    fn viewport_size(&self) -> Size<f32> {
        let bounds = self.viewport.get();
        size(bounds.size.width.as_f32(), bounds.size.height.as_f32())
    }

    /// `position`, a window point, relative to the viewport's centre.
    fn from_centre(&self, position: Point<Pixels>) -> Point<f32> {
        let centre = self.viewport.get().center();
        point(
            (position.x - centre.x).as_f32(),
            (position.y - centre.y).as_f32(),
        )
    }

    fn zoom(&mut self, factor: f32, anchor: Point<f32>, cx: &mut Context<Self>) {
        self.placement = self
            .placement
            .zoom(factor, anchor, self.natural, self.viewport_size());
        cx.notify();
    }

    fn set(&mut self, placement: Placement, cx: &mut Context<Self>) {
        self.placement = placement;
        cx.notify();
    }

    fn scale(&self) -> f32 {
        self.placement.resolve(self.natural, self.viewport_size()).0
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let dy = event.delta.pixel_delta(px(16.)).y.as_f32();
        if dy != 0. {
            // Scrolling up (positive) zooms in.
            self.zoom(
                (dy * WHEEL_RATE).exp(),
                self.from_centre(event.position),
                cx,
            );
        }
    }

    fn on_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.click_count == 2 {
            // Between the whole image and its real pixels, around the pointer.
            self.dragging = None;
            if matches!(self.placement, Placement::Free { scale, .. } if scale == 1.) {
                self.set(Placement::Fit, cx);
            } else {
                let factor = 1. / self.scale();
                self.zoom(factor, self.from_centre(event.position), cx);
            }
            return;
        }
        self.dragging = Some(event.position);
        cx.notify();
    }

    fn on_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(last) = self.dragging else { return };
        if event.pressed_button != Some(MouseButton::Left) {
            // Released somewhere the up event did not reach.
            self.dragging = None;
            return cx.notify();
        }
        let by = point(
            (event.position.x - last.x).as_f32(),
            (event.position.y - last.y).as_f32(),
        );
        self.dragging = Some(event.position);
        self.placement = self.placement.moved(by, self.natural, self.viewport_size());
        cx.notify();
    }

    fn on_up(&mut self, cx: &mut Context<Self>) {
        if self.dragging.take().is_some() {
            cx.notify();
        }
    }

    fn button(
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_1p5()
            .rounded_sm()
            .cursor_pointer()
            .text_color(theme::fg_dim())
            .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| action(this, cx)))
            .child(label)
    }
}

impl Render for ImageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let percent = format!("{:.0}%", self.scale() * 100.);
        let header = div()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .text_xs()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::fg_dim())
                    .child(SharedString::from(self.path.clone())),
            )
            .child(div().text_color(theme::fg_dim()).child(percent))
            .child(Self::button("zoom-out", "−", cx, |this, cx| {
                this.zoom(1. / STEP, point(0., 0.), cx)
            }))
            .child(Self::button("zoom-in", "+", cx, |this, cx| {
                this.zoom(STEP, point(0., 0.), cx)
            }))
            .child(Self::button("zoom-fit", "Fit", cx, |this, cx| {
                this.set(Placement::Fit, cx)
            }))
            .child(Self::button("zoom-actual", "1:1", cx, |this, cx| {
                let factor = 1. / this.scale();
                this.zoom(factor, point(0., 0.), cx)
            }));

        let fallback = || {
            div()
                .text_color(theme::error())
                .child(ui::selectable(
                    "undecodable",
                    "This image could not be decoded.",
                ))
                .into_any_element()
        };
        let picture = match self.placement {
            // Laid out by the image element itself, so it follows the tab's
            // size without waiting for a measurement.
            Placement::Fit => img(self.image.clone())
                .size_full()
                .object_fit(ObjectFit::ScaleDown)
                .with_fallback(fallback)
                .into_any_element(),
            Placement::Free { scale, pan } => img(self.image.clone())
                .flex_none()
                .w(px(self.natural.width * scale))
                .h(px(self.natural.height * scale))
                // Centred by the flex box around it, then moved.
                .relative()
                .left(px(pan.x))
                .top(px(pan.y))
                .object_fit(ObjectFit::Contain)
                .with_fallback(fallback)
                .into_any_element(),
        };

        let viewport = self.viewport.clone();
        let cursor = if self.dragging.is_some() {
            CursorStyle::ClosedHand
        } else {
            CursorStyle::OpenHand
        };
        let stage = div()
            .id("image-stage")
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .cursor(cursor)
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_down))
            .on_mouse_move(cx.listener(Self::on_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.on_up(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.on_up(cx)),
            )
            .child(
                canvas(move |bounds, _, _| viewport.set(bounds), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(picture);

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::surface())
            .child(header)
            .child(stage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGE: Size<f32> = Size {
        width: 400.,
        height: 200.,
    };
    const VIEWPORT: Size<f32> = Size {
        width: 200.,
        height: 200.,
    };

    fn parts(placement: Placement) -> (f32, Point<f32>) {
        placement.resolve(IMAGE, VIEWPORT)
    }

    #[test]
    fn fitting_shrinks_but_never_enlarges() {
        assert_eq!(fit_scale(IMAGE, VIEWPORT), 0.5);
        assert_eq!(fit_scale(size(10., 10.), VIEWPORT), 1.);
        assert_eq!(fit_scale(IMAGE, size(0., 0.)), 1., "not measured yet");
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer_still() {
        let anchor = point(50., -20.);
        let zoomed = Placement::Fit.zoom(2., anchor, IMAGE, VIEWPORT);
        let (scale, pan) = parts(zoomed);
        assert_eq!(scale, 1.);
        // The image point under the anchor, before and after.
        let before = point((anchor.x - 0.) / 0.5, (anchor.y - 0.) / 0.5);
        let after = point((anchor.x - pan.x) / scale, (anchor.y - pan.y) / scale);
        assert_eq!(before, after);
    }

    #[test]
    fn zoom_is_bounded() {
        let far_in = Placement::Fit.zoom(1e6, point(0., 0.), IMAGE, VIEWPORT);
        assert_eq!(parts(far_in).0, MAX_SCALE);
        let far_out = Placement::Fit.zoom(1e-6, point(0., 0.), IMAGE, VIEWPORT);
        assert_eq!(parts(far_out).0, MIN_SCALE);
    }

    #[test]
    fn moving_from_fit_keeps_its_scale() {
        let moved = Placement::Fit.moved(point(10., -5.), IMAGE, VIEWPORT);
        assert_eq!(
            moved,
            Placement::Free {
                scale: 0.5,
                pan: point(10., -5.)
            }
        );
        let again = moved.moved(point(1., 1.), IMAGE, VIEWPORT);
        assert_eq!(parts(again).1, point(11., -4.));
    }
}
