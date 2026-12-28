use std::{
    env,
    fs::{self, File, Permissions},
    io::{self, ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use super::FileManager;
use roxmltree::Document;
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Copy)]
pub enum Integration {
    Application,
    Manager(FileManager),
}

pub struct Desktop {
    data: PathBuf,
    config: PathBuf,
    config_dirs: Vec<PathBuf>,
}

const MIMES: &str = "image/jpeg;image/png;image/webp;image/heic;image/heif;video/mp4;video/quicktime;video/x-m4v;application/pdf;";
const PATTERNS: &str = "*.jpg;*.jpeg;*.png;*.webp;*.heic;*.heif;*.hif;*.mp4;*.mov;*.m4v;*.pdf;*.JPG;*.JPEG;*.PNG;*.WEBP;*.HEIC;*.HEIF;*.HIF;*.MP4;*.MOV;*.M4V;*.PDF";
/// What versions up to 1.1 installed, before HEIC and video support. Files
/// with these are ours to upgrade or remove, not edits by the user.
const OLD_MIMES: &str = "image/jpeg;image/png;image/webp;application/pdf;";
const OLD_PATTERNS: &str =
    "*.jpg;*.jpeg;*.png;*.webp;*.pdf;*.JPG;*.JPEG;*.PNG;*.WEBP;*.PDF";
const QUICK: &str = "Quick Clean (Strip Metadata)";
const QUICK_CMD: &str = "privacy-dropzone --quick-clean -- %F";
const OPEN_CMD: &str = "privacy-dropzone -- %F";
const THUNAR_ID: &str = "privacy-dropzone-quick-clean";

struct Entry {
    path: &'static str,
    content: String,
    executable: bool,
}

impl Integration {
    fn entry(self) -> Option<Entry> {
        let (path, content, executable) = match self {
            Self::Application => (
                "applications/privacy-dropzone.desktop",
                format!("[Desktop Entry]\nType=Application\nName=Privacy Dropzone\nExec={OPEN_CMD}\nMimeType={MIMES}\nTerminal=false\n"),
                false,
            ),
            Self::Manager(FileManager::Dolphin) => (
                "kio/servicemenus/privacy-dropzone.desktop",
                format!("[Desktop Entry]\nType=Service\nMimeType={MIMES}\nActions=Open;QuickClean;\n\n[Desktop Action Open]\nName=Open in Privacy Dropzone\nExec={OPEN_CMD}\n\n[Desktop Action QuickClean]\nName={QUICK}\nExec={QUICK_CMD}\n"),
                true,
            ),
            Self::Manager(FileManager::Nautilus) => (
                "nautilus/scripts/Privacy Dropzone - Quick Clean",
                "#!/bin/sh\n[ \"$#\" -gt 0 ] || exit 0\nexec privacy-dropzone --quick-clean -- \"$@\"\n".into(),
                true,
            ),
            Self::Manager(FileManager::Nemo) => (
                "nemo/actions/privacy-dropzone.nemo_action",
                format!("[Nemo Action]\nName={QUICK}\nExec={QUICK_CMD}\nSelection=notnone\nMimetypes={MIMES}\nUriScheme=file\n"),
                false,
            ),
            Self::Manager(FileManager::Thunar) => return None,
        };
        Some(Entry {
            path,
            content,
            executable,
        })
    }
}

impl Desktop {
    pub fn for_user() -> io::Result<Self> {
        let base = |var, fallback| {
            env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| {
                    env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .map(|p| p.join(fallback))
                })
                .ok_or_else(|| {
                    io::Error::new(ErrorKind::NotFound, format!("no absolute {var} or HOME"))
                })
        };
        Ok(Self {
            data: base("XDG_DATA_HOME", ".local/share")?,
            config: base("XDG_CONFIG_HOME", ".config")?,
            config_dirs: env::split_paths(
                &env::var_os("XDG_CONFIG_DIRS")
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "/etc/xdg".into()),
            )
            .filter(|p| p.is_absolute())
            .collect(),
        })
    }

    pub fn is_installed(&self, integration: Integration) -> io::Result<bool> {
        if let Some(entry) = integration.entry() {
            let path = self.data.join(entry.path);
            let Some(mode) = regular_mode(&path)? else {
                return Ok(false);
            };
            return Ok((!entry.executable || mode & 0o100 != 0)
                && fs::read(path)? == entry.content.as_bytes());
        }
        let path = self.config.join("Thunar/uca.xml");
        if regular_mode(&path)?.is_none() {
            return Ok(false);
        }
        let xml = fs::read_to_string(path)?;
        let doc = parse_actions(&xml)?;
        // An outdated action counts as not installed, so it can be upgraded.
        let mut owned = owned_actions(&doc).peekable();
        Ok(owned.peek().is_some() && !owned.any(|action| old_patterns(action).is_some()))
    }

    pub fn install(&self, integration: Integration) -> io::Result<()> {
        self.update(integration, true)
    }

    pub fn uninstall(&self, integration: Integration) -> io::Result<()> {
        self.update(integration, false)
    }

    fn update(&self, integration: Integration, install: bool) -> io::Result<()> {
        let entry = integration.entry();
        let path = match &entry {
            Some(entry) => self.data.join(entry.path),
            None => self.config.join("Thunar/uca.xml"),
        };
        let dir = path.parent().unwrap();
        if install {
            fs::create_dir_all(dir)?;
        }
        // Serialize our read/modify/write cycles across processes, including atomic renames.
        let lock = match File::open(dir) {
            Err(e) if !install && e.kind() == ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        lock.lock()?;
        let mode = regular_mode(&path)?;
        let Some(entry) = entry else {
            return update_thunar(&path, mode, install, &self.config_dirs);
        };
        if let Some(mode) = mode {
            let content = fs::read(&path)?;
            let outdated = content == entry.content.replace(MIMES, OLD_MIMES).as_bytes();
            if content != entry.content.as_bytes() && !outdated {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!("preserving modified file {}", path.display()),
                ));
            }
            if !install {
                return fs::remove_file(path);
            }
            if content == entry.content.as_bytes() && (!entry.executable || mode & 0o100 != 0) {
                return Ok(());
            }
        } else if !install {
            return Ok(());
        }
        write_atomic(
            &path,
            entry.content.as_bytes(),
            if entry.executable { 0o700 } else { 0o644 },
        )
    }
}

fn regular_mode(path: &Path) -> io::Result<Option<u32>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(Some(m.permissions().mode() & 0o777)),
        Ok(_) => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("expected a regular file at {}", path.display()),
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut tmp = NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(bytes)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

fn parse_actions(xml: &str) -> io::Result<Document<'_>> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = Document::parse_with_options(xml, options)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    if !doc.root_element().has_tag_name("actions")
        || doc.root_element().tag_name().namespace().is_some()
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "expected Thunar <actions> root",
        ));
    }
    Ok(doc)
}

fn owned_actions<'a>(
    doc: &'a Document<'_>,
) -> impl DoubleEndedIterator<Item = roxmltree::Node<'a, 'a>> {
    doc.root_element().children().filter(|action| {
        action.has_tag_name("action")
            && action.tag_name().namespace().is_none()
            && action.children().any(|n| {
                n.has_tag_name("unique-id")
                    && n.tag_name().namespace().is_none()
                    && n.text() == Some(THUNAR_ID)
            })
    })
}

/// Where an action we installed lists the file types of version 1.1.
fn old_patterns(action: roxmltree::Node<'_, '_>) -> Option<std::ops::Range<usize>> {
    let patterns = action.children().find(|n| n.has_tag_name("patterns"))?;
    (patterns.text() == Some(OLD_PATTERNS))
        .then(|| patterns.first_child())
        .flatten()
        .map(|text| text.range())
}

fn default_thunar_xml(config_dirs: &[PathBuf]) -> io::Result<String> {
    for dir in config_dirs {
        match fs::read_to_string(dir.join("Thunar/uca.xml")) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            result => return result,
        }
    }
    Ok("<actions></actions>\n".into())
}

fn update_thunar(
    path: &Path,
    mode: Option<u32>,
    install: bool,
    config_dirs: &[PathBuf],
) -> io::Result<()> {
    let mut xml = match mode {
        Some(_) => fs::read_to_string(path)?,
        None if install => default_thunar_xml(config_dirs)?,
        None => return Ok(()),
    };
    let doc = parse_actions(&xml)?;
    let owned: Vec<_> = owned_actions(&doc).map(|node| node.range()).collect();
    let outdated: Vec<_> = owned_actions(&doc).filter_map(old_patterns).collect();
    if install && !owned.is_empty() && mode.is_none() {
        return write_atomic(path, xml.as_bytes(), 0o600);
    }
    if (install && !owned.is_empty() && outdated.is_empty()) || (!install && owned.is_empty()) {
        return Ok(());
    }
    let original = xml.clone();
    if !install {
        let root = doc.root_element().range();
        if owned
            .iter()
            .any(|range| range.start <= root.start || range.end >= root.end)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "action outside the editable XML root",
            ));
        }
        for range in owned.into_iter().rev() {
            xml.replace_range(range, "");
        }
    } else if !outdated.is_empty() {
        for range in outdated.into_iter().rev() {
            xml.replace_range(range, PATTERNS);
        }
    } else {
        let action = format!(
            "<action>\n<name>{QUICK}</name>\n<unique-id>{THUNAR_ID}</unique-id>\n<command>{QUICK_CMD}</command>\n<patterns>{PATTERNS}</patterns>\n<image-files/>\n<other-files/>\n</action>"
        );
        let root = doc.root_element().range();
        if xml[root.clone()].ends_with("/>") {
            xml.replace_range(root.end - 2..root.end, &format!(">{action}</actions>"));
        } else {
            let close = root.start + xml[root].rfind("</").unwrap();
            xml.insert_str(close, &action);
        }
    }
    if mode.is_some() {
        let backup = path.with_extension("xml.bak");
        regular_mode(&backup)?;
        write_atomic(&backup, original.as_bytes(), 0o600)?;
    }
    write_atomic(path, xml.as_bytes(), mode.unwrap_or(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn sandbox() -> (tempfile::TempDir, Desktop) {
        let root = tempfile::tempdir().unwrap();
        let desktop = Desktop {
            data: root.path().join("data"),
            config: root.path().join("config"),
            config_dirs: vec![root.path().join("system")],
        };
        (root, desktop)
    }

    const THUNAR: Integration = Integration::Manager(FileManager::Thunar);

    #[test]
    fn standalone_entries_survive_repeated_cycles() -> io::Result<()> {
        let (_root, desktop) = sandbox();
        for (integration, path, expected, executable) in [
            (
                Integration::Application,
                "applications/privacy-dropzone.desktop",
                vec![OPEN_CMD, MIMES],
                false,
            ),
            (
                Integration::Manager(FileManager::Dolphin),
                "kio/servicemenus/privacy-dropzone.desktop",
                vec![
                    OPEN_CMD,
                    QUICK_CMD,
                    MIMES,
                    QUICK,
                    "Open in Privacy Dropzone",
                ],
                true,
            ),
            (
                Integration::Manager(FileManager::Nautilus),
                "nautilus/scripts/Privacy Dropzone - Quick Clean",
                vec!["exec privacy-dropzone --quick-clean -- \"$@\""],
                true,
            ),
            (
                Integration::Manager(FileManager::Nemo),
                "nemo/actions/privacy-dropzone.nemo_action",
                vec![QUICK_CMD, MIMES, "Selection=notnone"],
                false,
            ),
        ] {
            let path = desktop.data.join(path);
            for _ in 0..2 {
                assert!(!desktop.is_installed(integration)?);
                desktop.uninstall(integration)?;
                desktop.install(integration)?;
                let ino = path.metadata()?.ino();
                desktop.install(integration)?;
                assert_eq!(path.metadata()?.ino(), ino);
                assert!(desktop.is_installed(integration)?);
                let content = fs::read_to_string(&path)?;
                assert!(expected.iter().all(|s| content.contains(s)));
                assert_eq!(path.metadata()?.mode() & 0o100 != 0, executable);
                desktop.uninstall(integration)?;
                desktop.uninstall(integration)?;
                assert!(!path.try_exists()?);
            }
        }
        Ok(())
    }

    #[test]
    fn entries_from_older_versions_are_upgraded_or_removed() -> io::Result<()> {
        for integration in [
            Integration::Application,
            Integration::Manager(FileManager::Dolphin),
            Integration::Manager(FileManager::Nemo),
            THUNAR,
        ] {
            let (_root, desktop) = sandbox();
            let path = match integration.entry() {
                Some(entry) => desktop.data.join(entry.path),
                None => desktop.config.join("Thunar/uca.xml"),
            };
            desktop.install(integration)?;
            let current = fs::read_to_string(&path)?;
            let old = current
                .replace(MIMES, OLD_MIMES)
                .replace(PATTERNS, OLD_PATTERNS);
            assert_ne!(old, current);

            fs::write(&path, &old)?;
            assert!(!desktop.is_installed(integration)?);
            desktop.install(integration)?;
            assert_eq!(fs::read_to_string(&path)?, current);
            assert!(desktop.is_installed(integration)?);

            fs::write(&path, &old)?;
            desktop.uninstall(integration)?;
            assert!(!desktop.is_installed(integration)?);
            assert!(!fs::read_to_string(&path).unwrap_or_default().contains("quick-clean"));

            if integration.entry().is_some() {
                fs::write(&path, format!("{old}# mine\n"))?;
                assert!(desktop.install(integration).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn thunar_preserves_custom_actions_and_backs_up_each_edit() -> io::Result<()> {
        let (_root, desktop) = sandbox();
        let path = desktop.config.join("Thunar/uca.xml");
        let backup = path.with_extension("xml.bak");
        let original = "<?xml version='1.0'?><!DOCTYPE actions [<!ELEMENT actions (action)*>]><actions>\n<!-- user's actions -->\n<action><name>Quick Clean (Strip Metadata)</name><command>other &amp; more</command></action>\n</actions>\n";
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, original)?;
        for _ in 0..2 {
            assert!(!desktop.is_installed(THUNAR)?);
            desktop.install(THUNAR)?;
            let installed = fs::read_to_string(&path)?;
            assert_eq!(installed.matches(THUNAR_ID).count(), 1);
            assert!(installed.contains(QUICK_CMD));
            desktop.install(THUNAR)?;
            assert!(desktop.is_installed(THUNAR)?);
            assert_eq!(fs::read_to_string(&backup)?, original);
            desktop.uninstall(THUNAR)?;
            desktop.uninstall(THUNAR)?;
            assert_eq!(fs::read_to_string(&backup)?, installed);
            assert_eq!(fs::read_to_string(&path)?, original);
        }
        Ok(())
    }

    #[test]
    fn thunar_handles_missing_file_and_empty_root() -> io::Result<()> {
        let (_root, desktop) = sandbox();
        let path = desktop.config.join("Thunar/uca.xml");
        desktop.uninstall(THUNAR)?;
        assert!(!desktop.config.try_exists()?);
        desktop.install(THUNAR)?;
        assert!(desktop.is_installed(THUNAR)?);
        assert!(!path.with_extension("xml.bak").try_exists()?);
        desktop.uninstall(THUNAR)?;
        fs::write(&path, "<actions />")?;
        desktop.install(THUNAR)?;
        assert!(desktop.is_installed(THUNAR)?);
        Ok(())
    }

    #[test]
    fn first_install_keeps_inherited_thunar_actions() -> io::Result<()> {
        let (_root, desktop) = sandbox();
        let system = desktop.config_dirs[0].join("Thunar/uca.xml");
        let original = "<actions><action><name>Open Terminal</name></action></actions>";
        fs::create_dir_all(system.parent().unwrap())?;
        fs::write(&system, original)?;
        desktop.install(THUNAR)?;
        desktop.uninstall(THUNAR)?;
        assert_eq!(fs::read_to_string(system)?, original);
        assert_eq!(
            fs::read_to_string(desktop.config.join("Thunar/uca.xml"))?,
            original
        );
        Ok(())
    }

    #[test]
    fn thunar_fails_without_editing_invalid_xml_or_following_backup_symlink() -> io::Result<()> {
        let (root, desktop) = sandbox();
        let path = desktop.config.join("Thunar/uca.xml");
        fs::create_dir_all(path.parent().unwrap())?;
        for xml in ["<actions><action></actions>", "<unrelated/>"] {
            fs::write(&path, xml)?;
            assert!(desktop.install(THUNAR).is_err());
            assert!(desktop.uninstall(THUNAR).is_err());
            assert_eq!(fs::read_to_string(&path)?, xml);
            assert!(!path.with_extension("xml.bak").try_exists()?);
        }
        fs::write(&path, "<actions/>")?;
        let target = root.path().join("private");
        symlink(&target, path.with_extension("xml.bak"))?;
        assert!(desktop.install(THUNAR).is_err());
        assert_eq!(fs::read_to_string(path)?, "<actions/>");
        assert!(!target.try_exists()?);
        Ok(())
    }
}
