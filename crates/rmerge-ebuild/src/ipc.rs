use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rmerge_pms::Atom;
use rmerge_repo::Vdb;

use crate::EbuildError;

/// Lightweight Unix Domain Socket IPC server answering ebuild helper queries
/// (`has_version`, `best_version`) directly from in-memory VDB in microseconds.
#[derive(Debug)]
pub struct IpcServer {
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl IpcServer {
    pub fn start(sock_path: &Path, vdb: &Vdb) -> Result<Self, EbuildError> {
        Self::start_with_broot(sock_path, vdb, None)
    }

    /// Starts an IPC server answering both target `ROOT` (`-r`/`-d`) and optional host `BROOT`
    /// (`-b`/`--host-root`) `has_version` / `best_version` queries.
    pub fn start_with_broot(
        sock_path: &Path,
        vdb: &Vdb,
        broot_vdb: Option<&Vdb>,
    ) -> Result<Self, EbuildError> {
        let _ = fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path).map_err(|source| EbuildError::Io {
            path: sock_path.to_path_buf(),
            source,
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|e| EbuildError::Ipc(e.to_string()))?;

        // Snapshot minimal VDB entries for lock-free reads on the IPC thread.
        let snapshot = Vdb::from_packages(vdb.packages.clone());
        let broot_snapshot = broot_vdb.map(|b| Vdb::from_packages(b.packages.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_client(stream, &snapshot, broot_snapshot.as_ref());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            sock_path: sock_path.to_path_buf(),
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn handle_client(stream: UnixStream, vdb: &Vdb, broot_vdb: Option<&Vdb>) -> std::io::Result<()> {
    // Prevent a stalled peer from ever blocking `IpcServer::drop()` thread join.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let trimmed = line.trim();

    if let Some(atom_str) = trimmed.strip_prefix("HAS_VERSION_BROOT ") {
        let target_vdb = broot_vdb.unwrap_or(vdb);
        let found = atom_str
            .parse::<Atom>()
            .is_ok_and(|a| !target_vdb.find_matching(&a).is_empty());
        writer.write_all(if found { b"OK 1\n" } else { b"OK 0\n" })?;
    } else if let Some(atom_str) = trimmed.strip_prefix("BEST_VERSION_BROOT ") {
        let target_vdb = broot_vdb.unwrap_or(vdb);
        let best = atom_str
            .parse::<Atom>()
            .ok()
            .and_then(|a| {
                target_vdb
                    .find_matching(&a)
                    .into_iter()
                    .next()
                    .map(|p| p.cpv.to_string())
            })
            .unwrap_or_default();
        writeln!(writer, "OK {best}")?;
    } else if let Some(atom_str) = trimmed.strip_prefix("HAS_VERSION ") {
        let found = atom_str
            .parse::<Atom>()
            .is_ok_and(|a| !vdb.find_matching(&a).is_empty());
        writer.write_all(if found { b"OK 1\n" } else { b"OK 0\n" })?;
    } else if let Some(atom_str) = trimmed.strip_prefix("BEST_VERSION ") {
        let best = atom_str
            .parse::<Atom>()
            .ok()
            .and_then(|a| {
                vdb.find_matching(&a)
                    .into_iter()
                    .next()
                    .map(|p| p.cpv.to_string())
            })
            .unwrap_or_default();
        writeln!(writer, "OK {best}")?;
    } else {
        writer.write_all(b"ERR unknown command\n")?;
    }
    Ok(())
}

/// Client used by `rmerge __helper` to talk to the parent `IpcServer`.
#[derive(Debug)]
pub struct IpcClient;

impl IpcClient {
    pub fn query(sock_path: &Path, request: &str) -> Result<String, EbuildError> {
        let mut stream = UnixStream::connect(sock_path)
            .map_err(|e| EbuildError::Ipc(format!("connect {}: {e}", sock_path.display())))?;
        writeln!(stream, "{request}").map_err(|e| EbuildError::Ipc(e.to_string()))?;
        let mut reader = BufReader::new(stream);
        let mut resp = String::new();
        reader
            .read_line(&mut resp)
            .map_err(|e| EbuildError::Ipc(e.to_string()))?;
        Ok(resp.trim().to_owned())
    }
}
