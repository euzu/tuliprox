use crate::{
    model::{xmltv::XmlTagIcon::Undefined, AppConfig, IcsEpgSourceConfig, InputSource},
    utils::{async_file_reader, parse_xmltv_time, request::get_remote_content_as_stream},
};
use chrono::{Datelike, TimeZone, Utc};
use futures::TryFutureExt;
use quick_xml::{escape::resolve_xml_entity, events::Event};
use shared::{
    concat_string,
    error::TuliproxError,
    model::{EpgCategory, EpgChannel, EpgEpisodeNum, EpgProgramme, InputFetchMethod},
    utils::{sanitize_sensitive_info, Internable},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::io::AsyncRead;
use url::Url;

pub const EPG_TAG_TV: &str = "tv";
pub const EPG_TAG_PROGRAMME: &str = "programme";
pub const EPG_TAG_CHANNEL: &str = "channel";
pub const EPG_ATTRIB_ID: &str = "id";
pub const EPG_ATTRIB_CHANNEL: &str = "channel";
pub const EPG_TAG_DISPLAY_NAME: &str = "display-name";
/// XMLTV `<lcn>`, the logical channel number of a `<channel>`.
///
/// The only field of a guide channel that identifies a tuner channel by number
/// rather than by name, which is what sub-channels (5.1, 5.2, 5.3) need.
pub const EPG_TAG_LCN: &str = "lcn";
pub const EPG_TAG_ICON: &str = "icon";
pub const EPG_TAG_TITLE: &str = "title";
pub const EPG_TAG_SUB_TITLE: &str = "sub-title";
pub const EPG_TAG_DESC: &str = "desc";
pub const EPG_TAG_CATEGORY: &str = "category";
pub const EPG_TAG_EPISODE_NUM: &str = "episode-num";
pub const EPG_TAG_LIVE: &str = "live";
pub const EPG_TAG_NEW: &str = "new";
/// XMLTV `<previously-shown>` flag. Required for the tri-state
/// `AiringStatus` (`Unknown` / `New` / `Repeat`) used by
/// new-episode rules. Never infer `Repeat` only from old
/// `is_new == false`.
pub const EPG_TAG_PREVIOUSLY_SHOWN: &str = "previously-shown";
pub const EPG_ATTRIB_START: &str = "start";
pub const EPG_ATTRIB_STOP: &str = "stop";
pub const EPG_ATTRIB_CATCHUP_ID: &str = "catchup-id";
pub const EPG_ATTRIB_SRC: &str = "src";
pub const EPG_ATTRIB_LANG: &str = "lang";
pub const EPG_ATTRIB_SYSTEM: &str = "system";

// https://github.com/XMLTV/xmltv/blob/master/xmltv.dtd

#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub enum XmlTagIcon {
    #[default]
    Undefined,
    Src(Arc<str>),
    Exists,
}

#[derive(Debug, Clone)]
pub struct XmlTag {
    pub name: Arc<str>,
    pub value: Option<Arc<str>>,
    pub attributes: Option<HashMap<Arc<str>, Arc<str>>>,
    pub children: Option<Vec<Arc<XmlTag>>>,
    pub icon: XmlTagIcon,
    pub normalized_epg_ids: Option<Vec<Arc<str>>>,
}

impl XmlTag {
    pub fn new(name: Arc<str>, attribs: Option<HashMap<Arc<str>, Arc<str>>>) -> Self {
        Self { name, value: None, attributes: attribs, children: None, icon: Undefined, normalized_epg_ids: None }
    }

    pub fn get_attribute_value(&self, attr_name: &Arc<str>) -> Option<&Arc<str>> {
        self.attributes.as_ref().and_then(|attr| attr.get(attr_name))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Epg {
    pub priority: i16,
    pub logo_override: bool,
    pub attributes: Option<HashMap<Arc<str>, Arc<str>>>,
    pub children: Vec<Arc<EpgChannel>>,
    pub channel_sources: Option<Vec<u16>>,
    pub input_name: Option<Arc<str>>,
}

impl Epg {
    pub fn retain_children<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&Arc<EpgChannel>) -> bool,
    {
        if let Some(sources) = self.channel_sources.take() {
            let mut src_iter = sources.into_iter();
            let mut kept_sources = Vec::with_capacity(self.children.len());
            self.children.retain(|channel| {
                let keep = predicate(channel);
                if let Some(src) = src_iter.next() {
                    if keep {
                        kept_sources.push(src);
                    }
                }
                keep
            });
            self.channel_sources = Some(kept_sources);
        } else {
            self.children.retain(predicate);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum PersistedEpgSourceKind {
    #[default]
    Xmltv,
    Ics {
        channel_id: Arc<str>,
        channel_title: Option<Arc<str>>,
        match_names: Vec<Arc<str>>,
        config: Box<IcsEpgSourceConfig>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct PersistedEpgSource {
    /// The raw document (the last known good one when the source has a store).
    pub file_path: PathBuf,
    pub priority: i16,
    pub logo_override: bool,
    pub kind: PersistedEpgSourceKind,
    pub source_idx: usize,
    /// The parse-once store built from `file_path`, when published.
    pub store_dir: Option<PathBuf>,
    /// Added to programme start/stop when the source is read.
    pub time_shift_minutes: i32,
}

fn filter_channels_and_programmes(channels: &mut Vec<EpgChannel>, programmes: &mut Vec<EpgProgramme>) {
    let mut prog_map: HashMap<Arc<str>, Vec<EpgProgramme>> = HashMap::new();
    for prog in programmes.drain(..) {
        prog_map.entry(prog.get_transient_channel_id().clone()).or_default().push(prog);
    }

    for channel in channels.iter_mut() {
        if let Some(mut progs) = prog_map.remove(&channel.id) {
            progs.sort_by_key(|p| p.start);
            channel.programmes = progs;
        }
    }

    channels.retain(|c| !c.programmes.is_empty());
}

pub async fn parse_xmltv_for_web_ui_from_file(path: &Path) -> Result<Vec<EpgChannel>, TuliproxError> {
    let file = tokio::fs::File::open(path).map_err(|err| TuliproxError::Io(err.to_string())).await?;
    parse_xmltv_for_web_ui(file).await
}

pub async fn parse_xmltv_for_web_ui_from_url(
    app_config: &Arc<AppConfig>,
    http_client: &reqwest::Client,
    url: &str,
) -> Result<Vec<EpgChannel>, TuliproxError> {
    if let Ok(request_url) = Url::parse(url) {
        let client = http_client;
        let input_source: InputSource = InputSource {
            name: "xmltv".intern(),
            url: request_url.to_string(),
            provider: None,
            username: None,
            password: None,
            method: InputFetchMethod::GET,
            headers: HashMap::default(),
        };

        match get_remote_content_as_stream(app_config, client, &input_source, None, &request_url).await {
            Ok((stream, _url)) => parse_xmltv_for_web_ui(stream).await,
            Err(err) => {
                Err(TuliproxError::Download(format!("Failed to download: {} {err}", sanitize_sensitive_info(url))))
            }
        }
    } else {
        Err(TuliproxError::UrlParse(format!("Invalid url: {}", sanitize_sensitive_info(url))))
    }
}

fn concat_text(t1: Option<&Arc<str>>, t2: &str) -> Arc<str> {
    match t1 {
        None => t2.intern(),
        Some(s) if s.ends_with('\\') => {
            let mut t = s.to_string();
            t.pop();
            concat_string!(&t, "&apos;", t2).intern()
        }
        Some(s) => concat_string!(s, t2).intern(),
    }
}

pub fn get_attr_value(attr: &quick_xml::events::attributes::Attribute) -> Option<Arc<str>> {
    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok().map(|v| v.intern())
}

// This function filters a timeslot starting from yesterday.
#[derive(Clone, Copy, PartialEq)]
enum TextTag {
    DisplayName,
    Title,
    SubTitle,
    Desc,
    Category,
    EpisodeNum,
    Other,
}

#[allow(clippy::too_many_lines)]
fn handle_tag_start(
    e: &quick_xml::events::BytesStart,
    current_tag: &mut TextTag,
    current_category_lang: &mut Option<Arc<str>>,
    current_episode_system: &mut Option<Arc<str>>,
    current_channel: &mut Option<EpgChannel>,
    current_programme: &mut Option<EpgProgramme>,
    threshold_ts: i64,
) {
    let name = e.name();
    let tag = name.as_ref();
    *current_tag = match tag {
        EPG_TAG_DISPLAY_NAME => TextTag::DisplayName,
        EPG_TAG_TITLE => TextTag::Title,
        EPG_TAG_SUB_TITLE => TextTag::SubTitle,
        EPG_TAG_DESC => TextTag::Desc,
        EPG_TAG_CATEGORY => TextTag::Category,
        EPG_TAG_EPISODE_NUM => TextTag::EpisodeNum,
        _ => TextTag::Other,
    };
    *current_category_lang = None;
    *current_episode_system = None;

    match tag {
        EPG_TAG_CHANNEL => {
            let mut id = None;
            for attr in e.attributes().flatten() {
                if attr.key.as_ref() == EPG_ATTRIB_ID {
                    if let Some(value) = get_attr_value(&attr) {
                        id = Some(value);
                        break;
                    }
                }
            }
            if let Some(cid) = id {
                *current_channel = Some(EpgChannel::new(cid));
            } else {
                *current_channel = None;
            }
        }
        EPG_TAG_PROGRAMME => {
            let mut start = None;
            let mut stop = None;
            let mut channel = None;
            let mut catchup_id = None;
            *current_programme = None;
            for attr in e.attributes().flatten() {
                let key = attr.key.as_ref();
                if key == EPG_ATTRIB_START {
                    start = get_attr_value(&attr);
                } else if key == EPG_ATTRIB_STOP {
                    stop = get_attr_value(&attr);
                } else if key == EPG_ATTRIB_CHANNEL {
                    channel = get_attr_value(&attr);
                } else if key == EPG_ATTRIB_CATCHUP_ID {
                    catchup_id = get_attr_value(&attr);
                }
            }
            if let (Some(pstart), Some(pstop), Some(pchannel)) = (start, stop, channel) {
                if let (Some(start_time), Some(stop_time)) = (parse_xmltv_time(&pstart), parse_xmltv_time(&pstop)) {
                    if stop_time >= threshold_ts {
                        let mut epg_programme = EpgProgramme::new(start_time, stop_time, pchannel);
                        epg_programme.catchup_id = catchup_id;
                        *current_programme = Some(epg_programme);
                    }
                }
            }
        }
        EPG_TAG_ICON => {
            for attr in e.attributes().flatten() {
                if attr.key.as_ref() == EPG_ATTRIB_SRC {
                    if let Some(icon) = get_attr_value(&attr) {
                        if !icon.is_empty() {
                            if let Some(programme) = current_programme.as_mut() {
                                programme.icon = Some(icon);
                            } else if let Some(channel) = current_channel.as_mut() {
                                channel.icon = Some(icon);
                            }
                        }
                    }
                }
            }
        }
        EPG_TAG_CATEGORY => {
            *current_category_lang = e
                .attributes()
                .flatten()
                .find(|attr| attr.key.as_ref() == EPG_ATTRIB_LANG)
                .and_then(|attr| get_attr_value(&attr));
        }
        EPG_TAG_EPISODE_NUM => {
            *current_episode_system = e
                .attributes()
                .flatten()
                .find(|attr| attr.key.as_ref() == EPG_ATTRIB_SYSTEM)
                .and_then(|attr| get_attr_value(&attr))
                .filter(|system| !system.is_empty());
        }
        EPG_TAG_LIVE => {
            if let Some(programme) = current_programme.as_mut() {
                programme.is_live = true;
            }
        }
        EPG_TAG_NEW => {
            if let Some(programme) = current_programme.as_mut() {
                programme.is_new = true;
            }
        }
        EPG_TAG_PREVIOUSLY_SHOWN => {
            if let Some(programme) = current_programme.as_mut() {
                programme.is_new = false;
            }
        }
        _ => {}
    }
}

// This function filters a timeslot starting from yesterday.
#[allow(clippy::too_many_lines)]
async fn parse_xmltv_for_web_ui<R: AsyncRead + Send + Unpin>(reader: R) -> Result<Vec<EpgChannel>, TuliproxError> {
    let mut reader = quick_xml::reader::Reader::from_reader(async_file_reader(reader));
    let mut buf = Vec::new();

    let mut channels = Vec::new();
    let mut programmes = Vec::new();

    let mut current_channel: Option<EpgChannel> = None;
    let mut current_programme: Option<EpgProgramme> = None;

    let mut current_tag = TextTag::Other;
    let mut current_category_lang = None;
    let mut current_episode_system = None;
    let mut text_buffer = String::new();

    // only 1 day old epg
    let now = Utc::now();
    let yesterday_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .single()
        .expect("Current date at midnight should always be valid")
        - chrono::Duration::days(1);
    let threshold_ts = yesterday_start.timestamp();

    loop {
        match reader.read_event_into_async(&mut buf).await {
            Ok(Event::Start(e)) => {
                text_buffer.clear();
                handle_tag_start(
                    &e,
                    &mut current_tag,
                    &mut current_category_lang,
                    &mut current_episode_system,
                    &mut current_channel,
                    &mut current_programme,
                    threshold_ts,
                );
            }
            Ok(Event::Empty(e)) => {
                text_buffer.clear();
                handle_tag_start(
                    &e,
                    &mut current_tag,
                    &mut current_category_lang,
                    &mut current_episode_system,
                    &mut current_channel,
                    &mut current_programme,
                    threshold_ts,
                );
                current_tag = TextTag::Other;
                current_category_lang = None;
                current_episode_system = None;
                text_buffer.clear();
            }
            Ok(Event::Text(e)) => {
                if matches!(current_tag, TextTag::SubTitle | TextTag::EpisodeNum) {
                    text_buffer.push_str(&e.xml10_content());
                } else {
                    let decoded = e.xml10_content();
                    let text = decoded.trim();
                    if !text.is_empty() {
                        if let Some(channel) = &mut current_channel {
                            if current_tag == TextTag::DisplayName {
                                channel.title = Some(concat_text(channel.title.as_ref(), text));
                            }
                        }

                        if let Some(program) = &mut current_programme {
                            if current_tag == TextTag::Title {
                                program.title = Some(concat_text(program.title.as_ref(), text));
                            } else if current_tag == TextTag::Desc {
                                program.desc = Some(concat_text(program.desc.as_ref(), text));
                            } else if current_tag == TextTag::Category {
                                program
                                    .categories
                                    .push(EpgCategory { value: text.intern(), lang: current_category_lang.take() });
                            }
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if matches!(current_tag, TextTag::SubTitle | TextTag::EpisodeNum) {
                    text_buffer.push_str(&e.xml10_content());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if matches!(current_tag, TextTag::SubTitle | TextTag::EpisodeNum) {
                    if let Some(value) = resolve_xml_entity(&e) {
                        text_buffer.push_str(value);
                    } else if let Ok(Some(ch)) = e.resolve_char_ref() {
                        text_buffer.push(ch);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                match name.as_ref() {
                    EPG_TAG_SUB_TITLE => {
                        let text = text_buffer.trim();
                        if !text.is_empty() {
                            if let Some(programme) = &mut current_programme {
                                if programme.sub_title.is_none() {
                                    programme.sub_title = Some(text.intern());
                                }
                            }
                        }
                    }
                    EPG_TAG_EPISODE_NUM => {
                        let text = text_buffer.trim();
                        if !text.is_empty() {
                            if let Some(programme) = &mut current_programme {
                                programme.episode_nums.push(EpgEpisodeNum {
                                    system: current_episode_system.take(),
                                    value: text.intern(),
                                });
                            }
                        }
                    }
                    EPG_TAG_CHANNEL => {
                        if let Some(channel) = current_channel.take() {
                            channels.push(channel);
                        }
                    }
                    EPG_TAG_PROGRAMME => {
                        if let Some(program) = current_programme.take() {
                            programmes.push(program);
                        }
                    }
                    _ => {}
                }
                current_tag = TextTag::Other;
                current_category_lang = None;
                current_episode_system = None;
                text_buffer.clear();
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(TuliproxError::Parse(err.to_string())),
            _ => {}
        }

        buf.clear();
    }

    filter_channels_and_programmes(&mut channels, &mut programmes);

    Ok(channels)
}

#[cfg(test)]
mod tests {
    use super::parse_xmltv_for_web_ui;

    #[tokio::test]
    async fn web_ui_parser_preserves_programme_tags() {
        let channels = parse_xmltv_for_web_ui(
            br#"<tv>
  <channel id="ESPN.us"><display-name>ESPN</display-name></channel>
  <programme start="20990718180000 +0000" stop="20990718200000 +0000" channel="ESPN.us">
    <title>Softball</title>
    <icon src="https://example.com/softball.jpg"/>
    <category lang="en">Softball</category>
    <category>Sports</category>
    <live/>
    <new></new>
  </programme>
</tv>"#
                .as_slice(),
        )
        .await
        .expect("parse XMLTV");

        let programme = &channels[0].programmes[0];
        assert_eq!(programme.categories.len(), 2);
        assert_eq!(programme.categories[0].value.as_ref(), "Softball");
        assert_eq!(programme.categories[0].lang.as_deref(), Some("en"));
        assert_eq!(programme.categories[1].value.as_ref(), "Sports");
        assert!(programme.categories[1].lang.is_none());
        assert_eq!(programme.icon.as_deref(), Some("https://example.com/softball.jpg"));
        assert!(programme.is_live);
        assert!(programme.is_new);
    }

    #[tokio::test]
    async fn web_ui_parser_preserves_sub_title_and_episode_nums() {
        let channels = parse_xmltv_for_web_ui(
            br#"<tv>
  <channel id="ESPN.us"><display-name>ESPN</display-name></channel>
  <programme start="20990718180000 +0000" stop="20990718200000 +0000" channel="ESPN.us">
    <title>Championship Game</title>
    <sub-title>Finals Part 1</sub-title>
    <sub-title>Finals Part 2 - Ignored</sub-title>
    <episode-num system="xmltv_ns">1.4.</episode-num>
    <episode-num system="onscreen">S02E05</episode-num>
    <episode-num system="themoviedb.org">tv/1396</episode-num>
    <episode-num>plain_ep</episode-num>
    <episode-num system="empty_sys">   </episode-num>
    <episode-num></episode-num>
    <episode-num system="self_closing"/>
  </programme>
</tv>"#
                .as_slice(),
        )
        .await
        .expect("parse XMLTV");

        assert_eq!(channels.len(), 1);
        let programme = &channels[0].programmes[0];
        assert_eq!(programme.sub_title.as_deref(), Some("Finals Part 1"));
        assert_eq!(programme.episode_nums.len(), 4);
        assert_eq!(programme.episode_nums[0].system.as_deref(), Some("xmltv_ns"));
        assert_eq!(programme.episode_nums[0].value.as_ref(), "1.4.");
        assert_eq!(programme.episode_nums[1].system.as_deref(), Some("onscreen"));
        assert_eq!(programme.episode_nums[1].value.as_ref(), "S02E05");
        assert_eq!(programme.episode_nums[2].system.as_deref(), Some("themoviedb.org"));
        assert_eq!(programme.episode_nums[2].value.as_ref(), "tv/1396");
        assert_eq!(programme.episode_nums[3].system, None);
        assert_eq!(programme.episode_nums[3].value.as_ref(), "plain_ep");
    }

    #[tokio::test]
    async fn web_ui_parser_handles_entities_cdata_empty_system_and_empty_tag() {
        let channels = parse_xmltv_for_web_ui(
            br#"<tv>
  <channel id="c1"><display-name>Channel 1</display-name></channel>
  <programme start="20990718180000 +0000" stop="20990718200000 +0000" channel="c1">
    <sub-title>A &amp; B</sub-title>
    <episode-num system="onscreen">S02 &amp; E05</episode-num>
    <episode-num><![CDATA[1.4.]]></episode-num>
    <episode-num system="">x</episode-num>
    <episode-num system="s"/>stray text
  </programme>
</tv>"#
                .as_slice(),
        )
        .await
        .expect("parse XMLTV");

        assert_eq!(channels.len(), 1);
        let programme = &channels[0].programmes[0];
        assert_eq!(programme.sub_title.as_deref(), Some("A & B"));
        assert_eq!(programme.episode_nums.len(), 3);
        assert_eq!(programme.episode_nums[0].system.as_deref(), Some("onscreen"));
        assert_eq!(programme.episode_nums[0].value.as_ref(), "S02 & E05");
        assert_eq!(programme.episode_nums[1].system, None);
        assert_eq!(programme.episode_nums[1].value.as_ref(), "1.4.");
        assert_eq!(programme.episode_nums[2].system, None);
        assert_eq!(programme.episode_nums[2].value.as_ref(), "x");
    }
}
