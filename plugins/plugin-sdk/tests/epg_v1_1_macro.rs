//! `#[tuliprox_plugin]` with `EpgTransformHooksV1_1` and `EpgEnrichHooksV1_1`.

use tuliprox_plugin_sdk::{bindings::exports::tuliprox::plugin as exports, prelude::*};

#[tuliprox_plugin(manifest = "tests/fixtures/epg_v1_1_manifest.yml")]
mod plugin {
    use super::*;

    pub struct EpgV11Fixture;

    impl EpgTransformHooksV1_1 for EpgV11Fixture {
        fn transform_programmes(
            _source: &str,
            mut programmes: Vec<EpgProgrammeV11>,
        ) -> Result<Vec<EpgProgrammeV11>, String> {
            for programme in &mut programmes {
                programme.start += 60;
                programme.stop += 60;
            }
            Ok(programmes)
        }
    }

    impl EpgEnrichHooksV1_1 for EpgV11Fixture {
        fn enrich_programmes(
            channel_id: &str,
            mut programmes: Vec<EpgProgrammeV11>,
        ) -> Result<Vec<EpgProgrammeV11>, String> {
            programmes.push(EpgProgrammeV11 {
                channel: channel_id.to_string(),
                start: 100,
                stop: 200,
                title: Some("Added".to_string()),
                description: None,
                categories: Vec::new(),
                catchup_id: None,
                icon: None,
                is_live: false,
                is_new: true,
                previously_shown: false,
                extra: Vec::new(),
                sub_title: Some("Part 1".to_string()),
                episode_nums: vec![EpgEpisodeNum {
                    system: Some("xmltv_ns".to_string()),
                    value: "1.2.0/1".to_string(),
                }],
            });
            Ok(programmes)
        }
    }
}

#[test]
fn epg_v1_1_module_exposes_manifest_hooks_and_v1_1_exports() {
    assert_eq!(plugin::HOOK_IDS, ["epg.transform-programmes", "epg.enrich-programmes"]);
    assert_eq!(
        plugin::EXPORTS,
        [
            "tuliprox:plugin/lifecycle@1.0.0",
            "tuliprox:plugin/epg-enrich-hooks-v1-1@1.0.0",
            "tuliprox:plugin/epg-transform-hooks-v1-1@1.0.0",
        ]
    );
}

#[test]
fn epg_v1_1_adapters_preserve_sub_title_and_episode_nums() {
    use exports::{epg_enrich_hooks_v1_1::Guest as _, epg_transform_hooks_v1_1::Guest as _};

    let ep = EpgEpisodeNum { system: Some("xmltv_ns".to_string()), value: "0.4.0/1".to_string() };
    let programme = EpgProgrammeV11 {
        channel: "ch1".to_string(),
        start: 600,
        stop: 1_200,
        title: Some("Show".to_string()),
        description: None,
        categories: vec![EpgCategory { value: "Drama".to_string(), lang: Some("en".to_string()) }],
        catchup_id: None,
        icon: None,
        is_live: false,
        is_new: false,
        previously_shown: false,
        extra: Vec::new(),
        sub_title: Some("Episode 5".to_string()),
        episode_nums: vec![ep],
    };

    let transformed = <tuliprox_plugin_sdk::__private::Adapter<plugin::EpgV11Fixture>>::transform_programmes(
        "src".to_string(),
        vec![programme],
    )
    .unwrap();
    assert_eq!(transformed.len(), 1);
    assert_eq!(transformed[0].start, 660);
    assert_eq!(transformed[0].stop, 1_260);
    assert_eq!(transformed[0].sub_title.as_deref(), Some("Episode 5"));
    assert_eq!(
        transformed[0].episode_nums.iter().map(|e| (e.system.as_deref(), e.value.as_str())).collect::<Vec<_>>(),
        vec![(Some("xmltv_ns"), "0.4.0/1")]
    );

    let enriched = <tuliprox_plugin_sdk::__private::Adapter<plugin::EpgV11Fixture>>::enrich_programmes(
        "ch1".to_string(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(enriched.len(), 1);
    assert_eq!(enriched[0].sub_title.as_deref(), Some("Part 1"));
    assert_eq!(
        enriched[0].episode_nums.iter().map(|e| (e.system.as_deref(), e.value.as_str())).collect::<Vec<_>>(),
        vec![(Some("xmltv_ns"), "1.2.0/1")]
    );
}
