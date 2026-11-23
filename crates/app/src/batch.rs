//! Batch downloads from an address pattern or a list of copied URLs.

use std::path::{Path, PathBuf};

use egui::{Pos2, Ui, vec2};
use egui_extras::{Column, TableBuilder};

use crate::dialogs::{Outcome, window};
use crate::i18n::{t, tn};
use crate::model::{self, Category};
use crate::settings::Settings;
use crate::winui::{self, ButtonKind, LIGHT_BG, LIGHT_TEXT, r, text};

pub struct Batch {
    address: String,
    letters: bool,
    from: String,
    to: String,
    size: String,
    auth: bool,
    login: String,
    password: String,
    focused: bool,
    /// The pattern's addresses (or why none), and the inputs they were made from.
    cached: Option<(PatternKey, Result<Vec<url::Url>, &'static str>)>,
}

/// What a pattern's addresses are made from: address, letters, from, to, size.
type PatternKey = (String, bool, String, String, String);

/// What OK adds: the addresses, and the login if one was given.
pub struct Added {
    pub files: Vec<(url::Url, Option<u64>)>,
    pub login: Option<(String, String)>,
    pub location: SaveLocation,
}

#[derive(Clone, Default)]
pub enum SaveLocation {
    #[default]
    ByFileType,
    Category(Category),
    Folder(PathBuf),
}

impl SaveLocation {
    pub fn resolve(
        &self,
        name: &str,
        source: &url::Url,
        settings: &Settings,
        downloads: &Path,
    ) -> (Category, PathBuf) {
        let category = match *self {
            Self::Category(category) => category,
            _ => Category::of_source(name, Some(source)),
        };
        let folder = match self {
            Self::Folder(folder) => folder.clone(),
            _ => settings.category_dir(category, downloads),
        };
        (category, folder)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SaveMode {
    ByFileType,
    Category,
    Folder,
}

/// Parse each copied address separately. Some sources copy Markdown escapes along with the URLs.
pub fn clipboard_urls(text: &str) -> Vec<url::Url> {
    let mut seen = std::collections::HashSet::new();
    text.split_whitespace()
        .map(|word| {
            word.trim_end_matches('\\')
                .replace("\\:", ":")
                .replace("\\_", "_")
        })
        .filter_map(|word| url::Url::parse(&word).ok())
        .filter(mdm_engine::supported)
        .filter(|url| seen.insert(url.clone()))
        .collect()
}

enum SizeCheck {
    Pending,
    Checking(tokio::sync::oneshot::Receiver<Option<u64>>),
    Done(Option<u64>),
}

struct ClipboardRow {
    url: url::Url,
    name: String,
    selected: bool,
    size: SizeCheck,
}

pub struct ClipboardBatch {
    rows: Vec<ClipboardRow>,
    save_mode: SaveMode,
    category: Category,
    folder: Option<PathBuf>,
    hide_html: bool,
}

impl ClipboardBatch {
    pub fn new(urls: Vec<url::Url>) -> Self {
        let mut batch = Self {
            rows: Vec::new(),
            save_mode: SaveMode::ByFileType,
            category: Category::General,
            folder: None,
            hide_html: false,
        };
        batch.extend(urls);
        batch
    }

    pub fn extend(&mut self, urls: Vec<url::Url>) {
        let mut seen: std::collections::HashSet<_> =
            self.rows.iter().map(|row| row.url.clone()).collect();
        self.rows.extend(
            urls.into_iter()
                .filter(|url| seen.insert(url.clone()))
                .map(|url| ClipboardRow {
                    name: mdm_engine::naming::file_name(None, &url),
                    url,
                    selected: true,
                    size: SizeCheck::Pending,
                }),
        );
    }

    pub fn check_sizes(
        &mut self,
        mut probe: impl FnMut(url::Url) -> tokio::sync::oneshot::Receiver<Option<u64>>,
    ) {
        use tokio::sync::oneshot::error::TryRecvError;

        let mut checking = 0usize;
        for row in &mut self.rows {
            if let SizeCheck::Checking(rx) = &mut row.size {
                match rx.try_recv() {
                    Ok(size) => row.size = SizeCheck::Done(size),
                    Err(TryRecvError::Closed) => row.size = SizeCheck::Done(None),
                    Err(TryRecvError::Empty) => checking += 1,
                }
            }
        }
        for row in self
            .rows
            .iter_mut()
            .filter(|row| matches!(row.size, SizeCheck::Pending))
            .take(4usize.saturating_sub(checking))
        {
            row.size = SizeCheck::Checking(probe(row.url.clone()));
        }
    }

    fn location(&self, downloads: &Path) -> SaveLocation {
        match self.save_mode {
            SaveMode::ByFileType => SaveLocation::ByFileType,
            SaveMode::Category => SaveLocation::Category(self.category),
            SaveMode::Folder => {
                SaveLocation::Folder(self.folder.as_deref().unwrap_or(downloads).to_owned())
            }
        }
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        settings: &Settings,
        downloads: &Path,
    ) -> Outcome<Added> {
        let client = vec2(960.0, 542.0);
        window(
            ctx,
            "clipboard-batch",
            "Batch download from clipboard",
            [client.x, client.y],
            false,
            winui::BG(),
            |ui, origin| {
                let area = egui::Rect::from_min_size(origin, client).shrink(16.0);
                let mut body = ui.new_child(egui::UiBuilder::new().max_rect(area));
                if let Some(text) = body.input(|i| {
                    i.events.iter().find_map(|event| match event {
                        egui::Event::Paste(text) => Some(text.clone()),
                        _ => None,
                    })
                }) {
                    self.extend(clipboard_urls(&text));
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                }

                body.horizontal(|ui| {
                    let visible = |row: &ClipboardRow| {
                        !self.hide_html || !crate::grabber::web_page(&row.name)
                    };
                    let selected = self
                        .rows
                        .iter()
                        .filter(|row| visible(row) && row.selected)
                        .count() as u64;
                    ui.strong(tn(selected, "{n} selected", "{n} selected"));
                    ui.separator();
                    if ui.button(t("Select all")).clicked() {
                        for row in self.rows.iter_mut().filter(|row| visible(row)) {
                            row.selected = true;
                        }
                    }
                    if ui.button(t("Deselect all")).clicked() {
                        for row in self.rows.iter_mut().filter(|row| visible(row)) {
                            row.selected = false;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.checkbox(&mut self.hide_html, t("Hide HTML files"));
                    });
                });

                let location = self.location(downloads);
                self.file_table(&mut body, &location, settings, downloads);
                body.add_space(8.0);
                self.save_controls(&mut body, settings, downloads);
                body.add_space(8.0);
                body.separator();

                let mut outcome = if winui::escape_pressed(&body) {
                    Outcome::Closed
                } else {
                    Outcome::Open
                };
                body.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(t("Cancel")).clicked() {
                        outcome = Outcome::Closed;
                    }
                    let selected = self.rows.iter().filter(|row| {
                        row.selected && (!self.hide_html || !crate::grabber::web_page(&row.name))
                    });
                    if ui
                        .add_enabled(
                            selected.clone().next().is_some(),
                            egui::Button::new(t("Add to queue")),
                        )
                        .clicked()
                    {
                        outcome = Outcome::Done(Added {
                            files: selected
                                .map(|row| {
                                    let size = match row.size {
                                        SizeCheck::Done(size) => size,
                                        _ => None,
                                    };
                                    (row.url.clone(), size)
                                })
                                .collect(),
                            login: None,
                            location: self.location(downloads),
                        });
                    }
                });
                outcome
            },
        )
    }

    fn file_table(
        &mut self,
        ui: &mut Ui,
        location: &SaveLocation,
        settings: &Settings,
        downloads: &Path,
    ) {
        let has_files = !self.rows.is_empty();
        let mut rows: Vec<_> = self
            .rows
            .iter_mut()
            .filter(|row| !self.hide_html || !crate::grabber::web_page(&row.name))
            .collect();
        let empty = if self.hide_html && has_files {
            t("No files match the filter")
        } else {
            t("Copy download links and paste them here.")
        };
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .min_scrolled_height(286.0)
            .max_scroll_height(286.0)
            .auto_shrink([false, false])
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::exact(38.0).resizable(false))
            .column(Column::initial(260.0).at_least(100.0).clip(true))
            .column(Column::initial(70.0).at_least(55.0).clip(true))
            .column(Column::initial(94.0).at_least(70.0).clip(true))
            .column(Column::initial(200.0).at_least(90.0).clip(true))
            .column(Column::remainder().at_least(140.0).clip(true))
            .header(24.0, |mut header| {
                for title in [
                    "#",
                    t("File Name"),
                    t("File Type"),
                    t("Size"),
                    t("Download from"),
                    t("Save to"),
                ] {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|mut body| {
                if rows.is_empty() {
                    body.row(28.0, |mut row| {
                        row.col(|_| {});
                        row.col(|ui| {
                            ui.label(empty);
                        });
                    });
                    return;
                }
                body.rows(26.0, rows.len(), |mut line| {
                    let index = line.index();
                    let row = &mut *rows[index];
                    line.col(|ui| {
                        ui.label((index + 1).to_string());
                    });
                    line.col(|ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                        ui.checkbox(&mut row.selected, row.name.as_str())
                            .on_hover_text(&row.name);
                    });
                    line.col(|ui| {
                        let ext = Path::new(&row.name)
                            .extension()
                            .and_then(|ext| ext.to_str());
                        ui.label(
                            ext.map(str::to_ascii_uppercase)
                                .unwrap_or_else(|| "—".to_owned()),
                        );
                    });
                    line.col(|ui| {
                        let size = match row.size {
                            SizeCheck::Done(Some(bytes)) => model::size(bytes),
                            SizeCheck::Done(None) => t("Unknown").to_owned(),
                            _ => t("Checking...").to_owned(),
                        };
                        ui.label(size);
                    });
                    line.col(|ui| {
                        ui.add(egui::Label::new(row.url.as_str()).truncate())
                            .on_hover_text(row.url.as_str());
                    });
                    line.col(|ui| {
                        let (_, folder) =
                            location.resolve(&row.name, &row.url, settings, downloads);
                        let dest = folder.join(&row.name);
                        let path = dest.to_string_lossy();
                        ui.add(egui::Label::new(path.as_ref()).truncate())
                            .on_hover_text(path.as_ref());
                    });
                });
            });
    }

    fn save_controls(&mut self, ui: &mut Ui, settings: &Settings, downloads: &Path) {
        const PICK_FOLDER: &str = "clipboard-batch-folder";
        if let Some(folder) = winui::picked(ui.ctx(), PICK_FOLDER) {
            self.folder = Some(folder);
            self.save_mode = SaveMode::Folder;
            ui.ctx().request_repaint();
        }
        let frame = egui::Frame::group(ui.style());
        let width = ui.available_width() - frame.total_margin().sum().x;
        frame.show(ui, |ui| {
            ui.set_min_width(width.max(0.0));
            ui.strong(t("Save to"));
            ui.horizontal_wrapped(|ui| {
                ui.radio_value(
                    &mut self.save_mode,
                    SaveMode::ByFileType,
                    t("Automatic category"),
                );
                ui.radio_value(&mut self.save_mode, SaveMode::Category, t("One category"));
                ui.radio_value(&mut self.save_mode, SaveMode::Folder, t("One folder"));
            });
            match self.save_mode {
                SaveMode::ByFileType => {
                    ui.label(t("Each file's category folder"));
                }
                SaveMode::Category => {
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("clipboard-batch-category")
                            .selected_text(self.category.shown())
                            .show_ui(ui, |ui| {
                                for category in Category::all() {
                                    ui.selectable_value(
                                        &mut self.category,
                                        category,
                                        category.shown(),
                                    );
                                }
                            });
                        let folder = settings.category_dir(self.category, downloads);
                        let path = folder.to_string_lossy();
                        ui.add(egui::Label::new(path.as_ref()).truncate())
                            .on_hover_text(path.as_ref());
                    });
                }
                SaveMode::Folder => {
                    ui.horizontal(|ui| {
                        let folder = self.folder.as_deref().unwrap_or(downloads);
                        if ui.button(t("Browse...")).clicked() {
                            let folder = folder.to_owned();
                            winui::start_pick(ui.ctx(), PICK_FOLDER, move || {
                                rfd::FileDialog::new().set_directory(folder).pick_folder()
                            });
                        }
                        let path = folder.to_string_lossy();
                        ui.add(egui::Label::new(path.as_ref()).truncate())
                            .on_hover_text(path.as_ref());
                    });
                }
            }
        });
    }
}

impl Batch {
    pub fn new() -> Self {
        Batch {
            address: String::new(),
            letters: false,
            from: "0".into(),
            to: "10".into(),
            size: "1".into(),
            auth: false,
            login: String::new(),
            password: String::new(),
            focused: false,
            cached: None,
        }
    }

    /// The addresses the pattern stands for (empty while it isn't valid).
    #[cfg(test)]
    fn expand(&self) -> Vec<url::Url> {
        self.pattern().unwrap_or_default()
    }

    /// The addresses the pattern stands for, or why there are none (English, marked).
    fn pattern(&self) -> Result<Vec<url::Url>, &'static str> {
        let Some((head, tail)) = self.address.trim().split_once('*') else {
            // i18n: why Batch download's OK is greyed
            return Err(crate::i18n::mark(
                "Put a * in the address where the numbers or letters go",
            ));
        };
        if tail.contains('*') {
            // i18n: why Batch download's OK is greyed
            return Err(crate::i18n::mark("Use one * only"));
        }
        let width: usize = self.size.parse().unwrap_or(1).clamp(1, 10);
        let parts: Vec<String> = if self.letters {
            let (Some(a), Some(b)) = (self.from.chars().next(), self.to.chars().next()) else {
                // i18n: why Batch download's OK is greyed
                return Err(crate::i18n::mark("Type a letter in From and in To"));
            };
            if !a.is_ascii_alphabetic() || !b.is_ascii_alphabetic() {
                return Err(crate::i18n::mark("Type a letter in From and in To"));
            }
            // In From's case (Z to a would run through [\]^_` between the cases).
            let b = if a.is_ascii_uppercase() {
                b.to_ascii_uppercase()
            } else {
                b.to_ascii_lowercase()
            };
            if a > b {
                // i18n: why Batch download's OK is greyed
                return Err(crate::i18n::mark("From must come before To"));
            }
            // One letter per file; the wildcard size applies to numbers.
            (a..=b).map(|c| c.to_string()).collect()
        } else {
            let (Ok(a), Ok(b)) = (self.from.parse::<u64>(), self.to.parse::<u64>()) else {
                // i18n: why Batch download's OK is greyed
                return Err(crate::i18n::mark("Type a number in From and in To"));
            };
            if a > b {
                return Err(crate::i18n::mark("From must come before To"));
            }
            if b - a > 100_000 {
                // i18n: why Batch download's OK is greyed
                return Err(crate::i18n::mark(
                    "That is more than 100,000 files: make the range smaller",
                ));
            }
            (a..=b).map(|n| format!("{n:0width$}")).collect()
        };
        let urls: Vec<url::Url> = parts
            .iter()
            .filter_map(|p| crate::model::parse_address(&format!("{head}{p}{tail}")).ok())
            .filter(mdm_engine::supported)
            .collect();
        if urls.is_empty() {
            // i18n: why Batch download's OK is greyed
            return Err(crate::i18n::mark(
                "The address must start with http://, https:// or ftp://",
            ));
        }
        Ok(urls)
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome<Added> {
        // Worked out again only when the pattern changes (up to 100,000 addresses).
        let key = (
            self.address.clone(),
            self.letters,
            self.from.clone(),
            self.to.clone(),
            self.size.clone(),
        );
        if self.cached.as_ref().is_none_or(|(k, _)| *k != key) {
            let made = self.pattern();
            self.cached = Some((key, made));
        }
        // Lent to the body (not copied each frame), put back after.
        let cached = self.cached.take();
        let (urls, why): (&[url::Url], Option<&'static str>) = match cached.as_ref().map(|(_, r)| r)
        {
            Some(Ok(u)) => (u, None),
            Some(Err(e)) => (&[], Some(*e)),
            None => (&[], None),
        };
        let outcome = window(
            ctx,
            "batch",
            "Batch download",
            [474.0, 387.0],
            false,
            LIGHT_BG(),
            |ui, o| self.body(ui, o, urls, why),
        );
        let out = match outcome {
            Outcome::Done(()) => Outcome::Done(Added {
                files: urls.iter().cloned().map(|url| (url, None)).collect(),
                location: SaveLocation::ByFileType,
                login: self
                    .auth
                    .then(|| (self.login.clone(), self.password.clone())),
            }),
            Outcome::Closed => Outcome::Closed,
            Outcome::Open => Outcome::Open,
        };
        self.cached = cached;
        out
    }

    /// `why`: why the pattern makes no addresses (OK's tooltip).
    fn body(
        &mut self,
        ui: &mut Ui,
        o: Pos2,
        urls: &[url::Url],
        why: Option<&'static str>,
    ) -> Outcome<()> {
        let p = ui.painter().clone();
        let lines = winui::paragraph(
            &p,
            o.x + 11.0,
            o.y + 17.0,
            crate::i18n::t(
                "It's possible to add a group of sequential file names like img001.jpg, img002.jpg, etc.,\nimg100.jpg to MDM download queue. Use the asterisk wildcard for the file name pattern.",
            ),
            LIGHT_TEXT(),
            o.x + 470.0,
            13.0,
        );
        text(
            &p,
            o.x + 11.0,
            o.y + 17.0 + 13.0 * lines as f32,
            &crate::i18n::fmt(
                // i18n: {address} = an example web address with a * in the file name
                crate::i18n::t("For example:  {address}"),
                &[(
                    "address",
                    &crate::i18n::ltr("http://www.example.com/pictures/img*.jpg"),
                )],
            ),
            LIGHT_TEXT(),
        );
        // i18n: noun: the web address (URL) pattern
        text(
            &p,
            o.x + 11.0,
            o.y + 86.0,
            crate::i18n::t("Address"),
            LIGHT_TEXT(),
        );
        let edit = winui::edit_light(
            ui,
            r(o, 59.0, 72.0, 405.0, 21.0),
            &mut self.address,
            true,
            false,
        );
        if !self.focused {
            edit.request_focus();
            self.focused = true;
        }

        // Replace asterisk to: Numbers / Letters, From, To, Wildcard size.
        // i18n: group box title: what the * in the address is replaced with (numbers or letters)
        let caption = crate::i18n::t("Replace asterisk to");
        let cw = winui::text_width(&p, caption);
        winui::group_box(
            &p,
            r(o, 11.0, 110.0, 453.0, 82.0),
            Some((o.x + 18.0, o.x + 22.0 + cw)),
        );
        text(&p, o.x + 20.0, o.y + 114.0, caption, LIGHT_TEXT());
        // i18n: the * in the address runs through numbers
        let numbers = winui::radio_light(ui, o + vec2(23.0, 129.0), !self.letters, "Numbers", true);
        // i18n: the * in the address runs through letters
        let letters = winui::radio_light(ui, o + vec2(138.0, 129.0), self.letters, "Letters", true);
        let key = winui::radio_keys(ui, &[numbers.clone(), letters.clone()]);
        if (numbers.clicked() || key == Some(0)) && self.letters {
            self.letters = false;
            self.from = "0".into();
            self.to = "10".into();
        }
        if (letters.clicked() || key == Some(1)) && !self.letters {
            self.letters = true;
            self.from = "a".into();
            self.to = "z".into();
        }
        // i18n: label before the first value of the range (an input box follows)
        text(
            &p,
            o.x + 17.0,
            o.y + 173.0,
            crate::i18n::t("From:"),
            LIGHT_TEXT(),
        );
        self.spin(ui, o, 80.0, 115.0, "from");
        // i18n: label before the last value of the range (an input box follows)
        text(
            &p,
            o.x + 161.0,
            o.y + 173.0,
            crate::i18n::t("To:"),
            LIGHT_TEXT(),
        );
        self.spin(ui, o, 204.0, 239.0, "to");
        // A longer translation starts earlier instead of running into the box (down to just
        // after the To box), cut with "..." past that, whole on hover.
        let size_label = crate::i18n::t("Wildcard size");
        let (rect, cut) = winui::label_into(
            &p,
            o.x + 334.0,
            o.y + 173.0,
            size_label,
            LIGHT_TEXT(),
            o.x + 402.0,
            o.x + 270.0,
        );
        if cut {
            winui::full_on_hover(ui, rect, "batch-size", size_label);
        }
        self.spin(ui, o, 402.0, 429.0, "size");

        // Use authorization (the group's title is the checkbox).
        winui::group_box(
            &p,
            r(o, 11.0, 211.0, 453.0, 40.0),
            Some(winui::caption_gap(
                &p,
                o.x + 20.0,
                o.x + 124.0,
                "Use authorization",
                true,
            )),
        );
        winui::checkbox_light(
            ui,
            o + vec2(20.0, 205.0),
            &mut self.auth,
            "Use authorization",
            true,
        );
        let on = self.auth;
        // i18n: noun: the user name for the server (an input box follows)
        winui::label(&p, o.x + 85.0, o.y + 236.0, crate::i18n::t("Login"), on);
        winui::edit_light(
            ui,
            r(o, 116.0, 221.0, 117.0, 23.0),
            &mut self.login,
            on,
            false,
        );
        winui::label(&p, o.x + 290.0, o.y + 236.0, crate::i18n::t("Password"), on);
        winui::password_light(ui, r(o, 342.0, 221.0, 113.0, 23.0), &mut self.password, on);

        // Preview: first, second and last file.
        let name = |i: Option<&url::Url>| {
            i.map(|u| mdm_engine::naming::file_name(None, u))
                .unwrap_or_default()
        };
        let rows = [
            // i18n: the first file name the pattern gives (its name follows)
            (
                crate::i18n::t("First file:"),
                280.0,
                268.0,
                name(urls.first()),
            ),
            (
                crate::i18n::t("Second file:"),
                301.0,
                289.0,
                name(urls.get(1)),
            ),
            (
                crate::i18n::t("Last file:"),
                337.0,
                323.0,
                if urls.len() > 1 {
                    name(urls.last())
                } else {
                    String::new()
                },
            ),
        ];
        for (label, _, y, value) in rows {
            let rc = r(o, 102.0, y, 362.0, 18.0);
            // The caption on the field's text line.
            let base = winui::baseline_in(o.y + y, 18.0);
            text(&p, o.x + 11.0, base, label, LIGHT_TEXT());
            // The shared read-only field (it was a hand-drawn Windows 7 sunken box): the address
            // can be selected and copied, and screen readers read it.
            winui::readonly_file(ui, rc, &value, ("batch-preview", y as i32));
        }
        text(&p, o.x + 23.0, o.y + 317.0, "...", LIGHT_TEXT());
        if urls.len() > 2 {
            // i18n: how many files the pattern gives in all
            let more = crate::i18n::tn(urls.len() as u64, "{n} file", "{n} files");
            text(&p, o.x + 102.0, o.y + 317.0, &more, LIGHT_TEXT());
        }

        let valid = !urls.is_empty();
        let ok = winui::button_light(
            ui,
            r(o, 274.0, 354.0, 73.0, 21.0),
            "OK",
            if valid {
                ButtonKind::Default
            } else {
                ButtonKind::Disabled
            },
            false,
        );
        let ok = winui::why_disabled(ok, !valid, why.unwrap_or("")).clicked();
        let cancel = winui::button_light(
            ui,
            r(o, 372.0, 354.0, 73.0, 21.0),
            "Cancel",
            ButtonKind::Normal,
            false,
        )
        .clicked();
        if cancel || winui::escape_pressed(ui) {
            Outcome::Closed
        } else if valid && (ok || winui::enter_pressed(ui)) {
            Outcome::Done(())
        } else {
            Outcome::Open
        }
    }

    /// An edit with its up-down buddy (`x` edit, `spin_x` buddy), 26 px tall.
    fn spin(&mut self, ui: &mut Ui, o: Pos2, x: f32, spin_x: f32, which: &str) {
        let letters = self.letters && which != "size";
        let value = match which {
            "from" => &mut self.from,
            "to" => &mut self.to,
            _ => &mut self.size,
        };
        // One box, its arrows inside (they were a separate up-down beside it).
        let rc = r(o, x, 154.0, spin_x + 18.0 - x, 26.0);
        let id = format!("batch-{which}");
        // The wildcard size runs 1 to 10 (what expand() makes); from and to, any number.
        let (min, max) = if which == "size" {
            (1, 10)
        } else {
            (0, 999_999_999)
        };
        if !letters {
            winui::spin_box(ui, rc, value, min, max, true, &id);
            return;
        }
        let (_, step) = winui::spin_frame(ui, rc, true, &id, |ui, text| {
            winui::field_text(ui, text, value, true)
        });
        value.retain(|c| c.is_ascii_alphabetic());
        value.truncate(1);
        if step != 0 {
            *value = {
                let c = value.chars().next().unwrap_or('a');
                // Within the letter's own case.
                let (lo, hi) = if c.is_ascii_uppercase() {
                    (b'A', b'Z')
                } else {
                    (b'a', b'z')
                };
                let n = (c as u8 as i32 + step).clamp(lo as i32, hi as i32) as u8;
                (n as char).to_string()
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_links_are_validated_unescaped_and_deduplicated() {
        let text = concat!(
            "https\\://example.com/raw\\_key/file01.mkv\\\r\n",
            "https://example.com/key02/file02.mkv?token=a%2Fb\r\n",
            "https://example.com/raw_key/file01.mkv\r\n",
            "not a link\r\n",
            "file:///local/file03.mkv",
        );
        let urls = super::clipboard_urls(text);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0].as_str(), "https://example.com/raw_key/file01.mkv");
        assert_eq!(
            urls[1].as_str(),
            "https://example.com/key02/file02.mkv?token=a%2Fb"
        );
    }

    #[test]
    fn clipboard_size_checks_keep_known_sizes_and_limit_concurrency() {
        use super::{ClipboardBatch, SizeCheck};

        let urls = (0..5)
            .map(|i| url::Url::parse(&format!("https://example.com/{i}.zip")).unwrap())
            .collect();
        let mut batch = ClipboardBatch::new(urls);
        let mut probes = Vec::new();
        batch.check_sizes(|url| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            probes.push((url, tx));
            rx
        });
        assert_eq!(probes.len(), 4);
        assert!(matches!(batch.rows[4].size, SizeCheck::Pending));

        let (_, first) = probes.remove(0);
        first.send(Some(4096)).unwrap();
        batch.check_sizes(|url| {
            assert_eq!(url.path(), "/4.zip");
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(None).unwrap();
            rx
        });
        batch.check_sizes(|_| panic!("all links already checked or checking"));
        assert!(matches!(batch.rows[0].size, SizeCheck::Done(Some(4096))));
        assert!(matches!(batch.rows[4].size, SizeCheck::Done(None)));
    }

    #[test]
    fn save_location_resolves_category_and_directory_together() {
        use super::{Category, Path, SaveLocation, Settings};

        let settings = Settings::default();
        let downloads = Path::new("downloads");
        let name = "video.mkv";
        let source = url::Url::parse("https://example.com/video.mkv").unwrap();
        let inferred = Category::of_source(name, Some(&source));
        let forced = Category::General;
        let common = Path::new("batch");
        assert_eq!(
            SaveLocation::ByFileType.resolve(name, &source, &settings, downloads),
            (inferred, settings.category_dir(inferred, downloads))
        );
        assert_eq!(
            SaveLocation::Category(forced).resolve(name, &source, &settings, downloads),
            (forced, settings.category_dir(forced, downloads))
        );
        assert_eq!(
            SaveLocation::Folder(common.to_owned()).resolve(name, &source, &settings, downloads),
            (inferred, common.to_owned())
        );
    }

    fn batch(address: &str) -> Batch {
        Batch {
            address: address.into(),
            ..Batch::new()
        }
    }

    #[test]
    fn numbers_with_a_wildcard_size() {
        let mut b = batch("http://x/img*.jpg");
        b.from = "1".into();
        b.to = "100".into();
        b.size = "3".into();
        let urls = b.expand();
        assert_eq!(urls.len(), 100);
        assert_eq!(urls[0].as_str(), "http://x/img001.jpg");
        assert_eq!(urls[99].as_str(), "http://x/img100.jpg");
    }

    #[test]
    fn letters_and_invalid_patterns() {
        let mut b = batch("http://x/part-*.rar");
        b.letters = true;
        b.from = "a".into();
        b.to = "c".into();
        let urls: Vec<String> = b.expand().iter().map(|u| u.to_string()).collect();
        assert_eq!(
            urls,
            [
                "http://x/part-a.rar",
                "http://x/part-b.rar",
                "http://x/part-c.rar"
            ]
        );
        // Mixed case: the range keeps From's case, never the signs between the cases.
        b.from = "y".into();
        b.to = "Z".into();
        let urls: Vec<String> = b.expand().iter().map(|u| u.to_string()).collect();
        assert_eq!(urls, ["http://x/part-y.rar", "http://x/part-z.rar"]);
        b.from = "Y".into();
        b.to = "a".into();
        assert!(b.expand().is_empty(), "Y to A: nothing between the cases");
        assert!(batch("http://x/no-asterisk.jpg").expand().is_empty());
        assert!(
            batch("http://x/*/*.jpg").expand().is_empty(),
            "one asterisk only"
        );
        assert_eq!(
            batch("ftp://x/*.jpg").expand().len(),
            11,
            "ftp addresses too"
        );
    }
}
