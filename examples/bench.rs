//! Zero-dependency micro-benchmarks for `cpui-layer-shell` hot paths.
//!
//! Run with: `cargo run --release --example bench`

use std::hint::black_box;
use std::time::{Duration, Instant};

use cpui::{App, Context, FontSet, FontSpec, Offscreen, Style, Theme, Ui};

const WIDTH: u32 = 460;
const HEIGHT: u32 = 1080;
const STRIDE_ALIGN: usize = 256;
const WARMUP: usize = 3;
const RUNS: usize = 21;

struct BenchApp;

impl App for BenchApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.container(Style::column().w_fill().h_fill().p(12).gap(6))
            .children(|ui| {
                ui.heading("RAPTURE COIL");
                ui.text("Rare Ring · Gold Ring").text_sm();
                ui.separator();
                ui.text("1 exalted").text_size(26.0);
                ui.text("~2 exalted median · 10 sellers").text_sm();
                for i in 0..8 {
                    ui.container(Style::row().w_fill().gap(8)).children(|ui| {
                        ui.text(format!("● {i} exalted"));
                        ui.spacer();
                        ui.text("ilvl 82 · 12 min ago").text_sm();
                    });
                }
            });
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn bench(name: &str, mut f: impl FnMut()) {
    for _ in 0..WARMUP {
        f();
    }
    let mut samples: Vec<Duration> = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let med = samples[RUNS / 2].as_secs_f64() * 1000.0;
    let min = samples[0].as_secs_f64() * 1000.0;
    let max = samples[RUNS - 1].as_secs_f64() * 1000.0;
    println!("{name:28}: median={med:7.3} ms  min={min:7.3}  max={max:7.3}");
}

fn row_stride_u32(width: usize) -> usize {
    let bytes = width * 4;
    bytes.div_ceil(STRIDE_ALIGN) * STRIDE_ALIGN / 4
}

fn main() {
    let mut fonts = FontSet::default();
    fonts.ui = vec![FontSpec::Name(String::from("JetBrains Mono"))];

    let pixel_count = (WIDTH * HEIGHT) as usize;
    let src: Vec<u32> = (0..pixel_count)
        .map(|i| 0x001c_1c1c ^ ((i as u32).wrapping_mul(2654435761) & 0x000f_0f0f))
        .collect();
    let src_bytes: Vec<u8> = src.iter().flat_map(|p| p.to_le_bytes()).collect();
    println!(
        "fixture: {}x{} ({} px, fnv1a64={:#018x})",
        WIDTH,
        HEIGHT,
        pixel_count,
        fnv1a64(&src_bytes)
    );

    let dst_stride = row_stride_u32(WIDTH as usize);
    let mut dst = vec![0u32; dst_stride * HEIGHT as usize];

    bench("offscreen_cold_open", || {
        let mut target =
            Offscreen::with_fonts(WIDTH as f32, HEIGHT as f32, 1.0, &fonts).expect("offscreen");
        let mut ctx = Context::new(Theme::dark());
        let mut app = BenchApp;
        let out = ctx.frame(&mut target, &mut app);
        black_box(out.drawn);
        black_box(target.snapshot().pixels.len());
    });

    let mut warm_target =
        Offscreen::with_fonts(WIDTH as f32, HEIGHT as f32, 1.0, &fonts).expect("offscreen");
    let mut warm_ctx = Context::new(Theme::dark());
    let mut warm_app = BenchApp;
    let _ = warm_ctx.frame(&mut warm_target, &mut warm_app);
    bench("offscreen_warm_reopen", || {
        warm_target.invalidate();
        let out = warm_ctx.frame(&mut warm_target, &mut warm_app);
        black_box(out.drawn);
        black_box(warm_target.snapshot().pixels.len());
    });

    bench("blit_scalar_opaque", || {
        let w = WIDTH as usize;
        for y in 0..HEIGHT as usize {
            let sr = &src[y * w..y * w + w];
            let dr = &mut dst[y * dst_stride..y * dst_stride + w];
            for (d, &s) in dr.iter_mut().zip(sr.iter()) {
                *d = s | 0xff00_0000;
            }
        }
        black_box(dst[0]);
    });

    bench("blit_memcpy_xrgb", || {
        let w = WIDTH as usize;
        for y in 0..HEIGHT as usize {
            let sr = &src[y * w..y * w + w];
            let dr = &mut dst[y * dst_stride..y * dst_stride + w];
            dr.copy_from_slice(sr);
        }
        black_box(dst[0]);
    });
}
