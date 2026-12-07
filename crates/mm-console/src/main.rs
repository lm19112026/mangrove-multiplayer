//! `mm-console [--listen 127.0.0.1:30199]`: the MM log window.

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "mm-console",
    about = "Log window for MM client, server and bots"
)]
struct Args {
    /// Address to listen on for log sources.
    #[arg(long, default_value = mm_log::DEFAULT_ADDR)]
    listen: String,
}

fn main() -> eframe::Result {
    let args = Args::parse();
    let opts = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 700.0])
            .with_title("MM console"),
        ..Default::default()
    };
    eframe::run_native(
        "MM console",
        opts,
        Box::new(move |cc| Ok(Box::new(mm_console::app::App::new(cc, &args.listen)))),
    )
}
