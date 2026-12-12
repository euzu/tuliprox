use super::{FieldRef, PlaylistItemType, XtreamCluster};
use crate::{
    model::{HeaderField, LiveStreamProperties, StreamProperties, UUIDType, VirtualId},
    utils::{
        arc_str_option_serde, arc_str_serde, arc_str_unique_serde, generate_runtime_playlist_uuid, get_provider_id,
        Internable,
    },
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistItemHeader {
    #[serde(skip)]
    pub uuid: UUIDType, // calculated
    #[serde(with = "arc_str_unique_serde")]
    pub id: Arc<str>, // provider id
    #[serde(with = "arc_str_unique_serde")]
    pub name: Arc<str>,
    #[serde(with = "arc_str_unique_serde")]
    pub logo: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub logo_small: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub group: Arc<str>,
    #[serde(with = "arc_str_unique_serde")]
    pub title: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub parent_code: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub audio_track: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub time_shift: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub rec: Arc<str>,
    #[serde(with = "arc_str_unique_serde")]
    pub url: Arc<str>,
    #[serde(default, with = "arc_str_option_serde")]
    pub epg_channel_id: Option<Arc<str>>,
    #[serde(with = "arc_str_serde")]
    pub input_name: Arc<str>,
    #[serde(default)]
    pub additional_properties: Option<StreamProperties>,

    // 4-byte aligned
    pub virtual_id: VirtualId, // virtual id
    pub chno: u32,
    #[serde(default)]
    pub category_id: u32,
    #[serde(default)]
    pub source_ordinal: u32,

    // 1-byte aligned
    pub xtream_cluster: XtreamCluster,
    #[serde(default)]
    pub item_type: PlaylistItemType,
    /// Stable provider/origin ID captured before any target transformation.
    #[serde(default, with = "arc_str_unique_serde")]
    pub input_stream_id: Arc<str>,
    #[serde(default, rename = "source_user_agent", alias = "upstream_user_agent", with = "arc_str_option_serde")]
    pub upstream_user_agent: Option<Arc<str>>,
    /// URL captured before any target transformation; empty when it equals `url`.
    #[serde(default, with = "arc_str_unique_serde")]
    pub input_url: Arc<str>,
    /// Mapping override for failover grouping: `Some("")` opts out, `Some(key)` forces a key.
    #[serde(default, with = "arc_str_option_serde")]
    pub failover_group: Option<Arc<str>>,
    /// Set on group items by the grouping stage; copies (favourites) inherit it.
    #[serde(default)]
    pub failover_group_uuid: Option<UUIDType>,
}

impl Default for PlaylistItemHeader {
    fn default() -> Self {
        Self {
            uuid: UUIDType::default(),
            id: "".intern(),
            virtual_id: VirtualId::default(),
            name: "".intern(),
            chno: 0,
            logo: "".intern(),
            logo_small: "".intern(),
            group: "".intern(),
            title: "".intern(),
            parent_code: "".intern(),
            audio_track: "".intern(),
            time_shift: "".intern(),
            rec: "".intern(),
            url: "".intern(),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::default(),
            additional_properties: None,
            item_type: PlaylistItemType::default(),
            category_id: 0,
            input_name: "".intern(),
            source_ordinal: 0,
            input_stream_id: "".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
            failover_group: None,
            failover_group_uuid: None,
        }
    }
}

impl PlaylistItemHeader {
    /// Captures the input playlist item URL before any target transformation.
    pub fn freeze_input_url(&mut self) {
        if self.input_url.is_empty() {
            self.input_url = Arc::clone(&self.url);
        }
    }

    /// Returns the input playlist item URL to persist: `input_url` when non-empty and different
    /// from `url`, else an empty interned string.
    #[must_use]
    pub fn persisted_input_url(&self) -> Arc<str> {
        if !self.input_url.is_empty() && self.input_url != self.url {
            Arc::clone(&self.input_url)
        } else {
            "".intern()
        }
    }

    /// Captures the input playlist item ID at the input-processing boundary.
    ///
    /// This must run before target transformations and must not be used to recover an identity
    /// from a target-mutated `id`.
    pub fn freeze_input_stream_id(&mut self) {
        if self.input_stream_id.is_empty() && !self.id.is_empty() {
            self.input_stream_id = Arc::clone(&self.id);
        }
    }

    /// Returns the input stream ID captured at the input-processing boundary.
    ///
    /// Legacy fallback must be resolved before a target transformation starts. Once an item is
    /// represented by this header, the mutable target-facing `id` is never a valid fallback.
    pub fn get_input_stream_id(&self) -> Option<Arc<str>> {
        (!self.input_stream_id.is_empty()).then(|| Arc::clone(&self.input_stream_id))
    }

    #[inline]
    pub fn gen_uuid(&mut self) {
        self.uuid = generate_runtime_playlist_uuid(&self.input_name, &self.id, self.item_type, &self.url);
    }

    #[inline]
    pub const fn get_uuid(&self) -> &UUIDType { &self.uuid }

    /// Numeric provider id of the stream, `0` when neither the id nor the url carries one.
    #[inline]
    #[must_use]
    pub fn provider_id_or_default(&self) -> u32 { get_provider_id(&self.id, &self.url).unwrap_or_default() }

    pub fn get_provider_id(&mut self) -> Option<u32> {
        match get_provider_id(&self.id, &self.url) {
            None => None,
            Some(newid) => {
                self.id = crate::utils::unique_arc_str(newid.to_string());
                Some(newid)
            }
        }
    }

    #[inline]
    pub fn get_name(&self) -> Arc<str> {
        if self.title.is_empty() {
            Arc::clone(&self.name)
        } else {
            Arc::clone(&self.title)
        }
    }

    #[inline]
    pub fn get_container_extension(&self) -> Option<Arc<str>> {
        self.additional_properties.as_ref().and_then(StreamProperties::get_container_extension)
    }

    #[inline]
    pub fn effective_rating_tenths(&self) -> Option<u64> {
        self.additional_properties.as_ref().and_then(StreamProperties::effective_rating_tenths)
    }

    #[inline]
    pub fn get_imdb_votes(&self) -> Option<u32> {
        self.additional_properties.as_ref().and_then(StreamProperties::get_imdb_votes)
    }

    #[inline]
    pub fn get_release_year(&self) -> Option<u32> {
        self.additional_properties.as_ref().and_then(StreamProperties::get_release_year)
    }

    #[inline]
    pub(crate) fn format_rating(&self) -> Option<String> {
        self.effective_rating_tenths().map(crate::utils::format_decimal_tenths)
    }

    #[inline]
    pub(crate) fn format_votes(&self) -> Option<String> { self.get_imdb_votes().map(|v| v.to_string()) }

    #[inline]
    pub(crate) fn rating_arc(&self) -> Option<Arc<str>> { self.format_rating().map(Internable::intern) }

    #[inline]
    pub(crate) fn votes_arc(&self) -> Option<Arc<str>> { self.format_votes().map(Internable::intern) }
}

impl crate::model::FieldGet for crate::model::PlaylistItemHeader {
    fn get(&self, field: HeaderField) -> Option<FieldRef<'_>> {
        match field {
            HeaderField::Id => Some(FieldRef::Shared(&self.id)),
            HeaderField::Title => Some(FieldRef::Shared(&self.title)),
            HeaderField::Name => Some(FieldRef::Shared(&self.name)),
            HeaderField::Logo => Some(FieldRef::Shared(&self.logo)),
            HeaderField::LogoSmall => Some(FieldRef::Shared(&self.logo_small)),
            HeaderField::ParentCode => Some(FieldRef::Shared(&self.parent_code)),
            HeaderField::AudioTrack => Some(FieldRef::Shared(&self.audio_track)),
            HeaderField::TimeShift => Some(FieldRef::Shared(&self.time_shift)),
            HeaderField::Rec => Some(FieldRef::Shared(&self.rec)),
            HeaderField::Url => Some(FieldRef::Shared(&self.url)),
            HeaderField::Group => Some(FieldRef::Shared(&self.group)),
            HeaderField::Caption => {
                Some(FieldRef::Shared(if self.title.is_empty() { &self.name } else { &self.title }))
            }
            HeaderField::Input => Some(FieldRef::Shared(&self.input_name)),
            HeaderField::Type => Some(FieldRef::Str(self.item_type.as_str())),
            HeaderField::EpgChannelId => self.epg_channel_id.as_ref().map(FieldRef::Shared),
            HeaderField::Chno => Some(FieldRef::Num(self.chno)),
            HeaderField::Genre => {
                self.additional_properties.as_ref().and_then(StreamProperties::genre).map(FieldRef::Shared)
            }
            HeaderField::FailoverGroup => self.failover_group.as_ref().map(FieldRef::Shared),
            HeaderField::Year => self.get_release_year().map(FieldRef::Num),
            HeaderField::Rating => self.rating_arc().map(FieldRef::Owned),
            HeaderField::Votes => self.votes_arc().map(FieldRef::Owned),
            HeaderField::Catchup => match &self.additional_properties {
                Some(StreamProperties::Live(live)) => Some(FieldRef::Num(live.catchup_window().unwrap_or(0))),
                Some(_) => None,
                None if self.item_type.is_live() => Some(FieldRef::Num(0)),
                None => None,
            },
            // Not carried by the header.
            HeaderField::ProviderId => None,
        }
    }
}

impl crate::model::FieldSet for crate::model::PlaylistItemHeader {
    fn set(&mut self, field: HeaderField, value: &str) -> bool {
        match field {
            HeaderField::Id => self.id = crate::utils::unique_arc_str(value),
            HeaderField::Title => self.title = crate::utils::unique_arc_str(value),
            HeaderField::Name => self.name = crate::utils::unique_arc_str(value),
            HeaderField::Logo => self.logo = crate::utils::unique_arc_str(value),
            HeaderField::LogoSmall => self.logo_small = value.intern(),
            HeaderField::ParentCode => self.parent_code = value.intern(),
            HeaderField::AudioTrack => self.audio_track = value.intern(),
            HeaderField::TimeShift => {
                self.time_shift = value.intern();
                if let Some(StreamProperties::Live(live)) = self.additional_properties.as_mut() {
                    live.sync_time_shift(&mut self.time_shift);
                }
            }
            HeaderField::Rec => self.rec = value.intern(),
            HeaderField::Url => self.url = crate::utils::unique_arc_str(value),
            HeaderField::Group => self.group = value.intern(),
            HeaderField::Caption => {
                let caption: Arc<str> = crate::utils::unique_arc_str(value);
                self.title = Arc::clone(&caption);
                self.name = caption;
            }
            HeaderField::EpgChannelId => self.epg_channel_id = Some(value.intern()),
            HeaderField::FailoverGroup => self.failover_group = Some(value.intern()),
            HeaderField::Chno => match value.parse::<u32>() {
                Ok(parsed) => self.chno = parsed,
                Err(_) => return false,
            },
            HeaderField::Genre => return crate::set_genre!(self, value),
            HeaderField::Catchup => {
                match self.additional_properties.as_mut() {
                    Some(StreamProperties::Live(live)) => {
                        if !live.set_catchup_value(value) {
                            return false;
                        }
                        live.sync_time_shift(&mut self.time_shift);
                        return true;
                    }
                    Some(_) => return false,
                    None => {
                        // A switch-off also applies to live items that carry no
                        // stream properties yet (for example an M3U row with only
                        // a timeshift attribute). A positive limit stays refused.
                        let Ok(days) = value.trim().parse::<u32>() else {
                            return false;
                        };
                        if days != 0 || !self.item_type.is_live() {
                            return false;
                        }
                        let mut live = LiveStreamProperties::default();
                        live.set_catchup_days(0);
                        live.sync_time_shift(&mut self.time_shift);
                        self.additional_properties = Some(StreamProperties::Live(Box::new(live)));
                        return true;
                    }
                }
            }
            // Read-only, or not carried by the header.
            HeaderField::Input
            | HeaderField::Type
            | HeaderField::ProviderId
            | HeaderField::Year
            | HeaderField::Rating
            | HeaderField::Votes => return false,
        }
        true
    }
}

impl crate::model::FieldGetAccessor for crate::model::PlaylistItemHeader {
    #[inline]
    fn get_field(&self, field: &str) -> Option<Arc<str>> {
        use crate::model::FieldGet;
        self.get(HeaderField::parse(field)?).map(|value| value.to_arc())
    }
}

impl crate::model::FieldSetAccessor for crate::model::PlaylistItemHeader {
    #[inline]
    fn set_field(&mut self, field: &str, value: &str) -> bool {
        use crate::model::FieldSet;
        HeaderField::parse(field).is_some_and(|field| self.set(field, value))
    }
}

/// Returns `input_url` when non-empty, otherwise falls back to `url`.
#[inline]
pub(crate) fn override_source_url<'a>(input_url: &'a Arc<str>, url: &'a Arc<str>) -> &'a Arc<str> {
    if input_url.is_empty() {
        url
    } else {
        input_url
    }
}
