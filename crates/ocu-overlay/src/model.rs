//! The planner model: warm claude processes speaking stream-json, with no
//! tools, that write Tandem lines.

/// What a running model turn reports, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    /// Text the model just wrote; one line may span several deltas.
    Text(String),
    /// Token counts for the turn, as the API reported them.
    Usage(Usage),
    /// The turn ended; `cut` when it stopped at its token limit.
    Done { cut: bool },
    /// The process failed or went silent; the turn is over.
    Failed(String),
}

/// Tokens one turn used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub output: u64,
}
