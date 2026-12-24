//! The colors programs ask for by name or number, in the look the app has.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Hsla, Rgba};

/// Black, red, green, yellow, blue, magenta, cyan and white, and after them
/// the brighter ones, on the dark look and on the light one.
const DARK: [u32; 16] = [
    0x3a3a3a, 0xef7a72, 0x8cc592, 0xd9b871, 0x86aee0, 0xc6a3d4, 0x7cc3c9, 0xc4c4c4, //
    0x8c8c8c, 0xff9d96, 0xa9dcae, 0xf0d496, 0xa9c9f2, 0xdcc0e8, 0xa0dde2, 0xffffff,
];
const LIGHT: [u32; 16] = [
    0x2e2e2e, 0xbf2f27, 0x1a6f38, 0x7a5200, 0x2d5d9c, 0x7b3f92, 0x0e6a73, 0x4f4f4f, //
    0x6b6b6b, 0xa8231c, 0x125c2c, 0x694600, 0x1f4d8a, 0x69307f, 0x075a62, 0x000000,
];

/// How much text has to stand out, as all other text of the app does.
const CONTRAST: f64 = 4.5;

#[derive(Clone, Copy)]
pub struct Palette {
    named: [u32; 16],
    pub front: Rgb,
    pub back: Rgb,
    pub cursor: Rgb,
    /// Over what is selected, which shows through.
    pub selection: Hsla,
}

impl Palette {
    pub fn new(cx: &App) -> Self {
        let theme = cx.theme();
        Self {
            named: if theme.is_dark() { DARK } else { LIGHT },
            front: rgb(theme.foreground),
            back: rgb(theme.background),
            cursor: rgb(theme.caret),
            selection: theme.selection,
        }
    }

    /// The color of this number: the named ones, a cube, greys, and then
    /// those that text, what is under it and the cursor have.
    pub fn at(&self, number: usize) -> Rgb {
        const DIM: usize = NamedColor::DimBlack as usize;
        match number {
            0..16 => hex(self.named[number]),
            16..232 => {
                let part = |unit: usize| match (number - 16) / unit % 6 {
                    0 => 0,
                    step => 55 + 40 * step as u8,
                };
                Rgb {
                    r: part(36),
                    g: part(6),
                    b: part(1),
                }
            }
            232..256 => {
                let grey = 8 + 10 * (number - 232) as u8;
                Rgb {
                    r: grey,
                    g: grey,
                    b: grey,
                }
            }
            257 => self.back,
            258 => self.cursor,
            // What is dim is so by how it is drawn.
            DIM..267 => hex(self.named[number - DIM]),
            256 | 267.. => self.front,
        }
    }

    /// What a cell asks for, with what programs `set` some colors to.
    pub fn of(&self, color: Color, set: &Colors) -> Rgb {
        let number = match color {
            Color::Spec(color) => return color,
            Color::Indexed(number) => usize::from(number),
            Color::Named(name) => name as usize,
        };
        set[number].unwrap_or_else(|| self.at(number))
    }
}

/// `front` as text on `back`: itself, or if it could hardly be read, just so
/// much lighter or darker that it can. Programs pick colors for the dark or
/// for the light, and cannot know which this is.
pub fn readable(front: Rgb, back: Rgb) -> Rgb {
    // The same is not meant to be seen.
    if front == back || front.contrast(back) >= CONTRAST {
        return front;
    }
    let (white, black) = (hex(0xffffff), hex(0));
    let end = match back.contrast(white) > back.contrast(black) {
        true => white,
        false => black,
    };
    let steps = (1..10).map(|step| mix(front, end, step as f32 / 10.));
    let mut enough = steps.filter(|color| color.contrast(back) >= CONTRAST);
    enough.next().unwrap_or(end)
}

/// `one` with this much of `other` in it, from none at 0 to all at 1.
pub fn mix(one: Rgb, other: Rgb, much: f32) -> Rgb {
    let part = |one: u8, other: u8| {
        let (one, other) = (f32::from(one), f32::from(other));
        (one + (other - one) * much).round() as u8
    };
    Rgb {
        r: part(one.r, other.r),
        g: part(one.g, other.g),
        b: part(one.b, other.b),
    }
}

fn hex(color: u32) -> Rgb {
    let [_, r, g, b] = color.to_be_bytes();
    Rgb { r, g, b }
}

fn rgb(color: Hsla) -> Rgb {
    let color = Rgba::from(color);
    let part = |part: f32| (part * 255.).round() as u8;
    Rgb {
        r: part(color.r),
        g: part(color.g),
        b: part(color.b),
    }
}

/// The same color for the window.
pub fn shown(color: Rgb) -> Hsla {
    let part = |part: u8| f32::from(part) / 255.;
    Rgba {
        r: part(color.r),
        g: part(color.g),
        b: part(color.b),
        a: 1.,
    }
    .into()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The two looks, as `theme.json` has them.
    pub fn looks() -> [Palette; 2] {
        let look = |named, front, back| Palette {
            named,
            front: hex(front),
            back: hex(back),
            cursor: hex(front),
            selection: Hsla::default(),
        };
        [
            look(DARK, 0xededed, 0x121212),
            look(LIGHT, 0x1b1b1b, 0xffffff),
        ]
    }

    #[test]
    fn named_colors_are_readable_as_they_are() {
        for look in looks() {
            for number in 0..16 {
                // Black is for what is under text, where all is dark.
                if look.named == DARK && number == 0 {
                    continue;
                }
                let contrast = look.at(number).contrast(look.back);
                assert!(contrast >= CONTRAST, "{number}: {contrast:.2}");
            }
        }
    }

    #[test]
    fn text_can_be_read_on_every_named_color() {
        for look in looks() {
            for number in 0..16 {
                let under = look.at(number);
                // None is one of these, which would be taken for hidden text.
                for front in [look.front, look.back] {
                    let contrast = readable(front, under).contrast(under);
                    assert!(contrast >= CONTRAST, "{number}: {contrast:.2}");
                }
            }
        }
    }

    #[test]
    fn numbers_past_the_names_are_a_cube_and_greys() {
        let [look, _] = looks();
        assert_eq!(look.at(16), hex(0));
        assert_eq!(look.at(67), hex(0x5f87af));
        assert_eq!(look.at(196), hex(0xff0000));
        assert_eq!(look.at(231), hex(0xffffff));
        assert_eq!(look.at(232), hex(0x080808));
        assert_eq!(look.at(255), hex(0xeeeeee));
    }

    #[test]
    fn a_program_can_change_a_color() {
        let [look, _] = looks();
        let mut set = Colors::default();
        let red = Color::Named(NamedColor::Red);
        assert_eq!(look.of(red, &set), hex(DARK[1]));
        assert_eq!(
            look.of(Color::Named(NamedColor::DimRed), &set),
            hex(DARK[1])
        );
        let front = Color::Named(NamedColor::Foreground);
        assert_eq!(look.of(front, &set), look.front);
        set[NamedColor::Red] = Some(hex(0x123456));
        assert_eq!(look.of(red, &set), hex(0x123456));
        assert_eq!(look.of(Color::Indexed(1), &set), hex(0x123456));
    }

    #[test]
    fn text_can_be_read_on_whatever_a_program_puts_it() {
        // What can be read stays as it is, and so does what is hidden.
        let red = hex(0xbf2f27);
        assert_eq!(readable(red, hex(0xffffff)), red);
        assert_eq!(readable(red, red), red);
        // The light look's white is grey, which is lost on its red.
        for (front, back) in [
            (hex(0x4f4f4f), red),
            (hex(0x999999), hex(0xffffff)),
            (hex(0x303030), hex(0x121212)),
            (hex(0x8080ff), hex(0x7f7f7f)),
        ] {
            let better = readable(front, back);
            assert_ne!(better, front);
            assert!(better.contrast(back) >= CONTRAST, "{front:?} on {back:?}");
        }
    }
}
