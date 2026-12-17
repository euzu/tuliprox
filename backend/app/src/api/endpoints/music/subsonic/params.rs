//! Request parameters for one /rest call.
//!
//! Query and POST form values are merged into one ordered list. Repeated
//! keys keep every value, so handlers can read all of them or just the
//! first one.

#[derive(Debug, Clone, Default)]
pub struct SubsonicParams {
    pairs: Vec<(String, String)>,
}

impl SubsonicParams {
    pub fn from_query_and_body(query: Option<&str>, body: Option<&str>) -> Self {
        let mut pairs = Vec::new();
        if let Some(query) = query {
            pairs.extend(url::form_urlencoded::parse(query.as_bytes()).into_owned());
        }
        if let Some(body) = body {
            pairs.extend(url::form_urlencoded::parse(body.as_bytes()).into_owned());
        }
        Self { pairs }
    }

    /// The first value for `name`, if the key was sent at all.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.pairs.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    /// Whether `name` was sent, even with an empty value.
    pub fn has(&self, name: &str) -> bool { self.pairs.iter().any(|(key, _)| key == name) }

    /// Whether `name` was sent with a non-empty value.
    pub fn provided(&self, name: &str) -> bool { self.get(name).is_some_and(|value| !value.is_empty()) }

    /// Every value for `name`, in sending order.
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        self.pairs.iter().filter(|(key, _)| key == name).map(|(_, value)| value.as_str()).collect()
    }

    pub fn get_i64(&self, name: &str) -> Option<i64> { self.get(name).and_then(|value| value.parse().ok()) }
}

#[cfg(test)]
mod tests {
    use super::SubsonicParams;

    #[test]
    fn repeated_keys_keep_all_values() {
        let params = SubsonicParams::from_query_and_body(Some("id=1&u=alice&id=2"), Some("id=3&f=json"));
        assert_eq!(params.get_all("id"), vec!["1", "2", "3"]);
        assert_eq!(params.get("id"), Some("1"));
        assert_eq!(params.get("f"), Some("json"));
    }

    #[test]
    fn decoding_and_presence() {
        let params = SubsonicParams::from_query_and_body(Some("p=enc%3A61+62&empty=&n=42"), None);
        assert_eq!(params.get("p"), Some("enc:61 62"));
        assert!(params.has("empty"));
        assert!(!params.provided("empty"));
        assert!(params.provided("p"));
        assert_eq!(params.get_i64("n"), Some(42));
        assert_eq!(params.get_i64("missing"), None);
    }
}
