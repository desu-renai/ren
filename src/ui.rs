//! Terminal output: coloured where the terminal supports it (anstream strips
//! the colours otherwise, and translates them for old Windows consoles).

use anstream::{eprintln, println};
use anstyle::{AnsiColor, Style};

fn styled(color: AnsiColor, text: &str) {
    let s = Style::new().fg_color(Some(color.into())).bold();
    println!("{}{text}{}", s.render(), s.render_reset());
}

pub fn header(text: &str) {
    styled(AnsiColor::Cyan, &format!("== {text}"));
}

pub fn section(text: &str) {
    println!();
    styled(AnsiColor::Yellow, &format!("{text}:"));
}

pub fn success(text: &str) {
    styled(AnsiColor::Green, text);
}

pub fn error_header(text: &str) {
    styled(AnsiColor::Red, &format!("== {text}"));
}

pub fn warn(text: &str) {
    let s = Style::new().fg_color(Some(AnsiColor::Yellow.into()));
    eprintln!("{}warning:{} {text}", s.render(), s.render_reset());
}

pub fn error(text: &str) {
    let s = Style::new().fg_color(Some(AnsiColor::Red.into())).bold();
    eprintln!("{}error:{} {text}", s.render(), s.render_reset());
}
