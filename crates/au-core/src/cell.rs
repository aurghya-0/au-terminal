//! Cells, colors and character attributes.

use unicode_width::UnicodeWidthStr;

/// Display width of a grapheme cluster in terminal columns, clamped to the
/// cell model's 0, 1 or 2 columns.
///
/// `unicode-width` handles emoji presentation sequences, modifiers and ZWJ
/// sequences as two columns.
pub(crate) fn cluster_width(text: &str) -> u8 {
    u8::try_from(text.width().min(2)).unwrap_or(1)
}

/// A color as set by SGR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    /// The terminal's default foreground/background.
    #[default]
    Default,
    /// One of the 256 palette entries.
    Indexed(u8),
    /// 24-bit truecolor.
    Rgb(u8, u8, u8),
}

impl Color {
    /// Human-readable form used by fixture dumps.
    pub(crate) fn display(self) -> String {
        match self {
            Self::Default => "default".into(),
            Self::Indexed(index) => format!("idx{index}"),
            Self::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

/// Underline style set by `SGR 4:x`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Underline {
    /// No underline.
    #[default]
    None,
    /// A single line (`4` or `4:1`).
    Single,
    /// Two lines (`4:2`).
    Double,
    /// A wavy line (`4:3`).
    Curly,
    /// A dotted line (`4:4`).
    Dotted,
    /// A dashed line (`4:5`).
    Dashed,
}

impl Underline {
    /// Human-readable form used by fixture dumps.
    pub(crate) fn display(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Single => Some("underline"),
            Self::Double => Some("underline-double"),
            Self::Curly => Some("underline-curly"),
            Self::Dotted => Some("underline-dotted"),
            Self::Dashed => Some("underline-dashed"),
        }
    }
}

/// Boolean character attributes set by SGR.
// The flags are independent, so a bool per attribute is the clearest model.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: Underline,
    pub reverse: bool,
    pub strikethrough: bool,
}

impl Attrs {
    /// Compact form used by fixture dumps, e.g. `bold,underline`.
    pub(crate) fn display(self) -> String {
        let mut names = Vec::new();
        if self.bold {
            names.push("bold");
        }
        if self.dim {
            names.push("dim");
        }
        if self.italic {
            names.push("italic");
        }
        if let Some(name) = self.underline.display() {
            names.push(name);
        }
        if self.reverse {
            names.push("reverse");
        }
        if self.strikethrough {
            names.push("strike");
        }
        names.join(",")
    }
}

/// The current drawing style (SGR state).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pen {
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
}

/// One cell of the grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// First character of the grapheme cluster in this cell; a space for
    /// empty cells.
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// True for the right half of a wide character (drawn as part of the
    /// leading cell, never on its own).
    pub wide_tail: bool,
    /// The rest of the grapheme cluster (combining marks, variation
    /// selectors, joiners, trailing emoji components).
    pub extra: Option<Box<String>>,
    /// Columns occupied by the cluster: 0 for combining-only clusters
    /// (which are folded into the preceding cell), 1 normally, 2 for wide
    /// characters and emoji sequences.
    pub width: u8,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Color::Default,
            bg: Color::Default,
            attrs: Attrs::default(),
            wide_tail: false,
            extra: None,
            width: 1,
        }
    }
}

impl Cell {
    /// Whether the cell is a plain empty cell.
    pub fn is_blank(&self) -> bool {
        self.ch == ' '
            && !self.wide_tail
            && self.extra.is_none()
            && self.fg == Color::Default
            && self.bg == Color::Default
            && self.attrs == Attrs::default()
    }

    /// A cell holding one grapheme cluster with `pen`'s style.
    pub(crate) fn with_pen(text: &str, pen: Pen) -> Self {
        let mut chars = text.chars();
        let ch = chars.next().unwrap_or(' ');
        let rest = chars.as_str();
        let extra = (!rest.is_empty()).then(|| Box::new(rest.to_string()));
        Self {
            ch,
            fg: pen.fg,
            bg: pen.bg,
            attrs: pen.attrs,
            wide_tail: false,
            extra,
            width: cluster_width(text),
        }
    }

    /// Reconstructs the full grapheme cluster stored in this cell.
    pub(crate) fn text(&self) -> String {
        let mut text =
            String::with_capacity(self.ch.len_utf8() + self.extra.as_ref().map_or(0, |e| e.len()));
        text.push(self.ch);
        if let Some(extra) = &self.extra {
            text.push_str(extra);
        }
        text
    }

    /// Appends text to this cell's cluster, keeping the cell's width.
    pub(crate) fn push_extra(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        match &mut self.extra {
            Some(extra) => extra.push_str(text),
            None => self.extra = Some(Box::new(text.to_string())),
        }
    }
}
