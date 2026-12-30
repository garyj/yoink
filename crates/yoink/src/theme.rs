//! The theme picked in the window, and the file that remembers it.

use std::io;
use std::path::Path;

use gpui_kit::assets::IconName as Icons;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeChoice {
    /// Follows the desktop's light or dark setting.
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    /// A missing or unreadable file gives `System`.
    pub fn load(path: &Path) -> Self {
        let saved = std::fs::read_to_string(path).unwrap_or_default();
        [Self::Light, Self::Dark]
            .into_iter()
            .find(|choice| choice.name() == saved.trim())
            .unwrap_or(Self::System)
    }

    pub fn save(self, path: &Path) -> io::Result<()> {
        std::fs::write(path, self.name())
    }

    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn icon(self) -> Icons {
        match self {
            Self::System => Icons::SunMoon,
            Self::Light => Icons::Sun,
            Self::Dark => Icons::Moon,
        }
    }
}
