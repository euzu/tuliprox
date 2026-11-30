//! Fixture: `request-playlist-update` without the managed-channel hook.
//!
//! The component imports `host-v1-2` (the SDK world always does) and exports
//! only `rpc`; the host must refuse the call with `forbidden`.

use tuliprox_plugin_sdk::prelude::*;

#[tuliprox_plugin]
mod plugin {
    use super::*;

    pub struct Probe;

    impl Rpc for Probe {
        fn call(_method: &str, payload: &str) -> Result<String, String> {
            let payload: serde_json::Value = serde_json::from_str(payload).map_err(|err| err.to_string())?;
            let targets: Vec<String> = payload
                .get("targets")
                .and_then(serde_json::Value::as_array)
                .map(|targets| targets.iter().filter_map(serde_json::Value::as_str).map(ToString::to_string).collect())
                .unwrap_or_default();
            Ok(match playlist::request_update(&targets) {
                Ok(run) => serde_json::json!({ "run": run }),
                Err(error) => serde_json::json!({ "error": error }),
            }
            .to_string())
        }
    }
}
