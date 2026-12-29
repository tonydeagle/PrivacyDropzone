pub mod details;
pub mod image_clean;
pub mod isobmff;
pub mod pdf_clean;

use std::{
    cell::RefCell,
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, Read, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use image::ImageFormat;
use rustix::{
    fs::{CWD, OFlags, RenameFlags, renameat_with},
    io::Errno,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Image(#[from] image::ImageError),
    #[error(transparent)]
    Parts(#[from] img_parts::Error),
    #[error(transparent)]
    Exif(#[from] exif::Error),
    #[error(transparent)]
    Pdf(#[from] lopdf::Error),
    #[error("{0}")]
    Invalid(&'static str),
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Default)]
pub struct MetadataSummary {
    pub gps: bool,
    pub make: Option<String>,
    pub model: Option<String>,
    pub date_time: Option<String>,
    pub tag_count: usize,
}

#[derive(Default)]
pub struct Options {
    pub output_dir: Option<PathBuf>,
    pub overwrite: bool,
    pub format: Option<ImageFormat>,
    pub max_dimension: Option<u32>,
}

/// An input file read in full, with the metadata of the file that was opened.
pub struct Input {
    pub bytes: Vec<u8>,
    pub metadata: Metadata,
}

impl Input {
    fn mode(&self) -> u32 {
        self.metadata.mode() & 0o777
    }
}

/// Inside the Flatpak, a file the sandbox can't see looks like a missing one, so
/// say where it can look.
fn explain_missing(error: io::Error, sandboxed: bool) -> io::Error {
    if !sandboxed || error.kind() != io::ErrorKind::NotFound {
        return error;
    }
    io::Error::new(
        io::ErrorKind::NotFound,
        "file not found (the Flatpak can only open files in your home folder and on mounted drives)",
    )
}

/// Open a regular file. FIFOs, sockets and devices are refused instead of
/// blocking forever (FIFO) or reading without end (`/dev/zero`). Opening with
/// `O_NONBLOCK` keeps `open(2)` on a FIFO from waiting for a writer; the flag
/// has no effect on reads from regular files.
fn open_regular(path: &Path) -> io::Result<(File, Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .map_err(|e| explain_missing(e, in_flatpak()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok((file, metadata))
}

pub fn read_input(path: &Path) -> io::Result<Input> {
    let (file, metadata) = open_regular(path)?;
    read_open(file, metadata)
}

fn read_open(mut file: File, metadata: Metadata) -> io::Result<Input> {
    file.rewind()?;
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    Ok(Input { bytes, metadata })
}

pub fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    read_input(path).map(|input| input.bytes)
}

/// Scans a HEIC/HEIF photo or MP4/MOV video without reading its media data.
/// Returns `None` for any other file, whatever its name says.
pub fn scan_media(path: &Path) -> Result<Option<isobmff::Scan>> {
    isobmff::scan(&mut open_regular(path)?.0)
}

/// Summary of an image, or of a HEIC photo or video.
pub fn inspect(path: &Path) -> Result<MetadataSummary> {
    match scan_media(path)? {
        Some(scan) => Ok(details::media_summary(&scan)),
        None => image_clean::inspect(&read_regular(path)?),
    }
}

type FileId = (u64, u64);

fn file_id(metadata: &Metadata) -> FileId {
    (metadata.dev(), metadata.ino())
}

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Temp {
    fn create(dir: &Path) -> io::Result<(Self, File)> {
        loop {
            let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                ".privacy-dropzone-{}-{seq}.tmp",
                std::process::id()
            ));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => return Ok((Self(path), file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

/// Move `from` to `to` without ever replacing an existing `to`.
///
/// Linux `renameat2(RENAME_NOREPLACE)` publishes a complete file and claims its
/// name in one operation. NFS and many FUSE filesystems (sshfs, gvfs, rclone)
/// reject the flag with `EINVAL`, so fall back to `link(2)`, which also fails
/// atomically with `EEXIST`.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => link_new(from, to),
        Err(e) => Err(e.into()),
    }
}

fn link_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => {
            let _ = fs::remove_file(from);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        // Filesystems without hard links: claim the name exclusively first.
        Err(_) => placeholder_new(from, to),
    }
}

/// Last resort: atomically create an empty placeholder we own, then rename the
/// complete temp file over it. An interruption can leave only an empty output
/// file; inputs and other existing files are never touched.
fn placeholder_new(from: &Path, to: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    fs::rename(from, to).inspect_err(|_| {
        let _ = fs::remove_file(to);
    })
}

enum Destination<'a> {
    /// `<stem>_clean.<ext>`, `<stem>_clean_1.<ext>`, … never replacing a file.
    New,
    /// `<stem>.<ext>`, replacing an existing file only if `may_replace` allows it.
    Replace(&'a dyn Fn(&Metadata) -> bool),
}

fn publish(
    dir: &Path,
    stem: &OsStr,
    ext: &OsStr,
    destination: Destination<'_>,
    write: impl FnOnce(&mut File) -> Result<()>,
    mode: u32,
) -> Result<PathBuf> {
    let replaces_existing = || {
        let mut name = OsString::from(stem);
        name.push(".");
        name.push(ext);
        dir.join(name).exists()
    };
    if in_document_portal(dir)
        && !(matches!(destination, Destination::Replace(_)) && replaces_existing())
    {
        // The portal only exposes the shared file itself: a new sibling would
        // be accepted but never reach the user's real folder.
        return Err(Error::Invalid(
            "no write access to this file's folder from the sandbox; choose an output folder instead",
        ));
    }
    let (temp, mut file) = Temp::create(dir)?;
    write(&mut file)?;
    // Mirror the source's permission bits rather than widening or narrowing them.
    file.set_permissions(Permissions::from_mode(mode & 0o777))?;
    file.sync_all()?;
    drop(file);
    for index in 0u64.. {
        let mut name = OsString::from(stem);
        if matches!(destination, Destination::New) {
            name.push("_clean");
            if index > 0 {
                name.push(format!("_{index}"));
            }
        }
        name.push(".");
        name.push(ext);
        let target = dir.join(name);
        match destination {
            Destination::Replace(may_replace) => {
                match fs::symlink_metadata(&target) {
                    Ok(existing) if !may_replace(&existing) => {
                        return Err(Error::Invalid(
                            "refusing to replace a file other than the input being cleaned",
                        ));
                    }
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
                fs::rename(&temp.0, &target)?;
            }
            Destination::New => match rename_new(&temp.0, &target) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                result => result?,
            },
        }
        return Ok(target);
    }
    Err(Error::Invalid("output names exhausted"))
}

/// Whether the app is running as a Flatpak.
pub(crate) fn in_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// Whether `dir` is inside the xdg-document-portal mount (`/run/user/<uid>/doc`
/// or `/run/flatpak/doc`), where a sandboxed app sees files it was handed
/// without access to their real folder.
fn in_document_portal(dir: &Path) -> bool {
    let inside = |rest: &Path, depth: usize| rest.components().count() >= depth;
    if let Ok(rest) = dir.strip_prefix("/run/flatpak/doc") {
        return inside(rest, 1);
    }
    let Ok(rest) = dir.strip_prefix("/run/user") else {
        return false;
    };
    let mut parts = rest.components();
    parts.next().is_some()
        && parts.next().is_some_and(|c| c.as_os_str() == "doc")
        && inside(parts.as_path(), 1)
}

/// Publish a new, never-replacing output next to `source` (used by the GUI).
pub(crate) fn publish_beside(
    source: &Path,
    ext: &OsStr,
    bytes: &[u8],
    mode: u32,
) -> Result<PathBuf> {
    let dir = source.parent().unwrap_or(Path::new("."));
    let stem = source
        .file_stem()
        .ok_or(Error::Invalid("missing filename"))?;
    publish(
        dir,
        stem,
        ext,
        Destination::New,
        |file| Ok(file.write_all(bytes)?),
        mode,
    )
}

/// Files a single batch must never replace: every input and every output it
/// has written so far, identified by device and inode.
#[derive(Default)]
struct Guard(RefCell<HashSet<FileId>>);

impl Guard {
    fn for_inputs(paths: &[PathBuf]) -> Self {
        Self(RefCell::new(
            paths
                .iter()
                .filter_map(|p| fs::metadata(p).ok())
                .map(|m| file_id(&m))
                .collect(),
        ))
    }
}

/// A cleaned file: held in memory, or edits to make to a copy of the source.
enum Output {
    Bytes(Vec<u8>),
    Edited(File, isobmff::Plan),
}

/// Other extensions that suit a file which would get `extension`.
fn extension_aliases(extension: &str) -> &'static [&'static str] {
    match extension {
        "jpg" => &["jpeg"],
        "heic" => &["heif", "hif"],
        "mp4" => &["m4v", "mov", "3gp"],
        "mov" => &["qt", "mp4", "m4v"],
        _ => &[],
    }
}

fn clean_guarded(path: &Path, options: &Options, guard: &Guard) -> Result<PathBuf> {
    // In-place replacement must hit the real file, not a symlink pointing at it;
    // replacing the link would leave the metadata-laden original untouched.
    let resolved;
    let path = if options.overwrite && options.output_dir.is_none() {
        resolved = fs::canonicalize(path).map_err(|e| explain_missing(e, in_flatpak()))?;
        resolved.as_path()
    } else {
        path
    };
    let (mut source, metadata) = open_regular(path)?;
    let (mode, own_id) = (metadata.mode() & 0o777, file_id(&metadata));
    let transforms = options.format.is_some() || options.max_dimension.is_some();
    let (output, extension, keep_extension) = if let Some(scan) = isobmff::scan(&mut source)? {
        if transforms {
            return Err(Error::Invalid(
                "HEIC photos and videos can be cleaned but not converted",
            ));
        }
        (Output::Edited(source, scan.plan), scan.extension, true)
    } else {
        let input = read_open(source, metadata)?.bytes;
        if input.starts_with(b"%PDF-") {
            if transforms {
                return Err(Error::Invalid("image transformations require an image"));
            }
            (Output::Bytes(pdf_clean::clean(&input)?), "pdf", true)
        } else {
            let source = image::guess_format(&input)?;
            let target = options.format.unwrap_or(source);
            let bytes = if transforms {
                image_clean::convert(&input, target, options.max_dimension)?
            } else {
                image_clean::strip(input, source)?
            };
            let extension = target.extensions_str()[0];
            (Output::Bytes(bytes), extension, source == target)
        }
    };
    let ext = path
        .extension()
        .filter(|ext| {
            keep_extension
                && (ext.eq_ignore_ascii_case(extension)
                    || extension_aliases(extension)
                        .iter()
                        .any(|alias| ext.eq_ignore_ascii_case(alias)))
        })
        .unwrap_or(OsStr::new(extension));
    let dir = options
        .output_dir
        .as_deref()
        .unwrap_or_else(|| path.parent().unwrap_or(Path::new(".")));
    // --overwrite replaces the input itself. Inside an explicit --output-dir it
    // may also replace earlier results, but never another input or an output
    // written earlier in this batch. Without --output-dir, a destination that
    // is not the input (format change, extension fix-up) is a sibling the user
    // never named, so it is never replaced.
    let may_replace = |existing: &Metadata| {
        let id = file_id(existing);
        (existing.is_file() && id == own_id)
            || (options.output_dir.is_some() && !guard.0.borrow().contains(&id))
    };
    let destination = if options.overwrite {
        Destination::Replace(&may_replace)
    } else {
        Destination::New
    };
    let out = publish(
        dir,
        path.file_stem().ok_or(Error::Invalid("missing filename"))?,
        ext,
        destination,
        |file| match output {
            Output::Bytes(bytes) => Ok(file.write_all(&bytes)?),
            Output::Edited(mut source, plan) => plan.write(&mut source, file),
        },
        mode,
    )?;
    if let Ok(m) = fs::symlink_metadata(&out) {
        guard.0.borrow_mut().insert(file_id(&m));
    }
    Ok(out)
}

#[cfg(test)]
fn clean(path: &Path, options: &Options) -> Result<PathBuf> {
    clean_guarded(path, options, &Guard::for_inputs(&[path.to_path_buf()]))
}

pub fn batch<'a>(
    paths: &'a [PathBuf],
    options: &'a Options,
) -> impl Iterator<Item = (&'a Path, Result<PathBuf>)> {
    let guard = Guard::for_inputs(paths);
    paths
        .iter()
        .map(move |path| (path.as_path(), clean_guarded(path, options, &guard)))
}

pub fn merge(paths: &[PathBuf], options: &Options) -> Result<PathBuf> {
    let first = paths.first().ok_or(Error::Invalid("no PDFs supplied"))?;
    // The merged file gets the most restrictive permissions among its inputs.
    let mut mode = 0o777;
    let bytes = pdf_clean::merge(paths.iter().map(|p| {
        read_input(p).map(|input| {
            mode &= input.mode();
            input.bytes
        })
    }))?;
    let dir = options
        .output_dir
        .as_deref()
        .unwrap_or_else(|| first.parent().unwrap_or(Path::new(".")));
    let replace_any = |_: &Metadata| true;
    let (stem, destination) = if options.overwrite {
        ("merged_clean", Destination::Replace(&replace_any))
    } else {
        ("merged", Destination::New)
    };
    publish(
        dir,
        OsStr::new(stem),
        OsStr::new("pdf"),
        destination,
        |file| Ok(file.write_all(&bytes)?),
        mode,
    )
}

#[cfg(test)]
mod tests;
