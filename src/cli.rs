use crate::downloader::{
    is_interrupted, now_local, DownloaderConfig, HistoryOptions, InstaliveDownloader,
    InterruptedError, MergeOptions,
};
use crate::util::{create_job_directory, parse_range};
use crate::{log_info, log_warn};
use anyhow::{bail, Result};
use clap::{ArgAction, Parser, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Action {
    All,
    Live,
    Video,
    Audio,
    Merge,
    Check,
    Manual,
    Info,
    Import,
}

impl Action {
    fn is_auto_job(self) -> bool {
        matches!(self, Action::All | Action::Live | Action::Video)
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "instalive",
    version,
    about = "Download and recover Instagram Live MPEG-DASH streams.\n\nThe downloader is deliberately conservative: existing fragments are reused, downloads are committed atomically, and source fragments are only removed after ffmpeg and ffprobe have both accepted the merged file."
)]
pub struct Cli {
    /// URL of the Instagram DASH MPD (if omitted, prompts interactively)
    pub url: Option<String>,

    /// Action to perform
    #[arg(short = 'a', long = "action", value_enum, default_value_t = Action::All)]
    pub action: Action,

    /// Output root; all/live/video create a unique job subdirectory here
    #[arg(short = 'd', long = "dir", default_value = "downloads")]
    pub dir: PathBuf,

    /// Use --dir exactly (for resume, merge, or advanced workflows)
    #[arg(long = "exact-dir")]
    pub exact_dir: bool,

    /// Representation ID, label, 720p, source, best-bitrate, or best-resolution
    #[arg(short = 'q', long = "quality")]
    pub quality: Option<String>,

    /// List formats and exit
    #[arg(long = "list-formats")]
    pub list_formats: bool,

    /// Maximum media segments per track
    #[arg(long = "max-segments")]
    pub max_segments: Option<i64>,

    /// Alias for --max-segments 30
    #[arg(long = "debug")]
    pub debug: bool,

    /// History recovery start timestamp
    #[arg(long = "time")]
    pub start_timestamp: Option<i64>,

    /// Download threads (default: 8; 1 for serial downloads)
    #[arg(short = 't', long = "threads", alias = "workers", default_value_t = 8)]
    pub threads: usize,

    /// HTTP retry count
    #[arg(long = "retries", default_value_t = 4)]
    pub retries: usize,

    /// HTTP connect timeout in seconds
    #[arg(long = "connect-timeout", default_value_t = 10.0)]
    pub connect_timeout: f64,

    /// HTTP read timeout in seconds
    #[arg(long = "read-timeout", default_value_t = 30.0)]
    pub read_timeout: f64,

    /// Reuse --dir/mpd.mpd without contacting Instagram (for recovery/resume)
    #[arg(long = "offline")]
    pub offline: bool,

    /// Live monitor idle timeout in seconds
    #[arg(long = "idle-timeout", default_value_t = 30.0)]
    pub idle_timeout: f64,

    /// Timestamp backfill search radius
    #[arg(long = "search-radius", default_value_t = 5)]
    pub search_radius: i64,

    /// Maximum gap in segments during timestamp backfill
    #[arg(long = "max-gap-segments", default_value_t = 2)]
    pub max_gap_segments: usize,

    /// Custom merged MP4 filename
    #[arg(long = "output-name")]
    pub output_name: Option<String>,

    /// Replace an explicitly named output
    #[arg(long = "overwrite")]
    pub overwrite: bool,

    /// Merge available fragments despite gaps; missing segments are skipped
    #[arg(long = "force-merge")]
    pub force_merge: bool,

    /// Remove fragments after verified merge
    #[arg(long = "cleanup")]
    pub cleanup: bool,

    /// Timestamp range for --action manual (START,END or START:END)
    #[arg(long = "range", value_parser = parse_range, allow_hyphen_values = true)]
    pub manual_range: Option<(i64, i64)>,

    /// Source directory for --action import
    #[arg(long = "import-path")]
    pub import_path: Option<PathBuf>,

    /// Increase logging verbosity (-v or -vv)
    #[arg(short = 'v', long = "verbose", action = ArgAction::Count)]
    pub verbose: u8,
}

/// Translate the old `--action import:PATH` spelling to the validated CLI.
pub fn normalize_legacy_args(argv: &[String]) -> Vec<String> {
    let mut normalized = Vec::with_capacity(argv.len());
    let mut index = 0;
    while index < argv.len() {
        let value = &argv[index];
        if (value == "--action" || value == "-a") && index + 1 < argv.len() {
            let action = &argv[index + 1];
            if let Some(path) = action.strip_prefix("import:") {
                normalized.push(value.clone());
                normalized.push("import".to_string());
                normalized.push("--import-path".to_string());
                normalized.push(path.to_string());
                index += 2;
                continue;
            }
        }
        if let Some(path) = value.strip_prefix("--action=import:") {
            normalized.push("--action".to_string());
            normalized.push("import".to_string());
            normalized.push("--import-path".to_string());
            normalized.push(path.to_string());
        } else {
            normalized.push(value.clone());
        }
        index += 1;
    }
    normalized
}

pub fn clean_pasted_url(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn prompt_for_url() -> Result<String> {
    use std::io::{self, Write};
    let stdin = io::stdin();
    let mut line = String::new();
    loop {
        print!("Enter Instagram Live MPD URL: ");
        io::stdout().flush()?;
        line.clear();
        let bytes = stdin.read_line(&mut line)?;
        if bytes == 0 {
            bail!("No MPD URL provided");
        }
        let cleaned = clean_pasted_url(&line);
        if !cleaned.is_empty() {
            return Ok(cleaned);
        }
    }
}

pub fn run_action(args: &Cli) -> Result<i32> {
    let url = match &args.url {
        Some(u) => clean_pasted_url(u),
        None => prompt_for_url()?,
    };
    if url.is_empty() {
        bail!("MPD URL cannot be empty");
    }

    let max_segments = match args.max_segments {
        Some(v) if v <= 0 => bail!("--max-segments must be greater than zero"),
        Some(v) => Some(v as usize),
        None if args.debug => Some(30),
        None => None,
    };

    let started_at = now_local();
    let output_root = args.dir.clone();
    let save_path = if args.action.is_auto_job() && !args.exact_dir && !args.list_formats {
        let created = create_job_directory(&output_root, &url, started_at)?;
        let resolved = created.canonicalize().unwrap_or_else(|_| created.clone());
        log_info!("Job directory: {}", resolved.display());
        created
    } else {
        let resolved = output_root
            .canonicalize()
            .unwrap_or_else(|_| output_root.clone());
        log_info!("Working directory: {}", resolved.display());
        output_root.clone()
    };

    let mut downloader = InstaliveDownloader::new(DownloaderConfig {
        url,
        save_path,
        quality: args.quality.clone(),
        workers: args.threads,
        retries: args.retries,
        connect_timeout: args.connect_timeout,
        read_timeout: args.read_timeout,
        started_at,
        offline: args.offline,
    })?;

    if args.list_formats {
        downloader.print_formats();
        return Ok(0);
    }

    match args.action {
        Action::Info => {
            downloader.print_info();
            return Ok(0);
        }
        Action::Import => {
            let Some(ref import_path) = args.import_path else {
                bail!("--action import requires --import-path");
            };
            downloader.import_segments(import_path)?;
            return Ok(0);
        }
        Action::Check => {
            return Ok(if downloader.check() { 0 } else { 2 });
        }
        Action::Merge => {
            let complete = downloader.check();
            if !complete && !args.force_merge {
                bail!("Completeness check failed; fragments were kept and merge was skipped");
            }
            downloader.merge(&MergeOptions {
                overwrite: args.overwrite,
                cleanup: args.cleanup,
                output_name: args.output_name.clone(),
                output_dir: Some(output_root),
                force: args.force_merge,
            })?;
            return Ok(0);
        }
        Action::Manual => {
            let Some((start, end)) = args.manual_range else {
                bail!("--action manual requires --range START,END");
            };
            let step: i64 = if start <= end { 1 } else { -1 };
            let mut attempted = 0usize;
            let mut current = start;
            let video = downloader.video.clone();
            loop {
                if is_interrupted() {
                    return Err(InterruptedError.into());
                }
                let result = downloader.download_segment(&video, current);
                attempted += 1;
                if result.success() {
                    println!(
                        "Found video segment {}: {}",
                        current,
                        result.state.as_str()
                    );
                }
                if max_segments.is_some_and(|m| attempted >= m) {
                    break;
                }
                if current == end {
                    break;
                }
                current += step;
            }
            downloader.state.flush();
            return Ok(0);
        }
        Action::All | Action::Video | Action::Audio | Action::Live => {}
    }

    downloader.save_mpd()?;
    if matches!(args.action, Action::All | Action::Video | Action::Live) {
        let video = downloader.video.clone();
        downloader.download_init(&video)?;
    }
    if matches!(args.action, Action::All | Action::Audio | Action::Live) {
        let audio = downloader.audio.clone();
        downloader.download_init(&audio)?;
    }

    let history_options = HistoryOptions {
        max_segments,
        search_radius: args.search_radius.max(0),
        max_gap_segments: args.max_gap_segments.max(1),
        start_timestamp: args.start_timestamp,
    };

    match args.action {
        Action::Video => {
            let video = downloader.video.clone();
            downloader.download_history(&video, &history_options)?;
        }
        Action::Audio => {
            let audio = downloader.audio.clone();
            downloader.download_history(&audio, &history_options)?;
        }
        Action::Live => {
            downloader.monitor_live(args.idle_timeout)?;
        }
        Action::All => {
            if downloader.manifest.manifest_type == "dynamic" {
                downloader.monitor_live(args.idle_timeout)?;
                match downloader.refresh_manifest() {
                    Ok(_) => {
                        let _ = downloader.save_mpd();
                    }
                    Err(exc) => {
                        if exc.is::<InterruptedError>() {
                            return Err(exc);
                        }
                        log_warn!(
                            "Final MPD refresh failed; using the last saved manifest: {}",
                            exc
                        );
                    }
                }
            }
            let video = downloader.video.clone();
            let audio = downloader.audio.clone();
            downloader.download_history(&video, &history_options)?;
            downloader.download_history(&audio, &history_options)?;

            let complete = downloader.check();
            if !complete && !args.force_merge {
                bail!("Completeness check failed; fragments were kept and merge was skipped");
            }
            downloader.merge(&MergeOptions {
                overwrite: args.overwrite,
                cleanup: args.cleanup,
                output_name: args.output_name.clone(),
                output_dir: Some(output_root),
                force: args.force_merge,
            })?;
        }
        _ => unreachable!(),
    }

    Ok(0)
}
