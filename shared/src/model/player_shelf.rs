use crate::model::WatchProgressKind;
use serde::{Deserialize, Serialize};
use std::{
    fmt::{Display, Formatter},
    str::FromStr,
};

/// Media kind allowed in `/api/v1/me/shelf/favourites`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayerFavouriteKind {
    Live,
    Movie,
    Series,
}

impl PlayerFavouriteKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Movie => "movie",
            Self::Series => "series",
        }
    }
}

impl Display for PlayerFavouriteKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
}

impl FromStr for PlayerFavouriteKind {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "live" => Ok(Self::Live),
            "movie" => Ok(Self::Movie),
            "series" => Ok(Self::Series),
            _ => Err(()),
        }
    }
}

/// Favourite entry returned by `GET /api/v1/me/shelf/favourites`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerFavouriteItemDto {
    pub kind: PlayerFavouriteKind,
    pub virtual_id: u32,
    pub name: String,
    pub logo: String,
    pub group: String,
    pub added_at: u64,
}

/// Paged response returned by `GET /api/v1/me/shelf/favourites`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerFavouritesPageDto {
    pub items: Vec<PlayerFavouriteItemDto>,
    pub next_offset: Option<usize>,
}

/// Unfinished movie, episode or recording, or the next episode of a series, returned by `GET /api/v1/me/shelf/continue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinueWatchingItemDto {
    pub kind: WatchProgressKind,
    pub virtual_id: u32,
    pub name: String,
    pub logo: String,
    pub group: String,
    pub position_secs: u32,
    pub duration_secs: Option<u32>,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_virtual_id: Option<u32>,
    /// The episode before it was watched to the end, this one was not started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub next: bool,
    /// Id of the recording in the recordings API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favourite_kind_serde_and_parse_round_trip() {
        for (kind, raw) in [
            (PlayerFavouriteKind::Live, "live"),
            (PlayerFavouriteKind::Movie, "movie"),
            (PlayerFavouriteKind::Series, "series"),
        ] {
            let parsed = raw.parse::<PlayerFavouriteKind>().unwrap();
            assert_eq!(parsed, kind);
            assert_eq!(kind.to_string(), raw);
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{raw}\""));
            assert_eq!(serde_json::from_str::<PlayerFavouriteKind>(&json).unwrap(), kind);
        }
        assert!("episode".parse::<PlayerFavouriteKind>().is_err());
        assert!(serde_json::from_str::<PlayerFavouriteKind>("\"episode\"").is_err());
    }
}
