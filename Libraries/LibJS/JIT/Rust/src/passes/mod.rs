/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Optimization passes over the IR, run between graph building and register
//! allocation.
//!
//! The builder translates bytecode to SSA form and records its speculation
//! decisions as explicit checks and typed nodes; it folds nothing. The passes
//! then simplify the graph, one transformation per pass. Debug builds and
//! tests check the graph's invariants (see `verify`) after building and after
//! every pass.

mod bounds_check_elimination;
mod branch_fusion;
mod branch_splitting;
mod check_elimination;
mod dce;
pub mod dominators;
pub mod edit;
mod enumerated_keys;
mod escape_analysis;
mod exit_unboxing;
mod facts;
mod frame_initialization;
mod gvn;
mod interrupt_check_elimination;
mod key_strings;
mod licm;
mod loop_rotation;
mod representation;
mod simplify;
pub(crate) use simplify::may_stand_for_result;
mod truncation;
pub mod verify;

#[cfg(test)]
mod tests;

use ak::Zone;
use core::fmt;

use crate::CompileFailure;
use crate::bytecode::FrameLayout;
use crate::ir::Graph;
use dominators::CachedDominators;
use dominators::Dominators;

/// One transformation of the graph.
struct Pass {
    name: &'static str,
    run: Run,
}

/// How a pass runs. A pass that repeats a step whose work data grows with the graph keeps the data of each step in
/// the step zone, which drops it when the step ends: the work zone takes nothing back before the pass ends, so it
/// would hold the data of every step. A pass whose steps hand data on to later steps moves what is still in use from
/// one step zone to the other (see `check_elimination`).
#[derive(Clone, Copy)]
enum Run {
    /// A pass that keeps its data in the work zone.
    Once(fn(&mut Graph, &Zone)),
    /// A pass that keeps what lasts for the whole pass in the work zone, and the data of its steps in the step zones
    /// (see `Scratch::steps`).
    Steps(fn(&mut Graph, &Zone, &mut [Zone; 2])),
}

/// How many bytes of memory each step zone keeps after a pass, so that the steps of most functions take no memory from
/// the system again.
const STEP_MEMORY_KEPT: usize = 4 << 20;

/// Runs the pass `run`. It keeps its own data in `work` and `steps`, which hold none of it when this returns.
fn run_pass(run: Run, graph: &mut Graph, work: &mut Zone, steps: &mut [Zone; 2]) -> Result<(), CompileFailure> {
    fits(graph)?;
    match run {
        Run::Once(run) => work.scope(|work| run(graph, work)),
        Run::Steps(run) => {
            work.scope(|work| run(graph, work, steps));
            // NB: A pass that moves its data between the step zones leaves data in both. The memory of large steps
            //     goes back to the system, so that it does not stay on top of what the stages after this one take
            //     in the work zone.
            for zone in steps {
                zone.reset();
                zone.trim(STEP_MEMORY_KEPT);
            }
        }
    }
    Ok(())
}

/// Fails the compile if the passes cannot compute the dominators of `graph`, which has too many blocks.
// NB: The passes add blocks, so the count is checked again before each of them.
fn fits(graph: &Graph) -> Result<(), CompileFailure> {
    if graph.blocks.len() > Dominators::MAX_BLOCKS {
        return Err(CompileFailure::TooLarge);
    }
    Ok(())
}

/// The early passes before simplification and representation selection.
const EARLY_PASSES: &[Pass] = &[
    Pass {
        name: "loop rotation",
        run: Run::Steps(loop_rotation::run),
    },
    Pass {
        name: "trivial phi removal",
        run: Run::Once(edit::remove_trivial_phis),
    },
    Pass {
        name: "truncation",
        run: Run::Once(truncation::run),
    },
];

/// Runs every pass over `graph`, whose compiled function has frame layout
/// `layout` (for dumps of invalid graphs). Checks the graph's invariants
/// before and after every pass in debug builds and tests, or if `verify`.
pub fn optimize(
    graph: &mut Graph,
    layout: &FrameLayout,
    verify: bool,
    work: &mut Zone,
    steps: &mut [Zone; 2],
) -> Result<(), CompileFailure> {
    run_passes(graph, layout, verify, work, steps, &mut |_, _| {})
}

/// `optimize()`, writing the graph as text to `dumps` after building it and
/// after every pass, each headed by "=== after <pass>" (for tests of passes).
/// Text that `dumps` has no room for is left out.
pub fn optimize_with_dumps(
    graph: &mut Graph,
    layout: &FrameLayout,
    verify: bool,
    work: &mut Zone,
    steps: &mut [Zone; 2],
    dumps: &mut dyn fmt::Write,
) -> Result<(), CompileFailure> {
    run_passes(graph, layout, verify, work, steps, &mut |graph, after| {
        // NB: A write fails only when `dumps` has no room for more text.
        let _ = write!(dumps, "=== after {after}\n{}", crate::ir::dump(graph, layout));
    })
}

fn run_passes(
    graph: &mut Graph,
    layout: &FrameLayout,
    verify: bool,
    work: &mut Zone,
    steps: &mut [Zone; 2],
    observe: &mut dyn FnMut(&Graph, &str),
) -> Result<(), CompileFailure> {
    let verify = verify || cfg!(debug_assertions) || cfg!(test);
    // NB: Graph building builds the loops around OSR entries even without
    //     a forward entry, which no entry reaches when every path out of the
    //     inner loop ends in an exit.
    work.scope(|work| edit::remove_unreachable_blocks(graph, work));
    check(graph, layout, verify, work, "graph building");
    observe(graph, "graph building");
    for pass in EARLY_PASSES {
        run_pass(pass.run, graph, work, steps)?;
        check(graph, layout, verify, work, pass.name);
        observe(graph, pass.name);
    }

    fits(graph)?;
    let simplify1_changed = work.scope(|work| simplify::run_checked(graph, work));
    check(graph, layout, verify, work, "simplification");
    observe(graph, "simplification");

    fits(graph)?;
    let repr_changed = work.scope(|work| representation::run_checked(graph, work));
    check(graph, layout, verify, work, "representation selection");
    observe(graph, "representation selection");

    fits(graph)?;
    if simplify1_changed || repr_changed {
        work.scope(|work| simplify::run_checked(graph, work));
    }
    check(graph, layout, verify, work, "simplification");
    observe(graph, "simplification");

    // NB: Share lazily computed dominators in `steps[1]` across `branch_splitting` and the first `gvn` pass
    //     (`branch_splitting` only uses `steps[0]`).
    {
        let [step0, step1] = steps;
        step1.scope(|dom_zone| -> Result<(), CompileFailure> {
            let mut dominators = CachedDominators::new_in(dom_zone);

            fits(graph)?;
            work.scope(|work| branch_splitting::run_with_dominators(graph, work, step0, &mut dominators));
            step0.reset();
            step0.trim(STEP_MEMORY_KEPT);
            check(graph, layout, verify, work, "branch splitting");
            observe(graph, "branch splitting");

            fits(graph)?;
            work.scope(|work| gvn::run_with_dominators(graph, work, &mut dominators));
            check(graph, layout, verify, work, "global value numbering");
            observe(graph, "global value numbering");
            Ok(())
        })?;
        step1.trim(STEP_MEMORY_KEPT);
    }

    // Check elimination uses both step zones when facts exceed the move limit.
    fits(graph)?;
    let ce_changed = work.scope(|work| check_elimination::run_checked(graph, work, steps));
    for zone in &mut *steps {
        zone.reset();
        zone.trim(STEP_MEMORY_KEPT);
    }
    check(graph, layout, verify, work, "check elimination");
    observe(graph, "check elimination");

    // NB: No remaining pass touches `steps[1]`, so keep a lazily computed `Dominators` there and reuse it across
    //     every consecutive CFG-preserving pass through the post-refinement GVN pass.
    {
        let [step0, step1] = steps;
        step1.scope(|dom_zone| -> Result<(), CompileFailure> {
            let mut dominators = CachedDominators::new_in(dom_zone);

            fits(graph)?;
            let simplify_changed = work.scope(|work| simplify::run_after_check_elimination_checked(graph, work));
            check(graph, layout, verify, work, "simplification");
            observe(graph, "simplification");

            fits(graph)?;
            if ce_changed || simplify_changed {
                work.scope(|work| gvn::run_with_dominators(graph, work, &mut dominators));
            }
            check(graph, layout, verify, work, "global value numbering");
            observe(graph, "global value numbering");

            fits(graph)?;
            let licm_changed = work.scope(|work| licm::run_with_dominators(graph, work, &mut dominators));
            check(graph, layout, verify, work, "loop invariant code motion");
            observe(graph, "loop invariant code motion");

            fits(graph)?;
            let bce_changed =
                work.scope(|work| bounds_check_elimination::run_with_dominators(graph, work, &mut dominators));
            check(graph, layout, verify, work, "bounds check elimination");
            observe(graph, "bounds check elimination");

            fits(graph)?;
            work.scope(|work| interrupt_check_elimination::run_with_dominators(graph, work, &mut dominators));
            check(graph, layout, verify, work, "interrupt check elimination");
            observe(graph, "interrupt check elimination");

            fits(graph)?;
            work.scope(|work| exit_unboxing::run(graph, work));
            check(graph, layout, verify, work, "exit unboxing");
            observe(graph, "exit unboxing");

            fits(graph)?;
            let dce1_changed_cfg = work.scope(|work| dce::run(graph, work).folded_branches);
            if dce1_changed_cfg {
                dominators.invalidate();
            }
            check(graph, layout, verify, work, "dead code elimination");
            observe(graph, "dead code elimination");

            fits(graph)?;
            let ea_changed = work.scope(|work| escape_analysis::run_checked(graph, work, step0));
            step0.reset();
            step0.trim(STEP_MEMORY_KEPT);
            check(graph, layout, verify, work, "escape analysis");
            observe(graph, "escape analysis");

            fits(graph)?;
            if ea_changed || dce1_changed_cfg {
                let dce2_changed_cfg = work.scope(|work| dce::run(graph, work).folded_branches);
                if dce2_changed_cfg {
                    dominators.invalidate();
                }
            }
            check(graph, layout, verify, work, "dead code elimination");
            observe(graph, "dead code elimination");

            fits(graph)?;
            work.scope(|work| enumerated_keys::run(graph, work));
            check(graph, layout, verify, work, "enumerated keys");
            observe(graph, "enumerated keys");

            fits(graph)?;
            let (branch_fusion_changed_cfg, branch_fusion_changed) =
                work.scope(|work| branch_fusion::run_checked(graph, work));
            if branch_fusion_changed_cfg {
                dominators.invalidate();
            }
            check(graph, layout, verify, work, "branch fusion");
            observe(graph, "branch fusion");

            fits(graph)?;
            work.scope(|work| key_strings::run(graph, work));
            check(graph, layout, verify, work, "key strings");
            observe(graph, "key strings");

            // NB: Nodes that took different refinements of one value compute the
            //     same once the refinements are gone, and nothing moves anymore.
            let refinements_changed = work.scope(|work| edit::remove_refinements(graph, work));
            fits(graph)?;
            if licm_changed
                || bce_changed
                || ea_changed
                || branch_fusion_changed
                || refinements_changed
            {
                work.scope(|work| gvn::run_with_dominators(graph, work, &mut dominators));
            }
            Ok(())
        })?;
        step1.trim(STEP_MEMORY_KEPT);
    }

    // NB: Checks that merged took their frame states along, which may have been the last uses of what those refer to.
    // Frame initialization only moves and inserts nodes without frame states.
    // Keep the marks from the last sweep until we can discard unused frame states.
    fits(graph)?;
    steps[0].scope(|step| {
        let sweep = dce::run(graph, step);
        check(graph, layout, verify, work, "refinement removal");
        observe(graph, "refinement removal");
        work.scope(|work| frame_initialization::run(graph, layout, work));
        check(graph, layout, verify, work, "frame initialization");
        work.scope(|work| edit::remove_unused_frame_states(graph, sweep.live_frames, work));
    });
    steps[0].trim(STEP_MEMORY_KEPT);
    work.scope(|work| exit_unboxing::sink_return_boxings(graph, work));
    // NB: Only the final block order puts the cold code last; passes see
    //     every block after its predecessors (except over back edges).
    //     On-stack replacement entries run once per entry, so they are cold
    //     code too, which keeps the blocks they lead to from starting with
    //     their register state.
    for index in 0..graph.osr_entries.len() {
        let (_, block) = graph.osr_entries[index];
        graph.blocks[block.index()].is_cold = true;
    }
    work.scope(|work| edit::move_cold_blocks_last(graph, work));
    check(graph, layout, verify, work, "cold block layout");
    observe(graph, "frame initialization");
    Ok(())
}

fn check(graph: &Graph, layout: &FrameLayout, verify: bool, work: &mut Zone, after: &str) {
    if !verify {
        return;
    }
    // NB: The errors are in the work zone, so the panic happens while it holds them.
    work.scope(|work| {
        if let Err(errors) = verify::verify_with(graph, work).and(verify::verify_frame_writes(graph, layout, work)) {
            panic!(
                "invalid graph after {after}:\n{errors}\n{}",
                crate::ir::dump(graph, layout)
            );
        }
    });
}
