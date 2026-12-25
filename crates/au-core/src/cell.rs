//! Cells, colors and character attributes.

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
    /// The character in this cell; a space for empty cells.
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// True for the right half of a wide character (drawn as part of the
    /// leading cell, never on its own).
    pub wide_tail: bool,
    /// Zero-width characters (combining marks) attached to `ch`.
    pub extra: Option<Box<String>>,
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

    /// A cell filled with `pen`'s style.
    pub(crate) fn with_pen(ch: char, pen: Pen) -> Self {
        Self {
            ch,
            fg: pen.fg,
            bg: pen.bg,
            attrs: pen.attrs,
            wide_tail: false,
            extra: None,
        }
    }

    /// Appends a zero-width character to this cell.
    pub(crate) fn push_extra(&mut self, ch: char) {
        if let Some(extra) = &mut self.extra {
            extra.push(ch);
        } else {
            let mut extra = String::new();
            extra.push(ch);
            self.extra = Some(Box::new(extra));
        }
    }
}
