mod app;
mod dearrow;
mod importer;
mod invidious;
mod model;
mod player;
mod storage;
mod ytdlp;
mod ytjs;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui_viewport(),
        ..Default::default()
    };

    eframe::run_native(
        "Veytune",
        options,
        Box::new(|creation_context| Ok(Box::new(app::VeytuneApp::new(creation_context)))),
    )
}

fn egui_viewport() -> eframe::egui::ViewportBuilder {
    eframe::egui::ViewportBuilder::default()
        .with_inner_size([1120.0, 760.0])
        .with_min_inner_size([760.0, 520.0])
        .with_title("Veytune")
}
