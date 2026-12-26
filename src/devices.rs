//! Enumeración de dispositivos de video (capturadora y cámaras virtuales v4l2loopback).

use std::path::PathBuf;
use v4l::capability::Flags;
use v4l::framesize::FrameSizeEnum;
use v4l::frameinterval::FrameIntervalEnum;
use v4l::prelude::*;
use v4l::video::Capture;
use v4l::FourCC;

/// Cuadros por segundo exactos (p. ej. 60000/1001 = 59.94). Redondearlos hacía que GStreamer
/// rechazara el formato en capturadoras que no dan un número entero.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fps {
    pub num: u32,
    pub den: u32,
}

impl Fps {
    /// Valor redondeado: es lo que se muestra y se guarda en la configuración.
    pub fn round(self) -> u32 {
        (self.num as f32 / self.den.max(1) as f32).round() as u32
    }
}

#[derive(Clone, Debug)]
pub struct Mode {
    pub fourcc: [u8; 4],
    pub w: u32,
    pub h: u32,
    pub fps: Vec<Fps>,
}

impl Mode {
    pub fn label(&self) -> String {
        format!("{}x{}", self.w, self.h)
    }
}

#[derive(Clone, Debug)]
pub struct CaptureDev {
    pub path: PathBuf,
    pub name: String,

    pub modes: Vec<Mode>,
}

#[derive(Clone, Debug)]
pub struct LoopbackDev {
    pub path: PathBuf,
    pub name: String,
}

/// Formatos de entrada que sabemos manejar.
pub const SUPPORTED_IN: [&[u8; 4]; 2] = [b"MJPG", b"YUYV"];

fn is_loopback(driver: &str) -> bool {
    driver.contains("loopback")
}

pub fn list_capture() -> Vec<CaptureDev> {
    let mut out = Vec::new();
    let mut nodes = v4l::context::enum_devices();
    nodes.sort_by_key(|n| n.index());
    for node in nodes {
        let Ok(dev) = Device::with_path(node.path()) else { continue };
        let Ok(caps) = dev.query_caps() else { continue };
        if is_loopback(&caps.driver) || !caps.capabilities.contains(Flags::VIDEO_CAPTURE) {
            continue;
        }
        let Ok(formats) = dev.enum_formats() else { continue };
        let mut modes = Vec::new();
        for f in formats {
            if !SUPPORTED_IN.iter().any(|s| **s == f.fourcc.repr) {
                continue;
            }
            let Ok(sizes) = dev.enum_framesizes(f.fourcc) else { continue };
            for s in sizes {
                let discretes: Vec<_> = match s.size {
                    FrameSizeEnum::Discrete(d) => vec![d],
                    // `to_discrete()` generaría todas las combinaciones posibles (millones con paso de 1 px).
                    FrameSizeEnum::Stepwise(r) => [(3840, 2160), (2560, 1440), (1920, 1080), (1600, 900), (1280, 720), (960, 540), (640, 360)]
                        .into_iter()
                        .filter(|&(w, h)| {
                            (r.min_width..=r.max_width).contains(&w)
                                && (r.min_height..=r.max_height).contains(&h)
                                && (w - r.min_width) % r.step_width.max(1) == 0
                                && (h - r.min_height) % r.step_height.max(1) == 0
                        })
                        .map(|(width, height)| v4l::framesize::Discrete { width, height })
                        .collect(),
                };
                for d in discretes {
                    let mut fps = Vec::new();
                    if let Ok(ints) = dev.enum_frameintervals(f.fourcc, d.width, d.height) {
                        for i in ints {
                            if let FrameIntervalEnum::Discrete(fr) = i.interval {
                                if fr.numerator > 0 {
                                    let v = Fps { num: fr.denominator, den: fr.numerator };
                                    if v.round() > 0 && !fps.iter().any(|f: &Fps| f.round() == v.round()) {
                                        fps.push(v);
                                    }
                                }
                            }
                        }
                    }
                    if fps.is_empty() {
                        fps.push(Fps { num: 30, den: 1 });
                    }
                    fps.sort_unstable_by_key(|f| std::cmp::Reverse(f.round()));
                    modes.push(Mode { fourcc: f.fourcc.repr, w: d.width, h: d.height, fps });
                }
            }
        }
        if modes.is_empty() {
            continue; // nodo de metadatos u otro
        }
        modes.sort_by(|a, b| (b.w * b.h).cmp(&(a.w * a.h)));
        out.push(CaptureDev {
            path: node.path().to_path_buf(),
            name: caps.card.clone(),

            modes,
        });
    }
    out
}

pub fn list_loopback() -> Vec<LoopbackDev> {
    let mut out = Vec::new();
    let mut nodes = v4l::context::enum_devices();
    nodes.sort_by_key(|n| n.index());
    for node in nodes {
        let Ok(dev) = Device::with_path(node.path()) else { continue };
        let Ok(caps) = dev.query_caps() else { continue };
        if is_loopback(&caps.driver) {
            out.push(LoopbackDev { path: node.path().to_path_buf(), name: caps.card.clone() });
        }
    }
    out
}

pub fn fourcc_str(f: &[u8; 4]) -> String {
    FourCC::new(f).str().unwrap_or("????").to_string()
}

/// Crea (o recrea) la cámara virtual con pkexec. Bloquea mientras el usuario escribe su contraseña.
pub fn create_virtual_cam() -> Result<(), String> {
    let script = "modprobe -r v4l2loopback 2>/dev/null; \
                  modprobe v4l2loopback devices=1 video_nr=42 card_label='MiauCap Cam' exclusive_caps=1 max_buffers=2";
    let st = std::process::Command::new("pkexec")
        .args(["sh", "-c", script])
        .status()
        .map_err(|e| format!("No se pudo ejecutar pkexec: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err("modprobe falló. ¿Instalaste v4l2loopback? (sudo pacman -S v4l2loopback-dkms linux-cachyos-headers)".into())
    }
}
