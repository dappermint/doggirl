/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! https://html.spec.whatwg.org/multipage/canvas.html#canvasstate

use crate::bindings::WebIdlResult;
use crate::bindings::world::BrandedCallContext;
use crate::canvas_2d::context::{CanvasKind, CanvasRecorder, RenderingContext2D};

impl<K: CanvasKind> RenderingContext2D<K> {
    /// https://html.spec.whatwg.org/multipage/canvas.html#dom-context-2d-save
    pub(crate) fn save(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<()> {
        // The save() method steps are to push a copy of the current drawing state onto the drawing state stack.
        self.push_drawing_state(cx.vm());
        Ok(())
    }

    /// https://html.spec.whatwg.org/multipage/canvas.html#dom-context-2d-restore
    pub(crate) fn restore(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<()> {
        // The restore() method steps are to pop the top entry in the drawing state stack, and reset the drawing state
        // it describes. If there is no saved state, then the method must do nothing.
        let (popped, had_compositor_save) = self.pop_drawing_state(cx.vm());
        if !popped {
            return Ok(());
        }
        // NB: The current default path is not part of the drawing state.
        self.keep_path_in_place();

        if had_compositor_save {
            self.record_if_ready(CanvasRecorder::restore);
            self.clear_flushed_transform();
        }
        Ok(())
    }

    /// https://html.spec.whatwg.org/multipage/canvas.html#dom-context-2d-reset
    pub(crate) fn reset(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<()> {
        // The reset() method steps are to reset the rendering context to its default state.
        self.reset_to_default_state();
        Ok(())
    }

    /// https://html.spec.whatwg.org/multipage/canvas.html#dom-context-2d-iscontextlost
    pub(crate) fn is_context_lost(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
        // The isContextLost() method steps are to return this's context lost.
        Ok(self.context_is_lost())
    }
}
