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
use libadwaita::{self as adw, prelude::AdwApplicationWindowExt};
use lopdf::Document;

use crate::{
    processor::{self, MetadataSummary, Options},
    ui::settings,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Jpg,
    Png,
    Webp,
    Pdf,
}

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
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }

    fn badge_label(self) -> &'static str {
        match self {
            Self::Jpg => "JPG",
            Self::Png => "PNG",
            Self::Webp => "WEBP",
            Self::Pdf => "PDF",
        }
    }

    fn is_pdf(self) -> bool {
        self == Self::Pdf
    }

    fn is_image(self) -> bool {
        !self.is_pdf()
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
            .filter(|item| item.kind.is_image())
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
    let bytes = match processor::read_regular(path) {
        Ok(b) => b,
        Err(e) => return FileMetadata::Error(e.to_string()),
    };
    match kind {
        FileKind::Jpg | FileKind::Png | FileKind::Webp => {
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
    let pages = doc.get_pages().len();
    FileMetadata::Pdf(PdfMetadataSummary {
        pages,
        has_metadata: has_info || has_id || has_xmp,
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
    convert_btn: gtk4::Button,
    merge_btn: gtk4::Button,
    jpg_toggle: gtk4::ToggleButton,
    webp_toggle: gtk4::ToggleButton,
    quality_adj: gtk4::Adjustment,
    quality_scale: gtk4::Scale,
    quality_spin: gtk4::SpinButton,
    max_dim_check: gtk4::CheckButton,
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
            .label("JPEG, PNG, WebP, or PDF — stripped locally without overwriting originals")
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

        // Convert & Compress controls panel
        let convert_panel = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .build();
        convert_panel.add_css_class("convert-panel");

        let format_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .build();

        let format_group = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .build();
        format_group.add_css_class("linked");

        let jpg_toggle = gtk4::ToggleButton::builder()
            .label("JPG")
            .active(true)
            .tooltip_text("Convert images to JPEG")
            .build();
        let webp_toggle = gtk4::ToggleButton::builder()
            .label("WebP")
            .group(&jpg_toggle)
            .tooltip_text("Convert images to lossless WebP")
            .build();
        format_group.append(&jpg_toggle);
        format_group.append(&webp_toggle);

        let quality_label = gtk4::Label::builder().label("Quality").build();
        quality_label.add_css_class("caption");

        let quality_adj = gtk4::Adjustment::new(85.0, 1.0, 100.0, 1.0, 10.0, 0.0);
        let quality_scale = gtk4::Scale::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .adjustment(&quality_adj)
            .draw_value(false)
            .hexpand(true)
            .tooltip_text("JPEG output quality (1–100)")
            .build();
        let quality_spin = gtk4::SpinButton::builder()
            .adjustment(&quality_adj)
            .digits(0)
            .width_chars(3)
            .tooltip_text("JPEG output quality (1–100)")
            .build();

        format_row.append(&format_group);
        format_row.append(&quality_label);
        format_row.append(&quality_scale);
        format_row.append(&quality_spin);

        let resize_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .build();

        let max_dim_check = gtk4::CheckButton::builder()
            .label("Max px")
            .tooltip_text("Resize images to fit inside this square without upscaling")
            .build();
        let max_dim_adj = gtk4::Adjustment::new(1920.0, 64.0, 16384.0, 64.0, 256.0, 0.0);
        let max_dim_spin = gtk4::SpinButton::builder()
            .adjustment(&max_dim_adj)
            .digits(0)
            .width_chars(5)
            .sensitive(false)
            .tooltip_text("Maximum width or height in pixels")
            .build();

        let convert_btn = gtk4::Button::builder()
            .label("Convert & Compress")
            .hexpand(true)
            .sensitive(false)
            .build();

        resize_row.append(&max_dim_check);
        resize_row.append(&max_dim_spin);
        resize_row.append(&convert_btn);

        convert_panel.append(&format_row);
        convert_panel.append(&resize_row);

        // Primary one-click actions row
        let actions_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .homogeneous(true)
            .build();

        let clean_all_btn = gtk4::Button::builder()
            .label("Clean All")
            .sensitive(false)
            .build();
        clean_all_btn.add_css_class("suggested-action");

        let merge_btn = gtk4::Button::builder()
            .label("Merge PDFs")
            .sensitive(false)
            .tooltip_text("Queue 2 or more PDFs to merge them in order")
            .build();

        actions_row.append(&clean_all_btn);
        actions_row.append(&merge_btn);

        let bottom_dock = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .margin_top(8)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        bottom_dock.append(&convert_panel);
        bottom_dock.append(&actions_row);

        let content_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .build();
        content_box.append(&stack);
        content_box.append(&status_box);
        content_box.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        content_box.append(&bottom_dock);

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
                convert_btn,
                merge_btn,
                jpg_toggle,
                webp_toggle,
                quality_adj,
                quality_scale,
                quality_spin,
                max_dim_check,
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

        let this_format = self.clone();
        self.inner.jpg_toggle.connect_toggled(move |_| {
            this_format.sync_convert_sensitivity();
        });

        let this_webp = self.clone();
        self.inner.webp_toggle.connect_toggled(move |_| {
            this_webp.sync_convert_sensitivity();
        });

        let this_max = self.clone();
        self.inner.max_dim_check.connect_toggled(move |_| {
            this_max.sync_convert_sensitivity();
        });

        let this_clean = self.clone();
        self.inner.clean_all_btn.connect_clicked(move |_| {
            this_clean.run_clean_all();
        });

        let this_convert = self.clone();
        self.inner.convert_btn.connect_clicked(move |_| {
            this_convert.run_convert_and_compress();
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
            .title("Add Images or PDFs")
            .transient_for(&self.inner.window)
            .action(gtk4::FileChooserAction::Open)
            .select_multiple(true)
            .accept_label("Add")
            .build();

        let filter = gtk4::FileFilter::new();
        filter.set_name(Some("Supported files (JPG, PNG, WebP, PDF)"));
        for mime in ["image/jpeg", "image/png", "image/webp", "application/pdf"] {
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
                "Skipped 1 unsupported file (supported: JPG, PNG, WebP, PDF)".to_string()
            } else {
                format!("Skipped {skipped} unsupported files (supported: JPG, PNG, WebP, PDF)")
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

    fn sync_convert_sensitivity(&self) {
        let busy = *self.inner.busy.borrow();
        let image_count = self.inner.queue.borrow().image_count();
        let is_jpg = self.selected_convert_format() == ConvertFormat::Jpg;

        self.inner.jpg_toggle.set_sensitive(!busy);
        self.inner.webp_toggle.set_sensitive(!busy);

        let quality_enabled = !busy && is_jpg;
        self.inner.quality_scale.set_sensitive(quality_enabled);
        self.inner.quality_spin.set_sensitive(quality_enabled);
        let quality_tip = if is_jpg {
            "JPEG output quality (1–100)"
        } else {
            "WebP output is lossless; quality applies to JPEG"
        };
        self.inner.quality_scale.set_tooltip_text(Some(quality_tip));
        self.inner.quality_spin.set_tooltip_text(Some(quality_tip));

        self.inner.max_dim_check.set_sensitive(!busy);
        self.inner
            .max_dim_spin
            .set_sensitive(!busy && self.inner.max_dim_check.is_active());

        self.inner
            .convert_btn
            .set_sensitive(!busy && image_count > 0);
        if image_count > 0 {
            let fmt = if is_jpg { "JPG" } else { "WebP" };
            self.inner
                .convert_btn
                .set_label(&format!("Convert to {fmt}"));
        } else {
            self.inner.convert_btn.set_label("Convert & Compress");
        }
    }

    fn sync_chrome(&self) {
        let busy = *self.inner.busy.borrow();
        let queue = self.inner.queue.borrow();
        let total = queue.items.len();
        let pdf_count = queue.pdf_count();
        drop(queue);

        self.inner
            .stack
            .set_visible_child_name(if total == 0 { "empty" } else { "list" });

        let subtitle = match total {
            0 => "100% Offline".to_string(),
            1 => "1 file queued".to_string(),
            n => format!("{n} files queued"),
        };
        self.inner.title_widget.set_subtitle(&subtitle);

        self.inner.add_btn.set_sensitive(!busy);
        self.inner.clear_btn.set_sensitive(!busy && total > 0);
        self.inner.clean_all_btn.set_sensitive(!busy && total > 0);
        self.inner.clean_all_btn.set_label(&if total > 0 {
            format!("Clean All ({total})")
        } else {
            "Clean All".to_string()
        });

        self.inner.merge_btn.set_sensitive(!busy && pdf_count >= 2);
        self.inner.merge_btn.set_label(&if pdf_count >= 2 {
            format!("Merge {pdf_count} PDFs")
        } else {
            "Merge PDFs".to_string()
        });

        self.sync_convert_sensitivity();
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

        gtk4::ListBoxRow::builder()
            .activatable(false)
            .selectable(false)
            .child(&outer)
            .build()
    }

    fn run_clean_all(&self) {
        if *self.inner.busy.borrow() {
            return;
        }
        let work: Vec<(u64, PathBuf)> = self
            .inner
            .queue
            .borrow()
            .items
            .iter()
            .map(|item| (item.id, item.path.clone()))
            .collect();
        if work.is_empty() {
            return;
        }

        self.set_busy(true, Some(&format!("Cleaning {} file(s)…", work.len())));

        let (tx, rx) = async_channel::unbounded::<JobEvent>();
        thread::spawn(move || {
            let paths: Vec<PathBuf> = work.iter().map(|(_, p)| p.clone()).collect();
            let options = Options::default();
            let mut cleaned = 0usize;
            let mut failed = 0usize;
            for ((id, _), (_, result)) in work.iter().zip(processor::batch(&paths, &options)) {
                let outcome = match result {
                    Ok(out) => {
                        cleaned += 1;
                        ProcessOutcome::Saved(out)
                    }
                    Err(e) => {
                        failed += 1;
                        ProcessOutcome::Failed(e.to_string())
                    }
                };
                if tx
                    .send_blocking(JobEvent::ItemResult { id: *id, outcome })
                    .is_err()
                {
                    return;
                }
            }
            let toast = if failed == 0 {
                format!("Cleaned {cleaned} {}", plural(cleaned, "file", "files"))
            } else if cleaned == 0 {
                format!("Failed to clean {failed} {}", plural(failed, "file", "files"))
            } else {
                format!("Cleaned {cleaned}, {failed} failed")
            };
            let _ = tx.send_blocking(JobEvent::Finished { toast });
        });

        self.attach_job_receiver(rx);
    }

    fn run_convert_and_compress(&self) {
        if *self.inner.busy.borrow() {
            return;
        }
        let work: Vec<(u64, PathBuf)> = self
            .inner
            .queue
            .borrow()
            .items
            .iter()
            .filter(|item| item.kind.is_image())
            .map(|item| (item.id, item.path.clone()))
            .collect();
        if work.is_empty() {
            self.show_toast("No images queued to convert");
            return;
        }

        let format = self.selected_convert_format();
        let quality = self.inner.quality_adj.value().round().clamp(1.0, 100.0) as u8;
        let max_dimension = self
            .inner
            .max_dim_check
            .is_active()
            .then(|| self.inner.max_dim_spin.value().round().max(1.0) as u32);

        let fmt_label = match format {
            ConvertFormat::Jpg => format!("JPG (Q{quality})"),
            ConvertFormat::Webp => "WebP".to_string(),
        };
        self.set_busy(
            true,
            Some(&format!("Converting {} image(s) to {fmt_label}…", work.len())),
        );

        let (tx, rx) = async_channel::unbounded::<JobEvent>();
        thread::spawn(move || {
            let mut converted = 0usize;
            let mut failed = 0usize;

            match format {
                ConvertFormat::Jpg => {
                    for (id, path) in &work {
                        let outcome = match convert_jpeg_with_quality(path, quality, max_dimension) {
                            Ok(out) => {
                                converted += 1;
                                ProcessOutcome::Saved(out)
                            }
                            Err(err) => {
                                failed += 1;
                                ProcessOutcome::Failed(err)
                            }
                        };
                        if tx
                            .send_blocking(JobEvent::ItemResult { id: *id, outcome })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                ConvertFormat::Webp => {
                    let paths: Vec<PathBuf> = work.iter().map(|(_, p)| p.clone()).collect();
                    let options = Options {
                        format: Some(ImageFormat::WebP),
                        max_dimension,
                        ..Options::default()
                    };
                    for ((id, _), (_, result)) in work.iter().zip(processor::batch(&paths, &options))
                    {
                        let outcome = match result {
                            Ok(out) => {
                                converted += 1;
                                ProcessOutcome::Saved(out)
                            }
                            Err(e) => {
                                failed += 1;
                                ProcessOutcome::Failed(e.to_string())
                            }
                        };
                        if tx
                            .send_blocking(JobEvent::ItemResult { id: *id, outcome })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }

            let toast = if failed == 0 {
                format!(
                    "Converted {converted} {} to {fmt_label}",
                    plural(converted, "image", "images")
                )
            } else if converted == 0 {
                format!(
                    "Failed to convert {failed} {}",
                    plural(failed, "image", "images")
                )
            } else {
                format!("Converted {converted} to {fmt_label}, {failed} failed")
            };
            let _ = tx.send_blocking(JobEvent::Finished { toast });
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
        FileMetadata::Image(info) => {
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
                let text = format!(
                    "{} EXIF {}",
                    info.tag_count,
                    plural(info.tag_count, "tag", "tags")
                );
                container.append(&make_pill(&text, "pill-warning", tip.as_deref()));
            } else if !info.gps {
                container.append(&make_pill("No EXIF", "pill-success", None));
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
}
