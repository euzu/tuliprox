//! Spotify import parsing and catalog matching. Parsing turns a
//! pasted link and an embed page into tracks; matching scores those
//! tracks against the visible catalog. Both parts are pure.

pub mod matcher;
pub mod spotify;

pub use matcher::{normalize_artist, normalize_title, CatalogTrack, Match, MatchIndex};
pub use spotify::{
    embed_url, parse_embed_page, parse_spotify_link, EmbedError, ParseError, SpotifyCollection, SpotifyKind,
    SpotifyRef, SpotifyTrack,
};
