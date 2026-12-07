pub mod desktop;

use rustix::fs::{Access, AtFlags, CWD, accessat};
use std::{env, ffi::OsStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileManager {
    Dolphin,
    Nautilus,
    Nemo,
    Thunar,
}

/// File-manager actions and launchers live on the host, which a Flatpak sandbox
/// can neither see nor write to, so integrations are unavailable there.
pub fn supported() -> bool {
    !std::path::Path::new("/.flatpak-info").exists()
}

pub fn detect_file_managers() -> Vec<FileManager> {
    env::var_os("PATH").map_or_else(Vec::new, |path| detect_in(&path))
}

fn detect_in(path: &OsStr) -> Vec<FileManager> {
    use FileManager::*;
    [
        (Dolphin, "dolphin"),
        (Nautilus, "nautilus"),
        (Nemo, "nemo"),
        (Thunar, "thunar"),
    ]
    .into_iter()
    .filter_map(|(manager, binary)| {
        env::split_paths(path)
            .any(|dir| {
                let path = dir.join(binary);
                path.is_file() && accessat(CWD, &path, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
            })
            .then_some(manager)
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn detects_only_executable_files_on_search_path() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["dolphin", "nemo", "thunar"] {
            let path = dir.path().join(name);
            fs::write(&path, "").unwrap();
            fs::set_permissions(
                path,
                fs::Permissions::from_mode(if name == "nemo" { 0o600 } else { 0o700 }),
            )
            .unwrap();
        }
        fs::create_dir(dir.path().join("nautilus")).unwrap();
        assert_eq!(
            detect_in(dir.path().as_os_str()),
            [FileManager::Dolphin, FileManager::Thunar]
        );
    }
}
