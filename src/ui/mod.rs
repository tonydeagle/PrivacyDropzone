pub mod settings;
pub mod window;

use std::{
    cell::RefCell,
    env,
    ffi::OsString,
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
};

use gtk4::{gdk, gio, prelude::*};
use libadwaita as adw;

pub const APP_ID: &str = "io.github.tonydeagle.PrivacyDropzone";

const APP_CSS: &str = r#"
.dropzone-active {
    background-color: alpha(@accent_bg_color, 0.12);
    outline: 2px dashed @accent_color;
    outline-offset: -6px;
}

.drop-empty-card {
    border: 2px dashed alpha(@window_fg_color, 0.22);
    border-radius: 14px;
    padding: 28px 20px;
    margin: 14px;
    background-color: alpha(@card_bg_color, 0.45);
}

.format-badge {
    font-size: 10px;
    font-weight: 800;
    letter-spacing: 0.4px;
    padding: 2px 7px;
    border-radius: 6px;
    background-color: alpha(@accent_bg_color, 0.16);
    color: @accent_color;
}

.format-badge-pdf {
    background-color: alpha(@error_color, 0.14);
    color: @error_color;
}

.pill-badge {
    font-size: 11px;
    font-weight: 600;
    padding: 1px 8px;
    border-radius: 999px;
}

.pill-danger {
    background-color: alpha(@error_color, 0.16);
    color: @error_color;
}

.pill-warning {
    background-color: alpha(@warning_color, 0.18);
    color: @warning_color;
}

.pill-success {
    background-color: alpha(@success_color, 0.16);
    color: @success_color;
}

.pill-muted {
    background-color: alpha(@window_fg_color, 0.08);
    color: alpha(@window_fg_color, 0.72);
}

.convert-panel {
    background-color: alpha(@card_bg_color, 0.7);
    border: 1px solid alpha(@window_fg_color, 0.10);
    border-radius: 10px;
    padding: 8px 10px;
}
"#;

/// libadwaita 1.6+ derives `@accent_color` from an accent set in a separate
/// stylesheet, so in app CSS it resolves to black; those versions provide the
/// `--accent-color` variable instead. Older versions only have the named color.
fn app_css(adw_minor: u32) -> String {
    if adw_minor >= 6 {
        APP_CSS.replace("@accent_color", "var(--accent-color)")
    } else {
        APP_CSS.to_owned()
    }
}

fn load_css() {
    let provider = gtk4::CssProvider::new();
    provider.load_from_data(&app_css(adw::minor_version()));
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn build_app_args(program: OsString, initial_files: Vec<PathBuf>) -> Vec<OsString> {
    let mut args = Vec::with_capacity(initial_files.len() + 2);
    args.push(program);
    if !initial_files.is_empty() {
        let cwd = env::current_dir().ok();
        args.push(OsString::from("--"));
        for path in initial_files {
            let resolved = if path.is_absolute() {
                path
            } else if let Some(ref dir) = cwd {
                dir.join(path)
            } else {
                path
            };
            args.push(resolved.into_os_string());
        }
    }
    args
}

fn ensure_window(
    app: &adw::Application,
    slot: &Rc<RefCell<Option<window::DropzoneWindow>>>,
) -> window::DropzoneWindow {
    if let Some(existing) = slot.borrow().as_ref() {
        return existing.clone();
    }
    let created = window::DropzoneWindow::new(app);
    let slot_on_destroy = Rc::clone(slot);
    created.window().connect_destroy(move |_| {
        *slot_on_destroy.borrow_mut() = None;
    });
    *slot.borrow_mut() = Some(created.clone());
    created
}

pub fn run(initial_files: Vec<PathBuf>) -> ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    app.connect_startup(|_| {
        gtk4::Window::set_default_icon_name(APP_ID);
        load_css();
    });

    let window_slot: Rc<RefCell<Option<window::DropzoneWindow>>> = Rc::new(RefCell::new(None));

    let slot_activate = Rc::clone(&window_slot);
    app.connect_activate(move |app| {
        let win = ensure_window(app, &slot_activate);
        win.present();
    });

    let slot_open = Rc::clone(&window_slot);
    app.connect_open(move |app, files, _hint| {
        let win = ensure_window(app, &slot_open);
        let mut paths = Vec::with_capacity(files.len());
        let mut skipped_non_local = 0usize;
        for file in files {
            if let Some(path) = file.path() {
                paths.push(path);
            } else {
                skipped_non_local += 1;
            }
        }
        win.add_files(paths, skipped_non_local);
        win.present();
    });

    let program = env::args_os()
        .next()
        .unwrap_or_else(|| OsString::from("privacy-dropzone"));
    let args = build_app_args(program, initial_files);
    let code = app.run_with_args_os(&args);
    code.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accent_color_uses_css_variable_on_current_libadwaita() {
        assert!(app_css(5).contains("@accent_color"));
        let css = app_css(10);
        assert!(!css.contains("@accent_color"));
        assert!(css.contains("var(--accent-color)"));
        assert!(css.contains("@accent_bg_color"));
    }

    #[test]
    fn build_app_args_preserves_end_of_options_for_dash_filenames() {
        let args = build_app_args(
            OsString::from("privacy-dropzone"),
            vec![PathBuf::from("-photo.jpg")],
        );
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], OsString::from("privacy-dropzone"));
        assert_eq!(args[1], OsString::from("--"));
        let resolved = PathBuf::from(&args[2]);
        assert!(resolved.is_absolute());
        assert_eq!(resolved.file_name().unwrap(), "-photo.jpg");
    }

    #[test]
    fn build_app_args_without_files_omits_separator() {
        let args = build_app_args(OsString::from("privacy-dropzone"), vec![]);
        assert_eq!(args, vec![OsString::from("privacy-dropzone")]);
    }
}
