use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, FixedOffset, Local};
use percent_encoding::percent_decode_str;
use regex::Regex;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
#[cfg(windows)]
use std::thread;
#[cfg(windows)]
use std::time::Duration;
use url::Url;

pub fn format_failure_list<I, T>(values: I, limit: usize) -> String
where
    I: IntoIterator<Item = T>,
    T: Display,
{
    let items: Vec<String> = values.into_iter().map(|v| v.to_string()).collect();
    if items.len() <= limit {
        format!("[{}]", items.join(", "))
    } else {
        format!(
            "[{}, ... (+{} more)]",
            items[..limit].join(", "),
            items.len() - limit
        )
    }
}

pub fn parse_iso8601_duration(value: Option<&str>) -> Result<Option<f64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^P(?:(?P<days>\d+(?:\.\d+)?)D)?(?:T(?:(?P<hours>\d+(?:\.\d+)?)H)?(?:(?P<minutes>\d+(?:\.\d+)?)M)?(?:(?P<seconds>\d+(?:\.\d+)?)S)?)?$",
        )
        .unwrap()
    });
    let Some(caps) = re.captures(value) else {
        bail!("Invalid ISO-8601 duration: {value:?}");
    };
    let parse_group = |name: &str| -> f64 {
        caps.name(name)
            .and_then(|m| m.as_str().parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let total = parse_group("days") * 86400.0
        + parse_group("hours") * 3600.0
        + parse_group("minutes") * 60.0
        + parse_group("seconds");
    Ok(Some(total))
}

pub fn parse_datetime(value: Option<&str>) -> Result<Option<DateTime<FixedOffset>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let normalized = value.replace('Z', "+00:00");
    let dt = DateTime::parse_from_rfc3339(&normalized)
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%:z"))
        .map_err(|e| anyhow!("Invalid datetime {value:?}: {e}"))?;
    Ok(Some(dt))
}

pub fn human_delta(target: DateTime<FixedOffset>, now: Option<DateTime<FixedOffset>>) -> String {
    let now = now.unwrap_or_else(|| Local::now().fixed_offset());
    let raw_seconds = (target - now).num_seconds();
    let future = raw_seconds > 0;
    let mut seconds = raw_seconds.unsigned_abs();
    if seconds == 0 {
        return "now".to_string();
    }
    let units = [
        ("year", 365 * 86400u64),
        ("month", 30 * 86400),
        ("day", 86400),
        ("hour", 3600),
        ("minute", 60),
        ("second", 1),
    ];
    let mut values = Vec::new();
    for (name, size) in units {
        if seconds >= size {
            let amount = seconds / size;
            seconds %= size;
            let suffix = if amount == 1 { "" } else { "s" };
            values.push(format!("{amount} {name}{suffix}"));
        }
    }
    let text = values.join(", ");
    if future {
        format!("in {text}")
    } else {
        format!("{text} ago")
    }
}

pub fn url_path(raw_url: &str) -> String {
    if let Ok(parsed) = Url::parse(raw_url) {
        parsed.path().to_string()
    } else {
        raw_url
            .split(['?', '#'])
            .next()
            .unwrap_or(raw_url)
            .to_string()
    }
}

pub fn media_filename(raw_url: &str) -> String {
    let path = url_path(raw_url);
    let name = path.rsplit('/').next().unwrap_or("");
    percent_decode_str(name).decode_utf8_lossy().into_owned()
}

pub fn redact_url(raw_url: &str) -> String {
    if let Ok(mut parsed) = Url::parse(raw_url) {
        parsed.set_fragment(None);
        parsed.set_query(None);
        format!("{}?<redacted>", parsed.as_str())
    } else {
        let base = raw_url.split(['?', '#']).next().unwrap_or(raw_url);
        format!("{base}?<redacted>")
    }
}

pub fn live_id_from_url(raw_url: &str) -> String {
    let path = url_path(raw_url);
    let filename = path.rsplit('/').next().unwrap_or("");
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap());
    let cleaned = re.replace_all(stem, "_");
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == '_' || c == '-');
    if trimmed.is_empty() {
        "instagram_live".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn create_job_directory(
    base_directory: &Path,
    url: &str,
    started_at: DateTime<FixedOffset>,
) -> Result<PathBuf> {
    fs::create_dir_all(base_directory)?;
    let name = format!(
        "{}_{}",
        started_at.format("%y%m%d_%H%M%S"),
        live_id_from_url(url)
    );
    for sequence in 1..10_000u32 {
        let candidate = if sequence == 1 {
            base_directory.join(&name)
        } else {
            base_directory.join(format!("{name}_{sequence}"))
        };
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!(
        "Could not allocate a unique job directory under {}",
        base_directory.display()
    )
}

pub fn render_template(
    template: &str,
    representation_id: &str,
    timestamp: Option<i64>,
    number: Option<i64>,
) -> String {
    const SENTINEL: &str = "\0DOLLAR\0";
    let mut rendered = template
        .replace("$$", SENTINEL)
        .replace("$RepresentationID$", representation_id);
    if let Some(ts) = timestamp {
        static TIME_FMT_RE: OnceLock<Regex> = OnceLock::new();
        let re = TIME_FMT_RE.get_or_init(|| Regex::new(r"\$Time%0(\d+)d\$").unwrap());
        rendered = re
            .replace_all(&rendered, |caps: &regex::Captures| {
                let width: usize = caps[1].parse().unwrap_or(0);
                format!("{ts:0width$}")
            })
            .into_owned();
        rendered = rendered.replace("$Time$", &ts.to_string());
    }
    if let Some(num) = number {
        static NUM_FMT_RE: OnceLock<Regex> = OnceLock::new();
        let re = NUM_FMT_RE.get_or_init(|| Regex::new(r"\$Number%0(\d+)d\$").unwrap());
        rendered = re
            .replace_all(&rendered, |caps: &regex::Captures| {
                let width: usize = caps[1].parse().unwrap_or(0);
                format!("{num:0width$}")
            })
            .into_owned();
        rendered = rendered.replace("$Number$", &num.to_string());
    }
    rendered.replace(SENTINEL, "$")
}

pub fn parse_frame_rate(value: Option<&str>) -> f64 {
    let Some(value) = value else {
        return 0.0;
    };
    if value.is_empty() {
        return 0.0;
    }
    if let Some((num, den)) = value.split_once('/') {
        let n = num.trim().parse::<f64>().unwrap_or(0.0);
        let d = den.trim().parse::<f64>().unwrap_or(1.0);
        if d == 0.0 {
            0.0
        } else {
            n / d
        }
    } else {
        value.trim().parse::<f64>().unwrap_or(0.0)
    }
}

pub fn parse_range(value: &str) -> Result<(i64, i64), String> {
    static RE1: OnceLock<Regex> = OnceLock::new();
    static RE2: OnceLock<Regex> = OnceLock::new();
    let re1 = RE1.get_or_init(|| Regex::new(r"^\s*(-?\d+)\s*[, :]\s*(-?\d+)\s*$").unwrap());
    let re2 = RE2.get_or_init(|| Regex::new(r"^\s*(\d+)\s*-\s*(\d+)\s*$").unwrap());
    if let Some(caps) = re1.captures(value).or_else(|| re2.captures(value)) {
        let start = caps[1]
            .parse::<i64>()
            .map_err(|_| "range must be START,END or START:END".to_string())?;
        let end = caps[2]
            .parse::<i64>()
            .map_err(|_| "range must be START,END or START:END".to_string())?;
        Ok((start, end))
    } else {
        Err("range must be START,END or START:END".to_string())
    }
}

pub fn median_i64(values: &[i64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid] as f64
    } else {
        (sorted[mid - 1] as f64 + sorted[mid] as f64) / 2.0
    }
}

/// Atomically replace `dst` with `src`, with short retries on Windows if AV/indexer
/// briefly holds a handle on `dst`.
pub fn atomic_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                #[cfg(windows)]
                {
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        || e.kind() == std::io::ErrorKind::AlreadyExists
                    {
                        last_err = Some(e);
                        thread::sleep(Duration::from_millis(20 * (attempt + 1)));
                        continue;
                    }
                }
                let _ = attempt;
                last_err = Some(e);
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

pub fn resolve_url(base_url: &str, relative: &str) -> Result<String> {
    let base = Url::parse(base_url).map_err(|e| anyhow!("Invalid base URL {base_url:?}: {e}"))?;
    let joined = base
        .join(relative)
        .map_err(|e| anyhow!("Invalid relative URL {relative:?}: {e}"))?;
    Ok(joined.into())
}

pub fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}
