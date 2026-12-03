//! Fixture: exports both `source-hooks` and `source-hooks-v1-1`. The registry
//! must reject such a component at load.

wit_bindgen::generate!({
    path: "../../wit",
    inline: r#"
        package fixture:source-probe-both;

        world probe {
            include tuliprox:plugin/base@1.0.0;
            export tuliprox:plugin/source-hooks@1.0.0;
            export tuliprox:plugin/source-hooks-v1-1@1.0.0;
        }
    "#,
    world: "probe",
    generate_all,
});

use exports::tuliprox::plugin::{lifecycle, source_hooks, source_hooks_v1_1};
use tuliprox::plugin::types::{Channel, ChannelChange};

struct Probe;

impl lifecycle::Guest for Probe {
    fn init(_settings: String) -> Result<(), String> { Ok(()) }
}

impl source_hooks::Guest for Probe {
    fn on_playlist_loaded(_input_name: String, _channels: Vec<Channel>) -> Result<Vec<ChannelChange>, String> {
        Ok(Vec::new())
    }
}

impl source_hooks_v1_1::Guest for Probe {
    fn on_playlist_loaded_batch(
        _input_name: String,
        _batch: source_hooks_v1_1::LoadedBatch,
        _channels: Vec<Channel>,
    ) -> Result<Vec<ChannelChange>, String> {
        Ok(Vec::new())
    }
}

export!(Probe);
