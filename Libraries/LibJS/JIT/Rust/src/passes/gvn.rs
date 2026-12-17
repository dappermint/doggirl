/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Global value numbering of pure nodes: a node that computes the same
//! operation on the same inputs as a node dominating it is replaced by that
//! node. Nodes that read memory are left to check elimination, which knows
//! when memory changes.
//!
//! Nodes that may exit qualify too: the dominating node made the same check
//! on the same values, so this one cannot fail.

use ak::Zone;
use ak::ZoneBitSet;
use ak::ZoneVec;
use core::hash::Hash;
use core::hash::Hasher;
use core::mem::discriminant;

use super::dominators::CachedDominators;
use super::edit::Replacements;
use crate::ir::BlockId;
use crate::ir::Graph;
use crate::ir::Node;
use crate::ir::NodeId;
use crate::ir::Op;

const EMPTY_NODE: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Bucket {
    hash: u32,
    head: u32,
}

#[inline(always)]
fn is_numbered(op: &Op) -> bool {
    !matches!(op, Op::Constant(_) | Op::Phi) && op.meta().is_gvn_pure()
}

struct DiscriminantHasher(u32);

impl Hasher for DiscriminantHasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        u64::from(self.0)
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(31).wrapping_add(u32::from(b));
        }
    }

    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.0 = u32::from(i);
    }

    #[inline(always)]
    fn write_u16(&mut self, i: u16) {
        self.0 = u32::from(i);
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.0 = i;
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.0 = i as u32;
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.0 = i as u32;
    }
}

#[inline(always)]
fn mix32(mut x: u32) -> u32 {
    x = x.wrapping_mul(0x9e37_79b9);
    x ^ (x >> 16)
}

#[inline(always)]
fn hash_u64(x: u64) -> u32 {
    mix32(x as u32) ^ mix32((x >> 32) as u32)
}

#[inline(always)]
fn hash_payload<T: Hash>(value: &T) -> u32 {
    struct PayloadHasher(u32);
    impl Hasher for PayloadHasher {
        #[inline(always)]
        fn finish(&self) -> u64 {
            u64::from(self.0)
        }
        #[inline(always)]
        fn write(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0 = mix32(self.0 ^ u32::from(b));
            }
        }
        #[inline(always)]
        fn write_u8(&mut self, i: u8) {
            self.0 = mix32(self.0 ^ u32::from(i));
        }
        #[inline(always)]
        fn write_u16(&mut self, i: u16) {
            self.0 = mix32(self.0 ^ u32::from(i));
        }
        #[inline(always)]
        fn write_u32(&mut self, i: u32) {
            self.0 = mix32(self.0 ^ i);
        }
        #[inline(always)]
        fn write_u64(&mut self, i: u64) {
            self.0 = mix32(self.0 ^ hash_u64(i));
        }
        #[inline(always)]
        fn write_usize(&mut self, i: usize) {
            self.0 = mix32(self.0 ^ hash_u64(i as u64));
        }
    }
    let mut hasher = PayloadHasher(0);
    value.hash(&mut hasher);
    hasher.0
}

#[inline(always)]
fn op_payload_hash(op: &Op) -> u32 {
    match op {
        Op::Constant(bits) => hash_u64(*bits),
        Op::LoadImmutableEnvironmentBinding { index } => mix32(*index),
        Op::LoadFunctionEnvironment { private } => u32::from(*private),
        Op::TaggedEquals { equal }
        | Op::StrictlyEquals { equal }
        | Op::StringsEqual { equal }
        | Op::StringEqualsValue { equal } => u32::from(*equal),
        Op::CheckElements { kind } => hash_payload(kind),
        Op::Int32Binary { op } | Op::Int32WrappingBinary { op } | Op::Float64Binary { op } => hash_payload(op),
        Op::Int32Compare { comparison } | Op::Float64Compare { comparison } => hash_payload(comparison),
        Op::Float64Unary { op } => hash_payload(op),
        Op::CheckValue { expected, kind } => hash_u64(*expected) ^ mix32(hash_payload(kind)),
        Op::TypeofIs { kind, equal } => hash_payload(kind) ^ (u32::from(*equal) << 8),
        Op::Refine { condition, holds } => hash_payload(condition) ^ (u32::from(*holds) << 8),
        _ => 0,
    }
}

#[inline(always)]
fn node_hash(node: &Node, replacements: &Replacements) -> u32 {
    let mut hasher = DiscriminantHasher(0);
    discriminant(&node.op).hash(&mut hasher);
    let mut h = mix32(hasher.0 ^ ((node.inputs.len() as u32) << 16));
    let payload = op_payload_hash(&node.op);
    if payload != 0 {
        h = mix32(h ^ payload);
    }
    if replacements.is_empty() {
        for input in &node.inputs {
            h = mix32(h ^ input.0);
        }
    } else {
        for input in &node.inputs {
            h = mix32(h ^ replacements.resolve(*input).0);
        }
    }
    h
}

pub fn run_with_dominators(graph: &mut Graph, work: &Zone, dominators: &mut CachedDominators) -> bool {
    run_with_hash(graph, work, dominators, node_hash)
}

fn run_with_hash(
    graph: &mut Graph,
    work: &Zone,
    dominators: &mut CachedDominators,
    hash: impl Fn(&Node, &Replacements) -> u32,
) -> bool {
    let mut numbered_count = 0usize;
    for block in &graph.blocks {
        for &node in &block.body {
            if is_numbered(&graph.node(node).op) {
                numbered_count += 1;
            }
        }
    }
    if numbered_count < 2 {
        return false;
    }
    let dominators = dominators.get_or_compute_tree(graph);
    let mut replacements = Replacements::new(graph, work);
    let mut removed = ZoneBitSet::new_in(graph.nodes.len(), work);
    let mut any_changed = false;
    // Pre-sized non-growing open-addressed table keyed on the node hash.
    // Leaving a dominator subtree unwinds insertions in strict LIFO order, so
    // restoring each bucket's previous head preserves linear-probing invariants
    // without tombstones, rehashing, or re-hashing on removal.
    let bucket_count = (numbered_count * 2).next_power_of_two().max(16);
    let mask = bucket_count - 1;
    let mut buckets = ZoneVec::from_elem_in(
        Bucket {
            hash: 0,
            head: EMPTY_NODE,
        },
        bucket_count,
        work,
    );
    let mut previous = ZoneVec::from_elem_in(EMPTY_NODE, graph.nodes.len(), work);
    let mut added: ZoneVec<(u32, u32)> = ZoneVec::with_capacity_in(numbered_count, work);

    // Iterative preorder walk of the dominator tree; leaving a block drops
    // what its nodes made available.
    enum Step {
        Enter(BlockId),
        Leave(usize),
    }
    let mut steps = ZoneVec::with_capacity_in(graph.blocks.len() * 2, work);
    for block in (0..graph.blocks.len()).rev().map(BlockId::from_index) {
        if dominators.is_reachable(block) && dominators.idom(block).is_none() {
            steps.push(Step::Enter(block));
        }
    }
    while let Some(step) = steps.pop() {
        let block = match step {
            Step::Enter(block) => block,
            Step::Leave(checkpoint) => {
                while added.len() > checkpoint {
                    let (slot, prev_head) = added.pop().expect("the scope added a node");
                    buckets[slot as usize].head = prev_head;
                }
                continue;
            }
        };
        let children = dominators.children(block);
        let is_leaf = children.is_empty();
        let checkpoint = added.len();
        let body = &graph.block(block).body;
        let last_numbered_in_leaf = if is_leaf {
            body.iter().rposition(|node_id| is_numbered(&graph.node(*node_id).op))
        } else {
            None
        };
        let mut block_changed = false;
        for (body_index, &node_id) in body.iter().enumerate() {
            let node = graph.node(node_id);
            if !is_numbered(&node.op) {
                continue;
            }
            let key = hash(node, &replacements);
            let mut slot = (key as usize) & mask;
            loop {
                let bucket = buckets[slot];
                if bucket.head == EMPTY_NODE || bucket.hash == key {
                    break;
                }
                slot = (slot + 1) & mask;
            }
            let mut candidate = buckets[slot].head;
            let mut existing = None;
            while candidate != EMPTY_NODE {
                let id = NodeId(candidate);
                let other = graph.node(id);
                let same_inputs = if replacements.is_empty() {
                    other.inputs.as_slice() == node.inputs.as_slice()
                } else {
                    other.inputs.len() == node.inputs.len()
                        && other
                            .inputs
                            .iter()
                            .zip(&node.inputs)
                            .all(|(a, b)| replacements.resolve(*a) == replacements.resolve(*b))
                };
                if same_inputs && other.op == node.op {
                    existing = Some(id);
                    break;
                }
                candidate = previous[id.index()];
            }
            if let Some(existing) = existing {
                if node.repr.is_some() {
                    replacements.replace(node_id, existing);
                }
                removed.insert(node_id.index());
                block_changed = true;
                any_changed = true;
                continue;
            }
            // In a dominator-tree leaf, the final numbered node can never dominate another numbered node.
            if last_numbered_in_leaf == Some(body_index) {
                continue;
            }
            let old_head = buckets[slot].head;
            if old_head == EMPTY_NODE {
                buckets[slot].hash = key;
            }
            buckets[slot].head = node_id.0;
            previous[node_id.index()] = old_head;
            added.push((slot as u32, old_head));
        }
        if block_changed {
            graph.blocks[block.index()]
                .body
                .retain(|node| !removed.contains(node.index()));
        }
        if added.len() > checkpoint {
            steps.push(Step::Leave(checkpoint));
        }
        for child in children.iter().rev() {
            steps.push(Step::Enter(*child));
        }
    }
    if any_changed {
        replacements.apply(graph);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code::Repr;
    use crate::ir::Block;

    fn run_with_collisions(graph: &mut Graph) {
        let work = crate::test_zone();
        run_with_hash(graph, work, &mut CachedDominators::new_in(work), |_, _| 0);
    }

    #[test]
    fn hash_collisions_do_not_make_different_nodes_equivalent() {
        let mut graph = Graph::default();
        graph.add_block(Block::default());
        let a = graph.add(Op::Constant(1), &[], Some(Repr::Int32));
        let b = graph.add(Op::Constant(2), &[], Some(Repr::Int32));
        let first = graph.add(Op::BoxInt32, &[a], Some(Repr::Tagged));
        let different_input = graph.add(Op::BoxInt32, &[b], Some(Repr::Tagged));
        let different_operation = graph.add(Op::Int32ToFloat64, &[a], Some(Repr::Float64));
        let duplicate = graph.add(Op::BoxInt32, &[a], Some(Repr::Tagged));
        let returned = graph.add(Op::Return, &[duplicate], None);
        graph.blocks[0]
            .body
            .assign(&[first, different_input, different_operation, duplicate]);
        graph.blocks[0].control = Some(returned);
        run_with_collisions(&mut graph);
        assert_eq!(graph.blocks[0].body, [first, different_input, different_operation]);
        assert_eq!(graph.node(returned).inputs, [first]);
    }

    #[test]
    fn payload_fields_disambiguate_gvn_hashes() {
        let mut graph = Graph::default();
        graph.add_block(Block::default());
        let a = graph.add(Op::Constant(1), &[], Some(Repr::Int32));
        let b = graph.add(Op::Constant(2), &[], Some(Repr::Int32));
        let env_pub = graph.add(
            Op::LoadFunctionEnvironment { private: false },
            &[a],
            Some(Repr::Tagged),
        );
        let env_priv = graph.add(
            Op::LoadFunctionEnvironment { private: true },
            &[a],
            Some(Repr::Tagged),
        );
        let eq = graph.add(Op::TaggedEquals { equal: true }, &[a, b], Some(Repr::Int32));
        let ne = graph.add(Op::TaggedEquals { equal: false }, &[a, b], Some(Repr::Int32));
        let empty = Replacements::new(&graph, crate::test_zone());
        assert_ne!(node_hash(graph.node(a), &empty), node_hash(graph.node(b), &empty));
        assert_ne!(
            node_hash(graph.node(env_pub), &empty),
            node_hash(graph.node(env_priv), &empty)
        );
        assert_ne!(node_hash(graph.node(eq), &empty), node_hash(graph.node(ne), &empty));
    }

    #[test]
    fn leaving_a_branch_restores_colliding_entries_from_its_dominators() {
        let mut graph = Graph::default();
        let entry = graph.add_block(Block::default());
        let left = graph.add_block(Block::default());
        let right = graph.add_block(Block::default());
        let a = graph.add(Op::Constant(1), &[], Some(Repr::Int32));
        let b = graph.add(Op::Constant(2), &[], Some(Repr::Int32));
        let common = graph.add(Op::BoxInt32, &[a], Some(Repr::Tagged));
        let branch = graph.add(
            Op::Branch {
                condition: crate::ir::BranchCondition::Bool,
                if_true: left,
                if_false: right,
            },
            &[],
            None,
        );
        graph.blocks[entry.index()].body.push(common);
        graph.blocks[entry.index()].control = Some(branch);
        for block in [left, right] {
            let local = graph.add(Op::BoxInt32, &[b], Some(Repr::Tagged));
            let duplicate = graph.add(Op::BoxInt32, &[a], Some(Repr::Tagged));
            let returned = graph.add(Op::Return, &[duplicate], None);
            graph.blocks[block.index()].predecessors.push(entry);
            graph.blocks[block.index()].body.assign(&[local, duplicate]);
            graph.blocks[block.index()].control = Some(returned);
        }
        run_with_collisions(&mut graph);
        for block in [left, right] {
            assert_eq!(graph.block(block).body.len(), 1);
            assert_eq!(graph.node(graph.block(block).body[0]).inputs, [b]);
            assert_eq!(graph.control(block).inputs, [common]);
        }
    }
}
