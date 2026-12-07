pub mod image_clean;
pub mod pdf_clean;

use std::{
    ffi::{CString, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use image::ImageFormat;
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

// Linux renameat2(RENAME_NOREPLACE) publishes a complete file and claims its
// name in the same operation, including across concurrent processes.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::{c_char, c_int, c_uint};
    unsafe extern "C" {
        fn renameat2(
            oldfd: c_int,
            old: *const c_char,
            newfd: c_int,
            new: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: Both paths are live NUL-terminated C strings. AT_FDCWD is -100.
    if unsafe { renameat2(-100, from.as_ptr(), -100, to.as_ptr(), 1) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn publish(
    dir: &Path,
    stem: &OsStr,
    ext: &OsStr,
    overwrite: bool,
    bytes: &[u8],
) -> Result<PathBuf> {
    let (temp, mut file) = Temp::create(dir)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    for index in 0u64.. {
        let mut name = OsString::from(stem);
        if !overwrite {
            name.push("_clean");
            if index > 0 {
                name.push(format!("_{index}"));
            }
        }
        name.push(".");
        name.push(ext);
        let target = dir.join(name);
        if overwrite {
            fs::rename(&temp.0, &target)?;
        } else {
            match rename_new(&temp.0, &target) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                result => result?,
            }
        }
        return Ok(target);
    }
    Err(Error::Invalid("output names exhausted"))
}

fn clean(path: &Path, options: &Options) -> Result<PathBuf> {
    let input = fs::read(path)?;
    let transforms = options.format.is_some() || options.max_dimension.is_some();
    let (output, extension, keep_extension) = if input.starts_with(b"%PDF-") {
        if transforms {
            return Err(Error::Invalid("image transformations require an image"));
        }
        (pdf_clean::clean(&input)?, "pdf", true)
    } else {
        let source = image::guess_format(&input)?;
        let target = options.format.unwrap_or(source);
        let bytes = if transforms {
            image_clean::convert(&input, target, options.max_dimension)?
        } else {
            image_clean::strip(input, source)?
        };
        (bytes, target.extensions_str()[0], source == target)
    };
    let ext = path
        .extension()
        .filter(|ext| {
            keep_extension
                && (ext.eq_ignore_ascii_case(extension)
                    || (extension == "jpg" && ext.eq_ignore_ascii_case("jpeg")))
        })
        .unwrap_or(OsStr::new(extension));
    let dir = options
        .output_dir
        .as_deref()
        .unwrap_or_else(|| path.parent().unwrap_or(Path::new(".")));
    publish(
        dir,
        path.file_stem().ok_or(Error::Invalid("missing filename"))?,
        ext,
        options.overwrite,
        &output,
    )
}

pub fn batch<'a>(
    paths: &'a [PathBuf],
    options: &'a Options,
) -> impl Iterator<Item = (&'a Path, Result<PathBuf>)> {
    paths
        .iter()
        .map(|path| (path.as_path(), clean(path, options)))
}

pub fn merge(paths: &[PathBuf], options: &Options) -> Result<PathBuf> {
    let first = paths.first().ok_or(Error::Invalid("no PDFs supplied"))?;
    let bytes = pdf_clean::merge(paths.iter().map(fs::read))?;
    let dir = options
        .output_dir
        .as_deref()
        .unwrap_or_else(|| first.parent().unwrap_or(Path::new(".")));
    publish(
        dir,
        OsStr::new(if options.overwrite {
            "merged_clean"
        } else {
            "merged"
        }),
        OsStr::new("pdf"),
        options.overwrite,
        &bytes,
    )
}

#[cfg(test)]
mod tests;
