//! Spotify import parsing and catalog matching. Parsing turns a
//! pasted link and an embed page into tracks; matching scores those
//! tracks against the visible catalog. Both parts are pure.

pub mod fetcher;
pub mod limiter;
pub mod matcher;
pub mod spotify;

pub use fetcher::{EmbedFetchError, HttpEmbedFetcher, SpotifyEmbedFetcher};
pub use limiter::SpotifyImportLimiter;
pub use matcher::{normalize_artist, normalize_title, CatalogTrack, Match, MatchIndex};
pub use spotify::{
    embed_url, parse_embed_page, parse_spotify_link, EmbedError, ParseError, SpotifyCollection, SpotifyKind,
    SpotifyRef, SpotifyTrack,
};
