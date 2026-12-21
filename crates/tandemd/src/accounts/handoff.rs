//! Account-switch prompts (SPEC §6). The history a new session needs travels as a portable
//! handoff built by [`crate::harness::handoff`] when the session starts fresh; this module only
//! names what the new session is asked to do.

/// What a resumed or handed-off session is asked to do.
pub const CONTINUE: &str = "Continue where you left off.";
