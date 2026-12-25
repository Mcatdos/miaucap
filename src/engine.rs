//! Motor de captura con GStreamer.
//!
//! Todo el trabajo pesado (decodificar el MJPEG, convertir colores y escalar) se hace en la
//! gráfica Intel por VA-API (`vajpegdec` + `vapostproc`). El CPU solo mueve punteros.
//! Si VA-API no está disponible o falla, cae automáticamente a CPU (libjpeg-turbo).
//!
//! Latencia: todas las colas son de 1 cuadro con descarte (leaky), y los sinks no esperan
//! al reloj (sync=false), así que nunca se acumulan cuadros viejos.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui::Color32;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum CamMode {
    /// Convierte a YUYV (en la GPU): lo acepta cualquier app.
    Compatible,
    /// Manda el MJPEG tal cual: 0 decodificación. Discord lo decodifica.
    Ligero,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum DecoderPref {
    Auto,
    Gpu,
    Cpu,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    /// Plugin `va` moderno (gst-plugins-bad ≥ 1.22)
    Va,
    /// Plugin viejo `gstreamer-vaapi`
    Vaapi,
    Cpu,
}

impl Backend {
    pub fn label(self) -> &'static str {
        match self {
            Backend::Va => "GPU Intel (VA-API)",
            Backend::Vaapi => "GPU Intel (vaapi)",
            Backend::Cpu => "CPU",
        }
    }
    fn dec(self) -> &'static str {
        match self {
            Backend::Va => "jpegparse ! vajpegdec",
            Backend::Vaapi => "jpegparse ! vaapijpegdec",
            Backend::Cpu => "jpegdec idct-method=ifast",
        }
    }
    /// Convierte color y escala.
    fn conv(self) -> &'static str {
        match self {
            Backend::Va => "vapostproc",
            Backend::Vaapi => "vaapipostproc",
            Backend::Cpu => "videoscale method=bilinear n-threads=2 ! videoconvert n-threads=2",
        }
    }
}

fn has(el: &str) -> bool {
    gst::ElementFactory::find(el).is_some()
}

pub fn available_backends() -> Vec<Backend> {
    let mut v = Vec::new();
    if has("vajpegdec") && has("vapostproc") {
        v.push(Backend::Va);
    }
    if has("vaapijpegdec") && has("vaapipostproc") {
        v.push(Backend::Vaapi);
    }
    v.push(Backend::Cpu);
    v
}

pub fn missing_plugins() -> Vec<&'static str> {
    let mut v = Vec::new();
    for (el, pkg) in [
        ("v4l2src", "gst-plugins-good"),
        ("jpegdec", "gst-plugins-good"),
        ("jpegparse", "gst-plugins-bad"),
        ("videoconvert", "gst-plugins-base"),
        ("appsink", "gst-plugins-base"),
    ] {
        if !has(el) && !v.contains(&pkg) {
            v.push(pkg);
        }
    }
    v
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub input: PathBuf,
    pub fourcc: [u8; 4],
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub cam_out: Option<(PathBuf, CamMode)>,
    pub decoder: DecoderPref,
}

#[derive(Default)]
pub struct Preview {
    pub w: usize,
    pub h: usize,
    pub pixels: Vec<Color32>,
    pub fresh: bool,
}

#[derive(Default, Clone)]
pub struct Stats {
    pub fps: f32,
    pub frames: u64,
    pub info: String,
    pub backend: Option<Backend>,
    pub cam_ok: bool,
    pub latency_ms: Option<f32>,
    pub error: Option<String>,
    pub note: Option<String>,
    pub running: bool,
}

pub struct Shared {
    pub preview: Mutex<Preview>,
    pub stats: Mutex<Stats>,
    pub want_preview: AtomicBool,
    pub full_preview: AtomicBool,
    /// Tamaño en píxeles de la ventana de transmisión (w << 32 | h); 0 = desconocido.
    pub tx_size: AtomicU64,
    pub stop: AtomicBool,
    frames: AtomicU64,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            preview: Mutex::new(Preview::default()),
            stats: Mutex::new(Stats::default()),
            want_preview: AtomicBool::new(true),
            full_preview: AtomicBool::new(false),
            tx_size: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            frames: AtomicU64::new(0),
        })
    }
}

/// Tamaño de la vista previa del panel (la GPU escala; así subimos menos datos a la textura).
const PANEL_MAX_W: u32 = 960;

/// Tamaño que cabe en la ventana conservando la proporción de la captura (la GPU escala).
/// Nunca más grande que la captura; redondeado a múltiplos de 8 para que no cambie a cada píxel.
fn fit_window(w: u32, h: u32, ww: u32, wh: u32) -> (u32, u32) {
    if ww < 16 || wh < 16 {
        return (w, h);
    }
    let (mut ow, mut oh) = if ww as u64 * h as u64 > wh as u64 * w as u64 {
        ((wh as u64 * w as u64 / h as u64) as u32, wh)
    } else {
        (ww, (ww as u64 * h as u64 / w as u64) as u32)
    };
    if ow >= w || oh >= h {
        return (w, h);
    }
    ow = (ow / 8 * 8).max(16);
    oh = (oh / 8 * 8).max(16);
    (ow, oh)
}

fn preview_size(w: u32, h: u32, full: bool) -> (u32, u32) {
    if full || w <= PANEL_MAX_W {
        (w, h)
    } else {
        let ph = (h as u64 * PANEL_MAX_W as u64 / w as u64) as u32 & !1;
        (PANEL_MAX_W, ph.max(2))
    }
}

fn preview_caps(w: u32, h: u32) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", gst::List::new(["RGBA", "RGBx", "BGRA", "BGRx"]))
        .field("width", w as i32)
        .field("height", h as i32)
        .build()
}

fn build_desc(cfg: &EngineConfig, be: Backend, preview: bool) -> String {
    let mjpg = &cfg.fourcc == b"MJPG";
    let (w, h, f) = (cfg.w, cfg.h, cfg.fps);
    let src_caps = if mjpg {
        format!("image/jpeg,width={w},height={h},framerate={f}/1")
    } else {
        format!("video/x-raw,format=YUY2,width={w},height={h},framerate={f}/1")
    };
    let q = "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream";
    let mut d = format!(
        "v4l2src name=cap device=\"{}\" do-timestamp=true ! {src_caps} ! tee name=st allow-not-linked=true ",
        cfg.input.display()
    );

    let sink = |dev: &PathBuf| format!("v4l2sink device=\"{}\" sync=false async=false qos=false", dev.display());

    let mut decoded_tee = false;
    match &cfg.cam_out {
        Some((dev, CamMode::Ligero)) if mjpg => {
            d += &format!(" st. ! {q} ! {} ", sink(dev));
        }
        Some((dev, _)) if !mjpg => {
            // Entrada YUYV: ya es lo que quiere la cámara virtual, se pasa directo.
            d += &format!(" st. ! {q} ! {} ", sink(dev));
        }
        Some((dev, _)) => {
            // MJPEG -> decodificar en GPU -> YUY2 en GPU -> cámara virtual
            d += &format!(
                " st. ! {q} ! {} ! tee name=dt allow-not-linked=true  dt. ! {q} ! {} ! video/x-raw,format=YUY2 ! {} ",
                be.dec(),
                be.conv(),
                sink(dev)
            );
            decoded_tee = true;
        }
        None => {}
    }

    if preview {
        let (pw, ph) = preview_size(w, h, false);
        let head = if decoded_tee {
            format!(" dt. ! {q} ! valve name=pvalve drop=false ! videorate name=prate drop-only=true max-rate=30 ! ")
        } else if mjpg {
            format!(" st. ! {q} ! valve name=pvalve drop=false ! videorate name=prate drop-only=true max-rate=30 ! {} ! ", be.dec())
        } else {
            format!(" st. ! {q} ! valve name=pvalve drop=false ! videorate name=prate drop-only=true max-rate=30 ! ")
        };
        d += &head;
        d += &format!(
            "{} ! capsfilter name=pcaps caps=\"video/x-raw,format=(string){{RGBA,RGBx,BGRA,BGRx}},width={pw},height={ph}\" ! appsink name=prev sync=false drop=true max-buffers=1 enable-last-sample=false ",
            be.conv()
        );
    }
    d
}

pub fn spawn(cfg: EngineConfig, sh: Arc<Shared>, ctx: eframe::egui::Context) -> JoinHandle<()> {
    sh.stop.store(false, Ordering::SeqCst);
    std::thread::Builder::new()
        .name("miaucap-motor".into())
        .spawn(move || {
            *sh.stats.lock().unwrap() = Stats { running: true, ..Default::default() };
            let avail = available_backends();
            let mut order: Vec<Backend> = match cfg.decoder {
                DecoderPref::Cpu => vec![Backend::Cpu],
                _ => avail.clone(),
            };
            if cfg.decoder == DecoderPref::Gpu && order.len() == 1 {
                sh.stats.lock().unwrap().note =
                    Some("No hay VA-API: instala intel-media-driver y gst-plugins-bad. Usando CPU.".into());
            }
            order.dedup();
            let mut result = Err(String::new());
            for (i, be) in order.iter().enumerate() {
                let last = i + 1 == order.len();
                result = run(&cfg, *be, &sh, &ctx, !last);
                match &result {
                    Err(e) if !last && !sh.stop.load(Ordering::Relaxed) => {
                        sh.stats.lock().unwrap().note = Some(format!("{} falló ({e}); probando {}", be.label(), order[i + 1].label()));
                    }
                    _ => break,
                }
            }
            let mut st = sh.stats.lock().unwrap();
            st.running = false;
            if let Err(e) = result {
                if !e.is_empty() {
                    st.error = Some(e);
                }
            }
            drop(st);
            ctx.request_repaint();
        })
        .expect("hilo del motor")
}

/// Corre el pipeline. Si `can_fallback` y falla en los primeros segundos, regresa Err para probar otro backend.
fn run(cfg: &EngineConfig, be: Backend, sh: &Arc<Shared>, ctx: &eframe::egui::Context, can_fallback: bool) -> Result<(), String> {
    let desc = build_desc(cfg, be, true);
    let pipeline = gst::parse::launch(&desc)
        .map_err(|e| format!("pipeline: {e}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "no es pipeline".to_string())?;

    let valve = pipeline.by_name("pvalve");
    let pcaps = pipeline.by_name("pcaps");
    let prate = pipeline.by_name("prate");
    let appsink = pipeline.by_name("prev").and_then(|e| e.downcast::<gst_app::AppSink>().ok());

    // Contador de cuadros justo a la salida de la capturadora.
    sh.frames.store(0, Ordering::Relaxed);
    if let Some(src) = pipeline.by_name("cap").and_then(|c| c.static_pad("src")) {
        let shc = sh.clone();
        src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            shc.frames.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    }

    pipeline.set_state(gst::State::Playing).map_err(|e| format!("no arrancó: {e}"))?;
    {
        let mut st = sh.stats.lock().unwrap();
        st.backend = Some(be);
        st.cam_ok = cfg.cam_out.is_some();
        st.info = format!("{}x{} {} @ {}", cfg.w, cfg.h, crate::devices::fourcc_str(&cfg.fourcc), cfg.fps);
    }

    // Hilo que saca cuadros del appsink y los deja listos para la textura.
    let quit = Arc::new(AtomicBool::new(false));
    let preview_thread = appsink.map(|sink| {
        let shp = sh.clone();
        let quitp = quit.clone();
        let ctxp = ctx.clone();
        let pl = pipeline.clone();
        std::thread::Builder::new()
            .name("miaucap-preview".into())
            .spawn(move || {
                let mut lat_acc = 0.0f32;
                let mut lat_n = 0u32;
                while !quitp.load(Ordering::Relaxed) {
                    let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) else {
                        if sink.is_eos() {
                            break;
                        }
                        continue;
                    };
                    let (Some(buf), Some(caps)) = (sample.buffer(), sample.caps()) else { continue };
                    // Retraso interno: desde que el cuadro salió de la capturadora hasta ahora.
                    if let (Some(pts), Some(now)) = (buf.pts(), pl.current_running_time()) {
                        if now >= pts {
                            lat_acc += (now - pts).nseconds() as f32 / 1e6;
                            lat_n += 1;
                            if lat_n >= 15 {
                                shp.stats.lock().unwrap().latency_ms = Some(lat_acc / lat_n as f32);
                                lat_acc = 0.0;
                                lat_n = 0;
                            }
                        }
                    }
                    let Ok(info) = gst_video::VideoInfo::from_caps(caps) else { continue };
                    let Ok(map) = buf.map_readable() else { continue };
                    let (w, h) = (info.width() as usize, info.height() as usize);
                    let stride = info.stride()[0] as usize;
                    let data = map.as_slice();
                    let fmt = info.format();
                    let bgr = matches!(fmt, gst_video::VideoFormat::Bgra | gst_video::VideoFormat::Bgrx);
                    let mut p = shp.preview.lock().unwrap();
                    p.pixels.clear();
                    p.pixels.reserve(w * h);
                    for y in 0..h {
                        let row = &data[y * stride..y * stride + w * 4];
                        if bgr {
                            p.pixels.extend(row.chunks_exact(4).map(|c| Color32::from_rgb(c[2], c[1], c[0])));
                        } else {
                            p.pixels.extend(row.chunks_exact(4).map(|c| Color32::from_rgb(c[0], c[1], c[2])));
                        }
                    }
                    p.w = w;
                    p.h = h;
                    p.fresh = true;
                    drop(p);
                    ctxp.request_repaint();
                }
            })
            .expect("hilo preview")
    });

    let bus = pipeline.bus().expect("bus");
    let t0 = Instant::now();
    let mut fps_t = Instant::now();
    let mut last_frames = 0u64;
    let mut last_want = None;
    let mut last_full = None;
    let mut res = Ok(());

    while !sh.stop.load(Ordering::Relaxed) {
        // Encender/apagar vista previa y cambiar su tamaño sin reiniciar (la cámara virtual no se corta).
        let want = sh.want_preview.load(Ordering::Relaxed);
        if last_want != Some(want) {
            if let Some(v) = &valve {
                v.set_property("drop", !want);
            }
            last_want = Some(want);
        }
        let full = sh.full_preview.load(Ordering::Relaxed);
        let txs = sh.tx_size.load(Ordering::Relaxed);
        let target = if full { fit_window(cfg.w, cfg.h, (txs >> 32) as u32, txs as u32) } else { preview_size(cfg.w, cfg.h, false) };
        if last_full != Some((full, target)) {
            if let Some(c) = &pcaps {
                let (pw, ph) = target;
                c.set_property("caps", &preview_caps(pw, ph));
            }
            // Panel: 30 fps bastan. Ventana de transmisión: todos los fps.
            if let Some(r) = &prate {
                r.set_property("max-rate", if full { cfg.fps.max(1) as i32 } else { 30 });
            }
            last_full = Some((full, target));
        }

        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Error, gst::MessageType::Eos, gst::MessageType::Warning],
        ) {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(e) => {
                    let txt = format!(
                        "{}{}",
                        e.error(),
                        e.src().map(|s| format!(" [{}]", s.name())).unwrap_or_default()
                    );
                    let early = t0.elapsed() < Duration::from_secs(4) && sh.frames.load(Ordering::Relaxed) < 10;
                    res = Err(if early && can_fallback { txt } else { friendly(&txt) });
                    break;
                }
                MessageView::Eos(_) => {
                    res = Err("La capturadora dejó de mandar video.".into());
                    break;
                }
                MessageView::Warning(w) => {
                    sh.stats.lock().unwrap().note = Some(format!("Aviso: {}", w.error()));
                }
                _ => {}
            }
        }

        if fps_t.elapsed() >= Duration::from_secs(1) {
            let n = sh.frames.load(Ordering::Relaxed);
            let mut st = sh.stats.lock().unwrap();
            st.fps = (n - last_frames) as f32 / fps_t.elapsed().as_secs_f32();
            st.frames = n;
            if n == last_frames && t0.elapsed() > Duration::from_secs(2) {
                st.note = Some("Sin señal (¿consola apagada o con HDCP activado?)".into());
            } else if st.note.as_deref().is_some_and(|x| x.starts_with("Sin señal")) {
                st.note = None;
            }
            last_frames = n;
            fps_t = Instant::now();
            drop(st);
            ctx.request_repaint();
        }
    }

    let _ = pipeline.set_state(gst::State::Null);
    quit.store(true, Ordering::Relaxed);
    if let Some(t) = preview_thread {
        let _ = t.join();
    }
    res
}

fn friendly(e: &str) -> String {
    let l = e.to_lowercase();
    if l.contains("busy") || l.contains("ocupado") {
        format!("La capturadora está ocupada por otra app (¿OBS o Discord la tienen abierta?). {e}")
    } else if l.contains("not-negotiated") || l.contains("negotiat") {
        format!("Formato no aceptado. Prueba otra resolución/fps, o modo Compatible. {e}")
    } else {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(f: &[u8; 4], cam: Option<CamMode>) -> EngineConfig {
        EngineConfig {
            input: "/dev/video0".into(),
            fourcc: *f,
            w: 1920,
            h: 1080,
            fps: 60,
            cam_out: cam.map(|m| ("/dev/video42".into(), m)),
            decoder: DecoderPref::Auto,
        }
    }

    #[test]
    fn descs_parse() {
        gst::init().unwrap();
        for be in [Backend::Cpu] {
            for f in [b"MJPG", b"YUYV"] {
                for cam in [None, Some(CamMode::Compatible), Some(CamMode::Ligero)] {
                    let d = build_desc(&cfg(f, cam), be, true);
                    gst::parse::launch(&d).unwrap_or_else(|e| panic!("{d}\n{e}"));
                }
            }
        }
        assert_eq!(preview_size(1920, 1080, false), (960, 540));
        assert_eq!(preview_size(1920, 1080, true), (1920, 1080));
        assert_eq!(fit_window(1920, 1080, 1280, 900), (1280, 720));
        assert_eq!(fit_window(1920, 1080, 3000, 2000), (1920, 1080));
    }
}

#[cfg(test)]
mod e2e {
    use super::*;
    /// Corre el pipeline real cambiando solo la fuente (videotestsrc) y el sink de la cámara (fakesink).
    #[test]
    fn cpu_pipeline_runs() {
        gst::init().unwrap();
        for (f, cam) in [(b"MJPG", Some(CamMode::Compatible)), (b"MJPG", Some(CamMode::Ligero)), (b"YUYV", None)] {
            let cfg = EngineConfig {
                input: "/dev/video0".into(), fourcc: *f, w: 1280, h: 720, fps: 60,
                cam_out: cam.map(|m| ("/dev/video42".into(), m)), decoder: DecoderPref::Cpu,
            };
            let mut d = build_desc(&cfg, Backend::Cpu, true);
            let src = if f == b"MJPG" {
                "videotestsrc name=cap is-live=true do-timestamp=true ! video/x-raw,width=1280,height=720,framerate=60/1 ! jpegenc quality=85 ! image/jpeg,width=1280,height=720,framerate=60/1"
            } else {
                "videotestsrc name=cap is-live=true do-timestamp=true ! video/x-raw,format=YUY2,width=1280,height=720,framerate=60/1"
            };
            let cut = d.find("! tee name=st").unwrap();
            d = format!("{src} {}", &d[cut..]);
            d = d.replace("v4l2sink device=\"/dev/video42\"", "fakesink");
            let p = gst::parse::launch(&d).unwrap().downcast::<gst::Pipeline>().unwrap();
            let sink = p.by_name("prev").unwrap().downcast::<gst_app::AppSink>().unwrap();
            p.set_state(gst::State::Playing).unwrap();
            let t = Instant::now();
            let mut n = 0;
            let mut lat = 0.0;
            while t.elapsed() < Duration::from_secs(2) {
                if let Some(s) = sink.try_pull_sample(gst::ClockTime::from_mseconds(500)) {
                    n += 1;
                    let pts = s.buffer().unwrap().pts().unwrap();
                    lat = (p.current_running_time().unwrap() - pts).nseconds() as f64 / 1e6;
                    let info = gst_video::VideoInfo::from_caps(s.caps().unwrap()).unwrap();
                    assert_eq!((info.width(), info.height()), (960, 540));
                }
            }
            p.set_state(gst::State::Null).unwrap();
            eprintln!("{} cam={:?}: {n} cuadros preview en 2 s, retraso {lat:.1} ms", String::from_utf8_lossy(f), cam);
            assert!(n > 30, "muy pocos cuadros: {n}");
        }
    }
}
