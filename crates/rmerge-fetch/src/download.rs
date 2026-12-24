use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            concurrent_files: 4,
            threads_per_file: 4,
            segment_threshold_bytes: 2 * 1024 * 1024, // 2 MiB
            timeout_secs: 45,
        }
    }
}

pub(crate) fn build_http_agent(timeout_secs: u64) -> Agent {
    Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15.min(timeout_secs))))
        .timeout_recv_response(Some(Duration::from_secs(timeout_secs)))
        .timeout_recv_body(Some(Duration::from_secs(timeout_secs.max(60))))
        .build()
        .into()
}

/// Downloads and verifies a batch of distfiles in parallel into `${DISTDIR}` with mirror fallback
/// and multi-threaded HTTP Range segmentation for large files.
pub fn fetch_distfiles(
    tasks: &[DistfileTask],
    config: &PortageConfig,
    opts: &DownloadOptions,
) -> Result<Vec<PathBuf>, FetchError> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(&config.distdir).map_err(|source| FetchError::Io {
        path: config.distdir.clone(),
        source,
    })?;

    let mirrors = config.gentoo_mirrors();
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
            .map(|task| fetch_one(task, &config.distdir, &mirrors, opts))
            .collect()
    })
}

/// Downloads a single URL directly to `dest` using segmented Range threads when supported.
pub fn fetch_url_to_file(
    url: &str,
    dest: &Path,
    opts: &DownloadOptions,
) -> Result<u64, FetchError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|source| FetchError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let part = dest.with_extension("rmerge_part");
    let agent = build_http_agent(opts.timeout_secs);
    let downloaded = download_best_strategy(&agent, url, &part, opts).map_err(|reason| {
        FetchError::DownloadFailed {
            filename: dest.display().to_string(),
            reason,
        }
    })?;
    fs::rename(&part, dest).map_err(|source| FetchError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    Ok(downloaded)
}

fn fetch_one(
    task: &DistfileTask,
    distdir: &Path,
    mirrors: &[&str],
    opts: &DownloadOptions,
) -> Result<PathBuf, FetchError> {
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

    let mut candidates = Vec::with_capacity(mirrors.len() + task.urls.len());
    for mirror in mirrors {
        let base = mirror.trim_end_matches('/');
        candidates.push(format!("{base}/distfiles/{}", task.filename));
    }
    for url in &task.urls {
        if !url.starts_with("mirror://") {
            candidates.push(url.clone());
        }
    }

    let part_path = distdir.join(format!("{}.__rmerge_part__", task.filename));
    let agent = build_http_agent(opts.timeout_secs);
    let mut last_err = String::from("no candidate URLs");

    for url in &candidates {
        match download_best_strategy(&agent, url, &part_path, opts) {
            Ok(_) => {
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
            Err(e) => {
                last_err = e;
            }
        }
    }

    Err(FetchError::DownloadFailed {
        filename: task.filename.clone(),
        reason: last_err,
    })
}

/// Probes `HEAD` for `Accept-Ranges: bytes` + `Content-Length`; uses parallel segmented writes
/// (`FileExt::write_all_at`) when large enough, otherwise falls back to resumable single-stream.
fn download_best_strategy(
    agent: &Agent,
    url: &str,
    part_path: &Path,
    opts: &DownloadOptions,
) -> Result<u64, String> {
    if opts.threads_per_file > 1
        && let Some(total_len) = probe_range_support(agent, url)
        && total_len >= opts.segment_threshold_bytes
        && download_segmented(url, part_path, total_len, opts).is_ok()
    {
        return Ok(total_len);
    }
    download_single_stream(agent, url, part_path)
}

fn probe_range_support(agent: &Agent, url: &str) -> Option<u64> {
    let resp = agent.head(url).call().ok()?;
    let accept_ranges = resp
        .headers()
        .get("accept-ranges")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !accept_ranges.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())?;
    (len > 0).then_some(len)
}

/// Downloads `total_len` bytes concurrently across `opts.threads_per_file` HTTP Range workers,
/// writing each segment directly at its exact file offset via safe `FileExt::write_all_at`.
fn download_segmented(
    url: &str,
    part_path: &Path,
    total_len: u64,
    opts: &DownloadOptions,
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

    let result: Result<(), String> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(ranges.len());
        for (range_start, range_end) in ranges {
            let f = Arc::clone(&shared_file);
            let counter = Arc::clone(&written_total);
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
        let _ = fs::remove_file(part_path);
        return Err(e);
    }
    if written_total.load(Ordering::Relaxed) != total_len {
        let _ = fs::remove_file(part_path);
        return Err("segmented download byte count mismatch".to_owned());
    }
    Ok(())
}

fn download_single_stream(agent: &Agent, url: &str, part_path: &Path) -> Result<u64, String> {
    let existing_len = fs::metadata(part_path).map_or(0, |m| m.len());
    let mut req = agent.get(url);
    if existing_len > 0 {
        req = req.header("Range", &format!("bytes={existing_len}-"));
    }

    let resp = req.call().map_err(|e| e.to_string())?;
    let status = resp.status();
    let append = status == 206 && existing_len > 0;

    let mut file: File = if append {
        OpenOptions::new()
            .append(true)
            .open(part_path)
            .map_err(|e| e.to_string())?
    } else {
        File::create(part_path).map_err(|e| e.to_string())?
    };

    let mut reader = resp.into_body().into_reader();
    let copied = io::copy(&mut reader, &mut file).map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    Ok(if append {
        existing_len + copied
    } else {
        copied
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use tempfile::tempdir;

    #[test]
    fn multi_threaded_segmented_range_download_integrity() {
        // Spin up a real local HTTP/1.1 Range-capable server on 127.0.0.1:0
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
            segment_threshold_bytes: 16 * 1024, // force 4-thread segmented download
            timeout_secs: 15,
        };
        let n = fetch_url_to_file(&format!("http://{addr}/big.bin"), &dest, &opts).unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert_eq!(n, payload.len() as u64);
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }
}
