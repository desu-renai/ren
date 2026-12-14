//! Terminal output: coloured where the terminal supports it (anstream strips
//! the colours otherwise, and translates them for old Windows consoles), in
//! the hub's theme when it has one.

use std::sync::OnceLock;

use anstream::{eprintln, println};
use anstyle::Style;

use crate::hub::{Hub, Styles};

static THEME: OnceLock<Styles> = OnceLock::new();

/// Sets the theme for the rest of the run; the first call wins.
pub fn set_theme(styles: Styles) {
    let _ = THEME.set(styles);
}

fn theme() -> &'static Styles {
    THEME.get_or_init(Styles::default)
}

fn paint(style: Style, text: &str) -> String {
    format!("{}{text}{}", style.render(), style.render_reset())
}

pub fn header(text: &str) {
    let t = theme();
    println!("{}", paint(t.header, &format!("{}{text}", t.prefix)));
}

pub fn section(text: &str) {
    println!();
    println!("{}", paint(theme().section, &format!("{text}:")));
}

pub fn success(text: &str) {
    println!("{}", paint(theme().success, text));
}

pub fn error_header(text: &str) {
    let t = theme();
    println!("{}", paint(t.error, &format!("{}{text}", t.prefix)));
}

pub fn warn(text: &str) {
    eprintln!("{} {text}", paint(theme().warning, "warning:"));
}

pub fn error(text: &str) {
    eprintln!("{} {text}", paint(theme().error, "error:"));
}

/// `  key            value`, the key in the accent style.
pub fn field(key: &str, value: &str) {
    let t = theme();
    println!("  {}  {}", paint(t.accent, &format!("{key:14}")), value);
}

/// `ren hub`: the title and every hub command, by group.
pub fn hub(hub: &Hub) {
    let t = theme();
    if let Some(title) = &hub.title {
        header(title);
    }
    if hub.commands.is_empty() {
        println!("No hub commands are declared.");
        return;
    }
    let width = hub.commands.keys().map(String::len).max().unwrap_or(0);
    for (group, cmds) in hub.groups() {
        section(group);
        for (name, cmd) in cmds {
            println!("  {}  {}", paint(t.accent, &format!("{name:width$}")), paint(t.muted, &cmd.description));
        }
    }
}
