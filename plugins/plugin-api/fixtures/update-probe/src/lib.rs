//! Fixture: `request-playlist-update` through an RPC.
//!
//! `request` takes `{"targets": [...], "image": bool}` and answers
//! `{"run": "<id>"}` or `{"error": "<err>"}`. With `image: true` it also calls
//! `host-v1-1::cache-image-with-headers`, so one component imports both
//! additive host interfaces while exporting `rpc` and
//! `managed-channel-hooks-v1-1`.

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
            if payload.get("image").and_then(serde_json::Value::as_bool).unwrap_or(false) {
                let _ = images::cache_with_headers("http://127.0.0.1:9/probe.png", &[]);
            }
            Ok(match playlist::request_update(&targets) {
                Ok(run) => serde_json::json!({ "run": run }),
                Err(error) => serde_json::json!({ "error": error }),
            }
            .to_string())
        }
    }

    impl ManagedChannelHooksV1_1 for Probe {
        fn reconcile(_req: &ManagedChannelRequest) -> Result<ManagedChannelResult, String> {
            Ok(ManagedChannelResult { channels: vec![], programmes: vec![], guide_channels: vec![] })
        }
    }
}
