//! Ruteo de audio con PipeWire (vía pactl / pipewire-pulse). No procesamos audio nosotros:
//! PipeWire lo mueve directamente, así la app casi no gasta CPU.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Source {
    pub name: String,
    pub desc: String,
}

const TAG: &str = "miaucap";

fn pactl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .map_err(|e| format!("No se encontró pactl ({e}). Instala: sudo pacman -S libpulse"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

pub fn list_sources() -> Vec<Source> {
    let Ok(txt) = pactl(&["-f", "json", "list", "sources"]) else { return vec![] };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { return vec![] };
    let mut out = Vec::new();
    for s in v.as_array().into_iter().flatten() {
        let name = s["name"].as_str().unwrap_or_default().to_string();
        if name.is_empty() || name.ends_with(".monitor") || name.contains(TAG) {
            continue;
        }
        let desc = s["description"].as_str().unwrap_or(&name).to_string();
        out.push(Source { name, desc });
    }
    out
}

/// Intenta adivinar cuál fuente de audio es la capturadora (comparte nombre USB con el video).
pub fn guess_capture_source(sources: &[Source], video_name: &str) -> Option<usize> {
    let vn = video_name.to_lowercase();
    let keywords = ["capture", "captura", "hdmi", "macrosilicon", "ms2109", "ms2130", "usb3", "video", "uvc", "cam link", "elgato"];
    let mut best: Option<(usize, i32)> = None;
    for (i, s) in sources.iter().enumerate() {
        let d = format!("{} {}", s.desc, s.name).to_lowercase();
        if !d.contains("usb") && !d.contains("capture") && !d.contains("hdmi") {
            continue;
        }
        let mut score = 0;
        for k in keywords {
            if d.contains(k) {
                score += 2;
            }
        }
        for word in vn.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 3) {
            if d.contains(word) {
                score += 3;
            }
        }
        if best.map_or(true, |(_, b)| score > b) {
            best = Some((i, score));
        }
    }
    best.filter(|(_, s)| *s > 0).map(|(i, _)| i)
}

fn load(module: &str, args: &[String]) -> Result<u32, String> {
    let mut a = vec!["load-module".to_string(), module.to_string()];
    a.extend(args.iter().cloned());
    let refs: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
    pactl(&refs)?.parse::<u32>().map_err(|e| format!("pactl devolvió algo raro: {e}"))
}

fn unload(id: u32) {
    let _ = pactl(&["unload-module", &id.to_string()]);
}

/// Quita módulos que hayan quedado de una ejecución anterior (por si la app se cerró mal).
pub fn cleanup_stale() {
    let Ok(txt) = pactl(&["-f", "json", "list", "modules"]) else { return };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { return };
    for m in v.as_array().into_iter().flatten() {
        let arg = m["argument"].as_str().unwrap_or_default();
        if arg.contains(TAG) {
            if let Some(id) = m["index"].as_u64() {
                unload(id as u32);
            }
        }
    }
}

#[derive(Default)]
pub struct Router {
    monitor: Option<u32>,
}

impl Router {
    /// Escuchar la capturadora en tus audífonos/bocinas.
    pub fn set_monitor(&mut self, source: Option<&str>, latency_ms: u32) -> Result<(), String> {
        if let Some(id) = self.monitor.take() {
            unload(id);
        }
        if let Some(src) = source {
            let id = load(
                "module-loopback",
                &[
                    format!("source={src}"),
                    format!("latency_msec={latency_ms}"),
                    "source_dont_move=true".into(),
                    format!("sink_input_properties=media.name={TAG}_escucha"),
                ],
            )?;
            self.monitor = Some(id);
        }
        Ok(())
    }

    pub fn shutdown(&mut self) {
        let _ = self.set_monitor(None, 0);
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn set_source_volume(name: &str, pct: u32) {
    let _ = pactl(&["set-source-volume", name, &format!("{pct}%")]);
}

/// Volumen actual de la fuente, en %.
pub fn source_volume(name: &str) -> Option<u32> {
    // "Volume: front-left: 65536 / 100% / 0.00 dB, …"
    pactl(&["get-source-volume", name]).ok()?.split_whitespace().find_map(|w| w.strip_suffix('%')?.parse().ok())
}

/// Vigila el micrófono predeterminado del sistema. Si PipeWire elige la capturadora como
/// micrófono (pasa al reconectar el micro), lo regresa al último micrófono real que tenías.
/// Así Discord nunca manda el audio del juego como si fuera tu voz.
///
/// Escucha los avisos de `pactl subscribe`; antes lanzaba un proceso cada 2 s para siempre.
#[derive(Default)]
pub struct MicGuard {
    /// (fuente de la capturadora, último micrófono bueno)
    state: Mutex<(String, String)>,
}

impl MicGuard {
    pub fn spawn() -> Arc<Self> {
        let guard = Arc::new(Self::default());
        let g = guard.clone();
        std::thread::Builder::new()
            .name("miaucap-micguard".into())
            .spawn(move || {
                loop {
                    g.watch();
                    // PipeWire se reinició o falta pactl: reintentar con calma.
                    std::thread::sleep(Duration::from_secs(10));
                }
            })
            .expect("hilo micguard");
        guard
    }

    pub fn set_capture(&self, source: &str) {
        self.state.lock().unwrap().0 = source.to_string();
        self.check();
    }

    fn watch(&self) {
        let mut cmd = Command::new("pactl");
        cmd.arg("subscribe").env("LC_ALL", "C").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        // Si la app muere de golpe, que el hijo no quede huérfano.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let Ok(mut child) = cmd.spawn() else { return };
        self.check();
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if is_default_change(&line) {
                    self.check();
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn check(&self) {
        let Ok(def) = pactl(&["get-default-source"]) else { return };
        let mut st = self.state.lock().unwrap();
        let (cap, last_good) = &mut *st;
        let bad = def.contains(TAG) || def.ends_with(".monitor") || (!cap.is_empty() && def == *cap);
        if !bad {
            *last_good = def;
            return;
        }
        if cap.is_empty() && last_good.is_empty() {
            return;
        }
        // El último micro bueno si sigue conectado; si no, cualquier entrada real que no sea la capturadora.
        let sources = list_sources();
        let pick = sources.iter().find(|s| s.name == *last_good).or_else(|| sources.iter().find(|s| s.name != *cap));
        if let Some(s) = pick.filter(|s| s.name != def && s.name != *cap) {
            let _ = pactl(&["set-default-source", &s.name]);
        }
    }
}

/// Avisos que pueden significar que cambió el micrófono predeterminado.
/// Se ignoran los de clientes: cada `pactl` que lanzamos genera uno y haría un ciclo.
fn is_default_change(line: &str) -> bool {
    line.contains(" on server") || (line.contains(" on source #") && !line.contains("'change'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eventos_del_vigilante() {
        assert!(is_default_change("Event 'change' on server #4294967295"));
        assert!(is_default_change("Event 'remove' on source #58"));
        assert!(!is_default_change("Event 'change' on source #58"));
        assert!(!is_default_change("Event 'new' on client #900"));
        assert!(!is_default_change("Event 'new' on source-output #12"));
    }
}
