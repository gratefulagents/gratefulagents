//! How much the agent may do without the user, as the user chose for a run.
//! It can change at any time, and counts from the agent's next action.

use std::fmt;
use std::str::FromStr;

use anyhow::Context;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Work within the sandbox, and ask the user before going further.
    #[default]
    Ask,
    /// Read and change nothing, then give the user a plan.
    Plan,
    /// As `Ask`, but a reviewer answers in place of the user.
    Auto,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Ask, Self::Plan, Self::Auto];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Plan => "plan",
            Self::Auto => "auto",
        }
    }

    /// The one after this, in the order the user steps through them.
    pub fn next(self) -> Self {
        match self {
            Self::Ask => Self::Plan,
            Self::Plan => Self::Auto,
            Self::Auto => Self::Ask,
        }
    }

    /// What the agent is told about this mode, on top of its usual
    /// instructions.
    pub(crate) fn instructions(self) -> &'static str {
        match self {
            Self::Ask => "",
            Self::Plan => {
                "\n\n\
                 The user chose plan mode: work out a plan with them and change nothing. Commands \
                 run in a read-only sandbox. They can read files and use temporary folders, but \
                 cannot change anything in the workspace or reach the network, and nothing can \
                 run outside the sandbox. apply_patch does not work. Read the code, run read-only \
                 commands to check what you need to, and ask the user about choices only they can \
                 make. Then end your turn with the plan: what to change and where, in order, how \
                 to check it, and any open questions. Only the user can end plan mode. Until they \
                 do, if they ask for changes, plan them instead of making them."
            }
            Self::Auto => {
                "\n\n\
                 In this run a reviewer answers requests to go beyond the sandbox in place of the \
                 user, judging them by what the user asked for. Write the justification for it \
                 the same way. If it refuses, you are told why: find a safer way that stays \
                 within the sandbox, or stop and tell the user what you need."
            }
        }
    }
}

impl FromStr for Mode {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == name)
            .with_context(|| format!("there is no mode {name:?}; use ask, plan or auto"))
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_reads_back_from_its_name() {
        for mode in Mode::ALL {
            assert_eq!(mode.as_str().parse::<Mode>().unwrap(), mode);
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{mode}\""));
        }
        assert!("full".parse::<Mode>().is_err());
        assert_eq!(Mode::Auto.next().next().next(), Mode::Auto);
    }
}
