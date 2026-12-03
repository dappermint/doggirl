/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The tape of a 2D canvas: the records that a recorder writes for the commands of the canvas, and how the compositor
//! reads a tape that it received.

use super::builder::{append_record, append_record_with, for_each_command};
use super::commands::*;
use super::ffi_bytes::FfiBytes;
use libgfx_rust::path::Path;
use libgfx_rust::{
    AffineTransform, CapStyle, Color, CompositingAndBlendingOperator, FloatPoint, FloatRect, IntPoint, JoinStyle,
    ScalingMode, WindingRule,
};

/// The stops of a gradient, as parallel arrays of colors and positions.
#[derive(Clone, Copy, Debug, Default)]
pub struct ColorStops<'a> {
    pub colors: &'a [Color],
    pub positions: &'a [f32],
}

/// The fill or stroke style of a draw. A pattern names its image by the id it travels with beside the tape.
#[derive(Clone, Copy, Debug)]
pub enum Paint<'a> {
    Color(Color),
    LinearGradient {
        start_point: FloatPoint,
        end_point: FloatPoint,
        color_stops: ColorStops<'a>,
    },
    RadialGradient {
        start_center: FloatPoint,
        start_radius: f32,
        end_center: FloatPoint,
        end_radius: f32,
        color_stops: ColorStops<'a>,
    },
    ConicGradient {
        center: FloatPoint,
        start_angle: f32,
        color_stops: ColorStops<'a>,
    },
    Pattern {
        image: Option<ImageFrameResourceId>,
        repetition: Canvas2DPatternRepetition,
        transform: Option<AffineTransform>,
    },
}

/// How a draw composites: the serialized filter graph of the context if it has one, the global alpha, the
/// compositing and blending operator, and the shadow that the draw casts if it casts one.
#[derive(Clone, Copy, Debug)]
pub struct Compositing<'a> {
    pub filter: Option<&'a [u8]>,
    pub filter_in_bitmap_space: bool,
    pub global_alpha: f32,
    pub compositing_and_blending_operator: CompositingAndBlendingOperator,
    pub shadow: Option<Canvas2DShadow>,
}

impl Default for Compositing<'_> {
    fn default() -> Self {
        Self {
            filter: None,
            filter_in_bitmap_space: false,
            global_alpha: 1.0,
            compositing_and_blending_operator: CompositingAndBlendingOperator::SourceOver,
            shadow: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Stroke<'a> {
    pub thickness: f32,
    pub cap_style: CapStyle,
    pub join_style: JoinStyle,
    pub miter_limit: f32,
    pub dash_array: &'a [f32],
    pub dash_offset: f32,
}

// The data a record carries after its command struct, appended directly onto the destination tape.
// Its spans are offsets into the payload, which starts with the command struct at `payload_start`.
struct InlineData<'a> {
    payload_start: usize,
    bytes: &'a mut Vec<u8>,
}

impl<'a> InlineData<'a> {
    fn new(bytes: &'a mut Vec<u8>, payload_start: usize) -> Self {
        Self { payload_start, bytes }
    }

    fn align(&mut self, alignment: usize) -> usize {
        let offset = (self.bytes.len() - self.payload_start).next_multiple_of(alignment);
        self.bytes.resize(self.payload_start + offset, 0);
        offset
    }

    fn append(&mut self, data: &[u8], alignment: usize) -> DisplayListDataSpan {
        if data.is_empty() {
            return DisplayListDataSpan::default();
        }
        let offset = self.align(alignment);
        self.bytes.extend_from_slice(data);
        DisplayListDataSpan {
            offset: u32::try_from(offset).expect("canvas 2D record exceeds u32"),
            size: u32::try_from(data.len()).expect("canvas 2D record exceeds u32"),
        }
    }

    fn append_objects<T: FfiBytes>(&mut self, objects: &[T]) -> DisplayListDataSpan {
        if objects.is_empty() {
            return DisplayListDataSpan::default();
        }
        let size = std::mem::size_of::<T>();
        let total = std::mem::size_of_val(objects);
        let alignment = std::mem::align_of::<T>();
        let offset = self.align(alignment);
        let start = self.payload_start + offset;
        self.bytes.resize(start + total, 0);
        for (object, out) in objects
            .iter()
            .zip(self.bytes[start..start + total].chunks_exact_mut(size))
        {
            object.write_ffi_bytes(out);
        }
        DisplayListDataSpan {
            offset: u32::try_from(offset).expect("canvas 2D record exceeds u32"),
            size: u32::try_from(total).expect("canvas 2D record exceeds u32"),
        }
    }

    fn append_paint(&mut self, paint: &Paint) -> Canvas2DPaint {
        let mut record = Canvas2DPaint::default();
        let append_color_stops = |inline_data: &mut Self, color_stops: &ColorStops| {
            debug_assert_eq!(color_stops.colors.len(), color_stops.positions.len());
            DisplayListGradientColorStops {
                colors: inline_data.append_objects(color_stops.colors),
                positions: inline_data.append_objects(color_stops.positions),
                repeating: false,
            }
        };
        match *paint {
            Paint::Color(color) => {
                record.kind = Canvas2DPaintKind::Color;
                record.color = color;
            }
            Paint::LinearGradient {
                start_point,
                end_point,
                color_stops,
            } => {
                record.kind = Canvas2DPaintKind::LinearGradient;
                record.start_point = start_point;
                record.end_point = end_point;
                record.color_stops = append_color_stops(self, &color_stops);
            }
            Paint::RadialGradient {
                start_center,
                start_radius,
                end_center,
                end_radius,
                color_stops,
            } => {
                record.kind = Canvas2DPaintKind::RadialGradient;
                record.start_point = start_center;
                record.start_radius = start_radius;
                record.end_point = end_center;
                record.end_radius = end_radius;
                record.color_stops = append_color_stops(self, &color_stops);
            }
            Paint::ConicGradient {
                center,
                start_angle,
                color_stops,
            } => {
                record.kind = Canvas2DPaintKind::ConicGradient;
                record.start_point = center;
                record.start_angle = start_angle;
                record.color_stops = append_color_stops(self, &color_stops);
            }
            Paint::Pattern {
                image,
                repetition,
                transform,
            } => {
                record.kind = Canvas2DPaintKind::Pattern;
                record.pattern_has_image = image.is_some();
                record.pattern_image_id = image.unwrap_or_default();
                record.pattern_repetition = repetition;
                record.pattern_transform = transform.into();
            }
        }
        record
    }

    fn append_compositing(&mut self, compositing: &Compositing) -> Canvas2DCompositing {
        Canvas2DCompositing {
            filter: compositing
                .filter
                .map_or_else(DisplayListDataSpan::default, |filter| self.append(filter, 1)),
            has_filter: compositing.filter.is_some(),
            filter_in_bitmap_space: compositing.filter_in_bitmap_space,
            global_alpha: compositing.global_alpha,
            compositing_and_blending_operator: compositing.compositing_and_blending_operator,
            has_shadow: compositing.shadow.is_some(),
            shadow: compositing.shadow.unwrap_or_default(),
        }
    }

    fn append_path(&mut self, path: &[u8]) -> DisplayListDataSpan {
        self.append(path, std::mem::align_of::<u32>())
    }

    fn append_path_geometry(&mut self, path: &Path) -> DisplayListDataSpan {
        let offset = self.align(std::mem::align_of::<u32>());
        let before = self.bytes.len();
        path.serialize_append_to(self.bytes);
        let size = self.bytes.len() - before;
        DisplayListDataSpan {
            offset: u32::try_from(offset).expect("canvas 2D record exceeds u32"),
            size: u32::try_from(size).expect("canvas 2D record exceeds u32"),
        }
    }

    fn append_rect_path(&mut self, x: f32, y: f32, width: f32, height: f32, closed: bool) -> DisplayListDataSpan {
        let offset = self.align(std::mem::align_of::<u32>());
        let before = self.bytes.len();
        Path::serialize_rect_append_to(x, y, width, height, closed, self.bytes);
        let size = self.bytes.len() - before;
        DisplayListDataSpan {
            offset: u32::try_from(offset).expect("canvas 2D record exceeds u32"),
            size: u32::try_from(size).expect("canvas 2D record exceeds u32"),
        }
    }
}

/// Appends records of a 2D canvas directly onto an existing byte tape without intermediate copies.
pub struct TapeAppender<'a> {
    bytes: &'a mut Vec<u8>,
}

impl<'a> TapeAppender<'a> {
    pub fn new(bytes: &'a mut Vec<u8>) -> Self {
        Self { bytes }
    }

    fn append_with_inline<C: DisplayListCommand>(&mut self, build: impl FnOnce(&mut InlineData<'_>) -> C) {
        append_record_with(self.bytes, |bytes, payload_start| {
            let mut inline_data = InlineData::new(bytes, payload_start);
            build(&mut inline_data)
        });
    }

    fn append_plain<C: DisplayListCommand>(&mut self, command: &C) {
        append_record(self.bytes, command, &[]);
    }

    /// `path` is a serialized `libgfx_rust::path::Path`.
    pub fn fill_path(&mut self, path: &[u8], paint: &Paint, winding_rule: WindingRule, compositing: &Compositing) {
        self.append_with_inline(|inline_data| Canvas2DFillPath {
            path_data: inline_data.append_path(path),
            paint: inline_data.append_paint(paint),
            winding_rule,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn fill_path_geometry(
        &mut self,
        path: &Path,
        paint: &Paint,
        winding_rule: WindingRule,
        compositing: &Compositing,
    ) {
        self.append_with_inline(|inline_data| Canvas2DFillPath {
            path_data: inline_data.append_path_geometry(path),
            paint: inline_data.append_paint(paint),
            winding_rule,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn fill_rect(&mut self, rect: FloatRect, paint: &Paint, compositing: &Compositing) {
        self.append_with_inline(|inline_data| Canvas2DFillRect {
            rect,
            paint: inline_data.append_paint(paint),
            compositing: inline_data.append_compositing(compositing),
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fill_rect_path(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        paint: &Paint,
        winding_rule: WindingRule,
        compositing: &Compositing,
    ) {
        self.append_with_inline(|inline_data| Canvas2DFillPath {
            path_data: inline_data.append_rect_path(x, y, width, height, false),
            paint: inline_data.append_paint(paint),
            winding_rule,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    /// `path` is a serialized `libgfx_rust::path::Path`.
    pub fn stroke_path(&mut self, path: &[u8], paint: &Paint, stroke: &Stroke, compositing: &Compositing) {
        self.append_with_inline(|inline_data| Canvas2DStrokePath {
            path_data: inline_data.append_path(path),
            paint: inline_data.append_paint(paint),
            thickness: stroke.thickness,
            cap_style: stroke.cap_style,
            join_style: stroke.join_style,
            miter_limit: stroke.miter_limit,
            dash_array: inline_data.append_objects(stroke.dash_array),
            dash_offset: stroke.dash_offset,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn stroke_path_geometry(&mut self, path: &Path, paint: &Paint, stroke: &Stroke, compositing: &Compositing) {
        self.append_with_inline(|inline_data| Canvas2DStrokePath {
            path_data: inline_data.append_path_geometry(path),
            paint: inline_data.append_paint(paint),
            thickness: stroke.thickness,
            cap_style: stroke.cap_style,
            join_style: stroke.join_style,
            miter_limit: stroke.miter_limit,
            dash_array: inline_data.append_objects(stroke.dash_array),
            dash_offset: stroke.dash_offset,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn stroke_rect(&mut self, rect: FloatRect, paint: &Paint, stroke: &Stroke, compositing: &Compositing) {
        self.append_with_inline(|inline_data| Canvas2DStrokeRect {
            rect,
            paint: inline_data.append_paint(paint),
            thickness: stroke.thickness,
            cap_style: stroke.cap_style,
            join_style: stroke.join_style,
            miter_limit: stroke.miter_limit,
            dash_array: inline_data.append_objects(stroke.dash_array),
            dash_offset: stroke.dash_offset,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rect_path(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        paint: &Paint,
        stroke: &Stroke,
        compositing: &Compositing,
    ) {
        self.append_with_inline(|inline_data| Canvas2DStrokePath {
            path_data: inline_data.append_rect_path(x, y, width, height, true),
            paint: inline_data.append_paint(paint),
            thickness: stroke.thickness,
            cap_style: stroke.cap_style,
            join_style: stroke.join_style,
            miter_limit: stroke.miter_limit,
            dash_array: inline_data.append_objects(stroke.dash_array),
            dash_offset: stroke.dash_offset,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn draw_glyph_runs(
        &mut self,
        runs: &[Canvas2DGlyphRun],
        glyphs: &[DisplayListGlyph],
        translation: FloatPoint,
        horizontal_scale: f32,
        paint: &Paint,
        compositing: &Compositing,
    ) {
        self.append_with_inline(|inline_data| Canvas2DDrawGlyphRuns {
            runs: inline_data.append_objects(runs),
            glyphs: inline_data.append_objects(glyphs),
            translation,
            horizontal_scale,
            paint: inline_data.append_paint(paint),
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn clear_rect(&mut self, rect: FloatRect, color: Color) {
        self.append_plain(&Canvas2DClearRect { rect, color });
    }

    pub fn draw_image_frame(
        &mut self,
        frame_id: ImageFrameResourceId,
        dst_rect: FloatRect,
        src_rect: FloatRect,
        scaling_mode: ScalingMode,
        compositing: &Compositing,
    ) {
        self.append_with_inline(|inline_data| Canvas2DDrawImageFrame {
            frame_id,
            dst_rect,
            src_rect,
            scaling_mode,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn draw_canvas(
        &mut self,
        source_canvas_id: CanvasId,
        dst_rect: FloatRect,
        src_rect: FloatRect,
        scaling_mode: ScalingMode,
        compositing: &Compositing,
    ) {
        self.append_with_inline(|inline_data| Canvas2DDrawCanvas {
            source_canvas_id,
            dst_rect,
            src_rect,
            scaling_mode,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn draw_video_frame(
        &mut self,
        video_sink_handle: u64,
        generation: u64,
        dst_rect: FloatRect,
        src_rect: FloatRect,
        scaling_mode: ScalingMode,
        compositing: &Compositing,
    ) {
        self.append_with_inline(|inline_data| Canvas2DDrawVideoFrame {
            video_sink_handle,
            generation,
            dst_rect,
            src_rect,
            scaling_mode,
            compositing: inline_data.append_compositing(compositing),
        });
    }

    pub fn set_transform(&mut self, transform: AffineTransform) {
        self.append_plain(&Canvas2DSetTransform { transform });
    }

    pub fn save(&mut self) {
        self.append_plain(&Canvas2DSave::default());
    }

    pub fn restore(&mut self) {
        self.append_plain(&Canvas2DRestore::default());
    }

    /// `path` is a serialized `libgfx_rust::path::Path`.
    pub fn clip_path(&mut self, path: &[u8], winding_rule: WindingRule) {
        self.append_with_inline(|inline_data| Canvas2DClipPath {
            path_data: inline_data.append_path(path),
            winding_rule,
        });
    }

    pub fn clip_path_geometry(&mut self, path: &Path, winding_rule: WindingRule) {
        self.append_with_inline(|inline_data| Canvas2DClipPath {
            path_data: inline_data.append_path_geometry(path),
            winding_rule,
        });
    }

    pub fn reset(&mut self) {
        self.append_plain(&Canvas2DReset::default());
    }

    pub fn clear_canvas(&mut self, color: Color) {
        self.append_plain(&Canvas2DClearCanvas { color });
    }

    pub fn put_image_frame(&mut self, frame_id: ImageFrameResourceId, position: IntPoint) {
        self.append_plain(&Canvas2DPutImageFrame { frame_id, position });
    }
}

/// Writes the records of the commands of a 2D canvas to a tape, which a recorder hands on and clears.
#[derive(Default)]
pub struct TapeWriter {
    bytes: Vec<u8>,
}

impl TapeWriter {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
    }

    fn appender(&mut self) -> TapeAppender<'_> {
        TapeAppender::new(&mut self.bytes)
    }

    /// `path` is a serialized `libgfx_rust::path::Path`.
    pub fn fill_path(&mut self, path: &[u8], paint: &Paint, winding_rule: WindingRule, compositing: &Compositing) {
        self.appender().fill_path(path, paint, winding_rule, compositing);
    }

    /// `path` is a serialized `libgfx_rust::path::Path`.
    pub fn stroke_path(&mut self, path: &[u8], paint: &Paint, stroke: &Stroke, compositing: &Compositing) {
        self.appender().stroke_path(path, paint, stroke, compositing);
    }

    pub fn fill_rect(&mut self, rect: FloatRect, paint: &Paint, compositing: &Compositing) {
        self.appender().fill_rect(rect, paint, compositing);
    }

    pub fn stroke_rect(&mut self, rect: FloatRect, paint: &Paint, stroke: &Stroke, compositing: &Compositing) {
        self.appender().stroke_rect(rect, paint, stroke, compositing);
    }

    pub fn draw_glyph_runs(
        &mut self,
        runs: &[Canvas2DGlyphRun],
        glyphs: &[DisplayListGlyph],
        translation: FloatPoint,
        horizontal_scale: f32,
        paint: &Paint,
        compositing: &Compositing,
    ) {
        self.appender()
            .draw_glyph_runs(runs, glyphs, translation, horizontal_scale, paint, compositing);
    }

    pub fn clear_rect(&mut self, rect: FloatRect, color: Color) {
        self.appender().clear_rect(rect, color);
    }

    pub fn draw_image_frame(
        &mut self,
        frame_id: ImageFrameResourceId,
        dst_rect: FloatRect,
        src_rect: FloatRect,
        scaling_mode: ScalingMode,
        compositing: &Compositing,
    ) {
        self.appender()
            .draw_image_frame(frame_id, dst_rect, src_rect, scaling_mode, compositing);
    }

    pub fn draw_canvas(
        &mut self,
        source_canvas_id: CanvasId,
        dst_rect: FloatRect,
        src_rect: FloatRect,
        scaling_mode: ScalingMode,
        compositing: &Compositing,
    ) {
        self.appender()
            .draw_canvas(source_canvas_id, dst_rect, src_rect, scaling_mode, compositing);
    }

    pub fn draw_video_frame(
        &mut self,
        video_sink_handle: u64,
        generation: u64,
        dst_rect: FloatRect,
        src_rect: FloatRect,
        scaling_mode: ScalingMode,
        compositing: &Compositing,
    ) {
        self.appender().draw_video_frame(
            video_sink_handle,
            generation,
            dst_rect,
            src_rect,
            scaling_mode,
            compositing,
        );
    }

    pub fn set_transform(&mut self, transform: AffineTransform) {
        self.appender().set_transform(transform);
    }

    pub fn save(&mut self) {
        self.appender().save();
    }

    pub fn restore(&mut self) {
        self.appender().restore();
    }

    /// `path` is a serialized `libgfx_rust::path::Path`.
    pub fn clip_path(&mut self, path: &[u8], winding_rule: WindingRule) {
        self.appender().clip_path(path, winding_rule);
    }

    pub fn reset(&mut self) {
        self.appender().reset();
    }

    pub fn clear_canvas(&mut self, color: Color) {
        self.appender().clear_canvas(color);
    }

    pub fn put_image_frame(&mut self, frame_id: ImageFrameResourceId, position: IntPoint) {
        self.appender().put_image_frame(frame_id, position);
    }
}

/// Calls `play` with the type and the payload of each record of a tape that passed `validate_canvas_2d_tape`, in order.
pub fn for_each_canvas_2d_command<'a>(tape: &'a [u8], mut play: impl FnMut(DisplayListCommandType, &'a [u8])) {
    for_each_command(tape, |header, _, payload| {
        debug_assert!(header.command_type.is_canvas_2d());
        play(header.command_type, payload);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_list::builder::{HEADER_SIZE, read_command, read_header};
    use crate::display_list::nested_records::span_bytes;
    use crate::display_list::storage::write_run_with_zeroed_padding;
    use crate::display_list::validate::validate_canvas_2d_tape;
    use crate::display_list::validate::validate_tape;
    use libgfx_rust::IntRect;
    use libgfx_rust::filter::Filter;

    fn records(tape: &[u8]) -> Vec<(DisplayListCommandType, Vec<u8>)> {
        let mut records = Vec::new();
        for_each_command(tape, |header, _, payload| {
            records.push((header.command_type, payload.to_vec()));
        });
        records
    }

    fn linear_gradient<'a>(colors: &'a [Color], positions: &'a [f32]) -> Paint<'a> {
        Paint::LinearGradient {
            start_point: FloatPoint { x: 1.0, y: 2.0 },
            end_point: FloatPoint { x: 3.0, y: 4.0 },
            color_stops: ColorStops { colors, positions },
        }
    }

    #[test]
    fn a_fill_carries_its_path_its_paint_and_its_filter_inline() {
        let colors = [Color(0xff00_00ff), Color(0xffff_0000)];
        let positions = [0.0, 1.0];
        let path = [1u8, 2, 3, 4, 5];
        let filter = Filter::hue_rotate(90.0, None).serialize();
        let mut writer = TapeWriter::default();
        writer.fill_path(
            &path,
            &linear_gradient(&colors, &positions),
            WindingRule::EvenOdd,
            &Compositing {
                filter: Some(&filter),
                filter_in_bitmap_space: true,
                global_alpha: 0.5,
                compositing_and_blending_operator: CompositingAndBlendingOperator::Multiply,
                shadow: None,
            },
        );
        assert_eq!(validate_canvas_2d_tape(writer.bytes()), Ok(()));
        let header = read_header(writer.bytes());
        assert_eq!(header.inline_clip_count, 0);
        let records = records(writer.bytes());
        assert_eq!(records.len(), 1);
        let (command_type, payload) = &records[0];
        assert_eq!(*command_type, DisplayListCommandType::Canvas2DFillPath);
        let command = read_command::<Canvas2DFillPath>(payload);
        assert_eq!(span_bytes(payload, command.path_data), path);
        assert_eq!(command.paint.kind, Canvas2DPaintKind::LinearGradient);
        assert_eq!(command.paint.end_point, FloatPoint { x: 3.0, y: 4.0 });
        let stop_colors: Vec<u32> = span_bytes(payload, command.paint.color_stops.colors)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_ne_bytes(*bytes))
            .collect();
        assert_eq!(stop_colors, [0xff00_00ff, 0xffff_0000]);
        assert_eq!(command.paint.color_stops.positions.size, 8);
        assert_eq!(command.paint.color_stops.positions.offset % 4, 0);
        assert_eq!(command.winding_rule, WindingRule::EvenOdd);
        assert!(command.compositing.has_filter);
        assert!(command.compositing.filter_in_bitmap_space);
        assert_eq!(span_bytes(payload, command.compositing.filter), filter);
        assert_eq!(command.compositing.global_alpha, 0.5);
        assert_eq!(
            command.compositing.compositing_and_blending_operator,
            CompositingAndBlendingOperator::Multiply
        );
    }

    #[test]
    fn records_follow_each_other_in_recording_order() {
        let mut writer = TapeWriter::default();
        writer.save();
        writer.set_transform(AffineTransform {
            values: [2.0, 0.0, 0.0, 2.0, 5.0, 6.0],
        });
        writer.clear_rect(FloatRect::new(0.0, 0.0, 10.0, 10.0), Color(0));
        writer.clip_path(&[4, 4, 4, 4], WindingRule::Nonzero);
        writer.draw_glyph_runs(
            &[Canvas2DGlyphRun {
                font_id: FontResourceId(7),
                glyph_count: 1,
            }],
            &[DisplayListGlyph {
                position: FloatPoint { x: 1.0, y: 0.0 },
                glyph_id: 42,
            }],
            FloatPoint { x: 10.0, y: 20.0 },
            1.0,
            &Paint::Color(Color(0xff00_ff00)),
            &Compositing::default(),
        );
        writer.restore();
        writer.reset();
        writer.clear_canvas(Color(0xff00_0000));
        assert_eq!(validate_canvas_2d_tape(writer.bytes()), Ok(()));
        let types: Vec<_> = records(writer.bytes())
            .into_iter()
            .map(|(command_type, _)| command_type)
            .collect();
        assert_eq!(
            types,
            [
                DisplayListCommandType::Canvas2DSave,
                DisplayListCommandType::Canvas2DSetTransform,
                DisplayListCommandType::Canvas2DClearRect,
                DisplayListCommandType::Canvas2DClipPath,
                DisplayListCommandType::Canvas2DDrawGlyphRuns,
                DisplayListCommandType::Canvas2DRestore,
                DisplayListCommandType::Canvas2DReset,
                DisplayListCommandType::Canvas2DClearCanvas,
            ]
        );
        assert_eq!(writer.bytes().len() % 8, 0);
    }

    #[test]
    fn a_filter_that_the_player_cannot_build_is_rejected() {
        let validate = |filter: &[u8]| {
            let mut writer = TapeWriter::default();
            writer.fill_path(
                &[1],
                &Paint::Color(Color(0xff00_0000)),
                WindingRule::Nonzero,
                &Compositing {
                    filter: Some(filter),
                    ..Compositing::default()
                },
            );
            validate_canvas_2d_tape(writer.bytes())
        };
        let blur = Filter::blur(2.0, 2.0, None).serialize();
        assert_eq!(validate(&blur), Ok(()));

        let malformed = Err("Display list command has a malformed filter");
        assert_eq!(validate(&[]), malformed);
        assert_eq!(validate(&blur[..blur.len() - 1]), malformed);
        assert_eq!(validate(&[blur.as_slice(), &[0]].concat()), malformed);
        assert_eq!(validate(&[0xff]), malformed);

        let image = Filter::Image {
            frame_id: 1,
            src_rect: IntRect::new(0, 0, 1, 1),
            dest_rect: IntRect::new(0, 0, 1, 1).to_float(),
            scaling_mode: libgfx_rust::ScalingMode::NearestNeighbor,
        };
        // The images of an SVG filter's feImage primitives come with the draw that applies it.
        assert_eq!(
            validate(&Filter::compose(Filter::blur(2.0, 2.0, None), image).serialize()),
            Ok(())
        );
    }

    #[test]
    fn a_draw_without_a_filter_carries_no_filter_bytes() {
        let mut writer = TapeWriter::default();
        writer.draw_image_frame(
            ImageFrameResourceId(3),
            FloatRect::new(0.0, 0.0, 4.0, 4.0),
            FloatRect::new(0.0, 0.0, 2.0, 2.0),
            ScalingMode::NearestNeighbor,
            &Compositing::default(),
        );
        let records = records(writer.bytes());
        let command = read_command::<Canvas2DDrawImageFrame>(&records[0].1);
        assert!(!command.compositing.has_filter);
        assert!(command.compositing.filter.is_empty());
        assert_eq!(command.frame_id, ImageFrameResourceId(3));
        assert_eq!(
            records[0].1.len(),
            size_of::<Canvas2DDrawImageFrame>().next_multiple_of(8)
        );
    }

    #[test]
    fn a_pattern_without_an_image_says_so() {
        let mut writer = TapeWriter::default();
        writer.stroke_path(
            &[1],
            &Paint::Pattern {
                image: None,
                repetition: Canvas2DPatternRepetition::RepeatY,
                transform: Some(AffineTransform {
                    values: [1.0, 0.0, 0.0, 1.0, 3.0, 4.0],
                }),
            },
            &Stroke {
                thickness: 2.0,
                cap_style: CapStyle::Round,
                join_style: JoinStyle::Bevel,
                miter_limit: 10.0,
                dash_array: &[1.0, 2.0],
                dash_offset: 0.5,
            },
            &Compositing::default(),
        );
        assert_eq!(validate_canvas_2d_tape(writer.bytes()), Ok(()));
        let records = records(writer.bytes());
        let command = read_command::<Canvas2DStrokePath>(&records[0].1);
        assert!(!command.paint.pattern_has_image);
        assert_eq!(command.paint.pattern_repetition, Canvas2DPatternRepetition::RepeatY);
        assert_eq!(command.paint.pattern_transform.get().unwrap().values[4], 3.0);
        assert_eq!(command.dash_array.size, 8);
    }

    #[test]
    fn a_tape_holds_only_the_commands_of_its_kind() {
        let mut writer = TapeWriter::default();
        writer.save();
        let mut run_bytes = vec![0u8; size_of::<DisplayListCommandRun>()];
        write_run_with_zeroed_padding(
            &DisplayListCommandRun {
                offset: 0,
                size: u32::try_from(writer.bytes().len()).unwrap(),
                ..Default::default()
            },
            &mut run_bytes,
        );
        assert_eq!(
            validate_tape(writer.bytes(), &run_bytes),
            Err("Display list holds a command of the canvas 2D stream")
        );
        let mut page_records = Vec::new();
        append_record(
            &mut page_records,
            &FillRect {
                rect: IntRect::new(0, 0, 1, 1),
                color: Color(0),
                compositing_and_blending_operator: CompositingAndBlendingOperator::Normal,
                background_color_animation_effect: EffectNodeIndex::NONE,
            },
            &[],
        );
        assert_eq!(
            validate_canvas_2d_tape(&page_records),
            Err("Canvas 2D stream holds a command of a display list")
        );
    }

    #[test]
    fn a_global_alpha_outside_0_to_1_is_rejected() {
        for (global_alpha, valid) in [
            (0.0, true),
            (1.0, true),
            (-0.5, false),
            (1.5, false),
            (f32::NAN, false),
            (f32::INFINITY, false),
        ] {
            let mut writer = TapeWriter::default();
            writer.fill_path(
                &[1],
                &Paint::Color(Color(0xff00_0000)),
                WindingRule::Nonzero,
                &Compositing {
                    global_alpha,
                    ..Compositing::default()
                },
            );
            let expected = if valid {
                Ok(())
            } else {
                Err("Canvas 2D stream command has a global alpha outside 0 to 1")
            };
            assert_eq!(validate_canvas_2d_tape(writer.bytes()), expected);
        }
    }

    #[test]
    fn glyph_runs_that_do_not_split_their_glyphs_exactly_are_rejected() {
        let glyph = DisplayListGlyph {
            position: FloatPoint { x: 0.0, y: 0.0 },
            glyph_id: 1,
        };
        let run = |glyph_count| Canvas2DGlyphRun {
            font_id: FontResourceId(1),
            glyph_count,
        };
        for (runs, scale, expected) in [
            (vec![run(1), run(1)], 1.0, Ok(())),
            (vec![run(2), run(0)], 0.5, Ok(())),
            (vec![run(1)], 1.0, Err("Canvas glyph runs do not cover their glyphs")),
            (
                vec![run(2), run(1)],
                1.0,
                Err("Canvas glyph runs do not cover their glyphs"),
            ),
            (
                vec![run(u64::MAX), run(3)],
                1.0,
                Err("Canvas glyph runs do not cover their glyphs"),
            ),
            (
                vec![run(2)],
                f32::NAN,
                Err("Canvas glyph runs have a horizontal scale that is not finite"),
            ),
        ] {
            let mut writer = TapeWriter::default();
            writer.draw_glyph_runs(
                &runs,
                &[glyph, glyph],
                FloatPoint { x: 0.0, y: 0.0 },
                scale,
                &Paint::Color(Color(0xff00_0000)),
                &Compositing::default(),
            );
            assert_eq!(validate_canvas_2d_tape(writer.bytes()), expected);
        }
    }

    #[test]
    fn a_span_outside_its_payload_is_rejected() {
        let mut writer = TapeWriter::default();
        writer.clip_path(&[1, 2, 3, 4], WindingRule::Nonzero);
        let mut tape = writer.bytes().to_vec();
        let size_offset = HEADER_SIZE
            + std::mem::offset_of!(Canvas2DClipPath, path_data)
            + std::mem::offset_of!(DisplayListDataSpan, size);
        tape[size_offset..size_offset + 4].copy_from_slice(&1000u32.to_ne_bytes());
        assert_eq!(
            validate_canvas_2d_tape(&tape),
            Err("Display list span exceeds its command payload")
        );
        let mut tape = writer.bytes().to_vec();
        tape[HEADER_SIZE + std::mem::offset_of!(Canvas2DClipPath, winding_rule)] = 7;
        assert_eq!(
            validate_canvas_2d_tape(&tape),
            Err("Display list command has an invalid enum value")
        );
    }

    #[test]
    fn fill_and_stroke_rect_commands_round_trip() {
        let mut writer = TapeWriter::default();
        let rect = FloatRect::new(10.0, 20.0, 30.0, 40.0);
        writer.fill_rect(rect, &Paint::Color(Color(0xff11_2233)), &Compositing::default());
        writer.stroke_rect(
            rect,
            &Paint::Color(Color(0xff44_5566)),
            &Stroke {
                thickness: 2.5,
                cap_style: CapStyle::Square,
                join_style: JoinStyle::Round,
                miter_limit: 8.0,
                dash_array: &[3.0, 1.5],
                dash_offset: 0.5,
            },
            &Compositing {
                global_alpha: 0.75,
                ..Compositing::default()
            },
        );
        assert_eq!(validate_canvas_2d_tape(writer.bytes()), Ok(()));
        let recs = records(writer.bytes());
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].0, DisplayListCommandType::Canvas2DFillRect);
        let fill = read_command::<Canvas2DFillRect>(&recs[0].1);
        assert_eq!(fill.rect, rect);
        assert_eq!(fill.paint.color, Color(0xff11_2233));

        assert_eq!(recs[1].0, DisplayListCommandType::Canvas2DStrokeRect);
        let stroke = read_command::<Canvas2DStrokeRect>(&recs[1].1);
        assert_eq!(stroke.rect, rect);
        assert_eq!(stroke.thickness, 2.5);
        assert_eq!(stroke.cap_style, CapStyle::Square);
        assert_eq!(stroke.join_style, JoinStyle::Round);
        assert_eq!(stroke.dash_array.size, 8);
        assert_eq!(stroke.compositing.global_alpha, 0.75);
    }
}
