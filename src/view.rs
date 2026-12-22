//! What the window shows, as plain data: pages are lists of blocks, and everything clickable carries a text action that
//! `App::act` understands. The window only draws this, so screens can be tested without one.

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Normal,
    Good,
    Bad,
    Warn,
    Accent,
}

/// An app picture: from the Store, from the installed package, or a coloured tile with the first letter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pic {
    pub url: Option<String>,
    pub file: Option<PathBuf>,
    pub title: String,
    pub tint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Btn {
    pub text: String,
    pub icon: &'static str,
    pub act: String,
    pub accent: bool,
    pub flat: bool,
    pub disabled: bool,
    pub tip: String,
}

impl Btn {
    pub fn new(text: impl Into<String>, act: impl Into<String>) -> Self {
        Btn { text: text.into(), act: act.into(), ..Default::default() }
    }

    pub fn glyph(icon: &'static str, tip: &str, act: impl Into<String>) -> Self {
        Btn { icon, tip: tip.into(), act: act.into(), flat: true, ..Default::default() }
    }

    pub fn icon(self, icon: &'static str) -> Self {
        Btn { icon, ..self }
    }

    pub fn accent(self, accent: bool) -> Self {
        Btn { accent, ..self }
    }

    pub fn enabled(self, on: bool) -> Self {
        Btn { disabled: !on, ..self }
    }

    pub fn tip(self, tip: impl Into<String>) -> Self {
        Btn { tip: tip.into(), ..self }
    }

    /// A link-like button.
    pub fn flat(self) -> Self {
        Btn { flat: true, ..self }
    }

    /// Opens a list to pick from.
    pub fn choice(text: impl Into<String>, key: &str) -> Self {
        Btn { text: text.into(), icon: "down", act: format!("choose {key}"), ..Default::default() }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tile {
    pub act: String,
    pub title: String,
    pub sub: String,
    pub rating: String,
    pub badge: String,
    pub tone: Tone,
    pub pic: Pic,
    /// a screenshot's width at SHOT_H high
    pub wide: f32,
}

/// How big pictures are drawn on an app's page.
pub const SHOT_H: f32 = 300.0;
pub const ART: (f32, f32) = (533.0, 300.0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Text,
    Muted,
    /// can be selected and copied
    Copy,
    Title,
    Heading,
    Hero,
    Chips,
    Shelf,
    Grid,
    Row,
    Toggle,
    /// top of an app's page; its one tile is the artwork
    App,
    /// numbers side by side: tile title = value, sub = what it is
    Stats,
    /// the same, as a table
    Facts,
    Review,
    Shots,
    Field,
    /// the Slint badge its licence asks for
    MadeWith,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Block {
    pub kind: Kind,
    pub text: String,
    pub sub: String,
    pub status: String,
    pub tone: Tone,
    pub tip: String,
    pub pic: Pic,
    /// 0..=1, more = busy without a known end
    pub progress: Option<f32>,
    pub checked: bool,
    pub act: String,
    pub buttons: Vec<Btn>,
    pub tiles: Vec<Tile>,
}

pub const BUSY: f32 = 2.0;

impl Block {
    pub fn new(kind: Kind, text: impl Into<String>) -> Self {
        Block { kind, text: text.into(), ..Default::default() }
    }

    pub fn with(self, buttons: Vec<Btn>) -> Self {
        Block { buttons, ..self }
    }
}

pub fn title(t: impl Into<String>) -> Block {
    Block::new(Kind::Title, t)
}

pub fn heading(t: impl Into<String>) -> Block {
    Block::new(Kind::Heading, t)
}

pub fn text(t: impl Into<String>) -> Block {
    Block::new(Kind::Text, t)
}

pub fn muted(t: impl Into<String>) -> Block {
    Block::new(Kind::Muted, t)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuItem {
    pub text: String,
    pub act: String,
    pub checked: bool,
    pub danger: bool,
    pub line: bool,
}

impl MenuItem {
    pub fn new(text: impl Into<String>, act: impl Into<String>) -> Self {
        MenuItem { text: text.into(), act: act.into(), ..Default::default() }
    }

    pub fn checked(self, checked: bool) -> Self {
        MenuItem { checked, ..self }
    }

    pub fn danger(self) -> Self {
        MenuItem { danger: true, ..self }
    }

    pub fn line() -> Self {
        MenuItem { line: true, ..Default::default() }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dialog {
    pub text: String,
    pub options: Vec<String>,
    /// text of a tick box ("" = none)
    pub check: String,
    pub ok: String,
    /// "" = nothing to decide, only OK
    pub cancel: String,
    /// both buttons do something, so add a Cancel that does neither
    pub way_out: bool,
    /// loses something: Enter means Cancel
    pub danger: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Answer {
    pub ok: bool,
    /// closed with Esc instead of a button
    pub dismissed: bool,
    pub index: usize,
    pub checked: bool,
}

pub fn size(b: u64) -> String {
    let b = b as f64;
    if b >= 1073741824.0 {
        format!("{:.1} GB", b / 1073741824.0)
    } else if b >= 1048576.0 {
        format!("{:.0} MB", b / 1048576.0)
    } else {
        format!("{:.0} KB", b / 1024.0)
    }
}

pub fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_plurals() {
        assert_eq!([size(0), size(2048), size(5 << 20), size(3 << 30)], ["0 KB", "2 KB", "5 MB", "3.0 GB"]);
        assert_eq!((plural(1, "app"), plural(2, "app")), ("1 app".into(), "2 apps".into()));
    }
}
