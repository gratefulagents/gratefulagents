//! What the cells of a screen come to when they are drawn: pieces of text
//! that can be shaped as one, and what is filled under them.

use std::collections::HashMap;
use std::ops::Range;

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions as _, Indexed};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, point_to_viewport};
use alacritty_terminal::vte::ansi::{CursorShape, Rgb};
use gpui_kit::Hsla;

use super::blocks::{self, Part};
use super::colors::{Palette, mix, readable, shown};

/// How some text looks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub color: Hsla,
    pub bold: bool,
    pub italic: bool,
    pub struck: bool,
    /// The line under it: its color, and whether it is wavy.
    pub line: Option<(Hsla, bool)>,
}

/// Text in one row, from the column it starts in.
pub struct Piece {
    pub row: usize,
    pub columns: Range<usize>,
    /// Whether each letter takes one column, as those of the font do. One of
    /// another font is a piece of its own.
    pub even: bool,
    pub text: String,
    /// How it looks, each part with its length in bytes.
    pub looks: Vec<(usize, Look)>,
}

impl Piece {
    fn push(&mut self, letters: &str, look: Look) {
        self.text.push_str(letters);
        match self.looks.last_mut() {
            Some((length, last)) if *last == look => *length += letters.len(),
            _ => self.looks.push((letters.len(), look)),
        }
    }
}

/// Cells next to each other in a row, filled with one color.
#[derive(Debug, PartialEq)]
pub struct Filled {
    pub row: usize,
    pub columns: Range<usize>,
    pub color: Hsla,
}

/// A part of one cell, filled.
pub struct Block {
    pub row: usize,
    pub column: usize,
    pub part: Part,
    pub color: Hsla,
}

pub struct Cursor {
    pub row: usize,
    pub columns: Range<usize>,
    pub shape: CursorShape,
    pub color: Hsla,
}

#[derive(Default)]
pub struct Picture {
    pub filled: Vec<Filled>,
    /// What the user selected, over what is filled and under the text.
    pub selected: Vec<Filled>,
    pub cursor: Option<Cursor>,
    pub blocks: Vec<Block>,
    pub pieces: Vec<Piece>,
}

/// What `term` shows now, `active` if it is where the user types.
pub fn picture<T: EventListener>(term: &Term<T>, palette: &Palette, active: bool) -> Picture {
    let content = term.renderable_content();
    let mut picture = Picture::default();
    let place = point_to_viewport(content.display_offset, content.cursor.point);
    let place = place.filter(|at| at.line < term.screen_lines());
    let shape = content.cursor.shape;
    if let Some(at) = place.filter(|_| shape != CursorShape::Hidden) {
        let wide = term.grid()[content.cursor.point].flags;
        let wide = usize::from(wide.contains(Flags::WIDE_CHAR));
        picture.cursor = Some(Cursor {
            row: at.line,
            columns: at.column.0..at.column.0 + 1 + wide,
            // Elsewhere it only marks the place.
            shape: if active {
                shape
            } else {
                CursorShape::HollowBlock
            },
            color: shown(content.colors[258].unwrap_or(palette.cursor)),
        });
    }
    let solid = active && shape == CursorShape::Block;
    let mut piece: Option<Piece> = None;
    // Many cells look alike, and to make text readable takes a while.
    let mut made = HashMap::new();
    for Indexed { point, cell } in content.display_iter {
        let Some(at) = point_to_viewport(content.display_offset, point) else {
            continue;
        };
        let (row, column) = (at.line, at.column.0);
        let flags = cell.flags;
        let mut front = palette.of(cell.fg, content.colors);
        let mut back = palette.of(cell.bg, content.colors);
        if flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut front, &mut back);
        }
        if back != palette.back {
            fill(&mut picture.filled, row, column, shown(back));
        }
        if content.selection.is_some_and(|range| range.contains(point)) {
            fill(&mut picture.selected, row, column, palette.selection);
        }
        // What takes two columns is all in the first.
        let second = Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER;
        if flags.intersects(second | Flags::HIDDEN) {
            continue;
        }
        let letter = match cell.c {
            '\t' | '\0' => ' ',
            letter => letter,
        };
        let struck = flags.contains(Flags::STRIKEOUT);
        let lined = flags.intersects(Flags::ALL_UNDERLINES);
        if letter == ' ' && !struck && !lined {
            continue;
        }
        let color = if solid && point == content.cursor.point {
            shown(palette.back)
        } else {
            let dim = flags.contains(Flags::DIM);
            let drawn = is_drawn(letter);
            let key = [front.r, front.g, front.b, back.r, back.g, back.b];
            *made
                .entry((key, dim, drawn))
                .or_insert_with(|| shown(seen(front, back, dim, drawn)))
        };
        if let Some((parts, much)) = blocks::parts(letter) {
            let color = color.opacity(much);
            picture.blocks.extend(parts.into_iter().map(|part| Block {
                row,
                column,
                part,
                color,
            }));
            continue;
        }
        let look = Look {
            color,
            bold: flags.contains(Flags::BOLD),
            italic: flags.contains(Flags::ITALIC),
            struck,
            line: lined.then(|| {
                let line = cell.underline_color();
                let line = line.map(|line| shown(palette.of(line, content.colors)));
                (line.unwrap_or(color), flags.contains(Flags::UNDERCURL))
            }),
        };
        let wide = flags.contains(Flags::WIDE_CHAR);
        let marks = cell.zerowidth().unwrap_or_default();
        let even = !wide && marks.is_empty() && is_even(letter);
        let goes_on = |piece: &Piece| piece.even && even && piece.row == row;
        if !piece.as_ref().is_some_and(goes_on) {
            picture.pieces.extend(piece.take());
        }
        let piece = piece.get_or_insert_with(|| Piece {
            row,
            columns: column..column,
            even,
            text: String::new(),
            looks: Vec::new(),
        });
        // The blanks since the last letter have neither line nor color.
        if let Some((_, last)) = piece.looks.last().copied()
            && let blanks @ 1.. = column - piece.columns.end
        {
            let plain = Look {
                struck: false,
                line: None,
                ..last
            };
            piece.push(&" ".repeat(blanks), plain);
        }
        let letters: String = std::iter::once(&letter).chain(marks).collect();
        piece.push(&letters, look);
        piece.columns.end = column + 1 + usize::from(wide);
    }
    picture.pieces.extend(piece);
    picture
}

/// The color of text on `back`, or of what is `drawn`, which has no letters to
/// make out and may be meant to run into what is beside it.
fn seen(front: Rgb, back: Rgb, dim: bool, drawn: bool) -> Rgb {
    let front = match dim {
        true => mix(front, back, 0.4),
        false => front,
    };
    match drawn {
        true => front,
        false => readable(front, back),
    }
}

/// Whether `letter` is part of a picture: lines, blocks, and the ends of the
/// colored bars that some prompts are.
fn is_drawn(letter: char) -> bool {
    matches!(letter, '\u{2500}'..='\u{259f}' | '\u{e0b0}'..='\u{e0d7}')
}

/// Whether the font has `letter` itself, just as wide as all of its others.
fn is_even(letter: char) -> bool {
    matches!(letter, ' '..='\u{24f}' | '\u{370}'..='\u{4ff}' | '\u{2500}'..='\u{257f}')
}

/// Fill one more cell, which mostly goes on from the last.
fn fill(filled: &mut Vec<Filled>, row: usize, column: usize, color: Hsla) {
    if let Some(last) = filled.last_mut()
        && (last.row, last.columns.end, last.color) == (row, column, color)
    {
        last.columns.end += 1;
        return;
    }
    filled.push(Filled {
        row,
        columns: column..column + 1,
        color,
    });
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Scroll;
    use alacritty_terminal::index::{Column, Line, Point, Side};
    use alacritty_terminal::selection::{Selection, SelectionType};
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::Processor;

    use super::super::colors::tests::looks;
    use super::*;

    /// A small screen on which `printed` was printed.
    fn screen(printed: &str) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &TermSize::new(12, 3), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, printed.as_bytes());
        term
    }

    fn drawn(printed: &str) -> Picture {
        picture(&screen(printed), &looks()[0], true)
    }

    /// Each piece with where it is.
    fn pieces(picture: &Picture) -> Vec<(usize, usize, &str)> {
        let pieces = picture.pieces.iter();
        pieces
            .map(|piece| (piece.row, piece.columns.start, &*piece.text))
            .collect()
    }

    #[test]
    fn a_row_of_one_font_is_one_piece() {
        let picture = drawn("ls  -la\r\n\n  total 8  ");
        assert_eq!(pieces(&picture), [(0, 0, "ls  -la"), (2, 2, "total 8")]);
        assert!(picture.filled.is_empty());
    }

    #[test]
    fn letters_of_other_fonts_stand_alone() {
        let picture = drawn("a漢b e\u{301}➜ x");
        assert_eq!(
            pieces(&picture),
            [
                (0, 0, "a"),
                (0, 1, "漢"),
                (0, 3, "b"),
                (0, 5, "e\u{301}"),
                (0, 6, "➜"),
                (0, 8, "x")
            ]
        );
        assert_eq!(picture.pieces[1].columns, 1..3);
        assert!(!picture.pieces[1].even && picture.pieces[2].even);
    }

    #[test]
    fn text_looks_as_it_was_asked_to() {
        let look = looks()[0];
        let picture = drawn("a \x1b[1;31mb\x1b[0;4mc d\x1b[0;9me");
        let [piece] = &picture.pieces[..] else {
            panic!("{:?}", pieces(&picture));
        };
        let lengths: Vec<usize> = piece.looks.iter().map(|(length, _)| *length).collect();
        // The blank after the first letter goes with it.
        assert_eq!(lengths, [2, 1, 3, 1]);
        let red = &piece.looks[1].1;
        assert!(red.bold && red.color == shown(look.at(1)));
        assert_eq!(
            piece.looks[2].1.line,
            Some((shown(look.front), false)),
            "the line goes on under a space"
        );
        assert!(piece.looks[3].1.struck);
    }

    #[test]
    fn colors_fill_whole_stretches_of_cells() {
        let look = looks()[0];
        let picture = drawn("\x1b[44m ab \x1b[42mc\x1b[0;7md\x1b[0;8me");
        let filled = |columns, color| Filled {
            row: 0,
            columns,
            color: shown(color),
        };
        assert_eq!(
            picture.filled,
            [
                filled(0..4, look.at(4)),
                filled(4..5, look.at(2)),
                filled(5..6, look.front)
            ]
        );
        // The last is hidden.
        assert_eq!(pieces(&picture), [(0, 1, "ab cd")]);
    }

    #[test]
    fn block_elements_are_filled_rather_than_written() {
        let picture = drawn("█▚x─");
        assert_eq!(picture.blocks.len(), 3);
        assert_eq!(pieces(&picture), [(0, 2, "x─")]);
    }

    #[test]
    fn the_cursor_is_where_the_next_letter_goes() {
        let cursor = |term: &Term<_>, active| {
            let cursor = picture(term, &looks()[0], active).cursor?;
            Some((cursor.row, cursor.columns, cursor.shape))
        };
        let mut term = screen("ab");
        assert_eq!(cursor(&term, true), Some((0, 2..3, CursorShape::Block)));
        let elsewhere = Some((0, 2..3, CursorShape::HollowBlock));
        assert_eq!(cursor(&term, false), elsewhere);
        assert_eq!(cursor(&screen("ab\x1b[?25l"), true), None);
        // It is over all of a wide letter, and gone with what is below.
        term = screen("漢\x1b[D");
        assert_eq!(cursor(&term, true), Some((0, 0..2, CursorShape::Block)));
        term = screen("1\r\n2\r\n3\r\n4\r\n5");
        term.scroll_display(Scroll::Top);
        assert_eq!(cursor(&term, true), None);
        assert_eq!(pieces(&picture(&term, &looks()[0], true))[0], (0, 0, "1"));
    }

    #[test]
    fn what_is_selected_goes_on_from_row_to_row() {
        let mut term = screen("one\r\ntwo\r\nsix");
        let start = Point::new(Line(0), Column(1));
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(Point::new(Line(1), Column(1)), Side::Right);
        term.selection = Some(selection);
        let picture = picture(&term, &looks()[0], true);
        let selected: Vec<_> = picture.selected.iter().collect();
        let selected: Vec<_> = selected
            .iter()
            .map(|filled| (filled.row, filled.columns.clone()))
            .collect();
        assert_eq!(selected, [(0, 1..12), (1, 0..2)]);
    }
}
