use crate::manifest::{parse_manifest, Manifest, Representation};
use crate::state::StateStore;
use crate::util::{
    atomic_replace, capitalize, format_failure_list, human_delta, media_filename, median_i64,
    redact_url, render_template, url_path,
};
use crate::{log_error, log_info, log_warn};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, FixedOffset, Local};
use indicatif::{ProgressBar, ProgressStyle};
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::header::RETRY_AFTER;
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// FBPredictedMediaEndNumber can advertise one not-yet-published segment at the
/// live edge. Anything beyond that is treated as an incomplete recording.
pub const MAX_TERMINAL_NUMBER_SKEW: usize = 1;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static PART_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn set_interrupted() {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

#[derive(Debug)]
pub struct InterruptedError;

impl std::fmt::Display for InterruptedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Interrupted; completed fragments were kept")
    }
}

impl std::error::Error for InterruptedError {}

fn check_interrupted() -> Result<()> {
    if is_interrupted() {
        Err(InterruptedError.into())
    } else {
        Ok(())
    }
}

fn sleep_interruptible(duration: Duration) -> Result<()> {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        check_interrupted()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
    check_interrupted()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DownloadState {
    Downloaded,
    Exists,
    Missing,
    Failed,
}

impl DownloadState {
    pub fn as_str(&self) -> &'static str {
        match self {
            DownloadState::Downloaded => "downloaded",
            DownloadState::Exists => "exists",
            DownloadState::Missing => "missing",
            DownloadState::Failed => "failed",
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, DownloadState::Downloaded | DownloadState::Exists)
    }
}

#[derive(Debug, Clone)]
pub struct DownloadResult {
    pub state: DownloadState,
    pub status_code: Option<u16>,
    pub bytes_written: u64,
    pub error: Option<String>,
}

impl DownloadResult {
    pub fn success(&self) -> bool {
        self.state.is_success()
    }
}

#[derive(Debug, Clone)]
pub struct DownloaderConfig {
    pub url: String,
    pub save_path: PathBuf,
    pub quality: Option<String>,
    pub workers: usize,
    pub retries: usize,
    pub connect_timeout: f64,
    pub read_timeout: f64,
    pub started_at: DateTime<FixedOffset>,
    pub offline: bool,
}

#[derive(Debug, Clone)]
pub struct HistoryOptions {
    pub max_segments: Option<usize>,
    pub search_radius: i64,
    pub max_gap_segments: usize,
    pub start_timestamp: Option<i64>,
}

impl Default for HistoryOptions {
    fn default() -> Self {
        Self {
            max_segments: None,
            search_radius: 5,
            max_gap_segments: 2,
            start_timestamp: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MergeOptions {
    pub overwrite: bool,
    pub cleanup: bool,
    pub output_name: Option<String>,
    pub output_dir: Option<PathBuf>,
    pub force: bool,
}

pub struct InstaliveDownloader {
    pub url: String,
    pub save_path: PathBuf,
    pub workers: usize,
    pub retries: usize,
    pub started_at: DateTime<FixedOffset>,
    pub state: StateStore,
    pub mpd_text: String,
    pub manifest: Manifest,
    pub video: Representation,
    pub audio: Representation,
    client: Client,
    path_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

impl InstaliveDownloader {
    pub fn new(config: DownloaderConfig) -> Result<Self> {
        fs::create_dir_all(&config.save_path)?;
        let workers = config.workers.max(1);
        let client = Client::builder()
            .user_agent("instalive/2.0")
            .connect_timeout(Duration::from_secs_f64(config.connect_timeout.max(0.1)))
            .timeout(Duration::from_secs_f64(
                (config.connect_timeout + config.read_timeout).max(1.0),
            ))
            .pool_max_idle_per_host(workers)
            .build()?;

        let mut hasher = Sha256::new();
        hasher.update(url_path(&config.url).as_bytes());
        let source_id = format!("{:x}", hasher.finalize());
        let state = StateStore::open(config.save_path.join("download-state.json"), source_id)?;

        let (mpd_text, manifest) = if config.offline {
            let local_mpd = config.save_path.join("mpd.mpd");
            if !local_mpd.is_file() {
                bail!(
                    "Offline mode requires a saved manifest: {}",
                    local_mpd.display()
                );
            }
            let text = fs::read_to_string(&local_mpd)?;
            let parsed = parse_manifest(&text, &config.url)?;
            (text, parsed)
        } else {
            Self::fetch_manifest_with_client(&client, &config.url, config.retries)?
        };

        let video = Self::select_video_from(&manifest, config.quality.as_deref())?;
        let audio = manifest
            .representations
            .iter()
            .filter(|r| r.kind == "audio")
            .max_by_key(|r| r.bandwidth)
            .cloned()
            .ok_or_else(|| anyhow!("MPD contains no audio representation"))?;

        state.record_manifest(&[&video, &audio])?;

        Ok(Self {
            url: config.url,
            save_path: config.save_path,
            workers,
            retries: config.retries,
            started_at: config.started_at,
            state,
            mpd_text,
            manifest,
            video,
            audio,
            client,
            path_locks: Mutex::new(HashMap::new()),
        })
    }

    fn lock_for(&self, path: &Path) -> Arc<Mutex<()>> {
        let mut guard = self.path_locks.lock().unwrap();
        guard
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn is_retryable_status(status: StatusCode) -> bool {
        matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
    }

    fn retry_delay(attempt: usize, retry_after: Option<&str>) -> Duration {
        if let Some(val) = retry_after {
            if let Ok(secs) = val.trim().parse::<f64>() {
                if secs >= 0.0 {
                    return Duration::from_secs_f64(secs.min(120.0));
                }
            }
        }
        let secs = (0.5 * (1u64 << attempt.min(10)) as f64).min(120.0);
        Duration::from_secs_f64(secs)
    }

    fn get_with_retries(
        client: &Client,
        url: &str,
        retries: usize,
    ) -> Result<reqwest::blocking::Response> {
        let mut attempt = 0usize;
        loop {
            check_interrupted()?;
            match client.get(url).send() {
                Ok(resp) => {
                    let status = resp.status();
                    if Self::is_retryable_status(status) && attempt < retries {
                        let retry_after = resp
                            .headers()
                            .get(RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let delay = Self::retry_delay(attempt, retry_after.as_deref());
                        attempt += 1;
                        sleep_interruptible(delay)?;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    if attempt < retries {
                        let delay = Self::retry_delay(attempt, None);
                        attempt += 1;
                        sleep_interruptible(delay)?;
                        continue;
                    }
                    return Err(err.into());
                }
            }
        }
    }

    fn fetch_manifest_with_client(
        client: &Client,
        url: &str,
        retries: usize,
    ) -> Result<(String, Manifest)> {
        log_info!("Fetching MPD: {}", redact_url(url));
        let response = Self::get_with_retries(client, url, retries)?;
        let response = response.error_for_status()?;
        let text = response.text()?;
        let manifest = parse_manifest(&text, url)?;
        Ok((text, manifest))
    }

    pub fn fetch_manifest(&mut self) -> Result<Manifest> {
        let (text, manifest) =
            Self::fetch_manifest_with_client(&self.client, &self.url, self.retries)?;
        self.mpd_text = text;
        Ok(manifest)
    }

    pub fn refresh_manifest(&mut self) -> Result<(Manifest, Representation, Representation, usize)> {
        let manifest = self.fetch_manifest()?;
        let video = manifest
            .representations
            .iter()
            .find(|item| item.id == self.video.id)
            .cloned()
            .ok_or_else(|| anyhow!("Selected video representation disappeared: {}", self.video.id))?;
        let audio = manifest
            .representations
            .iter()
            .find(|item| item.id == self.audio.id)
            .cloned()
            .ok_or_else(|| anyhow!("Selected audio representation disappeared: {}", self.audio.id))?;
        let added = self.state.record_manifest(&[&video, &audio])?;
        self.manifest = manifest.clone();
        self.video = video.clone();
        self.audio = audio.clone();
        Ok((manifest, video, audio, added))
    }

    pub fn videos(&self) -> Vec<&Representation> {
        self.manifest
            .representations
            .iter()
            .filter(|item| item.kind == "video")
            .collect()
    }

    pub fn select_video_from(manifest: &Manifest, quality: Option<&str>) -> Result<Representation> {
        let videos: Vec<&Representation> = manifest
            .representations
            .iter()
            .filter(|item| item.kind == "video")
            .collect();
        if videos.is_empty() {
            bail!("MPD contains no video representation");
        }
        let quality = match quality {
            None | Some("") | Some("best") | Some("best-resolution") => {
                return Ok((*videos
                    .iter()
                    .max_by_key(|item| {
                        (
                            item.width as u64 * item.height as u64,
                            item.width,
                            item.bandwidth,
                        )
                    })
                    .unwrap())
                .clone());
            }
            Some(q) => q,
        };
        if quality == "source" {
            let sources: Vec<&&Representation> = videos
                .iter()
                .filter(|item| item.label.to_lowercase().contains("source"))
                .collect();
            if sources.is_empty() {
                bail!("This MPD does not advertise a Source representation");
            }
            return Ok((**sources.iter().max_by_key(|item| item.bandwidth).unwrap()).clone());
        }
        if quality == "best-bitrate" {
            return Ok((*videos.iter().max_by_key(|item| item.bandwidth).unwrap()).clone());
        }
        if let Some(exact) = videos.iter().find(|item| item.id == quality) {
            return Ok((*exact).clone());
        }
        let quality_lower = quality.to_lowercase();
        let label_matches: Vec<&&Representation> = videos
            .iter()
            .filter(|item| item.label.to_lowercase() == quality_lower)
            .collect();
        if !label_matches.is_empty() {
            return Ok((**label_matches
                .iter()
                .max_by_key(|item| item.bandwidth)
                .unwrap())
            .clone());
        }
        static HEIGHT_RE: OnceLock<Regex> = OnceLock::new();
        let re = HEIGHT_RE.get_or_init(|| Regex::new(r"^(\d+)p$").unwrap());
        if let Some(caps) = re.captures(&quality_lower) {
            let height: u32 = caps[1].parse().unwrap_or(0);
            let matches: Vec<&&Representation> = videos
                .iter()
                .filter(|item| {
                    item.height == height || item.label.to_lowercase().starts_with(&quality_lower)
                })
                .collect();
            if !matches.is_empty() {
                return Ok((**matches.iter().max_by_key(|item| item.bandwidth).unwrap()).clone());
            }
        }
        let choices = videos
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!("Unknown quality {quality:?}. Representation IDs: {choices}")
    }

    pub fn print_formats(&self) {
        println!("Available video representations:");
        let mut videos = self.videos();
        videos.sort_by_key(|v| (v.width as u64 * v.height as u64, v.bandwidth));
        for item in videos {
            let selected = if item.id == self.video.id { "*" } else { " " };
            println!(
                "{selected} {:16} {:10} {} fps  {:8.1} kbps  {}",
                item.id,
                item.resolution(),
                format_fps(item.frame_rate),
                item.bandwidth as f64 / 1000.0,
                item.label
            );
        }
    }

    pub fn print_info(&self) {
        let manifest = &self.manifest;
        println!("URL: {}", redact_url(&self.url));
        println!("Type: {}", manifest.manifest_type);
        if let Some(start) = manifest.availability_start {
            println!(
                "Availability start: {} ({})",
                start.to_rfc3339(),
                human_delta(start, None)
            );
        }
        if let Some(end) = manifest.availability_end {
            println!(
                "Availability end:   {} ({})",
                end.to_rfc3339(),
                human_delta(end, None)
            );
        }
        if let Some(duration) = manifest.media_duration {
            println!("Media duration: {duration:.3}s");
        }
        self.print_formats();
        println!("Selected video: {}", self.video.id);
        println!("Selected audio: {}", self.audio.id);
        println!("Visible video segments: {}", self.video.segments.len());
        println!("Visible audio segments: {}", self.audio.segments.len());
    }

    pub fn save_mpd(&self) -> Result<()> {
        let temporary = self.save_path.join("mpd.mpd.tmp");
        fs::write(&temporary, &self.mpd_text)?;
        atomic_replace(&temporary, &self.save_path.join("mpd.mpd"))?;
        Ok(())
    }

    pub fn init_url(&self, representation: &Representation) -> String {
        representation.initialization.clone()
    }

    pub fn segment_url(&self, representation: &Representation, timestamp: i64) -> String {
        render_template(&representation.media, &representation.id, Some(timestamp), None)
    }

    pub fn number_segment_url(&self, representation: &Representation, number: i64) -> Result<String> {
        let Some(ref template) = representation.number_media else {
            bail!("Representation {} has no Number template", representation.id);
        };
        Ok(render_template(
            template,
            &representation.id,
            None,
            Some(number),
        ))
    }

    fn download_file(&self, url: &str, directory: &Path) -> DownloadResult {
        if is_interrupted() {
            return DownloadResult {
                state: DownloadState::Failed,
                status_code: None,
                bytes_written: 0,
                error: Some("interrupted".to_string()),
            };
        }
        let destination = directory.join(media_filename(url));
        if let Err(e) = fs::create_dir_all(directory) {
            return DownloadResult {
                state: DownloadState::Failed,
                status_code: None,
                bytes_written: 0,
                error: Some(e.to_string()),
            };
        }
        let lock = self.lock_for(&destination);
        let _guard = lock.lock().unwrap();

        if let Ok(meta) = fs::metadata(&destination) {
            if meta.is_file() && meta.len() > 0 {
                return DownloadResult {
                    state: DownloadState::Exists,
                    status_code: None,
                    bytes_written: meta.len(),
                    error: None,
                };
            }
        }

        let part_id = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = destination
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("segment");
        let temporary = destination.with_file_name(format!("{file_name}.{part_id}.part"));

        let outcome: Result<DownloadResult> = (|| {
            let mut response = Self::get_with_retries(&self.client, url, self.retries)?;
            let status = response.status();
            if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                return Ok(DownloadResult {
                    state: DownloadState::Missing,
                    status_code: Some(status.as_u16()),
                    bytes_written: 0,
                    error: None,
                });
            }
            if !status.is_success() {
                bail!("HTTP {}", status);
            }
            let expected_len = response.content_length();
            let mut written: u64 = 0;
            {
                let mut output = File::create(&temporary)?;
                let mut buf = vec![0u8; 256 * 1024];
                loop {
                    if is_interrupted() {
                        return Err(InterruptedError.into());
                    }
                    let n = response.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    output.write_all(&buf[..n])?;
                    written += n as u64;
                }
                output.flush()?;
            }
            if let Some(expected) = expected_len {
                if written != expected {
                    bail!("short download: expected {expected} bytes, wrote {written}");
                }
            }
            if written == 0 {
                bail!("empty response body");
            }
            atomic_replace(&temporary, &destination)?;
            Ok(DownloadResult {
                state: DownloadState::Downloaded,
                status_code: Some(status.as_u16()),
                bytes_written: written,
                error: None,
            })
        })();

        match outcome {
            Ok(res) => res,
            Err(err) => {
                let _ = fs::remove_file(&temporary);
                DownloadResult {
                    state: DownloadState::Failed,
                    status_code: None,
                    bytes_written: 0,
                    error: Some(err.to_string()),
                }
            }
        }
    }

    pub fn download_init(&self, representation: &Representation) -> Result<DownloadResult> {
        let result = self.download_file(
            &self.init_url(representation),
            &self.save_path.join(&representation.kind),
        );
        check_interrupted()?;
        if !result.success() {
            bail!(
                "Failed to download {} init segment: {:?}",
                representation.kind,
                result
            );
        }
        Ok(result)
    }

    pub fn download_segment(&self, representation: &Representation, timestamp: i64) -> DownloadResult {
        let url = self.segment_url(representation, timestamp);
        let result = self.download_file(&url, &self.save_path.join(&representation.kind));
        if result.success() {
            self.state
                .record_completed(representation, &timestamp.to_string());
        }
        result
    }

    fn download_number_segment(&self, representation: &Representation, number: i64) -> DownloadResult {
        let url = match self.number_segment_url(representation, number) {
            Ok(u) => u,
            Err(e) => {
                return DownloadResult {
                    state: DownloadState::Failed,
                    status_code: None,
                    bytes_written: 0,
                    error: Some(e.to_string()),
                };
            }
        };
        let result = self.download_file(&url, &self.save_path.join(&representation.kind));
        if result.success() {
            self.state
                .record_completed(representation, &format!("number:{number}"));
        }
        result
    }

    pub fn number_timestamp_candidates(
        &self,
        representation: &Representation,
        number: i64,
        radius: i64,
    ) -> Vec<i64> {
        let Some(number_end) = representation.number_end else {
            return Vec::new();
        };
        if representation.segments.is_empty() {
            return Vec::new();
        }
        let visible_start_number = number_end - representation.segments.len() as i64 + 1;
        let visible_start = representation.segments[0].timestamp;
        let durations: Vec<i64> = representation.segments.iter().map(|s| s.duration).collect();
        let nominal = median_i64(&durations).round() as i64;
        let predicted = visible_start - (visible_start_number - number) * nominal;

        let mut offsets = Vec::with_capacity((radius.max(0) as usize) * 2 + 1);
        offsets.push(0);
        for offset in 1..=radius.max(0) {
            offsets.push(-offset);
            offsets.push(offset);
        }
        offsets
            .into_iter()
            .filter_map(|offset| {
                let candidate = predicted + offset;
                if candidate > 0 {
                    Some(candidate)
                } else {
                    None
                }
            })
            .collect()
    }

    fn download_number_timestamp_fallback(
        &self,
        representation: &Representation,
        number: i64,
    ) -> DownloadResult {
        let number_url = match self.number_segment_url(representation, number) {
            Ok(u) => u,
            Err(e) => {
                return DownloadResult {
                    state: DownloadState::Failed,
                    status_code: None,
                    bytes_written: 0,
                    error: Some(e.to_string()),
                };
            }
        };
        let kind_dir = self.save_path.join(&representation.kind);
        let destination = kind_dir.join(media_filename(&number_url));
        for timestamp in self.number_timestamp_candidates(representation, number, 100) {
            if is_interrupted() {
                break;
            }
            let seg_url = self.segment_url(representation, timestamp);
            let result = self.download_file(&seg_url, &kind_dir);
            if !result.success() {
                continue;
            }
            let source = kind_dir.join(media_filename(&seg_url));
            if source != destination {
                let lock = self.lock_for(&destination);
                let _guard = lock.lock().unwrap();
                if !destination.exists() {
                    if let Err(e) = fs::copy(&source, &destination) {
                        log_warn!(
                            "Failed copying fallback segment {} to {}: {}",
                            source.display(),
                            destination.display(),
                            e
                        );
                        continue;
                    }
                }
            }
            self.state
                .record_completed(representation, &format!("number:{number}"));
            log_info!(
                "{} Number {} recovered via time URL at timestamp {}",
                capitalize(&representation.kind),
                number,
                timestamp
            );
            return DownloadResult {
                state: DownloadState::Downloaded,
                status_code: result.status_code,
                bytes_written: result.bytes_written,
                error: None,
            };
        }
        DownloadResult {
            state: DownloadState::Failed,
            status_code: None,
            bytes_written: 0,
            error: Some("Number and time URL probes failed".to_string()),
        }
    }

    fn ordered_downloads<I, F, C>(
        &self,
        identifiers: I,
        max_segments: Option<usize>,
        download: F,
        mut on_result: C,
    ) -> Result<()>
    where
        I: IntoIterator<Item = i64>,
        F: Fn(i64) -> DownloadResult + Sync,
        C: FnMut(i64, DownloadResult) -> ControlFlow<()>,
    {
        let mut iter = identifiers.into_iter();
        let cancelled = AtomicBool::new(false);
        type Job = (i64, mpsc::SyncSender<DownloadResult>);
        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let job_rx = Mutex::new(job_rx);

        let mut interrupted = false;

        thread::scope(|scope| {
            for _ in 0..self.workers {
                scope.spawn(|| loop {
                    let job = {
                        let guard = job_rx.lock().unwrap();
                        guard.recv()
                    };
                    let Ok((id, reply_tx)) = job else {
                        break;
                    };
                    if cancelled.load(Ordering::Relaxed) || is_interrupted() {
                        continue;
                    }
                    let result = download(id);
                    let _ = reply_tx.send(result);
                });
            }

            let mut pending: VecDeque<(i64, mpsc::Receiver<DownloadResult>)> = VecDeque::new();
            let mut usable = 0usize;

            loop {
                if is_interrupted() {
                    interrupted = true;
                    cancelled.store(true, Ordering::Relaxed);
                    break;
                }
                let capacity = match max_segments {
                    Some(max) => self.workers.min(max.saturating_sub(usable)),
                    None => self.workers,
                };
                while pending.len() < capacity {
                    let Some(id) = iter.next() else {
                        break;
                    };
                    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                    if job_tx.send((id, reply_tx)).is_err() {
                        break;
                    }
                    pending.push_back((id, reply_rx));
                }
                let Some((id, reply_rx)) = pending.pop_front() else {
                    break;
                };
                let Ok(result) = reply_rx.recv() else {
                    if is_interrupted() {
                        interrupted = true;
                    }
                    break;
                };
                if result.success() {
                    usable += 1;
                }
                if let ControlFlow::Break(()) = on_result(id, result) {
                    cancelled.store(true, Ordering::Relaxed);
                    break;
                }
            }

            drop(job_tx);
        });

        self.state.flush();
        if interrupted || is_interrupted() {
            return Err(InterruptedError.into());
        }
        Ok(())
    }

    pub fn download_known(
        &self,
        representation: &Representation,
        max_segments: Option<usize>,
    ) -> Result<(usize, usize)> {
        let mut timestamps: Vec<i64> = self.state.seen(representation).into_keys().collect();
        timestamps.sort_unstable_by(|a, b| b.cmp(a));
        if let Some(max) = max_segments {
            timestamps.truncate(max);
        }
        let mut successes = 0usize;
        let mut failures = 0usize;
        self.ordered_downloads(
            timestamps,
            None,
            |ts| self.download_segment(representation, ts),
            |timestamp, result| {
                if result.success() {
                    successes += 1;
                } else {
                    failures += 1;
                    let detail = result
                        .error
                        .as_deref()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default();
                    log_warn!(
                        "{} segment {}: {}{}",
                        representation.kind,
                        timestamp,
                        result.state.as_str(),
                        detail
                    );
                }
                ControlFlow::Continue(())
            },
        )?;
        Ok((successes, failures))
    }

    pub fn download_number_window(&self, representation: &Representation) -> Result<(usize, usize)> {
        let (Some(_), Some(number_end)) = (&representation.number_media, representation.number_end)
        else {
            return self.download_known(representation, None);
        };
        let start = (number_end - representation.segments.len() as i64 + 1).max(1);
        let numbers: Vec<i64> = (start..=number_end).collect();
        let mut successes = 0usize;
        let mut failures = 0usize;
        let mut failed_numbers: Vec<(i64, String)> = Vec::new();

        self.ordered_downloads(
            numbers,
            None,
            |number| {
                let mut result = self.download_number_segment(representation, number);
                if !result.success() && result.state != DownloadState::Missing && !is_interrupted()
                {
                    let fallback = self.download_number_timestamp_fallback(representation, number);
                    if fallback.success() {
                        result = fallback;
                    }
                }
                result
            },
            |number, result| {
                if result.success() {
                    successes += 1;
                } else {
                    failures += 1;
                    failed_numbers.push((
                        number,
                        result
                            .error
                            .unwrap_or_else(|| result.state.as_str().to_string()),
                    ));
                }
                ControlFlow::Continue(())
            },
        )?;

        if !failed_numbers.is_empty() {
            failed_numbers.sort_by_key(|(n, _)| *n);
            log_warn!(
                "{} Number window failures: {}",
                capitalize(&representation.kind),
                format_failure_list(
                    failed_numbers.iter().map(|(n, d)| format!("{n} ({d})")),
                    20
                )
            );
        }
        Ok((successes, failures))
    }

    pub fn candidate_timestamps(
        &self,
        current: i64,
        intervals: &[i64],
        search_radius: i64,
        max_gap_segments: usize,
    ) -> Vec<i64> {
        let nominal = median_i64(intervals);
        let mut offsets = Vec::with_capacity((search_radius.max(0) as usize) * 2 + 1);
        offsets.push(0);
        for offset in 1..=search_radius.max(0) {
            offsets.push(-offset);
            offsets.push(offset);
        }
        let mut candidates = Vec::new();
        for gap in 1..=max_gap_segments {
            let mut centers = Vec::new();
            for &interval in intervals.iter().take(4) {
                let c = current - interval * gap as i64;
                if !centers.contains(&c) {
                    centers.push(c);
                }
            }
            let nom_center = current - (nominal * gap as f64).round() as i64;
            if !centers.contains(&nom_center) {
                centers.push(nom_center);
            }
            for center in centers {
                for &offset in &offsets {
                    let candidate = center + offset;
                    if candidate > 0 && !candidates.contains(&candidate) {
                        candidates.push(candidate);
                    }
                }
            }
        }
        candidates
    }

    fn recover_number_segment(&self, representation: &Representation, number: i64) -> DownloadResult {
        let mut result = self.download_number_segment(representation, number);
        for retry in 0..self.retries.min(3) {
            if result.success() || result.state == DownloadState::Missing || is_interrupted() {
                break;
            }
            let delay_secs = (0.25 * (1u64 << retry) as f64).min(2.0);
            log_warn!(
                "{} Number {} failed (attempt {}); retrying in {:.2}s: {}",
                capitalize(&representation.kind),
                number,
                retry + 1,
                delay_secs,
                result.error.as_deref().unwrap_or(result.state.as_str())
            );
            if sleep_interruptible(Duration::from_secs_f64(delay_secs)).is_err() {
                break;
            }
            result = self.download_number_segment(representation, number);
        }
        if !result.success() && result.state != DownloadState::Missing && !is_interrupted() {
            let fallback = self.download_number_timestamp_fallback(representation, number);
            if fallback.success() {
                result = fallback;
            }
        }
        let key = format!("number:{number}");
        if result.success() {
            self.state.record_completed(representation, &key);
        } else if result.state == DownloadState::Missing {
            self.state.clear_failed(representation, &key);
        } else if !is_interrupted() {
            self.state.record_failed(
                representation,
                &key,
                result.error.as_deref().unwrap_or(result.state.as_str()),
            );
        }
        result
    }

    pub fn download_number_history(
        &self,
        representation: &Representation,
        max_segments: Option<usize>,
        missing_limit: usize,
    ) -> Result<usize> {
        let (Some(_), Some(highest)) = (&representation.number_media, representation.number_end)
        else {
            bail!("Number template is unavailable");
        };
        let started = Instant::now();
        let mut stats: HashMap<DownloadState, usize> = HashMap::new();
        let mut usable = 0usize;
        let mut lowest: Option<i64> = None;
        let mut misses = 0usize;
        let mut consecutive_failures = 0usize;
        let mut not_found_numbers: Vec<i64> = Vec::new();
        let mut failed_numbers: Vec<i64> = Vec::new();

        log_info!(
            "{} Number backfill: trying {} down to 1 with {} threads (stop after {} consecutive 404s)",
            capitalize(&representation.kind),
            highest,
            self.workers,
            missing_limit
        );

        let range = (1..=highest).rev();
        self.ordered_downloads(
            range,
            max_segments,
            |number| self.recover_number_segment(representation, number),
            |number, result| {
                *stats.entry(result.state).or_insert(0) += 1;
                if result.success() {
                    usable += 1;
                    lowest = Some(number);
                    misses = 0;
                    consecutive_failures = 0;
                    if usable <= 3 || usable % 10 == 0 || number <= 10 {
                        let probes: usize = stats.values().sum();
                        log_info!(
                            "{} Number {}/{}: {}, usable={}, probes={}",
                            capitalize(&representation.kind),
                            number,
                            highest,
                            result.state.as_str(),
                            usable,
                            probes
                        );
                    }
                    return ControlFlow::Continue(());
                }
                if result.state == DownloadState::Missing {
                    self.state
                        .clear_failed(representation, &format!("number:{number}"));
                    not_found_numbers.push(number);
                    misses += 1;
                    consecutive_failures = 0;
                    if misses >= missing_limit {
                        log_info!(
                            "{} Number backfill reached retention boundary near number {}",
                            capitalize(&representation.kind),
                            number
                        );
                        return ControlFlow::Break(());
                    }
                    return ControlFlow::Continue(());
                }
                let detail = result
                    .error
                    .as_deref()
                    .unwrap_or(result.state.as_str());
                log_warn!(
                    "{} Number {} failed; continuing recovery: {}",
                    capitalize(&representation.kind),
                    number,
                    detail
                );
                failed_numbers.push(number);
                self.state
                    .record_failed(representation, &format!("number:{number}"), detail);
                misses = 0;
                consecutive_failures += 1;
                if consecutive_failures >= missing_limit {
                    log_warn!(
                        "{} Number backfill stopped after {} consecutive download failures",
                        capitalize(&representation.kind),
                        consecutive_failures
                    );
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            },
        )?;

        self.state.flush();
        let low_str = lowest.map(|v| v.to_string()).unwrap_or_else(|| "n/a".to_string());
        let high_str = if lowest.is_some() {
            highest.to_string()
        } else {
            "n/a".to_string()
        };
        log_info!(
            "{} Number history summary: usable={}, downloaded={}, reused={}, not-found={}, failed={}, range={}..{}, elapsed={:.1}s",
            capitalize(&representation.kind),
            usable,
            stats.get(&DownloadState::Downloaded).copied().unwrap_or(0),
            stats.get(&DownloadState::Exists).copied().unwrap_or(0),
            stats.get(&DownloadState::Missing).copied().unwrap_or(0),
            stats.get(&DownloadState::Failed).copied().unwrap_or(0),
            low_str,
            high_str,
            started.elapsed().as_secs_f64()
        );
        if !not_found_numbers.is_empty() {
            not_found_numbers.sort_unstable();
            log_info!(
                "{} Number not found IDs: {}",
                capitalize(&representation.kind),
                format_failure_list(&not_found_numbers, 20)
            );
        }
        if !failed_numbers.is_empty() {
            failed_numbers.sort_unstable();
            log_error!(
                "{} Number download failure IDs: {}",
                capitalize(&representation.kind),
                format_failure_list(&failed_numbers, 20)
            );
        }
        Ok(usable)
    }

    pub fn download_history(
        &self,
        representation: &Representation,
        options: &HistoryOptions,
    ) -> Result<usize> {
        if representation.number_media.is_some() && representation.number_end.is_some() {
            return self.download_number_history(representation, options.max_segments, 3);
        }
        let started = Instant::now();
        let seen = self.state.seen(representation);
        if seen.is_empty() {
            log_warn!("No {} timeline points are available", representation.kind);
            return Ok(0);
        }
        let mut exact: Vec<i64> = if let Some(start_ts) = options.start_timestamp {
            vec![start_ts]
        } else {
            let mut keys: Vec<i64> = seen.keys().copied().collect();
            keys.sort_unstable_by(|a, b| b.cmp(a));
            keys
        };
        let mut stats: HashMap<DownloadState, usize> = HashMap::new();
        let mut failures: Vec<(i64, String)> = Vec::new();
        let mut usable = 0usize;
        let mut oldest: Option<i64> = None;
        let mut newest: Option<i64> = None;

        let finish = |reason: &str,
                      stats: &HashMap<DownloadState, usize>,
                      failures: &mut Vec<(i64, String)>,
                      usable: usize,
                      oldest: Option<i64>,
                      newest: Option<i64>|
         -> usize {
            self.state.flush();
            let elapsed = started.elapsed().as_secs_f64();
            log_info!("{} history stop: {}", capitalize(&representation.kind), reason);
            log_info!(
                "{} history summary: usable={}, downloaded={}, reused={}, not-found probes={}, failed={}, oldest={}, newest={}, elapsed={:.1}s",
                capitalize(&representation.kind),
                usable,
                stats.get(&DownloadState::Downloaded).copied().unwrap_or(0),
                stats.get(&DownloadState::Exists).copied().unwrap_or(0),
                stats.get(&DownloadState::Missing).copied().unwrap_or(0),
                stats.get(&DownloadState::Failed).copied().unwrap_or(0),
                oldest.map(|v| v.to_string()).unwrap_or_else(|| "n/a".to_string()),
                newest.map(|v| v.to_string()).unwrap_or_else(|| "n/a".to_string()),
                elapsed
            );
            if !failures.is_empty() {
                failures.sort_by_key(|(ts, _)| *ts);
                log_warn!(
                    "{} segment failures: {}",
                    capitalize(&representation.kind),
                    format_failure_list(
                        failures.iter().map(|(ts, d)| format!("{ts} ({d})")),
                        20
                    )
                );
            }
            usable
        };

        let mut visible_timestamps: Vec<i64> = seen.keys().copied().collect();
        visible_timestamps.sort_unstable();
        let mut duration_counts: HashMap<i64, usize> = HashMap::new();
        for &d in seen.values() {
            *duration_counts.entry(d).or_insert(0) += 1;
        }
        let mut dur_pairs: Vec<(i64, usize)> = duration_counts.into_iter().collect();
        dur_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let dur_str = dur_pairs
            .iter()
            .map(|(v, c)| format!("{v}x{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        log_info!(
            "{} history: {} observed timeline points, range={}..{}, durations={}",
            capitalize(&representation.kind),
            seen.len(),
            visible_timestamps[0],
            visible_timestamps[visible_timestamps.len() - 1],
            dur_str
        );
        if let Some(start_ts) = options.start_timestamp {
            log_info!(
                "{} history: manual starting timestamp={}",
                capitalize(&representation.kind),
                start_ts
            );
        }

        log_info!(
            "{} exact timeline download: {} threads",
            capitalize(&representation.kind),
            self.workers
        );
        self.ordered_downloads(
            exact.iter().copied(),
            options.max_segments,
            |ts| self.download_segment(representation, ts),
            |timestamp, result| {
                *stats.entry(result.state).or_insert(0) += 1;
                if result.success() {
                    usable += 1;
                    oldest = Some(oldest.map_or(timestamp, |o| o.min(timestamp)));
                    newest = Some(newest.map_or(timestamp, |n| n.max(timestamp)));
                } else {
                    log_warn!(
                        "Known {} segment {} is {}",
                        representation.kind,
                        timestamp,
                        result.state.as_str()
                    );
                    failures.push((
                        timestamp,
                        result
                            .error
                            .unwrap_or_else(|| result.state.as_str().to_string()),
                    ));
                }
                ControlFlow::Continue(())
            },
        )?;

        if let Some(max) = options.max_segments {
            if usable >= max {
                return Ok(finish(
                    &format!("reached --max-segments={max} during exact timeline phase"),
                    &stats,
                    &mut failures,
                    usable,
                    oldest,
                    newest,
                ));
            }
        }

        log_info!(
            "{} exact timeline complete: usable={}, downloaded={}, reused={}, unavailable={}",
            capitalize(&representation.kind),
            usable,
            stats.get(&DownloadState::Downloaded).copied().unwrap_or(0),
            stats.get(&DownloadState::Exists).copied().unwrap_or(0),
            stats.get(&DownloadState::Missing).copied().unwrap_or(0)
                + stats.get(&DownloadState::Failed).copied().unwrap_or(0)
        );

        let mut interval_counter: HashMap<i64, usize> = HashMap::new();
        let max_seen_dur = seen.values().copied().max().unwrap_or(0) as f64;
        for &d in seen.values() {
            *interval_counter.entry(d).or_insert(0) += 1;
        }
        for pair in visible_timestamps.windows(2) {
            let diff = pair[1] - pair[0];
            if (diff as f64) <= max_seen_dur * 1.5 {
                *interval_counter.entry(diff).or_insert(0) += 1;
            }
        }
        let mut interval_pairs: Vec<(i64, usize)> = interval_counter
            .into_iter()
            .filter(|(v, _)| *v > 0)
            .collect();
        interval_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let intervals: Vec<i64> = interval_pairs.into_iter().map(|(v, _)| v).collect();
        if intervals.is_empty() {
            return Ok(finish(
                "no usable segment interval was found",
                &stats,
                &mut failures,
                usable,
                oldest,
                newest,
            ));
        }

        log_info!(
            "{} backfill: preferred intervals={:?}, search radius=+/- {}, max gap={} segment(s)",
            capitalize(&representation.kind),
            &intervals[..intervals.len().min(4)],
            options.search_radius,
            options.max_gap_segments
        );

        exact.sort_unstable();
        let mut current = exact[0];
        let mut recovered = 0usize;
        while options.max_segments.is_none_or(|max| usable < max) {
            check_interrupted()?;
            let mut found: Option<i64> = None;
            let candidates = self.candidate_timestamps(
                current,
                &intervals,
                options.search_radius,
                options.max_gap_segments,
            );
            let mut attempts = 0usize;
            for &candidate in &candidates {
                check_interrupted()?;
                attempts += 1;
                let result = self.download_segment(representation, candidate);
                *stats.entry(result.state).or_insert(0) += 1;
                if result.success() {
                    usable += 1;
                    oldest = Some(oldest.map_or(candidate, |o| o.min(candidate)));
                    newest = Some(newest.map_or(candidate, |n| n.max(candidate)));
                    found = Some(candidate);
                    recovered += 1;
                    log_info!(
                        "{} backfill #{}: t={}, step={}, result={}, candidates tried={}/{}, usable total={}",
                        capitalize(&representation.kind),
                        recovered,
                        candidate,
                        current - candidate,
                        result.state.as_str(),
                        attempts,
                        candidates.len(),
                        usable
                    );
                    break;
                } else {
                    failures.push((
                        candidate,
                        result
                            .error
                            .clone()
                            .unwrap_or_else(|| result.state.as_str().to_string()),
                    ));
                }
                if result.state == DownloadState::Failed {
                    return Ok(finish(
                        &format!(
                            "network/storage error while probing t={candidate}: {}",
                            result.error.as_deref().unwrap_or("unknown")
                        ),
                        &stats,
                        &mut failures,
                        usable,
                        oldest,
                        newest,
                    ));
                }
            }
            match found {
                None => {
                    return Ok(finish(
                        &format!(
                            "no older segment found after {attempts} bounded probes before t={current}; likely reached the stream beginning or CDN retention boundary"
                        ),
                        &stats,
                        &mut failures,
                        usable,
                        oldest,
                        newest,
                    ));
                }
                Some(f) => current = f,
            }
        }
        Ok(finish(
            &format!("reached --max-segments={}", options.max_segments.unwrap_or(0)),
            &stats,
            &mut failures,
            usable,
            oldest,
            newest,
        ))
    }

    pub fn monitor_live(&mut self, idle_timeout: f64) -> Result<()> {
        let mut idle_since = Instant::now();
        let mut update_period = 1.0f64;
        loop {
            check_interrupted()?;
            let (manifest, video, audio, added) = match self.refresh_manifest() {
                Ok(v) => v,
                Err(exc) => {
                    if exc.is::<InterruptedError>() {
                        return Err(exc);
                    }
                    let elapsed = idle_since.elapsed().as_secs_f64();
                    log_warn!("Live MPD refresh failed after {:.1}s: {}", elapsed, exc);
                    if elapsed >= idle_timeout {
                        log_warn!(
                            "Stopping live monitoring after {:.1}s without a fresh MPD",
                            elapsed
                        );
                        return Ok(());
                    }
                    sleep_interruptible(Duration::from_secs_f64(update_period.clamp(1.0, 5.0)))?;
                    continue;
                }
            };
            self.save_mpd()?;
            update_period = manifest.minimum_update_period.max(1.0);
            if video.number_media.is_some() && video.number_end.is_some() {
                self.download_number_window(&video)?;
                self.download_number_window(&audio)?;
            } else {
                self.download_known(&video, None)?;
                self.download_known(&audio, None)?;
            }
            if added > 0 {
                idle_since = Instant::now();
            }
            if manifest.manifest_type != "dynamic" {
                log_info!("MPD is static; live monitoring is complete");
                return Ok(());
            }
            if idle_since.elapsed().as_secs_f64() >= idle_timeout {
                log_info!(
                    "No new timeline points for {:.1}s; stopping live monitoring",
                    idle_timeout
                );
                return Ok(());
            }
            sleep_interruptible(Duration::from_secs_f64(update_period))?;
        }
    }

    pub fn fragment_map(
        &self,
        kind: &str,
        number_end: Option<i64>,
    ) -> (Option<PathBuf>, BTreeMap<i64, PathBuf>, Vec<PathBuf>) {
        let directory = self.save_path.join(kind);
        if !directory.exists() {
            return (None, BTreeMap::new(), Vec::new());
        }
        let suffix = if kind == "video" { ".m4v" } else { ".m4a" };
        let mut init: Option<PathBuf> = None;
        let mut segments: BTreeMap<i64, PathBuf> = BTreeMap::new();
        let mut invalid: Vec<PathBuf> = Vec::new();
        static FRAG_RE: OnceLock<Regex> = OnceLock::new();
        let re = FRAG_RE.get_or_init(|| Regex::new(r"_0-(init|\d+)\.m4[av]$").unwrap());

        let Ok(entries) = fs::read_dir(&directory) else {
            return (None, BTreeMap::new(), Vec::new());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let name = match path.file_name().and_then(|s| s.to_str()) {
                Some(n) => n,
                None => continue,
            };
            if !name.to_lowercase().ends_with(suffix) {
                continue;
            }
            if meta.len() == 0 {
                invalid.push(path);
                continue;
            }
            let Some(caps) = re.captures(name) else {
                invalid.push(path);
                continue;
            };
            if &caps[1] == "init" {
                init = Some(path);
            } else if let Ok(segment_id) = caps[1].parse::<i64>() {
                if number_end.is_none_or(|end| segment_id <= end) {
                    segments.insert(segment_id, path);
                }
            }
        }
        (init, segments, invalid)
    }

    pub fn check(&self) -> bool {
        let mut ok = true;
        let mut maps: HashMap<String, BTreeSet<i64>> = HashMap::new();

        for representation in [&self.video, &self.audio] {
            let number_mode =
                representation.number_media.is_some() && representation.number_end.is_some();
            let (init, segments, invalid) = self.fragment_map(
                &representation.kind,
                if number_mode {
                    representation.number_end
                } else {
                    None
                },
            );
            let seg_ids: BTreeSet<i64> = segments.keys().copied().collect();
            maps.insert(representation.kind.clone(), seg_ids.clone());
            println!(
                "{}: {} media segments",
                capitalize(&representation.kind),
                segments.len()
            );
            if init.is_none() {
                println!("  ERROR: missing {} init segment", representation.kind);
                ok = false;
            }
            if !invalid.is_empty() {
                println!(
                    "  ERROR: {} empty or unrecognized fragment(s)",
                    invalid.len()
                );
                println!(
                    "  Invalid fragment files: {}",
                    format_failure_list(
                        invalid
                            .iter()
                            .filter_map(|p| p.file_name().and_then(|s| s.to_str())),
                        20
                    )
                );
                ok = false;
            }

            let expected: BTreeSet<i64> = if number_mode {
                let number_end = representation.number_end.unwrap();
                let visible_start =
                    (number_end - representation.segments.len() as i64 + 1).max(1);
                let failed_state = self.state.failed(representation);
                let mut failed_numbers: Vec<i64> = failed_state
                    .keys()
                    .filter_map(|v| v.strip_prefix("number:").and_then(|n| n.parse::<i64>().ok()))
                    .collect();
                failed_numbers.sort_unstable();
                if !failed_numbers.is_empty() {
                    println!(
                        "  ERROR: {} Number segment download failure(s) remain",
                        failed_numbers.len()
                    );
                    println!(
                        "  Failed Number IDs: {}",
                        format_failure_list(&failed_numbers, 20)
                    );
                    ok = false;
                }
                if let Some(media_duration) = self.manifest.media_duration {
                    if !representation.segments.is_empty() {
                        let durations: Vec<i64> =
                            representation.segments.iter().map(|s| s.duration).collect();
                        let nominal_duration = median_i64(&durations);
                        if nominal_duration > 0.0 {
                            let expected_count = representation.segments.len().max(
                                (media_duration * representation.timescale as f64 / nominal_duration)
                                    .ceil() as usize,
                            );
                            let duration_start = (number_end - expected_count as i64 + 1).max(1);
                            let duration_missing: Vec<i64> = (duration_start..=number_end)
                                .filter(|id| !seg_ids.contains(id))
                                .collect();
                            if !duration_missing.is_empty() {
                                let duration_tail = duration_missing.len()
                                    <= MAX_TERMINAL_NUMBER_SKEW
                                    && duration_missing
                                        == (duration_missing[0]..=number_end).collect::<Vec<_>>()
                                    && seg_ids
                                        .iter()
                                        .next_back()
                                        .is_some_and(|&max_id| max_id == duration_missing[0] - 1);
                                if duration_tail {
                                    println!(
                                        "  WARNING: MPD duration leaves {} predicted terminal Number segment(s) unpublished: {}",
                                        duration_missing.len(),
                                        format_failure_list(&duration_missing, 20)
                                    );
                                } else {
                                    println!(
                                        "  ERROR: MPD duration implies missing {} Number segment(s): {}",
                                        duration_missing.len(),
                                        format_failure_list(&duration_missing, 20)
                                    );
                                    ok = false;
                                }
                            }
                        }
                    }
                }
                (visible_start..=number_end).collect()
            } else {
                self.state.seen(representation).into_keys().collect()
            };

            let missing: Vec<i64> = expected.difference(&seg_ids).copied().collect();
            if !missing.is_empty() {
                let predicted_tail = number_mode
                    && missing.len() <= MAX_TERMINAL_NUMBER_SKEW
                    && missing == (missing[0]..=representation.number_end.unwrap()).collect::<Vec<_>>()
                    && seg_ids
                        .iter()
                        .next_back()
                        .is_some_and(|&max_id| max_id == missing[0] - 1);
                if predicted_tail {
                    println!(
                        "  WARNING: {} predicted terminal Number segment(s) were not published: {}",
                        missing.len(),
                        format_failure_list(&missing, 20)
                    );
                } else {
                    println!(
                        "  ERROR: {} observed timeline point(s) are missing",
                        missing.len()
                    );
                    println!(
                        "  Missing segment IDs: {}",
                        format_failure_list(&missing, 20)
                    );
                    ok = false;
                }
            }
            if segments.is_empty() {
                println!("  ERROR: no usable {} media segments", representation.kind);
                ok = false;
            }
            let timestamps: Vec<i64> = seg_ids.iter().copied().collect();
            if timestamps.len() < 2 {
                println!(
                    "  WARNING: fewer than two media segments; continuity cannot be checked"
                );
                continue;
            }
            let durations: Vec<i64> = if number_mode {
                vec![1]
            } else {
                self.state.seen(representation).into_values().collect()
            };
            let nominal = if !durations.is_empty() {
                median_i64(&durations)
            } else {
                let diffs: Vec<i64> = timestamps.windows(2).map(|w| w[1] - w[0]).collect();
                median_i64(&diffs)
            };
            let suspicious: Vec<(i64, i64)> = timestamps
                .windows(2)
                .filter_map(|w| {
                    if (w[1] - w[0]) as f64 > nominal * 1.5 {
                        Some((w[0], w[1]))
                    } else {
                        None
                    }
                })
                .collect();
            if !suspicious.is_empty() {
                println!(
                    "  ERROR: {} likely gap(s); first: ({}, {})",
                    suspicious.len(),
                    suspicious[0].0,
                    suspicious[0].1
                );
                println!(
                    "  Gap boundaries: {}",
                    format_failure_list(
                        suspicious.iter().map(|(l, r)| format!("{l}->{r}")),
                        20
                    )
                );
                ok = false;
            }
        }

        let empty = BTreeSet::new();
        let video_ids = maps.get("video").unwrap_or(&empty);
        let audio_ids = maps.get("audio").unwrap_or(&empty);
        if !video_ids.is_empty() && !audio_ids.is_empty() && video_ids != audio_ids {
            let video_only: Vec<i64> = video_ids.difference(audio_ids).copied().collect();
            let audio_only: Vec<i64> = audio_ids.difference(video_ids).copied().collect();
            println!(
                "WARNING: audio/video timestamp sets differ (video-only={}, audio-only={})",
                video_only.len(),
                audio_only.len()
            );
            if !video_only.is_empty() {
                println!(
                    "  Video-only segment IDs: {}",
                    format_failure_list(&video_only, 20)
                );
            }
            if !audio_only.is_empty() {
                println!(
                    "  Audio-only segment IDs: {}",
                    format_failure_list(&audio_only, 20)
                );
            }
            let number_mode = self.video.number_media.is_some()
                && self.video.number_end.is_some()
                && self.audio.number_media.is_some()
                && self.audio.number_end.is_some();
            if number_mode && !Self::allowed_terminal_number_skew(video_ids, audio_ids) {
                println!(
                    "  ERROR: Number tracks differ outside the allowed terminal skew of {} segment(s)",
                    MAX_TERMINAL_NUMBER_SKEW
                );
                ok = false;
            }
        }
        println!("{}", if ok { "Check passed." } else { "Check found problems." });
        ok
    }

    pub fn allowed_terminal_number_skew(
        video_ids: &BTreeSet<i64>,
        audio_ids: &BTreeSet<i64>,
    ) -> bool {
        let is_tail = |extra: &BTreeSet<i64>, other: &BTreeSet<i64>| -> bool {
            extra.is_empty()
                || (extra.len() <= MAX_TERMINAL_NUMBER_SKEW
                    && !other.is_empty()
                    && extra.iter().next().unwrap() > other.iter().next_back().unwrap())
        };
        let v_only: BTreeSet<i64> = video_ids.difference(audio_ids).copied().collect();
        let a_only: BTreeSet<i64> = audio_ids.difference(video_ids).copied().collect();
        is_tail(&v_only, audio_ids) && is_tail(&a_only, video_ids)
    }

    fn shared_number_range(&self, allow_gaps: bool) -> Result<Option<(i64, i64)>> {
        let number_mode = self.video.number_media.is_some()
            && self.video.number_end.is_some()
            && self.audio.number_media.is_some()
            && self.audio.number_end.is_some();
        if !number_mode {
            return Ok(None);
        }
        let (_, video_segments, _) = self.fragment_map("video", self.video.number_end);
        let (_, audio_segments, _) = self.fragment_map("audio", self.audio.number_end);
        let v_set: BTreeSet<i64> = video_segments.keys().copied().collect();
        let a_set: BTreeSet<i64> = audio_segments.keys().copied().collect();
        let common: BTreeSet<i64> = v_set.intersection(&a_set).copied().collect();
        if common.is_empty() {
            bail!("Video and audio have no shared Number media segments");
        }
        let start = *common.iter().next().unwrap();
        let end = *common.iter().next_back().unwrap();
        let expected_len = (end - start + 1) as usize;
        if common.len() != expected_len {
            if allow_gaps {
                let missing: Vec<i64> = (start..=end).filter(|id| !common.contains(id)).collect();
                log_warn!(
                    "Force merge: omitting {} missing Number segment(s): {}",
                    missing.len(),
                    format_failure_list(&missing, 20)
                );
                return Ok(Some((start, end)));
            }
            bail!("Video and audio do not share a contiguous Number media range");
        }
        log_info!("Merging shared Number media range {}..{}", start, end);
        Ok(Some((start, end)))
    }

    fn concat(paths: &[PathBuf], output: &Path) -> Result<()> {
        if paths.is_empty() {
            bail!(
                "No fragments to concatenate for {}",
                output
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("output")
            );
        }
        let mut tmp_name = output.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let temporary = PathBuf::from(tmp_name);

        let bar = ProgressBar::new(paths.len() as u64);
        let label = output
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        bar.set_style(
            ProgressStyle::with_template(&format!(
                "Building {label}: [{{bar:40}}] {{pos}}/{{len}} ({{eta}})"
            ))
            .unwrap()
            .progress_chars("#>-"),
        );

        let mut dest = File::create(&temporary)?;
        let mut buf = vec![0u8; 1024 * 1024];
        for path in paths {
            let mut src = File::open(path)?;
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                dest.write_all(&buf[..n])?;
            }
            bar.inc(1);
        }
        dest.flush()?;
        drop(dest);
        bar.finish_and_clear();
        atomic_replace(&temporary, output)?;
        Ok(())
    }

    fn ordered_fragments(
        &self,
        kind: &str,
        number_range: Option<(i64, i64)>,
    ) -> Result<Vec<PathBuf>> {
        let representation = if kind == "video" {
            &self.video
        } else {
            &self.audio
        };
        let number_mode =
            representation.number_media.is_some() && representation.number_end.is_some();
        let (init, mut segments, invalid) = self.fragment_map(
            kind,
            if number_mode {
                representation.number_end
            } else {
                None
            },
        );
        if !invalid.is_empty() {
            bail!("{kind} directory contains empty or unrecognized fragments");
        }
        let Some(init) = init else {
            bail!("Missing {kind} init segment");
        };
        if let Some((start, end)) = number_range {
            segments.retain(|&number, _| number >= start && number <= end);
        }
        let mut out = Vec::with_capacity(segments.len() + 1);
        out.push(init);
        out.extend(segments.into_values());
        Ok(out)
    }

    fn validate_output(path: &Path) -> Result<()> {
        let ffprobe = which::which("ffprobe")
            .map_err(|_| anyhow!("ffprobe was not found in PATH"))?;
        let output = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "json",
            ])
            .arg(path)
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("ffprobe rejected merged output: {}", stderr.trim());
        }
        let data: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let stream_types: BTreeSet<String> = data
            .get("streams")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
            .filter_map(|s| s.get("codec_type").and_then(|v| v.as_str()).map(String::from))
            .collect();
        if !stream_types.contains("video") || !stream_types.contains("audio") {
            bail!(
                "Merged output is missing streams: found {:?}",
                stream_types.into_iter().collect::<Vec<_>>()
            );
        }
        let duration: f64 = data
            .get("format")
            .and_then(|f| f.get("duration"))
            .and_then(|d| {
                d.as_f64()
                    .or_else(|| d.as_str().and_then(|s| s.parse::<f64>().ok()))
            })
            .unwrap_or(0.0);
        if duration <= 0.0 {
            bail!("Merged output has no positive duration");
        }
        Ok(())
    }

    fn probe_stream_start(path: &Path, codec_type: &str) -> f64 {
        let Ok(ffprobe) = which::which("ffprobe") else {
            return 0.0;
        };
        let Ok(output) = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                &format!("{codec_type}:0"),
                "-show_entries",
                "stream=start_time",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(path)
            .output()
        else {
            return 0.0;
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log_warn!(
                "Could not read {} start PTS: {}",
                codec_type,
                stderr.trim()
            );
            return 0.0;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout
            .lines()
            .next()
            .and_then(|line| line.trim().parse::<f64>().ok())
            .unwrap_or(0.0)
    }

    pub fn output_path(
        &self,
        output_name: Option<&str>,
        overwrite: bool,
        output_dir: Option<&Path>,
    ) -> Result<PathBuf> {
        let directory = output_dir.unwrap_or(&self.save_path);
        fs::create_dir_all(directory)?;
        let filename = if let Some(name) = output_name {
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\\')
            {
                bail!("--output-name must be a filename, not a path");
            }
            if name.to_lowercase().ends_with(".mp4") {
                name.to_string()
            } else {
                format!("{name}.mp4")
            }
        } else {
            format!("{}.mp4", self.started_at.format("%y%m%d_%H%M%S"))
        };
        let requested = directory.join(&filename);
        if overwrite || !requested.exists() {
            return Ok(requested);
        }
        let stem = requested
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        let ext = requested
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("mp4");
        for sequence in 2..10_000u32 {
            let candidate = directory.join(format!("{stem}_{sequence}.{ext}"));
            if !candidate.exists() {
                log_info!(
                    "Output already exists; using {}",
                    candidate
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                );
                return Ok(candidate);
            }
        }
        bail!(
            "Could not allocate a unique output filename in {}",
            directory.display()
        )
    }

    pub fn merge(&self, options: &MergeOptions) -> Result<PathBuf> {
        let ffmpeg = which::which("ffmpeg")
            .map_err(|_| anyhow!("ffmpeg was not found in PATH"))?;
        let final_path = self.output_path(
            options.output_name.as_deref(),
            options.overwrite,
            options.output_dir.as_deref(),
        )?;
        let video_file = self.save_path.join("video.m4v");
        let audio_file = self.save_path.join("audio.m4a");
        let number_range = self.shared_number_range(options.force)?;
        Self::concat(
            &self.ordered_fragments("video", number_range)?,
            &video_file,
        )?;
        Self::concat(
            &self.ordered_fragments("audio", number_range)?,
            &audio_file,
        )?;

        let stem = final_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        let temporary = final_path.with_file_name(format!("{stem}.part.mp4"));
        let _ = fs::remove_file(&temporary);

        let video_start = Self::probe_stream_start(&video_file, "v");
        let audio_start = Self::probe_stream_start(&audio_file, "a");
        let start_delta = (video_start - audio_start).abs();
        log_info!(
            "Track starts: video={:.3}s, audio={:.3}s, preserving relative offset={:.3}s",
            video_start,
            audio_start,
            start_delta
        );

        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-stats", "-y"]);
        if audio_start > video_start {
            cmd.args(["-itsoffset", &format!("{start_delta:.6}")]);
        }
        cmd.arg("-i").arg(&video_file);
        if video_start > audio_start {
            cmd.args(["-itsoffset", &format!("{start_delta:.6}")]);
        }
        cmd.arg("-i").arg(&audio_file);
        cmd.args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            "-shortest",
            "-avoid_negative_ts",
            "disabled",
        ]);
        cmd.arg(&temporary);

        let status = cmd.status()?;
        if !status.success() || !temporary.exists() {
            bail!(
                "ffmpeg failed with exit code {}; fragments were kept",
                status.code().unwrap_or(-1)
            );
        }
        Self::validate_output(&temporary)?;
        if final_path.exists() && options.overwrite {
            let _ = fs::remove_file(&final_path);
        }
        atomic_replace(&temporary, &final_path)?;
        if options.cleanup {
            let _ = fs::remove_dir_all(self.save_path.join("video"));
            let _ = fs::remove_dir_all(self.save_path.join("audio"));
            let _ = fs::remove_file(&video_file);
            let _ = fs::remove_file(&audio_file);
        }
        println!("Merged and verified: {}", final_path.display());
        Ok(final_path)
    }

    pub fn import_segments(&self, source_path: &Path) -> Result<()> {
        if !source_path.is_dir() {
            bail!("Not a directory: {}", source_path.display());
        }
        for entry in fs::read_dir(source_path)? {
            let entry = entry?;
            let directory = entry.path();
            if !directory.is_dir() || !directory.join("_init.mp4").exists() {
                continue;
            }
            let lower = directory
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            let representation = if lower.contains("avc")
                || lower.contains("h26")
                || lower.contains("video")
            {
                &self.video
            } else {
                &self.audio
            };
            let target_dir = self.save_path.join(&representation.kind);
            fs::create_dir_all(&target_dir)?;
            let init_target = target_dir.join(media_filename(&self.init_url(representation)));
            if !init_target.exists() {
                fs::copy(directory.join("_init.mp4"), &init_target)?;
            }
            for file_entry in fs::read_dir(&directory)? {
                let file_entry = file_entry?;
                let source = file_entry.path();
                let Some(stem) = source.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if stem.is_empty() || !stem.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let timestamp: i64 = stem.parse()?;
                let target = target_dir.join(media_filename(
                    &self.segment_url(representation, timestamp),
                ));
                if target.exists() {
                    let target_len = fs::metadata(&target)?.len();
                    let source_len = fs::metadata(&source)?.len();
                    if target_len != source_len {
                        bail!(
                            "Existing fragment has a different size: {}",
                            target.display()
                        );
                    }
                } else {
                    fs::copy(&source, &target)?;
                }
                self.state
                    .record_completed(representation, &timestamp.to_string());
            }
        }
        self.state.flush();
        Ok(())
    }
}

fn format_fps(fps: f64) -> String {
    if (fps - fps.round()).abs() < 1e-6 {
        format!("{}", fps.round() as i64)
    } else {
        format!("{fps:.3}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

pub fn now_local() -> DateTime<FixedOffset> {
    Local::now().fixed_offset()
}
