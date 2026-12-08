//! Drives the whole جدولي window offscreen (wgpu, no window) from a script, as a person would:
//! clicks, typing and keys, plus control-channel requests and screenshots. Made for testing the
//! AI Agent pane (وكيل) end to end.
//!
//! `cargo run -p gridcraft-ui-egui --example agent_shot -- script.jsonl`
//!
//! The script is JSON lines. The first line may set up the window:
//! `{"lang": "ar", "width": 1440, "height": 900, "sample": "sales"}` (Arabic, mirrored like the app).
//! Then, one per line:
//! - `{"cmd": "cell.set", "params": {…}}` runs a command; `{"method": …, "params": …}` sends a
//!   control-channel request (printed; `UI_SHOT_FULL=1` prints whole replies).
//! - `{"click": "label"}` clicks the widget with that accessible label where it is drawn;
//!   `{"clickRole": "MultilineTextInput"}` clicks the first widget with that role.
//! - `{"type": "text"}` types into the focused widget; `{"key": "Enter"}` presses a key.
//! - `{"shot": "/abs/out.png"}`, `{"steps": n}`, `{"wait": ms}`.
//! - `{"waitAgent": ms, "transcript": "/abs/chat.json"}` runs frames until the agent's turn ends.

// A test driver for the desktop: it reads the wall clock to wait for the model.
#![allow(clippy::disallowed_methods)]

use egui_kittest::kittest::Queryable;
use gridcraft_engine::Session;
use gridcraft_ui_egui::{ControlRequest, SheetApp};
use serde_json::{Value, json};

fn main() {
    let path = std::env::args().nth(1).expect("usage: agent_shot script.jsonl");
    let script = std::fs::read_to_string(&path).expect("read script");
    let lines: Vec<Value> = script.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).expect("json line")).collect();
    let head = lines.first().cloned().unwrap_or_default();
    let lang = head.get("lang").and_then(Value::as_str).unwrap_or("ar").to_string();
    let w = head.get("width").and_then(Value::as_f64).unwrap_or(1440.0) as f32;
    let h = head.get("height").and_then(Value::as_f64).unwrap_or(900.0) as f32;
    let mut session = Session::new();
    match head.get("sample").and_then(Value::as_str) {
        Some(s) => {
            session.execute("file.new", json!({"sample": s})).expect("sample");
        }
        None => {
            session.new_workbook();
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<ControlRequest>();
    let mut app = SheetApp::new(session, Default::default());
    app.control_rx = Some(rx);
    let language = gridcraft_ui_egui::i18n::Language::parse(&lang).unwrap_or_default();
    app.ui.language = language;
    let mut harness =
        egui_kittest::Harness::builder().with_size(egui::vec2(w, h)).with_pixels_per_point(2.0).with_max_steps(64).wgpu().build_ui_state(
            |ui, app: &mut SheetApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
                gridcraft_ui_egui::mirror::output(ui.ctx());
            },
            app,
        );
    SheetApp::setup_context_for_language(&harness.ctx, false, language);
    harness.ctx.add_plugin(gridcraft_ui_egui::mirror::MirrorInput);
    step_n(&mut harness, 14);
    for l in lines.iter().skip(if head.get("lang").is_some() || head.get("sample").is_some() || head.get("width").is_some() { 1 } else { 0 }) {
        if let Some(p) = l.get("shot").and_then(Value::as_str) {
            step_n(&mut harness, 4);
            match harness.render() {
                Ok(img) => {
                    img.save(p).expect("save png");
                    println!("shot {p}");
                }
                Err(e) => eprintln!("render failed: {e}"),
            }
        } else if let Some(n) = l.get("steps").and_then(Value::as_u64) {
            step_n(&mut harness, n as usize);
        } else if let Some(ms) = l.get("wait").and_then(Value::as_u64) {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                step(&mut harness);
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        } else if let Some(ms) = l.get("waitAgent").and_then(Value::as_u64) {
            let start = std::time::Instant::now();
            let end = start + std::time::Duration::from_millis(ms);
            step_n(&mut harness, 4);
            while harness.state().agent_running() && std::time::Instant::now() < end {
                step(&mut harness);
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
            step_n(&mut harness, 6);
            println!("agent: {} ms", start.elapsed().as_millis());
            if let Some(p) = l.get("transcript").and_then(Value::as_str) {
                std::fs::write(p, harness.state().agent_transcript().to_string()).expect("write transcript");
            }
        } else if let Some(label) = l.get("click").and_then(Value::as_str) {
            let rect = harness.query_by_label(label).map(|n| n.rect());
            match rect {
                Some(r) => click(&mut harness, r.center(), w),
                None => eprintln!("click: no widget labelled {label:?}"),
            }
            step_n(&mut harness, 3);
        } else if let Some(role) = l.get("clickRole").and_then(Value::as_str) {
            let role = match role {
                "MultilineTextInput" => egui::accesskit::Role::MultilineTextInput,
                "TextInput" => egui::accesskit::Role::TextInput,
                "PasswordInput" => egui::accesskit::Role::PasswordInput,
                _ => egui::accesskit::Role::Button,
            };
            let rect = harness.query_by_role(role).map(|n| n.rect());
            match rect {
                Some(r) => click(&mut harness, r.center(), w),
                None => eprintln!("clickRole: none found"),
            }
            step_n(&mut harness, 3);
        } else if let Some(t) = l.get("type").and_then(Value::as_str) {
            harness.input_mut().events.push(egui::Event::Text(t.to_string()));
            step_n(&mut harness, 3);
        } else if let Some(k) = l.get("key").and_then(Value::as_str) {
            let key = egui::Key::from_name(k).expect("key name");
            for pressed in [true, false] {
                harness.input_mut().events.push(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Default::default() });
                step(&mut harness);
            }
            step_n(&mut harness, 3);
        } else if let Some(id) = l.get("cmd").and_then(Value::as_str) {
            let r = harness.state_mut().run(id, l.get("params").cloned().unwrap_or(json!({})));
            println!("{id}: {}", r.map(|v| v.to_string()).unwrap_or_else(|e| format!("ERROR {e}")).chars().take(300).collect::<String>());
            step_n(&mut harness, 3);
        } else if let Some(m) = l.get("method").and_then(Value::as_str) {
            let (req, reply) = ControlRequest::new(m, l.get("params").cloned().unwrap_or_default());
            tx.send(req).expect("send");
            for _ in 0..60 {
                step(&mut harness);
                if let Ok(r) = reply.try_recv() {
                    let s = r.to_string();
                    let cut = if std::env::var_os("UI_SHOT_FULL").is_some() { s.len() } else { s.len().min(300) };
                    println!("{m}: {}", s.get(..cut).unwrap_or(&s));
                    break;
                }
            }
            step_n(&mut harness, 2);
        }
    }
}

/// A click where the person sees `at` (a point as laid out): in the mirrored Arabic window it is
/// drawn at the other side, and the app's input hook maps it back.
fn click(harness: &mut egui_kittest::Harness<'_, SheetApp>, at: egui::Pos2, width: f32) {
    let pos = if gridcraft_ui_egui::mirror::active() { egui::pos2(width - at.x, at.y) } else { at };
    harness.input_mut().events.push(egui::Event::PointerMoved(pos));
    step(harness);
    for pressed in [true, false] {
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        });
        step(harness);
    }
}

fn step(harness: &mut egui_kittest::Harness<'_, SheetApp>) {
    let mut raw = std::mem::take(harness.input_mut());
    let ctx = harness.ctx.clone();
    harness.state_mut().raw_input_hook(&ctx, &mut raw);
    *harness.input_mut() = raw;
    harness.step();
}

fn step_n(harness: &mut egui_kittest::Harness<'_, SheetApp>, n: usize) {
    for _ in 0..n {
        step(harness);
    }
}
