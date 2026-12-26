//! Cells, colors and character attributes.

use std::rc::Rc;

use unicode_width::UnicodeWidthStr;

/// An OSC 8 hyperlink attached to a cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hyperlink {
    uri: String,
    id: Option<String>,
}

impl Hyperlink {
    /// Creates a link from a URI and optional OSC 8 `id` parameter.
    pub fn new(uri: impl Into<String>, id: Option<String>) -> Self {
        Self {
            uri: uri.into(),
            id,
        }
    }

    /// The link target (URI).
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// The optional `id=` parameter from OSC 8.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

/// Shared hyperlink attached to a cell. Cells clone the reference, so a
/// hyperlink costs one pointer per cell regardless of how many cells span it.
pub type Link = Rc<Hyperlink>;

/// Display width of a grapheme cluster in terminal columns, clamped to the
/// cell model's 0, 1 or 2 columns.
///
/// `unicode-width` handles emoji presentation sequences, modifiers and ZWJ
/// sequences as two columns.
pub(crate) fn cluster_width(text: &str) -> u8 {
    u8::try_from(text.width().min(2)).unwrap_or(1)
}

/// Maximum bytes kept after a cell's leading character (combining marks,
/// joiners, variation selectors and trailing emoji components).
pub(crate) const MAX_EXTRA_BYTES: usize = 64;

/// Longest prefix of `text` within `budget` bytes, never splitting a char.
pub(crate) fn extra_prefix(text: &str, budget: usize) -> &str {
    if text.len() <= budget {
        return text;
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    &text[..end]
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

/// The current drawing style (SGR state plus the active OSC 8 link).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pen {
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// Current OSC 8 hyperlink, if any. Not reset by SGR.
    pub link: Option<Link>,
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
    /// OSC 8 hyperlink this cell belongs to, if any.
    pub link: Option<Link>,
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
            link: None,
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
            && self.link.is_none()
    }

    /// The OSC 8 hyperlink attached to this cell, if any.
    pub fn hyperlink(&self) -> Option<&Hyperlink> {
        self.link.as_deref()
    }

    /// A cell holding one grapheme cluster with `pen`'s style.
    pub(crate) fn with_pen(text: &str, pen: &Pen) -> Self {
        let mut chars = text.chars();
        let ch = chars.next().unwrap_or(' ');
        let rest = chars.as_str();
        let mut cell = Self {
            ch,
            fg: pen.fg,
            bg: pen.bg,
            attrs: pen.attrs,
            wide_tail: false,
            extra: None,
            width: cluster_width(text),
            link: pen.link.clone(),
        };
        cell.push_extra(rest);
        cell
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
        let used = self.extra.as_ref().map_or(0, |extra| extra.len());
        let text = extra_prefix(text, MAX_EXTRA_BYTES.saturating_sub(used));
        if text.is_empty() {
            return;
        }
        match &mut self.extra {
            Some(extra) => extra.push_str(text),
            None => self.extra = Some(Box::new(text.to_string())),
        }
    }
}
