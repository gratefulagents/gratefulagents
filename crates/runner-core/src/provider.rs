//! A run's saved model determines both its wire protocol and its sign-in.

use std::ops::{Index, IndexMut};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    ChatGpt,
    Claude,
}

impl Provider {
    pub const ALL: [Self; 2] = [Self::ChatGpt, Self::Claude];

    /// Keep existing model names (including custom ChatGPT models) working.
    pub fn for_model(model: &str) -> Self {
        if model.trim().starts_with("claude-") {
            Self::Claude
        } else {
            Self::ChatGpt
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::ChatGpt => crate::chatgpt::DEFAULT_MODEL,
            Self::Claude => crate::claude::DEFAULT_MODEL,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::Claude => "claude",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::Claude => "Claude Code",
        }
    }
}

/// Independent state for the two subscriptions. Neither is a fallback for
/// an existing run on the other.
#[derive(Clone, Debug, Default)]
pub struct ByProvider<T> {
    pub chatgpt: T,
    pub claude: T,
}

impl<T> ByProvider<T> {
    pub fn new(mut f: impl FnMut(Provider) -> T) -> Self {
        Self {
            chatgpt: f(Provider::ChatGpt),
            claude: f(Provider::Claude),
        }
    }
}

impl<T> Index<Provider> for ByProvider<T> {
    type Output = T;

    fn index(&self, provider: Provider) -> &T {
        match provider {
            Provider::ChatGpt => &self.chatgpt,
            Provider::Claude => &self.claude,
        }
    }
}

impl<T> IndexMut<Provider> for ByProvider<T> {
    fn index_mut(&mut self, provider: Provider) -> &mut T {
        match provider {
            Provider::ChatGpt => &mut self.chatgpt,
            Provider::Claude => &mut self.claude,
        }
    }
}
