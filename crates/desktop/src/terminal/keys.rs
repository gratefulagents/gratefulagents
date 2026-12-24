//! What keys, the mouse and pasted text are to a shell and what runs in it:
//! the bytes a terminal has sent for them since xterm. Text that is typed is
//! none of this. It arrives as text, with its accents and input methods.

use alacritty_terminal::index::Point;
use alacritty_terminal::term::TermMode;
use gpui_kit::{Keystroke, Modifiers};

/// What `key` sends, or nothing if it types text or is not for the shell.
pub fn key(key: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let Modifiers {
        control,
        alt,
        shift,
        platform,
        ..
    } = key.modifiers;
    let name = key.key.as_str();
    if platform {
        // To the ends of the line, as anywhere on a Mac, in the way that
        // shells know.
        let sent = match name {
            "left" => "\x01",
            "right" => "\x05",
            "backspace" => "\x15",
            "delete" => "\x0b",
            _ => return None,
        };
        return Some(sent.into());
    }
    let esc = |rest: &str| Some(format!("\x1b{rest}").into_bytes());
    if alt && !control && !shift {
        // By whole words, and a Return that is part of the text.
        match name {
            "left" => return esc("b"),
            "right" => return esc("f"),
            "backspace" => return esc("\x7f"),
            "delete" => return esc("d"),
            "enter" => return esc("\r"),
            // Not the space that no shell takes for one.
            "space" => return Some(b" ".into()),
            _ => {}
        }
    }
    let held = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(control);
    // Those that end in a letter, as the arrows do.
    let lettered = |letter: char, always: bool| match held {
        1 if always || mode.contains(TermMode::APP_CURSOR) => esc(&format!("O{letter}")),
        1 => esc(&format!("[{letter}")),
        _ => esc(&format!("[1;{held}{letter}")),
    };
    let numbered = |number: u8| match held {
        1 => esc(&format!("[{number}~")),
        _ => esc(&format!("[{number};{held}~")),
    };
    match name {
        "up" => lettered('A', false),
        "down" => lettered('B', false),
        "right" => lettered('C', false),
        "left" => lettered('D', false),
        "end" => lettered('F', false),
        "home" => lettered('H', false),
        "f1" => lettered('P', true),
        "f2" => lettered('Q', true),
        "f3" => lettered('R', true),
        "f4" => lettered('S', true),
        "insert" => numbered(2),
        "delete" => numbered(3),
        "pageup" => numbered(5),
        "pagedown" => numbered(6),
        "f5" => numbered(15),
        "f6" => numbered(17),
        "f7" => numbered(18),
        "f8" => numbered(19),
        "f9" => numbered(20),
        "f10" => numbered(21),
        "f11" => numbered(23),
        "f12" => numbered(24),
        "escape" => Some(b"\x1b".into()),
        // A line of its own to programs that take several, and as good as
        // Return to a shell.
        "enter" if shift => Some(b"\n".into()),
        "enter" => Some(b"\r".into()),
        "tab" if control => None,
        "tab" if shift => esc("[Z"),
        "tab" => Some(b"\t".into()),
        "backspace" if control => Some(b"\x08".into()),
        "backspace" => Some(b"\x7f".into()),
        _ if control => {
            let sent = controlled(name)?;
            Some(match alt {
                true => vec![0x1b, sent],
                false => vec![sent],
            })
        }
        _ => None,
    }
}

/// What a key sends while Control is held.
fn controlled(name: &str) -> Option<u8> {
    let mut letters = name.bytes();
    let sent = match (letters.next(), letters.next()) {
        _ if name == "space" => 0,
        (Some(letter @ b'a'..=b'z'), None) => letter - b'a' + 1,
        (Some(b'@' | b'2'), None) => 0,
        (Some(b'[' | b'3'), None) => 0x1b,
        (Some(b'\\' | b'4'), None) => 0x1c,
        (Some(b']' | b'5'), None) => 0x1d,
        (Some(b'^' | b'6'), None) => 0x1e,
        (Some(b'_' | b'-' | b'/' | b'7'), None) => 0x1f,
        (Some(b'?' | b'8'), None) => 0x7f,
        _ => return None,
    };
    Some(sent)
}

/// What `text` sends when it is pasted. A program that asked for it is told
/// where it starts and ends, so that no line of it runs by itself, and nothing
/// in it can say that it ended.
pub fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let text = text.replace('\x1b', "");
        return format!("\x1b[200~{text}\x1b[201~").into_bytes();
    }
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

/// What the mouse does, for a program that follows it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mouse {
    /// A button goes down or up, counted from the left.
    Button(u8, bool),
    /// It moves with a button down, or with none.
    Move(Option<u8>),
    /// The wheel turns, up or down.
    Wheel(bool),
}

/// What `mouse` sends at the cell `at` of the screen, if the program that runs
/// asked for it.
pub fn mouse(mouse: Mouse, at: Point<usize>, held: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    let asked = match mouse {
        Mouse::Button(..) | Mouse::Wheel(_) => TermMode::MOUSE_MODE,
        Mouse::Move(Some(_)) => TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION,
        Mouse::Move(None) => TermMode::MOUSE_MOTION,
    };
    if !mode.intersects(asked) {
        return None;
    }
    const NONE: u8 = 3;
    const MOVED: u8 = 32;
    let button = match mouse {
        Mouse::Button(button, _) => button,
        Mouse::Move(button) => MOVED + button.unwrap_or(NONE),
        Mouse::Wheel(up) => 64 + u8::from(!up),
    };
    let held = 4 * u8::from(held.shift) + 8 * u8::from(held.alt) + 16 * u8::from(held.control);
    let up = matches!(mouse, Mouse::Button(_, false));
    let (column, line) = (at.column.0 + 1, at.line + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if up { 'm' } else { 'M' };
        return Some(format!("\x1b[<{};{column};{line}{end}", button + held).into_bytes());
    }
    // The first way it was done has a letter for each number, and does not
    // say which button went up.
    let mut sent = b"\x1b[M".to_vec();
    sent.push(32 + held + if up { NONE } else { button });
    for number in [column, line] {
        let letter = u32::try_from(number + 32).ok().and_then(char::from_u32)?;
        match u8::try_from(letter) {
            Ok(byte) if !mode.contains(TermMode::UTF8_MOUSE) => sent.push(byte),
            Err(_) if !mode.contains(TermMode::UTF8_MOUSE) => return None,
            _ => sent.extend(letter.encode_utf8(&mut [0; 4]).bytes()),
        }
    }
    Some(sent)
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::index::Column;

    use super::*;

    fn sent(name: &'static str, mode: TermMode) -> Option<String> {
        let sent = key(&Keystroke::parse(name).unwrap(), mode)?;
        Some(String::from_utf8(sent).unwrap())
    }

    #[test]
    fn keys_that_type_no_text_send_what_programs_know() {
        let known = [
            ("enter", "\r"),
            ("shift-enter", "\n"),
            ("alt-enter", "\x1b\r"),
            ("tab", "\t"),
            ("shift-tab", "\x1b[Z"),
            ("escape", "\x1b"),
            ("backspace", "\x7f"),
            ("up", "\x1b[A"),
            ("ctrl-right", "\x1b[1;5C"),
            ("shift-alt-left", "\x1b[1;4D"),
            ("end", "\x1b[F"),
            ("delete", "\x1b[3~"),
            ("shift-pageup", "\x1b[5;2~"),
            ("f1", "\x1bOP"),
            ("shift-f1", "\x1b[1;2P"),
            ("f5", "\x1b[15~"),
            ("f12", "\x1b[24~"),
            ("ctrl-c", "\x03"),
            ("ctrl-shift-c", "\x03"),
            ("ctrl-alt-c", "\x1b\x03"),
            ("ctrl-space", "\0"),
            ("ctrl-[", "\x1b"),
            ("ctrl-_", "\x1f"),
        ];
        for (name, wanted) in known {
            assert_eq!(
                sent(name, TermMode::NONE).as_deref(),
                Some(wanted),
                "{name}"
            );
        }
    }

    #[test]
    fn words_and_lines_are_as_anywhere_on_a_mac() {
        let known = [
            ("alt-left", "\x1bb"),
            ("alt-right", "\x1bf"),
            ("alt-backspace", "\x1b\x7f"),
            ("alt-space", " "),
            ("cmd-left", "\x01"),
            ("cmd-right", "\x05"),
            ("cmd-backspace", "\x15"),
        ];
        for (name, wanted) in known {
            assert_eq!(
                sent(name, TermMode::NONE).as_deref(),
                Some(wanted),
                "{name}"
            );
        }
    }

    #[test]
    fn text_and_the_keys_of_the_app_send_nothing() {
        for name in ["a", "shift-a", "alt-l", "space", "cmd-n", "cmd-up", "f13"] {
            assert_eq!(sent(name, TermMode::NONE), None, "{name}");
        }
    }

    #[test]
    fn arrows_follow_a_program_that_asks_for_others() {
        let asked = TermMode::APP_CURSOR;
        assert_eq!(sent("up", asked).as_deref(), Some("\x1bOA"));
        assert_eq!(sent("home", asked).as_deref(), Some("\x1bOH"));
        assert_eq!(sent("shift-up", asked).as_deref(), Some("\x1b[1;2A"));
    }

    #[test]
    fn what_is_pasted_cannot_run_by_itself() {
        let asked = TermMode::BRACKETED_PASTE;
        assert_eq!(
            paste("ls\nrm x\x1b[201~\n", asked),
            b"\x1b[200~ls\nrm x[201~\n\x1b[201~"
        );
        // Without it, a line ends as one that is typed does.
        assert_eq!(paste("a\r\nb\nc", TermMode::NONE), b"a\rb\rc");
    }

    #[test]
    fn the_mouse_is_for_programs_that_ask() {
        let at = Point::new(4, Column(9));
        let none = Modifiers::none();
        let click = Mouse::Button(0, true);
        assert_eq!(mouse(click, at, none, TermMode::NONE), None);
        let asked = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(mouse(click, at, none, asked).unwrap(), b"\x1b[M *%");
        assert_eq!(mouse(Mouse::Move(Some(0)), at, none, asked), None);
        let asked = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        let sent = |what, held| {
            let sent = mouse(what, at, held, asked)?;
            Some(String::from_utf8(sent).unwrap())
        };
        assert_eq!(sent(click, none).unwrap(), "\x1b[<0;10;5M");
        let up = Mouse::Button(2, false);
        assert_eq!(sent(up, Modifiers::alt()).unwrap(), "\x1b[<10;10;5m");
        let drag = Mouse::Move(Some(0));
        assert_eq!(sent(drag, none).unwrap(), "\x1b[<32;10;5M");
        assert_eq!(sent(Mouse::Move(None), none), None);
        assert_eq!(sent(Mouse::Wheel(false), none).unwrap(), "\x1b[<65;10;5M");
    }

    #[test]
    fn the_first_way_to_tell_of_the_mouse_ends_where_its_letters_do() {
        let none = Modifiers::none();
        let asked = TermMode::MOUSE_REPORT_CLICK;
        let far = Point::new(0, Column(300));
        assert_eq!(mouse(Mouse::Wheel(true), far, none, asked), None);
        let asked = asked | TermMode::UTF8_MOUSE;
        let sent = mouse(Mouse::Wheel(true), far, none, asked).unwrap();
        assert_eq!(String::from_utf8(sent).unwrap(), "\x1b[M`ō!");
    }
}
