//! The mode beside the message box.

use gpui_kit::component::IconName;
use gpui_kit::*;
use runner_core::mode::Mode;
use runner_core::sandbox;

actions!(composer, [NextMode]);

/// In the message box Shift+Tab changes the mode; elsewhere it still moves
/// focus back.
pub const CONTEXT: &str = "Composer";

pub fn bind_keys(cx: &mut App) {
    let context = format!("{CONTEXT} > Input");
    cx.bind_keys([KeyBinding::new("shift-tab", NextMode, Some(&context))]);
}

/// How `mode` is shown: its name, its icon, and what it allows in one line.
pub fn shown(mode: Mode) -> (&'static str, IconName, &'static str) {
    match mode {
        Mode::Ask => (
            "Ask",
            IconName::User,
            if sandbox::ENFORCED {
                "Grateful can read your files and change the ones in this folder. It asks before going further."
            } else {
                "Grateful can read your files and change the ones in this folder. It asks before running any command."
            },
        ),
        Mode::Plan => (
            "Plan",
            IconName::Map,
            "Grateful can read your files but changes nothing, and ends with a plan for you.",
        ),
        Mode::Auto => (
            "Auto",
            IconName::Bot,
            if sandbox::ENFORCED {
                "Grateful can read your files and change the ones in this folder. A reviewer model decides when it wants to go further."
            } else {
                "Grateful can read your files and change the ones in this folder. A reviewer model decides before it runs any command."
            },
        ),
    }
}
