//! `inputs[].epg.sources` entries come in three shapes (see [`EpgSourceEntryDto`]).
//!
//! An `#[serde(untagged)]` enum would report every typo as "data did not match any variant". Instead the map
//! keys decide the shape first (`source` = link, `url` = legacy inline), and that shape's own
//! `deny_unknown_fields` produces the error, naming the offending field.

use super::{EpgSourceDto, EpgSourceEntryDto, EpgSourceLinkDto};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize, Serializer,
};
use std::{fmt, sync::Arc};

impl Serialize for EpgSourceEntryDto {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Link(link) => link.serialize(serializer),
            Self::Shorthand(name) => serializer.serialize_str(name),
            Self::LegacyInline(source) => source.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for EpgSourceEntryDto {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(EntryVisitor)
    }
}

struct EntryVisitor;

impl<'de> Visitor<'de> for EntryVisitor {
    type Value = EpgSourceEntryDto;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an epg_sources name, a `source:` link map, or an inline `url:` source map")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        let name = value.trim();
        if name.is_empty() {
            return Err(E::custom("an EPG source reference must not be empty"));
        }
        Ok(EpgSourceEntryDto::Shorthand(Arc::from(name)))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> { self.visit_str(&value) }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value: serde_json::Value = map.next_value()?;
            if fields.insert(key.clone(), value).is_some() {
                return Err(de::Error::custom(format!("duplicate field `{key}` in EPG source entry")));
            }
        }
        let has_source = fields.contains_key("source");
        let has_url = fields.contains_key("url");
        match (has_source, has_url) {
            (true, true) => Err(de::Error::custom(
                "an EPG source entry has either `source` (link to epg_sources) or `url` (inline source), not both",
            )),
            (true, false) => serde_json::from_value::<EpgSourceLinkDto>(serde_json::Value::Object(fields))
                .map(EpgSourceEntryDto::Link)
                .map_err(|err| de::Error::custom(format!("invalid EPG source link: {err}"))),
            (false, _) => serde_json::from_value::<EpgSourceDto>(serde_json::Value::Object(fields))
                .map(|source| EpgSourceEntryDto::LegacyInline(Box::new(source)))
                .map_err(|err| de::Error::custom(format!("invalid inline EPG source: {err}"))),
        }
    }
}
