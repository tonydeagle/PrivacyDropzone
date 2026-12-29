use std::{
    cell::RefCell,
    ffi::OsStr,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::Rc,
    thread,
};

use gtk4::{gdk, gio, glib, pango, prelude::*};
use image::{DynamicImage, ImageFormat, codecs::jpeg::JpegEncoder, imageops::FilterType};
use libadwaita::{
    self as adw,
    prelude::{ActionRowExt, AdwApplicationWindowExt, ExpanderRowExt},
};
use lopdf::Document;

use crate::{
    processor::{self, MetadataSummary, Options},
    ui::{metadata, settings},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Jpg,
    Png,
    Webp,
    Heic,
    Video,
    Pdf,
}

/// File types named in the file chooser and in messages.
const SUPPORTED: &str = "JPG, PNG, WebP, HEIC, MP4, MOV, PDF";

impl FileKind {
    fn from_path(path: &Path) -> Option<Self> {
        if path.is_dir() {
            return None;
        }
        let ext = path.extension()?.to_str()?;
        match ext.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Some(Self::Jpg),
            "png" => Some(Self::Png),
            "webp" => Some(Self::Webp),
            "heic" | "heif" | "hif" => Some(Self::Heic),
            "mp4" | "mov" | "m4v" => Some(Self::Video),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }

    fn badge_label(self) -> &'static str {
        match self {
            Self::Jpg => "JPG",
            Self::Png => "PNG",
            Self::Webp => "WEBP",
            Self::Heic => "HEIC",
            Self::Video => "VIDEO",
            Self::Pdf => "PDF",
        }
    }

    fn is_pdf(self) -> bool {
        self == Self::Pdf
    }

    /// Whether "Convert images" applies. HEIC photos need a decoder the app
    /// does not have, so they are cleaned in their own format.
    fn can_convert(self) -> bool {
        matches!(self, Self::Jpg | Self::Png | Self::Webp)
    }

    fn image_format(self) -> Option<ImageFormat> {
        match self {
            Self::Jpg => Some(ImageFormat::Jpeg),
            Self::Png => Some(ImageFormat::Png),
            Self::Webp => Some(ImageFormat::WebP),
            Self::Heic | Self::Video | Self::Pdf => None,
        }
    }
}

#[derive(Debug, Clone)]
struct PdfMetadataSummary {
    pages: usize,
    has_metadata: bool,
    encrypted: bool,
}

#[derive(Debug, Clone)]
enum FileMetadata {
    Scanning,
    Image(ImageInspection),
    /// A HEIC photo or a video, whose metadata is more than Exif.
    Media(ImageInspection),
    Pdf(PdfMetadataSummary),
    Error(String),
}

#[derive(Debug, Clone)]
struct ImageInspection {
    gps: bool,
    make: Option<String>,
    model: Option<String>,
    date_time: Option<String>,
    tag_count: usize,
}

impl From<MetadataSummary> for ImageInspection {
    fn from(summary: MetadataSummary) -> Self {
        Self {
            gps: summary.gps,
            make: summary.make,
            model: summary.model,
            date_time: summary.date_time,
            tag_count: summary.tag_count,
        }
    }
}

#[derive(Debug, Clone)]
enum ProcessOutcome {
    Saved(PathBuf),
    Failed(String),
}

#[derive(Debug, Clone)]
struct QueueItem {
    id: u64,
    path: PathBuf,
    canonical: PathBuf,
    kind: FileKind,
    metadata: FileMetadata,
    outcome: Option<ProcessOutcome>,
}

#[derive(Debug, Default)]
struct QueueModel {
    next_id: u64,
    items: Vec<QueueItem>,
}

#[derive(Debug, Default)]
struct AddReport {
    added: Vec<(u64, PathBuf, FileKind)>,
    unsupported: usize,
    duplicates: usize,
}

impl QueueModel {
    fn add_paths(&mut self, paths: Vec<PathBuf>) -> AddReport {
        let mut report = AddReport::default();
        for path in paths {
            let Some(kind) = FileKind::from_path(&path) else {
                report.unsupported += 1;
                continue;
            };
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if self.items.iter().any(|item| item.canonical == canonical) {
                report.duplicates += 1;
                continue;
            }
            self.next_id += 1;
            let id = self.next_id;
            self.items.push(QueueItem {
                id,
                path: path.clone(),
                canonical,
                kind,
                metadata: FileMetadata::Scanning,
                outcome: None,
            });
            report.added.push((id, path, kind));
        }
        report
    }

    fn remove(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() != before
    }

    fn clear(&mut self) {
        self.items.clear();
    }

    /// Drops every queued item whose id is in `ids`, leaving all others
    /// (including failed items and unrelated files) in their original order.
    fn remove_ids(&mut self, ids: &[u64]) -> usize {
        let before = self.items.len();
        self.items.retain(|item| !ids.contains(&item.id));
        before - self.items.len()
    }

    fn pdf_indices(&self) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| item.kind.is_pdf().then_some(idx))
            .collect()
    }

    fn pdf_count(&self) -> usize {
        self.items.iter().filter(|item| item.kind.is_pdf()).count()
    }

    fn image_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.kind.can_convert())
            .count()
    }

    fn move_pdf(&mut self, id: u64, delta: isize) -> bool {
        let pdf_positions = self.pdf_indices();
        let Some(pos_in_pdfs) = pdf_positions
            .iter()
            .position(|&idx| self.items[idx].id == id)
        else {
            return false;
        };
        let Some(target_in_pdfs) = pos_in_pdfs.checked_add_signed(delta) else {
            return false;
        };
        if target_in_pdfs >= pdf_positions.len() {
            return false;
        }
        self.items
            .swap(pdf_positions[pos_in_pdfs], pdf_positions[target_in_pdfs]);
        true
    }

    fn set_metadata(&mut self, id: u64, metadata: FileMetadata) -> bool {
        let Some(item) = self.items.iter_mut().find(|item| item.id == id) else {
            return false;
        };
        item.metadata = metadata;
        true
    }

    fn set_outcome(&mut self, id: u64, outcome: ProcessOutcome) -> bool {
        let Some(item) = self.items.iter_mut().find(|item| item.id == id) else {
            return false;
        };
        item.outcome = Some(outcome);
        true
    }
}

fn inspect_file(path: &Path, kind: FileKind) -> FileMetadata {
    // Go by content: phones and apps often mislabel HEIC and JPEG files.
    match processor::scan_media(path) {
        Ok(Some(scan)) => {
            return FileMetadata::Media(processor::details::media_summary(&scan).into());
        }
        Ok(None) => {}
        Err(e) => return FileMetadata::Error(e.to_string()),
    }
    let bytes = match processor::read_regular(path) {
        Ok(b) => b,
        Err(e) => return FileMetadata::Error(e.to_string()),
    };
    match kind {
        FileKind::Jpg | FileKind::Png | FileKind::Webp | FileKind::Heic | FileKind::Video => {
            match processor::image_clean::inspect(&bytes) {
                Ok(summary) => FileMetadata::Image(summary.into()),
                Err(e) => FileMetadata::Error(e.to_string()),
            }
        }
        FileKind::Pdf => inspect_pdf(&bytes),
    }
}

fn inspect_pdf(bytes: &[u8]) -> FileMetadata {
    let doc = match Document::load_mem(bytes) {
        Ok(doc) => doc,
        Err(e) => return FileMetadata::Error(e.to_string()),
    };
    let encrypted = doc.was_encrypted() || doc.is_encrypted();
    let has_info = doc.trailer.has(b"Info");
    let has_id = doc.trailer.has(b"ID");
    let has_xmp = doc
        .objects
        .values()
        .any(|obj| obj.type_name().ok() == Some(b"Metadata"));
    // Comments and embedded photos can be all the metadata a PDF has.
    let has_metadata = has_info
        || has_id
        || has_xmp
        || processor::details::pdf(bytes).is_ok_and(|details| !details.is_empty());
    let pages = doc.get_pages().len();
    FileMetadata::Pdf(PdfMetadataSummary {
        pages,
        has_metadata,
        encrypted,
    })
}

fn convert_jpeg_with_quality(
    path: &Path,
    quality: u8,
    max_dimension: Option<u32>,
) -> Result<PathBuf, String> {
    let input = processor::read_input(path).map_err(|e| e.to_string())?;
    let mode = input.metadata.mode();
    let mut img =
        processor::image_clean::decode_upright(&input.bytes).map_err(|e| e.to_string())?;
    if let Some(limit) = max_dimension {
        if limit == 0 {
            return Err("maximum dimension must be positive".into());
        }
        if img.width().max(img.height()) > limit {
            img = img.resize(limit, limit, FilterType::Lanczos3);
        }
    }
    let rgb = DynamicImage::ImageRgb8(img.into_rgb8());
    let mut encoded = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut encoded, quality.clamp(1, 100));
    encoder.encode_image(&rgb).map_err(|e| e.to_string())?;

    processor::publish_beside(path, OsStr::new("jpg"), &encoded, mode).map_err(|e| e.to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConvertFormat {
    Jpg,
    Webp,
}

impl ConvertFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Jpg => "JPG",
            Self::Webp => "WebP",
        }
    }
}

/// Image conversion settings applied by Clean when switched on.
#[derive(Clone, Copy)]
struct Conversion {
    format: ConvertFormat,
    quality: u8,
    max_dimension: Option<u32>,
}

impl Conversion {
    fn label(&self) -> String {
        match self.format {
            ConvertFormat::Jpg => format!("JPG (Q{})", self.quality),
            ConvertFormat::Webp => "WebP".to_string(),
        }
    }

    /// One-line summary shown under "Convert images".
    fn summary(&self) -> String {
        let mut text = match self.format {
            ConvertFormat::Jpg => format!("To JPG, quality {}", self.quality),
            ConvertFormat::Webp => "To lossless WebP".to_string(),
        };
        if let Some(limit) = self.max_dimension {
            text.push_str(&format!(", max {limit} px"));
        }
        text
    }
}

fn clean_label(total: usize, converting: bool) -> String {
    match (total, converting) {
        (0, _) => "Clean".to_string(),
        (n, true) => format!("Clean & Convert {n} {}", plural(n, "File", "Files")),
        (n, false) => format!("Clean {n} {}", plural(n, "File", "Files")),
    }
}

/// Cleans queue items (id, path, can convert), converting images when a
/// conversion is given, and reports each outcome through `send`. Returns the
/// summary toast, or `None` once `send` reports the window is gone.
fn clean_items(
    work: Vec<(u64, PathBuf, bool)>,
    conversion: Option<Conversion>,
    send: &mut impl FnMut(u64, ProcessOutcome) -> bool,
) -> Option<String> {
    let (to_convert, to_clean): (Vec<_>, Vec<_>) = work
        .into_iter()
        .map(|(id, path, can_convert)| (id, path, can_convert && conversion.is_some()))
        .partition(|(_, _, convert)| *convert);
    let mut saved = 0usize;
    let mut failed = 0usize;
    let mut send = |id: u64, outcome: ProcessOutcome| {
        match outcome {
            ProcessOutcome::Saved(_) => saved += 1,
            _ => failed += 1,
        }
        send(id, outcome)
    };

    if !run_batch(&to_clean, &Options::default(), &mut send) {
        return None;
    }
    if let Some(c) = &conversion {
        match c.format {
            ConvertFormat::Jpg => {
                for (id, path, _) in &to_convert {
                    let outcome = match convert_jpeg_with_quality(path, c.quality, c.max_dimension)
                    {
                        Ok(out) => ProcessOutcome::Saved(out),
                        Err(err) => ProcessOutcome::Failed(err),
                    };
                    if !send(*id, outcome) {
                        return None;
                    }
                }
            }
            ConvertFormat::Webp => {
                let options = Options {
                    format: Some(ImageFormat::WebP),
                    max_dimension: c.max_dimension,
                    ..Options::default()
                };
                if !run_batch(&to_convert, &options, &mut send) {
                    return None;
                }
            }
        }
    }

    let toast = if failed == 0 {
        format!("Cleaned {saved} {}", plural(saved, "file", "files"))
    } else if saved == 0 {
        format!("Failed to clean {failed} {}", plural(failed, "file", "files"))
    } else {
        format!("Cleaned {saved}, {failed} failed")
    };
    Some(match (&conversion, saved) {
        (Some(c), 1..) => format!("{toast} · images saved as {}", c.format.name()),
        _ => toast,
    })
}

/// Runs `processor::batch` over queue items, reporting each outcome through
/// `send`. Returns false once `send` reports the window is gone.
fn run_batch(
    items: &[(u64, PathBuf, bool)],
    options: &Options,
    send: &mut impl FnMut(u64, ProcessOutcome) -> bool,
) -> bool {
    if items.is_empty() {
        return true;
    }
    let paths: Vec<PathBuf> = items.iter().map(|(_, path, _)| path.clone()).collect();
    for ((id, _, _), (_, result)) in items.iter().zip(processor::batch(&paths, options)) {
        let outcome = match result {
            Ok(out) => ProcessOutcome::Saved(out),
            Err(e) => ProcessOutcome::Failed(e.to_string()),
        };
        if !send(*id, outcome) {
            return false;
        }
    }
    true
}

const OPEN_FOLDER_ACTION_NAME: &str = "open-output-folder";
const OPEN_FOLDER_ACTION: &str = "win.open-output-folder";

enum JobEvent {
    ItemResult { id: u64, outcome: ProcessOutcome },
    Finished { toast: String },
}

/// Directory to offer in the "Open Folder" toast action: the parent of the
/// first written output (outputs are written beside their originals).
fn output_dir_of(outputs: &[PathBuf]) -> Option<PathBuf> {
    outputs
        .iter()
        .find_map(|out| out.parent().map(Path::to_path_buf))
        .filter(|dir| !dir.as_os_str().is_empty())
}

struct WindowInner {
    window: adw::ApplicationWindow,
    title_widget: adw::WindowTitle,
    toast_overlay: adw::ToastOverlay,
    root_box: gtk4::Box,
    stack: gtk4::Stack,
    list_box: gtk4::ListBox,
    clear_btn: gtk4::Button,
    add_btn: gtk4::Button,
    clean_all_btn: gtk4::Button,
    merge_btn: gtk4::Button,
    bottom_area: gtk4::Box,
    options_list: gtk4::ListBox,
    convert_row: adw::ExpanderRow,
    jpg_toggle: gtk4::ToggleButton,
    webp_toggle: gtk4::ToggleButton,
    quality_adj: gtk4::Adjustment,
    quality_row: adw::ActionRow,
    max_dim_switch: gtk4::Switch,
    max_dim_spin: gtk4::SpinButton,
    status_box: gtk4::Box,
    status_spinner: gtk4::Spinner,
    status_label: gtk4::Label,
    file_chooser: RefCell<Option<gtk4::FileChooserNative>>,
    queue: RefCell<QueueModel>,
    busy: RefCell<bool>,
}

#[derive(Clone)]
pub struct DropzoneWindow {
    inner: Rc<WindowInner>,
}

impl DropzoneWindow {
    pub fn new(app: &adw::Application) -> Self {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Privacy Dropzone")
            .default_width(460)
            .default_height(540)
            .width_request(380)
            .height_request(440)
            .build();

        let title_widget = adw::WindowTitle::new("Privacy Dropzone", "100% Offline");

        let add_btn = gtk4::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("Add files…")
            .build();

        let clear_btn = gtk4::Button::builder()
            .label("Clear")
            .tooltip_text("Remove all files from the queue")
            .sensitive(false)
            .build();
        clear_btn.add_css_class("flat");

        let settings_btn = gtk4::Button::builder()
            .icon_name("emblem-system-symbolic")
            .tooltip_text("Desktop Integrations")
            .visible(crate::integrations::supported())
            .build();

        let header = adw::HeaderBar::builder()
            .title_widget(&title_widget)
            .build();
        header.pack_start(&add_btn);
        header.pack_start(&clear_btn);
        header.pack_end(&settings_btn);

        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_vexpand(true);

        // Empty dropzone state
        let empty_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .halign(gtk4::Align::Fill)
            .valign(gtk4::Align::Center)
            .vexpand(true)
            .spacing(10)
            .build();
        empty_box.add_css_class("drop-empty-card");

        let empty_icon = gtk4::Image::builder()
            .icon_name("folder-download-symbolic")
            .pixel_size(48)
            .build();
        empty_icon.add_css_class("dim-label");

        let empty_title = gtk4::Label::builder()
            .label("Drop files here to clean")
            .build();
        empty_title.add_css_class("title-3");

        let empty_sub = gtk4::Label::builder()
            .label("Photos, videos and PDFs, including HEIC, MP4 and MOV — stripped locally without overwriting originals")
            .wrap(true)
            .justify(gtk4::Justification::Center)
            .build();
        empty_sub.add_css_class("dim-label");

        let empty_choose_btn = gtk4::Button::builder()
            .label("Choose Files…")
            .halign(gtk4::Align::Center)
            .margin_top(6)
            .build();
        empty_choose_btn.add_css_class("pill");

        empty_box.append(&empty_icon);
        empty_box.append(&empty_title);
        empty_box.append(&empty_sub);
        empty_box.append(&empty_choose_btn);

        // File queue list
        let list_box = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .margin_top(10)
            .margin_bottom(10)
            .margin_start(12)
            .margin_end(12)
            .valign(gtk4::Align::Start)
            .build();
        list_box.add_css_class("boxed-list");

        let scrolled = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&list_box)
            .build();

        let stack = gtk4::Stack::builder()
            .vexpand(true)
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&empty_box, Some("empty"));
        stack.add_named(&scrolled, Some("list"));
        stack.set_visible_child_name("empty");

        // Status indicator (shown while background processing runs)
        let status_spinner = gtk4::Spinner::new();
        let status_label = gtk4::Label::builder()
            .halign(gtk4::Align::Start)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        status_label.add_css_class("dim-label");
        let status_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_start(12)
            .margin_end(12)
            .margin_top(4)
            .visible(false)
            .build();
        status_box.append(&status_spinner);
        status_box.append(&status_label);

        // Image options. Off by default, so Clean keeps each image's format
        // and pixels; switched on, Clean also converts the images.
        let format_group = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .valign(gtk4::Align::Center)
            .build();
        format_group.add_css_class("linked");

        let jpg_toggle = gtk4::ToggleButton::builder()
            .label("JPG")
            .active(true)
            .tooltip_text("Smaller files, adjustable quality")
            .build();
        let webp_toggle = gtk4::ToggleButton::builder()
            .label("WebP")
            .group(&jpg_toggle)
            .tooltip_text("Lossless WebP")
            .build();
        format_group.append(&jpg_toggle);
        format_group.append(&webp_toggle);

        let format_row = adw::ActionRow::builder().title("Format").build();
        format_row.add_suffix(&format_group);

        let quality_adj = gtk4::Adjustment::new(85.0, 1.0, 100.0, 1.0, 10.0, 0.0);
        let quality_scale = gtk4::Scale::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .adjustment(&quality_adj)
            .draw_value(false)
            .width_request(130)
            .valign(gtk4::Align::Center)
            .tooltip_text("JPEG quality (1–100)")
            .build();
        let quality_spin = gtk4::SpinButton::builder()
            .adjustment(&quality_adj)
            .digits(0)
            .width_chars(3)
            .valign(gtk4::Align::Center)
            .tooltip_text("JPEG quality (1–100)")
            .build();
        let quality_row = adw::ActionRow::builder().title("Quality").build();
        quality_row.add_suffix(&quality_scale);
        quality_row.add_suffix(&quality_spin);

        let max_dim_adj = gtk4::Adjustment::new(1920.0, 64.0, 16384.0, 64.0, 256.0, 0.0);
        let max_dim_spin = gtk4::SpinButton::builder()
            .adjustment(&max_dim_adj)
            .digits(0)
            .width_chars(5)
            .valign(gtk4::Align::Center)
            .sensitive(false)
            .tooltip_text("Maximum width or height in pixels")
            .build();
        let max_dim_switch = gtk4::Switch::builder()
            .valign(gtk4::Align::Center)
            .tooltip_text("Shrink images larger than this; smaller ones are not enlarged")
            .build();
        let resize_row = adw::ActionRow::builder()
            .title("Shrink large images")
            .subtitle("Maximum width or height, in pixels")
            .build();
        resize_row.add_suffix(&max_dim_spin);
        resize_row.add_suffix(&max_dim_switch);

        let convert_row = adw::ExpanderRow::builder()
            .title("Convert images")
            .show_enable_switch(true)
            .enable_expansion(false)
            .build();
        convert_row.add_row(&format_row);
        convert_row.add_row(&quality_row);
        convert_row.add_row(&resize_row);

        let options_list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .visible(false)
            .build();
        options_list.add_css_class("boxed-list");
        options_list.append(&convert_row);

        // Primary actions: Clean always; Merge only once 2+ PDFs are queued.
        let actions_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .homogeneous(true)
            .build();

        let clean_all_btn = gtk4::Button::builder().label("Clean").build();
        clean_all_btn.add_css_class("suggested-action");
        clean_all_btn.add_css_class("pill");

        let merge_btn = gtk4::Button::builder()
            .label("Merge PDFs")
            .visible(false)
            .tooltip_text("Combine the queued PDFs, in list order, into one clean PDF")
            .build();
        merge_btn.add_css_class("pill");

        actions_row.append(&clean_all_btn);
        actions_row.append(&merge_btn);

        let bottom_dock = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(10)
            .margin_top(10)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        bottom_dock.append(&options_list);
        bottom_dock.append(&actions_row);

        // Hidden while the queue is empty: the dropzone is the only thing to do.
        let bottom_area = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .visible(false)
            .build();
        bottom_area.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        bottom_area.append(&bottom_dock);

        let content_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .build();
        content_box.append(&stack);
        content_box.append(&status_box);
        content_box.append(&bottom_area);

        toast_overlay.set_child(Some(&content_box));

        let root_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .hexpand(true)
            .vexpand(true)
            .build();
        root_box.append(&header);
        root_box.append(&toast_overlay);

        window.set_content(Some(&root_box));

        let this = Self {
            inner: Rc::new(WindowInner {
                window,
                title_widget,
                toast_overlay,
                root_box,
                stack,
                list_box,
                clear_btn,
                add_btn,
                clean_all_btn,
                merge_btn,
                bottom_area,
                options_list,
                convert_row,
                jpg_toggle,
                webp_toggle,
                quality_adj,
                quality_row,
                max_dim_switch,
                max_dim_spin,
                status_box,
                status_spinner,
                status_label,
                file_chooser: RefCell::new(None),
                queue: RefCell::new(QueueModel::default()),
                busy: RefCell::new(false),
            }),
        };

        this.wire_drop_target();
        this.wire_open_folder_action();
        this.wire_controls(&settings_btn, &empty_choose_btn);
        this
    }

    pub fn window(&self) -> &adw::ApplicationWindow {
        &self.inner.window
    }

    pub fn present(&self) {
        self.inner.window.present();
    }

    fn show_toast(&self, message: &str) {
        self.inner.toast_overlay.add_toast(adw::Toast::new(message));
    }

    /// Success toast with an "Open Folder" action for the output directory.
    fn show_result_toast(&self, message: &str, output_dir: Option<PathBuf>) {
        let Some(dir) = output_dir else {
            self.show_toast(message);
            return;
        };
        // A file:// URI is always valid UTF-8, even for non-UTF-8 paths.
        let uri = gio::File::for_path(&dir).uri();
        let toast = adw::Toast::builder()
            .title(message)
            .button_label("Open Folder")
            .action_name(OPEN_FOLDER_ACTION)
            .action_target(&uri.to_variant())
            .timeout(6)
            .build();
        self.inner.toast_overlay.add_toast(toast);
    }

    fn wire_open_folder_action(&self) {
        let action = gio::SimpleAction::new(
            OPEN_FOLDER_ACTION_NAME,
            Some(glib::VariantTy::STRING),
        );
        let this = self.clone();
        action.connect_activate(move |_, param| {
            let Some(uri) = param.and_then(|v| v.get::<String>()) else {
                return;
            };
            let ctx = WidgetExt::display(&this.inner.window).app_launch_context();
            if let Err(err) = gio::AppInfo::launch_default_for_uri(&uri, Some(&ctx)) {
                this.show_toast(&format!("Could not open folder: {err}"));
            }
        });
        self.inner.window.add_action(&action);
    }

    fn wire_drop_target(&self) {
        let drop_target = gtk4::DropTarget::builder()
            .actions(gdk::DragAction::COPY | gdk::DragAction::MOVE)
            .build();
        drop_target.set_types(&[
            gdk::FileList::static_type(),
            gio::File::static_type(),
            String::static_type(),
        ]);
        drop_target.set_propagation_phase(gtk4::PropagationPhase::Capture);

        let root_enter = self.inner.root_box.clone();
        drop_target.connect_enter(move |_, _, _| {
            root_enter.add_css_class("dropzone-active");
            gdk::DragAction::COPY
        });

        drop_target.connect_motion(|_, _, _| gdk::DragAction::COPY);

        let root_leave = self.inner.root_box.clone();
        drop_target.connect_leave(move |_| {
            root_leave.remove_css_class("dropzone-active");
        });

        let this = self.clone();
        drop_target.connect_drop(move |_, value, _, _| {
            this.inner.root_box.remove_css_class("dropzone-active");
            let (paths, skipped_non_local) = if let Ok(file_list) = value.get::<gdk::FileList>() {
                let files = file_list.files();
                let mut paths = Vec::with_capacity(files.len());
                let mut skipped = 0usize;
                for file in files {
                    if let Some(path) = file.path() {
                        paths.push(path);
                    } else {
                        skipped += 1;
                    }
                }
                (paths, skipped)
            } else if let Ok(file) = value.get::<gio::File>() {
                match file.path() {
                    Some(path) => (vec![path], 0),
                    None => (Vec::new(), 1),
                }
            } else if let Ok(text) = value.get::<String>() {
                parse_uri_list(&text)
            } else {
                return false;
            };

            if paths.is_empty() && skipped_non_local == 0 {
                return false;
            }
            this.add_files(paths, skipped_non_local);
            true
        });

        self.inner.window.add_controller(drop_target);
    }

    fn wire_controls(&self, settings_btn: &gtk4::Button, empty_choose_btn: &gtk4::Button) {
        let win_for_settings = self.inner.window.clone();
        settings_btn.connect_clicked(move |_| {
            settings::present_integrations_dialog(&win_for_settings);
        });

        let this_add = self.clone();
        self.inner.add_btn.connect_clicked(move |_| {
            this_add.open_file_chooser();
        });

        let this_choose = self.clone();
        empty_choose_btn.connect_clicked(move |_| {
            this_choose.open_file_chooser();
        });

        let this_clear = self.clone();
        self.inner.clear_btn.connect_clicked(move |_| {
            if *this_clear.inner.busy.borrow() {
                return;
            }
            this_clear.inner.queue.borrow_mut().clear();
            this_clear.rebuild_list();
        });

        // Any change to the image options updates their summary and the
        // Clean button label.
        let this_convert = self.clone();
        self.inner
            .convert_row
            .connect_enable_expansion_notify(move |_| this_convert.sync_chrome());
        let this_format = self.clone();
        self.inner
            .jpg_toggle
            .connect_toggled(move |_| this_format.sync_chrome());
        let this_quality = self.clone();
        self.inner
            .quality_adj
            .connect_value_changed(move |_| this_quality.sync_chrome());
        let this_max = self.clone();
        self.inner
            .max_dim_switch
            .connect_active_notify(move |_| this_max.sync_chrome());
        let this_max_value = self.clone();
        self.inner
            .max_dim_spin
            .connect_value_changed(move |_| this_max_value.sync_chrome());

        let this_row = self.clone();
        self.inner.list_box.connect_row_activated(move |_, row| {
            let id = usize::try_from(row.index())
                .ok()
                .and_then(|idx| this_row.inner.queue.borrow().items.get(idx).map(|i| i.id));
            if let Some(id) = id {
                this_row.show_metadata(id);
            }
        });

        let this_clean = self.clone();
        self.inner.clean_all_btn.connect_clicked(move |_| {
            this_clean.run_clean_all();
        });

        let this_merge = self.clone();
        self.inner.merge_btn.connect_clicked(move |_| {
            this_merge.run_merge_pdfs();
        });
    }

    fn open_file_chooser(&self) {
        if *self.inner.busy.borrow() {
            return;
        }
        let dialog = gtk4::FileChooserNative::builder()
            .title("Add Photos, Videos or PDFs")
            .transient_for(&self.inner.window)
            .action(gtk4::FileChooserAction::Open)
            .select_multiple(true)
            .accept_label("Add")
            .build();

        let filter = gtk4::FileFilter::new();
        filter.set_name(Some(&format!("Supported files ({SUPPORTED})")));
        for mime in [
            "image/jpeg",
            "image/png",
            "image/webp",
            "image/heic",
            "image/heif",
            "video/mp4",
            "video/quicktime",
            "video/x-m4v",
            "application/pdf",
        ] {
            filter.add_mime_type(mime);
        }
        dialog.add_filter(&filter);

        let all_filter = gtk4::FileFilter::new();
        all_filter.set_name(Some("All files"));
        all_filter.add_pattern("*");
        dialog.add_filter(&all_filter);

        let this = self.clone();
        dialog.connect_response(move |dlg, response| {
            if response == gtk4::ResponseType::Accept {
                let files = dlg.files();
                let mut paths = Vec::new();
                let mut non_local = 0usize;
                for idx in 0..files.n_items() {
                    if let Some(obj) = files.item(idx)
                        && let Ok(file) = obj.downcast::<gio::File>()
                    {
                        if let Some(path) = file.path() {
                            paths.push(path);
                        } else {
                            non_local += 1;
                        }
                    }
                }
                this.add_files(paths, non_local);
            }
            dlg.hide();
            this.inner.file_chooser.borrow_mut().take();
        });

        *self.inner.file_chooser.borrow_mut() = Some(dialog.clone());
        dialog.show();
    }

    pub fn add_files(&self, paths: Vec<PathBuf>, skipped_non_local: usize) {
        let report = self.inner.queue.borrow_mut().add_paths(paths);
        let skipped = report.unsupported + skipped_non_local;

        if skipped > 0 {
            let msg = if skipped == 1 {
                format!("Skipped 1 unsupported file (supported: {SUPPORTED})")
            } else {
                format!("Skipped {skipped} unsupported files (supported: {SUPPORTED})")
            };
            self.show_toast(&msg);
        } else if report.added.is_empty() && report.duplicates > 0 {
            let msg = if report.duplicates == 1 {
                "File is already in the queue".to_string()
            } else {
                format!("{} files are already in the queue", report.duplicates)
            };
            self.show_toast(&msg);
        }

        if report.added.is_empty() {
            return;
        }

        self.rebuild_list();
        self.spawn_metadata_inspection(report.added);
    }

    fn spawn_metadata_inspection(&self, items: Vec<(u64, PathBuf, FileKind)>) {
        let (tx, rx) = async_channel::unbounded::<(u64, FileMetadata)>();
        thread::spawn(move || {
            for (id, path, kind) in items {
                let metadata = inspect_file(&path, kind);
                if tx.send_blocking((id, metadata)).is_err() {
                    break;
                }
            }
        });

        let this = self.clone();
        let win_weak = self.inner.window.downgrade();
        glib::MainContext::default().spawn_local(async move {
            while let Ok((id, metadata)) = rx.recv().await {
                if win_weak.upgrade().is_none() {
                    break;
                }
                if this.inner.queue.borrow_mut().set_metadata(id, metadata) {
                    this.rebuild_list();
                }
            }
        });
    }

    fn selected_convert_format(&self) -> ConvertFormat {
        if self.inner.webp_toggle.is_active() {
            ConvertFormat::Webp
        } else {
            ConvertFormat::Jpg
        }
    }

    /// The conversion Clean applies to images, or `None` when switched off.
    fn conversion(&self) -> Option<Conversion> {
        let inner = &self.inner;
        inner.convert_row.enables_expansion().then(|| Conversion {
            format: self.selected_convert_format(),
            quality: inner.quality_adj.value().round().clamp(1.0, 100.0) as u8,
            max_dimension: inner
                .max_dim_switch
                .is_active()
                .then(|| inner.max_dim_spin.value().round().max(1.0) as u32),
        })
    }

    fn sync_image_options(&self, busy: bool, image_count: usize, has_heic: bool) {
        let inner = &self.inner;
        inner.options_list.set_visible(image_count > 0);
        inner.options_list.set_sensitive(!busy);
        inner
            .quality_row
            .set_visible(self.selected_convert_format() == ConvertFormat::Jpg);
        inner
            .max_dim_spin
            .set_sensitive(inner.max_dim_switch.is_active());
        let summary = match self.conversion() {
            Some(conversion) if has_heic => {
                format!("{}. HEIC photos stay HEIC", conversion.summary())
            }
            Some(conversion) => conversion.summary(),
            None => "Off: images keep their format and quality".to_string(),
        };
        inner.convert_row.set_subtitle(&summary);
    }

    fn sync_chrome(&self) {
        let busy = *self.inner.busy.borrow();
        let queue = self.inner.queue.borrow();
        let total = queue.items.len();
        let pdf_count = queue.pdf_count();
        let image_count = queue.image_count();
        let has_heic = queue.items.iter().any(|item| item.kind == FileKind::Heic);
        drop(queue);

        self.inner
            .stack
            .set_visible_child_name(if total == 0 { "empty" } else { "list" });
        self.inner.bottom_area.set_visible(total > 0);

        let subtitle = match total {
            0 => "100% Offline".to_string(),
            1 => "1 file queued".to_string(),
            n => format!("{n} files queued"),
        };
        self.inner.title_widget.set_subtitle(&subtitle);

        self.inner.add_btn.set_sensitive(!busy);
        self.inner.clear_btn.set_sensitive(!busy && total > 0);
        self.inner.clean_all_btn.set_sensitive(!busy && total > 0);
        let converting = image_count > 0 && self.conversion().is_some();
        self.inner
            .clean_all_btn
            .set_label(&clean_label(total, converting));

        self.inner.merge_btn.set_visible(pdf_count >= 2);
        self.inner.merge_btn.set_sensitive(!busy);
        self.inner
            .merge_btn
            .set_label(&format!("Merge {pdf_count} PDFs"));

        self.sync_image_options(busy, image_count, has_heic);
    }

    fn set_busy(&self, busy: bool, status: Option<&str>) {
        *self.inner.busy.borrow_mut() = busy;
        self.inner.status_box.set_visible(busy);
        self.inner.status_spinner.set_spinning(busy);
        if let Some(text) = status {
            self.inner.status_label.set_label(text);
        }
        self.rebuild_list();
    }

    fn rebuild_list(&self) {
        while let Some(child) = self.inner.list_box.first_child() {
            self.inner.list_box.remove(&child);
        }

        let busy = *self.inner.busy.borrow();
        let snapshot: Vec<QueueItem> = self.inner.queue.borrow().items.clone();
        let pdf_ids: Vec<u64> = snapshot
            .iter()
            .filter(|item| item.kind.is_pdf())
            .map(|item| item.id)
            .collect();
        let show_pdf_reorder = pdf_ids.len() >= 2;

        for item in &snapshot {
            let pdf_pos = if show_pdf_reorder && item.kind.is_pdf() {
                pdf_ids.iter().position(|&pid| pid == item.id)
            } else {
                None
            };
            let row = self.build_file_row(item, pdf_pos, pdf_ids.len(), busy);
            self.inner.list_box.append(&row);
        }

        self.sync_chrome();
    }

    fn build_file_row(
        &self,
        item: &QueueItem,
        pdf_pos: Option<usize>,
        pdf_total: usize,
        busy: bool,
    ) -> gtk4::ListBoxRow {
        let outer = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(8)
            .margin_bottom(8)
            .margin_start(10)
            .margin_end(8)
            .build();

        // Format badge
        let badge = gtk4::Label::builder()
            .label(item.kind.badge_label())
            .valign(gtk4::Align::Center)
            .build();
        badge.add_css_class("format-badge");
        if item.kind.is_pdf() {
            badge.add_css_class("format-badge-pdf");
        }
        outer.append(&badge);

        // Filename + live metadata warning pills
        let info_col = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(4)
            .hexpand(true)
            .valign(gtk4::Align::Center)
            .build();

        let file_name = item
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| item.path.display().to_string());

        let name_label = gtk4::Label::builder()
            .label(&file_name)
            .halign(gtk4::Align::Start)
            .ellipsize(pango::EllipsizeMode::Middle)
            .tooltip_text(item.path.display().to_string())
            .build();
        name_label.add_css_class("heading");
        info_col.append(&name_label);

        let pills = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(4)
            .halign(gtk4::Align::Start)
            .build();

        populate_metadata_pills(&pills, &item.metadata, item.outcome.as_ref());
        info_col.append(&pills);
        outer.append(&info_col);

        let info_btn = gtk4::Button::builder()
            .icon_name("view-reveal-symbolic")
            .valign(gtk4::Align::Center)
            .tooltip_text("Show metadata")
            .build();
        info_btn.add_css_class("flat");
        info_btn.add_css_class("circular");
        let id = item.id;
        let this_info = self.clone();
        info_btn.connect_clicked(move |_| this_info.show_metadata(id));
        outer.append(&info_btn);

        // Up/down PDF reorder controls when 2+ PDFs are queued
        if let Some(pos) = pdf_pos {
            let reorder_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .valign(gtk4::Align::Center)
                .build();
            reorder_box.add_css_class("linked");

            let up_btn = gtk4::Button::builder()
                .icon_name("go-up-symbolic")
                .tooltip_text("Move PDF up in merge order")
                .sensitive(!busy && pos > 0)
                .build();
            up_btn.add_css_class("flat");

            let down_btn = gtk4::Button::builder()
                .icon_name("go-down-symbolic")
                .tooltip_text("Move PDF down in merge order")
                .sensitive(!busy && pos + 1 < pdf_total)
                .build();
            down_btn.add_css_class("flat");

            let id = item.id;
            let this_up = self.clone();
            up_btn.connect_clicked(move |_| {
                if this_up.inner.queue.borrow_mut().move_pdf(id, -1) {
                    this_up.rebuild_list();
                }
            });

            let this_down = self.clone();
            down_btn.connect_clicked(move |_| {
                if this_down.inner.queue.borrow_mut().move_pdf(id, 1) {
                    this_down.rebuild_list();
                }
            });

            reorder_box.append(&up_btn);
            reorder_box.append(&down_btn);
            outer.append(&reorder_box);
        }

        // Remove button
        let remove_btn = gtk4::Button::builder()
            .icon_name("window-close-symbolic")
            .valign(gtk4::Align::Center)
            .tooltip_text("Remove from queue")
            .sensitive(!busy)
            .build();
        remove_btn.add_css_class("flat");
        remove_btn.add_css_class("circular");

        let id = item.id;
        let this_rm = self.clone();
        remove_btn.connect_clicked(move |_| {
            if *this_rm.inner.busy.borrow() {
                return;
            }
            if this_rm.inner.queue.borrow_mut().remove(id) {
                this_rm.rebuild_list();
            }
        });
        outer.append(&remove_btn);

        // Clicking the row opens its metadata, like the info button.
        gtk4::ListBoxRow::builder()
            .activatable(true)
            .selectable(false)
            .tooltip_text("Click to see the metadata in this file")
            .child(&outer)
            .build()
    }

    fn show_metadata(&self, id: u64) {
        let queue = self.inner.queue.borrow();
        let Some(item) = queue.items.iter().find(|item| item.id == id) else {
            return;
        };
        let (path, format) = (item.path.clone(), item.kind.image_format());
        drop(queue);
        metadata::present_metadata_dialog(&self.inner.window, path, format);
    }

    /// Cleans every queued file. With image conversion switched on, images
    /// are also converted (which strips their metadata too); HEIC photos,
    /// videos and PDFs are always cleaned as they are.
    fn run_clean_all(&self) {
        if *self.inner.busy.borrow() {
            return;
        }
        let work: Vec<(u64, PathBuf, bool)> = self
            .inner
            .queue
            .borrow()
            .items
            .iter()
            .map(|item| (item.id, item.path.clone(), item.kind.can_convert()))
            .collect();
        if work.is_empty() {
            return;
        }
        let conversion = self
            .conversion()
            .filter(|_| work.iter().any(|(_, _, can_convert)| *can_convert));

        let status = match &conversion {
            Some(c) => format!(
                "Cleaning {} file(s), converting images to {}…",
                work.len(),
                c.label()
            ),
            None => format!("Cleaning {} file(s)…", work.len()),
        };
        self.set_busy(true, Some(&status));

        let (tx, rx) = async_channel::unbounded::<JobEvent>();
        thread::spawn(move || {
            let mut send = |id, outcome| {
                tx.send_blocking(JobEvent::ItemResult { id, outcome })
                    .is_ok()
            };
            if let Some(toast) = clean_items(work, conversion, &mut send) {
                let _ = tx.send_blocking(JobEvent::Finished { toast });
            }
        });

        self.attach_job_receiver(rx);
    }

    fn run_merge_pdfs(&self) {
        if *self.inner.busy.borrow() {
            return;
        }
        let (pdf_ids, pdf_paths): (Vec<u64>, Vec<PathBuf>) = self
            .inner
            .queue
            .borrow()
            .items
            .iter()
            .filter(|item| item.kind.is_pdf())
            .map(|item| (item.id, item.path.clone()))
            .unzip();
        if pdf_paths.len() < 2 {
            self.show_toast("Queue at least 2 PDFs to merge");
            return;
        }

        let count = pdf_paths.len();
        self.set_busy(true, Some(&format!("Merging {count} PDFs…")));

        let (tx, rx) = async_channel::unbounded::<JobEvent>();
        thread::spawn(move || {
            let options = Options::default();
            // Every source PDF shares the merge's fate: all are marked Saved
            // (and leave the queue) on success, or all keep a Failed pill.
            let (toast, outcome) = match processor::merge(&pdf_paths, &options) {
                Ok(out) => {
                    let name = out
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| out.display().to_string());
                    (
                        format!("Merged {count} PDFs → {name}"),
                        ProcessOutcome::Saved(out),
                    )
                }
                Err(e) => (
                    format!("Merge failed: {e}"),
                    ProcessOutcome::Failed(format!("Merge failed: {e}")),
                ),
            };
            for id in pdf_ids {
                let event = JobEvent::ItemResult {
                    id,
                    outcome: outcome.clone(),
                };
                if tx.send_blocking(event).is_err() {
                    return;
                }
            }
            let _ = tx.send_blocking(JobEvent::Finished { toast });
        });

        self.attach_job_receiver(rx);
    }

    fn attach_job_receiver(&self, rx: async_channel::Receiver<JobEvent>) {
        let this = self.clone();
        let win_weak = self.inner.window.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let mut succeeded: Vec<u64> = Vec::new();
            let mut outputs: Vec<PathBuf> = Vec::new();
            while let Ok(event) = rx.recv().await {
                if win_weak.upgrade().is_none() {
                    return;
                }
                match event {
                    JobEvent::ItemResult { id, outcome } => {
                        if let ProcessOutcome::Saved(out) = &outcome {
                            succeeded.push(id);
                            if !outputs.contains(out) {
                                outputs.push(out.clone());
                            }
                        }
                        if this.inner.queue.borrow_mut().set_outcome(id, outcome) {
                            this.rebuild_list();
                        }
                    }
                    JobEvent::Finished { toast } => {
                        this.finish_job(&succeeded, Some(&toast), &outputs);
                        return;
                    }
                }
            }
            // Worker vanished without a summary (e.g. panicked): still settle
            // whatever completed so the queue never stays stuck.
            if win_weak.upgrade().is_some() {
                this.finish_job(&succeeded, None, &outputs);
            }
        });
    }

    /// Settles a finished job: completed files leave the queue (failed ones
    /// stay with their error pill), the UI leaves the busy state — falling
    /// back to the empty dropzone if nothing remains — and a summary toast
    /// is shown, with an "Open Folder" action when anything was written.
    fn finish_job(&self, succeeded: &[u64], toast: Option<&str>, outputs: &[PathBuf]) {
        self.inner.queue.borrow_mut().remove_ids(succeeded);
        self.set_busy(false, None);
        if let Some(message) = toast {
            let dir = if succeeded.is_empty() {
                None
            } else {
                output_dir_of(outputs)
            };
            self.show_result_toast(message, dir);
        }
    }
}

fn make_pill(label: &str, css_class: &str, tooltip: Option<&str>) -> gtk4::Label {
    let pill = gtk4::Label::builder().label(label).build();
    pill.add_css_class("pill-badge");
    pill.add_css_class(css_class);
    if let Some(tip) = tooltip {
        pill.set_tooltip_text(Some(tip));
    }
    pill
}

fn populate_metadata_pills(
    container: &gtk4::Box,
    metadata: &FileMetadata,
    outcome: Option<&ProcessOutcome>,
) {
    match metadata {
        FileMetadata::Scanning => {
            container.append(&make_pill("Scanning…", "pill-muted", None));
        }
        FileMetadata::Image(info) | FileMetadata::Media(info) => {
            let is_media = matches!(metadata, FileMetadata::Media(_));
            if info.gps {
                container.append(&make_pill(
                    "GPS Found",
                    "pill-danger",
                    Some("Contains GPS location coordinates"),
                ));
            }
            if info.tag_count > 0 {
                let mut details = Vec::new();
                if let Some(make) = &info.make {
                    details.push(format!("Make: {make}"));
                }
                if let Some(model) = &info.model {
                    details.push(format!("Model: {model}"));
                }
                if let Some(dt) = &info.date_time {
                    details.push(format!("Date: {dt}"));
                }
                let tip = (!details.is_empty()).then(|| details.join("\n"));
                let noun = if is_media {
                    plural(info.tag_count, "metadata item", "metadata items")
                } else {
                    plural(info.tag_count, "EXIF tag", "EXIF tags")
                };
                let text = format!("{} {noun}", info.tag_count);
                container.append(&make_pill(&text, "pill-warning", tip.as_deref()));
            } else if !info.gps {
                let text = if is_media { "No metadata" } else { "No EXIF" };
                container.append(&make_pill(text, "pill-success", None));
            }
        }
        FileMetadata::Pdf(info) => {
            let pages_text = format!("{} {}", info.pages, plural(info.pages, "pg", "pgs"));
            container.append(&make_pill(&pages_text, "pill-muted", None));
            if info.encrypted {
                container.append(&make_pill(
                    "Encrypted",
                    "pill-danger",
                    Some("Encrypted PDFs cannot be cleaned"),
                ));
            } else if info.has_metadata {
                container.append(&make_pill(
                    "PDF Metadata",
                    "pill-warning",
                    Some("Contains Info dictionary, XMP metadata, or document ID"),
                ));
            } else {
                container.append(&make_pill("Clean PDF", "pill-success", None));
            }
        }
        FileMetadata::Error(err) => {
            container.append(&make_pill("Unreadable", "pill-muted", Some(err)));
        }
    }

    if let Some(outcome) = outcome {
        match outcome {
            ProcessOutcome::Saved(path) => {
                let tip = format!("Saved: {}", path.display());
                container.append(&make_pill("Saved", "pill-success", Some(&tip)));
            }
            ProcessOutcome::Failed(err) => {
                let tip = format!("Failed: {err}");
                container.append(&make_pill("Failed", "pill-danger", Some(&tip)));
            }
        }
    }
}

fn parse_uri_list(text: &str) -> (Vec<PathBuf>, usize) {
    let mut paths = Vec::new();
    let mut skipped_non_local = 0usize;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains("://") {
            let file = gio::File::for_uri(line);
            if let Some(path) = file.path() {
                paths.push(path);
            } else {
                skipped_non_local += 1;
            }
        } else if line.starts_with('/') {
            paths.push(PathBuf::from(line));
        } else {
            skipped_non_local += 1;
        }
    }
    (paths, skipped_non_local)
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exif::{Field, In, Tag, Value, experimental::Writer};
    use img_parts::{ImageEXIF, jpeg::Jpeg};
    use lopdf::{Object, Stream, dictionary};
    use std::io::Cursor;

    fn sample_jpeg_with_gps() -> Vec<u8> {
        let mut raw = Cursor::new(Vec::new());
        let mut img = image::RgbImage::new(64, 48);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8]);
        }
        DynamicImage::ImageRgb8(img)
            .write_to(&mut raw, ImageFormat::Jpeg)
            .unwrap();
        let mut jpeg = Jpeg::from_bytes(raw.into_inner().into()).unwrap();
        let mut writer = Writer::new();
        let gps_ref = Field {
            tag: Tag::GPSLatitudeRef,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"N".to_vec()]),
        };
        writer.push_field(&gps_ref);
        let mut tiff = Cursor::new(Vec::new());
        writer.write(&mut tiff, true).unwrap();
        jpeg.set_exif(Some(tiff.into_inner().into()));
        jpeg.encoder().bytes().to_vec()
    }

    #[test]
    fn queue_filters_supported_types_and_deduplicates_canonical_paths() {
        let dir = tempfile::tempdir().unwrap();
        let jpg = dir.path().join("Photo.JPG");
        let pdf = dir.path().join("doc.pdf");
        let txt = dir.path().join("notes.txt");
        let sub = dir.path().join("folder.jpg");
        fs::write(&jpg, b"x").unwrap();
        fs::write(&pdf, b"x").unwrap();
        fs::write(&txt, b"x").unwrap();
        fs::create_dir(&sub).unwrap();

        let alias = dir.path().join(".").join("Photo.JPG");
        let mut queue = QueueModel::default();
        let report = queue.add_paths(vec![jpg, alias, pdf, txt, sub]);
        assert_eq!(report.added.len(), 2);
        assert_eq!(report.duplicates, 1);
        assert_eq!(report.unsupported, 2);
        assert_eq!(queue.items.len(), 2);
        assert_eq!(queue.image_count(), 1);
        assert_eq!(queue.pdf_count(), 1);
    }

    #[test]
    fn queue_reorders_pdfs_even_when_interleaved_with_images() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("a.pdf");
        let img = dir.path().join("pic.png");
        let p2 = dir.path().join("b.pdf");
        let p3 = dir.path().join("c.pdf");
        for p in [&p1, &img, &p2, &p3] {
            fs::write(p, b"x").unwrap();
        }

        let mut queue = QueueModel::default();
        let report = queue.add_paths(vec![p1, img, p2, p3]);
        let id_a = report.added[0].0;
        let id_b = report.added[2].0;
        let id_c = report.added[3].0;

        assert!(!queue.move_pdf(id_a, -1));
        assert!(!queue.move_pdf(id_c, 1));
        assert!(queue.move_pdf(id_b, -1));
        let pdf_order: Vec<u64> = queue
            .items
            .iter()
            .filter(|i| i.kind.is_pdf())
            .map(|i| i.id)
            .collect();
        assert_eq!(pdf_order, vec![id_b, id_a, id_c]);
    }

    #[test]
    fn queue_remove_ids_drops_only_completed_items() {
        let dir = tempfile::tempdir().unwrap();
        let ok_img = dir.path().join("ok.jpg");
        let bad_img = dir.path().join("bad.png");
        let p1 = dir.path().join("a.pdf");
        let p2 = dir.path().join("b.pdf");
        for p in [&ok_img, &bad_img, &p1, &p2] {
            fs::write(p, b"x").unwrap();
        }
        let mut queue = QueueModel::default();
        let ids: Vec<u64> = queue
            .add_paths(vec![ok_img, bad_img, p1, p2])
            .added
            .iter()
            .map(|(id, _, _)| *id)
            .collect();
        queue.set_outcome(ids[1], ProcessOutcome::Failed("boom".into()));

        // Merge success removes only the merged PDFs; images stay put.
        assert_eq!(queue.remove_ids(&[ids[2], ids[3]]), 2);
        assert_eq!(queue.pdf_count(), 0);
        assert_eq!(queue.image_count(), 2);

        // Batch success removes the cleaned file; the failure remains.
        assert_eq!(queue.remove_ids(&[ids[0]]), 1);
        assert_eq!(queue.items.len(), 1);
        assert_eq!(queue.items[0].id, ids[1]);
        assert!(matches!(queue.items[0].outcome, Some(ProcessOutcome::Failed(_))));

        assert_eq!(queue.remove_ids(&[ids[1]]), 1);
        assert!(queue.items.is_empty());
        assert_eq!(queue.remove_ids(&[ids[1]]), 0);
    }

    #[test]
    fn output_dir_uses_parent_of_first_output() {
        let outs = vec![PathBuf::from("/a/b/x_clean.jpg"), PathBuf::from("/c/y.jpg")];
        assert_eq!(output_dir_of(&outs), Some(PathBuf::from("/a/b")));
        assert_eq!(output_dir_of(&[PathBuf::from("rel.jpg")]), None);
        assert_eq!(output_dir_of(&[]), None);
    }

    #[test]
    fn jpeg_quality_conversion_strips_metadata_resizes_and_avoids_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("shot.jpg");
        let bytes = sample_jpeg_with_gps();
        fs::write(&src, &bytes).unwrap();

        let high_q = convert_jpeg_with_quality(&src, 95, Some(32)).unwrap();
        let low_q = convert_jpeg_with_quality(&src, 20, Some(32)).unwrap();
        assert_eq!(high_q.file_name().unwrap(), "shot_clean.jpg");
        assert_eq!(low_q.file_name().unwrap(), "shot_clean_1.jpg");

        let high_bytes = fs::read(&high_q).unwrap();
        let low_bytes = fs::read(&low_q).unwrap();
        assert!(low_bytes.len() < high_bytes.len());

        let meta = processor::image_clean::inspect(&high_bytes).unwrap();
        assert!(!meta.gps);
        assert_eq!(meta.tag_count, 0);

        let decoded = image::load_from_memory(&high_bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (32, 24));
        assert_eq!(fs::read(&src).unwrap(), bytes);
    }

    #[test]
    fn jpeg_conversion_rejects_fifos_and_keeps_source_permissions() {
        use rustix::fs::{CWD, FileType, Mode, mknodat};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.jpg");
        mknodat(CWD, &fifo, FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
        // Would block forever in open(2) before the fix.
        assert!(convert_jpeg_with_quality(&fifo, 80, None).is_err());
        assert!(matches!(inspect_file(&fifo, FileKind::Jpg), FileMetadata::Error(_)));

        let src = dir.path().join("shared.jpg");
        fs::write(&src, sample_jpeg_with_gps()).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o644)).unwrap();
        let out = convert_jpeg_with_quality(&src, 80, None).unwrap();
        assert_eq!(fs::metadata(out).unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    fn inspect_pdf_reports_pages_and_metadata_presence() {
        let mut doc = Document::with_version("1.5");
        let info = doc.add_object(dictionary! { "Author" => Object::string_literal("Alice") });
        doc.trailer.set("Info", info);
        let xmp = doc.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<xmp/>".to_vec(),
        ));
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages });
        doc.objects.insert(
            pages,
            dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => vec![page.into()] }.into(),
        );
        let catalog =
            doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages, "Metadata" => xmp });
        doc.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        match inspect_pdf(&bytes) {
            FileMetadata::Pdf(summary) => {
                assert_eq!(summary.pages, 1);
                assert!(summary.has_metadata);
                assert!(!summary.encrypted);
            }
            other => panic!("expected PDF metadata summary, got {other:?}"),
        }
    }

    #[test]
    fn parse_uri_list_handles_file_uris_comments_and_non_local_entries() {
        let input = "# comment\r\nfile:///tmp/my%20photo.jpg\r\nfile:///tmp/doc.pdf\nhttps://example.com/a.jpg\n\n";
        let (paths, skipped) = parse_uri_list(input);
        assert_eq!(
            paths,
            vec![PathBuf::from("/tmp/my photo.jpg"), PathBuf::from("/tmp/doc.pdf")]
        );
        assert_eq!(skipped, 1);
    }

    #[test]
    fn clean_button_label_counts_files_and_mentions_conversion() {
        assert_eq!(clean_label(0, true), "Clean");
        assert_eq!(clean_label(1, false), "Clean 1 File");
        assert_eq!(clean_label(5, false), "Clean 5 Files");
        assert_eq!(clean_label(3, true), "Clean & Convert 3 Files");
    }

    #[test]
    fn conversion_summary_describes_format_quality_and_size_limit() {
        let jpg = Conversion {
            format: ConvertFormat::Jpg,
            quality: 85,
            max_dimension: None,
        };
        assert_eq!(jpg.summary(), "To JPG, quality 85");
        assert_eq!(jpg.label(), "JPG (Q85)");
        let webp = Conversion {
            format: ConvertFormat::Webp,
            max_dimension: Some(1920),
            ..jpg
        };
        assert_eq!(webp.summary(), "To lossless WebP, max 1920 px");
        assert_eq!(webp.label(), "WebP");
    }

    #[test]
    fn phone_formats_are_queued_but_not_converted() {
        for (name, kind) in [
            ("IMG_1.HEIC", FileKind::Heic),
            ("a.heif", FileKind::Heic),
            ("IMG_1.MOV", FileKind::Video),
            ("a.mp4", FileKind::Video),
            ("a.m4v", FileKind::Video),
        ] {
            assert_eq!(FileKind::from_path(Path::new(name)), Some(kind));
            assert!(!kind.can_convert() && !kind.is_pdf());
        }
    }

    #[test]
    fn mislabelled_photo_is_inspected_by_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("IMG_1.HEIC");
        fs::write(&path, sample_jpeg_with_gps()).unwrap();
        match inspect_file(&path, FileKind::Heic) {
            FileMetadata::Image(info) => assert!(info.gps),
            other => panic!("expected image metadata, got {other:?}"),
        }
        fs::write(&path, b"not a photo").unwrap();
        assert!(matches!(inspect_file(&path, FileKind::Heic), FileMetadata::Error(_)));
    }

    #[test]
    fn clean_converts_images_and_cleans_pdfs_in_one_job() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("photo.png");
        DynamicImage::new_rgb8(30, 20).save(&photo).unwrap();
        let doc = dir.path().join("doc.pdf");
        let mut pdf = Document::with_version("1.5");
        let pages = pdf.new_object_id();
        let page = pdf.add_object(lopdf::dictionary! { "Type" => "Page", "Parent" => pages });
        pdf.objects.insert(
            pages,
            lopdf::dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => vec![page.into()] }
                .into(),
        );
        let catalog = pdf.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => pages });
        pdf.trailer.set("Root", catalog);
        pdf.save(&doc).unwrap();
        let work = vec![(1, photo.clone(), true), (2, doc.clone(), false)];

        let mut outcomes = Vec::new();
        let conversion = Conversion {
            format: ConvertFormat::Jpg,
            quality: 80,
            max_dimension: Some(15),
        };
        let toast = clean_items(work.clone(), Some(conversion), &mut |id, outcome| {
            outcomes.push((id, outcome));
            true
        })
        .unwrap();
        assert_eq!(toast, "Cleaned 2 files · images saved as JPG");
        outcomes.sort_by_key(|(id, _)| *id);
        let [(1, ProcessOutcome::Saved(jpg)), (2, ProcessOutcome::Saved(clean_pdf))] =
            outcomes.as_slice()
        else {
            panic!("unexpected outcomes: {outcomes:?}");
        };
        assert_eq!(jpg, &dir.path().join("photo_clean.jpg"));
        assert_eq!(image::image_dimensions(jpg).unwrap(), (15, 10));
        assert_eq!(clean_pdf, &dir.path().join("doc_clean.pdf"));

        // Switched off, images are cleaned in their own format.
        let toast = clean_items(work, None, &mut |_, _| true).unwrap();
        assert_eq!(toast, "Cleaned 2 files");
        assert!(dir.path().join("photo_clean.png").exists());

        // A closed window stops the job without a summary.
        let photo_only = vec![(1, photo, true)];
        assert!(clean_items(photo_only, None, &mut |_, _| false).is_none());
    }
}
