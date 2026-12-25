use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use blake2::{Blake2b512, Digest};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use owo_colors::{OwoColorize, Stream, Style};
use rayon::prelude::*;
use rmerge_config::PortageConfig;
use rmerge_repo::{FileLock, verify_manifest_entry};
use ureq::Agent;

use crate::{DistfileTask, FetchError};

/// Tuning parameters for multi-threaded multi-file & segmented Range downloading.
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Maximum number of files downloaded simultaneously.
    pub concurrent_files: usize,
    /// Number of parallel HTTP Range threads per large file.
    pub threads_per_file: usize,
    /// Minimum file size in bytes to activate multi-threaded segmented downloads.
    pub segment_threshold_bytes: u64,
    /// Connection and per-request timeout in seconds.
    pub timeout_secs: u64,
    /// Display live URLs and byte progress bars on stderr.
    pub show_progress: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            concurrent_files: 4,
            threads_per_file: 4,
            segment_threshold_bytes: 2 * 1024 * 1024, // 2 MiB
            timeout_secs: 45,
            show_progress: true,
        }
    }
}

/// Matches Portage's standard `FETCHCOMMAND` User-Agent from `make.globals` so mirrors
/// (e.g. USTC) that block generic `Wget`/`curl` scrapers serve Gentoo distfiles and binpkgs.
const PORTAGE_USER_AGENT: &str = "Portage (Gentoo, gentoo.org) distfile-fetch";

pub(crate) fn build_http_agent(timeout_secs: u64) -> Agent {
    Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(10.min(timeout_secs))))
        .timeout_connect(Some(Duration::from_secs(10.min(timeout_secs))))
        .timeout_recv_response(Some(Duration::from_secs(timeout_secs)))
        .timeout_per_read(Some(Duration::from_secs(timeout_secs)))
        .timeout_per_write(Some(Duration::from_secs(timeout_secs)))
        .user_agent(PORTAGE_USER_AGENT)
        .build()
        .into()
}

fn build_probe_agent(timeout_secs: u64) -> Agent {
    Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(5.min(timeout_secs))))
        .timeout_connect(Some(Duration::from_secs(5.min(timeout_secs))))
        .timeout_recv_response(Some(Duration::from_secs(10.min(timeout_secs))))
        .timeout_per_read(Some(Duration::from_secs(10.min(timeout_secs))))
        .http_status_as_error(false)
        .user_agent(PORTAGE_USER_AGENT)
        .build()
        .into()
}

fn extract_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host_port = rest.split('/').next()?;
    (!host_port.is_empty()).then(|| host_port.to_ascii_lowercase())
}

/// Computes the Gentoo GLEP 75 `filename-hash BLAKE2B 8` two-hex-digit subdirectory prefix.
pub fn glep75_prefix(filename: &str) -> String {
    let digest = Blake2b512::digest(filename.as_bytes());
    hex::encode(&digest[..1])
}

/// Expands `GENTOO_MIRRORS` (GLEP 75 hashed + flat layout) and `SRC_URI` (including
/// `mirror://<group>/<path>` via `profiles/thirdpartymirrors`) into ordered candidate URLs,
/// honoring `RESTRICT="mirror"` and `RESTRICT="primaryuri"`.
pub fn expand_distfile_urls(task: &DistfileTask, config: &PortageConfig) -> Vec<String> {
    let hash_dir = glep75_prefix(&task.filename);
    let mut mirror_urls = Vec::new();
    let mut upstream_urls = Vec::new();

    if !task.mirror_restricted {
        // User `GENTOO_MIRRORS` from `/etc/portage/make.conf`: try GLEP 75 hashed layout first,
        // then flat layout (for overlays such as gentoo-zh).
        for mirror in config.gentoo_mirrors() {
            let base = mirror.trim_end_matches('/');
            if base.ends_with("/distfiles") {
                push_unique(
                    &mut mirror_urls,
                    format!("{base}/{hash_dir}/{}", task.filename),
                );
                push_unique(&mut mirror_urls, format!("{base}/{}", task.filename));
            } else {
                push_unique(
                    &mut mirror_urls,
                    format!("{base}/distfiles/{hash_dir}/{}", task.filename),
                );
                push_unique(
                    &mut mirror_urls,
                    format!("{base}/distfiles/{}", task.filename),
                );
            }
        }
    }

    // Upstream `SRC_URI` URLs (expanding `mirror://<group>/<path>` via `thirdpartymirrors`
    // in exact configured order).
    for raw_url in &task.urls {
        if let Some(rest) = raw_url.strip_prefix("mirror://") {
            if let Some((group, rel_path)) = rest.split_once('/')
                && let Some(bases) = config.thirdparty_mirrors.get(group)
            {
                for b in bases {
                    let base = b.trim_end_matches('/');
                    if group == "gentoo" {
                        push_unique(&mut upstream_urls, format!("{base}/{hash_dir}/{rel_path}"));
                    }
                    push_unique(&mut upstream_urls, format!("{base}/{rel_path}"));
                }
            }
        } else if raw_url.starts_with("https://") || raw_url.starts_with("http://") {
            push_unique(&mut upstream_urls, raw_url.clone());
        }
    }

    let mut urls = Vec::with_capacity(mirror_urls.len() + upstream_urls.len());
    if task.primary_uri {
        for u in upstream_urls.into_iter().chain(mirror_urls) {
            push_unique(&mut urls, u);
        }
    } else {
        for u in mirror_urls.into_iter().chain(upstream_urls) {
            push_unique(&mut urls, u);
        }
    }
    urls
}

fn emit_status(multi: &MultiProgress, show: bool, msg: &str) {
    if !show {
        return;
    }
    if multi.is_hidden() {
        eprintln!("{msg}");
    } else {
        multi.suspend(|| eprintln!("{msg}"));
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

fn attach_bar(
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
    bar: ProgressBar,
) -> ProgressBar {
    match anchor {
        Some(bottom) => multi.insert_before(bottom, bar),
        None => multi.add(bar),
    }
}

fn format_human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn finish_byte_bar(
    pb: &ProgressBar,
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
    show: bool,
    label: &str,
    total_bytes: u64,
) {
    if anchor.is_some() {
        pb.finish_and_clear();
        emit_status(
            multi,
            show,
            &format!(
                "  {} {label} ({})",
                "[ok]".if_supports_color(Stream::Stderr, |s| {
                    s.style(Style::new().green().bold())
                }),
                format_human_bytes(total_bytes)
            ),
        );
    } else {
        pb.finish();
    }
}

/// Downloads and verifies a batch of distfiles in parallel into `${DISTDIR}` with mirror fallback,
/// GLEP 75 layout support, live URL output, and multi-threaded HTTP Range progress bars.
pub fn fetch_distfiles(
    tasks: &[DistfileTask],
    config: &PortageConfig,
    opts: &DownloadOptions,
) -> Result<Vec<PathBuf>, FetchError> {
    let multi = MultiProgress::new();
    if !opts.show_progress {
        multi.set_draw_target(indicatif::ProgressDrawTarget::hidden());
    }
    fetch_distfiles_in(tasks, config, opts, &multi, None)
}

/// Downloads and verifies distfiles into `${DISTDIR}`, rendering live progress bars inside an
/// existing `MultiProgress` container (above `anchor` when provided so a bottom bar stays pinned).
pub fn fetch_distfiles_in(
    tasks: &[DistfileTask],
    config: &PortageConfig,
    opts: &DownloadOptions,
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
) -> Result<Vec<PathBuf>, FetchError> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(&config.distdir).map_err(|source| FetchError::Io {
        path: config.distdir.clone(),
        source,
    })?;

    let dead_hosts: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.concurrent_files.max(1))
        .build()
        .map_err(|e| FetchError::DownloadFailed {
            filename: String::new(),
            reason: e.to_string(),
        })?;

    pool.install(|| {
        tasks
            .par_iter()
            .map(|task| fetch_one(task, config, opts, multi, anchor, &dead_hosts))
            .collect()
    })
}

/// Downloads a single URL directly to `dest` (used for binhost `.gpkg.tar` packages and tests),
/// printing live URL and byte progress when `opts.show_progress` is enabled.
pub fn fetch_url_to_file(
    url: &str,
    dest: &Path,
    opts: &DownloadOptions,
) -> Result<u64, FetchError> {
    let multi = MultiProgress::new();
    if !opts.show_progress {
        multi.set_draw_target(indicatif::ProgressDrawTarget::hidden());
    }
    fetch_url_to_file_in(url, dest, opts, &multi, None)
}

/// Downloads a single URL to `dest`, rendering its byte progress bar inside an existing
/// `MultiProgress` (inserted above `anchor` when provided so a bottom status bar stays pinned).
pub fn fetch_url_to_file_in(
    url: &str,
    dest: &Path,
    opts: &DownloadOptions,
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
) -> Result<u64, FetchError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|source| FetchError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let label = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download");
    let part = dest.with_extension("rmerge_part");
    let agent = build_http_agent(opts.timeout_secs);
    let probe_agent = build_probe_agent(opts.timeout_secs);
    let downloaded = download_best_strategy(
        &agent,
        &probe_agent,
        url,
        &part,
        label,
        opts,
        multi,
        anchor,
        None,
    )
    .map_err(|e| FetchError::DownloadFailed {
        filename: dest.display().to_string(),
        reason: e.into_message(),
    })?;
    fs::rename(&part, dest).map_err(|source| FetchError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    Ok(downloaded)
}

/// Status of refreshing a single binhost `Packages` index.
#[derive(Debug, Clone)]
pub enum BinHostSyncStatus {
    Updated(u64),
    NotModified,
    Cached,
    Failed(String),
}

/// Summary for one configured binhost after index synchronization.
#[derive(Debug, Clone)]
pub struct BinHostSyncReport {
    pub repo: String,
    pub uri: String,
    pub status: BinHostSyncStatus,
}

/// Concurrently fetches or updates remote binhost `Packages` indexes into
/// `${ROOT}/var/cache/edb/binhost/<uri>/Packages` (using HTTP `If-Modified-Since`
/// when a cached index already exists). When `only_missing` is true, existing local
/// caches are kept untouched without hitting the network.
pub fn sync_binhost_indexes(
    config: &PortageConfig,
    opts: &DownloadOptions,
    only_missing: bool,
) -> Vec<BinHostSyncReport> {
    let repos: Vec<_> = config.binrepos.values().cloned().collect();
    if repos.is_empty() {
        return Vec::new();
    }

    let edb_binhost = config.paths.root.join("var/cache/edb/binhost");
    let multi = MultiProgress::new();
    if !opts.show_progress {
        multi.set_draw_target(indicatif::ProgressDrawTarget::hidden());
    }

    repos
        .par_iter()
        .map(|repo| {
            let http_uris: Vec<&String> = repo
                .sync_uris
                .iter()
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                .collect();
            if http_uris.is_empty() {
                return BinHostSyncReport {
                    repo: repo.name.to_string(),
                    uri: repo.primary_uri().to_owned(),
                    status: BinHostSyncStatus::Cached,
                };
            }

            if only_missing {
                let has_loc = repo
                    .location
                    .as_ref()
                    .is_some_and(|l| l.join("Packages").is_file());
                let has_edb = http_uris.iter().any(|u| {
                    let rel = u
                        .strip_prefix("https://")
                        .or_else(|| u.strip_prefix("http://"))
                        .unwrap_or(u)
                        .trim_end_matches('/');
                    edb_binhost.join(rel).join("Packages").is_file()
                });
                if has_loc || has_edb {
                    return BinHostSyncReport {
                        repo: repo.name.to_string(),
                        uri: http_uris[0].clone(),
                        status: BinHostSyncStatus::Cached,
                    };
                }
            }

            let mut last_err = String::from("no reachable sync-uri");
            for uri in &http_uris {
                let rel = uri
                    .strip_prefix("https://")
                    .or_else(|| uri.strip_prefix("http://"))
                    .unwrap_or(uri)
                    .trim_end_matches('/');
                let dest = edb_binhost.join(rel).join("Packages");
                let pkg_url = format!("{}/Packages", uri.trim_end_matches('/'));

                // If cached locally and refreshing, send conditional `If-Modified-Since`.
                if !only_missing
                    && let Ok(meta) = fs::metadata(&dest)
                    && let Ok(mtime) = meta.modified()
                    && let Some(http_date) = format_http_date(mtime)
                {
                    let probe = build_probe_agent(opts.timeout_secs);
                    if let Ok(resp) = probe
                        .head(&pkg_url)
                        .header("If-Modified-Since", &http_date)
                        .call()
                        && resp.status().as_u16() == 304
                    {
                        return BinHostSyncReport {
                            repo: repo.name.to_string(),
                            uri: (*uri).clone(),
                            status: BinHostSyncStatus::NotModified,
                        };
                    }
                }

                if let Some(parent) = dest.parent()
                    && let Err(e) = fs::create_dir_all(parent)
                {
                    last_err = e.to_string();
                    continue;
                }
                let part = dest.with_extension("rmerge_part");
                let agent = build_http_agent(opts.timeout_secs);
                let probe = build_probe_agent(opts.timeout_secs);
                let label = format!("{}/Packages", repo.name);
                match download_best_strategy(
                    &agent, &probe, &pkg_url, &part, &label, opts, &multi, None, None,
                ) {
                    Ok(bytes) => {
                        if let Err(e) = fs::rename(&part, &dest) {
                            let _ = fs::remove_file(&part);
                            last_err = e.to_string();
                            continue;
                        }
                        return BinHostSyncReport {
                            repo: repo.name.to_string(),
                            uri: (*uri).clone(),
                            status: BinHostSyncStatus::Updated(bytes),
                        };
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&part);
                        last_err = e.into_message();
                    }
                }
            }

            BinHostSyncReport {
                repo: repo.name.to_string(),
                uri: http_uris[0].clone(),
                status: BinHostSyncStatus::Failed(last_err),
            }
        })
        .collect()
}

/// Formats a `SystemTime` as an HTTP IMF-fixdate (`Day, DD Mon YYYY HH:MM:SS GMT`).
fn format_http_date(time: SystemTime) -> Option<String> {
    const WD: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let days = (secs / 86_400).cast_signed();
    let sod = secs % 86_400;
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;

    // Civil date from Unix days (Howard Hinnant's algorithm, pure integer arithmetic).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    let wday = WD[usize::try_from(days.rem_euclid(7)).ok()?];
    let mon = MON[usize::try_from(m.saturating_sub(1)).ok()?.min(11)];
    Some(format!(
        "{wday}, {d:02} {mon} {year:04} {hh:02}:{mm:02}:{ss:02} GMT"
    ))
}

enum AttemptError {
    NotFound(String),
    HostUnreachable(String),
    Transfer(String),
}

impl AttemptError {
    fn into_message(self) -> String {
        match self {
            Self::NotFound(s) | Self::HostUnreachable(s) | Self::Transfer(s) => s,
        }
    }
}

fn fetch_one(
    task: &DistfileTask,
    config: &PortageConfig,
    opts: &DownloadOptions,
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
    dead_hosts: &Mutex<HashSet<String>>,
) -> Result<PathBuf, FetchError> {
    let distdir = &config.distdir;
    let dest = distdir.join(&task.filename);
    let lock_path = distdir
        .join(".locks")
        .join(format!("{}.lock", task.filename));
    let _lock = FileLock::lock_exclusive(&lock_path)?;

    // Already present and valid?
    if dest.is_file() {
        if let Some(entry) = &task.manifest {
            if verify_manifest_entry(&dest, entry).is_ok() {
                return Ok(dest);
            }
        } else {
            return Ok(dest);
        }
    }

    let candidates = expand_distfile_urls(task, config);
    let upstream_hosts: HashSet<String> =
        task.urls.iter().filter_map(|u| extract_host(u)).collect();
    let part_path = distdir.join(format!("{}.__rmerge_part__", task.filename));
    let agent = build_http_agent(opts.timeout_secs);
    let probe_agent = build_probe_agent(opts.timeout_secs);
    let mut last_err = String::from("no candidate URLs");

    let probe_bar = if opts.show_progress && !multi.is_hidden() {
        let b = attach_bar(multi, anchor, ProgressBar::new_spinner());
        b.set_style(
            ProgressStyle::with_template("  {spinner:.cyan} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        b.enable_steady_tick(Duration::from_millis(120));
        Some(b)
    } else {
        None
    };

    for url in &candidates {
        let host = extract_host(url);
        if let Some(h) = &host
            && !upstream_hosts.contains(h)
            && dead_hosts.lock().is_ok_and(|g| g.contains(h))
        {
            continue;
        }
        if let Some(pb) = &probe_bar {
            pb.set_message(format!("{} <- {url}", task.filename));
        }

        match download_best_strategy(
            &agent,
            &probe_agent,
            url,
            &part_path,
            &task.filename,
            opts,
            multi,
            anchor,
            probe_bar.as_ref(),
        ) {
            Ok(_) => {
                if let Some(pb) = &probe_bar {
                    pb.finish_and_clear();
                }
                if let Some(entry) = &task.manifest {
                    match verify_manifest_entry(&part_path, entry) {
                        Ok(_) => {
                            fs::rename(&part_path, &dest).map_err(|source| FetchError::Io {
                                path: dest.clone(),
                                source,
                            })?;
                            return Ok(dest);
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&part_path);
                            last_err = e.to_string();
                            emit_status(
                                multi,
                                opts.show_progress,
                                &format!(
                                    "  {} checksum mismatch on {url}, trying next mirror...",
                                    "[!]".if_supports_color(Stream::Stderr, |s| {
                                        s.style(Style::new().yellow().bold())
                                    })
                                ),
                            );
                        }
                    }
                } else {
                    fs::rename(&part_path, &dest).map_err(|source| FetchError::Io {
                        path: dest.clone(),
                        source,
                    })?;
                    return Ok(dest);
                }
            }
            Err(AttemptError::NotFound(e)) => {
                last_err = e;
            }
            Err(AttemptError::HostUnreachable(e)) => {
                if let Some(h) = host
                    && !upstream_hosts.contains(&h)
                    && let Ok(mut g) = dead_hosts.lock()
                {
                    g.insert(h);
                }
                last_err = e;
            }
            Err(AttemptError::Transfer(e)) => {
                emit_status(
                    multi,
                    opts.show_progress,
                    &format!(
                        "  {} {url}: {e}",
                        "[!]".if_supports_color(Stream::Stderr, |s| {
                            s.style(Style::new().yellow().bold())
                        })
                    ),
                );
                last_err = e;
            }
        }
    }

    if let Some(pb) = probe_bar {
        pb.finish_and_clear();
    }

    Err(FetchError::DownloadFailed {
        filename: task.filename.clone(),
        reason: last_err,
    })
}

enum ProbeResult {
    Segmented(u64),
    SingleStream,
    NotFound(u16),
    HostError(String),
}

/// Probes `HEAD` for `Accept-Ranges: bytes` + `Content-Length`; fails fast on 404/403/timeout
/// without sending a duplicate `GET`, and uses parallel segmented writes when large enough.
#[allow(clippy::too_many_arguments)]
fn download_best_strategy(
    agent: &Agent,
    probe_agent: &Agent,
    url: &str,
    part_path: &Path,
    label: &str,
    opts: &DownloadOptions,
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
    probe_bar: Option<&ProgressBar>,
) -> Result<u64, AttemptError> {
    if opts.threads_per_file > 1 {
        match probe_range_support(probe_agent, url, opts.segment_threshold_bytes) {
            ProbeResult::Segmented(total_len) => {
                if let Some(pb) = probe_bar {
                    pb.finish_and_clear();
                }
                emit_status(
                    multi,
                    opts.show_progress,
                    &format!(
                        "  {} [{}T] {url}",
                        "->".if_supports_color(Stream::Stderr, |s| {
                            s.style(Style::new().cyan().bold())
                        }),
                        opts.threads_per_file
                    ),
                );
                match download_segmented(url, part_path, total_len, label, opts, multi, anchor) {
                    Ok(()) => return Ok(total_len),
                    Err(e) => {
                        emit_status(
                            multi,
                            opts.show_progress,
                            &format!(
                                "  {} segmented download failed ({e}), falling back to single stream...",
                                "[!]".if_supports_color(Stream::Stderr, |s| {
                                    s.style(Style::new().yellow().bold())
                                })
                            ),
                        );
                    }
                }
            }
            ProbeResult::SingleStream => {}
            ProbeResult::NotFound(code) => {
                return Err(AttemptError::NotFound(format!("http status: {code}")));
            }
            ProbeResult::HostError(msg) => {
                return Err(AttemptError::HostUnreachable(msg));
            }
        }
    }
    download_single_stream(agent, url, part_path, label, opts, multi, anchor, probe_bar)
}

fn probe_range_support(probe_agent: &Agent, url: &str, threshold: u64) -> ProbeResult {
    let resp = match probe_agent.head(url).call() {
        Ok(r) => r,
        Err(e) => return ProbeResult::HostError(e.to_string()),
    };
    let code = resp.status().as_u16();
    match code {
        200 | 206 => {
            let accept_ranges = resp
                .headers()
                .get("accept-ranges")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if accept_ranges.eq_ignore_ascii_case("bytes")
                && let Some(len) = resp
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                && len >= threshold
            {
                return ProbeResult::Segmented(len);
            }
            ProbeResult::SingleStream
        }
        405 | 501 => ProbeResult::SingleStream,
        404 | 410 => ProbeResult::NotFound(code),
        _ => ProbeResult::HostError(format!("http status: {code}")),
    }
}

fn make_byte_bar(
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
    total: Option<u64>,
    label: &str,
    show: bool,
) -> ProgressBar {
    if !show {
        return ProgressBar::hidden();
    }
    let pb = if let Some(len) = total {
        let b = attach_bar(multi, anchor, ProgressBar::new(len));
        b.set_style(
            ProgressStyle::with_template(
                "  [{bar:26.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta}) {msg}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("##-"),
        );
        b
    } else {
        let b = attach_bar(multi, anchor, ProgressBar::new_spinner());
        b.set_style(
            ProgressStyle::with_template("  [{spinner:.cyan}] {bytes} ({bytes_per_sec}) {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        b
    };
    pb.set_message(label.to_owned());
    pb
}

/// Downloads `total_len` bytes concurrently across `opts.threads_per_file` HTTP Range workers,
/// writing each segment directly at its exact file offset via safe `FileExt::write_all_at`.
fn download_segmented(
    url: &str,
    part_path: &Path,
    total_len: u64,
    label: &str,
    opts: &DownloadOptions,
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
) -> Result<(), String> {
    let threads = opts.threads_per_file.max(2) as u64;
    let chunk_size = total_len.div_ceil(threads);
    let mut ranges = Vec::new();
    let mut start = 0u64;
    while start < total_len {
        let end = (start + chunk_size - 1).min(total_len - 1);
        ranges.push((start, end));
        start = end + 1;
    }

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part_path)
        .map_err(|e| e.to_string())?;
    file.set_len(total_len).map_err(|e| e.to_string())?;
    let shared_file = Arc::new(file);
    let written_total = Arc::new(AtomicU64::new(0));
    let timeout_secs = opts.timeout_secs;
    let pb = make_byte_bar(multi, anchor, Some(total_len), label, opts.show_progress);

    let result: Result<(), String> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(ranges.len());
        for (range_start, range_end) in ranges {
            let f = Arc::clone(&shared_file);
            let counter = Arc::clone(&written_total);
            let bar = pb.clone();
            handles.push(scope.spawn(move || -> Result<(), String> {
                let worker_agent = build_http_agent(timeout_secs);
                let resp = worker_agent
                    .get(url)
                    .header("Range", &format!("bytes={range_start}-{range_end}"))
                    .call()
                    .map_err(|e| e.to_string())?;

                if resp.status() != 206 {
                    return Err(format!(
                        "expected 206 Partial Content, got {}",
                        resp.status()
                    ));
                }

                let mut reader = resp.into_body().into_reader();
                let mut buf = vec![0u8; 64 * 1024];
                let mut offset = range_start;
                let expected_end = range_end + 1;

                loop {
                    let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    let slice_end = offset + n as u64;
                    if slice_end > expected_end {
                        return Err("server sent more bytes than requested range".to_owned());
                    }
                    f.write_all_at(&buf[..n], offset)
                        .map_err(|e| e.to_string())?;
                    offset = slice_end;
                    counter.fetch_add(n as u64, Ordering::Relaxed);
                    bar.inc(n as u64);
                }

                if offset != expected_end {
                    return Err(format!(
                        "truncated range {range_start}-{range_end}: stopped at {offset}"
                    ));
                }
                Ok(())
            }));
        }

        for h in handles {
            match h.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err("download worker thread panicked".to_owned()),
            }
        }
        Ok(())
    });

    if let Err(e) = result {
        pb.finish_and_clear();
        let _ = fs::remove_file(part_path);
        return Err(e);
    }
    if written_total.load(Ordering::Relaxed) != total_len {
        pb.finish_and_clear();
        let _ = fs::remove_file(part_path);
        return Err("segmented download byte count mismatch".to_owned());
    }
    finish_byte_bar(&pb, multi, anchor, opts.show_progress, label, total_len);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn download_single_stream(
    agent: &Agent,
    url: &str,
    part_path: &Path,
    label: &str,
    opts: &DownloadOptions,
    multi: &MultiProgress,
    anchor: Option<&ProgressBar>,
    probe_bar: Option<&ProgressBar>,
) -> Result<u64, AttemptError> {
    let existing_len = fs::metadata(part_path).map_or(0, |m| m.len());
    let mut req = agent.get(url);
    if existing_len > 0 {
        req = req.header("Range", &format!("bytes={existing_len}-"));
    }

    let resp = req.call().map_err(|e| match &e {
        ureq::Error::StatusCode(404 | 410) => AttemptError::NotFound(e.to_string()),
        _ => AttemptError::HostUnreachable(e.to_string()),
    })?;
    let status = resp.status();
    let append = status == 206 && existing_len > 0;
    let content_len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let total = content_len.map(|c| if append { existing_len + c } else { c });

    if let Some(pb) = probe_bar {
        pb.finish_and_clear();
    }
    emit_status(
        multi,
        opts.show_progress,
        &format!(
            "  {} {url}",
            "->".if_supports_color(Stream::Stderr, |s| s.style(Style::new().cyan().bold()))
        ),
    );

    let mut file: File = if append {
        OpenOptions::new()
            .append(true)
            .open(part_path)
            .map_err(|e| AttemptError::Transfer(e.to_string()))?
    } else {
        File::create(part_path).map_err(|e| AttemptError::Transfer(e.to_string()))?
    };

    let pb = make_byte_bar(multi, anchor, total, label, opts.show_progress);
    if append {
        pb.set_position(existing_len);
    }

    let mut reader = resp.into_body().into_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut copied = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            pb.finish_and_clear();
            AttemptError::Transfer(e.to_string())
        })?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| {
            pb.finish_and_clear();
            AttemptError::Transfer(e.to_string())
        })?;
        copied += n as u64;
        pb.inc(n as u64);
    }
    file.flush()
        .map_err(|e| AttemptError::Transfer(e.to_string()))?;
    let final_bytes = if append {
        existing_len + copied
    } else {
        copied
    };
    finish_byte_bar(&pb, multi, anchor, opts.show_progress, label, final_bytes);
    Ok(final_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, BufRead, BufReader};
    use std::net::TcpListener;
    use tempfile::tempdir;

    #[test]
    fn glep75_blake2b_prefix_matches_gentoo_mirrors() {
        assert_eq!(glep75_prefix("ripgrep-15.2.0.tar.gz"), "2e");
    }

    #[test]
    fn expand_distfile_urls_orders_glep75_flat_and_thirdparty_mirrors() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("var/db/repos/gentoo");
        let profile = repo.join("profiles/test");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("make.defaults"), "ARCH=\"amd64\"\n").unwrap();
        fs::write(
            repo.join("profiles/thirdpartymirrors"),
            "gnu https://ftpmirror.gnu.org/gnu https://ftp.gnu.org/gnu\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("etc/portage/repos.conf")).unwrap();
        fs::write(
            root.join("etc/portage/repos.conf/gentoo.conf"),
            format!(
                "[DEFAULT]\nmain-repo = gentoo\n\n[gentoo]\nlocation = {}\n",
                repo.display()
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&profile, root.join("etc/portage/make.profile")).unwrap();
        fs::write(
            root.join("etc/portage/make.conf"),
            "GENTOO_MIRRORS=\"https://distfiles.gentoo.org/ https://mirrors.bfsu.edu.cn/gentoo/\"\n",
        )
        .unwrap();

        let cfg = PortageConfig::load(rmerge_config::PortagePaths::new(root, root)).unwrap();
        let task = DistfileTask {
            filename: "hello-2.12.3.tar.gz".to_owned(),
            urls: vec![
                "mirror://gnu/hello/hello-2.12.3.tar.gz".to_owned(),
                "https://upstream.example/hello-2.12.3.tar.gz".to_owned(),
            ],
            manifest: None,
            mirror_restricted: false,
            primary_uri: false,
        };
        let urls = expand_distfile_urls(&task, &cfg);
        assert_eq!(
            urls,
            vec![
                "https://distfiles.gentoo.org/distfiles/32/hello-2.12.3.tar.gz",
                "https://distfiles.gentoo.org/distfiles/hello-2.12.3.tar.gz",
                "https://mirrors.bfsu.edu.cn/gentoo/distfiles/32/hello-2.12.3.tar.gz",
                "https://mirrors.bfsu.edu.cn/gentoo/distfiles/hello-2.12.3.tar.gz",
                "https://ftpmirror.gnu.org/gnu/hello/hello-2.12.3.tar.gz",
                "https://ftp.gnu.org/gnu/hello/hello-2.12.3.tar.gz",
                "https://upstream.example/hello-2.12.3.tar.gz",
            ]
        );

        let mirror_restricted = DistfileTask {
            mirror_restricted: true,
            ..task.clone()
        };
        assert_eq!(
            expand_distfile_urls(&mirror_restricted, &cfg),
            vec![
                "https://ftpmirror.gnu.org/gnu/hello/hello-2.12.3.tar.gz",
                "https://ftp.gnu.org/gnu/hello/hello-2.12.3.tar.gz",
                "https://upstream.example/hello-2.12.3.tar.gz",
            ]
        );

        let primary_uri = DistfileTask {
            primary_uri: true,
            ..task
        };
        assert_eq!(
            expand_distfile_urls(&primary_uri, &cfg)[0],
            "https://ftpmirror.gnu.org/gnu/hello/hello-2.12.3.tar.gz"
        );
    }

    #[test]
    fn multi_threaded_segmented_range_download_integrity() {
        let payload: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
        let payload_arc = Arc::new(payload.clone());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let data_srv = Arc::clone(&payload_arc);

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let data = Arc::clone(&data_srv);
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).is_err() {
                                return;
                            }
                            let is_head = req_line.starts_with("HEAD ");
                            let mut range_hdr = None;
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" {
                                    break;
                                }
                                if let Some(v) = hdr
                                    .strip_prefix("Range:")
                                    .or_else(|| hdr.strip_prefix("range:"))
                                {
                                    range_hdr = Some(v.trim().to_owned());
                                }
                            }
                            if is_head {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    data.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            } else if let Some(r) = range_hdr
                                .and_then(|s| s.strip_prefix("bytes=").map(ToOwned::to_owned))
                            {
                                let (a, b) = r.split_once('-').unwrap();
                                let start: usize = a.parse().unwrap();
                                let end: usize = b.parse().unwrap();
                                let slice = &data[start..=end];
                                let resp = format!(
                                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    data.len(),
                                    slice.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.write_all(slice);
                            } else {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    data.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.write_all(&data);
                            }
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tempdir().unwrap();
        let dest = dir.path().join("big.bin");
        let opts = DownloadOptions {
            concurrent_files: 2,
            threads_per_file: 4,
            segment_threshold_bytes: 16 * 1024,
            timeout_secs: 15,
            show_progress: false,
        };
        let n = fetch_url_to_file(&format!("http://{addr}/big.bin"), &dest, &opts).unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert_eq!(n, payload.len() as u64);
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }
}
