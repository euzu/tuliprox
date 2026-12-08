// These serde helper modules deliberately re-use the parent module's imports.
// Clippy's expansion of this glob names private sibling modules and does not
// compile, so the glob is kept.
use super::pool::INTERNER;
#[allow(clippy::wildcard_imports)]
use super::*;
use std::sync::{Mutex, MutexGuard};

static POOL_TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_pool_test() -> MutexGuard<'static, ()> {
    POOL_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, serde::Deserialize)]
struct ArcStrHolder {
    #[serde(default, with = "arc_str_serde")]
    value: Arc<str>,
}

#[derive(Debug, serde::Deserialize)]
struct OptArcStrHolder {
    #[serde(default, with = "arc_str_option_serde")]
    value: Option<Arc<str>>,
}

#[test]
fn arc_str_serde_preserves_yaml_infinity_literal_as_string() {
    let _guard = lock_pool_test();
    let parsed: ArcStrHolder = serde_saphyr::from_str("value: infinity\n").unwrap();
    assert_eq!(parsed.value.as_ref(), "infinity");
}

#[test]
fn arc_str_serde_preserves_yaml_numeric_like_word_as_string() {
    let _guard = lock_pool_test();
    let parsed: ArcStrHolder = serde_saphyr::from_str("value: 01abc\n").unwrap();
    assert_eq!(parsed.value.as_ref(), "01abc");
}

#[test]
fn arc_str_serde_accepts_json_integer() {
    let _guard = lock_pool_test();
    let parsed: ArcStrHolder = serde_json::from_str(r#"{"value":1285728}"#).unwrap();
    assert_eq!(parsed.value.as_ref(), "1285728");
}

#[test]
fn arc_str_option_serde_accepts_json_integer() {
    let _guard = lock_pool_test();
    let parsed: OptArcStrHolder = serde_json::from_str(r#"{"value":8169}"#).unwrap();
    assert_eq!(parsed.value.as_deref(), Some("8169"));
}

#[test]
fn arc_str_option_serde_accepts_json_string() {
    let _guard = lock_pool_test();
    let parsed: OptArcStrHolder = serde_json::from_str(r#"{"value":"8169"}"#).unwrap();
    assert_eq!(parsed.value.as_deref(), Some("8169"));
}

#[test]
fn arc_str_option_serde_maps_empty_string_to_none() {
    let _guard = lock_pool_test();
    let parsed: OptArcStrHolder = serde_json::from_str(r#"{"value":""}"#).unwrap();
    assert_eq!(parsed.value, None);
}

#[test]
fn arc_str_serde_normalizes_json_scientific_notation_numbers() {
    let _guard = lock_pool_test();
    let parsed: ArcStrHolder = serde_json::from_str(r#"{"value":1e2}"#).unwrap();
    assert_eq!(parsed.value.as_ref(), "100");
}

#[test]
fn arc_str_serde_normalizes_yaml_special_float_scalars() {
    let _guard = lock_pool_test();
    let opts = serde_saphyr::options! {
        non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::PassThrough,
    };
    let parsed_inf: ArcStrHolder = serde_saphyr::from_str_with_options("value: .inf\n", opts.clone()).unwrap();
    let parsed_neg_inf: ArcStrHolder = serde_saphyr::from_str_with_options("value: -.inf\n", opts.clone()).unwrap();
    let parsed_nan: ArcStrHolder = serde_saphyr::from_str_with_options("value: .nan\n", opts).unwrap();

    assert_eq!(parsed_inf.value.as_ref(), "infinity");
    assert_eq!(parsed_neg_inf.value.as_ref(), "-infinity");
    assert_eq!(parsed_nan.value.as_ref(), "nan");
}

#[test]
fn arc_str_option_serde_normalizes_yaml_special_float_scalars() {
    let _guard = lock_pool_test();
    let opts = serde_saphyr::options! {
        non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::PassThrough,
    };
    let parsed_inf: OptArcStrHolder = serde_saphyr::from_str_with_options("value: .inf\n", opts.clone()).unwrap();
    let parsed_neg_inf: OptArcStrHolder = serde_saphyr::from_str_with_options("value: -.inf\n", opts.clone()).unwrap();
    let parsed_nan: OptArcStrHolder = serde_saphyr::from_str_with_options("value: .nan\n", opts).unwrap();

    assert_eq!(parsed_inf.value.as_deref(), Some("infinity"));
    assert_eq!(parsed_neg_inf.value.as_deref(), Some("-infinity"));
    assert_eq!(parsed_nan.value.as_deref(), Some("nan"));
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct NullishArcStrHolder {
    #[serde(default, with = "arc_str_null_is_none_serde")]
    value: Arc<str>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct NullishOptArcStrHolder {
    #[serde(default, with = "arc_str_null_is_none_option_serde")]
    value: Option<Arc<str>>,
}

#[test]
fn null_is_none_arc_str_treats_literal_null_string_as_empty() {
    let parsed: NullishArcStrHolder = serde_json::from_str(r#"{"value":"null"}"#).unwrap();
    assert!(parsed.value.is_empty());
}

#[test]
fn null_is_none_arc_str_treats_yaml_null_scalar_as_empty() {
    let parsed: NullishArcStrHolder = serde_saphyr::from_str("value: null\n").unwrap();
    assert!(parsed.value.is_empty());
    let parsed_tilde: NullishArcStrHolder = serde_saphyr::from_str("value: ~\n").unwrap();
    assert!(parsed_tilde.value.is_empty());
}

#[test]
fn null_is_none_arc_str_treats_json_null_as_empty() {
    let parsed: NullishArcStrHolder = serde_json::from_str(r#"{"value":null}"#).unwrap();
    assert!(parsed.value.is_empty());
}

#[test]
fn null_is_none_arc_str_preserves_real_extensions() {
    let _guard = lock_pool_test();
    for ext in ["mkv", "mp4", "ts", "avi"] {
        let json = format!(r#"{{"value":"{ext}"}}"#);
        let parsed: NullishArcStrHolder = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.value.as_ref(), ext, "extension {ext} must survive");
    }
}

#[test]
fn null_is_none_option_treats_literal_null_string_as_none() {
    let parsed: NullishOptArcStrHolder = serde_json::from_str(r#"{"value":"null"}"#).unwrap();
    assert_eq!(parsed.value, None);
}

#[test]
fn null_is_none_option_treats_json_null_as_none() {
    let parsed: NullishOptArcStrHolder = serde_json::from_str(r#"{"value":null}"#).unwrap();
    assert_eq!(parsed.value, None);
}

#[test]
fn null_is_none_option_treats_empty_string_as_none() {
    let parsed: NullishOptArcStrHolder = serde_json::from_str(r#"{"value":""}"#).unwrap();
    assert_eq!(parsed.value, None);
}

#[test]
fn null_is_none_option_preserves_real_extensions() {
    let _guard = lock_pool_test();
    for ext in ["mkv", "mp4", "ts"] {
        let json = format!(r#"{{"value":"{ext}"}}"#);
        let parsed: NullishOptArcStrHolder = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.value.as_deref(), Some(ext), "extension {ext} must survive");
    }
}

#[test]
fn null_is_none_option_serializes_none_and_literal_null_as_json_null() {
    let none_value: NullishOptArcStrHolder = NullishOptArcStrHolder { value: None };
    assert_eq!(serde_json::to_string(&none_value).unwrap(), r#"{"value":null}"#);

    let literal_null: NullishOptArcStrHolder = NullishOptArcStrHolder { value: Some("null".into()) };
    assert_eq!(serde_json::to_string(&literal_null).unwrap(), r#"{"value":null}"#);

    let empty: NullishOptArcStrHolder = NullishOptArcStrHolder { value: Some("".into()) };
    assert_eq!(serde_json::to_string(&empty).unwrap(), r#"{"value":null}"#);
}

#[test]
fn null_is_none_arc_str_roundtrips_real_extensions_byte_for_byte() {
    let _guard = lock_pool_test();
    let holder = NullishArcStrHolder { value: "mkv".into() };
    let json = serde_json::to_string(&holder).unwrap();
    assert_eq!(json, r#"{"value":"mkv"}"#);
    let back: NullishArcStrHolder = serde_json::from_str(&json).unwrap();
    assert_eq!(back.value.as_ref(), "mkv");
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct UniqueArcStrHolder {
    #[serde(default, with = "arc_str_unique_serde")]
    value: Arc<str>,
}

#[derive(Debug, serde::Deserialize)]
struct UniqueDefaultOnNullHolder {
    #[serde(default, deserialize_with = "arc_str_unique_default_on_null")]
    value: Arc<str>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct UniqueOptArcStrHolder {
    #[serde(default, with = "arc_str_unique_option_serde")]
    value: Option<Arc<str>>,
}

#[test]
fn arc_str_unique_serde_matches_interning_variant_roundtrip() {
    let _guard = lock_pool_test();
    let json_cases = [
        r#"{"value":"unique-roundtrip-str-1"}"#,
        r#"{"value":1285728}"#,
        r#"{"value":-42}"#,
        r#"{"value":1e2}"#,
        r#"{"value":true}"#,
        r#"{"value":null}"#,
        r#"{"value":""}"#,
        r"{}",
    ];
    for json in json_cases {
        let interned: ArcStrHolder = serde_json::from_str(json).unwrap();
        let unique: UniqueArcStrHolder = serde_json::from_str(json).unwrap();
        let unique_default: UniqueDefaultOnNullHolder = serde_json::from_str(json).unwrap();
        assert_eq!(unique.value.as_ref(), interned.value.as_ref(), "json case {json}");
        assert_eq!(unique_default.value.as_ref(), interned.value.as_ref(), "json case {json}");

        let serialized = serde_json::to_string(&unique).unwrap();
        let back: UniqueArcStrHolder = serde_json::from_str(&serialized).unwrap();
        assert_eq!(back.value.as_ref(), unique.value.as_ref());
    }

    let opts = serde_saphyr::options! {
        non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::PassThrough,
    };
    for yaml in
        ["value: infinity\n", "value: 01abc\n", "value: .inf\n", "value: -.inf\n", "value: .nan\n", "value: ~\n"]
    {
        let interned: ArcStrHolder = serde_saphyr::from_str_with_options(yaml, opts.clone()).unwrap();
        let unique: UniqueArcStrHolder = serde_saphyr::from_str_with_options(yaml, opts.clone()).unwrap();
        assert_eq!(unique.value.as_ref(), interned.value.as_ref(), "yaml case {yaml}");
    }

    let marker = "unique-serde-no-pool-marker-8f31c";
    let json = format!(r#"{{"value":"{marker}"}}"#);
    let a: UniqueArcStrHolder = serde_json::from_str(&json).unwrap();
    let b: UniqueArcStrHolder = serde_json::from_str(&json).unwrap();
    assert_eq!(a.value.as_ref(), marker);
    assert!(!Arc::ptr_eq(&a.value, &b.value));
    assert!(!INTERNER.read().unwrap().contains(marker));
}

#[test]
fn arc_str_unique_option_serde_matches_interning_variant_roundtrip() {
    let _guard = lock_pool_test();
    let json_cases = [
        r#"{"value":"unique-opt-roundtrip-1"}"#,
        r#"{"value":8169}"#,
        r#"{"value":-99}"#,
        r#"{"value":1e2}"#,
        r#"{"value":false}"#,
        r#"{"value":null}"#,
        r#"{"value":""}"#,
        r#"{"value":[]}"#,
        r#"{"value":{}}"#,
        r"{}",
    ];
    for json in json_cases {
        let interned: OptArcStrHolder = serde_json::from_str(json).unwrap();
        let unique: UniqueOptArcStrHolder = serde_json::from_str(json).unwrap();
        assert_eq!(unique.value, interned.value, "json case {json}");

        let serialized = serde_json::to_string(&unique).unwrap();
        let back: UniqueOptArcStrHolder = serde_json::from_str(&serialized).unwrap();
        assert_eq!(back.value, unique.value);
    }

    let opts = serde_saphyr::options! {
        non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::PassThrough,
    };
    for yaml in ["value: .inf\n", "value: -.inf\n", "value: .nan\n", "value: ~\n"] {
        let interned: OptArcStrHolder = serde_saphyr::from_str_with_options(yaml, opts.clone()).unwrap();
        let unique: UniqueOptArcStrHolder = serde_saphyr::from_str_with_options(yaml, opts.clone()).unwrap();
        assert_eq!(unique.value, interned.value, "yaml case {yaml}");
    }

    let marker = "unique-opt-no-pool-marker-4a9b2";
    let json = format!(r#"{{"value":"{marker}"}}"#);
    let parsed: UniqueOptArcStrHolder = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.value.as_deref(), Some(marker));
    assert!(!INTERNER.read().unwrap().contains(marker));
}

#[test]
fn deserializing_playlist_header_unique_fields_does_not_grow_pool() {
    use crate::model::{
        LiveStreamProperties, M3uPlaylistItem, PlaylistItemHeader, SeriesStreamProperties, VideoStreamProperties,
        XtreamPlaylistItem,
    };
    let _guard = lock_pool_test();

    // Pre-intern shared fields and keep references alive so deserializing them does not grow the pool.
    let shared_vals = [
        "unique-test-shared-group".intern(),
        "unique-test-shared-input".intern(),
        "unique-test-shared-parent".intern(),
        "unique-test-shared-audio".intern(),
        "unique-test-shared-ts".intern(),
        "unique-test-shared-rec".intern(),
        "unique-test-shared-logo-small".intern(),
        "unique-test-shared-epg".intern(),
    ];

    let header_json = serde_json::json!({
        "id": "unique-hdr-id-77101",
        "name": "unique-hdr-name-77101",
        "logo": "http://example.invalid/unique-hdr-logo-77101.png",
        "logo_small": shared_vals[6].as_ref(),
        "group": shared_vals[0].as_ref(),
        "title": "unique-hdr-title-77101",
        "parent_code": shared_vals[2].as_ref(),
        "audio_track": shared_vals[3].as_ref(),
        "time_shift": shared_vals[4].as_ref(),
        "rec": shared_vals[5].as_ref(),
        "url": "http://example.invalid/unique-hdr-url-77101.ts",
        "epg_channel_id": shared_vals[7].as_ref(),
        "input_name": shared_vals[1].as_ref(),
        "virtual_id": 1,
        "chno": 1,
        "xtream_cluster": "Live",
        "input_stream_id": "unique-hdr-input-id-77101",
        "input_url": "http://example.invalid/unique-hdr-input-url-77101.ts"
    })
    .to_string();

    let pool_before = interner_len();
    let header: PlaylistItemHeader = serde_json::from_str(&header_json).unwrap();
    let pool_after = interner_len();
    assert_eq!(pool_before, pool_after);
    assert_eq!(header.id.as_ref(), "unique-hdr-id-77101");

    let m3u_json = serde_json::json!({
        "virtual_id": 2,
        "provider_id": "unique-m3u-id-77102",
        "name": "unique-m3u-name-77102",
        "chno": 2,
        "logo": "http://example.invalid/unique-m3u-logo-77102.png",
        "logo_small": shared_vals[6].as_ref(),
        "group": shared_vals[0].as_ref(),
        "title": "unique-m3u-title-77102",
        "parent_code": shared_vals[2].as_ref(),
        "audio_track": shared_vals[3].as_ref(),
        "time_shift": shared_vals[4].as_ref(),
        "rec": shared_vals[5].as_ref(),
        "url": "http://example.invalid/unique-m3u-url-77102.ts",
        "epg_channel_id": shared_vals[7].as_ref(),
        "input_name": shared_vals[1].as_ref(),
        "item_type": "Live",
        "input_stream_id": "unique-m3u-input-id-77102",
        "input_url": "http://example.invalid/unique-m3u-input-url-77102.ts"
    })
    .to_string();
    let _m3u: M3uPlaylistItem = serde_json::from_str(&m3u_json).unwrap();

    let xtream_json = serde_json::json!({
        "virtual_id": 3,
        "provider_id": 77103,
        "name": "unique-xtr-name-77103",
        "logo": "http://example.invalid/unique-xtr-logo-77103.png",
        "logo_small": shared_vals[6].as_ref(),
        "group": shared_vals[0].as_ref(),
        "title": "unique-xtr-title-77103",
        "parent_code": shared_vals[2].as_ref(),
        "rec": shared_vals[5].as_ref(),
        "url": "http://example.invalid/unique-xtr-url-77103.ts",
        "epg_channel_id": shared_vals[7].as_ref(),
        "xtream_cluster": "Live",
        "item_type": "Live",
        "category_id": 1,
        "input_name": shared_vals[1].as_ref(),
        "channel_no": 3,
        "input_stream_id": "unique-xtr-input-id-77103",
        "input_url": "http://example.invalid/unique-xtr-input-url-77103.ts"
    })
    .to_string();
    let _xtream: XtreamPlaylistItem = serde_json::from_str(&xtream_json).unwrap();

    let _live_props: LiveStreamProperties = serde_json::from_str(
        r#"{"name":"unique-live-prop-name-77104","stream_icon":"http://example.invalid/unique-live-icon-77104.png","direct_source":"http://example.invalid/unique-live-ds-77104.ts"}"#,
    )
    .unwrap();
    let _video_props: VideoStreamProperties = serde_json::from_str(
        r#"{"name":"unique-vod-prop-name-77105","stream_icon":"http://example.invalid/unique-vod-icon-77105.png","direct_source":"http://example.invalid/unique-vod-ds-77105.mp4"}"#,
    )
    .unwrap();
    let _series_props: SeriesStreamProperties =
        serde_json::from_str(r#"{"name":"unique-series-prop-name-77106"}"#).unwrap();

    let pool = INTERNER.read().unwrap();
    for unique_str in [
        "unique-hdr-id-77101",
        "unique-hdr-name-77101",
        "unique-hdr-title-77101",
        "http://example.invalid/unique-hdr-logo-77101.png",
        "http://example.invalid/unique-hdr-url-77101.ts",
        "unique-hdr-input-id-77101",
        "http://example.invalid/unique-hdr-input-url-77101.ts",
        "unique-m3u-id-77102",
        "unique-m3u-name-77102",
        "unique-m3u-title-77102",
        "http://example.invalid/unique-m3u-logo-77102.png",
        "http://example.invalid/unique-m3u-url-77102.ts",
        "unique-xtr-name-77103",
        "unique-xtr-title-77103",
        "http://example.invalid/unique-xtr-logo-77103.png",
        "http://example.invalid/unique-xtr-url-77103.ts",
        "unique-live-prop-name-77104",
        "http://example.invalid/unique-live-icon-77104.png",
        "http://example.invalid/unique-live-ds-77104.ts",
        "unique-vod-prop-name-77105",
        "http://example.invalid/unique-vod-icon-77105.png",
        "http://example.invalid/unique-vod-ds-77105.mp4",
        "unique-series-prop-name-77106",
    ] {
        assert!(!pool.contains(unique_str), "unique field {unique_str} must not be interned");
    }
    drop(shared_vals);
}

#[test]
fn empty_string_fast_path_returns_pointer_equal_arcs_without_pool_entry() {
    let _guard = lock_pool_test();
    let pool_before = interner_len();
    let empty_lit = "".intern();
    let empty_owned = String::new().intern();
    let empty_ref = (&String::new()).intern();
    let empty_cow_borrowed = (&std::borrow::Cow::Borrowed("")).intern();
    let empty_cow_owned = (&std::borrow::Cow::<str>::Owned(String::new())).intern();
    let pool_after = interner_len();

    assert_eq!(pool_before, pool_after);
    assert!(Arc::ptr_eq(&empty_lit, &empty_owned));
    assert!(Arc::ptr_eq(&empty_lit, &empty_ref));
    assert!(Arc::ptr_eq(&empty_lit, &empty_cow_borrowed));
    assert!(Arc::ptr_eq(&empty_lit, &empty_cow_owned));
    assert!(!INTERNER.read().unwrap().contains(""));
}
