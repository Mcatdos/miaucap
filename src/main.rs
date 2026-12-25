//! MiauCap — recibe tu capturadora HDMI USB y la manda a Discord
//! (como webcam virtual o como ventana para compartir pantalla), con audio por PipeWire.

mod audio;
mod devices;
mod engine;

const LOGO: &[u8] = include_bytes!("../packaging/miaucap.png");

/// Solo resoluciones 16:9 (1280x720, 1920x1080, 640x360…).
fn is_169(m: &devices::Mode) -> bool {
    m.w * 9 == m.h * 16
}

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;

use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions, ViewportBuilder, ViewportCommand, ViewportId};
use engine::{CamMode, DecoderPref, EngineConfig, Shared};

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
struct Settings {
    input_name: String,
    fourcc: String,
    w: u32,
    h: u32,
    fps: u32,
    cam_enabled: bool,
    cam_mode: CamMode,
    decoder: DecoderPref,
    audio_source: String,
    monitor: bool,
    latency_ms: u32,
    preview: bool,
    autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            input_name: String::new(),
            fourcc: "MJPG".into(),
            w: 1280,
            h: 720,
            fps: 30,
            cam_enabled: true,
            cam_mode: CamMode::Compatible,
            decoder: DecoderPref::Auto,
            audio_source: String::new(),
            monitor: true,
            latency_ms: 30,
            preview: true,
            autostart: false,
        }
    }
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("miaucap").join("config.json")
}

fn load_settings() -> Settings {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_settings(s: &Settings) {
    let p = config_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(t) = serde_json::to_string_pretty(s) {
        let _ = std::fs::write(p, t);
    }
}

struct App {
    s: Settings,
    caps: Vec<devices::CaptureDev>,
    loops: Vec<devices::LoopbackDev>,
    sources: Vec<audio::Source>,
    sel_cap: usize,
    sel_loop: usize,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    tex: Option<TextureHandle>,
    tex_size: [usize; 2],
    icon: Arc<egui::IconData>,
    logo: TextureHandle,
    router: audio::Router,
    tx_open: bool,
    tx_fullscreen: bool,
    msg: Option<(String, bool)>,
    cap_vol: u32,
    gpu_ok: bool,
    guard_src: Arc<std::sync::Mutex<String>>,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        style(&cc.egui_ctx);
        audio::cleanup_stale();
        let missing = engine::missing_plugins();
        let s = load_settings();
        let icon = icon();
        let img = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
        let mut app = Self {
            logo: cc.egui_ctx.load_texture("logo", img, TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear))),
            icon: Arc::new(icon),
            s,
            caps: vec![],
            loops: vec![],
            sources: vec![],
            sel_cap: 0,
            sel_loop: 0,
            shared: Shared::new(),
            worker: None,
            tex: None,
            tex_size: [0, 0],
            router: audio::Router::default(),
            tx_open: false,
            tx_fullscreen: false,
            msg: None,
            cap_vol: 100,
            guard_src: audio::spawn_default_source_guard(),
            gpu_ok: engine::available_backends().into_iter().any(|b| b != engine::Backend::Cpu),
        };
        app.refresh();
        if !missing.is_empty() {
            app.msg = Some((format!("Faltan plugins de GStreamer: sudo pacman -S {}", missing.join(" ")), true));
        }
        if app.s.autostart && !app.caps.is_empty() {
            app.start(&cc.egui_ctx);
        }
        app
    }

    fn refresh(&mut self) {
        self.caps = devices::list_capture();
        self.loops = devices::list_loopback();
        self.sources = audio::list_sources();
        self.sel_cap = self.caps.iter().position(|c| c.name == self.s.input_name).unwrap_or(0);
        self.sel_loop = self.loops.iter().position(|l| l.name.contains("MiauCap")).unwrap_or(0);
        if !self.sources.iter().any(|x| x.name == self.s.audio_source) {
            if let Some(c) = self.caps.get(self.sel_cap) {
                if let Some(i) = audio::guess_capture_source(&self.sources, &c.name) {
                    self.s.audio_source = self.sources[i].name.clone();
                }
            }
        }
        self.fix_mode();
    }

    /// Asegura que formato/resolución/fps existan en la capturadora elegida.
    fn fix_mode(&mut self) {
        let Some(c) = self.caps.get(self.sel_cap) else { return };
        self.s.input_name = c.name.clone();
        let fcc = self.s.fourcc.as_bytes();
        let ok = c.modes.iter().any(|m| m.fourcc == fcc && m.w == self.s.w && m.h == self.s.h);
        if !ok {
            let pick = c
                .modes
                .iter()
                .filter(|m| m.fourcc == fcc && is_169(m))
                .find(|m| m.w <= 1280)
                .or_else(|| c.modes.iter().find(|m| &m.fourcc == b"MJPG" && m.w <= 1280))
                .or_else(|| c.modes.iter().find(|m| is_169(m)))
                .or_else(|| c.modes.first());
            if let Some(m) = pick {
                self.s.fourcc = devices::fourcc_str(&m.fourcc);
                self.s.w = m.w;
                self.s.h = m.h;
            }
        }
        if let Some(m) = self.current_mode() {
            if !m.fps.contains(&self.s.fps) {
                self.s.fps = *m.fps.iter().find(|&&f| f <= 60).unwrap_or(&m.fps[0]);
            }
        }
    }

    fn current_mode(&self) -> Option<&devices::Mode> {
        let c = self.caps.get(self.sel_cap)?;
        c.modes.iter().find(|m| m.fourcc == self.s.fourcc.as_bytes() && m.w == self.s.w && m.h == self.s.h)
    }

    fn running(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.stop();
        let Some(c) = self.caps.get(self.sel_cap) else {
            self.msg = Some(("No se encontró ninguna capturadora. Conéctala y pulsa ⟳.".into(), true));
            return;
        };
        let mut f = [0u8; 4];
        f.copy_from_slice(&self.s.fourcc.as_bytes()[..4]);
        let cam_out = if self.s.cam_enabled {
            self.loops.get(self.sel_loop).map(|l| (l.path.clone(), self.s.cam_mode))
        } else {
            None
        };
        let cfg = EngineConfig { input: c.path.clone(), fourcc: f, w: self.s.w, h: self.s.h, fps: self.s.fps, cam_out, decoder: self.s.decoder };
        self.shared.want_preview.store(self.s.preview || self.tx_open, Ordering::Relaxed);
        self.worker = Some(engine::spawn(cfg, self.shared.clone(), ctx.clone()));
        self.apply_audio();
        self.msg = None;
        save_settings(&self.s);
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }

    fn apply_audio(&mut self) {
        let src = (!self.s.audio_source.is_empty()).then(|| self.s.audio_source.clone());
        let mon = if self.s.monitor { src.as_deref() } else { None };
        if let Err(e) = self.router.set_monitor(mon, self.s.latency_ms) {
            self.msg = Some((format!("Audio (escuchar): {e}"), true));
        }
        *self.guard_src.lock().unwrap() = src.clone().unwrap_or_default();
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let mut p = self.shared.preview.lock().unwrap();
        if !p.fresh {
            return;
        }
        p.fresh = false;
        let size = [p.w, p.h];
        let img = egui::ColorImage { size, pixels: std::mem::take(&mut p.pixels) };
        drop(p);
        match &mut self.tex {
            Some(t) => t.set(img, TextureOptions::LINEAR),
            None => self.tex = Some(ctx.load_texture("captura", img, TextureOptions::LINEAR)),
        }
        self.tex_size = size;
    }

    fn draw_video(&self, ui: &mut egui::Ui, placeholder: &str) {
        let avail = ui.available_rect_before_wrap();
        ui.painter().rect_filled(avail, 6.0, Color32::from_rgb(8, 8, 12));
        if let (Some(t), true) = (&self.tex, self.running()) {
            let [w, h] = self.tex_size;
            if w > 0 && h > 0 {
                let ar = w as f32 / h as f32;
                let mut size = avail.size();
                if size.x / size.y > ar {
                    size.x = size.y * ar;
                } else {
                    size.y = size.x / ar;
                }
                let rect = egui::Rect::from_center_size(avail.center(), size);
                ui.painter().image(t.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
            }
        } else {
            ui.painter().text(avail.center(), egui::Align2::CENTER_CENTER, placeholder, egui::FontId::proportional(16.0), Color32::from_gray(110));
        }
        ui.allocate_rect(avail, egui::Sense::hover());
    }

    fn side_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let running = self.running();
        let mut restart = false;
        let mut audio_changed = false;

        ui.horizontal(|ui| {
            ui.image((self.logo.id(), egui::vec2(28.0, 28.0)));
            ui.heading(RichText::new("MiauCap").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("⟳").on_hover_text("Volver a buscar dispositivos").clicked() {
                    self.refresh();
                }
            });
        });
        ui.add_space(4.0);

        // ── Entrada ───────────────────────────────
        section(ui, "🎮  Entrada (capturadora)");
        if self.caps.is_empty() {
            ui.colored_label(Color32::from_rgb(240, 170, 80), "No hay capturadora. Conéctala a un puerto USB 3.0 (azul) y pulsa ⟳.");
        } else {
            let names: Vec<String> = self.caps.iter().map(|c| format!("{}  ({})", c.name, c.path.display())).collect();
            let prev = self.sel_cap;
            egui::ComboBox::from_id_salt("cap").width(ui.available_width()).selected_text(&names[self.sel_cap]).show_ui(ui, |ui| {
                for (i, n) in names.iter().enumerate() {
                    ui.selectable_value(&mut self.sel_cap, i, n);
                }
            });
            if prev != self.sel_cap {
                self.fix_mode();
                restart = true;
            }
            let modes = self.caps[self.sel_cap].modes.clone();
            let mut fccs: Vec<String> = modes.iter().map(|m| devices::fourcc_str(&m.fourcc)).collect();
            fccs.dedup();
            fccs.sort();
            fccs.dedup();
            ui.horizontal(|ui| {
                let before = (self.s.fourcc.clone(), self.s.w, self.s.h, self.s.fps);
                egui::ComboBox::from_id_salt("fcc").width(70.0).selected_text(&self.s.fourcc).show_ui(ui, |ui| {
                    for f in &fccs {
                        ui.selectable_value(&mut self.s.fourcc, f.clone(), f);
                    }
                });
                let res: Vec<&devices::Mode> = modes.iter().filter(|m| m.fourcc == self.s.fourcc.as_bytes() && is_169(m)).collect();
                egui::ComboBox::from_id_salt("res").width(100.0).selected_text(format!("{}x{}", self.s.w, self.s.h)).show_ui(ui, |ui| {
                    for m in &res {
                        if ui.selectable_label(m.w == self.s.w && m.h == self.s.h, m.label()).clicked() {
                            self.s.w = m.w;
                            self.s.h = m.h;
                        }
                    }
                });
                let fps_list = self.current_mode().map(|m| m.fps.clone()).unwrap_or_default();
                egui::ComboBox::from_id_salt("fps").width(70.0).selected_text(format!("{} fps", self.s.fps)).show_ui(ui, |ui| {
                    for f in fps_list {
                        ui.selectable_value(&mut self.s.fps, f, format!("{f} fps"));
                    }
                });
                if before != (self.s.fourcc.clone(), self.s.w, self.s.h, self.s.fps) {
                    self.fix_mode();
                    restart = true;
                }
            });
            ui.small("MJPG = más fps y resolución. 60 fps = menos retraso (un cuadro dura 16 ms en vez de 33). Para la cámara de Discord basta 1280x720.");
        }
        ui.add_space(6.0);
        let (txt, col) = if running { ("Detener", Color32::from_rgb(200, 70, 80)) } else { ("▶  Iniciar", Color32::from_rgb(70, 150, 255)) };
        if ui.add_sized([ui.available_width(), 34.0], egui::Button::new(RichText::new(txt).size(16.0).color(Color32::WHITE)).fill(col)).clicked() {
            if running {
                self.stop();
                self.router.shutdown();
            } else {
                self.start(ctx);
            }
        }

        // ── Opción 1: Webcam ──────────────────────
        ui.add_space(10.0);
        section(ui, "📷  Opción 1 · Webcam virtual (cámara de Discord)");
        if ui.checkbox(&mut self.s.cam_enabled, "Mandar a la cámara virtual").changed() {
            restart = true;
        }
        if self.loops.is_empty() {
            ui.colored_label(Color32::from_rgb(240, 170, 80), "No existe la cámara virtual todavía.");
            if ui.button("➕  Crear cámara virtual «MiauCap Cam»").on_hover_text("Pide tu contraseña (pkexec) y carga v4l2loopback").clicked() {
                let was = running;
                self.stop();
                match devices::create_virtual_cam() {
                    Ok(()) => {
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        self.refresh();
                        self.msg = Some(("Cámara virtual creada.".into(), false));
                        if was {
                            self.start(ctx);
                        }
                    }
                    Err(e) => self.msg = Some((e, true)),
                }
            }
        } else {
            let names: Vec<String> = self.loops.iter().map(|l| format!("{} ({})", l.name, l.path.display())).collect();
            let prev = self.sel_loop;
            egui::ComboBox::from_id_salt("loop").width(ui.available_width()).selected_text(&names[self.sel_loop.min(names.len() - 1)]).show_ui(ui, |ui| {
                for (i, n) in names.iter().enumerate() {
                    ui.selectable_value(&mut self.sel_loop, i, n);
                }
            });
            if prev != self.sel_loop {
                restart = true;
            }
            ui.horizontal(|ui| {
                let m0 = self.s.cam_mode;
                ui.radio_value(&mut self.s.cam_mode, CamMode::Compatible, "Compatible")
                    .on_hover_text("Convierte a YUYV. Funciona siempre en Discord.");
                ui.radio_value(&mut self.s.cam_mode, CamMode::Ligero, "Ligero (MJPEG)")
                    .on_hover_text("Pasa el MJPEG directo: casi 0% CPU. Si Discord se ve negro, usa Compatible.");
                if m0 != self.s.cam_mode {
                    restart = true;
                }
            });
            ui.small("Discord › Ajustes › Voz y video › Cámara › «MiauCap Cam». La app debe estar corriendo antes de abrir ese menú.");
        }

        // ── Opción 2: Transmisión ─────────────────
        ui.add_space(10.0);
        section(ui, "🖥  Opción 2 · Ventana para transmitir");
        let lbl = if self.tx_open { "Cerrar ventana de transmisión" } else { "Abrir ventana de transmisión" };
        if ui.add_sized([ui.available_width(), 28.0], egui::Button::new(lbl)).clicked() {
            self.tx_open = !self.tx_open;
        }
        ui.small("Discord › Compartir pantalla › Ventanas › «MiauCap Transmisión». Doble clic en ella = pantalla completa. Se ve a la calidad completa de la capturadora.");

        // ── Audio ────────────────────────────────
        ui.add_space(10.0);
        section(ui, "🔊  Audio");
        if self.sources.is_empty() {
            ui.colored_label(Color32::from_rgb(240, 170, 80), "No se ven fuentes de audio (¿pactl instalado?).");
        } else {
            let cur = self.sources.iter().find(|x| x.name == self.s.audio_source).map(|x| x.desc.clone()).unwrap_or("— ninguna —".into());
            let before = self.s.audio_source.clone();
            ui.label("Audio de la capturadora:");
            egui::ComboBox::from_id_salt("asrc").width(ui.available_width()).selected_text(cur).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.s.audio_source, String::new(), "— ninguna —");
                for x in &self.sources {
                    ui.selectable_value(&mut self.s.audio_source, x.name.clone(), &x.desc);
                }
            });
            if before != self.s.audio_source {
                audio_changed = true;
            }
            if !self.s.audio_source.is_empty() {
                ui.horizontal(|ui| {
                    ui.label("Volumen:");
                    if ui.add(egui::Slider::new(&mut self.cap_vol, 0..=150).suffix("%")).drag_stopped() {
                        audio::set_source_volume(&self.s.audio_source, self.cap_vol);
                    }
                });
            }
            audio_changed |= ui.checkbox(&mut self.s.monitor, "Escucharla en mis audífonos/bocinas").changed();
            ui.small("El audio solo sale por tus audífonos/bocinas. La app no crea micrófonos virtuales, y si tu sistema intenta usar la capturadora como micrófono, la app lo regresa a tu micro real.");
            ui.horizontal(|ui| {
                ui.label("Latencia:");
                if ui.add(egui::Slider::new(&mut self.s.latency_ms, 10..=200).suffix(" ms")).drag_stopped() {
                    audio_changed = true;
                }
            });
        }

        // ── Rendimiento ──────────────────────────
        ui.add_space(10.0);
        section(ui, "⚡  Rendimiento");
        ui.horizontal(|ui| {
            ui.label("Decodificar con:");
            let d0 = self.s.decoder;
            egui::ComboBox::from_id_salt("dec")
                .selected_text(match self.s.decoder {
                    DecoderPref::Auto => "Automático",
                    DecoderPref::Gpu => "GPU Intel",
                    DecoderPref::Cpu => "CPU",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.s.decoder, DecoderPref::Auto, "Automático (GPU si se puede)");
                    ui.selectable_value(&mut self.s.decoder, DecoderPref::Gpu, "GPU Intel (VA-API)");
                    ui.selectable_value(&mut self.s.decoder, DecoderPref::Cpu, "CPU");
                });
            if d0 != self.s.decoder {
                restart = true;
            }
        });
        if self.gpu_ok {
            ui.small("VA-API disponible: la gráfica decodifica, convierte y escala.");
        } else {
            ui.colored_label(
                Color32::from_rgb(240, 170, 80),
                "No se detectó VA-API. Instala: sudo pacman -S intel-media-driver gst-plugins-bad",
            );
        }
        ui.small("Lo más ligero posible: cámara en modo Ligero + vista previa apagada (0 decodificación en esta app).");

        // ── Opciones ─────────────────────────────
        ui.add_space(10.0);
        section(ui, "⚙  Opciones");
        if ui.checkbox(&mut self.s.preview, "Vista previa en esta ventana").on_hover_text("Apágala para gastar menos CPU").changed() {
            save_settings(&self.s);
        }
        if ui.checkbox(&mut self.s.autostart, "Iniciar captura al abrir la app").changed() {
            save_settings(&self.s);
        }

        if restart && running {
            self.start(ctx);
        } else if restart {
            save_settings(&self.s);
        }
        if audio_changed {
            save_settings(&self.s);
            if self.running() {
                self.apply_audio();
            }
        }
    }
}

fn section(ui: &mut egui::Ui, t: &str) {
    ui.label(RichText::new(t).strong().color(Color32::from_rgb(150, 190, 255)));
    ui.separator();
}

fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = Color32::from_rgb(18, 19, 26);
    v.window_fill = Color32::from_rgb(22, 23, 31);
    v.extreme_bg_color = Color32::from_rgb(12, 12, 18);
    v.selection.bg_fill = Color32::from_rgb(60, 110, 220);
    v.widgets.inactive.corner_radius = 6.0.into();
    v.widgets.hovered.corner_radius = 6.0.into();
    v.widgets.active.corner_radius = 6.0.into();
    ctx.set_visuals(v);
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let want = (self.s.preview && !minimized) || self.tx_open;
        self.shared.want_preview.store(want, Ordering::Relaxed);
        self.shared.full_preview.store(self.tx_open, Ordering::Relaxed);
        self.update_texture(ctx);

        egui::SidePanel::left("panel").resizable(false).exact_width(330.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.side_panel(ui, ctx));
        });

        let stats = self.shared.stats.lock().unwrap().clone();
        egui::TopBottomPanel::bottom("estado").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if stats.running {
                    ui.colored_label(Color32::from_rgb(90, 220, 130), "•");
                    ui.label(format!("{}  ·  {:.1} fps reales", stats.info, stats.fps));
                    if let Some(b) = stats.backend {
                        ui.label(format!(" · {}", b.label()));
                    }
                    if let Some(l) = stats.latency_ms {
                        ui.label(format!(" · retraso interno {:.1} ms", l))
                            .on_hover_text("Desde que el cuadro sale de la capturadora hasta que está listo en pantalla");
                    }
                    if stats.cam_ok {
                        ui.label(" · 📷 cámara virtual activa");
                    }
                } else {
                    ui.colored_label(Color32::from_gray(120), "•  Detenido");
                }
            });
            if let Some(n) = &stats.note {
                ui.colored_label(Color32::from_rgb(240, 190, 90), n);
            }
            if let Some(e) = &stats.error {
                ui.colored_label(Color32::from_rgb(255, 110, 110), e);
            }
            if let Some((m, err)) = &self.msg {
                ui.colored_label(if *err { Color32::from_rgb(255, 110, 110) } else { Color32::from_rgb(120, 220, 150) }, m);
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.tx_open {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("📡  Transmitiendo\nVista previa apagada para no gastar recursos.\nEl video está en la ventana «MiauCap Transmisión».").size(16.0).color(Color32::from_gray(150)))
                });
            } else if self.s.preview {
                self.draw_video(ui, "Pulsa ▶ Iniciar");
            } else {
                ui.centered_and_justified(|ui| ui.label("Vista previa apagada (ahorra CPU)"));
            }
        });

        // Opción 2: ventana limpia para compartir en Discord
        if self.tx_open {
            let fs = self.tx_fullscreen;
            let mut close = false;
            let mut toggle_fs = false;
            let shared = self.shared.clone();
            ctx.show_viewport_immediate(
                ViewportId::from_hash_of("miaucap_tx"),
                ViewportBuilder::default()
                    .with_title("MiauCap Transmisión")
                    .with_app_id("miaucap-transmision")
                    .with_icon(self.icon.clone())
                    .with_inner_size([self.s.w.max(640) as f32 * 0.75, self.s.h.max(360) as f32 * 0.75]),
                |ctx, _class| {
                    // Tamaño real de la ventana en píxeles: la GPU escala el video exactamente a eso.
                    if let Some(r) = ctx.input(|i| i.viewport().inner_rect) {
                        let ppp = ctx.pixels_per_point();
                        let (w, h) = ((r.width() * ppp) as u64, (r.height() * ppp) as u64);
                        shared.tx_size.store((w << 32) | h, Ordering::Relaxed);
                    }
                    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(Color32::BLACK)).show(ctx, |ui| {
                        let r = ui.available_rect_before_wrap();
                        self.draw_video(ui, "Esperando señal…");
                        let resp = ui.interact(r, ui.id().with("tx"), egui::Sense::click());
                        if resp.double_clicked() {
                            toggle_fs = true;
                        }
                    });
                    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && fs {
                        toggle_fs = true;
                    }
                    if ctx.input(|i| i.viewport().close_requested()) {
                        close = true;
                    }
                },
            );
            if toggle_fs {
                self.tx_fullscreen = !self.tx_fullscreen;
                ctx.send_viewport_cmd_to(ViewportId::from_hash_of("miaucap_tx"), ViewportCommand::Fullscreen(self.tx_fullscreen));
            }
            if close {
                self.tx_open = false;
                self.tx_fullscreen = false;
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        save_settings(&self.s);
        self.stop();
        self.router.shutdown();
    }
}

fn icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(LOGO).expect("logo PNG válido")
}

fn main() -> eframe::Result {
    if let Err(e) = gstreamer::init() {
        eprintln!("No se pudo iniciar GStreamer: {e}. Instala: sudo pacman -S gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad");
        std::process::exit(1);
    }
    let opts = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("MiauCap")
            .with_app_id("miaucap")
            .with_icon(icon())
            .with_inner_size([1100.0, 680.0])
            .with_min_inner_size([760.0, 520.0]),
        // Sin vsync: con dos ventanas cada una esperaba su propio vsync y bajaba a la mitad de fps (stuttering).
        // Igual solo se redibuja cuando llega un cuadro nuevo.
        vsync: false,
        ..Default::default()
    };
    eframe::run_native("MiauCap", opts, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}
