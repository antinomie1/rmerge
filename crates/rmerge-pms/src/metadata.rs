use compact_str::CompactString;
use rkyv::{Archive, Deserialize, Serialize};

use crate::{Eapi, PmsError, Slot};

/// Parsed fields of a Portage `metadata/md5-cache/<cat>/<pf>` file.
#[derive(Debug, Clone, Default, Archive, Serialize, Deserialize)]
pub struct Md5Cache {
    pub eapi: Eapi,
    pub slot: Slot,
    pub description: String,
    pub homepage: String,
    pub license: String,
    pub keywords: Vec<CompactString>,
    pub iuse: Vec<CompactString>,
    pub depend: String,
    pub rdepend: String,
    pub bdepend: String,
    pub idepend: String,
    pub pdepend: String,
    pub required_use: String,
    pub src_uri: String,
    pub restrict: String,
    pub properties: String,
    pub defined_phases: Vec<CompactString>,
    pub inherit: Vec<CompactString>,
    pub md5: CompactString,
}

impl Md5Cache {
    /// Zero-copy line-by-line parser using `memchr` for maximum throughput.
    pub fn parse(bytes: &[u8]) -> Result<Self, PmsError> {
        let mut meta = Self::default();
        let mut start = 0;

        while start < bytes.len() {
            let end = memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |i| start + i);
            let line = &bytes[start..end];
            start = end + 1;

            let Some(eq) = memchr::memchr(b'=', line) else {
                continue;
            };
            let key = &line[..eq];
            let val_bytes = line[eq + 1..]
                .strip_suffix(b"\r")
                .unwrap_or(&line[eq + 1..]);
            let Ok(val) = std::str::from_utf8(val_bytes) else {
                continue;
            };

            match key {
                b"EAPI" => meta.eapi = val.parse()?,
                b"SLOT" => meta.slot = val.parse().unwrap_or_default(),
                b"DESCRIPTION" => val.clone_into(&mut meta.description),
                b"HOMEPAGE" => val.clone_into(&mut meta.homepage),
                b"LICENSE" => val.clone_into(&mut meta.license),
                b"KEYWORDS" => {
                    meta.keywords = val.split_whitespace().map(CompactString::new).collect();
                }
                b"IUSE" => {
                    meta.iuse = val.split_whitespace().map(CompactString::new).collect();
                }
                b"DEPEND" => val.clone_into(&mut meta.depend),
                b"RDEPEND" => val.clone_into(&mut meta.rdepend),
                b"BDEPEND" => val.clone_into(&mut meta.bdepend),
                b"IDEPEND" => val.clone_into(&mut meta.idepend),
                b"PDEPEND" => val.clone_into(&mut meta.pdepend),
                b"REQUIRED_USE" => val.clone_into(&mut meta.required_use),
                b"SRC_URI" => val.clone_into(&mut meta.src_uri),
                b"RESTRICT" => val.clone_into(&mut meta.restrict),
                b"PROPERTIES" => val.clone_into(&mut meta.properties),
                b"DEFINED_PHASES" => {
                    meta.defined_phases = val.split_whitespace().map(CompactString::new).collect();
                }
                b"INHERIT" => {
                    meta.inherit = val.split_whitespace().map(CompactString::new).collect();
                }
                b"_md5_" => meta.md5 = CompactString::new(val),
                _ => {}
            }
        }
        Ok(meta)
    }
}

/// GLEP 74 Manifest entry kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub enum ManifestKind {
    Dist,
    Ebuild,
    Aux,
    Misc,
    Data,
    Manifest,
    Ignore,
    Timestamp,
}

/// Cryptographic digest algorithm recorded in Manifest files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub enum HashAlgo {
    Blake2b,
    Sha512,
    Sha256,
    Md5,
}

/// Single entry in a GLEP 74 Manifest file.
#[derive(Debug, Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub kind: ManifestKind,
    pub path: String,
    pub size: u64,
    pub hashes: Vec<(HashAlgo, String)>,
}

/// Parsed Gentoo Manifest file (handles optional `OpenPGP` clearsign wrapper).
#[derive(Debug, Clone, Default, Archive, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: Vec<ManifestEntry>,
    pub signed: bool,
}

impl Manifest {
    pub fn parse(input: &str) -> Result<Self, PmsError> {
        let mut entries = Vec::new();
        let mut signed = false;
        let mut in_pgp_sig = false;

        for line in input.lines() {
            let line = line.trim();
            if line.starts_with("-----BEGIN PGP SIGNED MESSAGE-----") {
                signed = true;
                continue;
            }
            if line.starts_with("-----BEGIN PGP SIGNATURE-----") {
                in_pgp_sig = true;
                continue;
            }
            if line.starts_with("-----END PGP SIGNATURE-----") {
                in_pgp_sig = false;
                continue;
            }
            if in_pgp_sig || line.is_empty() || line.starts_with("Hash:") || line.starts_with('#') {
                continue;
            }

            let mut parts = line.split_whitespace();
            let Some(tag) = parts.next() else {
                continue;
            };
            let kind = match tag {
                "DIST" => ManifestKind::Dist,
                "EBUILD" => ManifestKind::Ebuild,
                "AUX" => ManifestKind::Aux,
                "MISC" => ManifestKind::Misc,
                "DATA" => ManifestKind::Data,
                "MANIFEST" => ManifestKind::Manifest,
                "IGNORE" => ManifestKind::Ignore,
                "TIMESTAMP" => ManifestKind::Timestamp,
                _ => continue,
            };
            if matches!(kind, ManifestKind::Ignore | ManifestKind::Timestamp) {
                continue;
            }
            let Some(path) = parts.next() else {
                return Err(PmsError::InvalidManifest(line.to_owned()));
            };
            let size = parts
                .next()
                .ok_or_else(|| PmsError::InvalidManifest(line.to_owned()))?
                .parse::<u64>()
                .map_err(|_| PmsError::InvalidManifest(line.to_owned()))?;

            let mut hashes = Vec::new();
            while let (Some(algo), Some(hex)) = (parts.next(), parts.next()) {
                let parsed_algo = match algo {
                    "BLAKE2B" => Some(HashAlgo::Blake2b),
                    "SHA512" => Some(HashAlgo::Sha512),
                    "SHA256" => Some(HashAlgo::Sha256),
                    "MD5" => Some(HashAlgo::Md5),
                    _ => None,
                };
                if let Some(a) = parsed_algo {
                    hashes.push((a, hex.to_owned()));
                }
            }
            entries.push(ManifestEntry {
                kind,
                path: path.to_owned(),
                size,
                hashes,
            });
        }
        Ok(Self { entries, signed })
    }

    pub fn find_dist(&self, filename: &str) -> Option<&ManifestEntry> {
        self.entries
            .iter()
            .find(|e| e.kind == ManifestKind::Dist && e.path == filename)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_md5_cache_and_manifest() {
        let raw = b"EAPI=8\nSLOT=0/2\nKEYWORDS=amd64 ~arm64\nIUSE=+ssl doc\n_md5_=abc123\n";
        let m = Md5Cache::parse(raw).unwrap();
        assert_eq!(m.eapi, Eapi::Eapi8);
        assert_eq!(m.slot.to_string(), "0/2");
        assert_eq!(m.keywords.len(), 2);
        assert_eq!(m.md5, "abc123");

        let man =
            Manifest::parse("DIST foo-1.0.tar.xz 1024 BLAKE2B deadbeef SHA512 cafebabe\n").unwrap();
        assert_eq!(man.entries.len(), 1);
        assert_eq!(man.find_dist("foo-1.0.tar.xz").unwrap().size, 1024);
    }
}
