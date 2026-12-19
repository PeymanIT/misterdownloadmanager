//! Completed downloads, independent of the active download list.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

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
    confirm_clear: bool,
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
                        for entry in entries {
                            if let Some(old) = next
                                .iter_mut()
                                .find(|old| old.finished_at.is_none() && old.path == entry.path)
                            {
                                *old = entry;
                            } else {
                                next.push(entry);
                            }
                        }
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
            confirm_clear: false,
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
        egui::Window::new(t("Downloads Archive"))
            .open(&mut self.open)
            .default_width(850.0)
            .show(ctx, |ui| {
                if let Some(error) = &error {
                    ui.label(error);
                }
                if !ready {
                    ui.spinner();
                }
                if self.confirm_clear {
                    ui.label(t("Clear the download archive?"));
                    if ui.button(t("Clear archive")).clicked() {
                        if let Some(changes) = &self.changes {
                            let _ = changes.send(Change::Clear);
                        }
                        self.confirm_clear = false;
                    }
                    if ui.button(t("Cancel")).clicked() {
                        self.confirm_clear = false;
                    }
                } else if ui
                    .add_enabled(
                        ready && !rows.is_empty(),
                        egui::Button::new(t("Clear archive")),
                    )
                    .clicked()
                {
                    self.confirm_clear = true;
                }
                egui::ScrollArea::both().show(ui, |ui| {
                    egui::Grid::new("download-archive-rows")
                        .striped(true)
                        .show(ui, |ui| {
                            for heading in ["File Name", "Size", "Save To", "Finished Time"] {
                                ui.strong(t(heading));
                            }
                            ui.end_row();
                            for entry in rows.iter() {
                                ui.label(&entry.name);
                                ui.label(crate::model::size(entry.size));
                                ui.label(entry.path.display().to_string());
                                let time = entry.finished_at.as_deref().map_or_else(
                                    || t("Unknown").to_owned(),
                                    crate::model::date_text,
                                );
                                ui.label(time);
                                ui.end_row();
                            }
                        });
                });
            });
        if !self.open {
            self.confirm_clear = false;
        }
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        self.changes.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
