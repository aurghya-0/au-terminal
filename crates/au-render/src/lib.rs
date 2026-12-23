//! wgpu renderer for au-terminal: glyph atlas, damage tracking and terminal
//! drawing.
//!
//! The renderer is read-only over [`au_core`] state; it owns no terminal
//! semantics.
