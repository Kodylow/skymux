//! Shows typed letters at once in a remote terminal, instead of when their echo arrives.
//!
//! SkyMux keeps a copy of the screen from what the other side sends. A typed letter becomes a guess: this
//! letter will appear where the cursor is. Guesses are drawn over the real screen, underlined, until the
//! echo comes, and removed if it doesn't come. The idea is from mosh (<https://mosh.org>).
//!
//! After Enter, an arrow or any other key, nobody knows yet whether letters are echoed: it may be a
//! password. So nothing is drawn until the echo of one letter typed since has arrived. The same goes after
//! any output that is more than an echo, because it may be the question for a password.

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
    /// The letter's place, or the place that a backspace empties.
    at: Place,
    /// `None` for a backspace.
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
    /// The row of the cursor and the text before it, as of the last output.
    line: (u16, String),
    /// When guesses that cancel each other out, such as a letter and a backspace, count as having come true.
    settles_at: Option<Instant>,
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
            line: (0, String::new()),
            settles_at: None,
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

    fn read_line(&self) -> (u16, String) {
        let Place { row, col } = self.cursor();
        let cells = (0..col).filter_map(|col| self.screen.screen().cell(row, col));
        let cells = cells.filter(|cell| !cell.is_wide_continuation());
        let texts = cells.map(|cell| match cell.contents() {
            "" => " ",
            text => text,
        });
        (row, texts.collect())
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
                let col = at.col - 1;
                (Place { col, ..at }, None)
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

    /// Drops the guesses that came true, or all of them if the output is anything but their echo.
    fn compare(&mut self, now: Instant) {
        let line = self.read_line();
        let (row, mut text) = std::mem::replace(&mut self.line, line);
        self.settles_at = None;
        let mut came_true = (text == self.line.1).then_some(0);
        for (i, guess) in self.guesses.iter().enumerate() {
            match guess.letter {
                Some(letter) => text.push(letter.into()),
                None => drop(text.pop()),
            }
            if text != self.line.1 {
                continue;
            }
            let settles_at = guess.since + self.delay * 3 / 2;
            if came_true.is_none() || settles_at <= now {
                came_true = Some(i + 1);
            } else {
                self.settles_at.get_or_insert(settles_at);
            }
        }
        let Some(count) = came_true.filter(|_| row == self.line.0) else {
            self.give_up();
            self.is_lost = false;
            return;
        };
        for guess in self.guesses.drain(..count) {
            // Other signs prove nothing: a question for a password may show each letter as a star.
            if guess.letter.is_some_and(|l| l.is_ascii_alphanumeric()) {
                self.echoed_era = Some(guess.era);
                let waited = now.duration_since(guess.since);
                self.delay = if self.delay.is_zero() {
                    waited
                } else {
                    (self.delay * 3 + waited) / 4
                };
            }
        }
    }

    fn gives_up_at(&self) -> Option<Instant> {
        let first = self.guesses.first()?;
        Some(first.since + LONGEST_WAIT.max(self.delay * 3))
    }

    /// When to call [`Self::tick`], if nothing happens before.
    pub(super) fn wake_at(&self) -> Option<Instant> {
        self.gives_up_at().into_iter().chain(self.settles_at).min()
    }

    /// Gives up on echoes that don't come.
    pub(super) fn tick(&mut self, now: Instant) -> Vec<u8> {
        if self.wake_at().is_none_or(|at| at > now) {
            return Vec::new();
        }
        let mut out = self.hide();
        self.compare(now);
        if self.gives_up_at().is_some_and(|at| at <= now) {
            self.give_up();
            self.is_lost = false;
        }
        out += &self.show();
        out.into_bytes()
    }

    pub(super) fn resize(&mut self, rows: NonZeroU16, cols: NonZeroU16) {
        // The terminal moves its lines around by itself, so there is nothing to put back.
        self.drawn.clear();
        self.give_up();
        self.screen.set_size(rows, cols);
        self.line = self.read_line();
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
    fn a_password_never_shows_after_an_echo_either() {
        // What is typed after Enter, what arrives then, and what was echoed of it.
        for (typed, output) in [
            // The far system echoes what comes before the program stops that.
            ("x", &["x", "[sudo] pass: "][..]),
            ("x", &["x[sudo] pass: "]),
            // The question starts with the same letter, or covers the line and ends in the same place.
            ("P", &["Password: "]),
            ("x", &["x", "\r: "]),
            ("x", &["x", "\x1b[1;1HKey for the server\x1b[1;1H"]),
            // Stars for letters.
            ("", &["Password: "]),
            ("*", &["*"]),
        ] {
            let mut desk = at_a_prompt();
            desk.types("\r");
            desk.gets("\r\n");
            desk.types(typed);
            let mut line = String::new();
            for output in output {
                line = desk.gets(output);
            }
            for key in ["e", "c", "r", "e", "t"] {
                assert_eq!(desk.types(key), line, "{typed} {output:?}");
            }
        }
        // A menu that takes one key without Enter.
        let mut desk = at_a_prompt();
        desk.types("s");
        desk.gets("s");
        desk.gets("\r\nPassword: ");
        assert_eq!(desk.types("secret"), "Password: ");
    }

    #[test]
    fn a_letter_taken_back_at_once_settles() {
        let mut desk = at_a_prompt();
        desk.types("x");
        assert_eq!(desk.types("\x7f"), "me$ l");
        assert_eq!(desk.gets("x\x08 \x08"), "me$ l");
        let at = desk.typing.wake_at().unwrap();
        let out = desk.typing.tick(at);
        desk.terminal.process(&out);
        assert!(desk.is_true() && desk.typing.wake_at().is_none());
        assert_eq!(desk.types("s"), "me$ ls");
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
