//! Background work. Everything slow — LibRaw decodes, cache files, thumbnail renders —
//! runs here and reports back over a channel; the UI thread only ever draws.

use awpr_core::pipeline::{apply_to_float, ProcessContext, SourceKind, SourcePrimaries};
use awpr_core::{color::WhiteBalanceReference, libraw, FloatImage, ImageAdjustments};
use awpr_photo::loader::{self, DecodeSource, LoaderOptions, ThumbnailBase};
use awpr_photo::{codec, exif, paths, store, ExifData};
use eframe::egui;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

pub enum Msg {
    Thumb { key: String, image: egui::ColorImage, version: u64 },
    Loaded(Box<Loaded>),
    /// One more photo's caches are ready (folder generation `gen`).
    CacheProgress { gen: u64, done: usize, total: usize, name: String },
    CpuRendered { version: u64, image: Arc<FloatImage> },
    /// The camera's embedded preview of the photo being loaded (load `version`), shown
    /// while its RAW is decoded for the first time.
    Preview { version: u64, image: Arc<FloatImage> },
    /// A full-resolution render for the 100 % view (`Worker::detail`).
    Detail(Box<DetailFrame>),
    /// The full-resolution render with this request id could not be made (the photo no
    /// longer decodes): the 100 % view keeps the proxy.
    DetailFailed(u64),
    /// A 處理版本 3 RAW's linear proxy is built (its photos can switch to it).
    ProxyV3Ready { path: String },
    /// Nothing could decode this photo (a HEIC without a system decoder).
    Undecodable { path: String },
}

/// Render the open photo at full resolution — exactly as export renders it — for the
/// 100 % view.
pub struct DetailJob {
    pub id: u64,
    pub item: Item,
    pub adj: ImageAdjustments,
    pub opt: LoaderOptions,
    pub camera: Option<awpr_core::CameraColorInfo>,
    pub gpu: Option<&'static awpr_gpu::GpuPipeline>,
    /// The output rows wanted, as fractions of its height (the view and a margin).
    pub rows: (f32, f32),
    /// The 漸層 / 修護 / 遮罩 tools' frame: before the geometry (`ProcessContext`).
    pub skip_geometry: bool,
}

pub struct DetailFrame {
    pub id: u64,
    /// The photo's long edge in its own pixels (before crop).
    pub source_long: usize,
    /// Output rows `y_off..y_off + image height` of a `out_w`×`out_h` render (all of it
    /// when the photo is rendered whole).
    pub image: egui::ColorImage,
    pub y_off: usize,
    pub out_w: usize,
    pub out_h: usize,
    pub millis: u128,
}

enum DetailCmd {
    Render(DetailJob),
    /// Drop the cached full-size source (no photo open any more).
    Clear,
}

/// Why a HEIC did not decode, in the interface language.
pub fn heic_error_text(e: &awpr_photo::heic::HeicError) -> String {
    use crate::i18n::{f, t};
    match e {
        awpr_photo::heic::HeicError::Unavailable(_) if cfg!(windows) => t("需要 Microsoft Store 的「HEIF 影像延伸模組」與「HEVC 視訊延伸模組」才能讀取 HEIC").to_string(),
        awpr_photo::heic::HeicError::Unavailable(_) if cfg!(target_os = "linux") => t("需要安裝 libheif（libheif1 與 libheif-plugin-libde265）才能讀取 HEIC").to_string(),
        awpr_photo::heic::HeicError::Unavailable(s) | awpr_photo::heic::HeicError::Failed(s) => f("HEIC 解碼失敗：{0}", &[s]),
    }
}

pub struct Loaded {
    pub version: u64,
    pub adjustments: ImageAdjustments,
    pub exif: ExifData,
    pub proxy: Option<FloatImage>,
    pub source: DecodeSource,
    /// The linear camera proxy (處理版本 3 RAW) or the usual encoded one.
    pub source_kind: SourceKind,
    /// The source's primaries as delivered (Display P3 only for 處理版本 3).
    pub source_primaries: SourcePrimaries,
    /// The file itself is Display P3 (a HEIF), whatever was delivered.
    pub p3_file: bool,
    /// Why the photo could not be decoded (a missing HEIC decoder), for the info panel.
    pub decode_error: Option<String>,
    /// A source reload for the photo already open (after 升級處理版本): keep its undo
    /// state and its saved values.
    pub reload: bool,
    pub millis: u128,
}

/// A photo in the strip (original or virtual copy).
#[derive(Clone)]
pub struct Item {
    pub path: String,
    pub copy: i32,
    pub key: String,
    /// #number: position in the folder's full list, hidden photos included.
    pub number: usize,
    pub hidden: bool,
    pub edited: bool,
}

impl Item {
    pub fn name(&self) -> String {
        let n = paths::file_name(&self.path);
        if self.copy > 0 {
            format!("{n}  (copy {})", self.copy)
        } else {
            n
        }
    }
}

#[derive(Clone)]
pub struct Worker {
    tx: Sender<Msg>,
    ctx: egui::Context,
    /// Bumped when a folder is opened or closed: older cache jobs stop.
    pub folder_gen: Arc<AtomicU64>,
    thumb_queue: Arc<Mutex<Vec<ThumbJob>>>,
    thumb_signal: Sender<()>,
    /// Second-stage cache work: linear proxies for 處理版本 3 RAWs. The front is served
    /// first; a photo the user opens is put there.
    v3_queue: Arc<Mutex<std::collections::VecDeque<V3Job>>>,
    v3_signal: Sender<()>,
    /// The latest full-resolution request (older ones still waiting are dropped).
    detail_slot: Arc<Mutex<Option<DetailCmd>>>,
    detail_signal: Sender<()>,
    /// Decodes the user is waiting for (the photo being opened, the 100 % view): the
    /// folder cache builder starts no new photo while any runs.
    busy: Arc<AtomicUsize>,
}

/// Marks a decode the user is waiting for (`Worker::editor_busy`) until dropped.
pub struct BusyGuard(Arc<AtomicUsize>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct V3Job {
    path: String,
    opt: LoaderOptions,
    /// The folder generation of a second-stage job (None: asked for by the editor).
    gen: Option<u64>,
}

struct ThumbJob {
    item: Item,
    adjustments: Option<ImageAdjustments>,
    version: u64,
}

impl Worker {
    pub fn new(ctx: egui::Context) -> (Self, Receiver<Msg>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (sig_tx, sig_rx) = std::sync::mpsc::channel::<()>();
        let (v3_tx, v3_rx) = std::sync::mpsc::channel::<()>();
        let (detail_tx, detail_rx) = std::sync::mpsc::channel::<()>();
        let w = Self {
            tx,
            ctx,
            folder_gen: Arc::new(AtomicU64::new(0)),
            thumb_queue: Arc::new(Mutex::new(Vec::new())),
            thumb_signal: sig_tx,
            v3_queue: Default::default(),
            v3_signal: v3_tx,
            detail_slot: Default::default(),
            detail_signal: detail_tx,
            busy: Default::default(),
        };
        // One full-resolution thread; it keeps the open photo's decoded source so a new
        // render after an adjustment does not decode again.
        let wd = w.clone();
        std::thread::Builder::new()
            .name("detail".into())
            .spawn(move || {
                let mut cache: Option<(String, bool, bool, Arc<FloatImage>, ProcessContext)> = None;
                while detail_rx.recv().is_ok() {
                    loop {
                        let cmd = wd.detail_slot.lock().unwrap().take();
                        match cmd {
                            None => break,
                            Some(DetailCmd::Clear) => cache = None,
                            Some(DetailCmd::Render(job)) => wd.render_detail(job, &mut cache),
                        }
                    }
                }
            })
            .expect("detail thread");
        // One linear-proxy thread: a full LibRaw decode each, behind the first stage.
        let w3 = w.clone();
        std::thread::Builder::new()
            .name("cache-v3".into())
            .spawn(move || {
                while v3_rx.recv().is_ok() {
                    loop {
                        let job = w3.v3_queue.lock().unwrap().pop_front();
                        let Some(job) = job else { break };
                        w3.build_v3(job);
                    }
                }
            })
            .expect("v3 cache thread");
        // One thumbnail thread: renders are small, and newest-first ordering matters
        // more than parallelism (the live slider preview of the current photo).
        let w2 = w.clone();
        std::thread::Builder::new()
            .name("thumbnails".into())
            .spawn(move || {
                while sig_rx.recv().is_ok() {
                    loop {
                        let job = w2.thumb_queue.lock().unwrap().pop();
                        let Some(job) = job else { break };
                        w2.render_thumb(job);
                    }
                }
            })
            .expect("thumbnail thread");
        (w, rx)
    }

    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }

    /// Hold the folder cache builder back (it starts no new photo) until the guard drops.
    pub fn editor_busy(&self) -> BusyGuard {
        self.busy.fetch_add(1, Ordering::SeqCst);
        BusyGuard(self.busy.clone())
    }

    // ---- thumbnails ------------------------------------------------------------

    /// Queue a strip thumbnail render. A newer request for the same key replaces an
    /// older one still waiting.
    pub fn thumbnail(&self, item: &Item, adjustments: Option<ImageAdjustments>, version: u64) {
        let mut q = self.thumb_queue.lock().unwrap();
        q.retain(|j| j.item.key != item.key);
        q.push(ThumbJob { item: item.clone(), adjustments, version });
        drop(q);
        let _ = self.thumb_signal.send(());
    }

    fn render_thumb(&self, job: ThumbJob) {
        let Some(base) = loader::load_thumbnail_base(&job.item.path) else { return };
        let img = render_thumbnail(&base, &job.item, job.adjustments);
        self.send(Msg::Thumb { key: job.item.key.clone(), image: to_color_image(&img), version: job.version });
    }

    // ---- folder caches ---------------------------------------------------------

    /// Build thumbnails, proxies and placeholder XMLs for a whole folder, two photos at
    /// a time (a full RAW decode each; more at once runs out of memory on 60 MP files).
    /// Two stages: first every photo's usual caches (thumbnail, 8-bit proxy, XML) — the
    /// folder is usable as soon as they exist — then, one by one in the background, the
    /// linear proxies of the 處理版本 3 RAWs (`build_v3`).
    pub fn generate_caches(&self, items: Vec<Item>, opt: LoaderOptions) {
        let gen = self.folder_gen.load(Ordering::SeqCst);
        let all: Vec<String> = {
            let mut seen = std::collections::HashSet::new();
            items.iter().filter(|i| seen.insert(i.path.clone())).map(|i| i.path.clone()).collect()
        };
        let mut seen = std::collections::HashSet::new();
        let sources: Vec<String> = items.iter().filter(|i| seen.insert(i.path.clone())).map(|i| i.path.clone()).collect();
        let total = sources.len();
        let queue = Arc::new(Mutex::new(sources.into_iter().rev().collect::<Vec<_>>()));
        let done = Arc::new(AtomicU64::new(0));
        let items = Arc::new(items);
        for t in 0..cache_threads() {
            let (w, queue, done, items, all) = (self.clone(), queue.clone(), done.clone(), items.clone(), all.clone());
            std::thread::Builder::new()
                .name(format!("cache{t}"))
                .spawn(move || loop {
                    if w.folder_gen.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    // The user is waiting on a decode: leave the cores to it (a photo
                    // already started here still finishes).
                    if w.busy.load(Ordering::SeqCst) > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        continue;
                    }
                    let Some(path) = queue.lock().unwrap().pop() else { return };
                    if !loader::ensure_thumbnail_cache(&path, opt) {
                        w.send(Msg::Undecodable { path: path.clone() });
                    }
                    // Show the camera preview as soon as it exists, then the proxy cut.
                    for it in items.iter().filter(|i| i.path == path) {
                        w.thumbnail(it, None, 0);
                    }
                    // Seed the XML so the as-shot white balance is set once, here.
                    let mut e = exif::read(&path);
                    enrich_camera_color(&path, &mut e, opt);
                    let adj = store::ensure_default(&path, Some(&e), 0);
                    // A 處理版本 3 RAW gets its linear proxy from the same LibRaw unpack
                    // as the usual one (`ensure_proxy_caches`): one decode per photo
                    // instead of a second one in stage 2 (61 MP: 9.6 s → 7.8 s).
                    let cam = e.camera.as_ref().filter(|_| adj.is_v3());
                    let v3_before = cam.is_some() && loader::proxy_v3_ready(&path);
                    loader::ensure_proxy_caches(&path, opt, cam);
                    if cam.is_some() && !v3_before && loader::proxy_v3_ready(&path) {
                        w.send(Msg::ProxyV3Ready { path: path.clone() });
                    }
                    for it in items.iter().filter(|i| i.path == path) {
                        w.thumbnail(it, None, 0);
                    }
                    let d = done.fetch_add(1, Ordering::SeqCst) as usize + 1;
                    w.send(Msg::CacheProgress { gen, done: d, total, name: paths::file_name(&path) });
                    if d == total {
                        // Stage 2, behind anything the editor already asked for.
                        crate::trace(&format!("cache stage 1 done ({total} photos); stage 2 queued"));
                        let mut q = w.v3_queue.lock().unwrap();
                        q.extend(all.iter().map(|p| V3Job { path: p.clone(), opt, gen: Some(gen) }));
                        drop(q);
                        let _ = w.v3_signal.send(());
                    }
                })
                .expect("cache thread");
        }
    }

    /// The editor opened a 處理版本 3 RAW whose linear proxy is not built yet: build it
    /// next, ahead of the second stage.
    pub fn request_v3(&self, path: &str, opt: LoaderOptions) {
        if std::env::var_os("AWPR_SHOT_HOLD_V3").is_some() {
            return; // screenshots of the waiting state
        }
        let mut q = self.v3_queue.lock().unwrap();
        q.retain(|j| j.path != path);
        q.push_front(V3Job { path: path.to_string(), opt, gen: None });
        drop(q);
        crate::trace(&format!("v3 proxy: {} moved to the front of the queue", paths::file_name(path)));
        let _ = self.v3_signal.send(());
    }

    /// One linear proxy, if the photo is a 處理版本 3 RAW that still needs it. When the
    /// usual proxy is missing too (the editor asked before stage 1 reached it), both come
    /// from one LibRaw unpack (`ensure_proxy_caches`).
    fn build_v3(&self, job: V3Job) {
        if std::env::var_os("AWPR_SHOT_HOLD_V3").is_some() {
            return;
        }
        if job.gen.is_some_and(|g| g != self.folder_gen.load(Ordering::SeqCst)) {
            return; // another folder now
        }
        if loader::proxy_v3_ready(&job.path) {
            return;
        }
        let (adj, exif, _) = store::load_all(&job.path, 0);
        let mut e = exif.unwrap_or_else(|| exif::read(&job.path));
        enrich_camera_color(&job.path, &mut e, job.opt);
        // Stage 2 checks the photo's version; the editor asks only for version-3 photos
        // (a virtual copy may be version 3 while the original is not).
        let v3 = job.gen.is_none() || adj.as_ref().is_some_and(ImageAdjustments::is_v3);
        if !v3 || !loader::linear_capable(&job.path, e.camera.as_ref(), job.opt) {
            return;
        }
        let t0 = std::time::Instant::now();
        loader::ensure_proxy_caches(&job.path, job.opt, e.camera.as_ref());
        if loader::proxy_v3_ready(&job.path) {
            crate::trace(&format!(
                "v3 proxy built: {} ({}, {} ms)",
                paths::file_name(&job.path),
                if job.gen.is_none() { "requested by the editor" } else { "stage 2" },
                t0.elapsed().as_millis()
            ));
            self.send(Msg::ProxyV3Ready { path: job.path });
        }
    }

    // ---- photo loading ------------------------------------------------------------

    /// Load a photo. `keep` = a reload of the photo already open with these (in-memory)
    /// adjustments: only the source changes.
    pub fn load_photo(&self, item: Item, version: u64, opt: LoaderOptions, keep: Option<ImageAdjustments>) {
        let w = self.clone();
        std::thread::Builder::new()
            .name("load".into())
            .spawn(move || {
                let t0 = std::time::Instant::now();
                let (stored, stored_exif, _) = store::load_all(&item.path, item.copy);
                let mut e = stored_exif.clone().unwrap_or_else(|| exif::read(&item.path));
                // Back-fill camera colour data into XMLs written before it existed.
                let enriched = enrich_camera_color(&item.path, &mut e, opt);
                let reload = keep.is_some();
                let adj = match (keep, stored) {
                    (Some(a), _) => a,
                    (None, Some(a)) => a,
                    (None, None) => store::ensure_default(&item.path, Some(&e), item.copy),
                };
                if enriched && !reload {
                    let _ = store::save(&item.path, &adj, item.copy, Some(&e));
                }
                let cam = e.camera.as_ref();
                let linear = adj.is_v3() && loader::linear_capable(&item.path, cam, opt);
                if paths::is_raw(&item.path) && !loader::editor_source_cached(&item.path, &adj, cam, opt) {
                    // The RAW must be decoded first (seconds for 60 MP): show the camera's
                    // own preview with the photo's adjustments until then, as the strip
                    // thumbnails do.
                    if !reload && opt.use_libraw {
                        crate::trace(&format!("load: metadata and XML ready after {} ms", t0.elapsed().as_millis()));
                        if let Some(preview) = loader::embedded_preview(&item.path) {
                            crate::trace(&format!("load: camera preview {}x{} decoded after {} ms", preview.width, preview.height, t0.elapsed().as_millis()));
                            // Some cameras embed a full-size JPEG (Sony 7R: 61 MP): no
                            // more than the proxy's size is needed on screen.
                            let preview = awpr_core::resize::resize_to_max_dim(preview, loader::PROXY_MAX_DIM);
                            let base = ThumbnailBase { buffer: preview, proxy_source: None };
                            let image = render_thumbnail(&base, &item, Some(adj.clone()));
                            crate::trace(&format!("camera preview shown after {} ms", t0.elapsed().as_millis()));
                            w.send(Msg::Preview { version, image: Arc::new(image) });
                        }
                    }
                    if linear {
                        // Straight to the final source: both proxies from one LibRaw
                        // unpack, instead of the 8-bit proxy now and a second decode for
                        // the linear one later (which also made the picture change twice).
                        let _busy = w.editor_busy();
                        loader::ensure_proxy_caches(&item.path, opt, cam);
                        if loader::proxy_v3_ready(&item.path) {
                            w.send(Msg::ProxyV3Ready { path: item.path.clone() });
                        }
                    }
                }
                let proxy = {
                    let _busy = w.editor_busy();
                    loader::load_proxy_for(&item.path, &adj, cam, opt)
                };
                if linear && !loader::proxy_v3_ready(&item.path) {
                    // Shown from the 8-bit proxy meanwhile; switched when it is built.
                    w.request_v3(&item.path, opt);
                }
                let (proxy, source, source_kind, source_primaries) = match proxy {
                    Some((p, s, k, pr)) => (Some(p), s, k, pr),
                    None => (None, DecodeSource::LibRaw, SourceKind::Encoded, SourcePrimaries::Srgb),
                };
                let p3_file = loader::source_primaries(&item.path) == SourcePrimaries::DisplayP3;
                let decode_error = if proxy.is_none() && awpr_photo::heif::is_heif_path(&item.path) {
                    Some(match awpr_photo::heic::decode(&item.path) {
                        Err(e) => heic_error_text(&e),
                        Ok(_) => String::new(),
                    })
                } else {
                    None
                };
                w.send(Msg::Loaded(Box::new(Loaded {
                    version,
                    adjustments: adj,
                    exif: e,
                    proxy,
                    source,
                    source_kind,
                    source_primaries,
                    p3_file,
                    decode_error,
                    reload,
                    millis: t0.elapsed().as_millis(),
                })));
            })
            .expect("load thread");
    }

    // ---- the 100 % view's full-resolution render ---------------------------------

    /// Render the open photo at full resolution (replaces any request still waiting).
    pub fn detail(&self, job: DetailJob) {
        *self.detail_slot.lock().unwrap() = Some(DetailCmd::Render(job));
        let _ = self.detail_signal.send(());
    }

    /// Release the full-resolution source kept for the open photo.
    pub fn detail_clear(&self) {
        *self.detail_slot.lock().unwrap() = Some(DetailCmd::Clear);
        let _ = self.detail_signal.send(());
    }

    fn newer_detail_waiting(&self) -> bool {
        self.detail_slot.lock().unwrap().is_some()
    }

    fn render_detail(&self, job: DetailJob, cache: &mut Option<(String, bool, bool, Arc<FloatImage>, ProcessContext)>) {
        let t0 = std::time::Instant::now();
        let _busy = self.editor_busy();
        let (path, v3, hp) = (job.item.path.clone(), job.adj.is_v3(), job.opt.high_precision);
        if !cache.as_ref().is_some_and(|(p, a, b, _, _)| *p == path && *a == v3 && *b == hp) {
            // Another photo (or version): free the old source before decoding (61 MP is
            // about 1 GB of floats).
            *cache = None;
            let Some((src, ctx)) = loader::decode_for_render(&path, &job.adj, job.camera.as_ref(), job.opt) else {
                crate::trace(&format!("detail: cannot decode {}", paths::file_name(&path)));
                self.send(Msg::DetailFailed(job.id));
                return;
            };
            crate::trace(&format!("detail: decoded {} ({}x{}) in {} ms", paths::file_name(&path), src.width, src.height, t0.elapsed().as_millis()));
            *cache = Some((path.clone(), v3, hp, Arc::new(src), ctx));
        }
        if self.newer_detail_waiting() {
            return; // the adjustments moved on while decoding
        }
        let (_, _, _, src, ctx) = cache.as_ref().unwrap();
        let ctx = &ProcessContext { skip_geometry: job.skip_geometry, ..ctx.clone() };
        let t1 = std::time::Instant::now();
        // A photo over the GPU's size cap renders in strips on export too: render only the
        // strips the view needs, and finish their rows as the whole would be finished.
        // Without a GPU the same, on the CPU, for any photo larger than the proxy.
        let windowed = job.gpu.map_or(src.width.max(src.height) > loader::PROXY_MAX_DIM, |g| !g.can_host(src.width, src.height));
        let window = Some(()).filter(|_| windowed).and_then(|_| {
            let plan = awpr_core::pipeline::WindowPlan::new(&job.adj, ctx, src.width, src.height)?;
            let y0 = ((job.rows.0.clamp(0.0, 1.0) * plan.out_h as f32).floor() as usize).min(plan.out_h - 1);
            let y1 = ((job.rows.1.clamp(0.0, 1.0) * plan.out_h as f32).ceil() as usize).clamp(y0 + 1, plan.out_h);
            let out = plan
                .render(&job.adj, y0, y1, |a, b| match job.gpu {
                    Some(g) => g.local_rows(src, &job.adj, ctx, a, b),
                    None => Ok(awpr_core::pipeline::local_rows_cpu(src, &job.adj, ctx, a, b)),
                })
                .ok()?;
            Some((out, y0, plan.out_w, plan.out_h))
        });
        let (out, y_off, out_w, out_h) = window.unwrap_or_else(|| {
            let out = job.gpu.and_then(|g| g.apply_any(src, &job.adj, ctx).ok()).unwrap_or_else(|| apply_to_float(src, &job.adj, ctx));
            let (w, h) = (out.width, out.height);
            (out, 0, w, h)
        });
        let image = to_color_image(&out);
        crate::trace(&format!("detail: rendered rows {}..{} of {}x{} in {} ms (total {} ms)", y_off, y_off + out.height, out_w, out_h, t1.elapsed().as_millis(), t0.elapsed().as_millis()));
        self.send(Msg::Detail(Box::new(DetailFrame { id: job.id, source_long: src.width.max(src.height), image, y_off, out_w, out_h, millis: t0.elapsed().as_millis() })));
    }

    // ---- CPU rendering (no usable GPU) -------------------------------------------

    pub fn cpu_render(&self, proxy: Arc<FloatImage>, adj: ImageAdjustments, ctx: ProcessContext, version: u64) {
        let w = self.clone();
        std::thread::spawn(move || {
            let out = apply_to_float(&proxy, &adj, &ctx);
            w.send(Msg::CpuRendered { version, image: Arc::new(out) });
        });
    }
}

/// Photos the folder cache builder decodes at once. Each holds up to two full-size float
/// decodes (about 2 GB for 61 MP), and LibRaw already spreads one decode over the cores
/// (OpenMP), so more at once mostly costs memory: two, or one on a machine with less
/// than 12 GB (the open photo and its 100 % view need their own 2 GB).
/// AWPR_CACHE_THREADS overrides (1–8).
fn cache_threads() -> usize {
    let auto = || {
        let gb = total_memory_bytes().map(|b| b as f64 / (1u64 << 30) as f64);
        let n = if gb.is_some_and(|g| g < 12.0) { 1 } else { 2 };
        crate::trace(&format!("cache threads: {n} (memory: {})", gb.map_or("unknown".to_string(), |g| format!("{g:.1} GB"))));
        n
    };
    std::env::var("AWPR_CACHE_THREADS").ok().and_then(|v| v.parse::<usize>().ok()).map(|n| n.clamp(1, 8)).unwrap_or_else(auto)
}

/// The machine's physical memory, when the system tells.
#[cfg(windows)]
fn total_memory_bytes() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut m = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: `m` is a properly sized MEMORYSTATUSEX with dwLength set, as the call requires.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some(m.total_phys)
}

#[cfg(target_os = "linux")]
fn total_memory_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.split_whitespace().next()?.parse::<u64>().ok()?;
    Some(kb * 1024)
}

#[cfg(target_os = "macos")]
fn total_memory_bytes() -> Option<u64> {
    extern "C" {
        fn sysctlbyname(name: *const std::ffi::c_char, oldp: *mut std::ffi::c_void, oldlenp: *mut usize, newp: *mut std::ffi::c_void, newlen: usize) -> std::ffi::c_int;
    }
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: hw.memsize is a 64-bit integer; `value` and `len` describe exactly that buffer.
    let r = unsafe { sysctlbyname(c"hw.memsize".as_ptr(), (&mut value as *mut u64).cast(), &mut len, std::ptr::null_mut(), 0) };
    (r == 0 && len == std::mem::size_of::<u64>()).then_some(value)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn total_memory_bytes() -> Option<u64> {
    None
}

/// Attach LibRaw's colour data to a RAW's EXIF when it is missing. True when added.
pub fn enrich_camera_color(path: &str, e: &mut ExifData, opt: LoaderOptions) -> bool {
    if e.camera.as_ref().is_some_and(|c| c.is_valid()) || !paths::is_raw(path) || !opt.use_libraw {
        return false;
    }
    match libraw::read_camera_color(path) {
        Some(c) => {
            e.camera = Some(c);
            true
        }
        None => false,
    }
}

/// One strip thumbnail with its photo's adjustments applied. Port of the Swift
/// `renderThumbnail`, including the white-balance rebase for camera previews.
pub fn render_thumbnail(base: &ThumbnailBase, item: &Item, adjustments: Option<ImageAdjustments>) -> FloatImage {
    let (stored, exif, _) = store::load_all(&item.path, item.copy);
    let mut a = adjustments.or(stored).unwrap_or_default();
    // 處理版本 3 RAW with its linear proxy built: the thumbnail renders from the linear
    // strip thumbnail, the editor's own source (until then from the 8-bit one below).
    let camera = exif.as_ref().and_then(|e| e.camera.clone()).filter(|c| c.is_valid());
    if a.is_v3() && camera.is_some() && paths::is_raw(&item.path) {
        if let Some((lin, gain)) = loader::load_thumbnail_v3(&item.path) {
            let ctx = ProcessContext { camera, source_kind: SourceKind::LinearCamera { gain }, ..Default::default() };
            return apply_to_float(&lin, &a, &ctx);
        }
    }
    // A Display P3 HEIF: read as P3 by version 3, converted to sRGB for the others.
    let p3 = loader::source_primaries(&item.path) == SourcePrimaries::DisplayP3;
    if store::is_default(&a) && !(p3 && a.is_v3()) {
        if p3 {
            let mut b = base.buffer.clone();
            awpr_core::v3::p3_to_srgb_encoded(&mut b);
            return b;
        }
        return base.buffer.clone();
    }
    let mut buffer = std::borrow::Cow::Borrowed(&base.buffer);
    let source_primaries = if p3 { loader::fit_primaries(buffer.to_mut(), &a, SourcePrimaries::DisplayP3) } else { SourcePrimaries::Srgb };
    let mut ctx = ProcessContext { camera: exif.as_ref().and_then(|e| e.camera.clone()), source_primaries, ..Default::default() };
    if let Some(src) = base.proxy_source {
        ctx.white_balance_reference = src.white_balance_reference();
    } else if paths::is_raw(&item.path) {
        // The camera's own rendering, balanced to cam_mul: apply only the offset from
        // as-shot, or the white balance would be applied twice.
        ctx.white_balance_reference = WhiteBalanceReference::AsShot;
        if let Some(e) = exif.as_ref().filter(|e| e.has_as_shot_white_balance()) {
            if ctx.camera.is_none() {
                a.temperature = 5200.0 + (a.temperature - e.color_temperature);
            }
        }
    }
    apply_to_float(&buffer, &a, &ctx)
}

pub fn to_color_image(img: &FloatImage) -> egui::ColorImage {
    egui::ColorImage::from_rgb([img.width, img.height], &codec::to_rgb8(img))
}
