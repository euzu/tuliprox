//! Fixture: exports `source-hooks-v1-1` and records the position of every call.
//!
//! Each channel title becomes `pass/index/count/len`, so a host test can read
//! the batch the plugin saw back from the item it changed.

use tuliprox_plugin_sdk::prelude::*;

#[tuliprox_plugin]
mod plugin {
    use super::*;

    pub struct Probe;

    impl SourceHooksV1_1 for Probe {
        fn on_playlist_loaded_batch(
            _input_name: &str,
            batch: LoadedBatch,
            channels: Vec<Channel>,
        ) -> Result<Vec<ChannelChange>, String> {
            let len = channels.len();
            Ok(channels
                .into_iter()
                .map(|mut channel| {
                    channel.title = format!("{}/{}/{}/{}", batch.pass, batch.index, batch.count, len);
                    ChannelChange::Modified(channel)
                })
                .collect())
        }
    }
}
