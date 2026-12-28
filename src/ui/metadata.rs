//! The metadata details window: everything a queued file carries, read in
//! the background and listed by section.

use std::{
    path::{Path, PathBuf},
    thread,
};

use gtk4::{glib, prelude::*};
use image::ImageFormat;
use libadwaita::{self as adw, prelude::*};

use crate::processor::{
    self,
    details::{self, Details},
};

fn escape(text: &str) -> String {
    glib::markup_escape_text(text).to_string()
}

fn read_details(path: &Path, image_format: Option<ImageFormat>) -> Result<Details, String> {
    if let Some(scan) = processor::scan_media(path).map_err(|e| e.to_string())? {
        return Ok(details::media(&scan));
    }
    let bytes = processor::read_regular(path).map_err(|e| e.to_string())?;
    match image_format.or_else(|| image::guess_format(&bytes).ok()) {
        Some(format) => Ok(details::image(&bytes, format)),
        None => details::pdf(&bytes).map_err(|e| e.to_string()),
    }
}

/// Shows the metadata of `path`: an image in `image_format`, or when `None`,
/// whatever its content turns out to be.
pub fn present_metadata_dialog(
    parent: &adw::ApplicationWindow,
    path: PathBuf,
    image_format: Option<ImageFormat>,
) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let window = adw::PreferencesWindow::builder()
        .title(&name)
        .transient_for(parent)
        .modal(true)
        .search_enabled(false)
        .default_width(440)
        .default_height(560)
        .build();

    let page = adw::PreferencesPage::new();
    let loading = adw::PreferencesGroup::new();
    let loading_row = adw::ActionRow::builder()
        .title("Reading metadata…")
        .build();
    loading_row.add_suffix(
        &gtk4::Spinner::builder()
            .spinning(true)
            .valign(gtk4::Align::Center)
            .build(),
    );
    loading.add(&loading_row);
    page.add(&loading);
    window.add(&page);
    window.present();

    let (tx, rx) = async_channel::bounded(1);
    thread::spawn(move || {
        let _ = tx.send_blocking(read_details(&path, image_format));
    });
    glib::MainContext::default().spawn_local(async move {
        let Ok(result) = rx.recv().await else { return };
        page.remove(&loading);
        populate(&page, result);
    });
}

fn note_group(title: &str, description: &str) -> adw::PreferencesGroup {
    adw::PreferencesGroup::builder()
        .title(escape(title))
        .description(escape(description))
        .build()
}

fn populate(page: &adw::PreferencesPage, result: Result<Details, String>) {
    let details = match result {
        Ok(details) => details,
        Err(err) => {
            page.add(&note_group("Could not read this file", &err));
            return;
        }
    };
    let notes = details.notes.join(" ");
    if details.is_empty() {
        let text = format!("No metadata was found in this file. {notes}");
        page.add(&note_group("Nothing to remove", text.trim()));
        return;
    }
    let intro = format!("Clean removes everything listed below. {notes}");
    page.add(&note_group("Found in this file", intro.trim()));

    for section in details.sections {
        let group = adw::PreferencesGroup::builder()
            .title(escape(section.title))
            .build();
        for field in section.fields {
            let row = adw::ActionRow::builder()
                .title(escape(&field.label))
                .subtitle(escape(&field.value))
                .build();
            // libadwaita 1.6+ styles the value as the row's main text.
            row.add_css_class("property");
            group.add(&row);
        }
        page.add(&group);
    }
}
