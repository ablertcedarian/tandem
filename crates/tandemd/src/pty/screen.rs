//! Daemon-side VT state (SPEC §8): every PTY's output runs through a `vt100` parser so a
//! re-attaching client gets the screen as it is now instead of a replay of everything the
//! program ever printed.
//!
//! T3 keeps an 8 MiB raw replay buffer and has to cut it at a known parser state with mode resets
//! (`~/ref/t3code/apps/server/src/terminal/Manager.ts`, around lines 1043 and 1186-1277). Holding
//! the parsed screen avoids all of that: the snapshot is generated from cells, so it can never
//! start inside an escape sequence, and its size is bounded by the screen plus the scrollback
//! we choose to send.

use std::num::NonZeroU16;

/// Collects what the parser reports outside the grid.
#[derive(Debug, Default)]
pub struct Callbacks {
    pub title: Option<String>,
    /// Bumped on every title change so callers can notice one without comparing strings.
    pub title_gen: u64,
}

impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        let t = String::from_utf8_lossy(title).into_owned();
        self.title = (!t.is_empty()).then_some(t);
        self.title_gen += 1;
    }

    fn set_window_icon_name(&mut self, _: &mut vt100::Screen, _icon_name: &[u8]) {}
}

pub type Parser = vt100::Parser<Callbacks>;

fn dim(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).expect("non-zero")
}

pub fn new_parser(cols: u16, rows: u16, scrollback: usize) -> Parser {
    vt100::Parser::new_with_callbacks(dim(rows), dim(cols), scrollback, Callbacks::default())
}

pub fn resize(parser: &mut Parser, cols: u16, rows: u16) {
    parser.set_size(dim(rows), dim(cols));
}

/// A VT sequence that reproduces `parser`'s terminal on a freshly reset terminal of the same
/// size: up to `max_scrollback` scrollback rows (pushed into the receiving terminal's own
/// scrollback), then the visible screen with attributes, cursor, input modes and title.
///
/// The alternate screen has no scrollback; when it is active only the alternate screen is sent
/// (the primary screen comes back when the program leaves it and redraws).
pub fn snapshot(parser: &mut Parser, max_scrollback: usize) -> Vec<u8> {
    let title = parser.callbacks().title.clone();
    let screen = parser.screen_mut();
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let mut out = String::new();
    if screen.alternate_screen() {
        out.push_str("\x1b[?1049h");
    } else {
        // `scrollback_len` counts rows actually held; `set_scrollback` pages through them.
        let held = screen.scrollback_len();
        let mut remaining = held.min(max_scrollback);
        if remaining > 0 {
            while remaining > 0 {
                screen.set_scrollback(remaining);
                let take = remaining.min(usize::from(rows));
                for row in screen.rows_formatted(0, cols).take(take) {
                    out.push_str("\x1b[m");
                    out.push_str(&row);
                    out.push_str("\r\n");
                }
                remaining -= take;
            }
            screen.set_scrollback(0);
            // Scroll every written row off the visible screen into the client's scrollback:
            // after n CRLF-terminated rows the cursor sits on row min(n, rows - 1), and rows - 1
            // more line feeds push all of them off in either case.
            out.push_str("\x1b[m");
            for _ in 1..rows {
                out.push('\n');
            }
        }
    }
    // Clears the screen, draws every cell, then restores cursor and input modes.
    out.push_str(&screen.state_formatted());
    if let Some(t) = title {
        // OSC 2; control characters in the title would end the sequence early.
        let clean: String = t.chars().filter(|c| !c.is_control()).collect();
        out.push_str("\x1b]2;");
        out.push_str(&clean);
        out.push('\x07');
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replay(snapshot: &[u8], cols: u16, rows: u16) -> Parser {
        let mut p = new_parser(cols, rows, 1000);
        p.process(snapshot);
        p
    }

    fn scrollback_text(p: &mut Parser) -> Vec<String> {
        let screen = p.screen_mut();
        let (rows, cols) = screen.size();
        let held = screen.scrollback_len();
        let mut lines = Vec::new();
        let mut remaining = held;
        while remaining > 0 {
            screen.set_scrollback(remaining);
            let take = remaining.min(usize::from(rows.get()));
            lines.extend(screen.rows(0, cols.get()).take(take));
            remaining -= take;
        }
        screen.set_scrollback(0);
        lines
    }

    #[test]
    fn snapshot_reproduces_screen_cursor_and_colors() {
        let mut p = new_parser(40, 6, 100);
        p.process(b"plain\r\n\x1b[1;31mbold red\x1b[0m and \x1b[44mblue bg\x1b[0m\r\n> ");
        p.process(b"\x1b]2;my title\x07typed");
        let snap = snapshot(&mut p, 100);
        let q = replay(&snap, 40, 6);
        assert_eq!(q.screen().contents(), p.screen().contents());
        assert_eq!(q.screen().cursor_position(), p.screen().cursor_position());
        let red = q.screen().cell(1, 0).unwrap();
        assert!(red.bold());
        assert_eq!(red.fgcolor(), vt100::Color::Idx(1));
        assert_eq!(
            q.screen().cell(1, 13).unwrap().bgcolor(),
            vt100::Color::Idx(4)
        );
        assert_eq!(q.callbacks().title.as_deref(), Some("my title"));
        // Formatting is identical cell for cell.
        assert_eq!(
            q.screen().contents_formatted(),
            p.screen().contents_formatted()
        );
    }

    #[test]
    fn snapshot_carries_scrollback_in_order() {
        let mut p = new_parser(20, 5, 1000);
        for i in 0..50 {
            p.process(format!("line {i}\r\n").as_bytes());
        }
        let snap = snapshot(&mut p, 1000);
        let mut q = replay(&snap, 20, 5);
        assert_eq!(q.screen().contents(), p.screen().contents());
        let want = scrollback_text(&mut p);
        assert_eq!(want.len(), 46);
        assert_eq!(scrollback_text(&mut q), want);
        assert_eq!(want[0], "line 0");
        assert_eq!(want[45], "line 45");
    }

    #[test]
    fn snapshot_scrollback_is_capped_to_the_newest_rows() {
        let mut p = new_parser(20, 4, 1000);
        for i in 0..30 {
            p.process(format!("row {i}\r\n").as_bytes());
        }
        let snap = snapshot(&mut p, 5);
        let mut q = replay(&snap, 20, 4);
        let got = scrollback_text(&mut q);
        assert_eq!(got.len(), 5);
        assert_eq!(got[0], "row 22");
        assert_eq!(got[4], "row 26");
        assert_eq!(q.screen().contents(), p.screen().contents());
    }

    #[test]
    fn snapshot_restores_alternate_screen_and_modes() {
        let mut p = new_parser(30, 5, 100);
        p.process(b"shell prompt\r\n");
        // Full-screen app: alternate screen, app cursor keys, bracketed paste, hidden cursor.
        p.process(b"\x1b[?1049h\x1b[?1h\x1b[?2004h\x1b[?25l\x1b[2;3Hin vim");
        let snap = snapshot(&mut p, 100);
        let q = replay(&snap, 30, 5);
        assert!(q.screen().alternate_screen());
        assert!(q.screen().application_cursor());
        assert!(q.screen().bracketed_paste());
        assert!(q.screen().hide_cursor());
        assert_eq!(q.screen().contents(), p.screen().contents());
        assert_eq!(q.screen().cursor_position(), (1, 8));
    }

    #[test]
    fn wide_and_combining_characters_survive() {
        let mut p = new_parser(20, 3, 10);
        p.process("日本語 e\u{301} ok".as_bytes());
        let snap = snapshot(&mut p, 10);
        let q = replay(&snap, 20, 3);
        assert_eq!(q.screen().contents(), p.screen().contents());
        assert_eq!(q.screen().cursor_position(), p.screen().cursor_position());
    }

    #[test]
    fn title_with_control_characters_cannot_escape_the_osc() {
        let mut p = new_parser(20, 3, 10);
        p.callbacks_mut().title = Some("a\x07b\x1b[2Jc".into());
        let snap = snapshot(&mut p, 10);
        assert!(snap.ends_with(b"\x1b]2;ab[2Jc\x07"));
    }
}
