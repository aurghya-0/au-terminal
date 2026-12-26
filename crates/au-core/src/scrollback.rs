//! Bounded scrollback history.

use std::collections::VecDeque;

use crate::row::Row;

/// Ring buffer of lines that scrolled off the top of the primary screen.
#[derive(Debug)]
pub struct Scrollback {
    rows: VecDeque<Row>,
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

    /// Appends one row, returning whether the oldest line was evicted when at
    /// capacity.
    pub(crate) fn push(&mut self, row: Row) -> bool {
        if self.limit == 0 {
            return false;
        }
        let evicted = if self.rows.len() == self.limit {
            self.rows.pop_front();
            true
        } else {
            false
        };
        self.rows.push_back(row);
        evicted
    }

    /// Drops all history.
    pub fn clear(&mut self) {
        self.rows.clear();
    }

    /// Number of stored lines.
    // `len` is a bounded-history measurement; callers compare against `limit`,
    // so an `is_empty` helper has no caller.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// The configured cap.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// One stored line, oldest first.
    pub fn line(&self, index: usize) -> Option<&Row> {
        self.rows.get(index)
    }
}
