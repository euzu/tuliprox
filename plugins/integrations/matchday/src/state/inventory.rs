//! The stream inventory of one input.
//!
//! `playlist.loaded` merges it from the live channels of the configured groups,
//! batch by batch, and marks every record with the pass that last saw it;
//! reconcile reads it back to know each stream's URL, name and group without
//! calling the host.

use super::{chunk, key_part};
use serde::{Deserialize, Serialize};

/// One live stream the source scan kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryStream {
    /// The stable key within the input: the provider stream id when present.
    pub stream_key: String,
    /// The stream name.
    pub name: String,
    /// The source group.
    pub group: String,
    /// The playback URL.
    pub url: String,
    /// The provider's frozen stream id.
    pub provider_stream_id: String,
    /// The input the stream came from.
    pub input: String,
    /// The guide id of a linear channel, matched by its guide titles; empty for
    /// every other stream.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub epg_id: String,
    /// The id of the `playlist.loaded` pass that last saw the stream. A record
    /// whose id is not the running pass is pruned when that pass completes.
    #[serde(default)]
    pub last_pass: u64,
    /// The source no longer lists the stream, but a channel still holds it. It is
    /// recorded for its current name and is never matched.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excluded: bool,
}

/// The KV key of an input's inventory.
#[must_use]
pub fn key(input: &str) -> String { format!("inv:{}", key_part(input)) }

/// Stores the inventory of `input`, replacing an earlier one.
pub fn store(input: &str, streams: &[InventoryStream]) -> Result<(), String> {
    chunk::store(&key(input), &streams.to_vec())?;
    super::registry::touch(&key(input), input)
}

/// The stored inventory of `input`.
pub fn load(input: &str) -> Result<Option<Vec<InventoryStream>>, String> { chunk::load(&key(input)) }

/// Removes the inventory of `input`.
pub fn delete(input: &str) -> Result<(), String> {
    chunk::delete(&key(input))?;
    super::registry::forget(&key(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    fn stream(key: &str, name: &str, group: &str) -> InventoryStream {
        InventoryStream {
            stream_key: key.to_string(),
            name: name.to_string(),
            group: group.to_string(),
            url: format!("https://provider.example/{key}.ts"),
            provider_stream_id: key.to_string(),
            input: "Provider A".to_string(),
            epg_id: String::new(),
            last_pass: 1,
            excluded: false,
        }
    }

    #[test]
    fn an_inventory_round_trips_per_input() {
        mock::reset();
        mock::set_now(1_000);
        let streams = [stream("1", "NFL: Chiefs at Lions", "Sports")];
        store("Provider A", &streams).expect("the mock store accepts it");
        assert_eq!(load("Provider A").expect("the inventory reads"), Some(streams.to_vec()));
        assert_eq!(load("Provider B").expect("another input is separate"), None);
        assert_eq!(key("Provider A"), "inv:Provider A");
        delete("Provider A").expect("the mock store deletes");
        assert_eq!(load("Provider A").expect("the deleted input reads"), None);
    }
}
