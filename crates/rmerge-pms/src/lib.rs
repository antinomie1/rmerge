#![doc = "Clean-room Gentoo PMS (EAPI 0-9) data models and zero-copy parsers."]

pub mod atom;
pub mod dep;
pub mod eapi;
pub mod metadata;
pub mod version;

pub use atom::{Atom, Blocker, Cpv, Slot, SlotDep, UseDep, UseDepDefault, UseDepOp, VersionOp};
pub use dep::{
    DepExpr, DepNode, ReqUseExpr, ReqUseFlag, SrcUriEntry, SrcUriExpr, parse_dep_expr,
    parse_req_use, parse_src_uri, parse_token_expr,
};
pub use eapi::Eapi;
pub use metadata::{HashAlgo, Manifest, ManifestEntry, ManifestKind, Md5Cache};
pub use version::{Suffix, SuffixKind, Version};

use thiserror::Error;

/// Unified error type for PMS parsing and validation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PmsError {
    #[error("invalid EAPI: {0}")]
    InvalidEapi(String),
    #[error("invalid version: {0}")]
    InvalidVersion(String),
    #[error("invalid package atom: {0}")]
    InvalidAtom(String),
    #[error("invalid CPV: {0}")]
    InvalidCpv(String),
    #[error("invalid slot: {0}")]
    InvalidSlot(String),
    #[error("invalid dependency expression: {0}")]
    InvalidDepExpr(String),
    #[error("invalid Manifest line: {0}")]
    InvalidManifest(String),
}
