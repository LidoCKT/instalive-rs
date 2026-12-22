use chrono::DateTime;
use clap::Parser;
use instalive::cli::{clean_pasted_url, normalize_legacy_args, Action, Cli};
use instalive::downloader::{
    DownloaderConfig, HistoryOptions, InstaliveDownloader,
};
use instalive::manifest::parse_manifest;
use instalive::state::StateStore;
use instalive::util::{
    format_failure_list, human_delta, live_id_from_url, media_filename, median_i64,
    parse_iso8601_duration, parse_range, redact_url, render_template,
};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use tempfile::TempDir;

#[test]
fn test_parse_iso8601_duration() {
    assert_eq!(parse_iso8601_duration(None).unwrap(), None);
    assert_eq!(parse_iso8601_duration(Some("PT2S")).unwrap(), Some(2.0));
    assert_eq!(
        parse_iso8601_duration(Some("PT1H2M3.5S")).unwrap(),
        Some(3723.5)
    );
    assert_eq!(
        parse_iso8601_duration(Some("P1DT2H")).unwrap(),
        Some(86400.0 + 7200.0)
    );
    assert!(parse_iso8601_duration(Some("invalid")).is_err());
}

#[test]
fn test_render_template() {
    assert_eq!(
        render_template("$$/$RepresentationID$/$Time%06d$.m4v", "vid1", Some(42), None),
        "$/vid1/000042.m4v"
    );
    assert_eq!(
        render_template("seg_$Number%04d$_$Time$.m4a", "aud", Some(1000), Some(7)),
        "seg_0007_1000.m4a"
    );
}

#[test]
fn test_parse_range() {
    assert_eq!(parse_range("100,200").unwrap(), (100, 200));
    assert_eq!(parse_range("100:200").unwrap(), (100, 200));
    assert_eq!(parse_range("100-200").unwrap(), (100, 200));
    assert_eq!(parse_range("-10, 50").unwrap(), (-10, 50));
    assert!(parse_range("abc").is_err());
}

#[test]
fn test_url_helpers() {
    let url = "https://scontent.cdninstagram.com/hvideo/live_12345.mpd?efg=secret&oh=token#frag";
    assert_eq!(
        redact_url(url),
        "https://scontent.cdninstagram.com/hvideo/live_12345.mpd?<redacted>"
    );
    assert_eq!(live_id_from_url(url), "live_12345");
    assert_eq!(
        media_filename("https://example.com/path/foo%20bar_0-init.m4v?x=1"),
        "foo bar_0-init.m4v"
    );
    assert_eq!(format_failure_list(1..=5, 3), "[1, 2, 3, ... (+2 more)]");
    assert_eq!(median_i64(&[10, 20, 30]), 20.0);
    assert_eq!(median_i64(&[10, 20, 30, 40]), 25.0);
}

#[test]
fn test_human_delta() {
    let base = DateTime::parse_from_rfc3339("2026-01-01T12:00:00+00:00").unwrap();
    let future = DateTime::parse_from_rfc3339("2026-01-01T13:02:05+00:00").unwrap();
    let past = DateTime::parse_from_rfc3339("2026-01-01T11:59:00+00:00").unwrap();
    assert_eq!(human_delta(base, Some(base)), "now");
    assert_eq!(human_delta(future, Some(base)), "in 1 hour, 2 minutes, 5 seconds");
    assert_eq!(human_delta(past, Some(base)), "1 minute ago");
}

#[test]
fn test_legacy_cli_args() {
    let raw: Vec<String> = [
        "https://example.com/live.mpd",
        "--action",
        "import:/tmp/src",
        "-t",
        "4",
        "--debug",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let normalized = normalize_legacy_args(&raw);
    let mut full = vec!["instalive".to_string()];
    full.extend(normalized);
    let cli = Cli::try_parse_from(full).unwrap();
    assert_eq!(cli.action, Action::Import);
    assert_eq!(
        cli.import_path.as_deref(),
        Some(std::path::Path::new("/tmp/src"))
    );
    assert_eq!(cli.threads, 4);
    assert!(cli.debug);
}

#[test]
fn test_interactive_cli_and_clean_pasted_url() {
    let cli = Cli::try_parse_from(["instalive"]).unwrap();
    assert!(cli.url.is_none());
    assert_eq!(cli.action, Action::All);

    let cli_flags = Cli::try_parse_from(["instalive", "-q", "720p", "--cleanup"]).unwrap();
    assert!(cli_flags.url.is_none());
    assert_eq!(cli_flags.quality.as_deref(), Some("720p"));
    assert!(cli_flags.cleanup);

    let raw = "  \"https://example.com/live.mpd?a=1&b=2&c=3\" \r\n";
    assert_eq!(clean_pasted_url(raw), "https://example.com/live.mpd?a=1&b=2&c=3");
    assert_eq!(
        clean_pasted_url("https://example.com/live.mpd?a=1&b=2"),
        "https://example.com/live.mpd?a=1&b=2"
    );
}

const SAMPLE_MPD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" minimumUpdatePeriod="PT2S" mediaPresentationDuration="PT6S">
  <Period>
    <AdaptationSet mimeType="video/mp4" contentType="video">
      <Representation id="v720" codecs="avc1.64001f" bandwidth="2500000" width="720" height="1280" frameRate="30/1" FBQualityLabel="720p">
        <SegmentTemplate timescale="1000" initialization="video/v720_0-init.m4v" media="video/v720_0-$Time$.m4v">
          <SegmentTimeline FBPredictedMedia="video/v720_0-$Number$.m4v" FBPredictedMediaEndNumber="5">
            <S t="3000" d="1000" r="2"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
      <Representation id="v360" codecs="avc1.64001e" bandwidth="800000" width="360" height="640" frameRate="30" FBQualityLabel="360p">
        <SegmentTemplate timescale="1000" initialization="video/v360_0-init.m4v" media="video/v360_0-$Time$.m4v">
          <SegmentTimeline FBPredictedMedia="video/v360_0-$Number$.m4v" FBPredictedMediaEndNumber="5">
            <S t="3000" d="1000" r="2"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <Representation id="a128" codecs="mp4a.40.2" bandwidth="128000">
        <SegmentTemplate timescale="1000" initialization="audio/a128_0-init.m4a" media="audio/a128_0-$Time$.m4a">
          <SegmentTimeline FBPredictedMedia="audio/a128_0-$Number$.m4a" FBPredictedMediaEndNumber="5">
            <S t="3000" d="1000" r="2"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

#[test]
fn test_parse_manifest_and_quality_selection() {
    let manifest = parse_manifest(SAMPLE_MPD, "https://example.com/live/stream.mpd").unwrap();
    assert_eq!(manifest.manifest_type, "static");
    assert_eq!(manifest.minimum_update_period, 2.0);
    assert_eq!(manifest.media_duration, Some(6.0));
    assert_eq!(manifest.representations.len(), 3);

    let best = InstaliveDownloader::select_video_from(&manifest, None).unwrap();
    assert_eq!(best.id, "v720");
    assert_eq!(best.segments.len(), 3);
    assert_eq!(best.segments[0].timestamp, 3000);
    assert_eq!(best.segments[2].timestamp, 5000);
    assert_eq!(best.number_end, Some(5));

    let by_label = InstaliveDownloader::select_video_from(&manifest, Some("360p")).unwrap();
    assert_eq!(by_label.id, "v360");

    let by_id = InstaliveDownloader::select_video_from(&manifest, Some("v360")).unwrap();
    assert_eq!(by_id.id, "v360");
}

#[test]
fn test_state_store_persistence_and_mismatch() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("download-state.json");
    let manifest = parse_manifest(SAMPLE_MPD, "https://example.com/live/stream.mpd").unwrap();
    let video = &manifest.representations[0];

    {
        let store = StateStore::open(state_path.clone(), "abc123".to_string()).unwrap();
        let added = store.record_manifest(&[video]).unwrap();
        assert_eq!(added, 3);
        store.record_failed(video, "number:2", "timeout");
        store.flush();
        assert_eq!(
            store.failed(video).get("number:2").map(String::as_str),
            Some("timeout")
        );
        store.record_completed(video, "number:2");
        store.flush();
        assert!(store.failed(video).is_empty());
    }

    // Reopen with same source_id succeeds
    let store2 = StateStore::open(state_path.clone(), "abc123".to_string()).unwrap();
    assert_eq!(store2.seen(video).len(), 3);

    // Reopen with different source_id fails
    assert!(StateStore::open(state_path, "other_live".to_string()).is_err());
}

#[test]
fn test_allowed_terminal_number_skew() {
    let v: BTreeSet<i64> = [1, 2, 3, 4].into_iter().collect();
    let a: BTreeSet<i64> = [1, 2, 3].into_iter().collect();
    assert!(InstaliveDownloader::allowed_terminal_number_skew(&v, &a));

    let v2: BTreeSet<i64> = [1, 2, 3, 4, 5].into_iter().collect();
    assert!(!InstaliveDownloader::allowed_terminal_number_skew(&v2, &a));

    let a_gap: BTreeSet<i64> = [1, 3, 4].into_iter().collect();
    assert!(!InstaliveDownloader::allowed_terminal_number_skew(&v, &a_gap));
}

#[test]
fn test_end_to_end_http_number_history_and_check() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();

    let server = thread::spawn(move || {
        while !stop_clone.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    let (status, body): (&str, Vec<u8>) = if path == "/live/stream.mpd" {
                        ("200 OK", SAMPLE_MPD.as_bytes().to_vec())
                    } else if path.ends_with("_0-init.m4v")
                        || path.ends_with("_0-init.m4a")
                        || matches!(
                            path,
                            "/live/video/v720_0-1.m4v"
                                | "/live/video/v720_0-2.m4v"
                                | "/live/video/v720_0-3.m4v"
                                | "/live/video/v720_0-4.m4v"
                                | "/live/video/v720_0-5.m4v"
                                | "/live/audio/a128_0-1.m4a"
                                | "/live/audio/a128_0-2.m4a"
                                | "/live/audio/a128_0-3.m4a"
                                | "/live/audio/a128_0-4.m4a"
                                | "/live/audio/a128_0-5.m4a"
                        )
                    {
                        ("200 OK", b"FAKE_SEGMENT_DATA".to_vec())
                    } else {
                        ("404 Not Found", b"not found".to_vec())
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&body);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let url = format!("http://{addr}/live/stream.mpd");
    let downloader = InstaliveDownloader::new(DownloaderConfig {
        url,
        save_path: tmp.path().to_path_buf(),
        quality: None,
        workers: 4,
        retries: 1,
        connect_timeout: 5.0,
        read_timeout: 5.0,
        started_at: instalive::downloader::now_local(),
        offline: false,
    })
    .unwrap();

    downloader.save_mpd().unwrap();
    downloader.download_init(&downloader.video).unwrap();
    downloader.download_init(&downloader.audio).unwrap();
    let v_count = downloader
        .download_history(&downloader.video, &HistoryOptions::default())
        .unwrap();
    let a_count = downloader
        .download_history(&downloader.audio, &HistoryOptions::default())
        .unwrap();
    assert_eq!(v_count, 5);
    assert_eq!(a_count, 5);
    assert!(downloader.check());

    // Offline reload should also pass check
    let offline = InstaliveDownloader::new(DownloaderConfig {
        url: downloader.url.clone(),
        save_path: tmp.path().to_path_buf(),
        quality: None,
        workers: 2,
        retries: 0,
        connect_timeout: 5.0,
        read_timeout: 5.0,
        started_at: instalive::downloader::now_local(),
        offline: true,
    })
    .unwrap();
    assert!(offline.check());

    // Remove segment 3 and verify check detects the gap
    fs::remove_file(tmp.path().join("video/v720_0-3.m4v")).unwrap();
    assert!(!offline.check());

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
}
