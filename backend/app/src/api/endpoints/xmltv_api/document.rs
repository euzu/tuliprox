use super::{open_epg_reader, EpgIconOutput};
use crate::{
    model::{
        GuideMovieEdition, EPG_ATTRIB_CATCHUP_ID, EPG_ATTRIB_CHANNEL, EPG_ATTRIB_ID, EPG_ATTRIB_LANG, EPG_ATTRIB_SRC,
        EPG_ATTRIB_START, EPG_ATTRIB_STOP, EPG_ATTRIB_SYSTEM, EPG_TAG_CATEGORY, EPG_TAG_CHANNEL, EPG_TAG_DESC,
        EPG_TAG_DISPLAY_NAME, EPG_TAG_EPISODE_NUM, EPG_TAG_ICON, EPG_TAG_LIVE, EPG_TAG_NEW, EPG_TAG_PREVIOUSLY_SHOWN,
        EPG_TAG_PROGRAMME, EPG_TAG_SUB_TITLE, EPG_TAG_TITLE,
    },
    repository::{VodChannelArchive, XtreamGuideMovies},
    utils::{format_xmltv_time_utc, lowercase_xmltv_text, sanitize_xmltv_text, EpgTimeShift},
};
use quick_xml::{
    events::{BytesEnd, BytesStart, BytesText, Event},
    Writer,
};
use shared::model::{EpgChannel, EpgProgramme};
use std::{path::Path, sync::Arc};
use tokio::{io::AsyncWrite, sync::mpsc};

pub(super) struct ChannelHeader {
    id: Arc<str>,
    title: Option<Arc<str>>,
    icon: Option<Arc<str>>,
}

impl From<EpgChannel> for ChannelHeader {
    fn from(channel: EpgChannel) -> Self { Self { id: channel.id, title: channel.title, icon: channel.icon } }
}

#[expect(clippy::needless_pass_by_value, reason = "Dropping the only sender tells the writer this section is complete")]
pub(super) fn read_section<T: From<EpgChannel>>(
    path: &Path,
    visible: impl Fn(&str) -> bool,
    tx: mpsc::Sender<T>,
) -> Result<(), String> {
    if tx.is_closed() {
        return Ok(());
    }
    let reader = open_epg_reader(path).map_err(|err| format!("Opening EPG {}: {err}", path.display()))?;
    for entry in reader {
        if tx.is_closed() {
            break;
        }
        let (_, channel) = entry.map_err(|err| format!("Reading EPG {}: {err}", path.display()))?;
        if channel.programmes.is_empty() || !visible(&channel.id) {
            continue;
        }
        if tx.blocking_send(channel.into()).is_err() {
            break;
        }
    }
    Ok(())
}

pub(super) async fn write_channels<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    mut headers: mpsc::Receiver<ChannelHeader>,
    lowercase_names: bool,
    icons: &EpgIconOutput<'_>,
) -> Result<(), quick_xml::Error> {
    while let Some(header) = headers.recv().await {
        let mut elem = BytesStart::new(EPG_TAG_CHANNEL);
        elem.push_attribute((EPG_ATTRIB_ID, sanitize_xmltv_text(&header.id)));
        writer.write_event_async(Event::Start(elem)).await?;
        let name = lowercase_xmltv_text(header.title.as_deref().unwrap_or(""), lowercase_names);
        write_text_element(writer, EPG_TAG_DISPLAY_NAME, &name, None).await?;
        write_icon(writer, header.icon.as_deref(), icons).await?;
        writer.write_event_async(Event::End(BytesEnd::new(EPG_TAG_CHANNEL))).await?;
    }
    Ok(())
}

pub(super) async fn write_programmes<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    mut channels: mpsc::Receiver<EpgChannel>,
    movies: &XtreamGuideMovies,
    shift: &EpgTimeShift,
    icons: &EpgIconOutput<'_>,
) -> Result<(), quick_xml::Error> {
    while let Some(channel) = channels.recv().await {
        let archive = movies.archive(&channel);
        let xml_channel_id = sanitize_xmltv_text(&channel.id);
        for programme in &channel.programmes {
            let edition = movies.edition(&channel.id, programme);
            write_programme(writer, &xml_channel_id, programme, shift, archive.as_ref(), edition, icons).await?;
        }
    }
    Ok(())
}

async fn write_programme<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    xml_channel_id: &str,
    programme: &EpgProgramme,
    time_shift: &EpgTimeShift,
    archive: Option<&VodChannelArchive>,
    edition: Option<&GuideMovieEdition>,
    icons: &EpgIconOutput<'_>,
) -> Result<(), quick_xml::Error> {
    let mut elem = BytesStart::new(EPG_TAG_PROGRAMME);
    elem.push_attribute((EPG_ATTRIB_START, format_xmltv_time_utc(programme.start, time_shift).as_str()));
    elem.push_attribute((EPG_ATTRIB_STOP, format_xmltv_time_utc(programme.stop, time_shift).as_str()));
    elem.push_attribute((EPG_ATTRIB_CHANNEL, xml_channel_id));
    // A configured VOD archive replaces the provider's catchup-id even when this airing is not replayable.
    if let Some(archive) = archive {
        if archive.has(programme) {
            elem.push_attribute((EPG_ATTRIB_CATCHUP_ID, programme.start.to_string().as_str()));
        }
    } else if let Some(id) = programme.catchup_id.as_deref() {
        elem.push_attribute((EPG_ATTRIB_CATCHUP_ID, sanitize_xmltv_text(id)));
    }
    writer.write_event_async(Event::Start(elem)).await?;
    if let Some(edition) = edition {
        write_catalogue_content(writer, programme, edition, icons).await?;
    } else {
        write_broadcast_content(writer, programme, icons).await?;
    }
    writer.write_event_async(Event::End(BytesEnd::new(EPG_TAG_PROGRAMME))).await
}

async fn write_catalogue_content<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    programme: &EpgProgramme,
    edition: &GuideMovieEdition,
    icons: &EpgIconOutput<'_>,
) -> Result<(), quick_xml::Error> {
    // XMLTV puts the icon before episode-num and typed images last. Reuse the poster URL in both places.
    let poster_url = match edition.poster() {
        Some(poster) => icons.artwork_url(poster).await,
        None => None,
    };
    for title in edition.titles() {
        write_text_element(writer, EPG_TAG_TITLE, title, None).await?;
    }
    if let Some(synopsis) = edition.synopsis() {
        write_text_element(writer, EPG_TAG_DESC, synopsis, None).await?;
    }
    if !edition.directors().is_empty() || !edition.cast().is_empty() {
        writer.write_event_async(Event::Start(BytesStart::new("credits"))).await?;
        for director in edition.directors() {
            write_text_element(writer, "director", director, None).await?;
        }
        for actor in edition.cast() {
            write_text_element(writer, "actor", actor, None).await?;
        }
        writer.write_event_async(Event::End(BytesEnd::new("credits"))).await?;
    }
    if let Some(year) = edition.release_year() {
        write_text_element(writer, "date", &year.to_string(), None).await?;
    }
    for category in edition.categories() {
        write_text_element(writer, EPG_TAG_CATEGORY, category, None).await?;
    }
    if let Some(url) = poster_url.as_deref() {
        write_icon_src(writer, url).await?;
    }
    let movie_id = format!("movie/{}", edition.tmdb());
    write_text_element(writer, EPG_TAG_EPISODE_NUM, &movie_id, Some((EPG_ATTRIB_SYSTEM, "themoviedb.org"))).await?;
    write_airing_flags(writer, programme).await?;
    if let Some(label) = edition.content_rating() {
        write_rating_value(writer, "rating", label).await?;
    }
    if let Some((score, scale)) = edition.star_rating() {
        write_rating_value(writer, "star-rating", &format!("{score}/{scale}")).await?;
    }
    if let Some(url) = poster_url.as_deref() {
        write_text_element(writer, "image", url, Some(("type", "poster"))).await?;
    }
    for backdrop in edition.backdrops() {
        if let Some(url) = icons.artwork_url(backdrop).await {
            write_text_element(writer, "image", &url, Some(("type", "backdrop"))).await?;
        }
    }
    Ok(())
}

async fn write_rating_value<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    tag: &str,
    value: &str,
) -> Result<(), quick_xml::Error> {
    writer.write_event_async(Event::Start(BytesStart::new(tag))).await?;
    write_text_element(writer, "value", value, None).await?;
    writer.write_event_async(Event::End(BytesEnd::new(tag))).await?;
    Ok(())
}

pub(super) async fn write_broadcast_content<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    programme: &EpgProgramme,
    icons: &EpgIconOutput<'_>,
) -> Result<(), quick_xml::Error> {
    for (tag, text) in
        [(EPG_TAG_TITLE, &programme.title), (EPG_TAG_SUB_TITLE, &programme.sub_title), (EPG_TAG_DESC, &programme.desc)]
    {
        if let Some(text) = text {
            write_text_element(writer, tag, text, None).await?;
        }
    }
    for category in &programme.categories {
        let lang = category.lang.as_deref().map(|lang| (EPG_ATTRIB_LANG, lang));
        write_text_element(writer, EPG_TAG_CATEGORY, &category.value, lang).await?;
    }

    write_icon(writer, programme.icon.as_deref(), icons).await?;

    for episode_num in &programme.episode_nums {
        let system = episode_num.system.as_deref().map(|system| (EPG_ATTRIB_SYSTEM, system));
        write_text_element(writer, EPG_TAG_EPISODE_NUM, &episode_num.value, system).await?;
    }

    write_airing_flags(writer, programme).await
}

async fn write_airing_flags<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    programme: &EpgProgramme,
) -> Result<(), quick_xml::Error> {
    for (tag, present) in [
        (EPG_TAG_PREVIOUSLY_SHOWN, programme.previously_shown),
        (EPG_TAG_LIVE, programme.is_live),
        (EPG_TAG_NEW, programme.is_new),
    ] {
        if present {
            writer.create_element(tag).write_empty_async().await?;
        }
    }
    Ok(())
}

async fn write_icon<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    url: Option<&str>,
    icons: &EpgIconOutput<'_>,
) -> Result<(), quick_xml::Error> {
    let Some(url) = url else { return Ok(()) };
    if let Some(src) = icons.url(url).await {
        write_icon_src(writer, &src).await?;
    }
    Ok(())
}

async fn write_icon_src<W: AsyncWrite + Unpin>(writer: &mut Writer<W>, src: &str) -> Result<(), quick_xml::Error> {
    writer
        .create_element(EPG_TAG_ICON)
        .with_attribute((EPG_ATTRIB_SRC, sanitize_xmltv_text(src)))
        .write_empty_async()
        .await?;
    Ok(())
}

// quick-xml escapes markup; it does not strip characters forbidden by XML 1.0.
async fn write_text_element<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    tag: &str,
    text: &str,
    attribute: Option<(&str, &str)>,
) -> Result<(), quick_xml::Error> {
    let attribute = attribute.map(|(key, value)| (key, sanitize_xmltv_text(value)));
    writer
        .create_element(tag)
        .with_attributes(attribute)
        .write_text_content_async(BytesText::new(&sanitize_xmltv_text(text)))
        .await?;
    Ok(())
}
