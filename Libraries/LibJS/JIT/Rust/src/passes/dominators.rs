/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The dominator tree of a graph's blocks.
//!
//! The entries (block 0 and the on-stack replacement entries) have no
//! immediate dominator, and neither has a block reached from several
//! entries.

use ak::Zone;
use ak::ZoneVec;

use crate::ir::BlockId;
use crate::ir::Graph;
use crate::tables::Lists;
use ak::ZoneBitSet;
use core::cell::OnceCell;

/// A natural loop and the back edges to its header.
pub(super) struct Loop<'w> {
    pub header: BlockId,
    pub blocks: ZoneBitSet<'w>,
    pub back_edge_sources: ZoneVec<'w, BlockId>,
}
/// The dominator tree of a graph, in lists of a work zone. `compute()` makes them anew for the graph as it is then,
/// in the memory they have where it is enough.
pub struct Dominators<'w> {
    /// The immediate dominator of each block, if it has one.
    idom: ZoneVec<'w, Option<BlockId>>,
    /// Whether each block is reachable from an entry.
    reachable: ZoneVec<'w, bool>,
    /// When a depth first walk of the dominator tree enters and leaves each reachable block. A block dominates those
    /// it enters and leaves while it is entered.
    tree_intervals: ZoneVec<'w, (u32, u32)>,
    /// The children of each block in the dominator tree, in linear order.
    children: Lists<'w, BlockId>,
    /// The reachable blocks in reverse postorder.
    order: ZoneVec<'w, BlockId>,
    /// The place of each reachable block in `order`, plus one (0 if unreachable).
    ranks: ZoneVec<'w, u32>,
    /// Immediate dominator indexed by RPO rank (0 = virtual root, 1..=order.len() = RPO rank, u32::MAX = unprocessed).
    idom_rpo: ZoneVec<'w, u32>,
    /// The blocks that a walk still has to enter or leave, and whether it is to leave them.
    pending: ZoneVec<'w, (BlockId, bool)>,
    loops: OnceCell<ZoneVec<'w, Loop<'w>>>,
}

const UNPROCESSED_RPO: u32 = u32::MAX;

impl<'w> Dominators<'w> {
    /// The most blocks a graph has whose dominators a compile computes. A compile whose graph has more fails (see
    /// `passes::optimize()`).
    pub const MAX_BLOCKS: usize = 1 << 24;

    /// Lists for the dominators of a graph, which take no memory before `compute()` uses them.
    pub fn new_in(work: &'w Zone) -> Self {
        Self {
            idom: ZoneVec::new_in(work),
            reachable: ZoneVec::new_in(work),
            tree_intervals: ZoneVec::new_in(work),
            children: Lists::new_in(work),
            order: ZoneVec::new_in(work),
            ranks: ZoneVec::new_in(work),
            idom_rpo: ZoneVec::new_in(work),
            pending: ZoneVec::new_in(work),
            loops: OnceCell::new(),
        }
    }

    /// The dominators of `graph` as it is now, in `work`.
    pub fn of(graph: &Graph, work: &'w Zone) -> Self {
        let mut dominators = Self::new_in(work);
        dominators.compute(graph);
        dominators
    }

    /// Rebuild the dominator tree, reusing the storage from the previous computation.
    pub fn compute(&mut self, graph: &Graph) {
        self.compute_tree(graph);
        self.compute_tree_intervals();
    }

    /// The tree for a pass that walks it in order. Skip the second walk that numbers the blocks
    /// for constant-time dominance queries.
    pub fn for_walk(graph: &Graph, work: &'w Zone) -> Self {
        let mut dominators = Self::new_in(work);
        dominators.compute_tree(graph);
        dominators
    }

    fn compute_tree(&mut self, graph: &Graph) {
        self.loops.take();
        self.tree_intervals.clear();
        let count = graph.blocks.len();
        self.reachable.clear();
        self.reachable.resize(count, false);
        self.idom.clear();
        self.idom.resize(count, None);
        if graph
            .blocks
            .iter()
            .enumerate()
            .all(|(index, block)| block.predecessors.iter().all(|predecessor| predecessor.index() < index))
        {
            self.compute_forward(graph);
        } else {
            self.compute_iterative(graph);
        }
        self.compute_children();
    }

    /// With only forward edges the blocks are already in topological order. Each reachable predecessor's
    /// dominators are final when we reach its successors, even with multiple entries.
    fn compute_forward(&mut self, graph: &Graph) {
        for entry in graph.entries() {
            self.reachable[entry.index()] = true;
        }
        for (index, block) in graph.blocks.iter().enumerate() {
            // The common case is a single edge from an earlier, reachable block.
            if let [predecessor] = block.predecessors.as_slice() {
                if self.reachable[predecessor.index()] {
                    self.reachable[index] = true;
                    self.idom[index] = Some(*predecessor);
                }
                continue;
            }
            let mut predecessors = block.predecessors.iter().filter(|block| self.reachable[block.index()]);
            let Some(first) = predecessors.next() else {
                continue;
            };
            let mut common = Some(*first);
            for predecessor in predecessors {
                common = intersect(&self.idom, |block| block.0 + 1, common, Some(*predecessor));
            }
            self.reachable[index] = true;
            self.idom[index] = common;
        }
    }

    /// Cooper, Harvey and Kennedy's iterative algorithm visits blocks in reverse postorder.
    fn compute_iterative(&mut self, graph: &Graph) {
        let count = graph.blocks.len();
        self.order.clear();
        self.order.reserve(count);
        self.pending.clear();
        self.pending.reserve(count * 2 + graph.osr_entries.len() + 1);
        for entry in graph.entries() {
            self.pending.push((entry, false));
        }
        while let Some((block, leaving)) = self.pending.pop() {
            if leaving {
                self.order.push(block);
                continue;
            }
            if self.reachable[block.index()] {
                continue;
            }
            self.reachable[block.index()] = true;
            self.pending.push((block, true));
            let reachable = &self.reachable;
            let pending = &mut self.pending;
            graph.control(block).op.for_each_successor(|successor| {
                if !reachable[successor.index()] {
                    pending.push((successor, false));
                }
            });
        }
        self.order.reverse();
        let rpo_len = self.order.len();
        // NB: Rank zero is the virtual root. Storing idom indexed by RPO rank lets intersection walk
        //     without indirection through `ranks`.
        self.ranks.clear();
        self.ranks.resize(count, 0);
        for (index, block) in self.order.iter().enumerate() {
            self.ranks[block.index()] = index as u32 + 1;
        }

        self.idom_rpo.clear();
        self.idom_rpo.resize(rpo_len + 1, UNPROCESSED_RPO);
        self.idom_rpo[0] = 0;

        // First pass: if there are no reachable back edges, every predecessor is already finalized and
        // no second verification pass is needed.
        let compute_idom =
            |predecessors: &[BlockId], rpo: u32, ranks: &[u32], idom_rpo: &[u32], has_back_edge: &mut bool| {
                match predecessors {
                    [] => Some(0),
                    [pred] => {
                        let pred_rpo = ranks[pred.index()];
                        if pred_rpo >= rpo {
                            *has_back_edge = true;
                        }
                        if pred_rpo == 0 || idom_rpo[pred_rpo as usize] == UNPROCESSED_RPO {
                            None
                        } else {
                            Some(pred_rpo)
                        }
                    }
                    preds => {
                        let mut new_idom = UNPROCESSED_RPO;
                        for &pred in preds {
                            let pred_rpo = ranks[pred.index()];
                            if pred_rpo >= rpo {
                                *has_back_edge = true;
                            }
                            if pred_rpo == 0 || idom_rpo[pred_rpo as usize] == UNPROCESSED_RPO {
                                continue;
                            }
                            new_idom = if new_idom == UNPROCESSED_RPO {
                                pred_rpo
                            } else {
                                intersect_rpo(idom_rpo, new_idom, pred_rpo)
                            };
                        }
                        (new_idom != UNPROCESSED_RPO).then_some(new_idom)
                    }
                }
            };

        let mut has_back_edge = false;
        for (index, &block_id) in self.order.iter().enumerate() {
            let rpo = index as u32 + 1;
            let predecessors = &graph.blocks[block_id.index()].predecessors;
            if let Some(new_idom) = compute_idom(predecessors, rpo, &self.ranks, &self.idom_rpo, &mut has_back_edge) {
                self.idom_rpo[rpo as usize] = new_idom;
            }
        }

        if has_back_edge {
            let mut changed = true;
            let mut ignored_back_edge = false;
            while changed {
                changed = false;
                for (index, &block_id) in self.order.iter().enumerate() {
                    let rpo = index as u32 + 1;
                    let predecessors = &graph.blocks[block_id.index()].predecessors;
                    let Some(new_idom) =
                        compute_idom(predecessors, rpo, &self.ranks, &self.idom_rpo, &mut ignored_back_edge)
                    else {
                        continue;
                    };
                    if self.idom_rpo[rpo as usize] != new_idom {
                        self.idom_rpo[rpo as usize] = new_idom;
                        changed = true;
                    }
                }
            }
        }

        for (index, &block_id) in self.order.iter().enumerate() {
            let parent_rpo = self.idom_rpo[index + 1];
            if parent_rpo != 0 && parent_rpo != UNPROCESSED_RPO {
                self.idom[block_id.index()] = Some(self.order[parent_rpo as usize - 1]);
            }
        }
    }

    fn compute_children(&mut self) {
        let count = self.idom.len();
        // Only the iterative solver populates order. The two solvers both leave unreachable blocks without an idom.
        self.children.begin_counts(count);
        for idom in self.idom.iter().flatten() {
            self.children.count(idom.index());
        }
        self.children.end_counts(BlockId(0));
        for block in 0..count {
            if let Some(idom) = self.idom[block] {
                self.children.fill(idom.index(), BlockId::from_index(block));
            }
        }
        self.children.end_fill();
    }

    fn compute_tree_intervals(&mut self) {
        let count = self.idom.len();
        self.tree_intervals.clear();
        self.tree_intervals.resize(count, (0, 0));
        let mut time = 0;
        self.pending.clear();
        for block in 0..count {
            if self.reachable[block] && self.idom[block].is_none() {
                self.pending.push((BlockId::from_index(block), false));
            }
        }
        while let Some((block, leaving)) = self.pending.pop() {
            time += 1;
            if leaving {
                self.tree_intervals[block.index()].1 = time;
                continue;
            }
            self.tree_intervals[block.index()].0 = time;
            self.pending.push((block, true));
            for child in self.children.get(block.index()) {
                self.pending.push((*child, false));
            }
        }
    }

    pub fn idom(&self, block: BlockId) -> Option<BlockId> {
        self.idom[block.index()]
    }

    pub fn is_reachable(&self, block: BlockId) -> bool {
        self.reachable[block.index()]
    }

    /// Discover the loops once for both loop invariant code motion
    /// and interrupt check elimination. The blocks and edges stay the
    /// same as long as we can keep the dominator tree.
    pub(super) fn loops(&self, graph: &Graph) -> &[Loop<'w>] {
        self.loops.get_or_init(|| {
            let work = self.idom.zone();
            let mut loops = ZoneVec::new_in(work);
            for index in 0..graph.blocks.len() {
                let header = BlockId::from_index(index);
                let back_edge_sources = self.back_edge_sources(graph, header, work);
                if back_edge_sources.is_empty() {
                    continue;
                }
                let blocks = self.loop_blocks(graph, header, &back_edge_sources, work);
                loops.push(Loop {
                    header,
                    blocks,
                    back_edge_sources,
                });
            }
            loops
        })
    }

    /// The predecessors of `header` that it dominates: the sources of the
    /// back edges of the loop it heads, if it heads one.
    pub fn back_edge_sources<'v>(&self, graph: &Graph, header: BlockId, work: &'v Zone) -> ZoneVec<'v, BlockId> {
        ZoneVec::from_iter_in(
            graph
                .block(header)
                .predecessors
                .iter()
                .copied()
                .filter(|predecessor| self.dominates(header, *predecessor)),
            work,
        )
    }

    /// The blocks of the loop that `header` heads, with back edges from
    /// `back_edge_sources`: the header and every reachable block that reaches
    /// one of them without going through it.
    pub fn loop_blocks<'v>(
        &self,
        graph: &Graph,
        header: BlockId,
        back_edge_sources: &[BlockId],
        work: &'v Zone,
    ) -> ZoneBitSet<'v> {
        let mut blocks = ZoneBitSet::new_in(graph.blocks.len(), work);
        blocks.insert(header.index());
        let mut pending = ZoneVec::from_slice_in(back_edge_sources, work);
        while let Some(block) = pending.pop() {
            if blocks.contains(block.index()) || !self.is_reachable(block) {
                continue;
            }
            blocks.insert(block.index());
            pending.extend(graph.block(block).predecessors.iter().copied());
        }
        blocks
    }

    /// Whether every iteration of a loop with back edges from
    /// `back_edge_sources` that goes around runs `block`.
    pub fn runs_every_iteration(&self, block: BlockId, back_edge_sources: &[BlockId]) -> bool {
        back_edge_sources.iter().all(|source| self.dominates(block, *source))
    }

    /// Whether every path from an entry to `block` goes through `dominator`.
    /// A block dominates itself.
    pub fn dominates(&self, dominator: BlockId, block: BlockId) -> bool {
        // OPTIMIZATION: Walking up from the block would take time proportional to the depth of the dominator tree,
        //               which is large in long straight-line code with many branches, like inlined assertions.
        if self.reachable[dominator.index()] && self.reachable[block.index()] {
            let (enter, leave) = self.tree_intervals[dominator.index()];
            let (block_enter, block_leave) = self.tree_intervals[block.index()];
            return enter <= block_enter && block_leave <= leave;
        }
        let mut current = Some(block);
        while let Some(candidate) = current {
            if candidate == dominator {
                return true;
            }
            current = self.idom[candidate.index()];
        }
        false
    }

    /// The children of `block` in the dominator tree, in linear order.
    pub fn children(&self, block: BlockId) -> &[BlockId] {
        self.children.get(block.index())
    }
}

/// Lazily computed `Dominators` shared across consecutive CFG-preserving passes.
pub struct CachedDominators<'w> {
    dominators: Dominators<'w>,
    tree_valid: bool,
    numbered: bool,
}

impl<'w> CachedDominators<'w> {
    pub fn new_in(work: &'w Zone) -> Self {
        Self {
            dominators: Dominators::new_in(work),
            tree_valid: false,
            numbered: false,
        }
    }

    pub fn invalidate(&mut self) {
        self.tree_valid = false;
        self.numbered = false;
    }

    pub fn get_or_compute_tree(&mut self, graph: &Graph) -> &Dominators<'w> {
        if !self.tree_valid {
            self.dominators.compute_tree(graph);
            self.tree_valid = true;
            self.numbered = false;
        }
        &self.dominators
    }

    pub fn get_or_compute(&mut self, graph: &Graph) -> &Dominators<'w> {
        if !self.tree_valid {
            self.dominators.compute_tree(graph);
            self.tree_valid = true;
            self.numbered = false;
        }
        if !self.numbered {
            self.dominators.compute_tree_intervals();
            self.numbered = true;
        }
        &self.dominators
    }

    pub fn recompute(&mut self, graph: &Graph) -> &Dominators<'w> {
        self.dominators.compute(graph);
        self.tree_valid = true;
        self.numbered = true;
        &self.dominators
    }
}

/// The nearest common dominator of two RPO ranks, 0 standing for the virtual root above every entry.
#[inline(always)]
fn intersect_rpo(idom_rpo: &[u32], mut a: u32, mut b: u32) -> u32 {
    while a != b {
        while a > b {
            a = idom_rpo[a as usize];
        }
        while b > a {
            b = idom_rpo[b as usize];
        }
    }
    a
}

/// The nearest common dominator of two blocks, `None` standing for the
/// virtual root above every entry.
fn intersect(
    idom: &[Option<BlockId>],
    block_rank: impl Fn(BlockId) -> u32,
    mut a: Option<BlockId>,
    mut b: Option<BlockId>,
) -> Option<BlockId> {
    let rank = |block: Option<BlockId>| block.map_or(0, &block_rank);
    while a != b {
        if rank(a) > rank(b) {
            a = a.and_then(|block| idom[block.index()]);
        } else {
            b = b.and_then(|block| idom[block.index()]);
        }
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Block, BranchCondition, Op};

    #[test]
    fn loop_with_an_entry_inside_or_outside_it() {
        let work = crate::test_work();
        let mut dominators = Dominators::new_in(&work);
        // The normal entry jumps to 2, which enters the loop 3 -> 4 -> 3.
        // If the second entry jumps to 4, the edge from 4 to 3 means that 2 no longer dominates 3.
        for (target, parent) in [(2, Some(BlockId(2))), (4, None)] {
            let mut graph = Graph::default();
            for _ in 0..5 {
                graph.add_block(Block::default());
            }
            graph.osr_entries.push((0, BlockId(1)));
            for (index, target) in [2, target, 3, 4, 3].into_iter().enumerate() {
                let target = BlockId(target);
                let jump = graph.add(Op::Jump { target }, &[], None);
                graph.blocks[index].control = Some(jump);
                graph.blocks[target.index()]
                    .predecessors
                    .push(BlockId::from_index(index));
            }
            dominators.compute(&graph);
            assert_eq!(dominators.idom(BlockId(3)), parent);
            // Only the first graph has a single entry to the loop.
            // Recomputing the dominators also discards its loop list.
            let loops = dominators.loops(&graph);
            if target == 2 {
                assert_eq!(loops.len(), 1);
                assert_eq!(loops[0].header, BlockId(3));
                assert_eq!(loops[0].back_edge_sources, [BlockId(4)]);
                assert!(loops[0].blocks.iter().eq([3, 4]));
            } else {
                assert!(loops.is_empty());
            }
        }
    }

    #[test]
    fn graphs_with_multiple_entries_match_dominator_sets() {
        let work = crate::test_work();
        let mut dominators = Dominators::new_in(&work);
        for (seed, forward) in (1..33u64).flat_map(|seed| [(seed, false), (seed, true)]) {
            let mut random = seed;
            let mut graph = Graph::default();
            let count = 24;
            for _ in 0..count {
                graph.add_block(Block::default());
            }
            graph.osr_entries.push((0, BlockId(1)));
            for block in 0..count {
                let first = if forward { (block + 1).max(2) } else { 2 };
                if first == count {
                    let control = graph.add(Op::Return, &[], None);
                    graph.blocks[block].control = Some(control);
                    break;
                }
                let mut target = || {
                    random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                    BlockId::from_index(first + (random >> 32) as usize % (count - first))
                };
                let (a, b) = (target(), target());
                let control = graph.add(
                    Op::Branch {
                        condition: BranchCondition::Bool,
                        if_true: a,
                        if_false: b,
                    },
                    &[],
                    None,
                );
                graph.blocks[block].control = Some(control);
                for successor in [a, b] {
                    graph.blocks[successor.index()]
                        .predecessors
                        .push(BlockId::from_index(block));
                }
            }
            // NB: The tables of one graph serve the next one.
            dominators.compute(&graph);
            let mut tree = Dominators::for_walk(&graph, &work);
            let mut reachable = vec![false; count];
            let mut pending = graph.entries().collect::<Vec<_>>();
            while let Some(block) = pending.pop() {
                if !reachable[block.index()] {
                    reachable[block.index()] = true;
                    graph
                        .control(block)
                        .op
                        .for_each_successor(|successor| pending.push(successor));
                }
            }
            assert_eq!(&*dominators.reachable, &reachable[..]);
            assert_eq!(&*tree.reachable, &reachable[..]);
            assert_eq!(&*tree.idom, &*dominators.idom);
            tree.compute_tree_intervals();
            assert_eq!(&*tree.tree_intervals, &*dominators.tree_intervals);
            // NB: Independently solve the defining set equations: each
            //     block dominates itself and inherits the intersection of
            //     its predecessors' dominators.
            let mut sets = vec![vec![true; count]; count];
            for entry in graph.entries() {
                sets[entry.index()].fill(false);
                sets[entry.index()][entry.index()] = true;
            }
            loop {
                let mut changed = false;
                for block in 2..count {
                    if !dominators.is_reachable(BlockId::from_index(block)) {
                        continue;
                    }
                    let mut next = vec![true; count];
                    for predecessor in &graph.blocks[block].predecessors {
                        if dominators.is_reachable(*predecessor) {
                            for (value, inherited) in next.iter_mut().zip(&sets[predecessor.index()]) {
                                *value &= inherited;
                            }
                        }
                    }
                    next[block] = true;
                    if sets[block] != next {
                        sets[block] = next;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            for (block, expected) in sets.iter().enumerate() {
                let block = BlockId::from_index(block);
                if !dominators.is_reachable(block) {
                    continue;
                }
                for (candidate, expected) in expected.iter().enumerate() {
                    assert_eq!(
                        dominators.dominates(BlockId::from_index(candidate), block),
                        *expected,
                        "seed {seed}, block {block:?}, candidate {candidate}"
                    );
                }
                if let Some(parent) = dominators.idom(block) {
                    assert!(dominators.children(parent).contains(&block));
                }
            }
            for block in 0..count {
                let children = dominators.children(BlockId::from_index(block));
                assert!(children.windows(2).all(|pair| pair[0].index() < pair[1].index()));
            }
        }
    }
}
