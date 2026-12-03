use tuliprox_plugin_sdk::prelude::*;

#[tuliprox_plugin]
mod plugin {
    use super::*;

    pub struct Probe;

    impl Rpc for Probe {
        fn call(_method: &str, payload: &str) -> Result<String, String> {
            kv::set_str("state", payload)?;
            Ok("{}".into())
        }
    }

    impl ManagedChannelHooksV1_1 for Probe {
        fn reconcile(req: &ManagedChannelRequest) -> Result<ManagedChannelResult, String> {
            let state: serde_json::Value = serde_json::from_str(&kv::get_str("state")?.unwrap_or_else(|| "{}".into()))
                .map_err(|e| e.to_string())?;
            if state["destination"].as_str().is_some_and(|name| name != req.name) {
                return Ok(ManagedChannelResult { channels: vec![], programmes: vec![], guide_channels: vec![] });
            }
            let source =
                state["source_input"].as_str().or_else(|| req.inputs.first().map(String::as_str)).unwrap_or("outside");
            match state["mode"].as_str().unwrap_or("") {
                "fail" => return Err("simulated outage".into()),
                "trap" => panic!("simulated trap"),
                "spin" => loop {
                    std::hint::black_box(1u64);
                },
                "empty" => {
                    return Ok(ManagedChannelResult { channels: vec![], programmes: vec![], guide_channels: vec![] });
                }
                _ => {}
            }

            let count = state["count"].as_u64().unwrap_or(2);
            let programmes_per_channel = state["programmes_per_channel"].as_u64().unwrap_or(1);
            let guide_count = state["guide_channels"].as_u64().unwrap_or(1);
            let mode = state["mode"].as_str().unwrap_or("");
            let lower_programme_channel = state["programme_channel_case"].as_str() == Some("lower");
            let epg_id = state["epg_id"].as_str().map(ToString::to_string);

            let channels: Vec<ManagedChannelV11> = (0..count)
                .map(|index| {
                    let failover_group = state["failover_keys"]
                        .as_array()
                        .and_then(|keys| keys.get(index as usize))
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| state["failover_group"].as_str())
                        .map(ToString::to_string);
                    ManagedChannelV11 {
                        source_input: source.to_string(),
                        id: if state["duplicate"].as_bool().unwrap_or(false) {
                            "same".into()
                        } else {
                            format!("team-{index}")
                        },
                        value: Channel {
                            handle: 999,
                            input_name: "spoof".into(),
                            input_stream_id: "provider-id-spoof".into(),
                            name: format!("{} {index}", state["label"].as_str().unwrap_or("Team")),
                            title: String::new(),
                            group: "Sports".into(),
                            url: format!(
                                "https://streams.test/{}/{index}.ts",
                                state["variant"].as_str().unwrap_or("original")
                            ),
                            epg_id: epg_id.clone().or_else(|| Some(format!("Managed.{index}"))),
                            logo: String::new(),
                            chno: Some(5000 + index as u32),
                            item_type: ItemType::Live,
                            cluster: Cluster::Live,
                            extra: vec![],
                        },
                        failover_group,
                    }
                })
                .collect();

            let mut guide_channels: Vec<EpgChannel> = if mode == "duplicate_guide_id" {
                vec![
                    EpgChannel { id: "Guide.One".into(), names: vec!["Guide One".into()], icon: None },
                    EpgChannel { id: "guide.one".into(), names: vec!["Guide Dup".into()], icon: None },
                ]
            } else {
                (0..guide_count)
                    .map(|index| EpgChannel {
                        id: format!("Guide.{index}"),
                        names: vec![format!("Guide {index}")],
                        icon: Some(format!("https://img.test/guide-{index}.png")),
                    })
                    .collect()
            };

            let mut programmes = Vec::new();
            let make_programme = |channel: String, start: i64, stop: i64, title: String| EpgProgrammeV11 {
                channel,
                start,
                stop,
                title: Some(title),
                description: Some("Match desc".into()),
                categories: vec![EpgCategory { value: "Sports".into(), lang: Some("en".into()) }],
                catchup_id: None,
                icon: None,
                is_live: true,
                is_new: false,
                previously_shown: false,
                extra: vec![],
                sub_title: Some("Sub".into()),
                episode_nums: vec![EpgEpisodeNum { system: Some("xmltv_ns".into()), value: "1.0".into() }],
            };

            match mode {
                "invalid_programme_channel" => {
                    programmes.push(make_programme("missing.epg".into(), 1_700_000_000, 1_700_003_600, "Bad".into()));
                }
                "stop_le_start" => {
                    let ch = channels.first().and_then(|c| c.value.epg_id.clone()).unwrap_or_else(|| "Guide.0".into());
                    programmes.push(make_programme(ch, 1_700_000_000, 1_700_000_000, "ZeroLen".into()));
                }
                "oversize" => {
                    if guide_channels.is_empty() && channels.is_empty() {
                        guide_channels.push(EpgChannel {
                            id: "Guide.0".into(),
                            names: vec!["Guide 0".into()],
                            icon: None,
                        });
                    }
                    let ch = channels
                        .first()
                        .and_then(|c| c.value.epg_id.clone())
                        .or_else(|| guide_channels.first().map(|g| g.id.clone()))
                        .unwrap_or_default();
                    let big = "x".repeat(1024 * 1024);
                    for index in 0..66_i64 {
                        let start = 1_700_000_000 + index * 3600;
                        programmes.push(make_programme(ch.clone(), start, start + 3600, big.clone()));
                    }
                }
                _ => {
                    for index in 0..count {
                        let raw_ch = epg_id.clone().unwrap_or_else(|| format!("Managed.{index}"));
                        let ch = if lower_programme_channel { raw_ch.to_ascii_lowercase() } else { raw_ch };
                        for p_idx in 0..programmes_per_channel {
                            let start = 1_700_000_000 + (p_idx as i64) * 3600;
                            programmes.push(make_programme(
                                ch.clone(),
                                start,
                                start + 3600,
                                format!("Channel {index} Prog {p_idx}"),
                            ));
                        }
                    }
                    for index in 0..guide_count {
                        let raw_ch = format!("Guide.{index}");
                        let ch = if lower_programme_channel { raw_ch.to_ascii_lowercase() } else { raw_ch };
                        for p_idx in 0..programmes_per_channel {
                            let start = 1_700_010_000 + (p_idx as i64) * 3600;
                            programmes.push(make_programme(
                                ch.clone(),
                                start,
                                start + 3600,
                                format!("Guide {index} Prog {p_idx}"),
                            ));
                        }
                    }
                }
            }

            Ok(ManagedChannelResult { channels, programmes, guide_channels })
        }
    }
}
