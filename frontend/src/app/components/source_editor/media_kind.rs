//! The media fit of one target in the source editor: which inputs it
//! reads decides which outputs it may carry. `music_library` feeds
//! Subsonic only, `music_radio` feeds Subsonic and IPTV, and every other
//! input feeds IPTV only. The warning keys name the same rule the backend
//! validation enforces in `shared::model::output_media_violation`.

use super::editor_model::{Block, BlockInstance, BlockType, Connection};
use shared::model::{output_media_violation, InputType, OutputMediaViolation, TargetOutputDto};

pub const WARNING_SUBSONIC_NEEDS_MUSIC_INPUT: &str = "SOURCE_EDITOR.OUTPUT_SUBSONIC_NEEDS_MUSIC_INPUT";
pub const WARNING_IPTV_NEEDS_NON_MUSIC_INPUT: &str = "SOURCE_EDITOR.OUTPUT_IPTV_NEEDS_NON_MUSIC_INPUT";
pub const WARNING_MULTIPLE_SUBSONIC_OUTPUTS: &str = "SOURCE_EDITOR.OUTPUT_MULTIPLE_SUBSONIC_OUTPUTS";
pub const TOAST_SUBSONIC_AUTO_UNLINKED: &str = "SOURCE_EDITOR.OUTPUT_SUBSONIC_AUTO_UNLINKED";
pub const TOAST_IPTV_AUTO_UNLINKED: &str = "SOURCE_EDITOR.OUTPUT_IPTV_AUTO_UNLINKED";
pub const TOAST_MULTIPLE_SUBSONIC_AUTO_UNLINKED: &str = "SOURCE_EDITOR.OUTPUT_MULTIPLE_SUBSONIC_AUTO_UNLINKED";

/// The input media of one target, by which output worlds its inputs feed:
/// no inputs, Subsonic only, IPTV only, or both. Staged inputs never
/// reach a source, so they do not count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TargetMediaKind {
    #[default]
    None,
    MusicOnly,
    IptvOnly,
    Mixed,
}

/// Classifies input types into the media kind of their target.
#[must_use]
pub fn classify_input_types(input_types: &[InputType]) -> TargetMediaKind {
    let feeds_subsonic = input_types.iter().any(|input_type| input_type.feeds_subsonic());
    let feeds_iptv = input_types.iter().any(|input_type| input_type.feeds_iptv());
    match (feeds_subsonic, feeds_iptv) {
        (false, false) => TargetMediaKind::None,
        (true, false) => TargetMediaKind::MusicOnly,
        (false, true) => TargetMediaKind::IptvOnly,
        (true, true) => TargetMediaKind::Mixed,
    }
}

/// The input types connected to one target block, staged inputs excluded.
pub(crate) fn target_input_types(blocks: &[Block], connections: &[Connection], target_id: u16) -> Vec<InputType> {
    connections
        .iter()
        .filter(|connection| connection.to == target_id)
        .filter_map(|connection| blocks.iter().find(|block| block.id == connection.from))
        .filter(|block| block.block_type.is_input() && !matches!(block.block_type, BlockType::InputStaged))
        .filter_map(|block| match &block.instance {
            BlockInstance::Input(input) => Some(input.input_type),
            _ => None,
        })
        .collect()
}

/// The media kind of one target block from its connected inputs.
#[must_use]
pub fn target_media_kind(blocks: &[Block], connections: &[Connection], target_id: u16) -> TargetMediaKind {
    classify_input_types(&target_input_types(blocks, connections, target_id))
}

/// Whether one target reads only inputs that feed Subsonic and no IPTV
/// output (`music_library` inputs only).
#[must_use]
pub fn target_is_music_only(blocks: &[Block], connections: &[Connection], target_id: u16) -> bool {
    target_media_kind(blocks, connections, target_id) == TargetMediaKind::MusicOnly
}

/// Whether an output block fits the media kind: a Subsonic-only target
/// takes only `subsonic` (and plugin) outputs, an IPTV-only target has
/// no `subsonic` choice, and mixed or input-less targets take all. The
/// connection itself is gated again by `can_connect`.
#[must_use]
pub fn output_block_allowed(kind: TargetMediaKind, block_type: BlockType) -> bool {
    match block_type {
        BlockType::OutputSubsonic => kind != TargetMediaKind::IptvOnly,
        BlockType::OutputXtream
        | BlockType::OutputM3u
        | BlockType::OutputStrm
        | BlockType::OutputHdHomeRun
        | BlockType::OutputStremio => kind != TargetMediaKind::MusicOnly,
        BlockType::OutputPlugin => true,
        _ => false,
    }
}

fn violation_key(violation: OutputMediaViolation) -> &'static str {
    match violation {
        OutputMediaViolation::SubsonicWithoutMusicInput => WARNING_SUBSONIC_NEEDS_MUSIC_INPUT,
        OutputMediaViolation::IptvOutputOnMusicOnly(_) => WARNING_IPTV_NEEDS_NON_MUSIC_INPUT,
        OutputMediaViolation::MultipleSubsonicOutputs => WARNING_MULTIPLE_SUBSONIC_OUTPUTS,
    }
}

/// One target-to-output connection the media rule no longer allows after
/// the inputs of its target changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoUnlinkedOutput {
    pub target_name: String,
    pub output_id: u16,
    pub violation: OutputMediaViolation,
}

/// Removes the target-to-output connections of one target that no longer
/// fit its current inputs and returns what was removed. Output blocks
/// stay on the canvas. Of two `subsonic` outputs the first connected one
/// stays and the later ones go.
#[must_use = "the removed connections need a user-visible note"]
pub fn auto_unlink_target_outputs(
    blocks: &[Block],
    connections: &mut Vec<Connection>,
    target_id: u16,
) -> Vec<AutoUnlinkedOutput> {
    let Some(target_block) =
        blocks.iter().find(|block| block.id == target_id && matches!(block.instance, BlockInstance::Target(_)))
    else {
        return Vec::new();
    };
    let target_name = match &target_block.instance {
        BlockInstance::Target(target) => target.name.clone(),
        _ => String::new(),
    };
    let input_types = target_input_types(blocks, connections, target_id);
    let mut kept_subsonic = false;
    let mut to_remove: Vec<(u16, u16)> = Vec::new();
    let mut unlinked = Vec::new();
    for connection in connections.iter().filter(|connection| connection.from == target_id) {
        let Some(output_block) = blocks.iter().find(|block| block.id == connection.to) else {
            continue;
        };
        let BlockInstance::Output(output) = &output_block.instance else {
            continue;
        };
        let is_subsonic = matches!(output.as_ref(), TargetOutputDto::Subsonic(_));
        let violation = if is_subsonic && kept_subsonic {
            Some(OutputMediaViolation::MultipleSubsonicOutputs)
        } else {
            output_media_violation(&input_types, std::slice::from_ref(output.as_ref()))
        };
        match violation {
            Some(violation) => {
                to_remove.push((connection.from, connection.to));
                unlinked.push(AutoUnlinkedOutput {
                    target_name: target_name.clone(),
                    output_id: connection.to,
                    violation,
                });
            }
            None => {
                if is_subsonic {
                    kept_subsonic = true;
                }
            }
        }
    }
    if !to_remove.is_empty() {
        connections.retain(|connection| !to_remove.contains(&(connection.from, connection.to)));
    }
    unlinked
}

/// The warning key for one output against the input types of its
/// target, or `None` when the output fits.
#[must_use]
pub fn output_warning_key(input_types: &[InputType], output: &TargetOutputDto) -> Option<&'static str> {
    output_media_violation(input_types, std::slice::from_ref(output)).map(violation_key)
}

/// The warning key of one block: the offending output block and its
/// target carry it, input blocks never do. Nothing is deleted; the
/// warning only names the mismatch the save validation rejects.
#[must_use]
pub fn block_warning_key(blocks: &[Block], connections: &[Connection], block: &Block) -> Option<&'static str> {
    match &block.instance {
        BlockInstance::Output(output) => {
            let target_id =
                connections.iter().find(|connection| connection.to == block.id).map(|connection| connection.from)?;
            let input_types = target_input_types(blocks, connections, target_id);
            // A duplicate subsonic output is a property of the
            // whole target, so this block warns about it too; every
            // other violation stays a property of this output alone.
            if matches!(output.as_ref(), TargetOutputDto::Subsonic(_)) {
                let subsonic_count = connections
                    .iter()
                    .filter(|connection| connection.from == target_id)
                    .filter_map(|connection| blocks.iter().find(|b| b.id == connection.to))
                    .filter(|b| matches!(&b.instance, BlockInstance::Output(o) if matches!(o.as_ref(), TargetOutputDto::Subsonic(_))))
                    .count();
                if subsonic_count > 1 {
                    return Some(WARNING_MULTIPLE_SUBSONIC_OUTPUTS);
                }
            }
            output_warning_key(&input_types, output)
        }
        BlockInstance::Target(_) => {
            let input_types = target_input_types(blocks, connections, block.id);
            let outputs: Vec<TargetOutputDto> = connections
                .iter()
                .filter(|connection| connection.from == block.id)
                .filter_map(|connection| blocks.iter().find(|b| b.id == connection.to))
                .filter_map(|b| match &b.instance {
                    BlockInstance::Output(output) => Some(output.as_ref().clone()),
                    _ => None,
                })
                .collect();
            output_media_violation(&input_types, &outputs).map(violation_key)
        }
        BlockInstance::Input(_) | BlockInstance::EpgSource(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{M3uTargetOutputDto, PluginTargetOutputDto, SubsonicTargetOutputDto};
    use std::{rc::Rc, sync::Arc};

    fn subsonic() -> TargetOutputDto { TargetOutputDto::Subsonic(SubsonicTargetOutputDto {}) }

    fn m3u() -> TargetOutputDto { TargetOutputDto::M3u(M3uTargetOutputDto::default()) }

    fn plugin() -> TargetOutputDto {
        TargetOutputDto::Plugin(PluginTargetOutputDto { plugin: "p1".to_string(), ..Default::default() })
    }

    #[test]
    fn classification_covers_none_music_iptv_and_mixed() {
        assert_eq!(classify_input_types(&[]), TargetMediaKind::None);
        assert_eq!(classify_input_types(&[InputType::MusicLibrary]), TargetMediaKind::MusicOnly);
        // music_radio feeds both worlds, so a radio-only target is mixed.
        assert_eq!(classify_input_types(&[InputType::MusicRadio]), TargetMediaKind::Mixed);
        assert_eq!(classify_input_types(&[InputType::MusicLibrary, InputType::MusicRadio]), TargetMediaKind::Mixed);
        assert_eq!(classify_input_types(&[InputType::M3u]), TargetMediaKind::IptvOnly);
        assert_eq!(classify_input_types(&[InputType::Library]), TargetMediaKind::IptvOnly);
        assert_eq!(classify_input_types(&[InputType::TvChannel]), TargetMediaKind::IptvOnly);
        assert_eq!(classify_input_types(&[InputType::MusicLibrary, InputType::Xtream]), TargetMediaKind::Mixed);
        assert_eq!(classify_input_types(&[InputType::MusicRadio, InputType::Xtream]), TargetMediaKind::Mixed);
    }

    #[test]
    fn output_choices_follow_the_media_kind() {
        let kinds = [
            (TargetMediaKind::None, true, true),
            (TargetMediaKind::MusicOnly, true, false),
            (TargetMediaKind::IptvOnly, false, true),
            (TargetMediaKind::Mixed, true, true),
        ];
        for (kind, subsonic_allowed, iptv_allowed) in kinds {
            assert_eq!(output_block_allowed(kind, BlockType::OutputSubsonic), subsonic_allowed, "{kind:?}");
            for iptv in
                [BlockType::OutputXtream, BlockType::OutputM3u, BlockType::OutputStrm, BlockType::OutputHdHomeRun]
            {
                assert_eq!(output_block_allowed(kind, iptv), iptv_allowed, "{kind:?} {iptv}");
            }
            assert!(output_block_allowed(kind, BlockType::OutputPlugin), "{kind:?} plugin always fits");
            assert!(!output_block_allowed(kind, BlockType::InputM3u), "{kind:?} inputs are not outputs");
            assert!(!output_block_allowed(kind, BlockType::Target), "{kind:?} target is not an output");
        }
    }

    #[test]
    fn warning_predicate_names_each_mismatch_and_nothing_else() {
        let music = [InputType::MusicLibrary];
        let radio = [InputType::MusicRadio];
        let iptv = [InputType::Xtream];
        let mixed = [InputType::MusicLibrary, InputType::M3u];

        assert_eq!(output_warning_key(&music, &subsonic()), None);
        assert_eq!(output_warning_key(&radio, &subsonic()), None);
        assert_eq!(output_warning_key(&iptv, &subsonic()), Some(WARNING_SUBSONIC_NEEDS_MUSIC_INPUT));
        assert_eq!(output_warning_key(&music, &m3u()), Some(WARNING_IPTV_NEEDS_NON_MUSIC_INPUT));
        // music_radio feeds IPTV outputs too, so a radio-only target fits m3u.
        assert_eq!(output_warning_key(&radio, &m3u()), None);
        assert_eq!(output_warning_key(&iptv, &m3u()), None);
        assert_eq!(output_warning_key(&mixed, &subsonic()), None);
        assert_eq!(output_warning_key(&mixed, &m3u()), None);
        assert_eq!(output_warning_key(&music, &plugin()), None);
        assert_eq!(output_warning_key(&iptv, &plugin()), None);
        assert_eq!(output_warning_key(&[], &m3u()), Some(WARNING_IPTV_NEEDS_NON_MUSIC_INPUT));
        assert_eq!(output_warning_key(&[], &subsonic()), Some(WARNING_SUBSONIC_NEEDS_MUSIC_INPUT));
    }

    fn input_block(id: u16, input_type: InputType) -> Block {
        let mut dto = shared::model::ConfigInputDto::new_with_type(input_type);
        dto.name = Arc::from("in");
        Block {
            id,
            block_type: BlockType::from(input_type),
            position: (0.0, 0.0),
            instance: BlockInstance::Input(Rc::new(dto)),
        }
    }

    fn target_block(id: u16) -> Block { target_block_named(id, "") }

    fn target_block_named(id: u16, name: &str) -> Block {
        Block {
            id,
            block_type: BlockType::Target,
            position: (0.0, 0.0),
            instance: BlockInstance::Target(Rc::new(shared::model::ConfigTargetDto {
                name: name.to_string(),
                ..shared::model::ConfigTargetDto::default()
            })),
        }
    }

    fn output_block(id: u16, output: TargetOutputDto) -> Block {
        let block_type = match output {
            TargetOutputDto::Subsonic(_) => BlockType::OutputSubsonic,
            _ => BlockType::OutputM3u,
        };
        Block { id, block_type, position: (0.0, 0.0), instance: BlockInstance::Output(Rc::new(output)) }
    }

    #[test]
    fn block_warnings_follow_the_connections() {
        // A music input into a target whose m3u output no longer fits.
        let blocks = vec![input_block(1, InputType::MusicLibrary), target_block(2), output_block(3, m3u())];
        let connections = vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }];
        assert!(target_is_music_only(&blocks, &connections, 2));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[2]), Some(WARNING_IPTV_NEEDS_NON_MUSIC_INPUT));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[1]), Some(WARNING_IPTV_NEEDS_NON_MUSIC_INPUT));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[0]), None);

        // The same target with a subsonic output fits again.
        let blocks = vec![input_block(1, InputType::MusicLibrary), target_block(2), output_block(3, subsonic())];
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[2]), None);
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[1]), None);

        // An IPTV input with a subsonic output warns the other way.
        let blocks = vec![input_block(1, InputType::Xtream), target_block(2), output_block(3, subsonic())];
        assert!(!target_is_music_only(&blocks, &connections, 2));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[2]), Some(WARNING_SUBSONIC_NEEDS_MUSIC_INPUT));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[1]), Some(WARNING_SUBSONIC_NEEDS_MUSIC_INPUT));

        // A radio input with an m3u output fits both worlds: no warning.
        let blocks = vec![input_block(1, InputType::MusicRadio), target_block(2), output_block(3, m3u())];
        assert!(!target_is_music_only(&blocks, &connections, 2));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[2]), None);
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[1]), None);

        // Two subsonic outputs on one target warn about the duplicate.
        let blocks = vec![
            input_block(1, InputType::MusicLibrary),
            target_block(2),
            output_block(3, subsonic()),
            output_block(4, subsonic()),
        ];
        let connections =
            vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }, Connection { from: 2, to: 4 }];
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[1]), Some(WARNING_MULTIPLE_SUBSONIC_OUTPUTS));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[2]), Some(WARNING_MULTIPLE_SUBSONIC_OUTPUTS));
        assert_eq!(block_warning_key(&blocks, &connections, &blocks[3]), Some(WARNING_MULTIPLE_SUBSONIC_OUTPUTS));
    }

    #[test]
    fn auto_unlink_removes_subsonic_after_the_last_music_input_goes() {
        // Mixed target: the music input connection is gone (deleted input).
        let blocks = vec![
            input_block(1, InputType::Xtream),
            target_block_named(2, "mixed-target"),
            output_block(3, m3u()),
            output_block(4, subsonic()),
        ];
        let mut connections =
            vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }, Connection { from: 2, to: 4 }];

        let unlinked = auto_unlink_target_outputs(&blocks, &mut connections, 2);

        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].target_name, "mixed-target");
        assert_eq!(unlinked[0].output_id, 4);
        assert_eq!(unlinked[0].violation, OutputMediaViolation::SubsonicWithoutMusicInput);
        assert_eq!(connections, vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }]);
        assert_eq!(blocks.len(), 4, "output blocks stay on the canvas");
    }

    #[test]
    fn auto_unlink_removes_iptv_after_the_last_iptv_input_goes() {
        // Mixed target: the IPTV input connection is gone, music stays.
        let blocks = vec![
            input_block(1, InputType::MusicLibrary),
            target_block_named(2, "mixed-target"),
            output_block(3, m3u()),
            output_block(4, subsonic()),
            output_block(5, plugin()),
        ];
        let mut connections = vec![
            Connection { from: 1, to: 2 },
            Connection { from: 2, to: 3 },
            Connection { from: 2, to: 4 },
            Connection { from: 2, to: 5 },
        ];

        let unlinked = auto_unlink_target_outputs(&blocks, &mut connections, 2);

        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].target_name, "mixed-target");
        assert_eq!(unlinked[0].output_id, 3);
        assert_eq!(unlinked[0].violation, OutputMediaViolation::IptvOutputOnMusicOnly(shared::model::TargetType::M3u));
        assert_eq!(
            connections,
            vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 4 }, Connection { from: 2, to: 5 }]
        );
    }

    #[test]
    fn auto_unlink_keeps_subsonic_when_only_the_radio_input_goes() {
        // Radio + library target: without radio the library still feeds Subsonic.
        let blocks = vec![
            input_block(1, InputType::MusicLibrary),
            target_block_named(2, "music-target"),
            output_block(3, m3u()),
            output_block(4, subsonic()),
        ];
        let mut connections =
            vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }, Connection { from: 2, to: 4 }];

        let unlinked = auto_unlink_target_outputs(&blocks, &mut connections, 2);

        assert_eq!(unlinked.len(), 1, "only the m3u output loses its input");
        assert_eq!(unlinked[0].output_id, 3);
        assert!(connections.contains(&Connection { from: 2, to: 4 }), "subsonic stays connected");
    }

    #[test]
    fn auto_unlink_keeps_everything_on_a_radio_only_target() {
        let blocks = vec![
            input_block(1, InputType::MusicRadio),
            target_block_named(2, "radio-target"),
            output_block(3, m3u()),
            output_block(4, subsonic()),
        ];
        let mut connections =
            vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }, Connection { from: 2, to: 4 }];

        let unlinked = auto_unlink_target_outputs(&blocks, &mut connections, 2);

        assert_eq!(unlinked, Vec::<AutoUnlinkedOutput>::new());
        assert_eq!(connections.len(), 3);
    }

    #[test]
    fn auto_unlink_removes_a_second_subsonic_output() {
        let blocks = vec![
            input_block(1, InputType::MusicLibrary),
            target_block_named(2, "music-target"),
            output_block(3, subsonic()),
            output_block(4, subsonic()),
        ];
        let mut connections =
            vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }, Connection { from: 2, to: 4 }];

        let unlinked = auto_unlink_target_outputs(&blocks, &mut connections, 2);

        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].output_id, 4);
        assert_eq!(unlinked[0].violation, OutputMediaViolation::MultipleSubsonicOutputs);
        assert!(connections.contains(&Connection { from: 2, to: 3 }), "the first subsonic stays");
    }

    #[test]
    fn auto_unlink_ignores_unknown_targets() {
        let blocks = vec![target_block_named(2, "music-target")];
        let mut connections = Vec::new();
        assert_eq!(auto_unlink_target_outputs(&blocks, &mut connections, 99), Vec::<AutoUnlinkedOutput>::new());
    }
}
