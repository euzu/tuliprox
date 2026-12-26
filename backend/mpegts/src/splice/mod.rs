//! Splicing of MPEG-TS from several sources into one continuous output.

mod aligner;
pub mod live_edge;
mod pcr_clock;
mod program_map;
mod random_access;
mod rap_detector;
mod realtime;
mod segmenter;

pub use aligner::{SpliceOutput, TsSpliceAligner};
pub use live_edge::{TrimOutput, TsLiveEdgeTrim};
pub use pcr_clock::first_clock;
pub(crate) use pcr_clock::PCR_MODULUS;
pub use random_access::TsRandomAccessScanner;
pub use realtime::RealtimeMeter;
pub use segmenter::{TsSegment, TsSegmenter};

#[cfg(test)]
mod live_edge_tests;
#[cfg(test)]
mod random_access_tests;
#[cfg(test)]
mod realtime_tests;
#[cfg(test)]
mod segmenter_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
