pub mod integrations;
mod processor;
mod ui;

use std::{path::PathBuf, process::ExitCode};

use clap::{ArgGroup, Parser, ValueEnum};
use image::ImageFormat;
use notify_rust::Notification;
use processor::Options;

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Jpg,
    Webp,
}

#[derive(Parser)]
#[command(version, about = "Clean image and PDF metadata offline", group(ArgGroup::new("action").args(["quick_clean", "inspect", "merge"])))]
struct Cli {
    /// Clean files without opening the desktop window.
    #[arg(long, requires = "files")]
    quick_clean: bool,
    /// Print an EXIF summary for each image.
    #[arg(long, requires = "files")]
    inspect: bool,
    /// Merge PDFs in argument order into merged_clean.pdf.
    #[arg(long, requires = "files")]
    merge: bool,
    /// Replace the destination atomically (in place for same-format cleaning).
    #[arg(long, requires = "action", conflicts_with = "inspect")]
    overwrite: bool,
    /// Write outputs in this existing directory.
    #[arg(long, requires = "action", conflicts_with = "inspect")]
    output_dir: Option<PathBuf>,
    /// Convert images while cleaning.
    #[arg(long, value_enum, requires = "quick_clean")]
    format: Option<Format>,
    /// Fit images inside this square without enlarging them.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), requires = "quick_clean")]
    max_dimension: Option<u32>,
    #[arg(value_name = "FILE")]
    files: Vec<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let options = Options {
        overwrite: cli.overwrite,
        output_dir: cli.output_dir,
        format: cli.format.map(|f| match f {
            Format::Jpg => ImageFormat::Jpeg,
            Format::Webp => ImageFormat::WebP,
        }),
        max_dimension: cli.max_dimension,
    };
    let mut failed = 0;
    if cli.quick_clean {
        for (path, result) in processor::batch(&cli.files, &options) {
            match result {
                Ok(out) => println!("{}", out.display()),
                Err(e) => {
                    failed += 1;
                    eprintln!("{}: {e}", path.display());
                }
            }
        }
        let summary = format!("{} cleaned, {} failed", cli.files.len() - failed, failed);
        if let Err(e) = Notification::new()
            .appname("Privacy Dropzone")
            .icon(ui::APP_ID)
            .summary("Privacy Dropzone")
            .body(&summary)
            .show()
        {
            eprintln!("Desktop notification unavailable: {e}");
        }
    } else if cli.merge {
        match processor::merge(&cli.files, &options) {
            Ok(out) => println!("{}", out.display()),
            Err(e) => {
                failed += 1;
                eprintln!("Merge failed: {e}");
            }
        }
    } else if cli.inspect {
        for path in cli.files {
            match processor::read_regular(&path)
                .map_err(processor::Error::from)
                .and_then(|b| processor::image_clean::inspect(&b))
            {
                Ok(m) => println!(
                    "{}: {} tags, GPS {}, make {}, model {}, date/time {}",
                    path.display(),
                    m.tag_count,
                    m.gps,
                    m.make.as_deref().unwrap_or("unknown"),
                    m.model.as_deref().unwrap_or("unknown"),
                    m.date_time.as_deref().unwrap_or("unknown")
                ),
                Err(e) => {
                    failed += 1;
                    eprintln!("{}: {e}", path.display());
                }
            }
        }
    } else {
        return ui::run(cli.files);
    }
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dash_delimits_paths_and_quick_clean_requires_files() {
        let cli = Cli::try_parse_from(["pdz", "--quick-clean", "--", "-photo.jpg"]).unwrap();
        assert!(cli.quick_clean);
        assert_eq!(cli.files, [PathBuf::from("-photo.jpg")]);
        assert!(Cli::try_parse_from(["pdz", "--quick-clean"]).is_err());
    }

    #[test]
    fn gui_launch_accepts_empty_or_dash_delimited_files() {
        let empty = Cli::try_parse_from(["pdz"]).unwrap();
        assert!(!empty.quick_clean && !empty.merge && !empty.inspect);
        assert!(empty.files.is_empty());

        let with_files = Cli::try_parse_from(["pdz", "--", "-photo.jpg", "doc.pdf"]).unwrap();
        assert!(!with_files.quick_clean && !with_files.merge && !with_files.inspect);
        assert_eq!(
            with_files.files,
            [PathBuf::from("-photo.jpg"), PathBuf::from("doc.pdf")]
        );
    }
}
