use crate::matching::Candidate;
use crate::model::Track;
pub mod amll;
pub mod betterlyrics;
pub mod genius;
pub mod lrclib;
pub mod lrcmux;
pub mod megalobiz;
pub mod musixmatch;
pub mod netease;
pub mod qqmusic;
pub mod unison;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ProviderName {
    #[default]
    Lrclib,
    Musixmatch,
    Netease,
    Megalobiz,
    Genius,
    /// Aggregator (Deezer/KuGou/YouTube Music) via api.lrcmux.dev.
    Lrcmux,
    /// TTML word-sync via api.betterlyrics.org.
    BetterLyrics,
    /// Hand-timed TTML database via api.amll.dev.
    Amll,
    /// Community TTML/LRC uploads via unison.betterlyrics.org.
    Unison,
    /// QQ Music direct (QRC/LRC via c.y.qq.com).
    QqMusic,
}

impl ProviderName {
    pub const ALL: [Self; 10] = [
        Self::Lrclib,
        Self::Musixmatch,
        Self::Netease,
        Self::Megalobiz,
        Self::Genius,
        Self::Lrcmux,
        Self::BetterLyrics,
        Self::Amll,
        Self::Unison,
        Self::QqMusic,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Lrclib => "LRCLib",
            Self::Musixmatch => "Musixmatch",
            Self::Netease => "NetEase",
            Self::Megalobiz => "Megalobiz",
            Self::Genius => "Genius",
            Self::Lrcmux => "LRCmux",
            Self::BetterLyrics => "BetterLyrics",
            Self::Amll => "AMLL",
            Self::Unison => "Unison",
            Self::QqMusic => "QQ Music",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderLyrics {
    pub provider: ProviderName,
    pub synced: Option<String>,
    pub plain: Option<String>,
    pub confidence: f32,
}

impl ProviderLyrics {
    pub fn best_text(&self) -> Option<&str> {
        self.synced.as_deref().or(self.plain.as_deref())
    }

    pub fn is_synced(&self) -> bool {
        self.synced.is_some()
    }
}

#[derive(Debug, Clone, Error)]
pub enum ProviderError {
    #[error("provider request failed: {0}")]
    Request(String),
    #[error("provider response could not be parsed: {0}")]
    Parse(String),
    #[error("provider rate limit reached; retry after {retry_after_seconds:?} seconds")]
    RateLimited { retry_after_seconds: Option<u64> },
    #[error("{provider} daily limit reached (resets in {resets_in_seconds}s)")]
    DailyLimitReached {
        provider: String,
        resets_in_seconds: u64,
    },
    #[error("provider has no matching lyrics")]
    NotFound,
}

/// `Retry-After` seconds from a response, when present (shared by providers
/// that surface 429s instead of silently swallowing them).
pub(crate) fn retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

/// Plain-text form of a synced LRC document: the timestamp tags stripped,
/// one lyric line per line. Providers that only return synced/word-timed
/// text (TTML converters, QRC, aggregators) use this for their `plain`
/// candidate field; `None` when nothing readable remains.
pub(crate) fn plain_from_synced(synced: &str) -> Option<String> {
    let texts: Vec<String> = crate::lrc::parse_lines(synced)
        .into_iter()
        .map(|line| line.text)
        .filter(|text| !text.trim().is_empty())
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join("\n"))
    }
}

pub(crate) fn non_empty_text(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

pub trait LyricsProvider: Send + Sync {
    fn name(&self) -> ProviderName;
    fn search(&self, track: &Track) -> Result<Vec<Candidate>, ProviderError>;
    fn rate_limiter(&self) -> Option<&crate::rate_limiter::AdaptiveRateLimiter> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_synchronized_provider_text() {
        let result = ProviderLyrics {
            provider: ProviderName::Lrclib,
            synced: Some("[00:01]synced".to_string()),
            plain: Some("plain".to_string()),
            confidence: 0.9,
        };
        assert_eq!(result.best_text(), Some("[00:01]synced"));
        assert!(result.is_synced());
    }
}
