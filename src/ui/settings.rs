use std::{cell::Cell, rc::Rc, sync::Arc, thread};

use gtk4::{glib, prelude::*};
use libadwaita::{self as adw, prelude::*};

use crate::integrations::{
    self, FileManager,
    desktop::{Desktop, Integration},
};

struct IntegrationMeta {
    integration: Integration,
    title: &'static str,
    subtitle: &'static str,
}

fn app_meta() -> IntegrationMeta {
    IntegrationMeta {
        integration: Integration::Application,
        title: "Universal XDG Application Entry",
        subtitle: "Adds Privacy Dropzone to your launcher and Open With menu",
    }
}

fn manager_meta(manager: FileManager) -> IntegrationMeta {
    match manager {
        FileManager::Dolphin => IntegrationMeta {
            integration: Integration::Manager(FileManager::Dolphin),
            title: "KDE Dolphin",
            subtitle: "Service menu: Open in Privacy Dropzone & Quick Clean",
        },
        FileManager::Nautilus => IntegrationMeta {
            integration: Integration::Manager(FileManager::Nautilus),
            title: "GNOME Files (Nautilus)",
            subtitle: "Scripts menu: Privacy Dropzone - Quick Clean",
        },
        FileManager::Nemo => IntegrationMeta {
            integration: Integration::Manager(FileManager::Nemo),
            title: "Cinnamon Nemo",
            subtitle: "Context menu action: Quick Clean (Strip Metadata)",
        },
        FileManager::Thunar => IntegrationMeta {
            integration: Integration::Manager(FileManager::Thunar),
            title: "Xfce Thunar",
            subtitle: "Custom action in uca.xml (automatic uca.xml.bak backup)",
        },
    }
}

struct LoadedRow {
    meta: IntegrationMeta,
    status: Result<bool, String>,
}

struct LoadedIntegrations {
    desktop: Result<Arc<Desktop>, String>,
    app_row: LoadedRow,
    manager_rows: Vec<LoadedRow>,
}

fn load_integrations() -> LoadedIntegrations {
    let managers = integrations::detect_file_managers();
    match Desktop::for_user() {
        Ok(desktop) => {
            let desktop = Arc::new(desktop);
            let app = app_meta();
            let app_status = desktop
                .is_installed(app.integration)
                .map_err(|e| e.to_string());
            let manager_rows = managers
                .into_iter()
                .map(|manager| {
                    let meta = manager_meta(manager);
                    let status = desktop
                        .is_installed(meta.integration)
                        .map_err(|e| e.to_string());
                    LoadedRow { meta, status }
                })
                .collect();
            LoadedIntegrations {
                desktop: Ok(desktop),
                app_row: LoadedRow {
                    meta: app,
                    status: app_status,
                },
                manager_rows,
            }
        }
        Err(err) => {
            let msg = err.to_string();
            LoadedIntegrations {
                desktop: Err(msg.clone()),
                app_row: LoadedRow {
                    meta: app_meta(),
                    status: Err(msg.clone()),
                },
                manager_rows: managers
                    .into_iter()
                    .map(|manager| LoadedRow {
                        meta: manager_meta(manager),
                        status: Err(msg.clone()),
                    })
                    .collect(),
            }
        }
    }
}

fn build_integration_row(
    prefs: &adw::PreferencesWindow,
    desktop: Option<Arc<Desktop>>,
    loaded: LoadedRow,
) -> adw::ActionRow {
    let subtitle = match &loaded.status {
        Ok(_) => loaded.meta.subtitle.to_string(),
        Err(err) => format!("{} ({})", loaded.meta.subtitle, err),
    };

    // Row subtitles are parsed as Pango markup; ours are plain text that can
    // contain "&" or error messages with arbitrary file paths.
    let row = adw::ActionRow::builder()
        .title(loaded.meta.title)
        .subtitle(gtk4::glib::markup_escape_text(&subtitle).as_str())
        .build();

    let switch = gtk4::Switch::builder()
        .valign(gtk4::Align::Center)
        .build();

    match loaded.status {
        Ok(installed) => {
            switch.set_active(installed);
            switch.set_state(installed);
        }
        Err(ref err) => {
            switch.set_active(false);
            switch.set_state(false);
            switch.set_sensitive(false);
            row.set_tooltip_text(Some(err));
        }
    }

    if let Some(desktop) = desktop {
        let integration = loaded.meta.integration;
        let title = loaded.meta.title;
        let prefs_weak = prefs.downgrade();
        let reverting = Rc::new(Cell::new(false));

        switch.connect_state_set(move |sw, desired| {
            if reverting.get() {
                return glib::Propagation::Proceed;
            }
            sw.set_sensitive(false);

            let (tx, rx) = async_channel::bounded::<Result<(), String>>(1);
            let desktop_worker = Arc::clone(&desktop);
            thread::spawn(move || {
                let res = if desired {
                    desktop_worker.install(integration)
                } else {
                    desktop_worker.uninstall(integration)
                };
                let _ = tx.send_blocking(res.map_err(|e| e.to_string()));
            });

            let sw_clone = sw.clone();
            let prefs_weak = prefs_weak.clone();
            let reverting = Rc::clone(&reverting);
            glib::MainContext::default().spawn_local(async move {
                let Ok(result) = rx.recv().await else {
                    sw_clone.set_sensitive(true);
                    return;
                };
                match result {
                    Ok(()) => {
                        sw_clone.set_state(desired);
                        if let Some(win) = prefs_weak.upgrade() {
                            let verb = if desired { "Installed" } else { "Removed" };
                            win.add_toast(adw::Toast::new(&format!("{verb} {title}")));
                        }
                    }
                    Err(err) => {
                        reverting.set(true);
                        sw_clone.set_active(!desired);
                        sw_clone.set_state(!desired);
                        reverting.set(false);
                        if let Some(win) = prefs_weak.upgrade() {
                            win.add_toast(adw::Toast::new(&format!("{title}: {err}")));
                        }
                    }
                }
                sw_clone.set_sensitive(true);
            });

            glib::Propagation::Stop
        });
    } else {
        switch.set_sensitive(false);
    }

    row.add_suffix(&switch);
    row.set_activatable_widget(Some(&switch));
    row
}

pub fn present_integrations_dialog(parent: &adw::ApplicationWindow) {
    let prefs = adw::PreferencesWindow::builder()
        .title("Desktop Integrations")
        .transient_for(parent)
        .modal(true)
        .search_enabled(false)
        .default_width(440)
        .default_height(420)
        .build();

    let page = adw::PreferencesPage::new();

    let app_group = adw::PreferencesGroup::builder()
        .title("Application Launcher")
        .description("Register Privacy Dropzone with your desktop environment (XDG .desktop).")
        .build();

    let fm_group = adw::PreferencesGroup::builder()
        .title("File Manager Actions")
        .description("One-click right-click actions for detected Linux file managers.")
        .build();

    let loading_row = adw::ActionRow::builder()
        .title("Detecting installed file managers…")
        .build();
    let spinner = gtk4::Spinner::builder()
        .spinning(true)
        .valign(gtk4::Align::Center)
        .build();
    loading_row.add_suffix(&spinner);
    fm_group.add(&loading_row);

    page.add(&app_group);
    page.add(&fm_group);
    prefs.add(&page);

    let (tx, rx) = async_channel::bounded::<LoadedIntegrations>(1);
    thread::spawn(move || {
        let _ = tx.send_blocking(load_integrations());
    });

    let prefs_weak = prefs.downgrade();
    glib::MainContext::default().spawn_local(async move {
        let Ok(loaded) = rx.recv().await else {
            return;
        };
        let Some(win) = prefs_weak.upgrade() else {
            return;
        };

        fm_group.remove(&loading_row);

        let desktop = match loaded.desktop {
            Ok(d) => Some(d),
            Err(err) => {
                win.add_toast(adw::Toast::new(&format!(
                    "Unable to access XDG directories: {err}"
                )));
                None
            }
        };

        app_group.add(&build_integration_row(&win, desktop.clone(), loaded.app_row));

        if loaded.manager_rows.is_empty() {
            let empty_row = adw::ActionRow::builder()
                .title("No supported file managers detected")
                .subtitle("Checked PATH for Dolphin, Nautilus, Nemo, and Thunar")
                .build();
            fm_group.add(&empty_row);
        } else {
            for row in loaded.manager_rows {
                fm_group.add(&build_integration_row(&win, desktop.clone(), row));
            }
        }
    });

    prefs.present();
}
