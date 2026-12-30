//! Плагин YaJarvis «HI на экране» для Яндекс Станции Лайт 2 (plum).
//! Слушает событие активации `wake` напрямую от ядра по JSON-RPC (stdio)
//! и кратковременно отображает «HI» на 7-сегментном дисплее часов.

use jarvis_plugin_sdk::process::rpc::{Peer, Result, PROTOCOL};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tokio::sync::OnceCell;

const LED_ROOT: &str = "/sys/class/leds";
const H_SEGMENTS: [&str; 5] = ["B", "C", "E", "F", "G"];
const I_SEGMENTS: [&str; 2] = ["B", "C"];
const FRAME_DELAY_MS: u64 = 60;

#[derive(Clone, Debug)]
struct Config {
    brightness: u8,
    frames: u32,
    target: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            brightness: 120,
            frames: 40,
            target: String::new(),
        }
    }
}

impl Config {
    fn from_settings(settings: &Value) -> Self {
        let brightness = settings["brightness"]
            .as_f64()
            .map(|v| v.round().clamp(20.0, 255.0) as u8)
            .unwrap_or(120);
        let frames = settings["frames"]
            .as_f64()
            .map(|v| v.round().clamp(10.0, 200.0) as u32)
            .unwrap_or(40);
        let target = settings["target"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        Self {
            brightness,
            frames,
            target,
        }
    }
}

struct State {
    cfg: Mutex<Config>,
    busy: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    leds: Vec<PathBuf>,
    supported: bool,
}

fn discover_clock_leds() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(LED_ROOT) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("plum:white:clock") {
            let brightness = entry.path().join("brightness");
            if brightness.exists() {
                out.push(brightness);
            }
        }
    }
    out.sort();
    out
}

fn write_brightness(path: &Path, value: u8) {
    let _ = fs::write(path, value.to_string());
}

fn draw_hi(leds: &[PathBuf], brightness: u8) {
    for p in leds {
        write_brightness(p, 0);
    }
    for seg in H_SEGMENTS {
        write_brightness(
            &PathBuf::from(LED_ROOT)
                .join(format!("plum:white:clock{seg}1"))
                .join("brightness"),
            brightness,
        );
    }
    for seg in I_SEGMENTS {
        write_brightness(
            &PathBuf::from(LED_ROOT)
                .join(format!("plum:white:clock{seg}2"))
                .join("brightness"),
            brightness,
        );
    }
}

fn matches_target(target: &str, event: &Value) -> bool {
    if target.is_empty() || target == "all" {
        return true;
    }
    for key in ["profile", "name", "wake_word", "word", "assistant"] {
        if let Some(s) = event[key].as_str() {
            if s.to_lowercase().contains(target) {
                return true;
            }
        }
    }
    false
}

impl State {
    fn new(params: &Value) -> Self {
        let leds = discover_clock_leds();
        let supported = !leds.is_empty();
        let cfg = Config::from_settings(&params["settings"]);
        Self {
            cfg: Mutex::new(cfg),
            busy: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            leds,
            supported,
        }
    }

    fn status_text(&self) -> String {
        if !self.supported {
            return "Дисплей plum:white:clock* не найден (поддерживается Лайт 2)".into();
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let target = if cfg.target.is_empty() {
            "все".to_string()
        } else {
            cfg.target
        };
        format!("HI · яркость {} · {} шагов · {}", cfg.brightness, cfg.frames, target)
    }

    fn trigger_hi(&self) {
        if !self.supported {
            return;
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let leds = self.leds.clone();
        let busy = self.busy.clone();
        let stop = self.stop.clone();

        thread::spawn(move || {
            // Мгновенно зажигаем HI без предварительного чтения backup из sysfs:
            // после завершения цикла штатная Алиса (maind) сама возвращает часы.
            for _ in 0..cfg.frames {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                draw_hi(&leds, cfg.brightness);
                thread::sleep(Duration::from_millis(FRAME_DELAY_MS));
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    fn handle_request(&self, method: &str, params: Value) -> Result {
        match method {
            "configure" => {
                let new_cfg = Config::from_settings(&params["settings"]);
                *self.cfg.lock().unwrap() = new_cfg;
                Ok(json!({ "status": self.status_text() }))
            }
            "status" => Ok(json!({ "status": self.status_text() })),
            "event" => {
                let kind = params["type"].as_str().unwrap_or("");
                if kind == "wake" {
                    let target = self.cfg.lock().unwrap().target.clone();
                    if matches_target(&target, &params) {
                        self.trigger_hi();
                    }
                }
                Ok(Value::Null)
            }
            "panel.action" => {
                let action = params["action"].as_str().unwrap_or("");
                if action == "test" {
                    if !self.supported {
                        return Ok(json!({
                            "message": "Дисплей plum:white:clock* не найден на этой модели."
                        }));
                    }
                    self.trigger_hi();
                    return Ok(json!({ "message": "Показал HI на экране." }));
                }
                Err(format!("Неизвестное действие: {action}"))
            }
            _ => Err(format!("Плагин не поддерживает метод {method}")),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let plugin = Arc::new(OnceCell::<Arc<State>>::new());
    let endpoint = Peer::open(
        tokio::io::stdin(),
        tokio::io::stdout(),
        Box::new(move |_peer, method, params| {
            let plugin = plugin.clone();
            Box::pin(async move {
                if method == "init" {
                    if params["api"] != PROTOCOL {
                        return Err("Несовместимый API ядра".into());
                    }
                    let id = params["id"].as_str().ok_or("Нет идентификатора плагина")?;
                    if id != "hi-display" {
                        return Err(format!("Неизвестный плагин {id}"));
                    }
                    let state = plugin
                        .get_or_try_init(|| async {
                            Ok::<Arc<State>, String>(Arc::new(State::new(&params)))
                        })
                        .await?;
                    return Ok(json!({ "api": PROTOCOL, "status": state.status_text() }));
                }
                let state = plugin.get().ok_or("Плагин ещё не запущен")?;
                if method == "shutdown" {
                    state.stop.store(true, Ordering::SeqCst);
                    return Ok(Value::Null);
                }
                state.handle_request(&method, params)
            })
        }),
    );
    endpoint.closed().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_clamps_bounds() {
        let cfg = Config::from_settings(&json!({
            "brightness": 999,
            "frames": 1,
            "target": "  Элира  "
        }));
        assert_eq!(cfg.brightness, 255);
        assert_eq!(cfg.frames, 10);
        assert_eq!(cfg.target, "элира");
    }

    #[test]
    fn target_filter_matches_profile_and_empty() {
        let ev = json!({"type": "wake", "profile": "Элира"});
        assert!(matches_target("", &ev));
        assert!(matches_target("all", &ev));
        assert!(matches_target("элира", &ev));
        assert!(!matches_target("джарвис", &ev));
    }
}
