//! Which runs are on the screen at once, and how much room each has: columns
//! beside each other, each with panes one under the other. No run is there
//! twice, so a pane is told from the others by what it shows: a run, or none
//! for the start of a new one.

use gpui_kit::{Bounds, Pixels, Point, Size, point, px, size};
use serde::{Deserialize, Serialize};

use crate::runs::RunId;

/// The least a pane is made by itself, and how wide it is to be while there
/// is room for it under another one.
const WIDE: f32 = 320.;
const HIGH: f32 = 200.;
const EASY: f32 = 440.;
/// The least the user can make one.
const LEAST: (f32, f32) = (240., 110.);
/// The line between two.
const LINE: f32 = 1.;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    columns: Vec<Column>,
}

/// What each has of the room is its share of all of theirs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Column {
    share: f32,
    panes: Vec<Pane>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Pane {
    share: f32,
    run: Option<RunId>,
}

/// Where to go from a pane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Way {
    Left,
    Right,
    Up,
    Down,
}

/// A line that can be dragged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Line {
    /// The one to the right of this column.
    Beside(usize),
    /// In this column, the one under this pane.
    Under(usize, usize),
}

/// How much each of `parts` gets of `room` if all get the same.
fn each(room: f32, parts: usize) -> f32 {
    (room - LINE * (parts - 1) as f32) / parts as f32
}

/// Where each part of `room` starts and how long it is, in whole pixels, by
/// their shares of it.
fn cut(room: f32, shares: &[f32]) -> Vec<(f32, f32)> {
    let all: f32 = shares.iter().sum();
    let room = room - LINE * (shares.len() - 1) as f32;
    let mut before = 0.;
    let cut = shares.iter().enumerate().map(|(at, share)| {
        let start = (room * before / all).round();
        before += share;
        let end = (room * before / all).round();
        (start + LINE * at as f32, end - start)
    });
    cut.collect()
}

impl Layout {
    /// A single pane.
    pub fn one(run: Option<RunId>) -> Self {
        Self {
            columns: vec![Column::of(run)],
        }
    }

    /// What each pane shows, one column after the other.
    pub fn runs(&self) -> impl Iterator<Item = &Option<RunId>> {
        let panes = self.columns.iter().flat_map(|column| &column.panes);
        panes.map(|pane| &pane.run)
    }

    pub fn count(&self) -> usize {
        self.runs().count()
    }

    pub fn has(&self, run: &Option<RunId>) -> bool {
        self.runs().any(|shown| shown == run)
    }

    /// The column of the pane of `run`, and its place in it.
    fn find(&self, run: &Option<RunId>) -> Option<(usize, usize)> {
        let mut columns = self.columns.iter().enumerate();
        columns.find_map(|(at, column)| {
            let mut panes = column.panes.iter();
            Some((at, panes.position(|pane| pane.run == *run)?))
        })
    }

    /// Have the pane of `from` show `to`, unless another one does.
    pub fn turn(&mut self, from: &Option<RunId>, to: Option<RunId>) {
        if !self.has(&to)
            && let Some((column, row)) = self.find(from)
        {
            self.columns[column].panes[row].run = to;
        }
    }

    /// Put a pane of `run` to the right of that of `of`, all columns as wide
    /// as each other, if there is room `wide` enough.
    pub fn right(&mut self, of: &Option<RunId>, run: Option<RunId>, wide: Pixels) -> bool {
        let room = each(wide.into(), self.columns.len() + 1) >= WIDE;
        let Some((column, _)) = self.find(of).filter(|_| room) else {
            return false;
        };
        self.columns.insert(column + 1, Column::of(run));
        self.even_out();
        true
    }

    /// Put a pane of `run` under that of `of`, which gives it half its room,
    /// or if that is too little, all in its column as much as each other.
    pub fn under(&mut self, of: &Option<RunId>, run: Option<RunId>, high: Pixels) -> bool {
        let Some((column, row)) = self.find(of) else {
            return false;
        };
        let column = &mut self.columns[column];
        let halves = each(column.cut(high)[row].1, 2) >= HIGH;
        if !halves && each(high.into(), column.panes.len() + 1) < HIGH {
            return false;
        }
        let share = column.panes[row].share / 2.;
        column.panes[row].share = share;
        column.panes.insert(row + 1, Pane { share, run });
        if !halves {
            column.even_out();
        }
        true
    }

    /// Put a pane of `run` where the others keep the most of their room, if
    /// there is any: in a column of its own while those are easy to read, and
    /// else under others.
    pub fn add(&mut self, run: Option<RunId>, room: Size<Pixels>) -> bool {
        let wide = each(room.width.into(), self.columns.len() + 1);
        let shortest = self
            .columns
            .iter_mut()
            .min_by_key(|column| column.panes.len());
        let shortest = shortest.filter(|column| {
            let high = each(room.height.into(), column.panes.len() + 1);
            wide < EASY && high >= HIGH
        });
        match shortest {
            Some(column) => {
                column.panes.push(Pane { share: 1., run });
                column.even_out();
            }
            None if wide >= WIDE => {
                self.columns.push(Column::of(run));
                self.even_out();
            }
            None => return false,
        }
        true
    }

    fn even_out(&mut self) {
        for column in &mut self.columns {
            column.share = 1.;
        }
    }

    /// Take away the pane of `run`, unless it is the only one.
    pub fn close(&mut self, run: &Option<RunId>) {
        let Some((column, row)) = self.find(run).filter(|_| self.count() > 1) else {
            return;
        };
        self.columns[column].panes.remove(row);
        if self.columns[column].panes.is_empty() {
            self.columns.remove(column);
        }
    }

    /// Where each column starts in `wide`, and how wide it is.
    fn cut(&self, wide: Pixels) -> Vec<(f32, f32)> {
        let shares: Vec<f32> = self.columns.iter().map(|column| column.share).collect();
        cut(wide.into(), &shares)
    }

    /// Each pane, by what it shows, with where it is in `room`.
    pub fn places(&self, room: Size<Pixels>) -> Vec<(Option<RunId>, Bounds<Pixels>)> {
        let columns = self.columns.iter().zip(self.cut(room.width));
        let places = columns.flat_map(|(column, (x, wide))| {
            let panes = column.panes.iter().zip(column.cut(room.height));
            panes.map(move |(pane, (y, high))| {
                let place = Bounds::new(point(px(x), px(y)), size(px(wide), px(high)));
                (pane.run.clone(), place)
            })
        });
        places.collect()
    }

    /// Each line between them, with where it is in `room`: those between the
    /// columns last, over the ends of the others.
    pub fn lines(&self, room: Size<Pixels>) -> Vec<(Line, Bounds<Pixels>)> {
        let columns = self.cut(room.width);
        let mut lines = Vec::new();
        for (at, (column, (x, wide))) in self.columns.iter().zip(&columns).enumerate() {
            let rows = column.cut(room.height);
            for (row, (y, _)) in rows.iter().enumerate().skip(1) {
                let place = Bounds::new(point(px(*x), px(y - LINE)), size(px(*wide), px(LINE)));
                lines.push((Line::Under(at, row - 1), place));
            }
        }
        for (at, (x, _)) in columns.iter().enumerate().skip(1) {
            let place = Bounds::new(point(px(x - LINE), px(0.)), size(px(LINE), room.height));
            lines.push((Line::Beside(at - 1), place));
        }
        lines
    }

    /// Have `line` go to `at`, or as near to it as leaves the panes on both
    /// sides their least.
    pub fn drag(&mut self, line: Line, at: Point<Pixels>, room: Size<Pixels>) {
        let (parts, first, at, least) = match line {
            Line::Beside(column) => (self.cut(room.width), column, at.x, LEAST.0),
            Line::Under(column, row) => {
                let rows = self.columns.get(column).map(|one| one.cut(room.height));
                (rows.unwrap_or_default(), row, at.y, LEAST.1)
            }
        };
        // A pane can be gone since the line was taken hold of.
        let [(start, _), (next, long), ..] = parts.get(first..).unwrap_or_default() else {
            return;
        };
        let both = next + long - start - LINE;
        let least = least.min(both / 2.);
        let part = (f32::from(at) - start).clamp(least, both - least) / both;
        let (one, other) = match line {
            Line::Beside(column) => {
                let (before, after) = self.columns.split_at_mut(column + 1);
                (&mut before[column].share, &mut after[0].share)
            }
            Line::Under(column, row) => {
                let (before, after) = self.columns[column].panes.split_at_mut(row + 1);
                (&mut before[row].share, &mut after[0].share)
            }
        };
        let shares = *one + *other;
        (*one, *other) = (shares * part, shares * (1. - part));
    }

    /// The pane after that of `run`, and the first one after the last.
    pub fn next(&self, run: &Option<RunId>) -> Option<&Option<RunId>> {
        let after = self.runs().skip_while(|shown| *shown != run).nth(1);
        after.or(self.runs().next())
    }

    /// The pane beside that of `from` on the side `way`, if there is one. Of
    /// several, the one used last, as `used` ends with it.
    pub fn toward(
        &self,
        from: &Option<RunId>,
        way: Way,
        used: &[Option<RunId>],
        room: Size<Pixels>,
    ) -> Option<Option<RunId>> {
        let places = self.places(room);
        let (_, here) = *places.iter().find(|(run, _)| run == from)?;
        let line = px(LINE);
        let beside = places.into_iter().rev().filter(|(_, there)| {
            let level = there.top() < here.bottom() && here.top() < there.bottom();
            let above = there.left() < here.right() && here.left() < there.right();
            match way {
                Way::Left => level && there.right() + line == here.left(),
                Way::Right => level && here.right() + line == there.left(),
                Way::Up => above && there.bottom() + line == here.top(),
                Way::Down => above && here.bottom() + line == there.top(),
            }
        });
        let last = beside.max_by_key(|(run, _)| used.iter().rposition(|used| used == run));
        last.map(|(run, _)| run)
    }
}

impl Default for Layout {
    fn default() -> Self {
        Self::one(None)
    }
}

impl Column {
    fn of(run: Option<RunId>) -> Self {
        let panes = vec![Pane { share: 1., run }];
        Self { share: 1., panes }
    }

    fn even_out(&mut self) {
        for pane in &mut self.panes {
            pane.share = 1.;
        }
    }

    /// Where each of its panes starts in `high`, and how high it is.
    fn cut(&self, high: Pixels) -> Vec<(f32, f32)> {
        let shares: Vec<f32> = self.panes.iter().map(|pane| pane.share).collect();
        cut(high.into(), &shares)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Pixels, Size, point, px, size};

    use super::{Layout, Line, Way};
    use crate::runs::{Place, RunId};

    /// What the panes have in a window as large as the app opens at first.
    const ROOM: Size<Pixels> = size(px(932.), px(736.));

    fn run(id: &str) -> Option<RunId> {
        (id != "new").then(|| RunId {
            place: Place::Here,
            id: id.into(),
        })
    }

    /// The columns beside each other, each with its panes from the top.
    fn seen(layout: &Layout) -> String {
        let columns = layout.columns.iter().map(|column| {
            let panes = column.panes.iter();
            let names = panes.map(|pane| pane.run.as_ref().map_or("new", |run| &run.id));
            names.collect::<Vec<_>>().join("/")
        });
        columns.collect::<Vec<_>>().join(" ")
    }

    /// `names`, each put where there is room for it.
    fn with(names: &[&str], room: Size<Pixels>) -> Layout {
        let mut layout = Layout::one(run(names[0]));
        for name in &names[1..] {
            assert!(layout.add(run(name), room), "{name}");
        }
        layout
    }

    #[test]
    fn a_split_goes_beside_the_pane_or_under_it_while_there_is_room() {
        let mut layout = Layout::one(run("a"));
        assert!(layout.right(&run("a"), run("b"), ROOM.width));
        assert!(!layout.right(&run("a"), run("c"), ROOM.width), "too narrow");
        assert!(layout.right(&run("a"), run("c"), px(962.)));
        assert_eq!(seen(&layout), "a c b");
        assert!(layout.under(&run("a"), run("d"), ROOM.height));
        // Not half of a half, but a third for each.
        assert!(layout.under(&run("a"), run("e"), ROOM.height));
        assert_eq!(seen(&layout), "a/e/d c b");
        let high = |layout: &Layout, at: usize| f32::from(layout.places(ROOM)[at].1.size.height);
        assert_eq!([0, 1, 2].map(|at| high(&layout, at)), [245., 244., 245.]);
        assert!(!layout.under(&run("a"), run("f"), ROOM.height), "too low");
        // One that was made larger gives half of it, and the others stay.
        layout.drag(Line::Under(0, 1), point(px(0.), px(600.)), ROOM);
        layout.drag(Line::Under(0, 0), point(px(0.), px(120.)), ROOM);
        assert!(layout.under(&run("e"), run("f"), ROOM.height));
        assert_eq!(seen(&layout), "a/e/f/d c b");
        assert_eq!(high(&layout, 0), 120.);
        assert!(!layout.right(&run("gone"), run("g"), px(5000.)));
    }

    #[test]
    fn more_runs_go_where_the_others_keep_the_most_room() {
        let six = ["a", "b", "c", "d", "e", "f"];
        assert_eq!(seen(&with(&six[..2], ROOM)), "a b");
        assert_eq!(seen(&with(&six[..4], ROOM)), "a/c b/d");
        let mut full = with(&six, ROOM);
        assert_eq!(seen(&full), "a/c/e b/d/f");
        assert!(!full.add(run("g"), ROOM));
        assert_eq!(full.count(), 6, "left as it was");
        assert_eq!(seen(&with(&six[..3], size(px(1400.), px(900.)))), "a b c");
        // Narrow ones rather than none.
        assert_eq!(seen(&with(&six[..3], size(px(970.), px(300.)))), "a b c");
    }

    #[test]
    fn panes_and_lines_fill_the_room_to_the_pixel() {
        let mut layout = with(&["a", "b", "c", "d", "e"], ROOM);
        layout.drag(Line::Beside(0), point(px(333.), px(0.)), ROOM);
        for wide in [472., 931., 1201.] {
            let room = size(px(wide), px(737.));
            let panes = layout.places(room);
            let panes = panes.iter().map(|(_, place)| *place);
            let all: Vec<_> = panes
                .chain(layout.lines(room).into_iter().map(|(_, line)| line))
                .collect();
            let covered: f32 = all
                .iter()
                .map(|place| f32::from(place.size.width) * f32::from(place.size.height))
                .sum();
            assert_eq!(covered, wide * 737.);
            for (at, one) in all.iter().enumerate() {
                assert!(!all[at + 1..].iter().any(|other| one.intersects(other)));
            }
        }
    }

    #[test]
    fn a_line_goes_no_further_than_leaves_each_pane_its_least() {
        let mut layout = with(&["a", "b", "c"], ROOM);
        let wide = |layout: &Layout| f32::from(layout.places(ROOM)[0].1.size.width);
        layout.drag(Line::Beside(0), point(px(600.), px(0.)), ROOM);
        assert_eq!(wide(&layout), 600.);
        layout.drag(Line::Beside(0), point(px(5000.), px(0.)), ROOM);
        assert_eq!(wide(&layout), 931. - 240.);
        layout.drag(Line::Beside(0), point(px(-9.), px(0.)), ROOM);
        assert_eq!(wide(&layout), 240.);
        // Closed while it was dragged.
        let before = layout.clone();
        layout.drag(Line::Under(1, 0), point(px(0.), px(300.)), ROOM);
        layout.drag(Line::Under(7, 0), point(px(0.), px(300.)), ROOM);
        layout.drag(Line::Beside(1), point(px(0.), px(300.)), ROOM);
        assert_eq!(layout, before);
    }

    #[test]
    fn a_pane_shows_another_run_or_goes_but_never_the_last_one() {
        let mut layout = with(&["a", "b", "c"], ROOM);
        layout.turn(&run("b"), run("d"));
        assert_eq!(seen(&layout), "a/c d");
        layout.turn(&run("a"), run("d"));
        assert_eq!(seen(&layout), "a/c d", "it is there already");
        layout.turn(&run("a"), None);
        assert_eq!(seen(&layout), "new/c d");
        layout.close(&run("d"));
        assert_eq!(seen(&layout), "new/c");
        layout.close(&None);
        layout.close(&run("c"));
        assert_eq!(seen(&layout), "c");
    }

    #[test]
    fn moving_goes_to_the_pane_beside_and_back_to_the_one_used_last() {
        let mut layout = with(&["a", "b", "c", "d"], ROOM);
        layout.close(&run("c"));
        assert_eq!(seen(&layout), "a b/d");
        let toward = |from: &str, way, used: &[&str]| {
            let used: Vec<_> = used.iter().map(|used| run(used)).collect();
            let there = layout.toward(&run(from), way, &used, ROOM);
            there.flatten().map(|run| run.id)
        };
        assert_eq!(toward("a", Way::Right, &[]).as_deref(), Some("b"));
        assert_eq!(toward("a", Way::Right, &["b", "d"]).as_deref(), Some("d"));
        assert_eq!(toward("d", Way::Left, &[]).as_deref(), Some("a"));
        assert_eq!(toward("d", Way::Up, &["a"]).as_deref(), Some("b"));
        assert_eq!(toward("b", Way::Down, &[]).as_deref(), Some("d"));
        assert_eq!(toward("a", Way::Left, &["b"]), None);
        assert_eq!(toward("a", Way::Down, &["b"]), None);
        assert_eq!(layout.next(&run("b")), Some(&run("d")));
        assert_eq!(layout.next(&run("d")), Some(&run("a")));
    }

    #[test]
    fn it_is_the_same_after_the_app_was_closed() {
        let mut layout = with(&["a", "new", "c"], ROOM);
        layout.drag(Line::Beside(0), point(px(333.), px(0.)), ROOM);
        let kept = serde_json::to_string(&layout).unwrap();
        assert_eq!(serde_json::from_str::<Layout>(&kept).unwrap(), layout);
    }
}
