//! Music state: the Subsonic account store, the music index rebuild,
//! per-target catalogs and views, scrobbling, and the Spotify import.

pub mod import;
mod index;
mod radio;
mod scrobble;
mod subsonic;
mod target_catalogs;
mod view;

pub use self::{radio::*, scrobble::*, subsonic::*, target_catalogs::*, view::*};
