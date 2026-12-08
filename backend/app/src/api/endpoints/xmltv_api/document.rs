use super::EpgIconOutput;
use crate::{
    model::{EPG_ATTRIB_ID, EPG_TAG_CHANNEL},
    repository::{get_file_path_for_db_index, open_playlist_reader},
    utils::{lowercase_xmltv_text, sanitize_xmltv_text},
};
use quick_xml::{
    events::{BytesEnd, BytesStart, BytesText, Event},
    Writer,
};
use shared::model::EpgChannel;
use std::{collections::HashSet, path::Path, sync::Arc};
use tokio::{io::AsyncWrite, sync::mpsc};

pub(super) struct ChannelHeader {
    id: Arc<str>,
    title: Option<Arc<str>>,
    icon: Option<Arc<str>>,
}

impl From<EpgChannel> for ChannelHeader {
    fn from(channel: EpgChannel) -> Self { Self { id: channel.id, title: channel.title, icon: channel.icon } }
}

impl ChannelHeader {
    pub(super) async fn write<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut Writer<W>,
        icons: &EpgIconOutput<'_>,
        lowercase_names: bool,
    ) -> Result<(), quick_xml::Error> {
        let mut elem = BytesStart::new(EPG_TAG_CHANNEL);
        elem.push_attribute((EPG_ATTRIB_ID, sanitize_xmltv_text(&self.id)));
        writer.write_event_async(Event::Start(elem)).await?;
        let name = lowercase_xmltv_text(self.title.as_deref().unwrap_or(""), lowercase_names);
        writer
            .create_element("display-name")
            .write_text_content_async(BytesText::new(&sanitize_xmltv_text(&name)))
            .await?;
        if let Some(url) = self.icon.as_deref() {
            if let Some(icon) = icons.url(url).await {
                let mut elem = BytesStart::new("icon");
                elem.push_attribute(("src", sanitize_xmltv_text(&icon)));
                writer.write_event_async(Event::Empty(elem)).await?;
            }
        }
        writer.write_event_async(Event::End(BytesEnd::new(EPG_TAG_CHANNEL))).await?;
        Ok(())
    }
}

pub(super) fn read_section<T>(
    path: &Path,
    visible: Option<&HashSet<String>>,
    tx: &mpsc::Sender<T>,
    project: impl Fn(EpgChannel) -> T,
) -> Result<(), String> {
    if tx.is_closed() {
        return Ok(());
    }
    let index = get_file_path_for_db_index(path);
    let reader = open_playlist_reader::<Arc<str>, EpgChannel, u64>(path, &index, None)
        .map_err(|err| format!("Opening EPG {}: {err}", path.display()))?;
    for entry in reader {
        if tx.is_closed() {
            break;
        }
        let (_, channel) = entry.map_err(|err| format!("Reading EPG {}: {err}", path.display()))?;
        if channel.programmes.is_empty() || visible.is_some_and(|ids| !ids.contains(&channel.id.to_lowercase())) {
            continue;
        }
        if tx.blocking_send(project(channel)).is_err() {
            break;
        }
    }
    Ok(())
}
