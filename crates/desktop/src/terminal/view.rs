//! One terminal: the user's shell in a folder, and the screen it writes on.
//! A thread of its own reads what the shell prints and keeps the screen. This
//! draws it, and sends on what the user types.

use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as Place, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{self, Config, Term, TermMode, viewport_to_point};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::CursorShape;
use anyhow::{Context as _, Result};
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, input, v_flex};
use gpui_kit::*;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use super::colors::{Palette, shown};
use super::keys::{self, Mouse};
use super::screen::{self, Filled, Look, Picture};
use super::{CONTEXT, Clear};
use crate::theme;

/// The least time between two drawings: more would not be seen, however fast
/// something prints.
const FRAME: Duration = Duration::from_millis(16);

/// The room round the cells.
const PADDING: Edges<Pixels> = Edges {
    top: px(10.),
    right: px(14.),
    bottom: px(8.),
    left: px(14.),
};

/// How many cells a screen has.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cells {
    columns: usize,
    rows: usize,
}

impl Dimensions for Cells {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// Passes on what the thread that reads from the shell comes across.
#[derive(Clone)]
struct Passed(UnboundedSender<Event>);

impl EventListener for Passed {
    fn send_event(&self, event: Event) {
        // Nothing here follows these. What the user copied is not for a
        // program to read by itself.
        if let Event::MouseCursorDirty
        | Event::CursorBlinkingChange
        | Event::Title(_)
        | Event::ResetTitle
        | Event::ClipboardLoad(..) = event
        {
            return;
        }
        // Once it is closed nobody listens.
        let _ = self.0.send(event);
    }
}

/// A shell at work, and the screen it writes on.
struct Shell {
    screen: Arc<FairMutex<Term<Passed>>>,
    sender: EventLoopSender,
}

impl Shell {
    /// Start `program` in `folder`, as where the user signs in.
    fn start(
        program: String,
        folder: &Path,
        cells: Cells,
    ) -> Result<(Self, UnboundedReceiver<Event>)> {
        anyhow::ensure!(
            folder.is_dir(),
            "The folder {} is not there any more.",
            folder.display()
        );
        let mut env = vec![
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
            ("TERM_PROGRAM", env!("CARGO_BIN_NAME")),
            ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
        ];
        // As the user knows it, where a link leads to it.
        env.extend(folder.to_str().map(|folder| ("PWD", folder)));
        // An app opened from the Finder has no language, and shells take
        // letters beyond English for bytes then.
        if ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .all(|name| std::env::var_os(name).is_none_or(|language| language.is_empty()))
        {
            env.push(("LANG", "en_US.UTF-8"));
        }
        let options = tty::Options {
            shell: Some(tty::Shell::new(program, vec!["-l".into()])),
            working_directory: Some(folder.to_owned()),
            env: env
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
            ..Default::default()
        };
        let size = window_size(cells, Size::default());
        let pty = tty::new(&options, size, 0).context("The terminal could not start")?;
        let (sender, events) = mpsc::unbounded_channel();
        let passed = Passed(sender);
        let screen = Term::new(Config::default(), &cells, passed.clone());
        let screen = Arc::new(FairMutex::new(screen));
        // Whatever it still printed as it ended is read first.
        let reading = EventLoop::new(screen.clone(), passed, pty, true, false)?;
        let sender = reading.channel();
        reading.spawn();
        Ok((Self { screen, sender }, events))
    }

    fn send(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        // The thread would wait forever for nothing to be written.
        if !bytes.is_empty() {
            self.tell(Msg::Input(bytes));
        }
    }

    fn tell(&self, message: Msg) {
        // It fails once the shell has ended, which is heard of otherwise.
        let _ = self.sender.send(message);
    }

    fn mode(&self) -> TermMode {
        *self.screen.lock().mode()
    }
}

impl Drop for Shell {
    /// End the shell, and with it what runs in it.
    fn drop(&mut self) {
        self.tell(Msg::Shutdown);
    }
}

fn window_size(cells: Cells, cell: Size<Pixels>) -> WindowSize {
    WindowSize {
        num_lines: cells.rows as u16,
        num_cols: cells.columns as u16,
        cell_width: f32::from(cell.width).round() as u16,
        cell_height: f32::from(cell.height).round() as u16,
    }
}

/// The shell of a terminal ended.
pub struct Ended;

impl EventEmitter<Ended> for Terminal {}

/// What the mouse does while a button is down.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    Selecting,
    /// The program that runs follows this button.
    Followed(u8),
}

pub struct Terminal {
    /// What it is called, as there can be several.
    pub name: SharedString,
    pub focus: FocusHandle,
    shell: Shell,
    cells: Cells,
    /// Where the cells are in the window, and how large each is.
    bounds: Bounds<Pixels>,
    cell: Size<Pixels>,
    /// Whether the user typed in it.
    used: bool,
    /// Whether its shell ended, and with which exit code, if with any.
    ended: bool,
    code: Option<i32>,
    /// What an input method has so far.
    composed: String,
    held: Option<Held>,
    /// The cell the mouse was over when a program was last told.
    over: Place<usize>,
    /// How far the wheel turned that did not make a row yet.
    turned: f32,
    _hearing: Task<()>,
    _focused: [Subscription; 2],
}

impl Terminal {
    /// Open one called `name` in `folder`, with the shell the user has.
    pub fn open(
        name: SharedString,
        folder: &Path,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        let shell = std::env::var("SHELL").ok();
        let shell = shell.filter(|shell| !shell.is_empty());
        // As large as it turns out to be before the shell has started.
        let cells = Cells {
            columns: 80,
            rows: 24,
        };
        let program = shell.unwrap_or_else(|| "/bin/sh".into());
        let (shell, mut events) = Shell::start(program, folder, cells)?;
        Ok(cx.new(|cx: &mut Context<Self>| {
            let focus = cx.focus_handle();
            let focused = [
                cx.on_focus_in(&focus, window, |this, _, cx| this.focused(true, cx)),
                cx.on_focus_out(&focus, window, |this, _, _, cx| this.focused(false, cx)),
            ];
            let hearing = cx.spawn_in(window, async move |this, cx| {
                while let Some(first) = events.recv().await {
                    let mut heard = vec![first];
                    while let Ok(next) = events.try_recv() {
                        heard.push(next);
                    }
                    let gone = this
                        .update_in(cx, |this, window, cx| this.hear(heard, window, cx))
                        .is_err();
                    if gone {
                        return;
                    }
                    cx.background_executor().timer(FRAME).await;
                }
            });
            Self {
                name,
                focus,
                shell,
                cells,
                bounds: Bounds::default(),
                cell: Size::default(),
                used: false,
                ended: false,
                code: None,
                composed: String::new(),
                held: None,
                over: Place::new(0, Column(0)),
                turned: 0.,
                _hearing: hearing,
                _focused: focused,
            }
        }))
    }

    /// Whether nothing in it is left to read: its shell ended, and not by
    /// itself before the user got to use it.
    pub fn is_done(&self) -> bool {
        self.ended && (self.used || self.code == Some(0))
    }

    fn hear(&mut self, heard: Vec<Event>, window: &mut Window, cx: &mut Context<Self>) {
        let mut rings = false;
        for event in heard {
            match event {
                Event::Wakeup => cx.notify(),
                Event::PtyWrite(text) => self.shell.send(text.into_bytes()),
                Event::ColorRequest(number, say) => {
                    let set = self.shell.screen.lock().colors()[number];
                    let color = set.unwrap_or_else(|| Palette::new(cx).at(number));
                    self.shell.send(say(color).into_bytes());
                }
                Event::TextAreaSizeRequest(say) => {
                    let size = window_size(self.cells, self.cell);
                    self.shell.send(say(size).into_bytes());
                }
                Event::ClipboardStore(_, text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                Event::Bell => rings = true,
                Event::ChildExit(status) => self.code = status.code(),
                Event::Exit => {
                    self.ended = true;
                    cx.emit(Ended);
                    cx.notify();
                }
                _ => {}
            }
        }
        if rings {
            window.play_system_bell();
        }
    }

    fn focused(&mut self, focused: bool, cx: &mut Context<Self>) {
        if self.shell.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.shell.send(match focused {
                true => b"\x1b[I",
                false => b"\x1b[O",
            });
        }
        self.composed.clear();
        cx.notify();
    }

    /// Send what the user typed or pasted, and show where it goes.
    fn write(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if self.ended || bytes.is_empty() {
            return;
        }
        self.used = true;
        let mut screen = self.shell.screen.lock();
        screen.selection = None;
        screen.scroll_display(Scroll::Bottom);
        drop(screen);
        self.shell.send(bytes);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mode = self.shell.mode();
        let key = &event.keystroke;
        // Back through what was printed, unless a program has the screen.
        let page = key.modifiers.shift && !mode.contains(TermMode::ALT_SCREEN);
        let scroll = match key.key.as_str() {
            "pageup" if page => Scroll::PageUp,
            "pagedown" if page => Scroll::PageDown,
            "home" if key.modifiers.platform => Scroll::Top,
            "end" if key.modifiers.platform => Scroll::Bottom,
            _ => {
                // What types text goes on to where text is typed.
                if let Some(bytes) = keys::key(key, mode) {
                    self.write(bytes, cx);
                    cx.stop_propagation();
                }
                return;
            }
        };
        self.shell.screen.lock().scroll_display(scroll);
        cx.stop_propagation();
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self.shell.screen.lock().selection_to_string();
        // A line that is pasted should not run at once.
        let text = text.as_deref().map(|text| text.trim_end_matches('\n'));
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|copied| copied.text()) {
            let bytes = keys::paste(&text, self.shell.mode());
            self.write(bytes, cx);
        }
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        let mut screen = self.shell.screen.lock();
        let first = Place::new(screen.topmost_line(), Column(0));
        let last = Place::new(screen.bottommost_line(), screen.last_column());
        let mut selection = Selection::new(SelectionType::Simple, first, Side::Left);
        selection.update(last, Side::Right);
        screen.selection = Some(selection);
        cx.notify();
    }

    /// Forget everything over the line the cursor is in.
    fn clear(&mut self, cx: &mut Context<Self>) {
        let mut screen = self.shell.screen.lock();
        if screen.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        screen.selection = None;
        let all = Line(0)..Line(screen.screen_lines() as i32);
        let grid = screen.grid_mut();
        let over = grid.cursor.point.line.0 as usize;
        grid.scroll_up(&all, over);
        grid.cursor.point.line = Line(0);
        grid.clear_history();
        cx.notify();
    }

    /// The cell at `position` of the window or the one closest to it, and
    /// which half of it.
    fn at(&self, position: Point<Pixels>) -> (Place<usize>, Side) {
        let from = position - self.bounds.origin;
        let column = from.x / self.cell.width;
        let row = (from.y / self.cell.height).max(0.) as usize;
        let last = self.cells.columns - 1;
        let (column, side) = match column {
            column if column < 0. => (0, Side::Left),
            column if column as usize > last => (last, Side::Right),
            column if column.fract() < 0.5 => (column as usize, Side::Left),
            column => (column as usize, Side::Right),
        };
        let row = row.min(self.cells.rows - 1);
        (Place::new(row, Column(column)), side)
    }

    /// Tell the program that runs what the mouse does, if it asked to know.
    /// With Shift the mouse stays the user's, to select with.
    fn follow(&mut self, mouse: Mouse, at: Place<usize>, held: Modifiers) -> bool {
        let sent = keys::mouse(mouse, at, held, self.shell.mode());
        let sent = sent.filter(|_| !held.shift && !self.ended);
        self.over = at;
        sent.map(|bytes| self.shell.send(bytes)).is_some()
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let button = match event.button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            MouseButton::Navigate(_) => return,
        };
        let (at, side) = self.at(event.position);
        if self.follow(Mouse::Button(button, true), at, event.modifiers) {
            self.held = Some(Held::Followed(button));
            return;
        }
        if button != 0 {
            return;
        }
        let kind = match event.click_count {
            2 => SelectionType::Semantic,
            3.. => SelectionType::Lines,
            _ if event.modifiers.alt => SelectionType::Block,
            _ => SelectionType::Simple,
        };
        let mut screen = self.shell.screen.lock();
        let point = viewport_to_point(screen.grid().display_offset(), at);
        match &mut screen.selection {
            Some(selection) if event.modifiers.shift => selection.update(point, side),
            selection => *selection = Some(Selection::new(kind, point, side)),
        }
        self.held = Some(Held::Selecting);
        cx.notify();
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, over: bool, cx: &mut Context<Self>) {
        let (at, side) = self.at(event.position);
        match self.held {
            Some(Held::Selecting) => {
                let mut screen = self.shell.screen.lock();
                // On through what was printed, past either end.
                if event.position.y < self.bounds.top() {
                    screen.scroll_display(Scroll::Delta(1));
                } else if event.position.y > self.bounds.bottom() {
                    screen.scroll_display(Scroll::Delta(-1));
                }
                let point = viewport_to_point(screen.grid().display_offset(), at);
                if let Some(selection) = &mut screen.selection {
                    selection.update(point, side);
                }
                cx.notify();
            }
            Some(Held::Followed(button)) if at != self.over => {
                self.follow(Mouse::Move(Some(button)), at, event.modifiers);
            }
            None if over && at != self.over => {
                self.follow(Mouse::Move(None), at, event.modifiers);
            }
            _ => {}
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        match self.held.take() {
            Some(Held::Followed(button)) => {
                let (at, _) = self.at(event.position);
                self.follow(Mouse::Button(button, false), at, event.modifiers);
            }
            Some(Held::Selecting) => {
                let mut screen = self.shell.screen.lock();
                if screen.selection.as_ref().is_some_and(Selection::is_empty) {
                    screen.selection = None;
                    cx.notify();
                }
            }
            None => {}
        }
    }

    fn scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.turned += event.delta.pixel_delta(self.cell.height).y / self.cell.height;
        let rows = self.turned.trunc();
        self.turned -= rows;
        if rows == 0. {
            return;
        }
        let (at, _) = self.at(event.position);
        let mode = self.shell.mode();
        for _ in 0..rows.abs() as usize {
            if self.follow(Mouse::Wheel(rows > 0.), at, event.modifiers) {
                continue;
            }
            // A program that has the whole screen scrolls by itself.
            if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
                let arrow = Keystroke {
                    key: if rows > 0. { "up" } else { "down" }.into(),
                    ..Default::default()
                };
                self.shell.send(keys::key(&arrow, mode).unwrap_or_default());
                continue;
            }
            let mut screen = self.shell.screen.lock();
            screen.scroll_display(Scroll::Delta(rows as i32));
            cx.notify();
            return;
        }
    }

    /// All that is on the screen, for who cannot see it.
    fn text(&self) -> String {
        let screen = self.shell.screen.lock();
        let offset = screen.grid().display_offset();
        let first = Place::new(0, Column(0));
        let last = Place::new(screen.screen_lines() - 1, screen.last_column());
        let [first, last] = [first, last].map(|place| viewport_to_point(offset, place));
        screen.bounds_to_string(first, last).trim_end().to_owned()
    }

    /// Have as many cells as `bounds` has room for.
    fn fit(&mut self, bounds: Bounds<Pixels>, cell: Size<Pixels>) {
        (self.bounds, self.cell) = (bounds, cell);
        let columns = (bounds.size.width / cell.width) as usize;
        let rows = (bounds.size.height / cell.height) as usize;
        let cells = Cells {
            columns: columns.max(term::MIN_COLUMNS),
            rows: rows.max(term::MIN_SCREEN_LINES),
        };
        if cells != self.cells {
            self.cells = cells;
            self.shell.screen.lock().resize(cells);
            self.shell.tell(Msg::Resize(window_size(cells, cell)));
        }
    }

    /// Lay out what to draw in `bounds`.
    fn draw(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Drawing {
        let theme = cx.theme();
        let font = Font {
            // Two letters are two cells, whatever they mean together.
            features: FontFeatures::disable_ligatures(),
            ..font(theme.mono_font_family.clone())
        };
        let (font_size, thumb) = (theme.mono_font_size, theme.scrollbar_thumb);
        let text = window.text_system().clone();
        let shape = |letters: SharedString, looks: &[(usize, Look)], width: Option<Pixels>| {
            let runs: Vec<TextRun> = looks
                .iter()
                .map(|(length, look)| look.run(*length, &font))
                .collect();
            text.shape_line(letters, font_size, &runs, width)
        };
        let palette = Palette::new(cx);
        let plain = Look {
            color: shown(palette.front),
            bold: false,
            italic: false,
            struck: false,
            line: None,
        };
        // One row right under the other, so that lines drawn with letters
        // meet.
        let one = shape("m".into(), &[(1, plain)], None);
        let cell = size(one.width, (one.ascent + one.descent).ceil());
        self.fit(bounds, cell);

        let active = self.focus.is_focused(window) && window.is_window_active() && !self.ended;
        let screen = self.shell.screen.lock();
        let picture = screen::picture(&screen, &palette, active);
        let (back, history) = (screen.grid().display_offset(), screen.history_size());
        drop(screen);

        // What touches must do so to the pixel, or a line shows between.
        let scale = window.scale_factor();
        let snap = |at: Pixels| (at * scale).round() / scale;
        let place = |row: f32, column: f32| {
            let x = bounds.left() + cell.width * column;
            point(snap(x), snap(bounds.top() + cell.height * row))
        };
        let area = |row: usize, columns: &Range<usize>| {
            let (start, end) = (columns.start as f32, columns.end as f32);
            Bounds::from_corners(place(row as f32, start), place(row as f32 + 1., end))
        };
        let Picture {
            filled,
            selected,
            cursor,
            blocks,
            pieces,
        } = picture;
        let filled = filled.iter().chain(&selected);
        let mut under: Vec<PaintQuad> = filled
            .map(
                |Filled {
                     row,
                     columns,
                     color,
                 }| fill(area(*row, columns), *color),
            )
            .collect();
        let mut over = Vec::new();
        let mut caret = Bounds::new(bounds.origin, cell);
        if let Some(cursor) = cursor.filter(|_| !self.ended) {
            caret = area(cursor.row, &cursor.columns);
            let edge = px(2.);
            match cursor.shape {
                CursorShape::Block => under.push(fill(caret, cursor.color)),
                CursorShape::Beam => {
                    let bar = size(edge, caret.size.height);
                    over.push(fill(Bounds::new(caret.origin, bar), cursor.color));
                }
                CursorShape::Underline => {
                    let from = point(caret.left(), caret.bottom() - edge);
                    let line = size(caret.size.width, edge);
                    over.push(fill(Bounds::new(from, line), cursor.color));
                }
                CursorShape::HollowBlock | CursorShape::Hidden => {
                    over.push(outline(caret, cursor.color, BorderStyle::Solid));
                }
            }
        }
        under.extend(blocks.iter().map(|block| {
            let [left, top, right, bottom] = block.part;
            let (row, column) = (block.row as f32, block.column as f32);
            let part = Bounds::from_corners(
                place(row + top, column + left),
                place(row + bottom, column + right),
            );
            fill(part, block.color)
        }));
        // All of a row stands on one line, whichever font it has.
        let base = |line: &ShapedLine| (cell.height + line.ascent - line.descent) / 2.;
        let write = |row: usize, column: usize, line: ShapedLine| {
            let x = bounds.left() + cell.width * column as f32;
            let y = bounds.top() + cell.height * row as f32 + base(&one) - base(&line);
            (point(x, y), line)
        };
        let mut lines: Vec<_> = pieces
            .into_iter()
            .map(|piece| {
                let width = piece.even.then_some(cell.width);
                let line = shape(piece.text.into(), &piece.looks, width);
                write(piece.row, piece.columns.start, line)
            })
            .collect();
        // What an input method has so far stands where it will go.
        if !self.composed.is_empty() {
            let look = Look {
                line: Some((plain.color, false)),
                ..plain
            };
            let composed = SharedString::from(self.composed.clone());
            let line = shape(composed, &[(self.composed.len(), look)], None);
            let room = size(line.width, cell.height);
            under.push(fill(Bounds::new(caret.origin, room), shown(palette.back)));
            lines.push((caret.origin, line));
        }
        // How far back it is, only while it is.
        if back > 0 {
            let all = (history + self.cells.rows) as f32;
            let height = bounds.size.height;
            let top = height * ((history - back) as f32 / all);
            let bar = size(
                px(4.),
                (height * (self.cells.rows as f32 / all)).max(px(24.)),
            );
            let top = top.min(height - bar.height);
            let from = point(bounds.right() + px(6.), bounds.top() + top);
            over.push(fill(Bounds::new(from, bar), thumb).corner_radii(px(2.)));
        }
        Drawing {
            hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
            under,
            lines,
            height: cell.height,
            over,
            caret,
        }
    }
}

impl Look {
    fn run(&self, len: usize, font: &Font) -> TextRun {
        let font = Font {
            weight: if self.bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            },
            style: if self.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            ..font.clone()
        };
        TextRun {
            len,
            font,
            color: self.color,
            background_color: None,
            underline: self.line.map(|(color, wavy)| UnderlineStyle {
                thickness: px(1.),
                color: Some(color),
                wavy,
            }),
            strikethrough: self.struck.then_some(StrikethroughStyle {
                thickness: px(1.),
                color: Some(self.color),
            }),
        }
    }
}

/// What to draw, in this order.
struct Drawing {
    hitbox: Hitbox,
    under: Vec<PaintQuad>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    /// How high each of them is.
    height: Pixels,
    over: Vec<PaintQuad>,
    /// Where the next letter goes.
    caret: Bounds<Pixels>,
}

impl Drawing {
    fn paint(self, terminal: Entity<Terminal>, window: &mut Window, cx: &mut App) {
        for quad in self.under {
            window.paint_quad(quad);
        }
        for (from, line) in self.lines {
            // A letter no font has is left out.
            let _ = line.paint(from, self.height, TextAlign::Left, None, window, cx);
        }
        for quad in self.over {
            window.paint_quad(quad);
        }
        let focus = terminal.read(cx).focus.clone();
        let typing = Typing {
            terminal: terminal.clone(),
            caret: self.caret,
        };
        window.handle_input(&focus, typing, cx);
        // The mouse may leave while a button is down.
        let (moved, hitbox) = (terminal.clone(), self.hitbox);
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase.bubble() {
                let over = hitbox.is_hovered(window);
                moved.update(cx, |this, cx| this.mouse_moved(event, over, cx));
            }
        });
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase.capture() {
                terminal.update(cx, |this, cx| this.mouse_up(event, cx));
            }
        });
    }
}

impl Render for Terminal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (this, painted) = (cx.entity(), cx.entity());
        let drawing = canvas(
            move |bounds, window, cx| this.update(cx, |this, cx| this.draw(bounds, window, cx)),
            move |_, drawing, window, cx| drawing.paint(painted, window, cx),
        );
        let note = self.ended.then(|| {
            let how = match self.code {
                Some(code) => format!("The shell ended by itself, with exit code {code}."),
                None => "The shell ended by itself.".into(),
            };
            theme::note(cx).px(PADDING.left).pb(PADDING.top).child(how)
        });
        v_flex()
            .size_full()
            .child(
                div()
                    .id("terminal")
                    .role(Role::Terminal)
                    .aria_label(self.name.clone())
                    .aria_value(self.text())
                    .test_support()
                    .track_focus(&self.focus)
                    .key_context(CONTEXT)
                    .on_key_down(cx.listener(Self::key_down))
                    .on_action(cx.listener(|this, _: &input::Copy, _, cx| this.copy(cx)))
                    .on_action(cx.listener(|this, _: &input::Paste, _, cx| this.paste(cx)))
                    .on_action(cx.listener(|this, _: &input::SelectAll, _, cx| this.select_all(cx)))
                    .on_action(cx.listener(|this, _: &Clear, _, cx| this.clear(cx)))
                    .on_any_mouse_down(cx.listener(Self::mouse_down))
                    .on_scroll(cx.listener(Self::scroll))
                    .flex_1()
                    .min_h_0()
                    .paddings(PADDING)
                    .cursor_text()
                    .child(drawing.size_full()),
            )
            .children(note)
    }
}

/// Takes what is typed as text, also from an input method, which shows what it
/// has so far.
struct Typing {
    terminal: Entity<Terminal>,
    caret: Bounds<Pixels>,
}

impl InputHandler for Typing {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        let length = self.terminal.read(cx).composed.encode_utf16().count();
        (length > 0).then_some(0..length)
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.terminal.update(cx, |this, cx| {
            this.composed.clear();
            this.write(text.replace('\n', "\r").into_bytes(), cx);
            cx.notify();
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.terminal.update(cx, |this, cx| {
            this.composed = text.to_owned();
            cx.notify();
        });
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        self.terminal.update(cx, |this, cx| {
            this.composed.clear();
            cx.notify();
        });
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        Some(self.caret)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }

    /// A key that is held repeats, rather than offer accents.
    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use alacritty_terminal::event::Event;
    use alacritty_terminal::grid::Dimensions as _;
    use alacritty_terminal::index::{Column, Line, Point as Place};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::{Cells, Shell};

    const SMALL: Cells = Cells {
        columns: 60,
        rows: 10,
    };

    /// Wait until the screen says `wanted`, and give all of what it says.
    fn wait_for(shell: &Shell, wanted: &str) -> String {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let screen = shell.screen.lock();
            let last = Place::new(screen.bottommost_line(), screen.last_column());
            let text = screen.bounds_to_string(Place::new(Line(0), Column(0)), last);
            drop(screen);
            if text.contains(wanted) {
                return text;
            }
            assert!(Instant::now() < until, "no {wanted:?} in {text:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Its exit code, once it has ended.
    fn wait_for_end(events: &mut UnboundedReceiver<Event>) -> Option<i32> {
        let until = Instant::now() + Duration::from_secs(20);
        let mut code = None;
        loop {
            match events.try_recv() {
                Ok(Event::ChildExit(status)) => code = status.code(),
                Ok(Event::Exit) => return code,
                Ok(_) => {}
                Err(_) => {
                    assert!(Instant::now() < until, "it goes on");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    #[test]
    fn a_shell_runs_in_the_folder_until_it_is_told_to_end() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("hello-from-here"), "").unwrap();
        let started = Shell::start("/bin/sh".into(), folder.path(), SMALL);
        let (shell, mut events) = started.unwrap();
        shell.send(b"ls; stty size; echo $TERM $((40 + 2))\r");
        let text = wait_for(&shell, "xterm-256color 42");
        assert!(text.contains("hello-from-here"), "{text}");
        assert!(text.contains("10 60"), "{text}");
        shell.send(b"exit 3\r");
        assert_eq!(wait_for_end(&mut events), Some(3));
    }

    #[test]
    fn closing_it_ends_what_runs_in_it() {
        let folder = tempfile::tempdir().unwrap();
        let mark = folder.path().join("ended");
        // Bash forwards the hangup to its foreground job on both systems.
        let started = Shell::start("/bin/bash".into(), folder.path(), SMALL);
        let (shell, _events) = started.unwrap();
        shell.send(
            b"bash -c 'trap \"touch ended; exit\" HUP; echo up; while :; do sleep 0.1; done'\r",
        );
        // Once as it is typed, and once as it is printed.
        wait_for(&shell, "\nup");
        assert!(!mark.exists());
        drop(shell);
        let until = Instant::now() + Duration::from_secs(20);
        while !mark.exists() {
            assert!(Instant::now() < until, "it goes on");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_folder_or_shell_that_is_gone_is_said() {
        let folder = tempfile::tempdir().unwrap();
        let gone = folder.path().join("gone");
        let failed = Shell::start("/bin/sh".into(), &gone, SMALL).err().unwrap();
        assert!(format!("{failed:#}").contains("gone is not there any more"));
        let failed = Shell::start("/no/shell".into(), folder.path(), SMALL);
        let failed = format!("{:#}", failed.err().unwrap());
        assert!(failed.contains("The terminal could not start"), "{failed}");
        assert!(failed.contains("/no/shell"), "{failed}");
    }
}
