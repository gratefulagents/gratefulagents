//! The light round a run at work. Two lights run clockwise along the inside
//! of the window's edge, and of the message box's, opposite each other.
//!
//! GPUI moves them in the picture it already has, right before it shows it
//! again. So the window is not drawn again for them, however much is in it,
//! except while they come up or go out.

use std::f32::consts::FRAC_PI_2;
use std::time::Duration;

use gpui_kit::base::{Transition, TransitionState};
use gpui_kit::*;

/// How long a light takes to where the other one was: half way round.
const HALF: Duration = Duration::from_secs(5);
/// How long they take to come up, or to go out.
const FADE: Duration = Duration::from_millis(700);

/// The size of `light.svg`: along an edge, and inward from it. It holds as
/// many lights in a row, as far apart as they are on the way round.
const DRAWN: Size<Pixels> = size(px(192.), px(16.));
const LIGHTS: f32 = 3.;

/// How far the light is up, and in what color.
#[derive(Default)]
pub struct Light {
    /// Kept while it goes out.
    color: Hsla,
    fade: TransitionState<f32>,
    /// How far it is up, from 0 to 1, as last drawn.
    up: f32,
}

impl Light {
    /// Have it come up in `color`, or go out. For each time the window is drawn.
    pub fn turn(&mut self, color: Option<Hsla>, window: &mut Window, cx: &mut App) {
        let up = f32::from(color.is_some());
        let fade = Transition::new(FADE);
        self.up = self.fade.sample(up, fade, window, cx).value;
        self.color = color.unwrap_or(self.color);
    }

    /// What of it runs along the inside of the element this is put in: `deep`
    /// inward, and `bright` from 0 to 1 where it is brightest. Nothing once it
    /// is out.
    pub fn round(&self, bright: f32, deep: Pixels) -> Option<Div> {
        if self.up <= 0. {
            return None;
        }
        let color = self.color.opacity(self.up * bright);
        let strips = container_query(move |room, _, _| {
            let long = (room.width + room.height) * LIGHTS;
            let stretch = size(long / DRAWN.width, deep / DRAWN.height);
            let strips = strips(room, deep).map(|strip| {
                let at = |middle| {
                    Transformation::scale(stretch)
                        .with_rotation(radians(strip.quarters * FRAC_PI_2))
                        .with_translation(middle)
                };
                let slides = TimedTransformation::new(HALF)
                    .from(at(strip.from))
                    .to(at(strip.to))
                    .with_max_fps(30.);
                svg()
                    .path("light.svg")
                    .absolute()
                    .left(DRAWN.width / -2.)
                    .top(DRAWN.height / -2.)
                    .w(DRAWN.width)
                    .h(DRAWN.height)
                    .text_color(color)
                    .with_timed_transformation(slides)
            });
            div().size_full().children(strips)
        });
        Some(div().absolute().inset_0().overflow_hidden().child(strips))
    }
}

/// The light along one edge. The same strip lies along each, turned, and
/// slides from one light to the next, where it looks as it did.
struct Strip {
    quarters: f32,
    /// Where its middle goes in half a round.
    from: Point<Pixels>,
    to: Point<Pixels>,
}

/// The strips round something of `size`, `deep` inward, clockwise from the
/// top. Each goes on where the one before it ends.
fn strips(size: Size<Pixels>, deep: Pixels) -> [Strip; 4] {
    let (wide, high) = (size.width, size.height);
    let (half, mid) = (wide + high, deep / 2.);
    let strip = |quarters, from, to| Strip { quarters, from, to };
    [
        strip(0., point(px(0.), mid), point(half, mid)),
        strip(1., point(wide - mid, -wide), point(wide - mid, high)),
        strip(2., point(wide, high - mid), point(-high, high - mid)),
        strip(3., point(mid, half), point(mid, px(0.))),
    ]
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_2;

    use gpui_kit::{Pixels, Point, point, px, size};

    use super::{LIGHTS, Strip, strips};

    const WIDE: f32 = 1180.;
    const HIGH: f32 = 780.;
    const HALF: f32 = WIDE + HIGH;
    const DEEP: f32 = 56.;

    /// How far along `strip` and inward from its middle `at` is, `part` of
    /// the way through half a round.
    fn on(strip: &Strip, at: Point<Pixels>, part: f32) -> (f32, f32) {
        let middle = strip.from + (strip.to - strip.from) * part;
        let (x, y) = (f32::from(at.x - middle.x), f32::from(at.y - middle.y));
        let (sin, cos) = (strip.quarters * FRAC_PI_2).sin_cos();
        (x * cos + y * sin, y * cos - x * sin)
    }

    #[test]
    fn the_light_goes_round_without_a_gap_or_a_jump() {
        let strips = strips(size(px(WIDE), px(HIGH)), px(DEEP));
        // The corners, and how far round each is.
        let corners = [
            (0., point(px(0.), px(0.))),
            (WIDE, point(px(WIDE), px(0.))),
            (HALF, point(px(WIDE), px(HIGH))),
            (HALF + WIDE, point(px(0.), px(HIGH))),
            (HALF * 2., point(px(0.), px(0.))),
        ];
        for (edge, strip) in strips.iter().enumerate() {
            for (round, corner) in &corners[edge..=edge + 1] {
                for part in [0., 0.3, 1.] {
                    let (along, inward) = on(strip, *corner, part);
                    // Each place is lit as its way round says, whichever
                    // edge it is on, and as it was half a round ago.
                    let lights = (along - (round - part * HALF)) / HALF;
                    let off = lights - lights.round();
                    assert!(off.abs() < 1e-3, "edge {edge} at {part}: {off}");
                    assert!((inward + DEEP / 2.).abs() < 1e-2, "edge {edge}: {inward}");
                    assert!(along.abs() < HALF * LIGHTS / 2., "edge {edge}: {along}");
                }
            }
        }
    }
}
