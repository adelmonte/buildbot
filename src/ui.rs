//! How buildbot's reports look on a terminal: the same Nord colors, `::`
//! sections and right-hand notes as native. Plain text when output isn't a
//! terminal or NO_COLOR is set.

use std::fmt::Display;
use std::io::IsTerminal;
use std::sync::OnceLock;

pub type Rgb = (u8, u8, u8);
pub const FROST: Rgb = (0x88, 0xc0, 0xd0);
pub const GREEN: Rgb = (0xa3, 0xbe, 0x8c);
pub const YELLOW: Rgb = (0xeb, 0xcb, 0x8b);
pub const RED: Rgb = (0xbf, 0x61, 0x6a);
pub const DIM: Rgb = (0xa0, 0xaa, 0xbe);

static FORCED: OnceLock<bool> = OnceLock::new();

/// `--color always|never`: a client passes its own terminal's answer to the
/// server, whose output goes through ssh's terminal either way.
pub fn force(on: bool) {
    let _ = FORCED.set(on);
}

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    if let Some(f) = FORCED.get() {
        return *f;
    }
    *ON.get_or_init(|| {
        std::env::var_os("NO_COLOR").is_none()
            && (std::io::stdout().is_terminal() || std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| v != "0"))
    })
}

pub fn c(rgb: Rgb, s: impl Display) -> String {
    if on() { format!("\x1b[38;2;{};{};{}m{s}\x1b[0m", rgb.0, rgb.1, rgb.2) } else { s.to_string() }
}

pub fn cb(rgb: Rgb, s: impl Display) -> String {
    if on() { format!("\x1b[1;38;2;{};{};{}m{s}\x1b[0m", rgb.0, rgb.1, rgb.2) } else { s.to_string() }
}

pub fn b(s: impl Display) -> String {
    if on() { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() }
}

pub fn d(s: impl Display) -> String {
    c(DIM, s)
}

/// Visible width: ANSI sequences don't count.
pub fn vis(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for ch in s.chars() {
        match (esc, ch) {
            (false, '\x1b') => esc = true,
            (true, 'm') => esc = false,
            (true, _) => {}
            _ => n += 1,
        }
    }
    n
}

pub fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(vis(s))))
}

pub fn width() -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ fills a winsize.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_col > 0 { (ws.ws_col as usize).min(100) } else { 80 }
}

/// `:: Title` and its note (already colored, or plain): a count in
/// parentheses, `Packages (3)`, anything else after a colon.
pub fn section(title: &str, note: &str) {
    println!("{}", heading(title, note));
}

pub fn heading(title: &str, note: &str) -> String {
    let left = format!("{} {}", cb(FROST, "::"), b(title));
    let text = plain(note);
    let text = text.trim();
    if text.is_empty() {
        left
    } else if text.chars().all(|c| c.is_ascii_digit()) {
        format!("{left} ({note})")
    } else {
        format!("{left}{} {note}", b(":"))
    }
}

/// The text without its colors.
pub fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut esc = false;
    for ch in s.chars() {
        match (esc, ch) {
            (false, '\x1b') => esc = true,
            (true, 'm') => esc = false,
            (true, _) => {}
            _ => out.push(ch),
        }
    }
    out
}

/// Plain text broken into lines of at most `w` columns, between words when it can.
pub fn wrap(s: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let mut lines = vec![];
    let mut line = String::new();
    for word in s.split(' ') {
        let mut word = word.to_string();
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > w {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        // A word wider than the line (a log path) is cut where it has to be.
        while line.chars().count() + word.chars().count() > w {
            let at = w - line.chars().count();
            let rest: String = word.chars().skip(at).collect();
            line.extend(word.chars().take(at));
            lines.push(std::mem::take(&mut line));
            word = rest;
        }
        line.push_str(&word);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// Plain text cut to `w` columns.
pub fn clip(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        return s.to_string();
    }
    let mut t: String = s.chars().take(w.saturating_sub(1)).collect();
    t.push('…');
    t
}
