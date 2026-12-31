//! A run's saved model determines both its wire protocol and its sign-in.

use std::ops::{Index, IndexMut};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    ChatGpt,
    Claude,
    Copilot,
}

impl Provider {
    pub const ALL: [Self; 3] = [Self::ChatGpt, Self::Claude, Self::Copilot];

    /// Keep existing model names (including custom ChatGPT models) working.
    pub fn for_model(model: &str) -> Self {
        let model = model.trim();
        if model.starts_with(crate::copilot::PREFIX) {
            Self::Copilot
        } else if model.starts_with("claude-") {
            Self::Claude
        } else {
            Self::ChatGpt
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::ChatGpt => crate::chatgpt::DEFAULT_MODEL,
            Self::Claude => crate::claude::DEFAULT_MODEL,
            Self::Copilot => crate::copilot::DEFAULT_MODEL,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::Claude => "claude",
            Self::Copilot => "copilot",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::Claude => "Claude Code",
            Self::Copilot => "GitHub Copilot",
        }
    }
}

/// Independent state for each subscription.
#[derive(Clone, Debug, Default)]
pub struct ByProvider<T> {
    pub chatgpt: T,
    pub claude: T,
    pub copilot: T,
}

impl<T> ByProvider<T> {
    pub fn new(mut f: impl FnMut(Provider) -> T) -> Self {
        Self {
            chatgpt: f(Provider::ChatGpt),
            claude: f(Provider::Claude),
            copilot: f(Provider::Copilot),
        }
    }
}

impl ByProvider<bool> {
    pub fn any(&self) -> bool {
        Provider::ALL.into_iter().any(|p| self[p])
    }
}

impl<T> Index<Provider> for ByProvider<T> {
    type Output = T;

    fn index(&self, provider: Provider) -> &T {
        match provider {
            Provider::ChatGpt => &self.chatgpt,
            Provider::Claude => &self.claude,
            Provider::Copilot => &self.copilot,
        }
    }
}

impl<T> IndexMut<Provider> for ByProvider<T> {
    fn index_mut(&mut self, provider: Provider) -> &mut T {
        match provider {
            Provider::ChatGpt => &mut self.chatgpt,
            Provider::Claude => &mut self.claude,
            Provider::Copilot => &mut self.copilot,
        }
    }
}
