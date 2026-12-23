//! Arranges the blocks in columns, from the feeders on the left to the outputs
//! on the right.
//!
//! This is the layered drawing of Sugiyama: every block gets a column, the
//! order inside the columns is chosen for few crossing lines, and the heights
//! are chosen for short lines. Groups without a connection to each other are
//! laid out on their own and then placed below or next to each other.

use crate::app::components::{Block, BlockId, BlockInstance, BlockType, Connection};
use std::collections::HashMap;

const CANVAS_OFFSET: f32 = 10.0;

const Y_GAP: f32 = 25.0;
/// Inputs stand further apart than targets and outputs.
const INPUT_Y_GAP: f32 = 50.0;
const X_GAP: f32 = 50.0;
/// Free space around a group.
const GROUP_Y_GAP: f32 = 40.0;
const GROUP_X_GAP: f32 = 100.0;

const BLOCK_HEIGHT: f32 = 50.0;
const BLOCK_WIDTH: f32 = 200.0;
const COLUMN_STRIDE: f32 = BLOCK_WIDTH + X_GAP;
const INPUT_BATCH_EXTRA_HEIGHT: f32 = 16.0;

/// Groups stand next to each other until the page is this much wider than high.
const PAGE_RATIO: f32 = 1.6;

const ORDER_ROUNDS: usize = 12;
const HEIGHT_ROUNDS: usize = 150;
/// How much more a line counts that can be straight, because it is the only one at both of its ends.
const STRAIGHT_WEIGHT: f32 = 20.0;

const OUTPUT_LAYER: usize = 0;
const TARGET_LAYER: usize = 1;
const INPUT_LAYER: usize = 2;

/// Width of the canvas tile that hosts the plugin frames of the `source-editor-tile` slot.
pub const PLUGIN_TILE_WIDTH: f32 = 360.0;

/// Where the plugin tile sits on the canvas: below the lowest block, at the left edge.
/// It is not part of the graph, so [`layout`] leaves it alone and it follows pan and zoom.
pub fn plugin_tile_origin(blocks: &[Block]) -> (f32, f32) {
    let bottom = blocks.iter().map(|block| block.position.1).fold(0.0_f32, f32::max);
    (CANVAS_OFFSET, bottom + BLOCK_HEIGHT + Y_GAP * 2.0)
}

/// The rightmost layer a block can stand in. Layers count from the outputs to the left.
fn base_layer(block_type: BlockType) -> usize {
    if block_type.is_output() {
        OUTPUT_LAYER
    } else if block_type.is_target() {
        TARGET_LAYER
    } else {
        INPUT_LAYER
    }
}

fn block_height(block: &Block) -> f32 {
    match &block.instance {
        BlockInstance::Input(dto) if dto.aliases.as_ref().is_some_and(|aliases| !aliases.is_empty()) => {
            BLOCK_HEIGHT + INPUT_BATCH_EXTRA_HEIGHT
        }
        _ => BLOCK_HEIGHT,
    }
}

/// A block, or a bend of a line that passes a column. The bend keeps a free
/// lane, so the line does not run through a block.
struct Node {
    layer: usize,
    /// Space above and below the point the lines start at.
    above: f32,
    below: f32,
    left: Vec<usize>,
    right: Vec<usize>,
}

impl Node {
    fn neighbours(&self) -> impl Iterator<Item = usize> + '_ { self.left.iter().chain(&self.right).copied() }
}

/// The layer of a node: one further left than everything it feeds. A node that
/// is still being visited is part of a circle and counts with its base layer.
fn assign_layer(node: usize, feeds: &[Vec<usize>], base: &[usize], layers: &mut [Option<usize>]) -> usize {
    if let Some(layer) = layers[node] {
        return layer;
    }
    layers[node] = Some(base[node]);
    let layer = feeds[node].iter().map(|&fed| assign_layer(fed, feeds, base, layers) + 1).fold(base[node], usize::max);
    layers[node] = Some(layer);
    layer
}

/// The nodes `0..blocks.len()` are the blocks, bends follow.
fn build_nodes(blocks: &[Block], connections: &[Connection]) -> Vec<Node> {
    let index: HashMap<BlockId, usize> = blocks.iter().enumerate().map(|(index, block)| (block.id, index)).collect();
    let base: Vec<usize> = blocks.iter().map(|block| base_layer(block.block_type)).collect();
    let mut feeds: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    for connection in connections {
        // A connection of a missing block is left out.
        let (Some(&from), Some(&to)) = (index.get(&connection.from), index.get(&connection.to)) else { continue };
        let (from, to) = if base[from] < base[to] { (to, from) } else { (from, to) };
        let chained = base[from] == INPUT_LAYER && base[to] == INPUT_LAYER;
        if from != to && (chained || base[from] > base[to]) && !feeds[from].contains(&to) {
            feeds[from].push(to);
        }
    }
    let mut layers = vec![None; blocks.len()];
    let mut nodes: Vec<Node> = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| Node {
            layer: assign_layer(index, &feeds, &base, &mut layers),
            above: BLOCK_HEIGHT / 2.0,
            below: block_height(block) - BLOCK_HEIGHT / 2.0,
            left: Vec::new(),
            right: Vec::new(),
        })
        .collect();
    for (from, fed) in feeds.iter().enumerate() {
        for &to in fed {
            // Only a line that closes a circle does not point to the right.
            if nodes[from].layer <= nodes[to].layer {
                continue;
            }
            let mut previous = from;
            for layer in (nodes[to].layer + 1..nodes[from].layer).rev() {
                let bend = nodes.len();
                nodes.push(Node { layer, above: 0.0, below: 0.0, left: vec![previous], right: Vec::new() });
                nodes[previous].right.push(bend);
                previous = bend;
            }
            nodes[previous].right.push(to);
            nodes[to].left.push(previous);
        }
    }
    nodes
}

/// The connected groups, in the order of their first block.
fn connected_groups(nodes: &[Node]) -> Vec<Vec<usize>> {
    let mut seen = vec![false; nodes.len()];
    let mut groups = Vec::new();
    for start in 0..nodes.len() {
        if std::mem::replace(&mut seen[start], true) {
            continue;
        }
        let mut group = vec![start];
        let mut next = 0;
        while next < group.len() {
            for neighbour in nodes[group[next]].neighbours() {
                if !std::mem::replace(&mut seen[neighbour], true) {
                    group.push(neighbour);
                }
            }
            next += 1;
        }
        group.sort_unstable();
        groups.push(group);
    }
    groups
}

/// How many lines cross between a column and the column to its right.
fn crossings(column: &[usize], nodes: &[Node], place: &[usize]) -> usize {
    let mut ends: Vec<usize> = Vec::new();
    for &node in column {
        let start = ends.len();
        ends.extend(nodes[node].right.iter().map(|&right| place[right]));
        ends[start..].sort_unstable();
    }
    // Two lines cross when their ends are in the other order than their starts.
    let mut tree = vec![0usize; ends.iter().max().map_or(0, |last| last + 2)];
    let mut count = 0;
    for (drawn, &end) in ends.iter().enumerate() {
        let (mut above, mut at) = (0, end + 1);
        while at > 0 {
            above += tree[at];
            at &= at - 1;
        }
        count += drawn - above;
        at = end + 1;
        while at < tree.len() {
            tree[at] += 1;
            at += at & at.wrapping_neg();
        }
    }
    count
}

fn total_crossings(columns: &[Vec<usize>], nodes: &[Node], place: &[usize]) -> usize {
    columns.iter().map(|column| crossings(column, nodes, place)).sum()
}

fn store_places(column: &[usize], place: &mut [usize]) {
    for (position, &node) in column.iter().enumerate() {
        place[node] = position;
    }
}

/// Crossings between the lines of two neighbours in a column, with `upper` above `lower`.
fn pair_crossings(upper: &[usize], lower: &[usize], place: &[usize]) -> usize {
    upper.iter().map(|&a| lower.iter().filter(|&&b| place[b] < place[a]).count()).sum()
}

/// Swaps neighbours in a column while that removes crossings.
fn swap_neighbours(column: &mut [usize], nodes: &[Node], place: &mut [usize]) {
    for upper in 0..column.len().saturating_sub(1) {
        let (a, b) = (&nodes[column[upper]], &nodes[column[upper + 1]]);
        let now = pair_crossings(&a.left, &b.left, place) + pair_crossings(&a.right, &b.right, place);
        let swapped = pair_crossings(&b.left, &a.left, place) + pair_crossings(&b.right, &a.right, place);
        if swapped < now {
            column.swap(upper, upper + 1);
            place[column[upper]] = upper;
            place[column[upper + 1]] = upper + 1;
        }
    }
}

/// Orders the columns for few crossings. `columns[layer]` starts in the order
/// of the configuration, and that order stays unless another one is better.
fn order_columns(columns: &mut Vec<Vec<usize>>, nodes: &[Node], place: &mut [usize]) {
    for column in columns.iter() {
        store_places(column, place);
    }
    let mut best = columns.clone();
    let mut fewest = total_crossings(columns, nodes, place);
    for round in 0..ORDER_ROUNDS {
        if fewest == 0 {
            break;
        }
        let to_the_left = round % 2 == 0;
        for step in 0..columns.len() {
            let layer = if to_the_left { step } else { columns.len() - 1 - step };
            let column = &mut columns[layer];
            let mut keyed: Vec<(f32, usize)> = column
                .iter()
                .map(|&node| {
                    let fixed = if to_the_left { &nodes[node].right } else { &nodes[node].left };
                    let sum: usize = fixed.iter().map(|&other| place[other]).sum();
                    let key = if fixed.is_empty() { place[node] as f32 } else { sum as f32 / fixed.len() as f32 };
                    (key, node)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
            column.clear();
            column.extend(keyed.into_iter().map(|(_, node)| node));
            store_places(column, place);
        }
        for column in columns.iter_mut() {
            swap_neighbours(column, nodes, place);
        }
        let count = total_crossings(columns, nodes, place);
        if count < fewest {
            fewest = count;
            best.clone_from(columns);
        }
    }
    *columns = best;
}

fn line_weight(from: &Node, to: &Node) -> f32 {
    if from.right.len() == 1 && to.left.len() == 1 {
        STRAIGHT_WEIGHT
    } else {
        1.0
    }
}

/// Moves the nodes of one column as close to the middle of their neighbours as
/// the order and the gaps allow. Nodes that would overlap form a stack around
/// their common middle.
fn settle_column(column: &[usize], layer: usize, nodes: &[Node], y: &mut [f32]) {
    struct Stack {
        sum: f32,
        weight: f32,
        nodes: usize,
    }
    let gap = if layer >= INPUT_LAYER { INPUT_Y_GAP } else { Y_GAP };
    let mut offsets = Vec::with_capacity(column.len());
    let mut stacks: Vec<Stack> = Vec::new();
    let mut offset = 0.0;
    for (position, &node) in column.iter().enumerate() {
        if position > 0 {
            offset += nodes[column[position - 1]].below + gap + nodes[node].above;
        }
        offsets.push(offset);
        let left = nodes[node].left.iter().map(|&other| (y[other], line_weight(&nodes[other], &nodes[node])));
        let right = nodes[node].right.iter().map(|&other| (y[other], line_weight(&nodes[node], &nodes[other])));
        let (sum, weight) =
            left.chain(right).fold((0.0, 0.0), |(sum, total), (at, weight)| (sum + at * weight, total + weight));
        let (wanted, weight) = if weight > 0.0 { (sum / weight, weight) } else { (y[node], 1.0) };
        let mut stack = Stack { sum: (wanted - offset) * weight, weight, nodes: 1 };
        while let Some(above) = stacks.pop_if(|above| above.sum / above.weight >= stack.sum / stack.weight) {
            stack = Stack {
                sum: above.sum + stack.sum,
                weight: above.weight + stack.weight,
                nodes: above.nodes + stack.nodes,
            };
        }
        stacks.push(stack);
    }
    let tops = stacks.iter().flat_map(|stack| std::iter::repeat_n(stack.sum / stack.weight, stack.nodes));
    for ((&node, offset), top) in column.iter().zip(offsets).zip(tops) {
        y[node] = top + offset;
    }
}

/// One laid out group. Its highest block starts at 0.
struct Group {
    blocks: Vec<usize>,
    layers: std::ops::RangeInclusive<usize>,
    height: f32,
}

fn arrange_group(members: Vec<usize>, blocks: usize, nodes: &[Node], place: &mut [usize], y: &mut [f32]) -> Group {
    let last = members.iter().map(|&node| nodes[node].layer).max().unwrap_or(0);
    let first = members.iter().map(|&node| nodes[node].layer).min().unwrap_or(0);
    let mut columns: Vec<Vec<usize>> = vec![Vec::new(); last + 1];
    for &node in &members {
        columns[nodes[node].layer].push(node);
    }
    order_columns(&mut columns, nodes, place);
    for round in 0..HEIGHT_ROUNDS {
        for step in 0..columns.len() {
            let layer = if round % 2 == 0 { step } else { columns.len() - 1 - step };
            settle_column(&columns[layer], layer, nodes, y);
        }
    }
    let blocks: Vec<usize> = members.into_iter().filter(|&node| node < blocks).collect();
    let top = blocks.iter().map(|&node| y[node] - nodes[node].above).fold(f32::INFINITY, f32::min);
    let bottom = blocks.iter().map(|&node| y[node] + nodes[node].below).fold(f32::NEG_INFINITY, f32::max);
    for &node in &blocks {
        y[node] -= top;
    }
    Group { blocks, layers: first..=last, height: bottom - top }
}

/// Groups that stand below each other, with their targets in one line.
#[derive(Default)]
struct Strip {
    groups: Vec<usize>,
    first: usize,
    last: usize,
    height: f32,
}

impl Strip {
    fn width(&self) -> f32 { (self.last - self.first + 1) as f32 * COLUMN_STRIDE - X_GAP }
}

fn fill_strips(groups: &[Group], limit: f32) -> Vec<Strip> {
    let mut strips: Vec<Strip> = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        let (first, last) = (*group.layers.start(), *group.layers.end());
        match strips.last_mut() {
            Some(strip) if strip.height + GROUP_Y_GAP + group.height <= limit => {
                strip.groups.push(index);
                strip.first = strip.first.min(first);
                strip.last = strip.last.max(last);
                strip.height += GROUP_Y_GAP + group.height;
            }
            _ => strips.push(Strip { groups: vec![index], first, last, height: group.height }),
        }
    }
    strips
}

/// As many strips as fit on a page that is not much wider than high.
fn pack_groups(groups: &[Group]) -> Vec<Strip> {
    let tallest = groups.iter().map(|group| group.height).fold(0.0, f32::max);
    let total: f32 = groups.iter().map(|group| group.height + GROUP_Y_GAP).sum();
    let mut best = fill_strips(groups, f32::INFINITY);
    for count in 2..=groups.len() {
        let strips = fill_strips(groups, (total / count as f32).max(tallest));
        let width: f32 = strips.iter().map(|strip| strip.width() + GROUP_X_GAP).sum::<f32>() - GROUP_X_GAP;
        let height = strips.iter().map(|strip| strip.height).fold(0.0, f32::max);
        if width > height * PAGE_RATIO {
            break;
        }
        best = strips;
    }
    best
}

pub fn layout(blocks: &mut [Block], connections: &[Connection]) {
    let nodes = build_nodes(blocks, connections);
    let mut place = vec![0; nodes.len()];
    let mut y = vec![0.0; nodes.len()];
    let groups: Vec<Group> = connected_groups(&nodes)
        .into_iter()
        .map(|members| arrange_group(members, blocks.len(), &nodes, &mut place, &mut y))
        .collect();
    let mut left = CANVAS_OFFSET;
    for strip in pack_groups(&groups) {
        let mut top = CANVAS_OFFSET;
        for group in strip.groups.iter().map(|&index| &groups[index]) {
            for &block in &group.blocks {
                let column = (strip.last - nodes[block].layer) as f32;
                blocks[block].position = (left + column * COLUMN_STRIDE, (top + y[block] - nodes[block].above).round());
            }
            top += group.height + GROUP_Y_GAP;
        }
        left += strip.width() + GROUP_X_GAP;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{ConfigInputDto, ConfigTargetDto, InputType};
    use std::rc::Rc;

    const EPG: BlockType = BlockType::EpgSource;
    const INPUT: BlockType = BlockType::InputM3u;
    const TARGET: BlockType = BlockType::Target;
    const OUTPUT: BlockType = BlockType::OutputM3u;

    /// The layout only reads the type and the aliases, so every block gets a simple instance.
    fn blocks(types: &[BlockType]) -> Vec<Block> {
        let instance = |block_type: BlockType| {
            if block_type.is_target() {
                BlockInstance::Target(Rc::new(ConfigTargetDto::default()))
            } else {
                BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::M3u)))
            }
        };
        types
            .iter()
            .zip(1..)
            .map(|(&block_type, id)| Block { id, block_type, position: (0.0, 0.0), instance: instance(block_type) })
            .collect()
    }

    fn arrange(types: &[BlockType], lines: &[(BlockId, BlockId)]) -> Vec<(f32, f32)> {
        let mut blocks = blocks(types);
        let connections: Vec<Connection> = lines.iter().map(|&(from, to)| Connection { from, to }).collect();
        layout(&mut blocks, &connections);
        blocks.iter().map(|block| block.position).collect()
    }

    fn column(at: (f32, f32)) -> i32 { ((at.0 - CANVAS_OFFSET) / COLUMN_STRIDE).round() as i32 }

    #[test]
    fn inputs_stand_next_to_the_targets_and_their_feeders_left_of_them() {
        let at = arrange(&[EPG, INPUT, INPUT, TARGET, OUTPUT], &[(1, 2), (2, 4), (3, 4), (4, 5)]);
        assert_eq!(at.iter().map(|&at| column(at)).collect::<Vec<_>>(), [0, 1, 1, 2, 3]);
    }

    #[test]
    fn a_target_stands_in_the_middle_of_its_inputs_and_outputs() {
        let at = arrange(&[INPUT, INPUT, INPUT, TARGET, OUTPUT, OUTPUT], &[(1, 4), (2, 4), (3, 4), (4, 5), (4, 6)]);
        assert_eq!(at[..3].iter().map(|at| at.1).collect::<Vec<_>>(), [10.0, 110.0, 210.0]);
        assert_eq!(at[3].1, 110.0);
        // Heights are whole pixels, so half a pixel may be missing.
        assert!((f32::midpoint(at[4].1, at[5].1) - 110.0).abs() <= 0.5);
    }

    #[test]
    fn lines_without_need_do_not_cross_and_the_configured_order_stays() {
        let straight = arrange(&[INPUT, INPUT, TARGET, TARGET, TARGET], &[(1, 3), (1, 4), (2, 4), (2, 5)]);
        assert!(straight[0].1 < straight[1].1 && straight[2].1 < straight[3].1 && straight[3].1 < straight[4].1);

        // The guides are named in the other order than the inputs that link them.
        let guides = arrange(&[EPG, EPG, INPUT, INPUT, TARGET], &[(1, 4), (2, 3), (3, 5), (4, 5)]);
        assert_eq!(guides[0].1 < guides[1].1, guides[3].1 < guides[2].1);
    }

    #[test]
    fn a_line_past_a_column_keeps_clear_of_its_blocks() {
        let at = arrange(&[BlockType::InputStaged, INPUT, TARGET], &[(1, 2), (2, 3), (1, 3)]);
        // Halfway between the first block and the target the line is at the mean of their heights.
        let line = f32::midpoint(at[0].1, at[2].1);
        assert!((line - at[1].1).abs() >= BLOCK_HEIGHT / 2.0, "{at:?}");
    }

    #[test]
    fn many_groups_share_the_page_and_a_few_stay_below_each_other() {
        let chain = |groups: u16| {
            let types = [INPUT, TARGET, OUTPUT].repeat(usize::from(groups));
            let lines: Vec<_> = (0..groups).flat_map(|n| [(n * 3 + 1, n * 3 + 2), (n * 3 + 2, n * 3 + 3)]).collect();
            arrange(&types, &lines)
        };
        assert!(chain(4).chunks(3).all(|group| group[0].0 == CANVAS_OFFSET));
        let many = chain(40);
        let width = many.iter().map(|at| at.0).fold(0.0, f32::max) + BLOCK_WIDTH;
        let height = many.iter().map(|at| at.1).fold(0.0, f32::max) + BLOCK_HEIGHT;
        assert!(
            width > 2.0 * COLUMN_STRIDE * 3.0 && width <= height * PAGE_RATIO + CANVAS_OFFSET,
            "{width} x {height}"
        );
        assert!(many.chunks(3).all(|group| group[0].1 == group[1].1 && group[1].1 == group[2].1));
    }

    #[test]
    fn a_circle_and_a_missing_block_do_no_harm() {
        let at = arrange(&[INPUT, INPUT, TARGET], &[(1, 2), (2, 1), (2, 3), (9, 3), (1, 1)]);
        assert!(at.iter().all(|at| at.0.is_finite() && at.1.is_finite()));
        assert_ne!(at[0], at[1]);
        assert_eq!(arrange(&[], &[]), []);
    }

    #[test]
    fn blocks_never_overlap() {
        let mut seed = 7u32;
        let mut next = |limit: u16| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            u16::try_from((seed >> 16) % u32::from(limit)).unwrap_or(0)
        };
        for _ in 0..60 {
            let counts = [next(5), next(15) + 1, next(12) + 1, next(20)];
            let types: Vec<BlockType> = [EPG, INPUT, TARGET, OUTPUT]
                .iter()
                .zip(counts)
                .flat_map(|(&block_type, count)| std::iter::repeat_n(block_type, usize::from(count)))
                .collect();
            let [guides, inputs, targets, outputs] = counts;
            let mut lines = Vec::new();
            for input in 0..inputs {
                lines.push((guides + input + 1, guides + inputs + next(targets) + 1));
                lines.push((guides + input + 1, guides + inputs + next(targets) + 1));
                if guides > 0 {
                    lines.push((next(guides) + 1, guides + input + 1));
                }
            }
            for output in 0..outputs {
                lines.push((guides + inputs + next(targets) + 1, guides + inputs + targets + output + 1));
            }
            let at = arrange(&types, &lines);
            for (index, a) in at.iter().enumerate() {
                assert!(a.0 >= CANVAS_OFFSET && a.1 >= CANVAS_OFFSET);
                for b in &at[index + 1..] {
                    let apart = (a.0 - b.0).abs() >= BLOCK_WIDTH || (a.1 - b.1).abs() >= BLOCK_HEIGHT + Y_GAP - 1.0;
                    assert!(apart, "{a:?} {b:?}");
                }
            }
        }
    }
}
