//! The wires between EPG source blocks and inputs. The link in the input is the only stored state; the connections
//! on the canvas are derived from it, so both can never disagree.

use super::editor_model::{Block, BlockId, BlockInstance, BlockType, Connection};
use shared::model::{ConfigInputDto, EpgConfigDto, EpgSourceDto, InputType, NamedEpgSourceDto, SourcesConfigDto};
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

/// Points `auto` sources of the input `old_name` to `new_name`.
pub(crate) fn rename_epg_account(block: &mut Block, old_name: &str, new_name: &str) {
    if let BlockInstance::EpgSource(source) = &mut block.instance {
        if source.input.as_deref().is_some_and(|input| input.trim() == old_name) {
            Rc::make_mut(source).input = Some(new_name.to_string());
        }
    }
}

/// The EPG sources that lose their account when the blocks `deleted` go away.
pub(crate) fn epg_sources_without_account(blocks: &[Block], deleted: &[BlockId]) -> Vec<String> {
    let is_deleted_input = |name: &str| {
        blocks.iter().any(|block| {
            deleted.contains(&block.id)
                && matches!(&block.instance, BlockInstance::Input(input) if input.name.trim() == name)
        })
    };
    let sources = blocks.iter().filter(|block| !deleted.contains(&block.id));
    let affected = sources.filter_map(|block| match &block.instance {
        BlockInstance::EpgSource(source) => {
            source.input.as_deref().filter(|input| is_deleted_input(input.trim())).map(|_| source.name.clone())
        }
        _ => None,
    });
    affected.collect()
}

/// The inputs whose account can deliver an `auto` guide.
pub(crate) fn epg_accounts(blocks: &[Block]) -> Vec<String> {
    let inputs = blocks.iter().filter_map(|block| match &block.instance {
        BlockInstance::Input(input) if !input.input_type.is_library() && input.input_type != InputType::Plugin => {
            Some(input.name.trim())
        }
        _ => None,
    });
    inputs.filter(|name| !name.is_empty()).map(ToString::to_string).collect()
}

/// Moves sources that are defined inside the input blocks to `named`, which then holds every EPG source.
pub(crate) fn move_epg_sources(blocks: &mut [Block], named: Option<Vec<NamedEpgSourceDto>>) -> Vec<NamedEpgSourceDto> {
    let mut inputs: Vec<_> = blocks
        .iter_mut()
        .filter_map(|block| match &mut block.instance {
            BlockInstance::Input(input) => Some(input),
            _ => None,
        })
        .collect();
    let mut sources = SourcesConfigDto {
        epg_sources: named,
        inputs: inputs.iter().map(|input| input.as_ref().clone()).collect(),
        ..SourcesConfigDto::default()
    };
    if sources.move_epg_sources(|url| url.eq_ignore_ascii_case("auto")) {
        for (input, moved) in inputs.iter_mut().zip(sources.inputs) {
            **input = Rc::new(moved);
        }
    }
    sources.epg_sources.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::EpgSmartMatchConfigDto;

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
    fn sources_inside_inputs_become_blocks_of_their_own() {
        let mut blocks = vec![input_block(1), input_block(2)];
        for (block, name) in blocks.iter_mut().zip(["one", "two"]) {
            change_input(block, |input| {
                input.name = name.into();
                let source = |url: &str| EpgSourceDto { url: url.into(), priority: 2, ..EpgSourceDto::default() };
                let sources = Some(vec![source("auto"), source("/data/guide.xml")]);
                input.epg = Some(EpgConfigDto { sources, ..EpgConfigDto::default() });
            });
        }
        let named = move_epg_sources(&mut blocks, None);
        let entries: Vec<_> = named.iter().map(|s| (s.name.as_str(), s.url.as_str(), s.input.as_deref())).collect();
        assert_eq!(
            entries,
            [
                ("one_epg", "auto", Some("one")),
                ("guide.xml", "/data/guide.xml", None),
                ("two_epg", "auto", Some("two"))
            ]
        );
        assert_eq!(links_of(input(&blocks[1])).collect::<Vec<_>>(), ["two_epg", "guide.xml"]);
        assert_eq!(input(&blocks[1]).epg.as_ref().unwrap().sources.as_ref().unwrap()[0].priority, 2);
    }

    #[test]
    fn libraries_and_plugins_have_no_account() {
        let mut blocks = vec![input_block(1), plugin_input_block(2), input_block(3), epg_block(4, "guide")];
        for (block, name) in blocks.iter_mut().zip(["one", "plugin", "files"]) {
            change_input(block, |input| input.name = name.into());
        }
        change_input(&mut blocks[2], |input| input.input_type = InputType::Library);
        assert_eq!(epg_accounts(&blocks), ["one"]);
    }
}
