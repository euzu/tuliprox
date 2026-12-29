use crate::app::components::{epg_source_name, target_input_types, Block, BlockType, Connection};

/// Determines whether two blocks can be connected based on explicit editor rules.
/// Allowed: Provider Input -> Target, Staged Input -> Provider Input, EPG Source -> Input, Target -> Output.
/// Target can have multiple Inputs.
/// Output can only have one Target.
/// Target can connect to:
///   - 1x `OutputM3u`
///   - 1x `OutputXtream`
///   - 1x `OutputHdhomerun`
///   - up to 4x `OutputStrm`
///   - 1x `OutputSubsonic`, only when a current input feeds Subsonic
///   - 1x `OutputStremio`, only when a current input feeds IPTV
///
/// An IPTV output needs a current input that feeds IPTV (`music_radio`
/// counts for both worlds); plugin outputs always fit. Adding an input
/// never invalidates a fitting output, so Input -> Target stays allowed.
pub fn can_connect(from_block: &Block, to_block: &Block, connections: &[Connection], blocks: &[Block]) -> bool {
    // Prevent self-connection
    if from_block.id == to_block.id {
        return false;
    }

    // An EPG source needs a name before an input can link it.
    if from_block.block_type == BlockType::EpgSource {
        return to_block.block_type.accepts_epg_source()
            && epg_source_name(from_block).is_some()
            && !connections.iter().any(|c| c.from == from_block.id && c.to == to_block.id);
    }

    // Identify block categories
    let is_target_input = from_block.block_type.is_input() && !matches!(from_block.block_type, BlockType::InputStaged);
    let from_is_staged = matches!(from_block.block_type, BlockType::InputStaged);
    let is_target = from_block.block_type.is_target();
    let to_is_target = to_block.block_type.is_target();
    let to_is_child_input = to_block.block_type.is_chainable_input();
    let to_is_output = to_block.block_type.is_output();

    // Only allow Provider Input -> Target OR Staged Input -> Provider Input OR Target -> Output
    let valid_direction =
        (is_target_input && to_is_target) || (from_is_staged && to_is_child_input) || (is_target && to_is_output);
    if !valid_direction {
        return false;
    }
    // A provider input can have only one staged overlay connection.
    if from_is_staged && to_is_child_input {
        let stage_has_provider = connections.iter().any(|c| c.from == from_block.id);
        let provider_has_stage = connections.iter().any(|c| {
            c.to == to_block.id
                && blocks.iter().any(|b| b.id == c.from && matches!(b.block_type, BlockType::InputStaged))
        });
        if stage_has_provider || provider_has_stage {
            return false;
        }
    }

    // Prevent duplicate connection
    if connections.iter().any(|c| c.from == from_block.id && c.to == to_block.id) {
        return false;
    }

    // Output can have only one incoming connection
    if to_is_output {
        let has_input_already = connections.iter().any(|c| c.to == to_block.id);
        if has_input_already {
            return false;
        }
    }

    // Per-target output type limits and the media fit of the output
    // against the inputs the target currently reads.
    if is_target && to_is_output {
        let from_id = from_block.id;

        let input_types = target_input_types(blocks, connections, from_id);
        let fits = match to_block.block_type {
            BlockType::OutputSubsonic => input_types.iter().any(|input_type| input_type.feeds_subsonic()),
            BlockType::OutputXtream
            | BlockType::OutputM3u
            | BlockType::OutputStrm
            | BlockType::OutputHdHomeRun
            | BlockType::OutputStremio => input_types.iter().any(|input_type| input_type.feeds_iptv()),
            BlockType::OutputPlugin => true,
            _ => true,
        };
        if !fits {
            return false;
        }

        // Count how many connections this Target already has to each output type
        let mut count_m3u = 0;
        let mut count_xtream = 0;
        let mut count_hdhomerun = 0;
        let mut count_strm = 0;
        let mut count_subsonic = 0;
        let mut count_stremio = 0;

        for conn in connections.iter().filter(|c| c.from == from_id) {
            if let Some(out_block) = blocks.iter().find(|b| b.id == conn.to) {
                match out_block.block_type {
                    BlockType::OutputM3u => count_m3u += 1,
                    BlockType::OutputXtream => count_xtream += 1,
                    BlockType::OutputHdHomeRun => count_hdhomerun += 1,
                    BlockType::OutputStrm => count_strm += 1,
                    BlockType::OutputSubsonic => count_subsonic += 1,
                    BlockType::OutputStremio => count_stremio += 1,
                    _ => {}
                }
            }
        }

        match to_block.block_type {
            BlockType::OutputM3u if count_m3u >= 1 => return false,
            BlockType::OutputXtream if count_xtream >= 1 => return false,
            BlockType::OutputHdHomeRun if count_hdhomerun >= 1 => return false,
            BlockType::OutputStrm if count_strm >= 4 => return false,
            BlockType::OutputSubsonic if count_subsonic >= 1 => return false,
            BlockType::OutputStremio if count_stremio >= 1 => return false,
            _ => {}
        }
    }

    // Passed all checks
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::components::BlockInstance;
    use shared::model::{
        ConfigInputDto, ConfigTargetDto, HdHomeRunTargetOutputDto, InputType, M3uTargetOutputDto,
        PluginTargetOutputDto, StremioTargetOutputDto, StrmTargetOutputDto, SubsonicTargetOutputDto, TargetOutputDto,
        XtreamTargetOutputDto,
    };
    use std::rc::Rc;

    fn block(id: u16, block_type: BlockType) -> Block {
        let instance = if block_type.is_target() {
            BlockInstance::Target(Rc::new(ConfigTargetDto::default()))
        } else {
            BlockInstance::Input(Rc::new(ConfigInputDto::default()))
        };

        Block { id, block_type, position: (0.0, 0.0), instance }
    }

    #[test]
    fn staged_input_cannot_connect_directly_to_target() {
        let staged = block(1, BlockType::InputStaged);
        let target = block(2, BlockType::Target);

        assert!(!can_connect(&staged, &target, &[], &[staged.clone(), target.clone()]));
    }

    #[test]
    fn staged_input_can_connect_to_provider_input() {
        let staged = block(1, BlockType::InputStaged);
        let provider = block(2, BlockType::InputXtream);

        assert!(can_connect(&staged, &provider, &[], &[staged.clone(), provider.clone()]));
    }

    #[test]
    fn an_epg_source_connects_once_and_does_not_block_a_staged_input() {
        let named = |id: u16, name: &str| Block {
            id,
            block_type: BlockType::EpgSource,
            position: (0.0, 0.0),
            instance: BlockInstance::EpgSource(Rc::new(shared::model::NamedEpgSourceDto {
                name: name.to_string(),
                ..Default::default()
            })),
        };
        let blocks = vec![
            named(1, "guide"),
            named(2, " "),
            block(3, BlockType::InputXtream),
            block(4, BlockType::InputStaged),
            block(5, BlockType::InputLibrary),
            block(6, BlockType::Target),
        ];
        let connected = [Connection { from: 1, to: 3 }];
        assert!(can_connect(&blocks[0], &blocks[2], &[], &blocks));
        assert!(!can_connect(&blocks[0], &blocks[2], &connected, &blocks));
        assert!(can_connect(&blocks[3], &blocks[2], &connected, &blocks));
        assert!(!can_connect(&blocks[1], &blocks[2], &[], &blocks), "a source without a name");
        for other in [&blocks[4], &blocks[5], &blocks[3]] {
            assert!(!can_connect(&blocks[0], other, &[], &blocks), "{}", other.block_type);
        }
    }

    fn typed_input(id: u16, input_type: InputType) -> Block {
        Block {
            id,
            block_type: BlockType::from(input_type),
            position: (0.0, 0.0),
            instance: BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(input_type))),
        }
    }

    fn output_block(id: u16, block_type: BlockType) -> Block {
        let dto = match block_type {
            BlockType::OutputSubsonic => TargetOutputDto::Subsonic(SubsonicTargetOutputDto {}),
            BlockType::OutputM3u => TargetOutputDto::M3u(M3uTargetOutputDto::default()),
            BlockType::OutputXtream => TargetOutputDto::Xtream(XtreamTargetOutputDto::default()),
            BlockType::OutputStrm => TargetOutputDto::Strm(StrmTargetOutputDto::default()),
            BlockType::OutputHdHomeRun => TargetOutputDto::HdHomeRun(HdHomeRunTargetOutputDto::default()),
            BlockType::OutputStremio => TargetOutputDto::Stremio(StremioTargetOutputDto::default()),
            BlockType::OutputPlugin => TargetOutputDto::Plugin(PluginTargetOutputDto::default()),
            other => panic!("not an output block type: {other}"),
        };
        Block { id, block_type, position: (0.0, 0.0), instance: BlockInstance::Output(Rc::new(dto)) }
    }

    /// A target block (last) with the given inputs already connected to it.
    fn target_scene(input_types: &[InputType]) -> (Block, Vec<Block>, Vec<Connection>) {
        let target_id = input_types.len() as u16 + 1;
        let mut blocks: Vec<Block> = input_types
            .iter()
            .enumerate()
            .map(|(index, input_type)| typed_input(index as u16 + 1, *input_type))
            .collect();
        blocks.push(block(target_id, BlockType::Target));
        let connections = (1..target_id).map(|from| Connection { from, to: target_id }).collect::<Vec<Connection>>();
        (blocks.last().expect("target block").clone(), blocks, connections)
    }

    #[test]
    fn output_must_fit_the_media_the_current_inputs_feed() {
        let iptv_outputs = [
            BlockType::OutputXtream,
            BlockType::OutputM3u,
            BlockType::OutputStrm,
            BlockType::OutputHdHomeRun,
            BlockType::OutputStremio,
        ];
        // library only: subsonic fits, no IPTV output does, plugin always does.
        {
            let (target, blocks, connections) = target_scene(&[InputType::MusicLibrary]);
            assert!(can_connect(&target, &output_block(90, BlockType::OutputSubsonic), &connections, &blocks));
            for output_type in iptv_outputs {
                assert!(
                    !can_connect(&target, &output_block(91, output_type), &connections, &blocks),
                    "{output_type} on a library-only target",
                );
            }
            assert!(can_connect(&target, &output_block(92, BlockType::OutputPlugin), &connections, &blocks));
        }
        // radio only: feeds both worlds, so subsonic and IPTV outputs fit.
        {
            let (target, blocks, connections) = target_scene(&[InputType::MusicRadio]);
            assert!(can_connect(&target, &output_block(90, BlockType::OutputSubsonic), &connections, &blocks));
            for output_type in iptv_outputs {
                assert!(
                    can_connect(&target, &output_block(91, output_type), &connections, &blocks),
                    "{output_type} on a radio-only target",
                );
            }
        }
        // provider and video inputs feed IPTV only.
        for inputs in [&[InputType::Xtream][..], &[InputType::Library][..], &[InputType::TvChannel][..]] {
            let (target, blocks, connections) = target_scene(inputs);
            assert!(
                !can_connect(&target, &output_block(90, BlockType::OutputSubsonic), &connections, &blocks),
                "subsonic on {inputs:?}",
            );
            for output_type in iptv_outputs {
                assert!(
                    can_connect(&target, &output_block(91, output_type), &connections, &blocks),
                    "{output_type} on {inputs:?}",
                );
            }
        }
        // No inputs yet: only a plugin output fits.
        {
            let (target, blocks, connections) = target_scene(&[]);
            assert!(!can_connect(&target, &output_block(90, BlockType::OutputSubsonic), &connections, &blocks));
            assert!(!can_connect(&target, &output_block(91, BlockType::OutputM3u), &connections, &blocks));
            assert!(can_connect(&target, &output_block(92, BlockType::OutputPlugin), &connections, &blocks));
        }
        // Mixed inputs feed both worlds.
        {
            let (target, blocks, connections) = target_scene(&[InputType::MusicLibrary, InputType::Xtream]);
            assert!(can_connect(&target, &output_block(90, BlockType::OutputSubsonic), &connections, &blocks));
            assert!(can_connect(&target, &output_block(91, BlockType::OutputM3u), &connections, &blocks));
        }
    }

    #[test]
    fn a_second_subsonic_output_cannot_connect() {
        let (target, mut blocks, mut connections) = target_scene(&[InputType::MusicLibrary]);
        let first = output_block(90, BlockType::OutputSubsonic);
        blocks.push(first.clone());
        connections.push(Connection { from: target.id, to: first.id });

        assert!(!can_connect(&target, &output_block(91, BlockType::OutputSubsonic), &connections, &blocks));
        assert!(can_connect(&target, &output_block(92, BlockType::OutputPlugin), &connections, &blocks));
    }

    #[test]
    fn adding_an_input_to_a_target_stays_allowed() {
        let (target, mut blocks, mut connections) = target_scene(&[InputType::MusicLibrary]);
        let subsonic = output_block(90, BlockType::OutputSubsonic);
        blocks.push(subsonic.clone());
        connections.push(Connection { from: target.id, to: subsonic.id });

        let extra = typed_input(91, InputType::Xtream);
        assert!(can_connect(&extra, &target, &connections, &blocks));
        let extra_radio = typed_input(92, InputType::MusicRadio);
        assert!(can_connect(&extra_radio, &target, &connections, &blocks));
    }

    #[test]
    fn staged_input_can_connect_to_only_one_provider_input() {
        let staged = block(1, BlockType::InputStaged);
        let first_provider = block(2, BlockType::InputXtream);
        let second_provider = block(3, BlockType::InputXtream);
        let connections = [Connection { from: staged.id, to: first_provider.id }];

        assert!(!can_connect(
            &staged,
            &second_provider,
            &connections,
            &[staged.clone(), first_provider, second_provider.clone()],
        ));
    }
}
