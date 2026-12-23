//! Bounded scrollback history.

use std::collections::VecDeque;

use crate::cell::Cell;

/// Ring buffer of lines that scrolled off the top of the primary screen.
#[derive(Debug)]
pub struct Scrollback {
    rows: VecDeque<Vec<Cell>>,
    limit: usize,
}

impl Scrollback {
    /// Creates a history capped at `limit` lines (0 disables history).
    pub fn new(limit: usize) -> Self {
        Self {
            rows: VecDeque::new(),
            limit,
        }
    }

    /// Appends one line, evicting the oldest when at capacity.
    pub(crate) fn push(&mut self, row: Vec<Cell>) {
        if self.limit == 0 {
            return;
        }
        if self.rows.len() == self.limit {
            self.rows.pop_front();
        }
        self.rows.push_back(row);
    }

    /// Drops all history.
    pub fn clear(&mut self) {
        self.rows.clear();
    }

    /// Number of stored lines.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether no lines are stored.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The configured cap.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// One stored line, oldest first.
    pub fn line(&self, index: usize) -> Option<&[Cell]> {
        self.rows.get(index).map(Vec::as_slice)
    }
}
