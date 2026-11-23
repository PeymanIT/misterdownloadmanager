//! Completed downloads, independent of the active download list.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use egui_extras::{Column, TableBuilder};
use serde::{Deserialize, Serialize};

use crate::dialogs::{self, Outcome};
use crate::i18n::t;
use crate::model::Item;

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    name: String,
    size: u64,
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
}

impl From<&Item> for Entry {
    fn from(item: &Item) -> Self {
        Self {
            name: item.file_name.clone(),
            size: item.size.unwrap_or(item.downloaded),
            path: item.dest.clone(),
            finished_at: None,
        }
    }
}

enum Change {
    Record(Vec<Entry>),
    Clear,
}

#[derive(Default)]
struct Snapshot {
    rows: Arc<Vec<Entry>>,
    error: Option<String>,
    ready: bool,
}

pub struct Archive {
    changes: Option<mpsc::Sender<Change>>,
    state: Arc<Mutex<Snapshot>>,
    worker: Option<JoinHandle<()>>,
    pub open: bool,
    confirm_clear: Option<dialogs::Confirm>,
}

impl Archive {
    pub fn new(items: &[Item], ctx: &egui::Context) -> Self {
        let seed = items
            .iter()
            .filter(|item| item.status == crate::model::Status::Complete)
            .map(Entry::from)
            .collect();
        Self::start(
            mdm_ipc::data_dir().map(|dir| dir.join("downloads-archive.json")),
            seed,
            ctx.clone(),
        )
    }

    fn start(path: Option<PathBuf>, seed: Vec<Entry>, ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let shared = state.clone();
        let worker = std::thread::spawn(move || {
            let save = |rows: &[Entry]| -> std::io::Result<()> {
                let Some(path) = &path else { return Ok(()) };
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let bytes = serde_json::to_vec(rows).map_err(std::io::Error::other)?;
                craft_atomic::atomic_write(path, &bytes)
            };
            let loaded = match path.as_ref().map(std::fs::read).transpose() {
                Ok(Some(bytes)) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
                Ok(None) => Ok(seed),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    save(&seed).map(|()| seed)
                }
                Err(error) => Err(error),
            };
            let mut rows = match loaded {
                Ok(rows) => rows,
                Err(error) => {
                    let mut snapshot = shared.lock().unwrap();
                    snapshot.error = Some(error.to_string());
                    snapshot.ready = true;
                    drop(snapshot);
                    ctx.request_repaint();
                    return;
                }
            };
            let publish = |rows: &[Entry], error: Option<String>| {
                *shared.lock().unwrap() = Snapshot {
                    rows: Arc::new(rows.to_vec()),
                    error,
                    ready: true,
                };
                ctx.request_repaint();
            };
            publish(&rows, None);
            while let Ok(change) = rx.recv() {
                let mut next = match change {
                    Change::Clear => Vec::new(),
                    Change::Record(entries) => {
                        let mut next = rows.clone();
                        next.extend(entries);
                        next
                    }
                };
                match save(&next) {
                    Ok(()) => {
                        std::mem::swap(&mut rows, &mut next);
                        publish(&rows, None);
                    }
                    Err(error) => publish(&rows, Some(error.to_string())),
                }
            }
        });
        Self {
            changes: Some(tx),
            state,
            worker: Some(worker),
            open: false,
            confirm_clear: None,
        }
    }

    pub fn record<'a>(&self, items: impl Iterator<Item = &'a Item>) {
        let mut finished_at = None;
        let entries: Vec<_> = items
            .map(|item| Entry {
                finished_at: Some(
                    finished_at
                        .get_or_insert_with(crate::model::now_stamp)
                        .clone(),
                ),
                ..Entry::from(item)
            })
            .collect();
        if !entries.is_empty()
            && let Some(changes) = &self.changes
        {
            let _ = changes.send(Change::Record(entries));
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let (rows, error, ready) = {
            let state = self.state.lock().unwrap();
            (state.rows.clone(), state.error.clone(), state.ready)
        };
        let size = egui::vec2(970.0, 440.0);
        let out = dialogs::window(
            ctx,
            "downloads-archive",
            "Downloads Archive",
            [size.x, size.y],
            false,
            crate::winui::BG(),
            |ui, origin| {
                let area = egui::Rect::from_min_size(origin, size).shrink(14.0);
                let mut body = ui.new_child(egui::UiBuilder::new().max_rect(area));
                if let Some(error) = &error {
                    body.colored_label(
                        crate::winui::ERROR(),
                        crate::i18n::fmt(
                            t("Could not save or read the downloads archive: {error}"),
                            &[("error", error)],
                        ),
                    );
                }
                body.horizontal(|ui| {
                    ui.label(crate::i18n::tn(rows.len() as u64, "{n} download", "{n} downloads"));
                    if ui.add_enabled(ready && !rows.is_empty(), egui::Button::new(t("Clear archive..."))).clicked() {
                        self.confirm_clear = Some(dialogs::Confirm::new(
                            "Clear downloads archive",
                            t("Clear all downloads from the archive? Your downloaded files will stay on disk.").to_owned(),
                        ));
                    }
                });
                TableBuilder::new(&mut body)
                    .striped(true)
                    .resizable(true)
                    .min_scrolled_height(310.0)
                    .max_scroll_height(310.0)
                    .auto_shrink([false, false])
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(Column::initial(270.0).at_least(90.0).clip(true))
                    .column(Column::initial(95.0).at_least(60.0).clip(true))
                    .column(Column::initial(170.0).at_least(110.0).clip(true))
                    .column(Column::remainder().at_least(140.0).clip(true))
                    .header(25.0, |mut header| {
                        for label in ["File Name", "Size", "Finished Time", "Save to"] {
                            header.col(|ui| {
                                ui.strong(t(label));
                            });
                        }
                    })
                    .body(|mut table| {
                        if rows.is_empty() {
                            table.row(26.0, |mut row| {
                                row.col(|ui| {
                                    ui.label(if ready {
                                        t("The downloads archive is empty.")
                                    } else {
                                        t("Loading...")
                                    });
                                });
                            });
                        }
                        table.rows(24.0, rows.len(), |mut row| {
                            let entry = &rows[rows.len() - 1 - row.index()];
                            row.col(|ui| {
                                clipped(ui, &entry.name);
                            });
                            row.col(|ui| {
                                ui.label(crate::model::size(entry.size));
                            });
                            row.col(|ui| {
                                let time = entry.finished_at.as_deref().map_or_else(
                                    || t("Unknown").to_owned(),
                                    crate::model::date_text,
                                );
                                clipped(ui, &time);
                            });
                            row.col(|ui| {
                                clipped(ui, &entry.path.to_string_lossy());
                            });
                        });
                    });
                body.add_space(8.0);
                let close = body
                    .with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.button(t("Close")).clicked()
                    })
                    .inner;
                if close || crate::winui::escape_pressed(&body) {
                    Outcome::Closed
                } else {
                    Outcome::<()>::Open
                }
            },
        );
        if matches!(out, Outcome::Closed) {
            self.open = false;
            self.confirm_clear = None;
        }
        if let Some(confirm) = &mut self.confirm_clear {
            match confirm.show(ctx) {
                Outcome::Open => {}
                Outcome::Closed => self.confirm_clear = None,
                Outcome::Done(()) => {
                    self.confirm_clear = None;
                    if let Some(changes) = &self.changes {
                        let _ = changes.send(Change::Clear);
                    }
                }
            }
        }
    }
}

fn clipped(ui: &mut egui::Ui, value: &str) {
    ui.add(egui::Label::new(value).truncate())
        .on_hover_text(value);
}

impl Drop for Archive {
    fn drop(&mut self) {
        self.changes.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_archive_rows_load_without_a_finished_time() {
        let row: Entry =
            serde_json::from_str(r#"{"name":"old.zip","size":123,"path":"old.zip"}"#).unwrap();
        assert_eq!(row.finished_at, None);
    }

    #[test]
    fn clearing_the_archive_keeps_files_and_does_not_restore_old_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.json");
        let download = dir.path().join("download.zip");
        std::fs::write(&download, b"data").unwrap();
        let item = Item::new(
            1,
            "https://example.test/download.zip".parse().unwrap(),
            download.clone(),
            crate::model::Category::Compressed,
        );
        let ctx = egui::Context::default();
        let archive = Archive::start(Some(path.clone()), Vec::new(), ctx.clone());
        archive.record(std::iter::once(&item));
        drop(archive);
        let saved: Vec<Entry> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved[0].path, download);
        assert!(
            saved[0]
                .finished_at
                .as_deref()
                .and_then(crate::model::stamp_time)
                .is_some()
        );
        let archive = Archive::start(Some(path.clone()), Vec::new(), ctx.clone());
        archive
            .changes
            .as_ref()
            .unwrap()
            .send(Change::Clear)
            .unwrap();
        drop(archive);
        drop(Archive::start(
            Some(path.clone()),
            vec![Entry::from(&item)],
            ctx,
        ));
        let saved: Vec<Entry> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(saved.is_empty());
        assert_eq!(std::fs::read(download).unwrap(), b"data");
    }
}
