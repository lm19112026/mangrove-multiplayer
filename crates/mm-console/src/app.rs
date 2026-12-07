//! The egui front end. All logic worth testing lives in [`crate::model`].

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, channel};

use eframe::egui::{self, Color32, RichText};
use mm_log::Level;

use crate::model::{Filter, Store, format_entry, format_time};
use crate::net::{Event, listen};

pub struct App {
    store: Store,
    rx: Receiver<Event>,
    filter: Filter,
    paused: bool,
    auto_scroll: bool,
    selected: HashSet<u64>,
    last_clicked: Option<usize>,
    save_path: String,
    status: String,
}

fn level_color(l: Level) -> Color32 {
    match l {
        Level::Trace => Color32::GRAY,
        Level::Debug => Color32::LIGHT_BLUE,
        Level::Info => Color32::LIGHT_GRAY,
        Level::Warn => Color32::YELLOW,
        Level::Error => Color32::LIGHT_RED,
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, addr: &str) -> Self {
        let (tx, rx) = channel();
        let ctx = cc.egui_ctx.clone();
        let status = match listen(addr, tx, move || ctx.request_repaint()) {
            Ok(a) => format!("listening on {a}"),
            Err(e) => format!("cannot listen on {addr}: {e}"),
        };
        Self {
            store: Store::default(),
            rx,
            filter: Filter::default(),
            paused: false,
            auto_scroll: true,
            selected: HashSet::new(),
            last_clicked: None,
            save_path: "mm-console.tsv".into(),
            status,
        }
    }

    /// Drain the channel. While paused the channel keeps buffering (nothing
    /// is lost) and the view is frozen.
    fn pump(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Frame { source, frame } => self.store.apply(&source, frame),
                Event::Disconnected { source } => self.store.disconnected(&source),
                Event::BadVersion { source, v } => {
                    self.status = format!("source {source} speaks wire v{v}; ignored");
                }
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_label("level")
                .selected_text(self.filter.min_level.as_str())
                .show_ui(ui, |ui| {
                    for l in [
                        Level::Trace,
                        Level::Debug,
                        Level::Info,
                        Level::Warn,
                        Level::Error,
                    ] {
                        ui.selectable_value(&mut self.filter.min_level, l, l.as_str());
                    }
                });
            ui.label("search");
            ui.text_edit_singleline(&mut self.filter.text);
            ui.checkbox(&mut self.paused, "pause");
            ui.checkbox(&mut self.auto_scroll, "auto-scroll");
            if ui.button("clear").clicked() {
                self.store.clear();
                self.selected.clear();
                self.last_clicked = None;
            }
            if ui.button("copy selection").clicked() {
                let text: Vec<String> = self
                    .store
                    .visible(&self.filter)
                    .filter(|e| self.selected.contains(&e.id))
                    .map(format_entry)
                    .collect();
                ui.ctx().copy_text(text.join("\n"));
                self.status = format!("copied {} lines", text.len());
            }
            if ui.button("select all").clicked() {
                self.selected = self.store.visible(&self.filter).map(|e| e.id).collect();
            }
            ui.text_edit_singleline(&mut self.save_path);
            if ui.button("save").clicked() {
                self.status = match std::fs::write(&self.save_path, self.store.export(&self.filter))
                {
                    Ok(()) => format!("saved {}", self.save_path),
                    Err(e) => format!("save failed: {e}"),
                };
            }
        });
    }

    fn sources(&mut self, ui: &mut egui::Ui) {
        ui.heading("Sources");
        let names: Vec<(String, bool)> = self
            .store
            .sources
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (name, connected) in names {
            let mut shown = !self.filter.hidden_sources.contains(&name);
            ui.horizontal(|ui| {
                let dot = if connected {
                    Color32::GREEN
                } else {
                    Color32::DARK_GRAY
                };
                ui.label(RichText::new("o").color(dot));
                if ui.checkbox(&mut shown, &name).changed() {
                    if shown {
                        self.filter.hidden_sources.remove(&name);
                    } else {
                        self.filter.hidden_sources.insert(name.clone());
                    }
                }
            });
            if let Some(s) = self.store.stats.get(&name) {
                ui.label(
                    RichText::new(format!(
                        "rtt {:.0} ms  jitter {:.1}\nloss {:.1}%  offset {:+.1} ms\nplayers {}  snaps {}",
                        s.rtt_ms,
                        s.jitter_ms,
                        s.loss * 100.0,
                        s.clock_offset_ms,
                        s.players,
                        s.snaps
                    ))
                    .small()
                    .monospace(),
                );
            }
            ui.separator();
        }
    }

    fn table(&mut self, ui: &mut egui::Ui) {
        let rows: Vec<&crate::model::Entry> = self.store.visible(&self.filter).collect();
        let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
        let mut clicked: Option<(usize, egui::Modifiers)> = None;
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .stick_to_bottom(self.auto_scroll && !self.paused)
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for i in range {
                    let e = rows[i];
                    let sel = self.selected.contains(&e.id);
                    let text = format!(
                        "{}  {:<10} {:<5} {:<14} {}",
                        format_time(e.t),
                        e.source,
                        e.level.as_str(),
                        e.target,
                        e.msg.replace('\n', " | ")
                    );
                    let r = ui.selectable_label(
                        sel,
                        RichText::new(text).monospace().color(level_color(e.level)),
                    );
                    if r.clicked() {
                        clicked = Some((i, ui.input(|inp| inp.modifiers)));
                    }
                }
            });
        if let Some((i, mods)) = clicked {
            let ids: Vec<u64> = rows.iter().map(|e| e.id).collect();
            if mods.shift
                && let Some(prev) = self.last_clicked
            {
                let (a, b) = (prev.min(i), prev.max(i));
                for id in &ids[a..=b.min(ids.len() - 1)] {
                    self.selected.insert(*id);
                }
            } else if mods.command || mods.ctrl {
                if !self.selected.remove(&ids[i]) {
                    self.selected.insert(ids[i]);
                }
            } else {
                self.selected.clear();
                self.selected.insert(ids[i]);
            }
            self.last_clicked = Some(i);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.paused {
            self.pump();
        }
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.label(format!(
                "{} | {} lines | {} shown | {} selected",
                self.status,
                self.store.entries.len(),
                self.store.visible(&self.filter).count(),
                self.selected.len()
            ));
        });
        egui::Panel::right("sources").show(ui, |ui| self.sources(ui));
        egui::CentralPanel::default().show(ui, |ui| self.table(ui));
        // Keep polling the channel at a low rate even without UI events.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(200));
    }
}
