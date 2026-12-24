//! Moves the EPG sources that are defined inside inputs into `epg_sources` and leaves links behind.

use super::{EpgSourceDto, EpgSourceTypeDto, NamedEpgSourceDto, AUTO_URL};
use crate::model::SourcesConfigDto;
use std::collections::HashSet;

impl SourcesConfigDto {
    /// Gives every EPG source that is defined in an input a name in `epg_sources`. Inputs with the same source share
    /// one entry, an `auto` source keeps its input as account. Returns whether anything was moved.
    ///
    /// `is_auto` tells whether an address means `auto`. An env reference that means `auto` stays in its input: moved,
    /// it would need an account that is wrong as soon as the variable names a real address.
    pub fn move_epg_sources(&mut self, is_auto: impl Fn(&str) -> bool) -> bool {
        let mut named = self.epg_sources.take().unwrap_or_default();
        let mut is_moved = false;
        // Libraries have no guide, their epg block is ignored.
        for input in self.inputs.iter_mut().filter(|input| !input.input_type.is_library()) {
            let Some(sources) = input.epg.as_mut().and_then(|epg| epg.sources.as_mut()) else { continue };
            let linked: HashSet<String> = sources.iter().filter_map(|s| s.link_name().map(str::to_string)).collect();
            // The same source twice in one input is loaded once, so both get the same link.
            let mut moved: Vec<(String, String)> = Vec::new();
            for source in sources.iter_mut() {
                if source.link_name().is_some() || source.url.trim().is_empty() {
                    continue;
                }
                let is_auto = is_auto(source.url.trim());
                if is_auto && !source.url.trim().eq_ignore_ascii_case(AUTO_URL) {
                    continue;
                }
                let account =
                    (source.source_type == EpgSourceTypeDto::Xmltv && is_auto).then(|| input.name.trim().to_string());
                let entry = named_source(source, account);
                let identity = EpgSourceDto { url: entry.url.clone(), ..source.clone() }.source_identity();
                let known = moved.iter().find(|(moved, _)| *moved == identity).map(|(_, name)| name.clone());
                let name = known.unwrap_or_else(|| {
                    let existing = named.iter().find(|other| {
                        let name = other.name.trim();
                        !linked.contains(name) && NamedEpgSourceDto { name: String::new(), ..(*other).clone() } == entry
                    });
                    let name =
                        existing.map_or_else(|| free_name(&entry, &named), |other| other.name.trim().to_string());
                    if existing.is_none() {
                        named.push(NamedEpgSourceDto { name: name.clone(), ..entry });
                    }
                    moved.push((identity, name.clone()));
                    name
                });
                *source = EpgSourceDto {
                    source: Some(name),
                    priority: source.priority,
                    logo_override: source.logo_override,
                    ..EpgSourceDto::default()
                };
                is_moved = true;
            }
        }
        self.epg_sources = (!named.is_empty()).then_some(named);
        is_moved
    }
}

/// The settings of `source` without a name.
fn named_source(source: &EpgSourceDto, account: Option<String>) -> NamedEpgSourceDto {
    let url = if account.is_some() { AUTO_URL } else { source.url.trim() };
    NamedEpgSourceDto {
        source_type: source.source_type,
        url: url.to_string(),
        input: account,
        channel_id: source.channel_id.clone(),
        channel_title: source.channel_title.clone(),
        match_names: source.match_names.clone(),
        ics: source.ics.clone(),
        cache_duration: source.cache_duration.clone(),
        ..NamedEpgSourceDto::default()
    }
}

fn free_name(source: &NamedEpgSourceDto, named: &[NamedEpgSourceDto]) -> String {
    let base = source.input.as_ref().map_or_else(|| name_from_url(&source.url), |input| format!("{input}_epg"));
    let mut name = base.clone();
    let mut counter = 1;
    while named.iter().any(|other| other.name.trim() == name) {
        counter += 1;
        name = format!("{base}_{counter}");
    }
    name
}

/// The host of a URL or the file name of a path. Never the credentials, a name shows up in the status page.
fn name_from_url(url: &str) -> String {
    let name = if let Some((_, rest)) = url.split_once("://").filter(|(scheme, _)| *scheme != "file") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        host.split(':').next().unwrap_or_default()
    } else {
        // The value behind an env reference can be the start of an address, the rest then holds its credentials.
        let path = if url.contains("${") { "" } else { url };
        let path = path.split(['?', '#']).next().unwrap_or_default();
        path.rsplit(['/', '\\']).next().unwrap_or_default()
    };
    if name.is_empty() || name.contains("${") { "epg" } else { name }.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(yaml: &str) -> (SourcesConfigDto, bool) {
        let mut sources: SourcesConfigDto = crate::utils::yaml_from_str(yaml).expect("sources");
        let is_moved = sources.move_epg_sources(|url| url.eq_ignore_ascii_case("auto") || url == "${env:AUTO}");
        (sources, is_moved)
    }

    fn links(sources: &SourcesConfigDto, input: usize) -> Vec<(&str, i16, bool)> {
        let epg = sources.inputs[input].epg.as_ref().expect("epg");
        let sources = epg.sources.as_ref().expect("sources");
        sources.iter().map(|s| (s.link_name().unwrap_or("-"), s.priority, s.logo_override)).collect()
    }

    #[test]
    fn equal_sources_share_an_entry_and_auto_keeps_its_account() {
        let (sources, is_moved) = moved(
            r#"
epg_sources:
  - {name: guide.invalid, url: "http://other.invalid/x.xml"}
inputs:
  - name: a
    type: xtream
    epg:
      sources:
        - {url: Auto, priority: -2, logo_override: true}
        - {url: "http://user:secret@guide.invalid:8080/x.xml?token=t"}
  - name: b
    type: xtream
    epg:
      sources:
        - {url: "${env:AUTO}"}
        - {url: "http://user:secret@guide.invalid:8080/x.xml?token=t", priority: 3}
        - {url: "http://user:secret@guide.invalid:8080/x.xml?token=t", cache_duration: 1h}
        - {url: "${env:GUIDE}"}
        - {source: guide.invalid}
sources: []
"#,
        );
        assert!(is_moved);
        assert_eq!(links(&sources, 0), [("a_epg", -2, true), ("guide.invalid_2", 0, false)]);
        assert_eq!(
            links(&sources, 1),
            [
                ("-", 0, false),
                ("guide.invalid_2", 3, false),
                ("guide.invalid_2", 0, false),
                ("epg", 0, false),
                ("guide.invalid", 0, false)
            ]
        );
        let entries: Vec<_> = sources.epg_sources.as_ref().expect("entries").iter().collect();
        let entries: Vec<_> = entries.iter().map(|s| (s.name.as_str(), s.url.as_str(), s.input.as_deref())).collect();
        assert_eq!(
            entries,
            [
                ("guide.invalid", "http://other.invalid/x.xml", None),
                ("a_epg", "auto", Some("a")),
                ("guide.invalid_2", "http://user:secret@guide.invalid:8080/x.xml?token=t", None),
                ("epg", "${env:GUIDE}", None),
            ]
        );
        let mut again = sources.clone();
        assert!(!again.move_epg_sources(|url| url.eq_ignore_ascii_case("auto") || url == "${env:AUTO}"));
        assert_eq!(again, sources);
    }

    #[test]
    fn a_name_never_holds_a_part_of_the_credentials() {
        for (url, name) in [
            ("${env:BASE}/xmltv.php?username=user&password=secret", "epg"),
            ("${env:BASE}/user/secret", "epg"),
            ("http://${env:HOST}/x.xml?token=secret", "epg"),
            ("portal.invalid/xmltv.php?username=user&password=secret", "xmltv.php"),
            ("http://user:secret@portal.invalid:80/x.xml", "portal.invalid"),
            ("file:///data/guide.xml", "guide.xml"),
        ] {
            assert_eq!(name_from_url(url), name, "{url}");
        }
    }

    #[test]
    fn a_source_that_is_also_linked_stays_a_second_source() {
        let (sources, _) = moved(
            r"
epg_sources:
  - {name: guide, url: /data/guide.xml}
inputs:
  - {name: a, type: m3u, epg: {sources: [{source: guide}, {url: /data/guide.xml, priority: 2}]}}
  - {name: b, type: m3u, epg: {sources: [{url: /data/guide.xml}]}}
sources: []
",
        );
        assert_eq!(links(&sources, 0), [("guide", 0, false), ("guide.xml", 2, false)]);
        assert_eq!(links(&sources, 1), [("guide", 0, false)]);
    }

    #[test]
    fn nothing_moves_out_of_a_library() {
        let yaml = "inputs:\n  - {name: a, type: library, epg: {sources: [{url: auto}]}}\nsources: []\n";
        let (sources, is_moved) = moved(yaml);
        assert!(!is_moved);
        assert_eq!(sources, crate::utils::yaml_from_str::<SourcesConfigDto>(yaml).expect("sources"));
    }
}
