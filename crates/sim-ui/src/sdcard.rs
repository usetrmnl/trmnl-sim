//! The left panel's SD tab: the board's microSD slot (`Command::SdCard`). Insert a new card,
//! one made from a host folder or a copy of a raw image; add, save and delete its files; save
//! the whole card as an image to insert again later (`--sd-card card.img`).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};
use egui::{RichText, Ui};
use sim_api::{Command, SdCardOperation as Op, SdCardReply as Reply, SdCardStatus, SdFile, SimHandle};

/// Exporting or filling a large card takes a while; the control API waits as long.
const TIMEOUT: Duration = Duration::from_secs(300);
const SIZES_MB: [u64; 5] = [64, 256, 1024, 4096, 32768];

/// What to do with an operation's reply.
enum Then {
    /// A file listing: show it.
    Show,
    /// A file's contents: write them to this host file.
    Save(PathBuf),
    /// Anything else: say this, then list the files again.
    Say(String),
}

type Inflight = (Receiver<Result<Reply, String>>, Instant, Then);

pub struct SdCardPanel {
    queue: VecDeque<(Op, Then)>,
    inflight: Option<Inflight>,
    files: Option<Vec<SdFile>>,
    /// The card status the listing was made for: a change (the firmware wrote, a card went in
    /// or out) lists the files again.
    listed: Option<SdCardStatus>,
    size_mb: u64,
    notice: Option<String>,
    error: Option<String>,
}

impl Default for SdCardPanel {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            inflight: None,
            files: None,
            listed: None,
            size_mb: 256,
            notice: None,
            error: None,
        }
    }
}

impl SdCardPanel {
    fn push(&mut self, op: Op, then: Then) {
        self.queue.push_back((op, then));
        self.error = None;
        self.notice = None;
    }

    fn busy(&self) -> bool {
        self.inflight.is_some() || !self.queue.is_empty()
    }

    /// Send the next queued operation, and handle the reply of the one in flight.
    fn pump(&mut self, handle: &SimHandle) {
        if let Some((rx, sent, _)) = &self.inflight {
            let reply = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(TryRecvError::Disconnected) => Some(Err("the simulator stopped".into())),
                Err(_) if sent.elapsed() > TIMEOUT => Some(Err("the simulator did not answer".into())),
                Err(_) => None,
            };
            if let Some(reply) = reply {
                let (_, _, then) = self.inflight.take().unwrap();
                self.finish(reply, then);
            }
        }
        if self.inflight.is_none()
            && let Some((op, then)) = self.queue.pop_front()
        {
            let (tx, rx) = crossbeam_channel::bounded(1);
            handle.send(Command::SdCard { operation: op, reply: tx });
            self.inflight = Some((rx, Instant::now(), then));
        }
    }

    fn finish(&mut self, reply: Result<Reply, String>, then: Then) {
        match (reply, then) {
            (Err(e), Then::Show) => {
                self.files = None;
                self.error = Some(e);
            }
            (Err(e), _) => {
                self.queue.clear();
                self.error = Some(e);
            }
            (Ok(Reply::Files(files)), Then::Show) => self.files = Some(files),
            (Ok(Reply::Data(data)), Then::Save(path)) => match std::fs::write(&path, data) {
                Ok(()) => self.notice = Some(format!("Saved {}", path.display())),
                Err(e) => self.error = Some(format!("{}: {e}", path.display())),
            },
            (Ok(_), Then::Say(what)) => {
                self.notice = Some(what);
                self.listed = None;
            }
            (Ok(_), _) => {}
        }
    }

    /// The SD tab's contents.
    pub fn ui(&mut self, ui: &mut Ui, handle: &SimHandle, card: SdCardStatus) {
        self.pump(handle);
        if !card.inserted {
            self.files = None;
        } else if self.listed != Some(card) && !self.busy() {
            self.listed = Some(card);
            self.queue.push_back((Op::List, Then::Show)); // keeps the notice
            self.pump(handle);
        }
        if self.busy() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        let idle = !self.busy();

        if card.inserted {
            ui.label(format!(
                "{} card · {} block reads, {} block writes",
                size_name(card.bytes),
                card.reads,
                card.writes
            ));
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(idle, |ui| {
                    if ui.button("Eject").clicked() {
                        self.push(Op::Eject, Then::Say("Card ejected".into()));
                    }
                    if ui.button("Add files…").on_hover_text("Copy host files to the card's root").clicked()
                        && let Some(paths) = rfd::FileDialog::new().set_title("Add files to the SD card").pick_files()
                    {
                        self.add_files(paths);
                    }
                    if ui.button("Save image…").on_hover_text("Save the whole card as a raw image").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_file_name("sdcard.img")
                            .add_filter("Raw card image", &["img"])
                            .save_file()
                    {
                        let say = format!("Saved the card to {}", path.display());
                        self.push(Op::Export(path), Then::Say(say));
                    }
                    if ui.button("Refresh").clicked() {
                        self.listed = None;
                    }
                });
            });
            ui.weak("The firmware caches the card's FAT: change files while the device sleeps.");
        } else {
            ui.label("No card in the slot.");
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(idle, |ui| {
                    egui::ComboBox::from_id_salt("sd-size")
                        .selected_text(size_name(self.size_mb << 20))
                        .width(80.0)
                        .show_ui(ui, |ui| {
                            for mb in SIZES_MB {
                                ui.selectable_value(&mut self.size_mb, mb, size_name(mb << 20));
                            }
                        });
                    if ui
                        .button("Insert new card")
                        .on_hover_text("A blank card formatted with one FAT partition")
                        .clicked()
                    {
                        let say = format!("Inserted a new {} card", size_name(self.size_mb << 20));
                        self.push(Op::InsertBlank { bytes: self.size_mb << 20 }, Then::Say(say));
                    }
                });
            });
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(idle, |ui| {
                    if ui
                        .button("Insert folder…")
                        .on_hover_text("A new card holding a copy of a host folder's files (bigger if they need it)")
                        .clicked()
                        && let Some(dir) =
                            rfd::FileDialog::new().set_title("Copy this folder to a new card").pick_folder()
                    {
                        let say = format!("Inserted a card with the files in {}", dir.display());
                        self.push(Op::InsertDir { dir, bytes: self.size_mb << 20 }, Then::Say(say));
                    }
                    if ui
                        .button("Insert image…")
                        .on_hover_text("A copy of a raw card image (Save image…, or dd of a real card)")
                        .clicked()
                        && let Some(path) =
                            rfd::FileDialog::new().add_filter("Raw card image", &["img", "bin"]).pick_file()
                    {
                        let say = format!("Inserted {}", path.display());
                        self.push(Op::InsertImage(path), Then::Say(say));
                    }
                });
            });
        }
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        } else if let Some(n) = &self.notice {
            ui.label(n);
        }
        if let Some(files) = self.files.clone() {
            ui.separator();
            self.file_list(ui, &files, idle);
        }
        self.pump(handle);
    }

    fn add_files(&mut self, paths: Vec<PathBuf>) {
        let mut names = Vec::new();
        for path in paths {
            let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            match std::fs::read(&path) {
                Ok(data) => {
                    self.queue.push_back((Op::WriteFile(format!("/{name}"), data), Then::Say(String::new())));
                    names.push(name);
                }
                Err(e) => {
                    self.error = Some(format!("{}: {e}", path.display()));
                    return;
                }
            }
        }
        if let Some((_, Then::Say(say))) = self.queue.back_mut() {
            *say = format!("Added {}", names.join(", "));
        }
        self.error = None;
        self.notice = None;
    }

    fn file_list(&mut self, ui: &mut Ui, files: &[SdFile], idle: bool) {
        if files.is_empty() {
            ui.weak("The card has no files.");
            return;
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("sd-files").num_columns(3).striped(true).show(ui, |ui| {
                for f in files {
                    if f.dir {
                        ui.label(RichText::new(format!("{}/", f.path)).weak());
                        ui.label("");
                    } else {
                        ui.label(&f.path);
                        ui.label(size_name(f.size));
                    }
                    ui.horizontal(|ui| {
                        ui.add_enabled_ui(idle, |ui| {
                            if !f.dir
                                && ui.small_button("Save…").on_hover_text("Save a copy on the host").clicked()
                                && let Some(path) = rfd::FileDialog::new()
                                    .set_file_name(f.path.rsplit('/').next().unwrap_or("file"))
                                    .save_file()
                            {
                                self.push(Op::ReadFile(f.path.clone()), Then::Save(path));
                            }
                            let hover = if f.dir { "Delete the (empty) directory" } else { "Delete the file" };
                            if ui.small_button("🗑").on_hover_text(hover).clicked() {
                                self.push(Op::Remove(f.path.clone()), Then::Say(format!("Deleted {}", f.path)));
                            }
                        });
                    });
                    ui.end_row();
                }
            });
        });
    }
}

/// 256 MiB, 4 GiB, 12 KiB, 900 B.
fn size_name(bytes: u64) -> String {
    let units = [(30, "GiB"), (20, "MiB"), (10, "KiB")];
    for (shift, unit) in units {
        if bytes >= 1 << shift {
            let v = bytes as f64 / (1u64 << shift) as f64;
            return if v.fract() == 0.0 { format!("{v:.0} {unit}") } else { format!("{v:.1} {unit}") };
        }
    }
    format!("{bytes} B")
}

#[cfg(test)]
mod tests {
    #[test]
    fn sizes_read_naturally() {
        assert_eq!(super::size_name(256 << 20), "256 MiB");
        assert_eq!(super::size_name(32 << 30), "32 GiB");
        assert_eq!(super::size_name(1536), "1.5 KiB");
        assert_eq!(super::size_name(900), "900 B");
    }
}
