//! Плагин YaJarvis «HI на экране» для Яндекс Станции Лайт 2 (plum).
//! Слушает события `wake` и завершения разговора напрямую от ядра по JSON-RPC (stdio)
//! и отображает HI -> SAY/ON/AI/GO -> bYE на 7-сегментном дисплее часов
//! с опциональной автояркостью по датчику освещённости ltr308als01.

use jarvis_plugin_sdk::process::rpc::{Peer, Result, PROTOCOL};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tokio::sync::OnceCell;

const LED_ROOT: &str = "/sys/class/leds";
const ALS_PATH: &str = "/sys/bus/iio/devices/iio:device0/in_intensity_input";
const FRAME_DELAY_MS: u64 = 60;
const SHORT_WORD_FRAMES: u32 = 18; // ~1.1–1.2 с
const TALK_MAX_FRAMES: u32 = 3000; // страховка ~3 мин
const BYE_GRACE_MS: u64 = 1500; // пауза перед bYE на случай переключения сессии (например, ChatGPT Dot)

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProfileWord {
    profile: String,
    word: String,
}

#[derive(Clone, Debug)]
struct Config {
    auto_brightness: bool,
    brightness: u8,
    show_hi: bool,
    talk_word: String,
    profile_words: Vec<ProfileWord>,
    show_bye: bool,
    target: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_brightness: true,
            brightness: 120,
            show_hi: true,
            talk_word: "SAY".into(),
            profile_words: Vec::new(),
            show_bye: true,
            target: String::new(),
        }
    }
}

impl Config {
    fn from_settings(settings: &Value) -> Self {
        let auto_brightness = settings["auto_brightness"].as_bool().unwrap_or(true);
        let brightness = settings["brightness"]
            .as_f64()
            .map(|v| v.round().clamp(20.0, 255.0) as u8)
            .unwrap_or(120);
        let show_hi = settings["show_hi"].as_bool().unwrap_or(true);
        let talk_word = settings["talk_word"]
            .as_str()
            .unwrap_or("SAY")
            .trim()
            .to_string();
        let profile_words = settings["profile_words"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let profile = item["profile"].as_str()?.trim().to_lowercase();
                        let word = item["word"].as_str()?.trim().to_string();
                        if profile.is_empty() || word.is_empty() {
                            return None;
                        }
                        Some(ProfileWord { profile, word })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let show_bye = settings["show_bye"].as_bool().unwrap_or(true);
        let target = settings["target"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        Self {
            auto_brightness,
            brightness,
            show_hi,
            talk_word,
            profile_words,
            show_bye,
            target,
        }
    }

    fn word_for_event(&self, event: &Value) -> String {
        for key in ["profile", "assistant", "name", "wake_word", "word"] {
            if let Some(s) = event[key].as_str() {
                let low = s.to_lowercase();
                for pw in &self.profile_words {
                    if low.contains(&pw.profile) {
                        return pw.word.clone();
                    }
                }
            }
        }
        self.talk_word.clone()
    }

    fn effective_brightness(&self) -> u8 {
        if !self.auto_brightness {
            return self.brightness;
        }
        let Ok(raw) = fs::read_to_string(ALS_PATH) else {
            return self.brightness;
        };
        let Ok(lux) = raw.trim().parse::<f64>() else {
            return self.brightness;
        };
        brightness_for_lux(lux)
    }
}

fn brightness_for_lux(lux: f64) -> u8 {
    if lux < 3.0 {
        30
    } else if lux < 15.0 {
        65
    } else if lux < 60.0 {
        115
    } else if lux < 200.0 {
        170
    } else {
        230
    }
}

struct State {
    cfg: Mutex<Config>,
    last_word: Mutex<String>,
    gen: Arc<AtomicU64>,
    active: Arc<AtomicBool>,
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

fn set_seg(digit: u8, seg: char, brightness: u8) {
    let path = PathBuf::from(LED_ROOT)
        .join(format!("plum:white:clock{seg}{digit}"))
        .join("brightness");
    write_brightness(&path, brightness);
}

fn draw_word(leds: &[PathBuf], word: &str, brightness: u8) {
    for p in leds {
        write_brightness(p, 0);
    }
    let pattern: &[(u8, &str)] = match word {
        "HI" => &[(1, "BCEFG"), (2, "BC")],
        "SAY" => &[(0, "ACDFG"), (1, "ABCEFG"), (2, "BCDFG")],
        "ON" => &[(1, "ABCDEF"), (2, "CEG")],
        "AI" => &[(1, "ABCEFG"), (2, "BC")],
        "GO" => &[(1, "ACDEFG"), (2, "ABCDEF")],
        "bYE" => &[(0, "CDEFG"), (1, "BCDFG"), (2, "ADEFG")],
        _ => &[],
    };
    for (digit, segs) in pattern {
        for ch in segs.chars() {
            set_seg(*digit, ch, brightness);
        }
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

fn is_end_event(kind: &str) -> bool {
    matches!(
        kind,
        "conversation_end" | "dialog_end" | "session_end" | "end" | "stop" | "idle" | "bye"
    )
}

fn is_resume_event(kind: &str) -> bool {
    matches!(
        kind,
        "session_start"
            | "dialog_start"
            | "conversation_start"
            | "speak"
            | "reply"
            | "tts"
            | "tts_start"
            | "listening"
    )
}

impl State {
    fn new(params: &Value) -> Self {
        let leds = discover_clock_leds();
        let supported = !leds.is_empty();
        let cfg = Config::from_settings(&params["settings"]);
        let last_word = cfg.talk_word.clone();
        Self {
            cfg: Mutex::new(cfg),
            last_word: Mutex::new(last_word),
            gen: Arc::new(AtomicU64::new(0)),
            active: Arc::new(AtomicBool::new(false)),
            leds,
            supported,
        }
    }

    fn status_text(&self) -> String {
        if !self.supported {
            return "Дисплей plum:white:clock* не найден (поддерживается Лайт 2)".into();
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let mut parts = Vec::new();
        if cfg.show_hi {
            parts.push("HI".to_string());
        }
        if cfg.talk_word != "none" && !cfg.talk_word.is_empty() {
            parts.push(cfg.talk_word.clone());
        }
        if cfg.show_bye {
            parts.push("bYE".to_string());
        }
        let seq = if parts.is_empty() {
            "выкл".to_string()
        } else {
            parts.join(" → ")
        };
        let br = if cfg.auto_brightness {
            format!("авто ({})", cfg.effective_brightness())
        } else {
            cfg.brightness.to_string()
        };
        format!("{seq} · яркость {br}")
    }

    fn start_session(&self, talk_word: String) {
        if !self.supported {
            return;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        if !cfg.show_hi && (talk_word == "none" || talk_word.is_empty()) {
            return;
        }
        *self.last_word.lock().unwrap() = talk_word.clone();
        let br = cfg.effective_brightness();
        let my_gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.active.store(true, Ordering::SeqCst);
        let gen = self.gen.clone();
        let active = self.active.clone();
        let leds = self.leds.clone();

        thread::spawn(move || {
            if cfg.show_hi {
                for _ in 0..SHORT_WORD_FRAMES {
                    if gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    draw_word(&leds, "HI", br);
                    thread::sleep(Duration::from_millis(FRAME_DELAY_MS));
                }
            }
            if talk_word != "none" && !talk_word.is_empty() {
                for _ in 0..TALK_MAX_FRAMES {
                    if gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    draw_word(&leds, &talk_word, br);
                    thread::sleep(Duration::from_millis(FRAME_DELAY_MS));
                }
            }
            if gen.load(Ordering::SeqCst) == my_gen {
                active.store(false, Ordering::SeqCst);
            }
        });
    }

    fn resume_talk(&self) {
        if !self.supported {
            return;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let talk_word = self.last_word.lock().unwrap().clone();
        if talk_word == "none" || talk_word.is_empty() {
            return;
        }
        let br = cfg.effective_brightness();
        let my_gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.active.store(true, Ordering::SeqCst);
        let gen = self.gen.clone();
        let active = self.active.clone();
        let leds = self.leds.clone();

        thread::spawn(move || {
            for _ in 0..TALK_MAX_FRAMES {
                if gen.load(Ordering::SeqCst) != my_gen {
                    return;
                }
                draw_word(&leds, &talk_word, br);
                thread::sleep(Duration::from_millis(FRAME_DELAY_MS));
            }
            if gen.load(Ordering::SeqCst) == my_gen {
                active.store(false, Ordering::SeqCst);
            }
        });
    }

    fn end_session(&self) {
        if !self.supported || !self.active.load(Ordering::SeqCst) {
            return;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let talk_word = self.last_word.lock().unwrap().clone();
        let br = cfg.effective_brightness();
        let my_gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        let gen = self.gen.clone();
        let active = self.active.clone();
        let leds = self.leds.clone();

        thread::spawn(move || {
            let steps = (BYE_GRACE_MS / FRAME_DELAY_MS).max(1);
            for _ in 0..steps {
                if gen.load(Ordering::SeqCst) != my_gen {
                    return;
                }
                if talk_word != "none" && !talk_word.is_empty() {
                    draw_word(&leds, &talk_word, br);
                }
                thread::sleep(Duration::from_millis(FRAME_DELAY_MS));
            }
            if gen.load(Ordering::SeqCst) != my_gen {
                return;
            }
            active.store(false, Ordering::SeqCst);
            if !cfg.show_bye {
                return;
            }
            for _ in 0..SHORT_WORD_FRAMES {
                if gen.load(Ordering::SeqCst) != my_gen {
                    return;
                }
                draw_word(&leds, "bYE", br);
                thread::sleep(Duration::from_millis(FRAME_DELAY_MS));
            }
        });
    }

    fn run_demo(&self) {
        if !self.supported {
            return;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let br = cfg.effective_brightness();
        let my_gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        let gen = self.gen.clone();
        let leds = self.leds.clone();

        thread::spawn(move || {
            let mut seq: Vec<&str> = Vec::new();
            if cfg.show_hi {
                seq.push("HI");
            }
            if cfg.talk_word != "none" && !cfg.talk_word.is_empty() {
                seq.push(cfg.talk_word.as_str());
            }
            if cfg.show_bye {
                seq.push("bYE");
            }
            for word in seq {
                for _ in 0..SHORT_WORD_FRAMES {
                    if gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    draw_word(&leds, word, br);
                    thread::sleep(Duration::from_millis(FRAME_DELAY_MS));
                }
            }
        });
    }

    fn handle_request(&self, method: &str, params: Value) -> Result {
        match method {
            "configure" => {
                *self.cfg.lock().unwrap() = Config::from_settings(&params["settings"]);
                Ok(json!({ "status": self.status_text() }))
            }
            "status" => Ok(json!({ "status": self.status_text() })),
            "event" => {
                let kind = params["type"].as_str().unwrap_or("");
                if kind == "wake" {
                    let cfg = self.cfg.lock().unwrap().clone();
                    if matches_target(&cfg.target, &params) {
                        let word = cfg.word_for_event(&params);
                        self.start_session(word);
                    }
                } else if is_resume_event(kind) {
                    if self.active.load(Ordering::SeqCst) {
                        self.resume_talk();
                    }
                } else if is_end_event(kind) {
                    self.end_session();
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
                    self.run_demo();
                    return Ok(json!({ "message": "Показал демо на экране." }));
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
                    state.gen.fetch_add(1, Ordering::SeqCst);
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
    fn config_clamps_and_parses_toggles() {
        let cfg = Config::from_settings(&json!({
            "auto_brightness": false,
            "brightness": 999,
            "show_hi": false,
            "talk_word": "ON",
            "show_bye": true,
            "target": "  Элира  "
        }));
        assert!(!cfg.auto_brightness);
        assert_eq!(cfg.brightness, 255);
        assert!(!cfg.show_hi);
        assert_eq!(cfg.talk_word, "ON");
        assert!(cfg.show_bye);
        assert_eq!(cfg.target, "элира");
    }

    #[test]
    fn lux_curve_scales_smoothly() {
        assert_eq!(brightness_for_lux(0.8), 30);
        assert_eq!(brightness_for_lux(8.0), 65);
        assert_eq!(brightness_for_lux(30.0), 115);
        assert_eq!(brightness_for_lux(100.0), 170);
        assert_eq!(brightness_for_lux(500.0), 230);
    }

    #[test]
    fn target_filter_matches_profile_and_empty() {
        let ev = json!({"type": "wake", "profile": "Элира"});
        assert!(matches_target("", &ev));
        assert!(matches_target("all", &ev));
        assert!(matches_target("элира", &ev));
        assert!(!matches_target("джарвис", &ev));
    }

    #[test]
    fn end_events_detected() {
        assert!(is_end_event("conversation_end"));
        assert!(is_end_event("dialog_end"));
        assert!(is_end_event("idle"));
        assert!(is_end_event("bye"));
        assert!(!is_end_event("wake"));
    }

    #[test]
    fn resume_events_cancel_bye() {
        assert!(is_resume_event("session_start"));
        assert!(is_resume_event("speak"));
        assert!(is_resume_event("tts_start"));
        assert!(!is_resume_event("conversation_end"));
    }

    #[test]
    fn profile_words_override_default() {
        let cfg = Config::from_settings(&json!({
            "talk_word": "GO",
            "profile_words": [
                { "profile": "Джарвис", "word": "SAY" },
                { "profile": "Элира", "word": "AI" }
            ]
        }));
        assert_eq!(cfg.word_for_event(&json!({"profile": "Джарвис"})), "SAY");
        assert_eq!(cfg.word_for_event(&json!({"profile": "Элира"})), "AI");
        assert_eq!(cfg.word_for_event(&json!({"profile": "Другой"})), "GO");
    }
}
