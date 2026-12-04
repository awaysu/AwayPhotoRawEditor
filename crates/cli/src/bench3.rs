//! `bench3 <raw>` — what a slider drag costs in the editor for a 處理版本 3 RAW: the
//! linear proxy (2560 long edge) resident on the GPU and the reduced drag sources the
//! editor renders from while a slider moves (`DRAG_MAX_DIM`), best of ten each.

use awpr_core::{resize, FloatImage, ImageAdjustments, ProcessContext};
use awpr_gpu::GpuPipeline;
use std::time::Instant;

fn cases() -> Vec<(&'static str, ImageAdjustments)> {
    let v3 = |a: ImageAdjustments| ImageAdjustments { pipeline_version: ImageAdjustments::V3_PIPELINE_VERSION, ..a };
    vec![
        ("基本（曝光、對比、亮部、暗部、色溫、自然飽和）", v3(ImageAdjustments { exposure: 0.5, contrast: 20.0, highlights: -30.0, shadows: 25.0, temperature: 4200.0, vibrance: 25.0, ..Default::default() })),
        ("基本＋降噪 20＋銳利化 30", v3(ImageAdjustments { exposure: 0.5, contrast: 20.0, highlights: -30.0, shadows: 25.0, temperature: 4200.0, vibrance: 25.0, noise_reduction: 20.0, sharpening: 30.0, ..Default::default() })),
        ("基本＋降噪 50＋銳利化 60＋暗角＋裁切", v3(ImageAdjustments { exposure: 0.5, contrast: 20.0, highlights: -30.0, shadows: 25.0, temperature: 4200.0, vibrance: 25.0, noise_reduction: 50.0, sharpening: 60.0, vignette: 25.0, crop_x: 0.05, crop_width: 0.9, crop_angle: 2.0, ..Default::default() })),
    ]
}

fn load_v3_full(path: &str) -> Option<(FloatImage, ProcessContext)> {
    use awpr_core::{libraw, pipeline::SourceKind, v3};
    let cam = libraw::read_camera_color(path)?;
    let mut full = libraw::decode_linear(path, None)?;
    let gain = v3::prepare_linear_source(&mut full, &cam);
    Some((full, ProcessContext { camera: Some(cam), source_kind: SourceKind::LinearCamera { gain }, ..Default::default() }))
}

fn time_gpu(gpu: &GpuPipeline, src: &FloatImage, adj: &ImageAdjustments, ctx: &ProcessContext) -> Option<f64> {
    let frame = gpu.upload(src).ok()?;
    gpu.render(&frame, adj, ctx).ok()?.wait().ok()?;
    let mut best = f64::MAX;
    for _ in 0..10 {
        let t = Instant::now();
        let out = gpu.render(&frame, adj, ctx).ok()?;
        out.wait().ok()?;
        best = best.min(t.elapsed().as_secs_f64() * 1000.0);
    }
    Some(best)
}

pub fn run(path: &str) -> i32 {
    let t = Instant::now();
    let Some((full, ctx)) = load_v3_full(path) else {
        println!("!! 無法建立處理版本 3 的線性來源");
        return 1;
    };
    println!("線性解碼 {}x{}: {:.0} ms", full.width, full.height, t.elapsed().as_secs_f64() * 1000.0);
    let gpu = match GpuPipeline::new() {
        Ok(g) => g,
        Err(e) => {
            println!("GPU 不可用：{e}");
            return 1;
        }
    };
    println!("GPU: {}", gpu.status);
    // The 100 % view's render: the whole photo, as export does it (strips above 16 MP).
    for (name, adj) in cases().into_iter().take(2) {
        let _ = gpu.apply_any(&full, &adj, &ctx);
        let t = Instant::now();
        let out = gpu.apply_any(&full, &adj, &ctx).ok();
        let render = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let bytes = out.as_ref().map(|o| awpr_photo::codec::to_rgb8(o).len()).unwrap_or(0);
        println!("全圖 {name}: 算圖 {render:.0} ms，轉 8-bit {:.0} ms（{} MB）", t.elapsed().as_secs_f64() * 1000.0, bytes / 1_000_000);
    }
    let proxy = resize::resize_to_max_dim(full, 2560);
    let sizes = [2560usize, 1600, 1280];
    let sources: Vec<FloatImage> = sizes.iter().map(|&d| if d >= proxy.width.max(proxy.height) { proxy.clone() } else { resize::resize_to_max_dim(proxy.clone(), d) }).collect();
    print!("{:<44}", "情況");
    for s in &sources {
        print!("{:>14}", format!("{}x{}", s.width, s.height));
    }
    println!();
    for (name, adj) in cases() {
        print!("{name:<30}");
        for s in &sources {
            match time_gpu(&gpu, s, &adj, &ctx) {
                Some(ms) => print!("{:>11.1} ms", ms),
                None => print!("{:>14}", "—"),
            }
        }
        println!();
    }
    0
}
