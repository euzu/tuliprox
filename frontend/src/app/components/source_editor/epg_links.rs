//! The wires between EPG source blocks and inputs. The link in the input is the only stored state; the connections
//! on the canvas are derived from it, so both can never disagree.

use super::editor_model::{Block, BlockInstance, BlockType, Connection};
use shared::model::{ConfigInputDto, EpgConfigDto, EpgSourceDto, NamedEpgSourceDto};
use std::{collections::HashSet, rc::Rc};

pub(crate) fn epg_source_name(block: &Block) -> Option<&str> {
    match &block.instance {
        BlockInstance::EpgSource(source) => Some(source.name.trim()).filter(|name| !name.is_empty()),
        _ => None,
    }
}

fn links_of(input: &ConfigInputDto) -> impl Iterator<Item = &str> {
    input.epg.iter().flat_map(|epg| epg.sources.iter().flatten()).filter_map(EpgSourceDto::link_name)
}

/// Rebuilds the connections that start at an EPG source block.
pub(crate) fn sync_epg_connections(blocks: &[Block], connections: &mut Vec<Connection>) {
    let is_epg_source = |id| blocks.iter().any(|block| block.id == id && block.block_type == BlockType::EpgSource);
    connections.retain(|connection| !is_epg_source(connection.from));
    let mut known = HashSet::new();
    for block in blocks {
        let BlockInstance::Input(input) = &block.instance else { continue };
        if !block.block_type.accepts_epg_source() {
            continue;
        }
        for name in links_of(input) {
            let Some(source) = blocks.iter().find(|source| epg_source_name(source) == Some(name)) else { continue };
            if known.insert((source.id, block.id)) {
                connections.push(Connection { from: source.id, to: block.id });
            }
        }
    }
}

fn change_input(block: &mut Block, change: impl FnOnce(&mut ConfigInputDto)) {
    if let BlockInstance::Input(input) = &mut block.instance {
        change(Rc::make_mut(input));
    }
}

pub(crate) fn add_link(block: &mut Block, name: &str) {
    change_input(block, |input| {
        let sources = input.epg.get_or_insert_with(EpgConfigDto::default).sources.get_or_insert_with(Vec::new);
        sources.push(EpgSourceDto { source: Some(name.to_string()), ..EpgSourceDto::default() });
    });
}

pub(crate) fn remove_link(block: &mut Block, name: &str) {
    let is_linked = matches!(&block.instance, BlockInstance::Input(input) if links_of(input).any(|link| link == name));
    if !is_linked {
        return;
    }
    change_input(block, |input| {
        let Some(epg) = input.epg.as_mut() else { return };
        if let Some(sources) = epg.sources.as_mut() {
            sources.retain(|source| source.link_name() != Some(name));
            if sources.is_empty() {
                epg.sources = None;
            }
        }
        if epg.sources.is_none() && epg.smart_match.is_none() {
            input.epg = None;
        }
    });
}

pub(crate) fn rename_link(block: &mut Block, old_name: &str, new_name: &str) {
    let is_linked =
        matches!(&block.instance, BlockInstance::Input(input) if links_of(input).any(|link| link == old_name));
    if !is_linked {
        return;
    }
    change_input(block, |input| {
        for source in input.epg.iter_mut().flat_map(|epg| epg.sources.iter_mut().flatten()) {
            if source.link_name() == Some(old_name) {
                source.source = Some(new_name.to_string());
            }
        }
    });
}

/// Moves the settings of a source of one input into a named source. `None` for a link and for sources that only make
/// sense inside the input. The second value is the link that replaces the source.
pub(crate) fn share_source(source: &EpgSourceDto, taken: &[String]) -> Option<(NamedEpgSourceDto, EpgSourceDto)> {
    let url = source.url.trim();
    if source.link_name().is_some() || url.is_empty() || url.eq_ignore_ascii_case("auto") {
        return None;
    }
    let base = name_from_url(url);
    let name = std::iter::once(base.clone())
        .chain((2..=taken.len() + 1).map(|counter| format!("{base}_{counter}")))
        .find(|name| !taken.contains(name))?;
    let link = EpgSourceDto {
        source: Some(name.clone()),
        priority: source.priority,
        logo_override: source.logo_override,
        ..EpgSourceDto::default()
    };
    let named = NamedEpgSourceDto {
        name,
        source_type: source.source_type,
        url: url.to_string(),
        channel_id: source.channel_id.clone(),
        channel_title: source.channel_title.clone(),
        match_names: source.match_names.clone(),
        ics: source.ics.clone(),
        cache_duration: source.cache_duration.clone(),
    };
    Some((named, link))
}

/// The host of a URL or the file name of a path. Never the credentials, a name shows up in the status page.
fn name_from_url(url: &str) -> String {
    let name = if let Some((_, rest)) = url.split_once("://").filter(|(scheme, _)| *scheme != "file") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        host.split(':').next().unwrap_or_default()
    } else {
        url.rsplit(['/', '\\']).next().unwrap_or_default()
    };
    if name.is_empty() {
        "epg".to_string()
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{EpgSmartMatchConfigDto, InputType};

    fn epg_block(id: u16, name: &str) -> Block {
        let source = NamedEpgSourceDto { name: name.to_string(), ..NamedEpgSourceDto::default() };
        Block {
            id,
            block_type: BlockType::EpgSource,
            position: (0.0, 0.0),
            instance: BlockInstance::EpgSource(Rc::new(source)),
        }
    }

    fn input_block(id: u16) -> Block {
        Block {
            id,
            block_type: BlockType::InputXtream,
            position: (0.0, 0.0),
            instance: BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::Xtream))),
        }
    }

    fn plugin_input_block(id: u16) -> Block {
        Block {
            id,
            block_type: BlockType::InputPlugin,
            position: (0.0, 0.0),
            instance: BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::Plugin))),
        }
    }

    fn input(block: &Block) -> &ConfigInputDto {
        match &block.instance {
            BlockInstance::Input(input) => input,
            _ => panic!("not an input"),
        }
    }

    #[test]
    fn connections_follow_the_links_of_the_inputs() {
        let mut blocks = vec![epg_block(1, "guide"), epg_block(2, "sport"), input_block(3), input_block(4)];
        let target = Connection { from: 3, to: 9 };
        let mut connections = vec![target.clone(), Connection { from: 2, to: 3 }];
        add_link(&mut blocks[2], "guide");
        add_link(&mut blocks[3], "guide");
        add_link(&mut blocks[3], "unknown");
        sync_epg_connections(&blocks, &mut connections);
        let expected = vec![target, Connection { from: 1, to: 3 }, Connection { from: 1, to: 4 }];
        assert_eq!(connections, expected);
        sync_epg_connections(&blocks, &mut connections);
        assert_eq!(connections, expected);
    }

    #[test]
    fn a_plugin_input_shows_and_follows_its_named_guide_links() {
        assert!(BlockType::InputPlugin.accepts_epg_source());
        assert!(BlockType::InputPlugin.has_input_port());
        let mut blocks = vec![epg_block(1, "guide"), plugin_input_block(2)];
        add_link(&mut blocks[1], "guide");
        let mut connections = Vec::new();
        sync_epg_connections(&blocks, &mut connections);
        assert_eq!(connections, vec![Connection { from: 1, to: 2 }]);
    }

    #[test]
    fn removing_the_last_link_leaves_no_empty_epg_block() {
        let mut block = input_block(1);
        add_link(&mut block, "guide");
        remove_link(&mut block, "other");
        assert_eq!(links_of(input(&block)).collect::<Vec<_>>(), ["guide"]);
        remove_link(&mut block, "guide");
        assert_eq!(input(&block).epg, None);

        add_link(&mut block, "guide");
        change_input(&mut block, |input| {
            input.epg.as_mut().unwrap().smart_match = Some(EpgSmartMatchConfigDto::default());
        });
        remove_link(&mut block, "guide");
        let epg = input(&block).epg.as_ref().unwrap();
        assert!(epg.sources.is_none() && epg.smart_match.is_some());
    }

    #[test]
    fn a_rename_keeps_priority_and_order() {
        let mut block = input_block(1);
        add_link(&mut block, "guide");
        add_link(&mut block, "sport");
        change_input(&mut block, |input| input.epg.as_mut().unwrap().sources.as_mut().unwrap()[0].priority = -3);
        rename_link(&mut block, "guide", "main");
        assert_eq!(links_of(input(&block)).collect::<Vec<_>>(), ["main", "sport"]);
        assert_eq!(input(&block).epg.as_ref().unwrap().sources.as_ref().unwrap()[0].priority, -3);
    }

    #[test]
    fn sharing_moves_the_settings_and_leaves_a_link() {
        let source = EpgSourceDto {
            url: "https://user:secret@guide.example:8080/x.xml?token=1".to_string(),
            priority: 4,
            logo_override: true,
            cache_duration: Some("12h".to_string()),
            ..EpgSourceDto::default()
        };
        let (named, link) = share_source(&source, &["guide.example".to_string()]).unwrap();
        assert_eq!(named.name, "guide.example_2");
        assert_eq!((named.url.as_str(), named.cache_duration.as_deref()), (source.url.as_str(), Some("12h")));
        let expected = EpgSourceDto {
            source: Some("guide.example_2".to_string()),
            priority: 4,
            logo_override: true,
            ..EpgSourceDto::default()
        };
        assert_eq!(link, expected);
        assert!(share_source(&link, &[]).is_none());
        assert!(share_source(&EpgSourceDto { url: " Auto ".to_string(), ..EpgSourceDto::default() }, &[]).is_none());
    }

    #[test]
    fn names_come_from_the_host_or_the_file() {
        assert_eq!(name_from_url("provider://main/xmltv.php"), "main");
        assert_eq!(name_from_url("/data/epg/guide.xml"), "guide.xml");
        assert_eq!(name_from_url("file:///data/epg/guide.xml"), "guide.xml");
        assert_eq!(name_from_url("https:///x"), "epg");
    }
}
