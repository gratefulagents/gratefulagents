//! What a run's saved events tell of what goes on in it beside its
//! conversation: its subagents, the commands it left running and the pull
//! requests it opened. Each is fed one event at a time, so nothing is read
//! twice. The app and phones both show it.

pub mod commands;
pub mod pulls;
pub mod subagents;
