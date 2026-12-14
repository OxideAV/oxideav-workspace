//! Crossterm-based one-line TUI.
//!
//! Drawn on the final terminal row when stdout is a TTY. Falls through to
//! plain stderr progress lines otherwise.

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, poll, read};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use crossterm::{cursor, queue, style, terminal};

use crate::driver::{PlayerEvent, SeekDir};
use crate::timings::format_duration;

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
        enable_raw_mode()?;
        let mut out = io::stdout();
        queue!(out, cursor::Hide)?;
        out.flush()?;
        Ok(Self { active: true })
    }

    #[allow(dead_code)]
    pub fn active(&self) -> bool {
        self.active
    }
}

impl Drop for TuiGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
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
    queue!(
        out,
        cursor::MoveToColumn(0),
        terminal::Clear(terminal::ClearType::CurrentLine)
    )?;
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
    let mut out = Vec::new();
    // First poll: honour the caller's requested timeout. If nothing is
    // ready within that window, return empty.
    match poll(timeout) {
        Ok(true) => {}
        _ => return out,
    }
    // Drain everything currently ready with zero-timeout follow-ups.
    loop {
        match read() {
            Ok(Event::Key(KeyEvent {
                code,
                modifiers,
                kind: KeyEventKind::Press | KeyEventKind::Repeat,
                ..
            })) => {
                if let Some(e) = map_key(code, modifiers) {
                    out.push(e);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
        match poll(Duration::ZERO) {
            Ok(true) => continue,
            _ => break,
        }
    }
    out
}

/// Pure key → event mapping, so it can be tested without a real terminal.
pub fn map_key(code: KeyCode, modifiers: KeyModifiers) -> Option<PlayerEvent> {
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    // In raw mode, Ctrl+C is delivered as a key event, not as SIGINT.
    // Intercept it explicitly so the player can exit.
    if ctrl
        && let KeyCode::Char(c) = code
        && (c == 'c' || c == 'C' || c == 'd' || c == 'D')
    {
        return Some(PlayerEvent::Quit);
    }
    match code {
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => Some(PlayerEvent::Quit),
        KeyCode::Char(' ') => Some(PlayerEvent::TogglePause),
        KeyCode::Left => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(10),
            SeekDir::Back,
        )),
        KeyCode::Right => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(10),
            SeekDir::Forward,
        )),
        KeyCode::Up => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(60),
            SeekDir::Forward,
        )),
        KeyCode::Down => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(60),
            SeekDir::Back,
        )),
        KeyCode::PageUp => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(600),
            SeekDir::Forward,
        )),
        KeyCode::PageDown => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(600),
            SeekDir::Back,
        )),
        KeyCode::Char('*') => Some(PlayerEvent::VolumeDelta(5)),
        KeyCode::Char('/') => Some(PlayerEvent::VolumeDelta(-5)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keybinds_quit() {
        assert_eq!(
            map_key(KeyCode::Char('q'), KeyModifiers::NONE),
            Some(PlayerEvent::Quit)
        );
        assert_eq!(
            map_key(KeyCode::Esc, KeyModifiers::NONE),
            Some(PlayerEvent::Quit)
        );
    }

    #[test]
    fn keybinds_seek_arrows_10s() {
        assert_eq!(
            map_key(KeyCode::Left, KeyModifiers::NONE),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(10),
                SeekDir::Back
            ))
        );
        assert_eq!(
            map_key(KeyCode::Right, KeyModifiers::NONE),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(10),
                SeekDir::Forward
            ))
        );
    }

    #[test]
    fn keybinds_seek_vertical_1min() {
        assert_eq!(
            map_key(KeyCode::Up, KeyModifiers::NONE),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(60),
                SeekDir::Forward
            ))
        );
        assert_eq!(
            map_key(KeyCode::Down, KeyModifiers::NONE),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(60),
                SeekDir::Back
            ))
        );
    }

    #[test]
    fn keybinds_seek_pageup_pagedown_10min() {
        assert_eq!(
            map_key(KeyCode::PageUp, KeyModifiers::NONE),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(600),
                SeekDir::Forward
            ))
        );
        assert_eq!(
            map_key(KeyCode::PageDown, KeyModifiers::NONE),
            Some(PlayerEvent::SeekRelative(
                Duration::from_secs(600),
                SeekDir::Back
            ))
        );
    }

    #[test]
    fn keybinds_volume_slash_star() {
        assert_eq!(
            map_key(KeyCode::Char('*'), KeyModifiers::NONE),
            Some(PlayerEvent::VolumeDelta(5))
        );
        assert_eq!(
            map_key(KeyCode::Char('/'), KeyModifiers::NONE),
            Some(PlayerEvent::VolumeDelta(-5))
        );
    }

    #[test]
    fn keybinds_pause() {
        assert_eq!(
            map_key(KeyCode::Char(' '), KeyModifiers::NONE),
            Some(PlayerEvent::TogglePause)
        );
    }

    #[test]
    fn keybinds_ctrl_c_and_ctrl_d_quit() {
        // Raw mode delivers Ctrl+C and Ctrl+D as key events; the player
        // must exit on both (Ctrl+C is the canonical "interrupt",
        // Ctrl+D is the canonical EOF — either one should end playback).
        assert_eq!(
            map_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(PlayerEvent::Quit)
        );
        assert_eq!(
            map_key(KeyCode::Char('C'), KeyModifiers::CONTROL),
            Some(PlayerEvent::Quit)
        );
        assert_eq!(
            map_key(KeyCode::Char('d'), KeyModifiers::CONTROL),
            Some(PlayerEvent::Quit)
        );
    }
}
