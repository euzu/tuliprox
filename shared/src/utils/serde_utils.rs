use crate::{error::to_io_error, utils::Internable};
use base64::{engine::general_purpose, Engine};
use chrono::{NaiveDateTime, ParseError, TimeZone, Utc};
use serde::{
    de::{
        value::{MapAccessDeserializer, SeqAccessDeserializer, StrDeserializer, StringDeserializer},
        DeserializeSeed, Error, IntoDeserializer, MapAccess, SeqAccess, Visitor,
    },
    Deserialize, Deserializer, Serialize, Serializer,
};
use serde_json::Value;
use smallvec::{smallvec, SmallVec};
use std::{fmt, io, marker::PhantomData, sync::Arc};

const INLINE_MAP_KEY_CAP: usize = 32;

pub struct AliasGroup {
    pub canonical: &'static str,
    pub aliases: &'static [&'static str],
}

enum MapKey<'de> {
    Borrowed(&'de str),
    Inline { buf: [u8; INLINE_MAP_KEY_CAP], len: u8 },
    Owned(String),
}

impl MapKey<'_> {
    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(key) => key,
            Self::Inline { buf, len } => {
                let slice = &buf[..usize::from(*len)];
                std::str::from_utf8(slice).unwrap_or_default()
            }
            Self::Owned(key) => key.as_str(),
        }
    }
}

struct MapKeyVisitor;

impl<'de> Visitor<'de> for MapKeyVisitor {
    type Value = MapKey<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result { formatter.write_str("a string map key") }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
    where
        E: Error,
    {
        Ok(MapKey::Borrowed(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: Error,
    {
        if v.len() <= INLINE_MAP_KEY_CAP {
            if let Ok(len) = u8::try_from(v.len()) {
                let mut buf = [0u8; INLINE_MAP_KEY_CAP];
                buf[..v.len()].copy_from_slice(v.as_bytes());
                return Ok(MapKey::Inline { buf, len });
            }
        }
        Ok(MapKey::Owned(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
    where
        E: Error,
    {
        Ok(MapKey::Owned(v))
    }
}

impl<'de> Deserialize<'de> for MapKey<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(MapKeyVisitor)
    }
}

#[macro_export]
macro_rules! impl_coalesced_serde {
    ($ty:ty, $aliases:expr) => {
        impl serde::Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                <$ty>::serialize(self, serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct Remote($ty);

                impl<'de> serde::Deserialize<'de> for Remote {
                    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
                    where
                        D: serde::Deserializer<'de>,
                    {
                        <$ty>::deserialize(deserializer).map(Remote)
                    }
                }

                $crate::utils::deserialize_coalescing_aliases::<D, Remote>(deserializer, $aliases).map(|r| r.0)
            }
        }
    };
}

pub fn deserialize_coalescing_aliases<'de, D, T>(deserializer: D, groups: &'static [AliasGroup]) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct AliasVisitor<T> {
        groups: &'static [AliasGroup],
        marker: PhantomData<T>,
    }

    impl<'de, T: Deserialize<'de>> Visitor<'de> for AliasVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a struct with aliased fields")
        }

        fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            T::deserialize(MapAccessDeserializer::new(AliasMapAccess::new(map, self.groups)))
        }

        fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            T::deserialize(SeqAccessDeserializer::new(seq))
        }
    }

    deserializer.deserialize_struct("aliased properties", &[], AliasVisitor { groups, marker: PhantomData })
}

#[derive(Default)]
struct AliasValues {
    values: SmallVec<[Option<Value>; 4]>,
}

impl AliasValues {
    fn new(len: usize) -> Self { Self { values: smallvec![None; len] } }

    fn stash(&mut self, index: usize, value: Value) {
        if let Some(slot) = self.values.get_mut(index) {
            if slot.as_ref().is_none_or(is_missing_alias_value) || !is_missing_alias_value(&value) {
                *slot = Some(value);
            }
        }
    }

    fn coalesce(&mut self) -> Option<Value> {
        let mut saw_missing = false;
        for value in self.values.iter_mut().filter_map(Option::take) {
            if is_missing_alias_value(&value) {
                saw_missing = true;
            } else {
                return Some(value);
            }
        }
        saw_missing.then_some(Value::Null)
    }
}

fn is_missing_alias_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => true,
        Value::String(value) => value.trim().is_empty(),
        Value::Number(_) => false,
    }
}

struct AliasMapAccess<'de, A: MapAccess<'de>> {
    map: A,
    groups: &'static [AliasGroup],
    values: SmallVec<[AliasValues; 4]>,
    pending: SmallVec<[(&'static str, Value); 4]>,
    pending_index: usize,
    current: Option<Value>,
    done: bool,
    _marker: PhantomData<&'de ()>,
}

impl<'de, A: MapAccess<'de>> AliasMapAccess<'de, A> {
    fn new(map: A, groups: &'static [AliasGroup]) -> Self {
        Self {
            map,
            groups,
            values: groups.iter().map(|group| AliasValues::new(1 + group.aliases.len())).collect(),
            pending: SmallVec::new(),
            pending_index: 0,
            current: None,
            done: false,
            _marker: PhantomData,
        }
    }

    fn field_index(&self, key: &str) -> Option<(usize, usize)> {
        for (group_index, group) in self.groups.iter().enumerate() {
            if group.canonical == key {
                return Some((group_index, 0));
            }
            if let Some(alias_index) = group.aliases.iter().position(|alias| *alias == key) {
                return Some((group_index, alias_index + 1));
            }
        }
        None
    }

    fn finish(&mut self) {
        for (group, values) in self.groups.iter().zip(self.values.iter_mut()) {
            if let Some(value) = values.coalesce() {
                self.pending.push((group.canonical, value));
            }
        }
    }

    fn next_pending_key<K>(&mut self, seed: K) -> Result<Option<K::Value>, A::Error>
    where
        K: DeserializeSeed<'de>,
    {
        if let Some((key, value)) = self.pending.get_mut(self.pending_index) {
            self.pending_index += 1;
            self.current = Some(std::mem::take(value));
            seed.deserialize(StrDeserializer::new(key)).map(Some)
        } else {
            Ok(None)
        }
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for AliasMapAccess<'de, A> {
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        if self.current.is_some() {
            return Err(<A::Error as Error>::custom("next_key called before next_value"));
        }
        if self.pending_index < self.pending.len() {
            return self.next_pending_key(seed);
        }
        if self.done {
            return Ok(None);
        }

        loop {
            let Some(key) = self.map.next_key::<MapKey<'de>>()? else {
                self.done = true;
                self.finish();
                return self.next_pending_key(seed);
            };

            if let Some((group_index, value_index)) = self.field_index(key.as_str()) {
                let value = self.map.next_value::<Value>()?;
                self.values[group_index].stash(value_index, value);
                continue;
            }

            return match key {
                MapKey::Borrowed(key) => seed.deserialize(StrDeserializer::new(key)).map(Some),
                MapKey::Inline { ref buf, len } => {
                    let slice = &buf[..usize::from(len)];
                    let key = std::str::from_utf8(slice).map_err(Error::custom)?;
                    seed.deserialize(StrDeserializer::new(key)).map(Some)
                }
                MapKey::Owned(key) => seed.deserialize(StringDeserializer::new(key)).map(Some),
            };
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        if let Some(value) = self.current.take() {
            seed.deserialize(value.into_deserializer()).map_err(<A::Error as Error>::custom)
        } else {
            self.map.next_value_seed(seed)
        }
    }
}

/// Formats a JSON number into a stack buffer and parses it, without touching the heap.
///
/// `serde_json` renders numbers via `itoa`/`ryu`, so the longest possible output is
/// `-1.7976931348623157e-308` at 24 bytes; 32 leaves headroom. Deliberately takes
/// `&Number` rather than `impl Display` — `Display for f64` writes `f64::MIN` as 310
/// bytes of decimal expansion, which would silently truncate to `None`.
struct StackNumber {
    buf: [u8; 32],
    len: usize,
}

impl std::fmt::Write for StackNumber {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let end = self.len.checked_add(text.len()).ok_or(std::fmt::Error)?;
        self.buf.get_mut(self.len..end).ok_or(std::fmt::Error)?.copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn parse_number<T: std::str::FromStr>(number: &serde_json::Number) -> Option<T> {
    use std::fmt::Write;
    let mut out = StackNumber { buf: [0; 32], len: 0 };
    write!(out, "{number}").ok()?;
    std::str::from_utf8(out.buf.get(..out.len)?).ok()?.parse().ok()
}

fn value_to_string_array(value: &[Value]) -> Vec<Arc<str>> { value.iter().filter_map(value_to_arc_str).collect() }

fn value_to_arc_str(v: &Value) -> Option<Arc<str>> {
    match v {
        Value::Bool(value) => Some(value.to_string().intern()),
        Value::Number(value) => Some(value.to_string().intern()),
        Value::String(value) => Some(value.intern()),
        _ => None,
    }
}

pub fn string_default_on_null<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Option<String> = Option::deserialize(deserializer)?;
    Ok(value.unwrap_or_default())
}

pub fn deserialize_as_option_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Value = serde::Deserialize::deserialize(deserializer)?;

    match &value {
        Value::String(s) => Ok(Some(s.to_owned())),
        Value::Number(s) => Ok(Some(s.to_string())),
        _ => Ok(None),
    }
}

pub fn serialize_option_string_as_null_if_empty<T, S>(value: &Option<T>, serializer: S) -> Result<S::Ok, S::Error>
where
    T: AsRef<str>,
    S: serde::Serializer,
{
    match value {
        None => serializer.serialize_none(),
        Some(s) if s.as_ref().is_empty() => serializer.serialize_none(),
        Some(s) => serializer.serialize_str(s.as_ref()),
    }
}

pub fn deserialize_as_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Value = serde::Deserialize::deserialize(deserializer)?;

    match &value {
        Value::String(s) => Ok(s.clone()),
        Value::Number(s) => Ok(s.to_string()),
        Value::Null => Ok(String::new()),
        _ => Ok(value.to_string()),
    }
}

pub fn deserialize_as_string_array<'de, D>(deserializer: D) -> Result<Option<Vec<Arc<str>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(|v| match v {
        Value::String(value) => Some(vec![value.intern()]),
        Value::Array(value) => {
            let mut values = value_to_string_array(&value);
            values.shrink_to_fit();
            Some(values)
        }
        _ => None,
    })
}

pub fn deserialize_number_from_string<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: std::str::FromStr,
{
    let raw: Value = Value::deserialize(deserializer)?;

    match raw {
        // Null -> None
        Value::Null => Ok(None),

        // its a number
        Value::Number(n) => Ok(parse_number(&n)),

        // String -> extract first number
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }

            // Find first digit OR a '.' that is immediately followed by a digit;
            // include optional sign immediately before it (ignoring whitespace).
            let mut last_non_ws: Option<(usize, char)> = None;
            let mut num_pos: Option<usize> = None;
            for (i, c) in s.char_indices() {
                if c.is_ascii_digit() {
                    num_pos = Some(i);
                    break;
                }
                if c == '.' && s[i + 1..].chars().next().is_some_and(|n| n.is_ascii_digit()) {
                    num_pos = Some(i);
                    break;
                }
                if !c.is_whitespace() {
                    last_non_ws = Some((i, c));
                }
            }
            let Some(num_i) = num_pos else {
                return Ok(None);
            };

            let start = match last_non_ws {
                Some((i, '-' | '+')) => i,
                _ => num_i,
            };
            let mut it = s[start..].chars().peekable();

            // optional sign
            let mut out = String::new();
            if matches!(it.peek(), Some('-' | '+')) {
                if let Some(val) = it.next() {
                    out.push(val);
                }
                while matches!(it.peek(), Some(c) if c.is_whitespace()) {
                    it.next();
                }
            }

            // digits + optional single dot
            let mut saw_digit = false;
            let mut saw_dot = false;
            while let Some(&c) = it.peek() {
                if c.is_ascii_digit() {
                    saw_digit = true;
                    out.push(c);
                    it.next();
                    continue;
                }
                if c == '.' && !saw_dot {
                    saw_dot = true;
                    out.push(c);
                    it.next();
                    continue;
                }
                break;
            }
            if !saw_digit {
                return Ok(None);
            }

            // Try full parse; if it fails and we included '.', fall back to integer part.
            if let Ok(v) = out.parse::<T>() {
                return Ok(Some(v));
            }
            if saw_dot {
                let int_part = out.split('.').next().unwrap_or("");
                if !int_part.is_empty() && int_part != "-" && int_part != "+" {
                    if let Ok(v) = int_part.parse::<T>() {
                        return Ok(Some(v));
                    }
                }
            }
            Ok(None)
        }

        // invalid -> return None
        _ => Ok(None),
    }
}

pub fn deserialize_number_from_string_or_zero<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: std::str::FromStr + Default,
{
    match deserialize_number_from_string(deserializer) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Ok(T::default()),
        Err(e) => Err(e),
    }
}

/// Validates a catalog release year in the inclusive `1870..=2100` range, the range of `extract_year`.
#[must_use]
pub fn validate_year(year: u32) -> Option<u32> { (1870..=2100).contains(&year).then_some(year) }

/// Deserializes a lenient year from a JSON number or string, mapping `""`, `0`,
/// and values outside `1870..=2100` to `None`.
pub fn deserialize_opt_year<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(deserialize_number_from_string::<D, u32>(deserializer)?.and_then(validate_year))
}

#[inline]
pub fn bin_serialize<T>(value: &T) -> io::Result<Vec<u8>>
where
    T: serde::Serialize,
{
    let mut buf = Vec::new();
    ciborium::ser::into_writer(value, &mut buf).map_err(to_io_error)?;
    Ok(buf)
}

#[inline]
pub fn bin_deserialize<T>(value: &[u8]) -> io::Result<T>
where
    T: for<'a> serde::Deserialize<'a>,
{
    ciborium::de::from_reader(value).map_err(to_io_error)
}

pub fn u8_16_to_hex(bytes: &[u8; 16]) -> String { bytes.iter().map(|b| format!("{b:02X}")).collect() }

pub fn hex_to_u8_16(hex: &str) -> Result<[u8; 16], String> {
    if hex.len() != 32 {
        return Err("Hex string must be exactly 32 characters".into());
    }

    let mut out = [0u8; 16];

    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(chunk).map_err(|_| "Invalid UTF-8")?;
        out[i] = u8::from_str_radix(s, 16).map_err(|_| "Invalid hex")?;
    }

    Ok(out)
}

pub fn hex_to_secret<'de, D>(deserializer: D) -> Result<[u8; 16], D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = Deserialize::deserialize(deserializer)?;
    hex_to_u8_16(&s).map_err(serde::de::Error::custom)
}

pub fn secret_to_hex<S>(bytes: &[u8; 16], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&u8_16_to_hex(bytes))
}

/// Deserializes a timestamp from either a Unix timestamp (seconds) or a UTC datetime string
/// in the format "YYYY-MM-DD HH:MM:SS". Note: Datetime strings are interpreted as UTC.
pub fn deserialize_timestamp<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // - try to deserialize as seconds
    // - try to deserialize as date-time string of format like "2028-11-23 14:12:34"
    let val = Option::<Value>::deserialize(deserializer)?;
    match val {
        Some(Value::Number(n)) => n.as_i64().ok_or_else(|| serde::de::Error::custom("invalid number")).map(Some),
        Some(Value::String(s)) => parse_timestamp(&s).map_err(serde::de::Error::custom),
        Some(Value::Null) => Ok(None),
        Some(_) => Err(serde::de::Error::custom("expected number or string")),
        None => Ok(None),
    }
}

pub fn parse_timestamp(value: &str) -> Result<Option<i64>, ParseError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }

    if let Ok(ts) = value.parse::<i64>() {
        return Ok(Some(ts));
    }

    //  "YYYY-MM-DD HH:MM:SS"
    let dt = NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")?;
    let timestamp = Utc.from_utc_datetime(&dt).timestamp();
    Ok(Some(timestamp))
}

/// Serializes an `Option<String>` as a Base64-encoded, LZ4-compressed string.
///
/// - We want to avoid using `serde_json::Value` in the struct to save memory.
/// - To avoid JSON escaping issues, we store the JSON content as a string.
/// - The string is compressed using LZ4 and encoded in Base64.
/// - Works for any JSON content: strings, arrays, and objects.
/// - Empty arrays or objects are serialized as `null`.
pub fn serialize_json_as_opt_string<S>(value: &Option<Arc<str>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let s = match value {
        Some(s) => s,
        None => return serializer.serialize_none(),
    };

    let bytes = s.as_bytes();
    let compressed = lz4_flex::compress_prepend_size(bytes);
    let encoded = general_purpose::STANDARD_NO_PAD.encode(compressed);

    serializer.serialize_some(&encoded)
}

/// Deserializes an `Option<String>` from JSON.
///
/// - Accepts both compressed Base64-LZ4 strings and regular JSON strings.
/// - Returns `None` for empty arrays, empty objects, null, numbers, or booleans.
/// - Decompresses Base64-LZ4 content back into the original string.
/// - Handles arrays and objects by converting them to JSON strings if not empty.
pub fn deserialize_json_as_opt_string<'de, D>(deserializer: D) -> Result<Option<Arc<str>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt: Option<serde_json::Value> = Option::deserialize(deserializer)?;

    match opt {
        None => Ok(None),
        Some(Value::Array(arr)) if arr.is_empty() => Ok(None),
        Some(Value::Object(obj)) if obj.is_empty() => Ok(None),
        Some(Value::String(s)) => {
            if s.is_empty() {
                Ok(None)
            } else {
                let compressed = match base64::engine::general_purpose::STANDARD_NO_PAD.decode(&s) {
                    Ok(bytes) => bytes,
                    Err(_) => return Ok(Some(s.into())),
                };

                // Plain strings can accidentally be valid Base64; fall back to the raw value instead of dropping it.
                let decompressed = match lz4_flex::decompress_size_prepended(&compressed) {
                    Ok(bytes) => bytes,
                    Err(_) => return Ok(Some(s.into())),
                };

                match String::from_utf8(decompressed) {
                    Ok(text) => Ok(Some(text.into())),
                    Err(_) => Ok(Some(s.into())),
                }
            }
        }
        Some(Value::Null | Value::Number(_) | Value::Bool(_)) => Ok(None),
        Some(v) => Ok(Some(serde_json::to_string(&v).map_err(D::Error::custom)?.into())),
    }
}

/// Serialize an Option<Vec<T>> in flow-style YAML (- { key: value, ... })
pub fn serialize_option_slice_flow<T, S>(opt: &Option<Vec<T>>, serializer: S) -> Result<S::Ok, S::Error>
where
    T: serde::Serialize,
    S: serde::Serializer,
{
    match opt {
        Some(items) if !items.is_empty() => serde_saphyr::FlowSeq(items).serialize(serializer),
        _ => serializer.serialize_none(),
    }
}

/// Serialize an Option<Vec<T>> as a block sequence where each item is in flow-style
pub fn serialize_option_vec_flow_map_items<T, S>(opt: &Option<Vec<T>>, serializer: S) -> Result<S::Ok, S::Error>
where
    T: serde::Serialize,
    S: serde::Serializer,
{
    match opt {
        Some(items) if !items.is_empty() => {
            let flow_items: Vec<_> = items.iter().map(serde_saphyr::FlowMap).collect();
            flow_items.serialize(serializer)
        }
        _ => serializer.serialize_none(),
    }
}

/// Serialize a Vec<T> as a block sequence where each item is in flow-style (`- { key: value, ... }`).
pub fn serialize_vec_flow_map_items<T, S>(items: &[T], serializer: S) -> Result<S::Ok, S::Error>
where
    T: serde::Serialize,
    S: serde::Serializer,
{
    let flow_items: Vec<_> = items.iter().map(serde_saphyr::FlowMap).collect();
    flow_items.serialize(serializer)
}

pub fn serialize_number_as_string<N, S>(value: &N, serializer: S) -> Result<S::Ok, S::Error>
where
    N: std::fmt::Display,
    S: Serializer,
{
    serializer.serialize_str(&value.to_string())
}

/// Serde support for `XtreamCluster` fields.
/// Serializes as string (e.g., "live", "video", "series") and deserializes via `FromStr`.
pub mod xtream_cluster_serde {
    use crate::model::XtreamCluster;
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    use std::str::FromStr;

    pub fn serialize<S>(value: &XtreamCluster, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(value.as_str())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<XtreamCluster, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        XtreamCluster::from_str(&raw).map_err(D::Error::custom)
    }
}

pub fn serialize_as_base64_padded<S>(value: &String, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    // the xtream api uses padding!
    let encoded = general_purpose::STANDARD.encode(value.as_bytes());
    serializer.serialize_str(&encoded)
}

#[cfg(test)]
mod tests {
    use super::{deserialize_coalescing_aliases, parse_number, AliasGroup};
    use serde::Deserialize;
    use serde_json::Number;

    #[derive(Debug, Deserialize, PartialEq)]
    struct CoalesceTarget {
        #[serde(default)]
        tmdb: Option<u32>,
        #[serde(default)]
        release_date: Option<String>,
        #[serde(default)]
        this_is_a_very_long_passthrough_key_exceeding_32_bytes: Option<String>,
    }

    const COALESCE_ALIASES: &[AliasGroup] = &[
        AliasGroup { canonical: "tmdb", aliases: &["tmdb_id"] },
        AliasGroup { canonical: "release_date", aliases: &["releaseDate", "releasedate"] },
    ];

    fn coalesce_target<'de, D>(deserializer: D) -> Result<CoalesceTarget, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserialize_coalescing_aliases(deserializer, COALESCE_ALIASES)
    }

    #[test]
    fn coalescing_prefers_canonical_values_regardless_of_alias_order() {
        let mut deserializer = serde_json::Deserializer::from_str(
            r#"{"tmdb_id":456,"tmdb":123,"releasedate":"lower","releaseDate":"camel","release_date":"canonical"}"#,
        );
        let value = coalesce_target(&mut deserializer).expect("coalesced decode");
        assert_eq!(value.tmdb, Some(123));
        assert_eq!(value.release_date.as_deref(), Some("canonical"));
    }

    #[test]
    fn coalescing_falls_back_when_canonical_value_is_null_empty_or_whitespace() {
        let mut deserializer = serde_json::Deserializer::from_str(
            r#"{"tmdb":null,"tmdb_id":456,"release_date":"   ","releasedate":"2020-05-01"}"#,
        );
        let value = coalesce_target(&mut deserializer).expect("coalesced decode");
        assert_eq!(value.tmdb, Some(456));
        assert_eq!(value.release_date.as_deref(), Some("2020-05-01"));
    }

    #[test]
    fn coalescing_skips_null_or_whitespace_alias_before_a_valid_alias() {
        let mut deserializer =
            serde_json::Deserializer::from_str(r#"{"releaseDate":" \t ","releasedate":"2020-05-01"}"#);
        let value = coalesce_target(&mut deserializer).expect("coalesced decode");
        assert_eq!(value.release_date.as_deref(), Some("2020-05-01"));
    }

    #[test]
    fn coalescing_does_not_overwrite_populated_slot_with_duplicate_empty_key() {
        let mut deserializer =
            serde_json::Deserializer::from_str(r#"{"releaseDate":"2020-05-01","releaseDate":"","release_date":"   "}"#);
        let value = coalesce_target(&mut deserializer).expect("coalesced decode");
        assert_eq!(value.release_date.as_deref(), Some("2020-05-01"));
    }

    #[test]
    fn coalescing_streams_from_reader_with_short_and_long_keys() {
        let payload = br#"{"tmdb_id":789,"releaseDate":"2022-07-01","this_is_a_very_long_passthrough_key_exceeding_32_bytes":"ok"}"#;
        let mut deserializer = serde_json::Deserializer::from_reader(payload.as_slice());
        let value = coalesce_target(&mut deserializer).expect("streaming coalesced decode");
        assert_eq!(value.tmdb, Some(789));
        assert_eq!(value.release_date.as_deref(), Some("2022-07-01"));
        assert_eq!(value.this_is_a_very_long_passthrough_key_exceeding_32_bytes.as_deref(), Some("ok"));
    }

    #[test]
    fn coalescing_treats_non_scalar_containers_and_booleans_as_missing() {
        for missing in ["[]", "{}", "false", "true"] {
            let alone = format!(r#"{{"tmdb":{missing},"release_date":{missing}}}"#);
            let mut deserializer = serde_json::Deserializer::from_str(&alone);
            let value = coalesce_target(&mut deserializer).expect("missing non-scalar values decode to None");
            assert_eq!(value.tmdb, None);
            assert_eq!(value.release_date, None);

            let with_fallback =
                format!(r#"{{"tmdb":{missing},"tmdb_id":456,"release_date":{missing},"releaseDate":"2023-08-01"}}"#);
            let mut deserializer = serde_json::Deserializer::from_str(&with_fallback);
            let fallback_value = coalesce_target(&mut deserializer).expect("fallback after non-scalar decodes");
            assert_eq!(fallback_value.tmdb, Some(456));
            assert_eq!(fallback_value.release_date.as_deref(), Some("2023-08-01"));
        }
    }

    /// The stack buffer must hold every number `serde_json` can render. If a future
    /// `serde_json` bump changes the float formatting, this fails instead of silently
    /// turning large values into `None`.
    #[test]
    fn parse_number_matches_to_string_roundtrip_at_the_extremes() {
        for value in [0u64, 1, 42, u64::from(u32::MAX), u64::MAX] {
            let number = Number::from(value);
            assert_eq!(parse_number::<u64>(&number), number.to_string().parse().ok(), "u64 {value}");
        }
        for value in [i64::MIN, -1, 0, i64::MAX] {
            let number = Number::from(value);
            assert_eq!(parse_number::<i64>(&number), number.to_string().parse().ok(), "i64 {value}");
        }
        for value in [f64::MIN, -f64::MIN_POSITIVE, -0.5, 0.0, 4.7, f64::MAX] {
            let Some(number) = Number::from_f64(value) else {
                panic!("{value} is not representable as a JSON number");
            };
            assert_eq!(parse_number::<f64>(&number), number.to_string().parse().ok(), "f64 {value}");
        }
    }

    #[test]
    fn parse_number_returns_none_instead_of_panicking_on_type_mismatch() {
        assert_eq!(parse_number::<u32>(&Number::from(-1i64)), None);
    }
}
