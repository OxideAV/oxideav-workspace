//! One-line terminal UI.
//!
//! Drawn on the final terminal row when stdout is a TTY. Falls through to
//! plain stderr progress lines otherwise.
//!
//! On Linux, fullrust and macOS the terminal is driven directly: raw mode
//! through oscall's termios, keys read from stdin and decoded by
//! [`parse_keys`], and the status line drawn with ANSI sequences. Static
//! fullrust builds have no libc, so this path cannot go through crossterm.
//! The Windows console keeps crossterm, which speaks its API.

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use crate::driver::{PlayerEvent, SeekDir};
use crate::timings::format_duration;

/// A key press, as far as the player's bindings care.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    /// A letter typed with Ctrl held, lowercase.
    Ctrl(char),
    Esc,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
}

/// Returns true when stdout looks like an interactive terminal.
pub fn stdout_is_tty() -> bool {
    io::stdout().is_terminal()
}

/// Idempotent terminal-setup guard. On drop, restores the terminal state.
pub struct TuiGuard {
    active: bool,
}

impl TuiGuard {
    pub fn enter() -> io::Result<Self> {
        term::enter()?;
        Ok(Self { active: true })
    }

    #[allow(dead_code)]
    pub fn active(&self) -> bool {
        self.active
    }
}

impl Drop for TuiGuard {
    fn drop(&mut self) {
        if self.active {
            term::leave();
        }
    }
}

/// Render one status line at the current cursor row. Overwrites any
/// previous content on the line.
///
/// `drift` — when `Some`, a formatted per-stream timestamp string is
/// appended after the volume. The caller formats via
/// [`crate::timings::format_drift`] so this module doesn't depend on the player's
/// internal types.
pub fn draw_status(
    position: Duration,
    duration: Option<Duration>,
    paused: bool,
    volume: f32,
    seek_enabled: bool,
    drift: Option<&str>,
) -> io::Result<()> {
    let mut out = io::stdout();
    term::start_line(&mut out)?;
    let dur_str = duration.map(format_duration).unwrap_or_else(|| "?".into());
    let state = if paused { "PAUSED " } else { "PLAYING" };
    let hints = if seek_enabled {
        "[q]quit [space]pause [←/→]10s [↓/↑]1m [pgdn/pgup]10m [/ *]vol"
    } else {
        "[q]quit [space]pause [/ *]vol"
    };
    if let Some(d) = drift {
        write!(
            out,
            "{} {} / {}  vol {:>3}%  {}  {}",
            state,
            format_duration(position),
            dur_str,
            (volume * 100.0).round() as i32,
            d,
            hints,
        )?;
    } else {
        write!(
            out,
            "{} {} / {}  vol {:>3}%  {}",
            state,
            format_duration(position),
            dur_str,
            (volume * 100.0).round() as i32,
            hints,
        )?;
    }
    out.flush()?;
    Ok(())
}

/// Non-blocking poll of keyboard events from the terminal. Returns any
/// matched `PlayerEvent`s. `timeout == 0` means "drain any events that
/// are already pending without waiting"; a positive timeout blocks up
/// to that duration waiting for the first event, then drains.
pub fn poll_events(timeout: Duration) -> Vec<PlayerEvent> {
    term::poll_keys(timeout)
        .into_iter()
        .filter_map(map_key)
        .collect()
}

/// Decodes the bytes a terminal sends for key presses.
///
/// Understands printable UTF-8, Ctrl+letter control bytes, the CSI and SS3
/// forms of the arrow keys (`ESC [ A`, `ESC O A`, also with modifier
/// parameters such as `ESC [ 1 ; 5 C`), and `ESC [ 5 ~` / `ESC [ 6 ~` for
/// Page Up / Page Down. Other escape sequences are skipped whole. An `ESC`
/// with nothing after it is the Escape key; the reader waits briefly for the
/// rest of a sequence before deciding that.
// The Windows console reports keys through crossterm instead.
#[cfg_attr(windows, allow(dead_code))]
pub fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        match b {
            0x1b => match bytes.get(i) {
                Some(b'[') => {
                    // CSI: parameter and intermediate bytes, then one final
                    // byte in 0x40..=0x7e.
                    let start = i + 1;
                    let mut end = start;
                    while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                        end += 1;
                    }
                    let Some(&last) = bytes.get(end) else {
                        // Truncated sequence: drop it.
                        break;
                    };
                    let params = &bytes[start..end];
                    let key = match last {
                        b'A' => Some(Key::Up),
                        b'B' => Some(Key::Down),
                        b'C' => Some(Key::Right),
                        b'D' => Some(Key::Left),
                        b'~' => match params.split(|&c| c == b';').next() {
                            Some(b"5") => Some(Key::PageUp),
                            Some(b"6") => Some(Key::PageDown),
                            _ => None,
                        },
                        _ => None,
                    };
                    keys.extend(key);
                    i = end + 1;
                }
                Some(b'O') => {
                    let key = match bytes.get(i + 1) {
                        Some(b'A') => Some(Key::Up),
                        Some(b'B') => Some(Key::Down),
                        Some(b'C') => Some(Key::Right),
                        Some(b'D') => Some(Key::Left),
                        _ => None,
                    };
                    keys.extend(key);
                    i = (i + 2).min(bytes.len());
                }
                // A lone ESC, or ESC before an ordinary byte (Alt+key):
                // report Escape and decode what follows on its own.
                _ => keys.push(Key::Esc),
            },
            // Ctrl+A..Ctrl+Z, except the bytes that are also Tab, Enter
            // and Backspace keys.
            0x01..=0x1a if !matches!(b, 0x08 | 0x09 | 0x0a | 0x0d) => {
                keys.push(Key::Ctrl((b'a' + b - 1) as char));
            }
            0x20..=0x7e => keys.push(Key::Char(b as char)),
            0x80.. => {
                // Multi-byte UTF-8 character.
                let len = match b {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                let end = (i - 1 + len).min(bytes.len());
                if let Ok(s) = std::str::from_utf8(&bytes[i - 1..end]) {
                    keys.extend(s.chars().map(Key::Char));
                }
                i = end;
            }
            _ => {}
        }
    }
    keys
}

/// Pure key → event mapping, so it can be tested without a real terminal.
pub fn map_key(key: Key) -> Option<PlayerEvent> {
    match key {
        // In raw mode, Ctrl+C is delivered as a key, not as SIGINT.
        // Intercept it explicitly so the player can exit; Ctrl+D is the
        // canonical EOF and quits as well.
        Key::Ctrl('c' | 'd') => Some(PlayerEvent::Quit),
        Key::Char('q' | 'Q') | Key::Esc => Some(PlayerEvent::Quit),
        Key::Char(' ') => Some(PlayerEvent::TogglePause),
        Key::Left => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(10),
            SeekDir::Back,
        )),
        Key::Right => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(10),
            SeekDir::Forward,
        )),
        Key::Up => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(60),
            SeekDir::Forward,
        )),
        Key::Down => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(60),
            SeekDir::Back,
        )),
        Key::PageUp => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(600),
            SeekDir::Forward,
        )),
        Key::PageDown => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(600),
            SeekDir::Back,
        )),
        Key::Char('*') => Some(PlayerEvent::VolumeDelta(5)),
        Key::Char('/') => Some(PlayerEvent::VolumeDelta(-5)),
        _ => None,
    }
}

/// Raw mode, key input and line drawing through termios and ANSI
/// sequences.
#[cfg(not(windows))]
mod term {
    use std::io::{self, Write};
    use std::sync::Mutex;
    use std::time::Duration;

    use oscall::event::{self, Interest, unix::poll_entry};
    use oscall::io::unix::termios::{self, TCSANOW, Termios};

    use super::{Key, parse_keys};

    /// The settings to restore when the TUI ends.
    static SAVED: Mutex<Option<Termios>> = Mutex::new(None);

    /// How long an `ESC` waits for the rest of an escape sequence.
    const ESCAPE_WAIT: Duration = Duration::from_millis(25);

    fn stdin() -> io::Result<oscall::BorrowedHandle<'static>> {
        oscall::io::stdin().ok_or_else(|| io::Error::other("no standard input"))
    }

    pub fn enter() -> io::Result<()> {
        let input = stdin()?;
        let saved = termios::tcgetattr(input).map_err(io::Error::other)?;
        let mut raw = saved;
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(input, TCSANOW, &raw).map_err(io::Error::other)?;
        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = Some(saved);
        let mut out = io::stdout();
        // Hide the cursor.
        out.write_all(b"\x1b[?25l")?;
        out.flush()
    }

    pub fn leave() {
        if let Some(saved) = SAVED.lock().unwrap_or_else(|e| e.into_inner()).take()
            && let Ok(input) = stdin()
        {
            let _ = termios::tcsetattr(input, TCSANOW, &saved);
        }
        let mut out = io::stdout();
        // Show the cursor, clear the status line, reset colours.
        let _ = out.write_all(b"\x1b[?25h\r\x1b[2K\x1b[0m\n");
        let _ = out.flush();
    }

    /// Moves to column 0 and clears the line.
    pub fn start_line(out: &mut impl Write) -> io::Result<()> {
        out.write_all(b"\r\x1b[2K")
    }

    /// Waits up to `timeout` for input, then decodes everything pending.
    pub fn poll_keys(timeout: Duration) -> Vec<Key> {
        let Ok(input) = stdin() else {
            return Vec::new();
        };
        let mut bytes = Vec::new();
        let mut wait = timeout;
        loop {
            let mut entries = [poll_entry(&input, Interest::READABLE)];
            match event::poll(&mut entries, Some(wait)) {
                Ok(n) if n > 0 && entries[0].readiness().is_readable() => {}
                _ => break,
            }
            let mut buf = [0u8; 64];
            match oscall::io::read(input, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
            }
            // Drain what is already queued; give a trailing ESC a moment
            // to grow into an escape sequence.
            wait = if bytes.last() == Some(&0x1b) {
                ESCAPE_WAIT
            } else {
                Duration::ZERO
            };
        }
        parse_keys(&bytes)
    }
}

/// The Windows console, through crossterm.
#[cfg(windows)]
mod term {
    use std::io::{self, Write};
    use std::time::Duration;

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, poll, read};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use crossterm::{cursor, queue, style, terminal};

    use super::Key;

    pub fn enter() -> io::Result<()> {
        enable_raw_mode()?;
        let mut out = io::stdout();
        queue!(out, cursor::Hide)?;
        out.flush()
    }

    pub fn leave() {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = queue!(
            out,
            cursor::Show,
            terminal::Clear(terminal::ClearType::CurrentLine),
            style::ResetColor
        );
        let _ = writeln!(out);
        let _ = out.flush();
    }

    pub fn start_line(out: &mut impl Write) -> io::Result<()> {
        queue!(
            out,
            cursor::MoveToColumn(0),
            terminal::Clear(terminal::ClearType::CurrentLine)
        )
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Option<Key> {
        Some(match code {
            KeyCode::Char(c) if modifiers.contains(KeyModifiers::CONTROL) => {
                Key::Ctrl(c.to_ascii_lowercase())
            }
            KeyCode::Char(c) => Key::Char(c),
            KeyCode::Esc => Key::Esc,
            KeyCode::Left => Key::Left,
            KeyCode::Right => Key::Right,
            KeyCode::Up => Key::Up,
            KeyCode::Down => Key::Down,
            KeyCode::PageUp => Key::PageUp,
            KeyCode::PageDown => Key::PageDown,
            _ => return None,
        })
    }

    pub fn poll_keys(timeout: Duration) -> Vec<Key> {
        let mut out = Vec::new();
        if !matches!(poll(timeout), Ok(true)) {
            return out;
        }
        loop {
            match read() {
                Ok(Event::Key(KeyEvent {
                    code,
                    modifiers,
                    kind: KeyEventKind::Press | KeyEventKind::Repeat,
                    ..
                })) => out.extend(key(code, modifiers)),
                Ok(_) => {}
                Err(_) => break,
            }
            if !matches!(poll(Duration::ZERO), Ok(true)) {
                break;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keybinds_quit() {
        assert_eq!(map_key(Key::Char('q')), Some(PlayerEvent::Quit));
        assert_eq!(map_key(Key::Esc), Some(PlayerEvent::Quit));
    }

    #[test]
    fn keybinds_seek_arrows_10s() {
        assert_eq!(
            map_key(Key::Left),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(10),
                SeekDir::Back
            ))
        );
        assert_eq!(
            map_key(Key::Right),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(10),
                SeekDir::Forward
            ))
        );
    }

    #[test]
    fn keybinds_seek_vertical_1min() {
        assert_eq!(
            map_key(Key::Up),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(60),
                SeekDir::Forward
            ))
        );
        assert_eq!(
            map_key(Key::Down),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(60),
                SeekDir::Back
            ))
        );
    }

    #[test]
    fn keybinds_seek_pageup_pagedown_10min() {
        assert_eq!(
            map_key(Key::PageUp),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(600),
                SeekDir::Forward
            ))
        );
        assert_eq!(
            map_key(Key::PageDown),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(600),
                SeekDir::Back
            ))
        );
    }

    #[test]
    fn keybinds_volume_slash_star() {
        assert_eq!(map_key(Key::Char('*')), Some(PlayerEvent::VolumeDelta(5)));
        assert_eq!(map_key(Key::Char('/')), Some(PlayerEvent::VolumeDelta(-5)));
    }

    #[test]
    fn keybinds_pause() {
        assert_eq!(map_key(Key::Char(' ')), Some(PlayerEvent::TogglePause));
    }

    #[test]
    fn keybinds_ctrl_c_and_ctrl_d_quit() {
        // Raw mode delivers Ctrl+C and Ctrl+D as key events; the player
        // must exit on both (Ctrl+C is the canonical "interrupt",
        // Ctrl+D is the canonical EOF — either one should end playback).
        assert_eq!(map_key(Key::Ctrl('c')), Some(PlayerEvent::Quit));
        assert_eq!(map_key(Key::Ctrl('d')), Some(PlayerEvent::Quit));
    }

    #[test]
    fn parses_printable_and_control_bytes() {
        assert_eq!(
            parse_keys(b"q */\x03\x04"),
            [
                Key::Char('q'),
                Key::Char(' '),
                Key::Char('*'),
                Key::Char('/'),
                Key::Ctrl('c'),
                Key::Ctrl('d'),
            ]
        );
        // Tab, Enter and Backspace are not Ctrl+letter keys.
        assert_eq!(parse_keys(b"\t\r\n\x08"), []);
        assert_eq!(parse_keys("é".as_bytes()), [Key::Char('é')]);
    }

    #[test]
    fn parses_arrow_keys_in_csi_and_ss3_form() {
        assert_eq!(
            parse_keys(b"\x1b[A\x1b[B\x1b[C\x1b[D"),
            [Key::Up, Key::Down, Key::Right, Key::Left]
        );
        assert_eq!(
            parse_keys(b"\x1bOA\x1bOB\x1bOC\x1bOD"),
            [Key::Up, Key::Down, Key::Right, Key::Left]
        );
        // Ctrl+Right sends a modifier parameter.
        assert_eq!(parse_keys(b"\x1b[1;5C"), [Key::Right]);
    }

    #[test]
    fn parses_page_keys_and_skips_other_sequences() {
        assert_eq!(
            parse_keys(b"\x1b[5~\x1b[6~\x1b[3~\x1b[15~q"),
            [Key::PageUp, Key::PageDown, Key::Char('q')]
        );
    }

    #[test]
    fn lone_escape_is_the_escape_key() {
        assert_eq!(parse_keys(b"\x1b"), [Key::Esc]);
        // Alt+q arrives as ESC q.
        assert_eq!(parse_keys(b"\x1bq"), [Key::Esc, Key::Char('q')]);
        // A cut-off CSI sequence is dropped, not misread.
        assert_eq!(parse_keys(b"\x1b[1;"), []);
    }
}
