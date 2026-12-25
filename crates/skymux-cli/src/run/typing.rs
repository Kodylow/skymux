//! Shows typed letters at once in a remote terminal, instead of when their echo arrives.
//!
//! SkyMux keeps a copy of the screen from what the other side sends. A typed letter becomes a guess: this
//! letter will appear where the cursor is. Guesses are drawn over the real screen, underlined, until the
//! echo comes, and removed if it doesn't come. The idea is from mosh (<https://mosh.org>).
//!
//! After Enter, an arrow or any other key, nobody knows yet whether letters are echoed: it may be a
//! password. So nothing is drawn until the echo of one letter typed since has arrived.

use std::fmt::Write;
use std::num::NonZeroU16;
use std::time::{Duration, Instant};
use vt100::{Cell, Color, Parser};

/// On quicker connections the echo is soon enough.
const WORTH_IT: Duration = Duration::from_millis(60);
/// An echo that takes this long, and three times as long as others, isn't coming.
const LONGEST_WAIT: Duration = Duration::from_secs(2);
/// More at once is a paste.
const TYPED_AT_ONCE: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Place {
    row: u16,
    col: u16,
}

struct Guess {
    at: Place,
    /// Empty after a backspace.
    letter: Option<u8>,
    era: u64,
    since: Instant,
}

/// Where the output is between two chunks. Drawing in the middle of a sequence would break it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Within {
    Text,
    /// This many bytes of a letter are missing.
    Letter(u8),
    Escape,
    /// `ESC [ …`
    Control,
    /// `ESC ] …` and others, which end with BEL or `ESC \`.
    Words,
    WordsEscape,
}

impl Within {
    fn after(self, byte: u8) -> Self {
        match (self, byte) {
            (Self::Words, 0x1b) => Self::WordsEscape,
            (Self::Words, 0x07) => Self::Text,
            (Self::Words, _) => Self::Words,
            (Self::WordsEscape, b'\\') => Self::Text,
            (_, 0x1b) => Self::Escape,
            (Self::Escape | Self::WordsEscape, b'[') => Self::Control,
            (Self::Escape | Self::WordsEscape, b']' | b'P' | b'X' | b'^' | b'_') => Self::Words,
            // Such as `ESC ( B`.
            (Self::Escape | Self::WordsEscape, 0x20..=0x2f) => Self::Escape,
            (Self::Control, 0x00..=0x3f) => Self::Control,
            (Self::Letter(2..), 0x80..=0xbf) => {
                let Self::Letter(left) = self else {
                    return Self::Text;
                };
                Self::Letter(left - 1)
            }
            (Self::Text | Self::Letter(_), 0xc2..=0xdf) => Self::Letter(1),
            (Self::Text | Self::Letter(_), 0xe0..=0xef) => Self::Letter(2),
            (Self::Text | Self::Letter(_), 0xf0..=0xf4) => Self::Letter(3),
            _ => Self::Text,
        }
    }
}

pub(super) struct Typing {
    screen: Parser,
    within: Within,
    guesses: Vec<Guess>,
    /// Counts up at each key that could change whether letters are echoed.
    era: u64,
    /// The last era in which an echo came.
    echoed_era: Option<u64>,
    /// Set until something arrives after such a key, because the cursor may be anywhere.
    is_lost: bool,
    /// Where typing began in this line. A backspace takes nothing before it.
    began: Option<Place>,
    /// How long an echo takes.
    delay: Duration,
    drawn: Vec<Place>,
}

fn write_color(to: &mut String, color: Color, base: u8) {
    let _ = match color {
        Color::Default => Ok(()),
        Color::Idx(i) => write!(to, ";{};5;{i}", base + 8),
        Color::Rgb(r, g, b) => write!(to, ";{};2;{r};{g};{b}", base + 8),
    };
}

/// Draws a cell as it was.
fn write_cell(to: &mut String, cell: &Cell) {
    to.push_str("\x1b[0");
    let styles = [
        (cell.bold(), ";1"),
        (cell.dim(), ";2"),
        (cell.italic(), ";3"),
        (cell.underline(), ";4"),
        (cell.inverse(), ";7"),
    ];
    to.extend(
        styles
            .iter()
            .filter(|(is_on, _)| *is_on)
            .map(|(_, code)| *code),
    );
    write_color(to, cell.fgcolor(), 30);
    write_color(to, cell.bgcolor(), 40);
    to.push('m');
    // An empty place is not the same as a space, for example when the person copies the line.
    to.push_str(if cell.has_contents() {
        cell.contents()
    } else {
        "\x1b[X"
    });
}

fn go_to(to: &mut String, at: Place) {
    let _ = write!(to, "\x1b[{};{}H", at.row + 1, at.col + 1);
}

impl Typing {
    pub(super) fn new(rows: NonZeroU16, cols: NonZeroU16) -> Self {
        Self {
            screen: Parser::new(rows, cols, 0),
            within: Within::Text,
            guesses: Vec::new(),
            era: 0,
            echoed_era: None,
            is_lost: true,
            began: None,
            delay: Duration::ZERO,
            drawn: Vec::new(),
        }
    }

    fn cursor(&self) -> Place {
        let (row, col) = self.screen.screen().cursor_position();
        Place { row, col }
    }

    /// Where the next letter goes, if every guess is right.
    fn next(&self) -> Place {
        self.guesses.last().map_or_else(
            || self.cursor(),
            |guess| Place {
                col: guess.at.col + u16::from(guess.letter.is_some()),
                ..guess.at
            },
        )
    }

    fn is_blank(&self, row: u16, col: u16) -> bool {
        let cell = self.screen.screen().cell(row, col);
        cell.is_some_and(|cell| !cell.is_wide_continuation() && matches!(cell.contents(), "" | " "))
    }

    fn start_era(&mut self) {
        self.era += 1;
        self.is_lost = true;
        self.began = None;
    }

    fn give_up(&mut self) {
        self.guesses.clear();
        self.start_era();
    }

    /// Takes what the person typed, and returns what to write to the terminal.
    pub(super) fn typed(&mut self, keys: &[u8], now: Instant) -> Vec<u8> {
        let mut out = self.hide();
        if keys.len() > TYPED_AT_ONCE {
            self.start_era();
        } else {
            for key in keys {
                self.guess(*key, now);
            }
        }
        out += &self.show();
        out.into_bytes()
    }

    fn guess(&mut self, key: u8, now: Instant) {
        if self.is_lost && (key == 0x7f || (0x20..0x7f).contains(&key)) {
            return;
        }
        let at = self.next();
        let (_, cols) = self.screen.screen().size();
        let is_erased = |col| {
            let mut here = self.guesses.iter().rev();
            here.find(|guess| guess.at == Place { col, ..at })
                .is_some_and(|g| g.letter.is_none())
        };
        let is_end_of_line =
            (at.col..cols.get()).all(|col| self.is_blank(at.row, col) || is_erased(col));
        let (at, letter) = match key {
            // The last place in a line is where terminals differ.
            0x20..0x7f if is_end_of_line && at.col + 1 < cols.get() => (at, Some(key)),
            0x7f if is_end_of_line
                && self
                    .began
                    .is_some_and(|b| b.row == at.row && b.col < at.col) =>
            {
                let at = Place {
                    col: at.col - 1,
                    ..at
                };
                self.guesses.retain(|guess| guess.at != at);
                (at, None)
            }
            _ => return self.start_era(),
        };
        self.began.get_or_insert(at);
        self.guesses.push(Guess {
            at,
            letter,
            era: self.era,
            since: now,
        });
    }

    /// Takes what the other side sent, and returns what to write to the terminal.
    pub(super) fn arrived(&mut self, bytes: &[u8], now: Instant) -> Vec<u8> {
        let mut out = self.hide().into_bytes();
        out.extend_from_slice(bytes);
        self.screen.process(bytes);
        self.within = bytes
            .iter()
            .fold(self.within, |within, byte| within.after(*byte));
        self.is_lost = false;
        self.compare(now);
        out.extend_from_slice(self.show().as_bytes());
        out
    }

    /// Drops the guesses that came true, and all of them if one is wrong.
    fn compare(&mut self, now: Instant) {
        let cursor = self.cursor();
        while let Some(guess) = self.guesses.first() {
            let Place { row, col } = guess.at;
            let waited = now.duration_since(guess.since);
            let Some(letter) = guess.letter else {
                // Nothing shows whether an erased place is empty already or still.
                if waited < self.delay * 3 / 2 {
                    return;
                }
                self.guesses.remove(0);
                continue;
            };
            if row != cursor.row {
                return self.give_up();
            }
            let cell = self.screen.screen().cell(row, col);
            let is_there = cell.is_some_and(|cell| {
                cell.contents().as_bytes() == [letter] || (letter == b' ' && !cell.has_contents())
            });
            if is_there && cursor.col > col {
                // A space looks like nothing, so it proves nothing.
                if letter != b' ' {
                    self.echoed_era = Some(guess.era);
                    self.delay = if self.delay.is_zero() {
                        waited
                    } else {
                        (self.delay * 3 + waited) / 4
                    };
                }
                self.guesses.remove(0);
            } else if is_there || self.is_blank(row, col) {
                return;
            } else {
                return self.give_up();
            }
        }
    }

    /// When to call [`Self::tick`], if nothing happens before.
    pub(super) fn wake_at(&self) -> Option<Instant> {
        let first = self.guesses.first()?;
        Some(
            first.since
                + match first.letter {
                    Some(_) => LONGEST_WAIT.max(self.delay * 3),
                    None => self.delay * 3 / 2,
                },
        )
    }

    /// Gives up on echoes that don't come.
    pub(super) fn tick(&mut self, now: Instant) -> Vec<u8> {
        if self.wake_at().is_none_or(|at| at > now) {
            return Vec::new();
        }
        let mut out = self.hide();
        if self.guesses[0].letter.is_some() {
            self.give_up();
            self.is_lost = false;
        } else {
            self.compare(now);
        }
        out += &self.show();
        out.into_bytes()
    }

    pub(super) fn resize(&mut self, rows: NonZeroU16, cols: NonZeroU16) {
        // The terminal moves its lines around by itself, so there is nothing to put back.
        self.drawn.clear();
        self.give_up();
        self.screen.set_size(rows, cols);
    }

    /// Puts the real screen back.
    fn hide(&mut self) -> String {
        let mut out = String::new();
        if self.drawn.is_empty() {
            return out;
        }
        let screen = self.screen.screen();
        for at in self.drawn.drain(..) {
            if let Some(cell) = screen.cell(at.row, at.col) {
                go_to(&mut out, at);
                write_cell(&mut out, cell);
            }
        }
        out.push_str(&screen.cursor_state_formatted());
        out.push_str("\x1b[m");
        out.push_str(&screen.attributes_formatted());
        out
    }

    fn show(&mut self) -> String {
        let mut out = String::new();
        let is_echoed = |guess: &Guess| Some(guess.era) == self.echoed_era;
        if self.within != Within::Text
            || self.delay < WORTH_IT
            || self.guesses.is_empty()
            || !self.guesses.iter().all(is_echoed)
        {
            return out;
        }
        for guess in &self.guesses {
            go_to(&mut out, guess.at);
            match guess.letter {
                Some(letter) => {
                    let _ = write!(out, "\x1b[0;4m{}", char::from(letter));
                }
                None => out.push_str("\x1b[m\x1b[X"),
            }
            self.drawn.push(guess.at);
        }
        go_to(&mut out, self.next());
        out.push_str("\x1b[m");
        out.push_str(&self.screen.screen().attributes_formatted());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A person's terminal, and SkyMux in front of a far computer.
    struct Desk {
        typing: Typing,
        terminal: Parser,
        now: Instant,
    }

    impl Desk {
        fn new() -> Self {
            let size = |n| NonZeroU16::new(n).unwrap();
            Self {
                typing: Typing::new(size(5), size(20)),
                terminal: Parser::new(size(5), size(20), 0),
                now: Instant::now(),
            }
        }

        fn types(&mut self, keys: &str) -> String {
            let out = self.typing.typed(keys.as_bytes(), self.now);
            self.terminal.process(&out);
            self.now += Duration::from_millis(100);
            self.line()
        }

        fn gets(&mut self, bytes: &str) -> String {
            let out = self.typing.arrived(bytes.as_bytes(), self.now);
            self.terminal.process(&out);
            self.line()
        }

        /// The line with the cursor, up to the cursor.
        fn line(&self) -> String {
            let screen = self.terminal.screen();
            let (row, col) = screen.cursor_position();
            let line = screen.rows(0, 20).nth(row.into()).unwrap();
            format!("{:1$.1$}", line, col.into())
        }

        /// With nothing drawn over it, the terminal is what the far computer made of it.
        fn is_true(&self) -> bool {
            let (ours, theirs) = (self.typing.screen.screen(), self.terminal.screen());
            ours.state_formatted() == theirs.state_formatted()
        }
    }

    /// A shell that echoes, whose first echo has come.
    fn at_a_prompt() -> Desk {
        let mut desk = Desk::new();
        desk.gets("\x1b[32mme\x1b[m$ ");
        assert_eq!(
            desk.types("l"),
            "me$ ",
            "nothing shows that the shell echoes"
        );
        assert_eq!(desk.gets("l"), "me$ l");
        desk
    }

    #[test]
    fn letters_show_before_their_echo() {
        let mut desk = at_a_prompt();
        assert_eq!(desk.types("s"), "me$ ls");
        assert_eq!(desk.types(" -a"), "me$ ls -a");
        assert_eq!(desk.gets("s"), "me$ ls -a");
        assert!(!desk.is_true());
        assert_eq!(desk.gets(" -a"), "me$ ls -a");
        assert!(desk.is_true());
    }

    #[test]
    fn a_backspace_shows_at_once_but_never_takes_the_prompt() {
        let mut desk = at_a_prompt();
        desk.types("sx");
        assert_eq!(desk.types("\x7f"), "me$ ls");
        desk.now += Duration::from_secs(1);
        assert_eq!(desk.gets("sx\x08 \x08"), "me$ ls");
        assert!(desk.is_true());
        assert_eq!(desk.types("\x7f\x7f\x7f\x7f"), "me$ ");
    }

    #[test]
    fn a_password_never_shows() {
        let mut desk = at_a_prompt();
        desk.types("\r");
        assert_eq!(desk.types("s"), "me$ l", "typed before the question came");
        desk.gets("\r\nPassword: ");
        for key in ["e", "c", "r", "e", "t"] {
            assert_eq!(desk.types(key), "Password: ");
        }
        desk.gets("\r\nme$ ");
        assert!(desk.is_true());
    }

    #[test]
    fn a_wrong_guess_goes_away() {
        let mut desk = at_a_prompt();
        assert_eq!(desk.types("j"), "me$ lj");
        // An editor that takes `j` for a step down.
        assert_eq!(desk.gets("\r\nnext"), "next");
        assert!(desk.is_true());
        assert_eq!(desk.types("j"), "next");

        let mut desk = at_a_prompt();
        assert_eq!(desk.types("q"), "me$ lq");
        let out = desk.typing.tick(desk.now + LONGEST_WAIT);
        desk.terminal.process(&out);
        assert_eq!(desk.line(), "me$ l");
        assert!(desk.is_true());
    }

    #[test]
    fn nothing_is_drawn_in_the_middle_of_a_sequence_or_letter() {
        for text in [
            "\x1b[1;31mred\x1b[m",
            "\x1b]0;title\x07x",
            "\x1b]0;t\x1b\\x",
            "é",
            "中",
            "\x1b(Bx",
            "👋",
        ] {
            let mut desk = at_a_prompt();
            desk.types("s");
            for byte in format!("s\r\n{text}\r\n").bytes() {
                let out = desk.typing.arrived(&[byte], desk.now);
                desk.terminal.process(&out);
            }
            assert!(desk.is_true(), "{text:?}");
        }
    }

    #[test]
    fn a_quick_connection_is_left_alone() {
        let mut desk = Desk::new();
        desk.gets("$ ");
        desk.typing.typed(b"l", desk.now);
        desk.gets("l");
        assert_eq!(desk.typing.typed(b"s", desk.now), b"");
    }
}
