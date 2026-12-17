//! Development-only UI automation (compiled into debug builds only).
//!
//! `PG_REORDER_DEV_SCREENSHOT=/path/out.ppm` takes a screenshot of the app's
//! own framebuffer once the UI is idle and then closes the window.
//! `PG_REORDER_DEV_ACTIONS=optimize,dryrun` runs those UI actions first
//! (see `WorkbenchApp::run_dev_script` for the list).
//! Used to check rendering of real data without driving the desktop.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct DevScript {
    pub path: PathBuf,
    /// Actions run in order once the UI is idle, e.g. `optimize`, `dryrun`,
    /// `query=Big orders`, `run`, `inspect`, `light`.
    pub actions: Vec<String>,
    pub next_action: usize,
    pub settle_frames: u32,
    /// Set by the `wait=MS` action: no further action before this instant.
    pub wait_until: Option<std::time::Instant>,
    pub shot_requested: bool,
    pub done: Arc<AtomicBool>,
    /// Synthetic input, one batch per frame (`click=X:Y`, `rclick=X:Y`,
    /// `ctrlw`), fed through `eframe::App::raw_input_hook`.
    pub input: std::collections::VecDeque<Vec<egui::Event>>,
}

impl DevScript {
    pub fn from_env() -> Option<Self> {
        let path = std::env::var_os("PG_REORDER_DEV_SCREENSHOT")?.into();
        let actions = std::env::var("PG_REORDER_DEV_ACTIONS")
            .unwrap_or_default()
            .split(',')
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .collect();
        Some(Self {
            path,
            actions,
            next_action: 0,
            settle_frames: 0,
            wait_until: None,
            shot_requested: false,
            done: Arc::new(AtomicBool::new(false)),
            input: Default::default(),
        })
    }

    /// Queue a pointer click at `pos` (screenshot pixels): move, press, release on
    /// separate frames, like a real mouse.
    pub fn queue_click(&mut self, pos: egui::Pos2, button: egui::PointerButton) {
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.input.push_back(vec![egui::Event::PointerMoved(pos)]);
        self.input.push_back(vec![press(true)]);
        self.input.push_back(vec![press(false)]);
        self.input.push_back(Vec::new());
    }

    /// Queue a key press with modifiers.
    pub fn queue_key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        let event = |pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        self.input.push_back(vec![event(true)]);
        self.input.push_back(vec![event(false)]);
    }

    /// Parse `X:Y` (screenshot pixels; the action list itself is comma separated).
    pub fn parse_pos(s: &str) -> Option<egui::Pos2> {
        let (x, y) = s.split_once(':')?;
        Some(egui::pos2(x.trim().parse().ok()?, y.trim().parse().ok()?))
    }

    pub fn screenshot_command(&self) -> egui::ViewportCommand {
        let path = self.path.clone();
        let done = self.done.clone();
        egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |image| {
            let [w, h] = image.resolution();
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            ppm.reserve(w * h * 3);
            for p in image.pixels() {
                ppm.extend_from_slice(&[p.r(), p.g(), p.b()]);
            }
            if let Err(e) = std::fs::write(&path, ppm) {
                eprintln!("dev screenshot: {e}");
            }
            done.store(true, Ordering::SeqCst);
        }))
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }
}
