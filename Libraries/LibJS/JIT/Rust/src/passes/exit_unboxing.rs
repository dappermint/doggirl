/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Exit unboxing: frame states take unboxed values instead of their boxings.
//!
//! Unboxed operations box their results for the interpreter's slots, but
//! where only exits read a boxing, it is computed (and kept in a register or
//! spilled) on the fast path for nothing: exits box int32, double and
//! boolean values themselves. Frame states then take the unboxed value,
//! which dominates its boxing and thus the exit, and dead code elimination
//! removes the boxing.

use crate::ir::BlockId;
use crate::ir::Graph;
use crate::ir::NodeId;
use crate::ir::Op;
use ak::Zone;
use ak::ZoneBitSet;
use ak::ZoneMap;
use ak::ZoneVec;

fn is_boxing(op: &Op) -> bool {
    matches!(op, Op::BoxInt32 | Op::BoxFloat64 | Op::BoxBool)
}

pub fn run(graph: &mut Graph, work: &Zone) {
    // NB: Boxings that other nodes use stay in frame states, where they
    //     cost nothing more than the unboxed value would.
    let mut used = ZoneBitSet::new_in(graph.nodes.len(), work);
    for block in &graph.blocks {
        for node in block.nodes() {
            for input in &graph.node(node).inputs {
                used.insert(input.index());
            }
        }
    }
    let nodes = &graph.nodes;
    for frame_state in &mut graph.frame_states {
        for (_, value) in &mut frame_state.values {
            let node = &nodes[value.index()];
            if is_boxing(&node.op) && !used.contains(value.index()) {
                *value = node.inputs[0];
            }
        }
    }
}

/// Moves a boxing out of a loop header if a single return is its only use.
pub fn sink_return_boxings(graph: &mut Graph, work: &Zone) {
    let mut destinations = ZoneMap::<NodeId, Option<BlockId>>::new_in(work);
    for block in graph.blocks.iter().filter(|block| block.is_loop_header) {
        for &node in &block.body {
            if is_boxing(&graph.node(node).op) {
                destinations.insert(node, None);
            }
        }
    }
    if destinations.is_empty() {
        return;
    }

    for (index, block) in graph.blocks.iter().enumerate() {
        for node in block.nodes() {
            let node = graph.node(node);
            for input in &node.inputs {
                let Some(destination) = destinations.get_mut(input) else {
                    continue;
                };
                if node.op == Op::Return && destination.is_none() {
                    *destination = Some(BlockId::from_index(index));
                } else {
                    destinations.remove(input);
                }
            }
        }
    }
    for state in &graph.frame_states {
        for (_, value) in &state.values {
            destinations.remove(value);
        }
    }
    for object in graph
        .nodes
        .iter()
        .filter(|node| matches!(node.op, Op::VirtualObject { .. }))
    {
        for input in &object.inputs {
            destinations.remove(input);
        }
    }

    let mut moved = ZoneVec::new_in(work);
    for (index, block) in graph
        .blocks
        .iter_mut()
        .enumerate()
        .filter(|(_, block)| block.is_loop_header)
    {
        let source = BlockId::from_index(index);
        block
            .body
            .retain(|node| match destinations.get(node).copied().flatten() {
                Some(destination) if destination != source => {
                    moved.push((*node, destination));
                    false
                }
                _ => true,
            });
    }
    for (node, destination) in moved {
        graph.blocks[destination.index()].body.push(node);
    }
}
