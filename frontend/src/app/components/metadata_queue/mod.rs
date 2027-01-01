//! The metadata queue page: statistics header, filters, and the paged
//! entries table. The words and rules live in `format`, free of Yew.

mod format;
mod metadata_queue_view;

pub use format::format_age_secs;
pub use metadata_queue_view::MetadataQueueView;
