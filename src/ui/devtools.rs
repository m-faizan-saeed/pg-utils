//! Development-only UI automation (compiled into debug builds only).
//!
//! `PG_REORDER_DEV_SCREENSHOT=/path/out.ppm` takes a screenshot of the app's
//! own framebuffer once the UI is idle and then closes the window.
//! `PG_REORDER_DEV_ACTIONS=optimize,dryrun` runs those UI actions first.
//! Used to check rendering of real data without driving the desktop.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub enum Action {
    Optimize,
    Reverse,
    DryRun,
    Confirm,
    AskDelete,
    Light,
    Dark,
}

pub struct DevScript {
    pub path: PathBuf,
    pub actions: Vec<Action>,
    pub next_action: usize,
    pub settle_frames: u32,
    pub shot_requested: bool,
    pub done: Arc<AtomicBool>,
}

impl DevScript {
    pub fn from_env() -> Option<Self> {
        let path = std::env::var_os("PG_REORDER_DEV_SCREENSHOT")?.into();
        let actions = std::env::var("PG_REORDER_DEV_ACTIONS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|a| match a.trim() {
                "optimize" => Some(Action::Optimize),
                "reverse" => Some(Action::Reverse),
                "dryrun" => Some(Action::DryRun),
                "confirm" => Some(Action::Confirm),
                "askdelete" => Some(Action::AskDelete),
                "light" => Some(Action::Light),
                "dark" => Some(Action::Dark),
                _ => None,
            })
            .collect();
        Some(Self {
            path,
            actions,
            next_action: 0,
            settle_frames: 0,
            shot_requested: false,
            done: Arc::new(AtomicBool::new(false)),
        })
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
