use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

use bzip2::read::BzDecoder;
use compact_str::CompactString;
use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
use rmerge_config::PortageConfig;
use rmerge_pms::{Cpv, Slot};
use rustc_hash::{FxHashMap, FxHashSet};
use tar::{Archive, Builder, Header};

use crate::RepoError;
use crate::crypto::compute_bytes_digests;

/// Supported Gentoo binary package container formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinPkgFormat {
    /// GLEP 78 GPKG (`.gpkg.tar`).
    Gpkg,
    /// Legacy XPAK (`.tbz2` / `.xpak`).
    Xpak,
}

/// Metadata extracted from a GPKG or XPAK binary package.
#[derive(Debug, Clone)]
pub struct BinPkgHeader {
    pub format: BinPkgFormat,
    pub metadata: FxHashMap<String, Vec<u8>>,
}

impl BinPkgHeader {
    pub fn get_str(&self, key: &str) -> Option<String> {
        self.metadata
            .get(key)
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(|s| s.trim().to_owned())
    }
}

/// Entry from a Gentoo binary repository `${PKGDIR}/Packages` index.
#[derive(Debug, Clone)]
pub struct BinPkgIndexEntry {
    pub binrepo: CompactString,
    pub cpv: Cpv,
    pub slot: Slot,
    pub build_id: Option<u64>,
    pub build_time: u64,
    pub size: u64,
    pub path: Option<String>,
    pub use_flags: FxHashSet<CompactString>,
    pub iuse: Vec<CompactString>,
    pub rdepend: String,
    pub md5: Option<String>,
    pub sha512: Option<String>,
    pub blake2b: Option<String>,
}

/// Aggregated index of locally cached binhost & `${PKGDIR}` `Packages` manifests.
#[derive(Debug, Default)]
pub struct BinHostIndex {
    by_cpv: FxHashMap<Cpv, Vec<BinPkgIndexEntry>>,
}

impl BinHostIndex {
    /// Loads cached binhost `Packages` entries matching `filter_cpvs` (if non-empty) from
    /// `/var/cache/edb/binhost`, `binrepos.conf` locations, and `${PKGDIR}/Packages`.
    /// Filtering raw blocks by `CPV:` avoids allocating tens of thousands of unused entries.
    pub fn load_for_cpvs(config: &PortageConfig, filter_cpvs: &FxHashSet<String>) -> Self {
        let mut by_cpv: FxHashMap<Cpv, Vec<BinPkgIndexEntry>> = FxHashMap::default();
        let edb_binhost = config.paths.root.join("var/cache/edb/binhost");

        let mut ingest = |raw: &str, repo_name: &str| {
            for entry in parse_packages_index_filtered(raw, repo_name, filter_cpvs) {
                by_cpv.entry(entry.cpv.clone()).or_default().push(entry);
            }
        };

        let local_pkg_idx = config.pkgdir.join("Packages");
        if let Ok(raw) = fs::read_to_string(&local_pkg_idx) {
            ingest(&raw, "local");
        }

        for repo in config.binrepos.values() {
            let mut candidates = Vec::new();
            if let Some(loc) = &repo.location {
                candidates.push(loc.join("Packages"));
            }
            if let Some(stripped) = repo
                .sync_uri
                .strip_prefix("https://")
                .or_else(|| repo.sync_uri.strip_prefix("http://"))
            {
                let rel = stripped.trim_end_matches('/');
                candidates.push(edb_binhost.join(rel).join("Packages"));
            }

            for path in candidates {
                if let Ok(raw) = fs::read_to_string(&path) {
                    ingest(&raw, repo.name.as_str());
                    break;
                }
            }
        }

        Self { by_cpv }
    }

    /// Loads all entries from configured binhosts.
    pub fn load(config: &PortageConfig) -> Self {
        Self::load_for_cpvs(config, &FxHashSet::default())
    }

    /// Finds the highest-priority, newest (`BUILD_ID` / `BUILD_TIME`) binary package matching
    /// `cpv` and exact effective USE flags (`--binpkg-respect-use=y` semantics).
    pub fn find_matching(
        &self,
        cpv: &Cpv,
        eff_use: &FxHashSet<CompactString>,
        iuse: &[CompactString],
    ) -> Option<&BinPkgIndexEntry> {
        self.find_all_matching(cpv, eff_use, iuse)
            .into_iter()
            .next()
    }

    /// Returns all matching binary packages ordered by binrepo priority, then newest `BUILD_ID` / `BUILD_TIME`.
    pub fn find_all_matching(
        &self,
        cpv: &Cpv,
        eff_use: &FxHashSet<CompactString>,
        iuse: &[CompactString],
    ) -> Vec<&BinPkgIndexEntry> {
        let Some(entries) = self.by_cpv.get(cpv) else {
            return Vec::new();
        };
        let declared: FxHashSet<&str> = iuse
            .iter()
            .map(|f| f.trim_start_matches(['+', '-']))
            .collect();

        // Preserve binrepo priority ordering while picking highest BUILD_ID / BUILD_TIME within each binrepo.
        let mut by_repo: Vec<(CompactString, Vec<&BinPkgIndexEntry>)> = Vec::new();
        for entry in entries {
            let matches_use = declared
                .iter()
                .all(|&flag| eff_use.contains(flag) == entry.use_flags.contains(flag));
            if !matches_use {
                continue;
            }
            if let Some((_, list)) = by_repo.iter_mut().find(|(r, _)| *r == entry.binrepo) {
                list.push(entry);
            } else {
                by_repo.push((entry.binrepo.clone(), vec![entry]));
            }
        }

        let mut out = Vec::new();
        for (_, mut list) in by_repo {
            list.sort_by(|a, b| {
                b.build_id
                    .unwrap_or(0)
                    .cmp(&a.build_id.unwrap_or(0))
                    .then_with(|| b.build_time.cmp(&a.build_time))
            });
            out.extend(list);
        }
        out
    }
}

/// Parses a Portage `${PKGDIR}/Packages` index file.
pub fn parse_packages_index(raw: &str, binrepo: &str) -> Vec<BinPkgIndexEntry> {
    parse_packages_index_filtered(raw, binrepo, &FxHashSet::default())
}

fn parse_packages_index_filtered(
    raw: &str,
    binrepo: &str,
    filter_cpvs: &FxHashSet<String>,
) -> Vec<BinPkgIndexEntry> {
    let mut entries = Vec::new();
    // Sections are separated by blank lines; the first section is the global header.
    for block in raw.split("\n\n").skip(1) {
        if !filter_cpvs.is_empty() {
            let Some(cpv_val) = block
                .lines()
                .find_map(|l| l.strip_prefix("CPV:").map(str::trim))
            else {
                continue;
            };
            if !filter_cpvs.contains(cpv_val) {
                continue;
            }
        }
        let mut fields: FxHashMap<&str, &str> = FxHashMap::default();
        for line in block.lines() {
            if let Some((k, v)) = line.split_once(':') {
                fields.insert(k.trim(), v.trim());
            }
        }
        let Some(cpv_str) = fields.get("CPV") else {
            continue;
        };
        let Ok(cpv) = cpv_str.parse::<Cpv>() else {
            continue;
        };
        let slot = fields
            .get("SLOT")
            .and_then(|s| s.parse().ok())
            .unwrap_or_default();
        let build_id = fields.get("BUILD_ID").and_then(|s| s.parse().ok());
        let build_time = fields
            .get("BUILD_TIME")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let size = fields.get("SIZE").and_then(|s| s.parse().ok()).unwrap_or(0);
        let use_flags = fields
            .get("USE")
            .map(|s| s.split_whitespace().map(CompactString::new).collect())
            .unwrap_or_default();
        let iuse = fields
            .get("IUSE")
            .map(|s| s.split_whitespace().map(CompactString::new).collect())
            .unwrap_or_default();

        entries.push(BinPkgIndexEntry {
            binrepo: CompactString::new(binrepo),
            cpv,
            slot,
            build_id,
            build_time,
            size,
            path: fields.get("PATH").map(|&s| s.to_owned()),
            use_flags,
            iuse,
            rdepend: fields.get("RDEPEND").copied().unwrap_or("").to_owned(),
            md5: fields.get("MD5").map(|&s| s.to_owned()),
            sha512: fields.get("SHA512").map(|&s| s.to_owned()),
            blake2b: fields.get("BLAKE2B").map(|&s| s.to_owned()),
        });
    }
    entries
}

/// Detects container format (GPKG vs XPAK) and extracts all metadata key/value entries.
pub fn read_binpkg_metadata(path: &Path) -> Result<BinPkgHeader, RepoError> {
    let name = path.to_string_lossy();
    if name.ends_with(".gpkg.tar") {
        read_gpkg_metadata(path)
    } else {
        read_xpak_metadata(path)
    }
}

/// Extracts the filesystem image payload of a GPKG or XPAK package into `dest_dir`.
pub fn unpack_binpkg_image(path: &Path, dest_dir: &Path) -> Result<(), RepoError> {
    fs::create_dir_all(dest_dir).map_err(|source| RepoError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;
    if path.to_string_lossy().ends_with(".gpkg.tar") {
        unpack_gpkg_image(path, dest_dir)
    } else {
        unpack_xpak_image(path, dest_dir)
    }
}

fn read_gpkg_metadata(path: &Path) -> Result<BinPkgHeader, RepoError> {
    let file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut outer = Archive::new(file);
    let mut has_marker = false;
    let mut metadata = FxHashMap::default();

    for entry in outer.entries().map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })? {
        let mut entry = entry.map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let ep = entry
            .path()
            .map_err(|source| RepoError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .to_string_lossy()
            .into_owned();
        let fname = ep.rsplit('/').next().unwrap_or(&ep);
        if fname == "gpkg-1" {
            has_marker = true;
            continue;
        }
        if fname.starts_with("metadata.tar") {
            let mut raw = Vec::new();
            entry
                .read_to_end(&mut raw)
                .map_err(|source| RepoError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            let decoded = decompress_by_ext(fname, &raw).map_err(|e| RepoError::InvalidBinPkg {
                path: path.to_path_buf(),
                msg: e.to_string(),
            })?;
            let mut inner = Archive::new(Cursor::new(decoded));
            for m in inner.entries().map_err(|source| RepoError::Io {
                path: path.to_path_buf(),
                source,
            })? {
                let mut m = m.map_err(|source| RepoError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
                if !m.header().entry_type().is_file() {
                    continue;
                }
                let mp = m.path().ok().map(|p| p.to_string_lossy().into_owned());
                if let Some(mp) = mp {
                    let key = mp.rsplit('/').next().unwrap_or(&mp).to_owned();
                    let mut val = Vec::new();
                    let _ = m.read_to_end(&mut val);
                    metadata.insert(key, val);
                }
            }
        }
    }

    if !has_marker {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "missing gpkg-1 format marker".to_owned(),
        });
    }

    Ok(BinPkgHeader {
        format: BinPkgFormat::Gpkg,
        metadata,
    })
}

fn unpack_gpkg_image(path: &Path, dest_dir: &Path) -> Result<(), RepoError> {
    let file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut outer = Archive::new(file);
    for entry in outer.entries().map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })? {
        let mut entry = entry.map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let ep = entry
            .path()
            .map_err(|source| RepoError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .to_string_lossy()
            .into_owned();
        let fname = ep.rsplit('/').next().unwrap_or(&ep);
        if fname.starts_with("image.tar") {
            let mut raw = Vec::new();
            entry
                .read_to_end(&mut raw)
                .map_err(|source| RepoError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            let decoded = decompress_by_ext(fname, &raw).map_err(|e| RepoError::InvalidBinPkg {
                path: path.to_path_buf(),
                msg: e.to_string(),
            })?;
            let mut inner = Archive::new(Cursor::new(decoded));
            inner.set_preserve_permissions(true);
            inner.set_preserve_mtime(true);
            inner.unpack(dest_dir).map_err(|source| RepoError::Io {
                path: dest_dir.to_path_buf(),
                source,
            })?;
            return Ok(());
        }
    }
    Err(RepoError::InvalidBinPkg {
        path: path.to_path_buf(),
        msg: "missing image.tar.* member in GPKG".to_owned(),
    })
}

/// Parses legacy XPAK trailer (`XPAKPACK <index_len> <data_len> <index> <data> XPAKSTOP <offset> STOP`).
fn read_xpak_metadata(path: &Path) -> Result<BinPkgHeader, RepoError> {
    let mut file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let total_len = file
        .metadata()
        .map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if total_len < 32 {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "file too small for XPAK trailer".to_owned(),
        });
    }

    // Last 8 bytes: 4-byte big-endian XPAK offset + "STOP"
    file.seek(SeekFrom::End(-8))
        .map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut tail = [0u8; 8];
    file.read_exact(&mut tail).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if &tail[4..8] != b"STOP" {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "missing XPAK STOP trailer".to_owned(),
        });
    }
    let xpak_len = u64::from(u32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]));
    let xpak_start =
        total_len
            .checked_sub(xpak_len + 8)
            .ok_or_else(|| RepoError::InvalidBinPkg {
                path: path.to_path_buf(),
                msg: "corrupt XPAK offset".to_owned(),
            })?;

    file.seek(SeekFrom::Start(xpak_start))
        .map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut buf = vec![0u8; xpak_len as usize];
    file.read_exact(&mut buf).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    if buf.len() < 16 || &buf[0..8] != b"XPAKPACK" {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "missing XPAKPACK header".to_owned(),
        });
    }
    let index_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    let data_len = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
    if 16 + index_len + data_len > buf.len() {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "XPAK lengths exceed buffer".to_owned(),
        });
    }

    let index_slice = &buf[16..16 + index_len];
    let data_slice = &buf[16 + index_len..16 + index_len + data_len];
    let mut metadata = FxHashMap::default();
    let mut pos = 0;

    while pos + 4 <= index_slice.len() {
        let name_len = u32::from_be_bytes([
            index_slice[pos],
            index_slice[pos + 1],
            index_slice[pos + 2],
            index_slice[pos + 3],
        ]) as usize;
        pos += 4;
        if pos + name_len + 8 > index_slice.len() {
            break;
        }
        let key = String::from_utf8_lossy(&index_slice[pos..pos + name_len]).into_owned();
        pos += name_len;
        let data_off = u32::from_be_bytes([
            index_slice[pos],
            index_slice[pos + 1],
            index_slice[pos + 2],
            index_slice[pos + 3],
        ]) as usize;
        let item_len = u32::from_be_bytes([
            index_slice[pos + 4],
            index_slice[pos + 5],
            index_slice[pos + 6],
            index_slice[pos + 7],
        ]) as usize;
        pos += 8;
        if data_off + item_len <= data_slice.len() {
            metadata.insert(key, data_slice[data_off..data_off + item_len].to_vec());
        }
    }

    Ok(BinPkgHeader {
        format: BinPkgFormat::Xpak,
        metadata,
    })
}

fn unpack_xpak_image(path: &Path, dest_dir: &Path) -> Result<(), RepoError> {
    let file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = BzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.unpack(dest_dir).map_err(|source| RepoError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn decompress_by_ext(filename: &str, data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("zst") => {
            zstd::stream::Decoder::new(Cursor::new(data))?.read_to_end(&mut out)?;
        }
        Some("gz") => {
            GzDecoder::new(Cursor::new(data)).read_to_end(&mut out)?;
        }
        Some("bz2") => {
            BzDecoder::new(Cursor::new(data)).read_to_end(&mut out)?;
        }
        Some("xz") => {
            XzReader::new(Cursor::new(data), true).read_to_end(&mut out)?;
        }
        Some("tar") => {
            out.extend_from_slice(data);
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported binpkg compression: {filename}"),
            ));
        }
    }
    Ok(out)
}

/// GLEP 78 GPKG writer producing Portage-compatible `.gpkg.tar` packages with zstd compression.
#[derive(Debug)]
pub struct GpkgBuilder {
    base_name: String,
    metadata: Vec<(String, Vec<u8>)>,
}

impl GpkgBuilder {
    pub fn new(pf: &str, build_id: Option<u64>) -> Self {
        let base_name = match build_id {
            Some(id) => format!("{pf}-{id}"),
            None => pf.to_owned(),
        };
        Self {
            base_name,
            metadata: Vec::new(),
        }
    }

    pub fn add_metadata(&mut self, name: impl Into<String>, content: impl Into<Vec<u8>>) {
        self.metadata.push((name.into(), content.into()));
    }

    /// Packs `image_dir` (`${D}`) and accumulated metadata into a GLEP 78 `.gpkg.tar` file.
    pub fn build(&self, image_dir: &Path, output_path: &Path) -> Result<(), RepoError> {
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent).map_err(|source| RepoError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        // 1. Build inner `metadata.tar.zst`
        let meta_tar_zst = {
            let mut raw_tar = Vec::new();
            {
                let mut tb = Builder::new(&mut raw_tar);
                for (name, bytes) in &self.metadata {
                    let mut hdr = Header::new_ustar();
                    hdr.set_size(bytes.len() as u64);
                    hdr.set_mode(0o644);
                    hdr.set_cksum();
                    tb.append_data(&mut hdr, format!("metadata/{name}"), bytes.as_slice())
                        .map_err(|source| RepoError::Io {
                            path: output_path.to_path_buf(),
                            source,
                        })?;
                }
                tb.finish().map_err(|source| RepoError::Io {
                    path: output_path.to_path_buf(),
                    source,
                })?;
            }
            zstd::stream::encode_all(Cursor::new(raw_tar), 3).map_err(|source| RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            })?
        };

        // 2. Build inner `image.tar.zst`
        let img_tar_zst = {
            let mut raw_tar = Vec::new();
            {
                let mut tb = Builder::new(&mut raw_tar);
                tb.follow_symlinks(false);
                tb.append_dir_all("image", image_dir)
                    .map_err(|source| RepoError::Io {
                        path: image_dir.to_path_buf(),
                        source,
                    })?;
                tb.finish().map_err(|source| RepoError::Io {
                    path: output_path.to_path_buf(),
                    source,
                })?;
            }
            zstd::stream::encode_all(Cursor::new(raw_tar), 3).map_err(|source| RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            })?
        };

        // 3. Build GLEP 78 `Manifest`
        let (meta_b2, meta_s512) = compute_bytes_digests(&meta_tar_zst);
        let (img_b2, img_s512) = compute_bytes_digests(&img_tar_zst);
        let manifest = format!(
            "DATA metadata.tar.zst {} BLAKE2B {} SHA512 {}\nDATA image.tar.zst {} BLAKE2B {} SHA512 {}\n",
            meta_tar_zst.len(),
            meta_b2,
            meta_s512,
            img_tar_zst.len(),
            img_b2,
            img_s512,
        );

        // 4. Write outer uncompressed ustar container in GLEP 78 member order
        let out_file = File::create(output_path).map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        let mut outer = Builder::new(out_file);

        let append_bytes =
            |builder: &mut Builder<File>, rel: &str, data: &[u8]| -> io::Result<()> {
                let mut hdr = Header::new_ustar();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o644);
                hdr.set_cksum();
                builder.append_data(&mut hdr, format!("{}/{rel}", self.base_name), data)
            };

        append_bytes(&mut outer, "gpkg-1", &[]).map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        append_bytes(&mut outer, "metadata.tar.zst", &meta_tar_zst).map_err(|source| {
            RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            }
        })?;
        append_bytes(&mut outer, "image.tar.zst", &img_tar_zst).map_err(|source| {
            RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            }
        })?;
        append_bytes(&mut outer, "Manifest", manifest.as_bytes()).map_err(|source| {
            RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            }
        })?;

        let mut f = outer.into_inner().map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        f.flush().map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn gpkg_build_and_read_roundtrip() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("image");
        fs::create_dir_all(img.join("usr/bin")).unwrap();
        fs::write(img.join("usr/bin/demo"), b"#!/bin/sh\necho hi\n").unwrap();

        let out = dir.path().join("demo-1.0.gpkg.tar");
        let mut builder = GpkgBuilder::new("demo-1.0", Some(1));
        builder.add_metadata("PF", b"demo-1.0".to_vec());
        builder.add_metadata("SLOT", b"0".to_vec());
        builder.build(&img, &out).unwrap();

        let hdr = read_binpkg_metadata(&out).unwrap();
        assert_eq!(hdr.format, BinPkgFormat::Gpkg);
        assert_eq!(hdr.get_str("PF").as_deref(), Some("demo-1.0"));
        assert_eq!(hdr.get_str("SLOT").as_deref(), Some("0"));

        let extracted = dir.path().join("extracted");
        unpack_binpkg_image(&out, &extracted).unwrap();
        assert!(extracted.join("image/usr/bin/demo").is_file());
    }

    #[test]
    fn binhost_index_prefers_newest_build_id_within_priority_order() {
        let packages_raw = "\
VERSION: 1

CPV: sys-apps/ripgrep-15.2.0
SLOT: 0
BUILD_ID: 1
BUILD_TIME: 100
SIZE: 1000
PATH: sys-apps/ripgrep/ripgrep-15.2.0-1.gpkg.tar
USE: pcre
IUSE: debug +pcre

CPV: sys-apps/ripgrep-15.2.0
SLOT: 0
BUILD_ID: 2
BUILD_TIME: 200
SIZE: 1001
PATH: sys-apps/ripgrep/ripgrep-15.2.0-2.gpkg.tar
USE: pcre
IUSE: debug +pcre
";
        let mut by_cpv: FxHashMap<Cpv, Vec<BinPkgIndexEntry>> = FxHashMap::default();
        for e in parse_packages_index(packages_raw, "gentoo-official") {
            by_cpv.entry(e.cpv.clone()).or_default().push(e);
        }
        let idx = BinHostIndex { by_cpv };
        let cpv: Cpv = "sys-apps/ripgrep-15.2.0".parse().unwrap();
        let eff_use: FxHashSet<CompactString> =
            [CompactString::const_new("pcre")].into_iter().collect();
        let iuse = vec![
            CompactString::const_new("debug"),
            CompactString::const_new("+pcre"),
        ];
        let matched = idx.find_all_matching(&cpv, &eff_use, &iuse);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].build_id, Some(2));
        assert_eq!(matched[1].build_id, Some(1));
    }
}
