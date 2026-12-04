//! `detailtest <raw> [report]` — the editor's 100 % view renders only the output rows on
//! screen (`pipeline::WindowPlan` + `GpuPipeline::local_rows`). Those rows must be the
//! rows export renders (`apply_any`, the whole photo in strips): compared here in 8 bits
//! for several adjustment sets and row windows, with the time each took.

use awpr_core::pipeline::WindowPlan;
use awpr_core::{FloatImage, HealSpot, ImageAdjustments, LinearGradient, LocalMask, MaskKind, ProcessContext};
use awpr_gpu::GpuPipeline;
use std::time::Instant;

/// (name, adjustments, in a tool's frame — 漸層 / 修護 / 遮罩: before the geometry).
fn cases() -> Vec<(&'static str, ImageAdjustments, bool)> {
    plain_cases().into_iter().map(|(n, a)| (n, a, false)).chain(tool_cases()).collect()
}

fn tool_cases() -> Vec<(&'static str, ImageAdjustments, bool)> {
    let (_, cropped) = plain_cases().swap_remove(2);
    // Spots inside the middle window, across its edges, in the other windows, with
    // sources far away, at the photo's edge, and overlapping each other.
    let spot = |tx: f64, ty: f64, sx: f64, sy: f64, r: f64, inpaint: bool| HealSpot { target_x: tx, target_y: ty, source_x: sx, source_y: sy, radius_norm: r, use_inpaint: inpaint, ..Default::default() };
    let heal = vec![
        spot(0.3, 0.5, 0.35, 0.52, 0.01, false),
        spot(0.5, 0.42, 0.6, 0.1, 0.02, false),
        spot(0.52, 0.425, 0.1, 0.95, 0.015, false),
        spot(0.7, 0.61, 0.7, 0.3, 0.03, true),
        spot(0.2, 0.05, 0.25, 0.9, 0.02, false),
        spot(0.9, 0.999, 0.5, 0.5, 0.02, false),
        spot(0.001, 0.3, 0.999, 0.001, 0.02, false),
        spot(0.45, 0.85, 0.0, 0.0, 0.01, true),
    ];
    let (_, base) = plain_cases().swap_remove(0);
    vec![
        ("工具座標（裁切不套用）＋暗角", ImageAdjustments { rotation: awpr_core::Rotation::R90, ..cropped.clone() }, true),
        ("修護 8 點（工具座標）", ImageAdjustments { heal_spots: heal.clone(), sharpening: 30.0, ..base }, true),
        ("修護 8 點＋裁切＋角度＋暗角", ImageAdjustments { heal_spots: heal, ..cropped }, false),
    ]
}

fn plain_cases() -> Vec<(&'static str, ImageAdjustments)> {
    let base = ImageAdjustments { pipeline_version: ImageAdjustments::V3_PIPELINE_VERSION, exposure: 0.4, contrast: 15.0, highlights: -25.0, shadows: 20.0, vibrance: 20.0, ..Default::default() };
    vec![
        ("基本", base.clone()),
        ("降噪 40＋銳利化 50", ImageAdjustments { noise_reduction: 40.0, sharpening: 50.0, ..base.clone() }),
        ("裁切＋角度 3°＋暗角 30", ImageAdjustments { crop_x: 0.07, crop_y: 0.05, crop_width: 0.85, crop_height: 0.8, crop_angle: 3.0, vignette: 30.0, ..base.clone() }),
        ("漸層＋暗角 -20", ImageAdjustments { gradients: vec![LinearGradient { exposure: -1.0, angle: 20.0, ..Default::default() }], vignette: -20.0, ..base.clone() }),
        (
            "放射狀遮罩＋裁切",
            ImageAdjustments {
                masks: vec![LocalMask { kind: MaskKind::Radial, center_x: 0.4, center_y: 0.55, radius_x: 0.2, radius_y: 0.25, exposure: 0.8, ..Default::default() }],
                crop_x: 0.1,
                crop_width: 0.8,
                ..base.clone()
            },
        ),
    ]
}

fn to8(v: f32) -> i32 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as i32
}

pub fn run(path: &str, report: Option<&str>) -> i32 {
    let mut lines: Vec<String> = Vec::new();
    let mut line = |s: String| {
        println!("{s}");
        lines.push(s);
    };
    let Some((full, ctx)) = load(path) else {
        line("!! 無法建立處理版本 3 的線性來源".into());
        return 1;
    };
    let gpu = match GpuPipeline::new() {
        Ok(g) => g,
        Err(e) => {
            line(format!("!! GPU 不可用：{e}"));
            return 1;
        }
    };
    line(format!("GPU: {}（上限 {} MP）　來源 {}x{}", gpu.status, gpu.max_pixels / 1_000_000, full.width, full.height));
    if gpu.can_host(full.width, full.height) {
        line("（照片在 GPU 上限內，編輯器整張算圖，不走部分列）".into());
        return 0;
    }
    let windows = [(0.0f32, 0.3f32), (0.42, 0.61), (0.8, 1.0)];
    let mut ok = true;
    for (name, adj, tool) in cases() {
        let ctx = ProcessContext { skip_geometry: tool, ..ctx.clone() };
        let t = Instant::now();
        let Ok(whole) = gpu.apply_any(&full, &adj, &ctx) else {
            line(format!("!! {name}: 整張算圖失敗"));
            ok = false;
            continue;
        };
        let t_whole = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let cpu_whole = Some(awpr_core::apply_to_float(&full, &adj, &ctx));
        let t_cpu = t.elapsed().as_secs_f64() * 1000.0;
        let Some(plan) = WindowPlan::new(&adj, &ctx, full.width, full.height) else {
            line(format!("!! {name}: 不適用部分列"));
            ok = false;
            continue;
        };
        if (plan.out_w, plan.out_h) != (whole.width, whole.height) {
            line(format!("!! {name}: 尺寸不同 {}x{} vs {}x{}", plan.out_w, plan.out_h, whole.width, whole.height));
            ok = false;
            continue;
        }
        for (f0, f1) in windows {
            let y0 = ((f0 * plan.out_h as f32) as usize).min(plan.out_h - 1);
            let y1 = ((f1 * plan.out_h as f32) as usize).clamp(y0 + 1, plan.out_h);
            let t = Instant::now();
            let (a, b) = plan.source_rows(y0, y1);
            let mut strips = 0;
            let rendered = plan.render(&adj, y0, y1, |a, b| {
                strips += 1;
                gpu.local_rows(&full, &adj, &ctx, a, b)
            });
            let Ok(part) = rendered else {
                line(format!("!! {name}: 部分列算圖失敗"));
                ok = false;
                continue;
            };
            let _: &FloatImage = &part;
            let t_part = t.elapsed().as_secs_f64() * 1000.0;
            let stride = whole.width * 4;
            let reference = &whole.data[y0 * stride..y1 * stride];
            let (mut d1, mut d2, mut maxf) = (0usize, 0usize, 0.0f32);
            for (p, q) in part.data.chunks_exact(4).zip(reference.chunks_exact(4)) {
                let mut worst = 0;
                for c in 0..3 {
                    maxf = maxf.max((p[c] - q[c]).abs());
                    worst = worst.max((to8(p[c]) - to8(q[c])).abs());
                }
                if worst >= 1 {
                    d1 += 1;
                }
                if worst >= 2 {
                    d2 += 1;
                }
            }
            // Without a GPU the same rows come from the CPU: the whole render's code on
            // a strip, compared with the CPU's whole render — exactly equal.
            if let Some(cpu) = &cpu_whole {
                let t = Instant::now();
                let rows: Result<FloatImage, std::convert::Infallible> = plan.render(&adj, y0, y1, |a, b| Ok(awpr_core::pipeline::local_rows_cpu(&full, &adj, &ctx, a, b)));
                let rows = rows.unwrap();
                let same = rows.data == cpu.data[y0 * stride..y1 * stride];
                ok &= same;
                line(format!("{}   CPU 部分列 {:.0} ms／CPU 整張 {t_cpu:.0} ms：{}", if same { "✅" } else { "❌" }, t.elapsed().as_secs_f64() * 1000.0, if same { "逐位元相同" } else { "不同" }));
            }
            let px = part.width * part.height;
            let pass = d2 == 0 && (d1 as f64) <= px as f64 * 0.0007;
            ok &= pass;
            line(format!(
                "{} {name:<20} 列 {y0:>5}..{y1:<5}（來源 {a}..{b}，{strips} 條） 部分 {t_part:>5.0} ms／整張 {t_whole:>5.0} ms　最大差 {maxf:.2e}　8-bit 差1 {d1} 像素（{:.4}%）差≥2 {d2}",
                if pass { "✅" } else { "❌" },
                d1 as f64 * 100.0 / px as f64
            ));
        }
    }
    line(if ok { "結果：全部一致（gputest 標準：無 8-bit 差 2，差 1 ≤ 0.07%）".into() } else { "結果：有不一致".into() });
    if let Some(r) = report {
        let _ = std::fs::write(r, lines.join("\n") + "\n");
    }
    if ok {
        0
    } else {
        1
    }
}

fn load(path: &str) -> Option<(FloatImage, ProcessContext)> {
    use awpr_core::{libraw, pipeline::SourceKind, v3};
    let cam = libraw::read_camera_color(path)?;
    let mut full = libraw::decode_linear(path, None)?;
    let gain = v3::prepare_linear_source(&mut full, &cam);
    Some((full, ProcessContext { camera: Some(cam), source_kind: SourceKind::LinearCamera { gain }, ..Default::default() }))
}
