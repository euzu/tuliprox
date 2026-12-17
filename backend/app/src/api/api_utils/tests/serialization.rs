use super::{
    coalesce_byte_stream, object_array_section, object_header_field, stream_json_array_stream,
    stream_json_or_bin_object_response,
};
use bytes::Bytes;
use futures::{stream, StreamExt};
use http_body_util::BodyExt;

#[tokio::test]
async fn streamed_json_array_coalesces_small_entries() {
    let response = stream_json_array_stream(stream::iter(0..4_096u32));
    let mut body = response.into_body();
    let mut frames = 0usize;
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return;
        };
        if let Ok(data) = frame.into_data() {
            frames += 1;
            bytes.extend_from_slice(&data);
        }
    }
    assert!(frames <= 2, "small JSON entries should be coalesced, got {frames} frames");
    let decoded = serde_json::from_slice::<Vec<u32>>(&bytes);
    assert!(decoded.is_ok_and(|values| values.len() == 4_096));
}

#[tokio::test]
async fn coalesced_stream_remains_finished_when_polled_again() {
    let stream = coalesce_byte_stream(stream::empty::<Result<Bytes, ()>>());
    futures::pin_mut!(stream);

    assert!(stream.next().await.is_none());
    assert!(stream.next().await.is_none());
}

async fn read_body(response: axum::response::Response) -> Vec<u8> {
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return bytes;
        };
        if let Ok(data) = frame.into_data() {
            bytes.extend_from_slice(&data);
        }
    }
    bytes
}

#[tokio::test]
async fn streamed_object_answers_the_same_as_json_and_cbor_without_a_content_length() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Page {
        total: usize,
        items: Vec<u32>,
        done: bool,
    }
    let build = |accept: Option<&str>| {
        stream_json_or_bin_object_response(
            accept,
            vec![object_header_field("total", &4_096usize)],
            vec![object_array_section("items", 0..4_096u32)],
            vec![object_header_field("done", &true)],
        )
    };

    let response = build(None);
    assert!(response.headers().get("content-length").is_none(), "the object answer streams");
    assert_eq!(
        response.headers().get("content-type").expect("content type").to_str().expect("content type text"),
        "application/json"
    );
    let decoded: Page = serde_json::from_slice(&read_body(response).await).expect("json object parses");
    assert_eq!(decoded.total, 4_096);
    assert_eq!(decoded.items.len(), 4_096);
    assert_eq!(decoded.items.iter().sum::<u32>(), 8_386_560);
    assert!(decoded.done);

    let response = build(Some("application/cbor"));
    assert!(response.headers().get("content-length").is_none(), "the CBOR object answer streams too");
    assert_eq!(
        response.headers().get("content-type").expect("content type").to_str().expect("content type text"),
        "application/cbor"
    );
    let cbor_decoded: Page = shared::utils::bin_deserialize(&read_body(response).await).expect("cbor object parses");
    assert_eq!(cbor_decoded, decoded, "CBOR and JSON carry the same object");

    let response =
        stream_json_or_bin_object_response(None, vec![object_header_field("total", &0usize)], Vec::new(), Vec::new());
    assert_eq!(String::from_utf8(read_body(response).await).expect("utf8"), "{\"total\":0}");
}
