//! Ignored timing harness comparing `DirectWriteTextSystem::layout_line`
//! shaping latency and `IDWriteTextFormat1` creation counts on `try-pr02`.

use std::hint::black_box;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::Result;
use gpui::{
    Font, FontId, FontRun, FontWeight, GlyphId, Pixels, PlatformTextSystem, RenderGlyphParams, px,
};

use crate::direct_write::DirectWriteTextSystem;

pub(crate) static BENCH_FORMATS_CREATED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn note_format_created() {
    BENCH_FORMATS_CREATED.fetch_add(1, Ordering::Relaxed);
}

struct CorpusLine {
    text: String,
    runs: Vec<FontRun>,
}

fn build_corpus(regular: FontId, bold: FontId, mono: FontId) -> Vec<CorpusLine> {
    let mut lines = Vec::with_capacity(300);
    for i in 0..50 {
        let text = format!(
            "Plain Latin document line {i:02}: DirectWrite shaping latency benchmark sample."
        );
        let len = text.len();
        lines.push(CorpusLine {
            text,
            runs: vec![FontRun {
                font_id: regular,
                len,
            }],
        });
    }
    for i in 0..50 {
        let head = format!("Heading {i:02} ");
        let body = "regular body text ";
        let tail = "BoldEnd";
        let text = format!("{head}{body}{tail}");
        lines.push(CorpusLine {
            text,
            runs: vec![
                FontRun {
                    font_id: bold,
                    len: head.len(),
                },
                FontRun {
                    font_id: regular,
                    len: body.len(),
                },
                FontRun {
                    font_id: bold,
                    len: tail.len(),
                },
            ],
        });
    }
    for i in 0..50 {
        let text = format!("Mixed {i:02}: Hello 你好世界 日本語テキスト Rust GPUI");
        let len = text.len();
        lines.push(CorpusLine {
            text,
            runs: vec![FontRun {
                font_id: regular,
                len,
            }],
        });
    }
    for i in 0..50 {
        let text = if i % 2 == 0 {
            format!("שלום עולם {i:02} mixed English words 123")
        } else {
            format!("مرحبا بالعالم {i:02} سمك abc")
        };
        let len = text.len();
        lines.push(CorpusLine {
            text,
            runs: vec![FontRun {
                font_id: regular,
                len,
            }],
        });
    }
    for i in 0..50 {
        let text = format!(
            "Emoji {i:02}: \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} \u{2764}\u{FE0F} \u{1F600} \u{1F44D}\u{1F3FD}"
        );
        let len = text.len();
        lines.push(CorpusLine {
            text,
            runs: vec![FontRun {
                font_id: regular,
                len,
            }],
        });
    }
    for i in 0..50 {
        let text = format!("col{i:02}\tval\t\t\u{10FFFF}\u{0301}\tend");
        let len = text.len();
        let font_id = if i % 2 == 0 { mono } else { regular };
        lines.push(CorpusLine {
            text,
            runs: vec![FontRun { font_id, len }],
        });
    }
    lines
}

fn sample_glyphs(
    system: &DirectWriteTextSystem,
    corpus: &[CorpusLine],
    font_size: Pixels,
    max_samples: usize,
) -> Vec<RenderGlyphParams> {
    let mut samples = Vec::new();
    for line in corpus.iter().step_by(5) {
        let layout = system.layout_line(&line.text, font_size, &line.runs);
        for run in &layout.runs {
            for glyph in run.glyphs.iter().take(2) {
                if glyph.id == GlyphId(0) {
                    continue;
                }
                samples.push(RenderGlyphParams {
                    font_id: run.font_id,
                    glyph_id: glyph.id,
                    font_size,
                    subpixel_variant: Default::default(),
                    scale_factor: 1.0,
                    is_emoji: glyph.is_emoji,
                    subpixel_rendering: !glyph.is_emoji,
                    dilation: 0,
                });
                if samples.len() >= max_samples {
                    return samples;
                }
            }
        }
    }
    samples
}

fn stats_us(samples_ns: &mut [u64]) -> (f64, f64, f64) {
    assert!(!samples_ns.is_empty(), "no timing samples collected");
    samples_ns.sort_unstable();
    let sum: u128 = samples_ns.iter().map(|&ns| ns as u128).sum();
    let mean_us = (sum as f64 / samples_ns.len() as f64) / 1_000.0;
    let mid = samples_ns.len() / 2;
    let median_us = if samples_ns.len() % 2 == 0 {
        (samples_ns[mid - 1] + samples_ns[mid]) as f64 / 2_000.0
    } else {
        samples_ns[mid] as f64 / 1_000.0
    };
    let p95_ix = ((samples_ns.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(samples_ns.len() - 1);
    let p95_us = samples_ns[p95_ix] as f64 / 1_000.0;
    (mean_us, median_us, p95_us)
}

#[test]
#[ignore]
fn dwrite_layout_line_bench() -> Result<()> {
    let rounds = std::env::var("PR02_BENCH_ROUNDS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&value| value > 0)
        .unwrap_or(20);
    let font_size = px(16.0);
    let system = DirectWriteTextSystem::new()?;
    let regular = system.font_id(&Font {
        family: "Segoe UI".into(),
        ..Default::default()
    })?;
    let bold = system.font_id(&Font {
        family: "Segoe UI".into(),
        weight: FontWeight::BOLD,
        ..Default::default()
    })?;
    let mono = system.font_id(&Font {
        family: "Consolas".into(),
        ..Default::default()
    })?;
    let corpus = build_corpus(regular, bold, mono);
    let glyphs = sample_glyphs(&system, &corpus, font_size, 60);

    // Warm up two passes so caches and fallback faces reach steady state.
    BENCH_FORMATS_CREATED.store(0, Ordering::Relaxed);
    for _ in 0..2 {
        for line in &corpus {
            let layout = system.layout_line(&line.text, font_size, &line.runs);
            black_box(layout.width);
        }
    }
    let formats_warmup = BENCH_FORMATS_CREATED.load(Ordering::Relaxed);
    println!(
        "corpus_lines={} rounds={} sampled_glyphs={} formats_warmup={formats_warmup}",
        corpus.len(),
        rounds,
        glyphs.len()
    );

    // Scenario 1: serial shaping.
    BENCH_FORMATS_CREATED.store(0, Ordering::Relaxed);
    let mut serial_ns = Vec::with_capacity(rounds * corpus.len());
    for _ in 0..rounds {
        for line in &corpus {
            let start = Instant::now();
            let layout = system.layout_line(&line.text, font_size, &line.runs);
            let elapsed = start.elapsed().as_nanos() as u64;
            black_box(layout.width);
            serial_ns.push(elapsed);
        }
    }
    let formats_serial = BENCH_FORMATS_CREATED.load(Ordering::Relaxed);
    let (mean_us, median_us, p95_us) = stats_us(&mut serial_ns);
    println!(
        "scenario=serial calls={} mean_us={mean_us:.2} median_us={median_us:.2} p95_us={p95_us:.2} formats_created={formats_serial}",
        serial_ns.len()
    );

    // Scenario 2: one shaping thread + one concurrent rasterizing thread.
    BENCH_FORMATS_CREATED.store(0, Ordering::Relaxed);
    let stop = AtomicBool::new(false);
    let raster_ops = AtomicUsize::new(0);
    let barrier = Barrier::new(2);
    let mut with_raster_ns = Vec::with_capacity(rounds * corpus.len());
    std::thread::scope(|scope| {
        let rasterizer = scope.spawn(|| {
            barrier.wait();
            let mut ops = 0usize;
            while !stop.load(Ordering::Relaxed) {
                for params in &glyphs {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(bounds) = system.glyph_raster_bounds(params) {
                        black_box(bounds);
                        if bounds.size.width.0 > 0 && bounds.size.height.0 > 0 {
                            if let Ok(bitmap) = system.rasterize_glyph(params, bounds) {
                                black_box(bitmap.0);
                            }
                        }
                        ops += 1;
                    }
                }
            }
            raster_ops.store(ops, Ordering::Relaxed);
        });
        barrier.wait();
        for _ in 0..rounds {
            for line in &corpus {
                let start = Instant::now();
                let layout = system.layout_line(&line.text, font_size, &line.runs);
                let elapsed = start.elapsed().as_nanos() as u64;
                black_box(layout.width);
                with_raster_ns.push(elapsed);
            }
        }
        stop.store(true, Ordering::Relaxed);
        rasterizer.join().expect("rasterizer thread panicked");
    });
    let formats_with_raster = BENCH_FORMATS_CREATED.load(Ordering::Relaxed);
    let (mean_us, median_us, p95_us) = stats_us(&mut with_raster_ns);
    println!(
        "scenario=with_rasterizer calls={} mean_us={mean_us:.2} median_us={median_us:.2} p95_us={p95_us:.2} formats_created={formats_with_raster} raster_ops={}",
        with_raster_ns.len(),
        raster_ops.load(Ordering::Relaxed)
    );

    // Scenario 3: two shaping threads + one concurrent rasterizing thread.
    let rounds_per_thread = (rounds / 2).max(1);
    BENCH_FORMATS_CREATED.store(0, Ordering::Relaxed);
    let stop = AtomicBool::new(false);
    let raster_ops = AtomicUsize::new(0);
    let barrier = Barrier::new(3);
    let mut wall_us = 0.0;
    let (mut t1_ns, mut t2_ns) = std::thread::scope(|scope| {
        let rasterizer = scope.spawn(|| {
            barrier.wait();
            let mut ops = 0usize;
            while !stop.load(Ordering::Relaxed) {
                for params in &glyphs {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(bounds) = system.glyph_raster_bounds(params) {
                        black_box(bounds);
                        if bounds.size.width.0 > 0 && bounds.size.height.0 > 0 {
                            if let Ok(bitmap) = system.rasterize_glyph(params, bounds) {
                                black_box(bitmap.0);
                            }
                        }
                        ops += 1;
                    }
                }
            }
            raster_ops.store(ops, Ordering::Relaxed);
        });
        let s1 = scope.spawn(|| {
            let mut times = Vec::with_capacity(rounds_per_thread * corpus.len());
            barrier.wait();
            for _ in 0..rounds_per_thread {
                for line in &corpus {
                    let start = Instant::now();
                    let layout = system.layout_line(&line.text, font_size, &line.runs);
                    let elapsed = start.elapsed().as_nanos() as u64;
                    black_box(layout.width);
                    times.push(elapsed);
                }
            }
            times
        });
        let wall_start = Instant::now();
        barrier.wait();
        let mut times = Vec::with_capacity(rounds_per_thread * corpus.len());
        for _ in 0..rounds_per_thread {
            for line in corpus.iter().rev() {
                let start = Instant::now();
                let layout = system.layout_line(&line.text, font_size, &line.runs);
                let elapsed = start.elapsed().as_nanos() as u64;
                black_box(layout.width);
                times.push(elapsed);
            }
        }
        let s1_times = s1.join().expect("shaper thread 1 panicked");
        wall_us = wall_start.elapsed().as_secs_f64() * 1_000_000.0;
        stop.store(true, Ordering::Relaxed);
        rasterizer.join().expect("rasterizer thread panicked");
        (s1_times, times)
    });
    t1_ns.append(&mut t2_ns);
    let formats_two_shapers = BENCH_FORMATS_CREATED.load(Ordering::Relaxed);
    let (mean_us, median_us, p95_us) = stats_us(&mut t1_ns);
    println!(
        "scenario=two_shapers_plus_rasterizer calls={} wall_us={wall_us:.2} mean_us={mean_us:.2} median_us={median_us:.2} p95_us={p95_us:.2} formats_created={formats_two_shapers} raster_ops={}",
        t1_ns.len(),
        raster_ops.load(Ordering::Relaxed)
    );

    Ok(())
}
