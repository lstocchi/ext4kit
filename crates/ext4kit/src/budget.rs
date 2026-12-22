//! The streaming-budget failure, shared by the tracked layer and
//! [`crate::error::Error`].
//!
//! The type lives outside the tracked layer so the error vocabulary stays
//! whole when the `tracked` feature is off; a wrapper that handles a
//! snapshot's budget handles a capture's the same way.

// Re-exported by `crate::api`, so every item and field must be documented.
#![warn(missing_docs)]

use crate::text::escape_display;
use std::fmt;

/// The run's streaming budget is exhausted. Always terminal: a caller that
/// carries per-path failures forward must stop the run on this error
/// instead of recording it as one more failed path.
///
/// The largest contributors travel as data ([`BudgetExceeded::largest`]),
/// so a wrapper can show them without parsing the display text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetExceeded {
    largest: Vec<(String, u64)>,
}

impl BudgetExceeded {
    #[cfg(feature = "tracked")]
    pub(crate) fn new(largest: Vec<(String, u64)>) -> Self {
        Self { largest }
    }

    /// The five largest contributors, largest first, as `(path, bytes)`.
    pub fn largest(&self) -> &[(String, u64)] {
        &self.largest
    }
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let largest = self
            .largest
            .iter()
            .map(|(path, size)| format!("{} ({size} bytes)", escape_display(path)))
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            formatter,
            "the run would stream more than its byte budget: {largest}"
        )
    }
}

impl std::error::Error for BudgetExceeded {}
