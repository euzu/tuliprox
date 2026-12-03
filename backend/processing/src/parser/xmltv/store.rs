//! Bridges the raw XMLTV/ICS documents and the parse-once EPG store.
//!
//! - [`build_epg_store_candidate`] parses a downloaded document into an unpublished store candidate.
//! - [`TVGuide::process_epg_store`] feeds a published store to the matcher: the compact headers go through the
//!   same channel-acceptance code as a parsed `<channel>` element, and only the accepted channels' programmes
//!   are read back.

use super::{
    xml::{GuideAttribs, TvGuideStream},
    EpgMergeAccumulator, TVGuide,
};
use crate::processor::EpgIdCache;
use shared::{model::EpgChannel, utils::Internable};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::Path,
    sync::Arc,
};
use tuliprox_core::{
    model::{
        IcsEpgSourceConfig, PersistedEpgSource, XmlTag, EPG_ATTRIB_ID, EPG_TAG_CHANNEL, EPG_TAG_DISPLAY_NAME,
        EPG_TAG_ICON, EPG_TAG_LCN, EPG_TAG_PROGRAMME, EPG_TAG_TV,
    },
    utils::compressed_file_reader_async::CompressedFileReaderAsync,
};
use tuliprox_repository::epg_store::{
    EpgStoreBuilder, EpgStoreCandidate, EpgStorePaths, EpgStoreReader, PersistedEpgChannelMeta,
};

/// Tags handed from the async parser to the blocking store writer per message.
const INGEST_TAG_BATCH: usize = 512;
/// Batches buffered between parser and writer; bounds the memory held in flight.
const INGEST_CHANNEL_DEPTH: usize = 8;

/// What kind of document is ingested.
pub enum EpgIngestDocument<'a> {
    Xmltv,
    Ics { channel_id: Arc<str>, channel_title: Option<Arc<str>>, config: &'a IcsEpgSourceConfig },
}

/// Retention window and clock of one ingest.
#[derive(Debug, Clone, Copy)]
pub struct EpgIngestWindow {
    pub now: i64,
    pub past_secs: u64,
    pub future_secs: u64,
}

/// Parses `raw_file` into an unpublished candidate in `paths.dir`.
///
/// The XMLTV parser runs on the async side and streams tag batches over a bounded channel to a blocking task that
/// owns the store builder, so neither side holds the whole guide and no B+Tree I/O runs on an async worker.
pub async fn build_epg_store_candidate(
    raw_file: &Path,
    document: EpgIngestDocument<'_>,
    paths: EpgStorePaths,
    window: EpgIngestWindow,
) -> io::Result<EpgStoreCandidate> {
    match document {
        EpgIngestDocument::Xmltv => build_xmltv_candidate(raw_file, paths, window).await,
        EpgIngestDocument::Ics { channel_id, channel_title, config } => {
            let channel = tuliprox_parser::ics::parse_ics_file_to_channel(raw_file, channel_id, channel_title, config)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
            tokio::task::spawn_blocking(move || build_from_channels(paths, window, vec![channel]))
                .await
                .map_err(io::Error::other)?
        }
    }
}

fn build_from_channels(
    paths: EpgStorePaths,
    window: EpgIngestWindow,
    channels: Vec<EpgChannel>,
) -> io::Result<EpgStoreCandidate> {
    let mut builder = EpgStoreBuilder::new(paths, window.now, window.past_secs, window.future_secs)?;
    for channel in channels {
        let mut header = PersistedEpgChannelMeta::new(Arc::clone(&channel.id));
        header.display_names.extend(channel.title.clone());
        header.icon.clone_from(&channel.icon);
        builder.add_channel(header);
        for programme in channel.programmes {
            builder.add_programme(&channel.id, programme)?;
        }
    }
    builder.finish()
}

async fn build_xmltv_candidate(
    raw_file: &Path,
    paths: EpgStorePaths,
    window: EpgIngestWindow,
) -> io::Result<EpgStoreCandidate> {
    let reader = CompressedFileReaderAsync::new(raw_file).await?;
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Vec<XmlTag>>(INGEST_CHANNEL_DEPTH);

    let writer = tokio::task::spawn_blocking(move || {
        let attribs = GuideAttribs::new();
        let mut builder = EpgStoreBuilder::new(paths, window.now, window.past_secs, window.future_secs)?;
        while let Some(batch) = receiver.blocking_recv() {
            for tag in batch {
                ingest_tag(&mut builder, &attribs, &tag)?;
            }
        }
        builder.finish()
    });

    let mut stream = TvGuideStream::new(reader);
    let mut batch = Vec::with_capacity(INGEST_TAG_BATCH);
    let mut writer_gone = false;
    while stream.next_tags(&mut batch).await {
        if batch.len() >= INGEST_TAG_BATCH
            && sender.send(std::mem::replace(&mut batch, Vec::with_capacity(INGEST_TAG_BATCH))).await.is_err()
        {
            writer_gone = true;
            break;
        }
    }
    if !writer_gone && !batch.is_empty() {
        let _ = sender.send(batch).await;
    }
    drop(sender);
    writer.await.map_err(io::Error::other)?
}

fn ingest_tag(builder: &mut EpgStoreBuilder, attribs: &GuideAttribs, tag: &XmlTag) -> io::Result<()> {
    match tag.name.as_ref() {
        EPG_TAG_CHANNEL => {
            if let Some(header) = channel_header(tag, attribs) {
                builder.add_channel(header);
            }
            Ok(())
        }
        EPG_TAG_PROGRAMME => {
            let Some(channel_id) = tag.get_attribute_value(&attribs.channel).cloned() else { return Ok(()) };
            match TVGuide::extract_programme(tag, &channel_id, &attribs.start, &attribs.stop, &attribs.catchup_id) {
                Some(programme) => builder.add_programme(&channel_id, programme),
                None => Ok(()),
            }
        }
        EPG_TAG_TV => {
            let attributes: BTreeMap<String, String> =
                tag.attributes.iter().flatten().map(|(key, value)| (key.to_string(), value.to_string())).collect();
            builder.set_tv_attributes(attributes);
            Ok(())
        }
        _ => Ok(()),
    }
}

fn channel_header(tag: &XmlTag, attribs: &GuideAttribs) -> Option<PersistedEpgChannelMeta> {
    let id = tag.get_attribute_value(&attribs.id).filter(|id| !id.is_empty())?;
    let mut header = PersistedEpgChannelMeta::new(Arc::clone(id));
    let src = "src".intern();
    for child in tag.children.iter().flatten() {
        match child.name.as_ref() {
            EPG_TAG_DISPLAY_NAME => {
                if let Some(name) = child.value.as_ref().filter(|name| !name.is_empty()) {
                    if !header.display_names.contains(name) {
                        header.display_names.push(Arc::clone(name));
                    }
                }
            }
            EPG_TAG_LCN if header.lcn.is_none() => {
                header.lcn = child.value.clone().filter(|lcn| !lcn.is_empty());
            }
            EPG_TAG_ICON if header.icon.is_none() => {
                header.icon = child.get_attribute_value(&src).filter(|src| !src.is_empty()).cloned();
            }
            _ => {}
        }
    }
    Some(header)
}

/// Rebuilds the `<channel>` element a stored header was taken from, as the matcher expects it.
fn header_to_channel_tag(header: &PersistedEpgChannelMeta) -> XmlTag {
    let mut attributes = HashMap::with_capacity(1);
    attributes.insert(EPG_ATTRIB_ID.intern(), Arc::clone(&header.id));
    let mut tag = XmlTag::new(EPG_TAG_CHANNEL.intern(), Some(attributes));
    let mut children = Vec::with_capacity(header.display_names.len() + 2);
    for name in &header.display_names {
        let mut child = XmlTag::new(EPG_TAG_DISPLAY_NAME.intern(), None);
        child.value = Some(Arc::clone(name));
        children.push(Arc::new(child));
    }
    if let Some(lcn) = header.lcn.as_ref() {
        let mut child = XmlTag::new(EPG_TAG_LCN.intern(), None);
        child.value = Some(Arc::clone(lcn));
        children.push(Arc::new(child));
    }
    if let Some(icon) = header.icon.as_ref() {
        let mut attributes = HashMap::with_capacity(1);
        attributes.insert("src".intern(), Arc::clone(icon));
        children.push(Arc::new(XmlTag::new(EPG_TAG_ICON.intern(), Some(attributes))));
    }
    if !children.is_empty() {
        tag.children = Some(children);
    }
    tag
}

impl TVGuide {
    /// Matches a published store: every header is offered to the matcher like a parsed `<channel>`, then only the
    /// accepted channels are read from `channels.db`, with the source's read-time shift applied.
    ///
    /// Source-level plugin hooks need the document as a tag stream and use [`Self::process_epg_file`] instead.
    pub(super) async fn process_epg_store(
        id_cache: &mut EpgIdCache,
        epg_source: &PersistedEpgSource,
        store_dir: &Path,
        source_order: usize,
        accumulator: &mut EpgMergeAccumulator,
    ) -> bool {
        let paths = EpgStorePaths::new(store_dir);
        let Some(reader) = EpgStoreReader::open(paths) else {
            log::warn!("EPG store {} is not published; skipping source", store_dir.display());
            return false;
        };
        let loaded = tokio::task::spawn_blocking(move || {
            let headers = reader.headers()?;
            let meta = reader.meta();
            Ok::<_, io::Error>((reader, headers, meta))
        })
        .await;
        let (reader, headers, meta) = match loaded {
            Ok(Ok(loaded)) => loaded,
            Ok(Err(err)) => {
                log::warn!("Failed to read EPG store {}: {err}", store_dir.display());
                return false;
            }
            Err(err) => {
                log::warn!("Failed to read EPG store {}: {err}", store_dir.display());
                return false;
            }
        };

        if let Some(attributes) = meta.tv_attributes.filter(|attributes| !attributes.is_empty()) {
            let attributes = attributes.into_iter().map(|(key, value)| (key.intern(), value.intern())).collect();
            accumulator.set_attributes_if_preferred(epg_source.priority, source_order, Some(attributes));
        }

        let attribs = GuideAttribs::new();
        let mut source_processed: HashSet<Arc<str>> = HashSet::with_capacity(headers.len().min(5000));
        let mut accepted: Vec<Arc<str>> = Vec::new();
        for header in &headers {
            let mut tag = header_to_channel_tag(header);
            if Self::accept_channel(
                id_cache,
                accumulator,
                epg_source,
                source_order,
                &mut source_processed,
                &attribs,
                &mut tag,
            ) {
                accepted.push(Arc::clone(&header.id));
            }
        }
        if accepted.is_empty() {
            return false;
        }

        let time_shift = epg_source.time_shift_minutes;
        let channels = match tokio::task::spawn_blocking(move || reader.channels(&accepted, time_shift)).await {
            Ok(Ok(channels)) => channels,
            Ok(Err(err)) => {
                log::warn!("Failed to read programmes from EPG store {}: {err}", store_dir.display());
                return false;
            }
            Err(err) => {
                log::warn!("Failed to read programmes from EPG store {}: {err}", store_dir.display());
                return false;
            }
        };
        for channel in channels {
            for programme in channel.programmes {
                accumulator.push_programme(epg_source.priority, source_order, programme);
            }
        }
        true
    }
}
