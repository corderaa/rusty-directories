mod app;

fn main() -> eframe::Result<()> {
    eframe::run_native(
        "Rusty Directories",
        eframe::NativeOptions::default(),
        Box::new(|_| Ok(Box::new(app::RustyDirectoriesApp::default()))),
    )
}
