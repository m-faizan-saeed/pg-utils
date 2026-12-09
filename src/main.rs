// Hide the console window on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::time::Duration;

use pg_column_reorder::ui::{ReorderApp, StartupOptions, USAGE};

fn main() -> eframe::Result<()> {
    let startup = match StartupOptions::parse(std::env::args().skip(1), |k| std::env::var(k).ok()) {
        Ok(o) => o,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("error: {e}\n");
            }
            eprintln!("{USAGE}");
            std::process::exit(if e.is_empty() { 0 } else { 2 });
        }
    };

    // The Tokio runtime lives for the whole program. The UI thread stays
    // owned by eframe; all database I/O runs on the runtime's workers.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("pg-reorder-io")
        .enable_all()
        .build()
        .expect("failed to start the Tokio runtime");
    let handle = runtime.handle().clone();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PG Column Reorder")
            .with_inner_size([1500.0, 900.0])
            .with_min_inner_size([1000.0, 600.0])
            .with_app_id("pg-column-reorder"),
        ..Default::default()
    };

    let result = eframe::run_native(
        "pg-column-reorder",
        options,
        Box::new(move |cc| Ok(Box::new(ReorderApp::new(cc, handle, startup)))),
    );

    // Don't wait on an in-flight query when the window is closed.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}
