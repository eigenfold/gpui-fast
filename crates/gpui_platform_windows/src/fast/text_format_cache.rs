//! Caches configured `IDWriteTextFormat1` objects and shapes cached lines
//! under `DirectWriteState`'s shared read lock.

use std::cmp::Ordering;
use std::ffi::c_void;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use gpui::{
    FontId, FontRun, GlyphId, LineLayout, Pixels, ShapedGlyph, ShapedGlyphs, ShapedRun, point, px,
};
use gpui_util::{ResultExt, collections::FxHashMap};
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::{DWRITE_E_UNSUPPORTEDOPERATION, E_INVALIDARG, E_NOTIMPL},
        Graphics::DirectWrite::{
            DWRITE_GLYPH_RUN, DWRITE_GLYPH_RUN_DESCRIPTION, DWRITE_HIT_TEST_METRICS,
            DWRITE_MATRIX, DWRITE_MEASURING_MODE, DWRITE_STRIKETHROUGH, DWRITE_TEXT_METRICS,
            DWRITE_TEXT_RANGE, DWRITE_UNDERLINE, IDWriteFontFace3, IDWriteInlineObject,
            IDWritePixelSnapping_Impl, IDWriteTextFormat1, IDWriteTextLayout, IDWriteTextRenderer,
            IDWriteTextRenderer_Impl,
        },
    },
    core::{BOOL, Error, IUnknown, Interface, Ref, implement},
};

use crate::direct_write::{
    DirectWriteState, DirectWriteTextSystem, StringIndexConverter, glyph_utf16_start_indices,
    is_line_separator, slice_from_nullable,
};

/// Bounds the cache for text shown at many sizes, as while zooming. An
/// interface uses a few dozen font, size and direction combinations.
const MAX_FORMATS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct FormatKey {
    font_id: FontId,
    font_size_bits: u32,
    tab_interval_bits: Option<u32>,
    right_to_left: bool,
}

impl FormatKey {
    fn from_parts(
        font_id: FontId,
        font_size: Pixels,
        tab_interval: Option<Pixels>,
        right_to_left: bool,
    ) -> Self {
        Self {
            font_id,
            font_size_bits: font_size.as_f32().to_bits(),
            tab_interval_bits: tab_interval.map(|interval| interval.as_f32().to_bits()),
            right_to_left,
        }
    }
}

pub(crate) struct TextFormatCache {
    formats: FxHashMap<FormatKey, IDWriteTextFormat1>,
    read_renderer: IDWriteTextRenderer,
    #[cfg(test)]
    pub(crate) formats_created: usize,
    #[cfg(test)]
    read_path_hits: AtomicUsize,
}

impl TextFormatCache {
    pub(crate) fn new() -> Self {
        Self {
            formats: FxHashMap::default(),
            read_renderer: ReadOnlyTextRenderer.into(),
            #[cfg(test)]
            formats_created: 0,
            #[cfg(test)]
            read_path_hits: AtomicUsize::new(0),
        }
    }
}

/// Drops cached text formats after a font collection change.
pub(crate) fn clear(cache: &mut TextFormatCache) {
    cache.formats.clear();
}

/// Stores a configured `IDWriteTextFormat1` created by the write path.
pub(crate) fn record(
    cache: &mut TextFormatCache,
    key: (FontId, Pixels, Option<Pixels>, bool),
    format: &IDWriteTextFormat1,
) {
    #[cfg(test)]
    {
        cache.formats_created += 1;
        crate::fast::text_format_cache_bench::note_format_created();
    }
    let key = FormatKey::from_parts(key.0, key.1, key.2, key.3);
    if cache.formats.len() >= MAX_FORMATS && !cache.formats.contains_key(&key) {
        cache.formats.clear();
    }
    cache.formats.insert(key, format.clone());
}

enum ReadError {
    NeedsWrite,
    Failed(anyhow::Error),
}

impl From<windows::core::Error> for ReadError {
    fn from(error: windows::core::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// Shapes `text` under a shared read lock when every required tab interval,
/// configured text format, and resolved font face is already cached.
///
/// Returns `None` so the caller falls back to the existing write path whenever
/// anything needs to be populated or registered.
pub(crate) fn layout_line(
    text_system: &DirectWriteTextSystem,
    text: &str,
    font_size: Pixels,
    runs: &[FontRun],
) -> Option<LineLayout> {
    if runs.is_empty() {
        return None;
    }

    let state = text_system.state.read();
    let tab_interval = *state.tab_intervals.get(&(runs[0].font_id, font_size))?;
    let layout = match layout_line_read(
        &state,
        text_system,
        text,
        font_size,
        runs,
        Some(tab_interval),
    ) {
        Ok(layout) => {
            #[cfg(test)]
            state
                .fast_format_cache
                .read_path_hits
                .fetch_add(1, AtomicOrdering::Relaxed);
            layout
        }
        Err(ReadError::NeedsWrite) => return None,
        Err(ReadError::Failed(error)) => Err::<LineLayout, _>(error).log_err().unwrap_or(
            LineLayout {
                font_size,
                ..Default::default()
            },
        ),
    };
    state.report_missing_glyphs(text, runs, &layout);
    Some(layout)
}

fn layout_line_read(
    state: &DirectWriteState,
    text_system: &DirectWriteTextSystem,
    text: &str,
    font_size: Pixels,
    font_runs: &[FontRun],
    tab_interval: Option<Pixels>,
) -> std::result::Result<LineLayout, ReadError> {
    if !text.contains(is_line_separator) {
        return layout_line_without_separators_read(
            state,
            text_system,
            text,
            font_size,
            font_runs,
            tab_interval,
        );
    }

    // DirectWrite honors mandatory breaks even without wrapping. Keep each
    // separator at a segment's end so no subsequent text moves to a new baseline.
    let mut layout = LineLayout {
        font_size,
        len: text.len(),
        ..Default::default()
    };
    let mut remaining_runs = font_runs;
    let mut run_offset = 0;
    let mut text_offset = 0;
    let mut segment_runs = SmallVec::<[FontRun; 4]>::new();
    for segment in text.split_inclusive(is_line_separator) {
        segment_runs.clear();
        let mut remaining_bytes = segment.len();
        while remaining_bytes > 0 {
            let Some(run) = remaining_runs.first() else {
                break;
            };
            let len = remaining_bytes.min(run.len - run_offset);
            if len > 0 {
                segment_runs.push(FontRun {
                    len,
                    font_id: run.font_id,
                });
            }
            remaining_bytes -= len;
            run_offset += len;
            if run_offset == run.len {
                remaining_runs = &remaining_runs[1..];
                run_offset = 0;
            }
        }

        let segment_layout = layout_line_without_separators_read(
            state,
            text_system,
            segment,
            font_size,
            &segment_runs,
            tab_interval,
        )?;
        for mut run in segment_layout.runs {
            run.glyphs.translate(text_offset, layout.width);
            if let Some(last) = layout.runs.last_mut()
                && last.font_id == run.font_id
            {
                last.glyphs.append(&mut run.glyphs);
            } else {
                layout.runs.push(run);
            }
        }
        layout.width += segment_layout.width;
        layout.ascent = layout.ascent.max(segment_layout.ascent);
        layout.descent = layout.descent.max(segment_layout.descent);
        text_offset += segment.len();
    }
    Ok(layout)
}

fn layout_line_without_separators_read(
    state: &DirectWriteState,
    text_system: &DirectWriteTextSystem,
    text: &str,
    font_size: Pixels,
    font_runs: &[FontRun],
    tab_interval: Option<Pixels>,
) -> std::result::Result<LineLayout, ReadError> {
    if font_runs.is_empty() {
        return Ok(LineLayout {
            font_size,
            ..Default::default()
        });
    }
    // A paragraph's base direction is that of its first strong character (UAX #9, rules P2
    // and P3). Callers pass one paragraph at a time.
    let right_to_left = unicode_bidi::get_base_direction(text) == unicode_bidi::Direction::Rtl;
    let first_run = &font_runs[0];
    let format_key =
        FormatKey::from_parts(first_run.font_id, font_size, tab_interval, right_to_left);
    let Some(format) = state.fast_format_cache.formats.get(&format_key) else {
        return Err(ReadError::NeedsWrite);
    };

    unsafe {
        let text_wide: SmallVec<[u16; 256]> = text.encode_utf16().collect();
        let mut utf8_offset = 0usize;
        let mut utf16_offset = 0u32;
        let text_layout = {
            let font_info = &state.fonts[first_run.font_id.0];
            // A right-to-left paragraph starts at the layout's right edge, so an infinite
            // width would put it at infinity. It doesn't wrap, so start with no width and set
            // the text's width once its fonts are set.
            let max_width = if right_to_left { 0.0 } else { f32::INFINITY };
            let layout = text_system.components.factory.CreateTextLayout(
                &text_wide,
                format,
                max_width,
                f32::INFINITY,
            )?;
            let current_text = &text[utf8_offset..(utf8_offset + first_run.len)];
            utf8_offset += first_run.len;
            let current_text_utf16_length = current_text.encode_utf16().count() as u32;
            let text_range = DWRITE_TEXT_RANGE {
                startPosition: utf16_offset,
                length: current_text_utf16_length,
            };
            layout.SetTypography(&font_info.features, text_range)?;
            utf16_offset += current_text_utf16_length;
            layout
        };

        // Match the write path: take the line's ascent and descent from the requested fonts only.
        let (ascent, descent) =
            font_runs
                .iter()
                .fold((Pixels::ZERO, Pixels::ZERO), |(ascent, descent), run| {
                    let metrics = state.font_metrics(run.font_id);
                    let scale = font_size / metrics.units_per_em as f32;
                    (
                        ascent.max(scale * (metrics.ascent + metrics.line_gap)),
                        descent.max(scale * -metrics.descent),
                    )
                });
        let mut break_ligatures = true;
        for run in &font_runs[1..] {
            if run.len == 0 {
                continue;
            }
            let font_info = &state.fonts[run.font_id.0];
            let current_text = &text[utf8_offset..(utf8_offset + run.len)];
            utf8_offset += run.len;
            let current_text_utf16_length = current_text.encode_utf16().count() as u32;

            let text_range = DWRITE_TEXT_RANGE {
                startPosition: utf16_offset,
                length: current_text_utf16_length,
            };
            utf16_offset += current_text_utf16_length;
            text_layout.SetFontCollection(&font_info.font_collection, text_range)?;
            text_layout.SetFontFamilyName(&font_info.font_family_h, text_range)?;
            let run_font_size = if break_ligatures {
                font_size.as_f32().next_up()
            } else {
                font_size.as_f32()
            };
            text_layout.SetFontSize(run_font_size, text_range)?;
            text_layout.SetFontStyle(font_info.font_face.GetStyle(), text_range)?;
            text_layout.SetFontWeight(font_info.font_face.GetWeight(), text_range)?;
            text_layout.SetTypography(&font_info.features, text_range)?;

            break_ligatures = !break_ligatures;
        }

        if right_to_left {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            text_layout.GetMetrics(&mut metrics)?;
            text_layout.SetMaxWidth(metrics.widthIncludingTrailingWhitespace)?;
        }

        let mut index_converter = StringIndexConverter::default();
        index_converter.reset(text);
        let mut renderer_context = ReadRendererContext {
            state,
            runs: Vec::new(),
            runs_in_visual_order: true,
            run_order_scratch: SmallVec::new(),
            glyph_utf16_starts_scratch: Vec::new(),
            index_converter,
            layout: &text_layout,
            width: 0.0,
            needs_write: false,
        };
        let draw_res = text_layout.Draw(
            Some((&raw mut renderer_context).cast::<c_void>().cast_const()),
            &state.fast_format_cache.read_renderer,
            0.0,
            0.0,
        );
        if renderer_context.needs_write {
            return Err(ReadError::NeedsWrite);
        }
        draw_res?;
        let width = px(renderer_context.width);
        let runs = renderer_context.finish_runs();

        Ok(LineLayout {
            font_size,
            width,
            ascent,
            descent,
            runs,
            len: text.len(),
        })
    }
}

struct ReadRendererContext<'t, 'b> {
    state: &'t DirectWriteState,
    runs: Vec<ShapedRun>,
    runs_in_visual_order: bool,
    run_order_scratch: SmallVec<[(f32, usize); 8]>,
    glyph_utf16_starts_scratch: Vec<usize>,
    index_converter: StringIndexConverter,
    layout: &'b IDWriteTextLayout,
    width: f32,
    needs_write: bool,
}

impl ReadRendererContext<'_, '_> {
    fn push_run(&mut self, left: f32, run: ShapedRun) {
        let order = &mut self.run_order_scratch;
        if order
            .last()
            .is_some_and(|(previous_left, _)| previous_left.total_cmp(&left).is_gt())
        {
            self.runs_in_visual_order = false;
        }
        order.push((left, self.runs.len()));
        self.runs.push(run);
    }

    fn finish_runs(mut self) -> Vec<ShapedRun> {
        if self.runs_in_visual_order {
            return self.runs;
        }

        let order = &mut self.run_order_scratch;
        order.sort_unstable_by(|(left_a, source_a), (left_b, source_b)| {
            left_a
                .total_cmp(left_b)
                .then_with(|| source_a.cmp(source_b))
        });
        for start in 0..order.len() {
            let mut destination = start;
            loop {
                let source = std::mem::replace(&mut order[destination].1, destination);
                if source == start {
                    break;
                }
                self.runs.swap(destination, source);
                destination = source;
            }
        }
        self.runs
    }
}

#[implement(IDWriteTextRenderer)]
struct ReadOnlyTextRenderer;

#[allow(non_snake_case)]
impl IDWritePixelSnapping_Impl for ReadOnlyTextRenderer_Impl {
    fn IsPixelSnappingDisabled(
        &self,
        _clientdrawingcontext: *const c_void,
    ) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }

    fn GetCurrentTransform(
        &self,
        _clientdrawingcontext: *const c_void,
        transform: *mut DWRITE_MATRIX,
    ) -> windows::core::Result<()> {
        unsafe {
            *transform = DWRITE_MATRIX {
                m11: 1.0,
                m12: 0.0,
                m21: 0.0,
                m22: 1.0,
                dx: 0.0,
                dy: 0.0,
            };
        }
        Ok(())
    }

    fn GetPixelsPerDip(
        &self,
        _clientdrawingcontext: *const c_void,
    ) -> windows::core::Result<f32> {
        Ok(1.0)
    }
}

#[allow(non_snake_case)]
impl IDWriteTextRenderer_Impl for ReadOnlyTextRenderer_Impl {
    fn DrawGlyphRun(
        &self,
        clientdrawingcontext: *const c_void,
        baselineoriginx: f32,
        _baselineoriginy: f32,
        _measuringmode: DWRITE_MEASURING_MODE,
        glyphrun: *const DWRITE_GLYPH_RUN,
        glyphrundescription: *const DWRITE_GLYPH_RUN_DESCRIPTION,
        _clientdrawingeffect: Ref<IUnknown>,
    ) -> windows::core::Result<()> {
        let glyphrun = unsafe { &*glyphrun };
        let glyph_count = glyphrun.glyphCount as usize;
        let desc = unsafe { &*glyphrundescription };
        let text = match glyph_count {
            0 => Some(unsafe {
                slice_from_nullable(
                    desc.string.as_ptr(),
                    desc.stringLength as usize,
                    "DirectWrite returned a null run string",
                )?
            }),
            _ => None,
        };
        let context = unsafe {
            &mut *(clientdrawingcontext
                .cast::<ReadRendererContext<'_, '_>>()
                .cast_mut())
        };
        let Some(font_face) = glyphrun.fontFace.as_ref() else {
            return Ok(());
        };
        let Ok(font_face) = &font_face.cast::<IDWriteFontFace3>() else {
            return Err(Error::new(
                DWRITE_E_UNSUPPORTEDOPERATION,
                "Failed to cast font face",
            ));
        };

        let font_face_key = font_face.cast::<IUnknown>().unwrap().as_raw().addr();
        let Some(&font_id) = context.state.font_info_cache.get(&font_face_key) else {
            context.needs_write = true;
            return Err(Error::new(E_INVALIDARG, "font face not cached"));
        };

        if let Some(text) = text {
            let mut glyphs = ShapedGlyphs::default();
            let mut run_left = f32::INFINITY;
            for (offset, &character) in text.iter().enumerate() {
                if character != u16::from(b'\t') {
                    continue;
                }
                let position = desc.textPosition + offset as u32;
                let mut x = 0.0;
                let mut y = 0.0;
                let mut metrics = DWRITE_HIT_TEST_METRICS::default();
                let mut space = 0;
                unsafe {
                    context.layout.HitTestTextPosition(
                        position,
                        false,
                        &mut x,
                        &mut y,
                        &mut metrics,
                    )?;
                    font_face.GetGlyphIndices(&u32::from(b' '), 1, &mut space)?;
                }
                glyphs.push(ShapedGlyph {
                    id: GlyphId(u32::from(space)),
                    position: point(px(metrics.left), px(0.0)),
                    index: context
                        .index_converter
                        .utf8_ix_for_utf16_ix(position as usize),
                    is_emoji: false,
                });
                context.width = context.width.max(metrics.left + metrics.width);
                run_left = run_left.min(metrics.left);
            }
            if !glyphs.is_empty() {
                context.push_run(run_left, ShapedRun { font_id, glyphs });
            }
        } else {
            let face_info = &context.state.fonts[font_id.0].face_info;
            let glyph_ids = unsafe {
                slice_from_nullable(
                    glyphrun.glyphIndices,
                    glyph_count,
                    "DirectWrite returned a null glyph indices array",
                )?
            };
            let glyph_advances = unsafe {
                slice_from_nullable(
                    glyphrun.glyphAdvances,
                    glyph_count,
                    "DirectWrite returned a null glyph advances array",
                )?
            };
            let glyph_offsets = unsafe {
                slice_from_nullable(
                    glyphrun.glyphOffsets,
                    glyph_count,
                    "DirectWrite returned a null glyph offsets array",
                )?
            };
            let cluster_map = unsafe {
                slice_from_nullable(
                    desc.clusterMap,
                    desc.stringLength as usize,
                    "DirectWrite returned a null cluster map",
                )?
            };

            let glyph_utf16_starts = glyph_utf16_start_indices(
                cluster_map,
                glyph_count,
                &mut context.glyph_utf16_starts_scratch,
            );
            let is_rtl = glyphrun.bidiLevel % 2 == 1;
            let mut advance = 0.0;
            let glyphs = glyph_ids.iter().enumerate().map(|(glyph_idx, glyph_id)| {
                let id = GlyphId(*glyph_id as u32);
                let is_emoji = face_info.is_color_glyph(id);
                let glyph_advance = glyph_advances[glyph_idx];
                let offset = glyph_offsets[glyph_idx];
                let x = if is_rtl {
                    baselineoriginx - advance - glyph_advance - offset.advanceOffset
                } else {
                    baselineoriginx + advance + offset.advanceOffset
                };
                let utf16_idx = desc.textPosition as usize + glyph_utf16_starts[glyph_idx];
                advance += glyph_advance;
                ShapedGlyph {
                    id,
                    position: point(px(x), px(-offset.ascenderOffset)),
                    index: context
                        .index_converter
                        .utf8_ix_for_utf16_ix(utf16_idx),
                    is_emoji,
                }
            });
            let glyphs = if is_rtl {
                let mut glyphs: Vec<_> = glyphs.collect();
                glyphs.sort_by(|a, b| {
                    a.position
                        .x
                        .partial_cmp(&b.position.x)
                        .unwrap_or(Ordering::Equal)
                });
                ShapedGlyphs::from_vec(glyphs)
            } else {
                glyphs.collect()
            };
            let (left, right) = if is_rtl {
                (baselineoriginx - advance, baselineoriginx)
            } else {
                (baselineoriginx, baselineoriginx + advance)
            };
            context.width = context.width.max(right);
            context.push_run(left, ShapedRun { font_id, glyphs });
        }
        Ok(())
    }

    fn DrawUnderline(
        &self,
        _clientdrawingcontext: *const c_void,
        _baselineoriginx: f32,
        _baselineoriginy: f32,
        _underline: *const DWRITE_UNDERLINE,
        _clientdrawingeffect: Ref<IUnknown>,
    ) -> windows::core::Result<()> {
        Err(Error::new(E_NOTIMPL, "DrawUnderline unimplemented"))
    }

    fn DrawStrikethrough(
        &self,
        _clientdrawingcontext: *const c_void,
        _baselineoriginx: f32,
        _baselineoriginy: f32,
        _strikethrough: *const DWRITE_STRIKETHROUGH,
        _clientdrawingeffect: Ref<IUnknown>,
    ) -> windows::core::Result<()> {
        Err(Error::new(E_NOTIMPL, "DrawStrikethrough unimplemented"))
    }

    fn DrawInlineObject(
        &self,
        _clientdrawingcontext: *const c_void,
        _originx: f32,
        _originy: f32,
        _inlineobject: Ref<IDWriteInlineObject>,
        _issideways: BOOL,
        _isrighttoleft: BOOL,
        _clientdrawingeffect: Ref<IUnknown>,
    ) -> windows::core::Result<()> {
        Err(Error::new(E_NOTIMPL, "DrawInlineObject unimplemented"))
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::atomic::Ordering as AtomicOrdering;
    use std::sync::{Arc, Barrier, Mutex, mpsc};
    use std::time::Duration;

    use anyhow::Result;
    use gpui::{
        Bounds, DevicePixels, FallbackFontClass, Font, FontId, FontRun, FontWeight, GlyphId,
        LineLayout, MissingGlyph, MissingGlyphSink, PlatformTextSystem, RenderGlyphParams, Size,
        px,
    };
    use windows::{
        Win32::Graphics::DirectWrite::{
            DWRITE_FONT_SIMULATIONS, DWRITE_FONT_STYLE, DWRITE_FONT_WEIGHT,
        },
        core::HSTRING,
    };

    use super::MAX_FORMATS;
    use crate::direct_write::DirectWriteTextSystem;

    const FALLBACK_REGULAR: &[u8] =
        include_bytes!("../../../gpui/test_fonts/GpuiTestFallback-Regular.ttf");

    #[derive(Default)]
    struct RecordingSink {
        calls: Mutex<Vec<Vec<MissingGlyph>>>,
    }

    impl RecordingSink {
        fn take(&self) -> Vec<Vec<MissingGlyph>> {
            std::mem::take(
                &mut *self
                    .calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()),
            )
        }
    }

    impl MissingGlyphSink for RecordingSink {
        fn report(&self, missing_glyphs: Vec<MissingGlyph>) {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(missing_glyphs);
        }
    }

    fn run_face_descriptor(
        system: &DirectWriteTextSystem,
        font_id: FontId,
    ) -> (
        HSTRING,
        DWRITE_FONT_WEIGHT,
        DWRITE_FONT_STYLE,
        DWRITE_FONT_SIMULATIONS,
    ) {
        let state = system.state.read();
        let font = &state.fonts[font_id.0];
        unsafe {
            (
                font.font_family_h.clone(),
                font.font_face.GetWeight(),
                font.font_face.GetStyle(),
                font.font_face.GetSimulations(),
            )
        }
    }

    fn assert_layouts_match(
        label: &str,
        cached_system: &DirectWriteTextSystem,
        cached: &LineLayout,
        fresh_system: &DirectWriteTextSystem,
        fresh: &LineLayout,
        compare_font_id: bool,
    ) {
        assert_eq!(cached.font_size, fresh.font_size, "{label}: font_size");
        assert_eq!(cached.width, fresh.width, "{label}: width");
        assert_eq!(cached.ascent, fresh.ascent, "{label}: ascent");
        assert_eq!(cached.descent, fresh.descent, "{label}: descent");
        assert_eq!(cached.len, fresh.len, "{label}: len");
        assert_eq!(cached.runs.len(), fresh.runs.len(), "{label}: runs.len()");

        for (run_ix, (cached_run, fresh_run)) in
            cached.runs.iter().zip(fresh.runs.iter()).enumerate()
        {
            if compare_font_id {
                assert_eq!(
                    cached_run.font_id, fresh_run.font_id,
                    "{label}: run {run_ix} font_id"
                );
            } else {
                assert_eq!(
                    run_face_descriptor(cached_system, cached_run.font_id),
                    run_face_descriptor(fresh_system, fresh_run.font_id),
                    "{label}: run {run_ix} font face"
                );
            }
            assert_eq!(
                cached_run.glyphs.len(),
                fresh_run.glyphs.len(),
                "{label}: run {run_ix} glyphs.len()"
            );
            for (glyph_ix, (cached_glyph, fresh_glyph)) in cached_run
                .glyphs
                .iter()
                .zip(fresh_run.glyphs.iter())
                .enumerate()
            {
                assert_eq!(
                    cached_glyph.id, fresh_glyph.id,
                    "{label}: run {run_ix} glyph {glyph_ix} id"
                );
                assert_eq!(
                    cached_glyph.position, fresh_glyph.position,
                    "{label}: run {run_ix} glyph {glyph_ix} position"
                );
                assert_eq!(
                    cached_glyph.index, fresh_glyph.index,
                    "{label}: run {run_ix} glyph {glyph_ix} index"
                );
                assert_eq!(
                    cached_glyph.is_emoji, fresh_glyph.is_emoji,
                    "{label}: run {run_ix} glyph {glyph_ix} is_emoji"
                );
                let x = cached_glyph.position.x + px(0.25);
                assert_eq!(
                    cached.index_for_x(x),
                    fresh.index_for_x(x),
                    "{label}: index_for_x({x:?})"
                );
            }
        }
    }

    fn cache_stats(system: &DirectWriteTextSystem) -> (usize, usize, usize) {
        let state = system.state.read();
        (
            state.fast_format_cache.formats.len(),
            state.fast_format_cache.formats_created,
            state
                .fast_format_cache
                .read_path_hits
                .load(AtomicOrdering::Relaxed),
        )
    }

    #[test]
    fn cached_read_path_matches_uncached_layout_and_missing_glyphs() -> Result<()> {
        let cached = DirectWriteTextSystem::new()?;
        let cached_sink = Arc::new(RecordingSink::default());
        cached.set_missing_glyph_sink(Some(cached_sink.clone()));

        let segoe = cached.font_id(&Font {
            family: "Segoe UI".into(),
            ..Default::default()
        })?;
        let segoe_bold = cached.font_id(&Font {
            family: "Segoe UI".into(),
            weight: FontWeight::BOLD,
            ..Default::default()
        })?;
        let consolas = cached.font_id(&Font {
            family: "Consolas".into(),
            ..Default::default()
        })?;
        let font_size = px(16.0);

        let multi_text = "Regular Bold Tail";
        let multi_runs = [
            FontRun {
                font_id: segoe,
                len: "Regular ".len(),
            },
            FontRun {
                font_id: segoe_bold,
                len: 0,
            },
            FontRun {
                font_id: segoe_bold,
                len: "Bold ".len(),
            },
            FontRun {
                font_id: segoe,
                len: "Tail".len(),
            },
        ];

        let missing_text = "a\u{10FFFF}\u{0301}b";
        let emoji_text = "Hi \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} \u{2764}\u{FE0F} \u{1F600}";
        let cjk_text = "Hello 你好世界 Rust";
        let rtl_hebrew = "שלום world 123";
        let rtl_arabic = "سمك abc";
        let sep_mixed = "abc\u{2028}שלום";
        let tab_text = "a\tb\t\tc";

        let cases: Vec<(&str, &str, Vec<FontRun>, &str, FontWeight)> = vec![
            (
                "plain_latin",
                "Hello, DirectWrite!",
                vec![FontRun {
                    font_id: segoe,
                    len: "Hello, DirectWrite!".len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "multi_run_latin",
                multi_text,
                multi_runs.to_vec(),
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "mixed_latin_cjk_fallback",
                cjk_text,
                vec![FontRun {
                    font_id: segoe,
                    len: cjk_text.len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            // Warmed after LTR at the same (Segoe UI, 16px) so a missing RTL key fails.
            (
                "rtl_hebrew",
                rtl_hebrew,
                vec![FontRun {
                    font_id: segoe,
                    len: rtl_hebrew.len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "rtl_arabic",
                rtl_arabic,
                vec![FontRun {
                    font_id: segoe,
                    len: rtl_arabic.len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "line_separator_mixed_ltr_rtl",
                sep_mixed,
                vec![FontRun {
                    font_id: segoe,
                    len: sep_mixed.len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "emoji_cluster",
                emoji_text,
                vec![FontRun {
                    font_id: segoe,
                    len: emoji_text.len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "tabs",
                tab_text,
                vec![FontRun {
                    font_id: segoe,
                    len: tab_text.len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "missing_glyph_proportional",
                missing_text,
                vec![FontRun {
                    font_id: segoe,
                    len: missing_text.len(),
                }],
                "Segoe UI",
                FontWeight::NORMAL,
            ),
            (
                "missing_glyph_monospace",
                missing_text,
                vec![FontRun {
                    font_id: consolas,
                    len: missing_text.len(),
                }],
                "Consolas",
                FontWeight::NORMAL,
            ),
        ];

        for (label, text, runs, fresh_family, fresh_weight) in cases {
            // First call populates any missing format / fallback face on the write path.
            let _ = cached.layout_line(text, font_size, &runs);
            let _ = cached_sink.take();

            // Second call must hit the cached read path without creating a new format.
            let (_, created_before, hits_before) = cache_stats(&cached);
            let cached_layout = cached.layout_line(text, font_size, &runs);
            let cached_reports = cached_sink.take();
            let (_, created_after, hits_after) = cache_stats(&cached);
            assert_eq!(
                created_after, created_before,
                "{label}: cached call created a new text format"
            );
            assert_eq!(
                hits_after,
                hits_before + 1,
                "{label}: cached call did not hit the read lock path"
            );

            // Compare against the write path on the same system for exact font_id equality.
            let write_layout = cached
                .state
                .write()
                .layout_line(&cached.components, text, font_size, &runs)?;
            assert_layouts_match(label, &cached, &cached_layout, &cached, &write_layout, true);

            // Compare against a completely fresh uncached system for every observable field
            // and missing-glyph sink report.
            let fresh = DirectWriteTextSystem::new()?;
            let fresh_sink = Arc::new(RecordingSink::default());
            fresh.set_missing_glyph_sink(Some(fresh_sink.clone()));
            let fresh_runs = if label == "multi_run_latin" {
                let fresh_regular = fresh.font_id(&Font {
                    family: "Segoe UI".into(),
                    ..Default::default()
                })?;
                let fresh_bold = fresh.font_id(&Font {
                    family: "Segoe UI".into(),
                    weight: FontWeight::BOLD,
                    ..Default::default()
                })?;
                vec![
                    FontRun {
                        font_id: fresh_regular,
                        len: "Regular ".len(),
                    },
                    FontRun {
                        font_id: fresh_bold,
                        len: 0,
                    },
                    FontRun {
                        font_id: fresh_bold,
                        len: "Bold ".len(),
                    },
                    FontRun {
                        font_id: fresh_regular,
                        len: "Tail".len(),
                    },
                ]
            } else {
                let fresh_font = fresh.font_id(&Font {
                    family: fresh_family.into(),
                    weight: fresh_weight,
                    ..Default::default()
                })?;
                vec![FontRun {
                    font_id: fresh_font,
                    len: text.len(),
                }]
            };
            let fresh_layout = fresh
                .state
                .write()
                .layout_line(&fresh.components, text, font_size, &fresh_runs)?;
            fresh
                .state
                .read()
                .report_missing_glyphs(text, &fresh_runs, &fresh_layout);
            let fresh_reports = fresh_sink.take();

            assert_layouts_match(label, &cached, &cached_layout, &fresh, &fresh_layout, false);
            assert_eq!(
                cached_reports, fresh_reports,
                "{label}: missing-glyph reports differ"
            );

            // Non-vacuous positive checks so each case exercises its intended branch.
            match label {
                "mixed_latin_cjk_fallback" => {
                    assert!(
                        cached_layout.runs.iter().any(|run| run.font_id != segoe),
                        "expected CJK fallback font run"
                    );
                }
                "emoji_cluster" => {
                    assert!(
                        cached_layout
                            .runs
                            .iter()
                            .flat_map(|run| run.glyphs.iter())
                            .any(|glyph| glyph.is_emoji),
                        "expected at least one color emoji glyph"
                    );
                }
                "missing_glyph_proportional" => {
                    assert_eq!(
                        cached_reports,
                        vec![vec![MissingGlyph::new(
                            "\u{10FFFF}\u{0301}".into(),
                            FallbackFontClass::Proportional,
                        )]]
                    );
                }
                "missing_glyph_monospace" => {
                    assert_eq!(
                        cached_reports,
                        vec![vec![MissingGlyph::new(
                            "\u{10FFFF}\u{0301}".into(),
                            FallbackFontClass::Monospace,
                        )]]
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[test]
    fn format_cache_is_cleared_when_fonts_are_added() -> Result<()> {
        let system = DirectWriteTextSystem::new()?;
        let segoe = system.font_id(&Font {
            family: "Segoe UI".into(),
            ..Default::default()
        })?;
        let runs = [FontRun {
            font_id: segoe,
            len: 5,
        }];

        let _ = system.layout_line("hello", px(16.0), &runs);
        let (len, created_after_first, hits_after_first) = cache_stats(&system);
        assert_eq!(len, 1);
        assert_eq!(created_after_first, 1);
        assert_eq!(hits_after_first, 0);

        let _ = system.layout_line("world", px(16.0), &runs);
        let (len, created_after_second, hits_after_second) = cache_stats(&system);
        assert_eq!(len, 1);
        assert_eq!(created_after_second, 1);
        assert_eq!(hits_after_second, 1);

        // Adding custom fonts replaces custom_font_collection and must clear cached formats.
        system.add_fonts(vec![Cow::Borrowed(FALLBACK_REGULAR)])?;
        let (len, _, _) = cache_stats(&system);
        assert_eq!(len, 0, "add_fonts must clear the text format cache");

        let _ = system.layout_line("hello", px(16.0), &runs);
        let (len, created_after_reload, hits_after_reload) = cache_stats(&system);
        assert_eq!(len, 1);
        assert_eq!(created_after_reload, created_after_second + 1);
        assert_eq!(hits_after_reload, hits_after_second);

        let _ = system.layout_line("again", px(16.0), &runs);
        let (len, created_after_rehit, hits_after_rehit) = cache_stats(&system);
        assert_eq!(len, 1);
        assert_eq!(created_after_rehit, created_after_reload);
        assert_eq!(hits_after_rehit, hits_after_reload + 1);

        // Missing family triggers system_font_collection refresh in select_and_cache_font.
        let missing_family = system.font_id(&Font {
            family: "DefinitelyNoSuchFontFamily_Pr02Test".into(),
            ..Default::default()
        });
        assert!(missing_family.is_err());
        let (len, _, _) = cache_stats(&system);
        assert_eq!(
            len, 0,
            "system font collection refresh must clear the text format cache"
        );
        Ok(())
    }

    #[test]
    fn format_cache_is_bounded_across_font_sizes() -> Result<()> {
        let system = DirectWriteTextSystem::new()?;
        let segoe = system.font_id(&Font {
            family: "Segoe UI".into(),
            ..Default::default()
        })?;
        let runs = [FontRun {
            font_id: segoe,
            len: 5,
        }];
        for step in 0..MAX_FORMATS {
            system.layout_line("hello", px(8.0 + step as f32 * 0.25), &runs);
        }
        assert_eq!(cache_stats(&system).0, MAX_FORMATS);

        let next_size = px(8.0 + MAX_FORMATS as f32 * 0.25);
        system.layout_line("hello", next_size, &runs);
        let (len, _, hits) = cache_stats(&system);
        assert_eq!(len, 1);
        system.layout_line("world", next_size, &runs);
        assert_eq!(cache_stats(&system).2, hits + 1);
        Ok(())
    }

    #[test]
    fn concurrent_layout_and_rasterize_match_serial_and_share_read_lock() -> Result<()> {
        let system = DirectWriteTextSystem::new()?;
        let segoe = system.font_id(&Font {
            family: "Segoe UI".into(),
            ..Default::default()
        })?;
        let font_size = px(16.0);

        // Part A: layout_line must complete while another thread holds state.read().
        let probe_text = "Shared read lock probe";
        let probe_runs = [FontRun {
            font_id: segoe,
            len: probe_text.len(),
        }];
        let probe_serial = system.layout_line(probe_text, font_size, &probe_runs);
        let (tx, rx) = mpsc::channel();
        let read_guard = system.state.read();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let layout = system.layout_line(probe_text, font_size, &probe_runs);
                let _ = tx.send(layout);
            });
            let concurrent_probe = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("layout_line blocked while another thread held the state read lock");
            drop(read_guard);
            assert_layouts_match(
                "read_lock_probe",
                &system,
                &concurrent_probe,
                &system,
                &probe_serial,
                true,
            );
        });

        // Part B: two shaping threads + one rasterizing thread must match serial outputs.
        let corpus: Vec<&str> = vec![
            "Plain Latin text line",
            "Hello 你好世界 Rust",
            "שלום world 123",
            "Hi \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} \u{2764}\u{FE0F} \u{1F600}",
            "a\tb\t\tc",
        ];
        let mut serial_layouts = Vec::with_capacity(corpus.len());
        let mut glyph_samples: Vec<RenderGlyphParams> = Vec::new();
        for &text in &corpus {
            let runs = [FontRun {
                font_id: segoe,
                len: text.len(),
            }];
            // Warm formats and any fallback faces.
            let _ = system.layout_line(text, font_size, &runs);
            let layout = system.layout_line(text, font_size, &runs);
            for run in &layout.runs {
                for glyph in run.glyphs.iter().take(2) {
                    if glyph.id == GlyphId(0) {
                        continue;
                    }
                    glyph_samples.push(RenderGlyphParams {
                        font_id: run.font_id,
                        glyph_id: glyph.id,
                        font_size,
                        subpixel_variant: Default::default(),
                        scale_factor: 1.0,
                        is_emoji: glyph.is_emoji,
                        subpixel_rendering: !glyph.is_emoji,
                        dilation: 0,
                    });
                }
            }
            serial_layouts.push(layout);
        }
        assert!(
            !glyph_samples.is_empty(),
            "expected at least one glyph to rasterize"
        );
        let serial_rasters: Vec<(Bounds<DevicePixels>, Option<(Size<DevicePixels>, Vec<u8>)>)> =
            glyph_samples
                .iter()
                .map(|params| {
                    let bounds = system
                        .glyph_raster_bounds(params)
                        .expect("serial glyph_raster_bounds");
                    let bitmap = if bounds.size.width.0 > 0 && bounds.size.height.0 > 0 {
                        Some(
                            system
                                .rasterize_glyph(params, bounds)
                                .expect("serial rasterize_glyph"),
                        )
                    } else {
                        None
                    };
                    (bounds, bitmap)
                })
                .collect();

        let (_, created_before, hits_before) = cache_stats(&system);
        let rounds = 50usize;
        let barrier = Barrier::new(3);
        std::thread::scope(|scope| {
            let shaper_fwd = scope.spawn(|| {
                barrier.wait();
                for _ in 0..rounds {
                    for (ix, &text) in corpus.iter().enumerate() {
                        let runs = [FontRun {
                            font_id: segoe,
                            len: text.len(),
                        }];
                        let layout = system.layout_line(text, font_size, &runs);
                        assert_layouts_match(
                            "concurrent_fwd",
                            &system,
                            &layout,
                            &system,
                            &serial_layouts[ix],
                            true,
                        );
                    }
                }
            });
            let shaper_rev = scope.spawn(|| {
                barrier.wait();
                for _ in 0..rounds {
                    for (ix, &text) in corpus.iter().enumerate().rev() {
                        let runs = [FontRun {
                            font_id: segoe,
                            len: text.len(),
                        }];
                        let layout = system.layout_line(text, font_size, &runs);
                        assert_layouts_match(
                            "concurrent_rev",
                            &system,
                            &layout,
                            &system,
                            &serial_layouts[ix],
                            true,
                        );
                    }
                }
            });
            let rasterizer = scope.spawn(|| {
                barrier.wait();
                for _ in 0..rounds {
                    for (params, (expected_bounds, expected_bitmap)) in
                        glyph_samples.iter().zip(serial_rasters.iter())
                    {
                        let bounds = system
                            .glyph_raster_bounds(params)
                            .expect("concurrent glyph_raster_bounds");
                        assert_eq!(bounds, *expected_bounds, "raster bounds mismatch");
                        if let Some(expected_bitmap) = expected_bitmap {
                            let bitmap = system
                                .rasterize_glyph(params, bounds)
                                .expect("concurrent rasterize_glyph");
                            assert_eq!(bitmap, *expected_bitmap, "raster bitmap mismatch");
                        }
                    }
                }
            });
            shaper_fwd.join().expect("shaper_fwd panicked");
            shaper_rev.join().expect("shaper_rev panicked");
            rasterizer.join().expect("rasterizer panicked");
        });

        let (_, created_after, hits_after) = cache_stats(&system);
        assert_eq!(
            created_after, created_before,
            "concurrent shaping must not recreate cached formats"
        );
        assert_eq!(
            hits_after - hits_before,
            2 * rounds * corpus.len(),
            "expected every concurrent layout_line call to hit the read path"
        );
        Ok(())
    }
}
