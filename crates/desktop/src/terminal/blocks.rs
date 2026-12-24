//! The block elements, which programs draw pictures and bars with. No font
//! makes them just as large as a cell here, and any gap between two shows.

/// Some of a cell: its left, top, right and bottom, from 0 to 1.
pub type Part = [f32; 4];

/// What `letter` fills of its cell and how much of its color that has, if it
/// is a block element.
pub fn parts(letter: char) -> Option<(Vec<Part>, f32)> {
    const WHOLE: Part = [0., 0., 1., 1.];
    let eighths = |from: char| (letter as u32 - from as u32 + 1) as f32 / 8.;
    let part = match letter {
        '▀' => [0., 0., 1., 0.5],
        '▁'..='█' => [0., 1. - eighths('▁'), 1., 1.],
        '▉'..='▏' => [0., 0., 1. - eighths('▉'), 1.],
        '▐' => [0.5, 0., 1., 1.],
        '░' => return Some((vec![WHOLE], 0.25)),
        '▒' => return Some((vec![WHOLE], 0.5)),
        '▓' => return Some((vec![WHOLE], 0.75)),
        '▔' => [0., 0., 1., 1. / 8.],
        '▕' => [7. / 8., 0., 1., 1.],
        '▖'..='▟' => {
            // Which quarters: at the top left, top right, bottom left and
            // bottom right.
            let quarters = match letter {
                '▖' => [false, false, true, false],
                '▗' => [false, false, false, true],
                '▘' => [true, false, false, false],
                '▙' => [true, false, true, true],
                '▚' => [true, false, false, true],
                '▛' => [true, true, true, false],
                '▜' => [true, true, false, true],
                '▝' => [false, true, false, false],
                '▞' => [false, true, true, false],
                _ => [false, true, true, true],
            };
            let places = [(0., 0.), (0.5, 0.), (0., 0.5), (0.5, 0.5)];
            let filled = places
                .into_iter()
                .zip(quarters)
                .filter(|(_, filled)| *filled);
            let parts = filled.map(|((x, y), _)| [x, y, x + 0.5, y + 0.5]);
            return Some((parts.collect(), 1.));
        }
        _ => return None,
    };
    Some((vec![part], 1.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_block_element_fills_some_of_its_cell() {
        for letter in '▀'..='▟' {
            let (parts, _) = parts(letter).unwrap();
            assert!(!parts.is_empty(), "{letter}");
            for [left, top, right, bottom] in parts {
                assert!(0. <= left && left < right && right <= 1., "{letter}");
                assert!(0. <= top && top < bottom && bottom <= 1., "{letter}");
            }
        }
        assert_eq!(parts('─'), None);
        assert_eq!(parts('a'), None);
    }

    #[test]
    fn bars_grow_by_eighths() {
        assert_eq!(parts('▁'), Some((vec![[0., 0.875, 1., 1.]], 1.)));
        assert_eq!(parts('█'), Some((vec![[0., 0., 1., 1.]], 1.)));
        assert_eq!(parts('▉'), Some((vec![[0., 0., 0.875, 1.]], 1.)));
        assert_eq!(parts('▏'), Some((vec![[0., 0., 0.125, 1.]], 1.)));
        assert_eq!(parts('▌'), Some((vec![[0., 0., 0.5, 1.]], 1.)));
    }

    #[test]
    fn quarters_are_where_they_belong() {
        let half = 0.5;
        assert_eq!(parts('▝'), Some((vec![[half, 0., 1., half]], 1.)));
        let (left, _) = parts('▙').unwrap();
        let wanted = [
            [0., 0., half, half],
            [0., half, half, 1.],
            [half, half, 1., 1.],
        ];
        assert_eq!(left, wanted);
    }
}
