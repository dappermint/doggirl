/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! https://html.spec.whatwg.org/multipage/canvas.html#textmetrics

use core::cell::{Cell, RefCell};

use libgfx_rust::text_layout::glyph_run_ink_bounding_box;
use libjs_rust::api::{Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::canvas_2d::text::ShapedRun;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ActualBoundingBox {
    pub(crate) left: f64,
    pub(crate) right: f64,
    pub(crate) ascent: f64,
    pub(crate) descent: f64,
}

pub(crate) struct PendingActualBoundingBox {
    pub(crate) runs: Vec<ShapedRun>,
    pub(crate) alignment_offset: f32,
    pub(crate) box_left: f32,
    pub(crate) box_right: f32,
    pub(crate) ascent: f32,
    pub(crate) descent: f32,
    pub(crate) baseline_offset: f32,
}

impl PendingActualBoundingBox {
    fn external_memory_bytes(&self) -> usize {
        self.runs.capacity() * size_of::<ShapedRun>()
            + self
                .runs
                .iter()
                .map(|run| run.glyphs.heap_bytes(|_| true))
                .sum::<usize>()
    }

    fn resolve(self) -> ActualBoundingBox {
        let ink_bounds = self
            .runs
            .iter()
            .filter(|run| !run.font.is_invisible())
            .map(|run| glyph_run_ink_bounding_box(&run.font, &run.glyphs, 1.0))
            .filter(|[_, _, width, height]| *width > 0.0 && *height > 0.0)
            .map(|[x, y, width, height]| (x, x + width, y, y + height))
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1), a.2.min(b.2), a.3.max(b.3)));
        let (text_left, text_right, text_top, text_bottom) = match ink_bounds {
            Some((left, right, top, bottom)) => {
                (self.alignment_offset + left, self.alignment_offset + right, top, bottom)
            }
            None => (self.box_left, self.box_right, -self.ascent, self.descent),
        };
        ActualBoundingBox {
            left: f64::from(-text_left),
            right: f64::from(text_right),
            ascent: f64::from(-text_top - self.baseline_offset),
            descent: f64::from(text_bottom + self.baseline_offset),
        }
    }
}

enum ActualBoundingBoxState {
    Pending(PendingActualBoundingBox),
    Resolved(ActualBoundingBox),
}

/// The measurements of a text, in CSS pixels, as the members of TextMetrics describe them.
pub(crate) struct TextMeasurements {
    // x-direction
    pub(crate) width: f64,

    // y-direction (computed eagerly in O(1))
    pub(crate) font_bounding_box_ascent: f64,
    pub(crate) font_bounding_box_descent: f64,
    pub(crate) em_height_ascent: f64,
    pub(crate) em_height_descent: f64,
    pub(crate) hanging_baseline: f64,
    pub(crate) alphabetic_baseline: f64,
    pub(crate) ideographic_baseline: f64,

    pub(crate) pending_actual_bounding_box: PendingActualBoundingBox,
}

#[derive(Trace)]
pub(crate) struct TextMetrics {
    #[gc(untraced)]
    width: f64,
    #[gc(untraced)]
    font_bounding_box_ascent: f64,
    #[gc(untraced)]
    font_bounding_box_descent: f64,
    #[gc(untraced)]
    em_height_ascent: f64,
    #[gc(untraced)]
    em_height_descent: f64,
    #[gc(untraced)]
    hanging_baseline: f64,
    #[gc(untraced)]
    alphabetic_baseline: f64,
    #[gc(untraced)]
    ideographic_baseline: f64,
    #[gc(untraced = "the ink and what measures it hold no cells")]
    actual_bounding_box: RefCell<ActualBoundingBoxState>,
    /// The bytes outside the heap that what measures the ink holds, until it measured the ink.
    #[gc(untraced)]
    unmeasured_ink_bytes: Cell<usize>,
}

impl Wrappable for TextMetrics {
    const OWNS_EXTERNAL_MEMORY: bool = true;
    const COUNTS_EXTERNAL_MEMORY_WHEN_ALLOCATED: bool = true;

    fn external_memory_size(&self) -> usize {
        self.unmeasured_ink_bytes.get()
    }
}

impl TextMetrics {
    pub(crate) fn create(vm: &Vm, measurements: TextMeasurements) -> Ref<Self> {
        let unmeasured_ink_bytes = measurements.pending_actual_bounding_box.external_memory_bytes();
        allocate(vm, |_| Self {
            width: measurements.width,
            font_bounding_box_ascent: measurements.font_bounding_box_ascent,
            font_bounding_box_descent: measurements.font_bounding_box_descent,
            em_height_ascent: measurements.em_height_ascent,
            em_height_descent: measurements.em_height_descent,
            hanging_baseline: measurements.hanging_baseline,
            alphabetic_baseline: measurements.alphabetic_baseline,
            ideographic_baseline: measurements.ideographic_baseline,
            actual_bounding_box: RefCell::new(ActualBoundingBoxState::Pending(
                measurements.pending_actual_bounding_box,
            )),
            unmeasured_ink_bytes: Cell::new(unmeasured_ink_bytes),
        })
    }

    fn resolved_actual_bounding_box(&self) -> ActualBoundingBox {
        if let ActualBoundingBoxState::Resolved(bounds) = *self.actual_bounding_box.borrow() {
            return bounds;
        }
        let mut state = self.actual_bounding_box.borrow_mut();
        let placeholder = ActualBoundingBoxState::Resolved(ActualBoundingBox::default());
        let resolved = match std::mem::replace(&mut *state, placeholder) {
            ActualBoundingBoxState::Pending(pending) => pending.resolve(),
            ActualBoundingBoxState::Resolved(bounds) => bounds,
        };
        *state = ActualBoundingBoxState::Resolved(resolved);
        self.unmeasured_ink_bytes.set(0);
        resolved
    }

    pub(crate) fn width(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.width)
    }

    pub(crate) fn actual_bounding_box_left(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.resolved_actual_bounding_box().left)
    }

    pub(crate) fn actual_bounding_box_right(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.resolved_actual_bounding_box().right)
    }

    pub(crate) fn font_bounding_box_ascent(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.font_bounding_box_ascent)
    }

    pub(crate) fn font_bounding_box_descent(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.font_bounding_box_descent)
    }

    pub(crate) fn actual_bounding_box_ascent(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.resolved_actual_bounding_box().ascent)
    }

    pub(crate) fn actual_bounding_box_descent(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.resolved_actual_bounding_box().descent)
    }

    pub(crate) fn em_height_ascent(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.em_height_ascent)
    }

    pub(crate) fn em_height_descent(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.em_height_descent)
    }

    pub(crate) fn hanging_baseline(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.hanging_baseline)
    }

    pub(crate) fn alphabetic_baseline(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.alphabetic_baseline)
    }

    pub(crate) fn ideographic_baseline(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.ideographic_baseline)
    }
}
