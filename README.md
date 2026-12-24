# rmerge

[简体中文](README.zh-CN.md)

Portage-compatible Gentoo package manager written in Rust 2024 under the BSD 2-Clause license.

## Design Goals

- **Memory safety**: `#![forbid(unsafe_code)]` across all workspace crates.
- **Performance**: parallel `md5-cache` indexing, `rkyv` binary cache, dense `u32` candidate spaces over `astral-pubgrub`, Unix socket IPC for ebuild helpers, parallel ELF/MD5 post-processing.
- **Portage interoperability**: reads and writes native `/etc/portage`, `/var/db/pkg` (VDB), `/var/lib/portage/world`, `CONFIG_PROTECT` (`._cfgNNNN_`), `NEEDED.ELF.2`/`PROVIDES`/`REQUIRES`, and GLEP 78 GPKG / legacy XPAK binary packages. Switch freely between `rmerge` and `emerge`.
- **Clean-room BSD-2-Clause**: implemented from PMS (EAPI 0–9) and Gentoo GLEP specifications; invokes host `/bin/bash` strictly across OS process boundaries.
- **Bilingual CLI**: Simplified Chinese (`zh-CN`) and English (`en-US`), auto-detected from locale or `--lang`.

## Workspace Layout

| Crate | Responsibility |
| :--- | :--- |
| `rmerge-pms` | Zero-I/O PMS EAPI 0–9 models & parsers (`Version`, `Cpv`, `Atom`, `Slot`, `DepNode`, `Md5Cache`, `Manifest`) |
| `rmerge-config` | `/etc/portage/*`, profile inheritance, `make.conf` (`EMERGE_DEFAULT_OPTS`, `INSTALL_MASK`, `ACCEPT_LICENSE`, `GENTOO_MIRRORS`), `USE_EXPAND:`, effective USE/mask/keyword resolution |
| `rmerge-repo` | Parallel repo index + `rkyv` cache, VDB reader, GPKG/XPAK binpkg, single-pass digests, `flock` locks |
| `rmerge-solver` | `astral-pubgrub` dependency solver, multi-slot coexistence, `REQUIRED_USE`, actionable conflict diagnostics, `--depclean` |
| `rmerge-ebuild` | Clean-room PMS shell shim, `/bin/bash` phase runner, Unix socket IPC, Landlock + namespace sandbox |
| `rmerge-merge` | Atomic `${D}` -> `${ROOT}` merge/unmerge, `collision-protect`, `CONFIG_PROTECT`, `goblin` ELF scan, VDB commit |
| `rmerge-fetch` | Parallel multi-mirror distfile fetcher (`GENTOO_MIRRORS` GLEP 75 + `thirdpartymirrors`, live URL/progress), Manifest verification, `git`/`rsync` repo sync |
| `rmerge` | Facade CLI (`emerge`-compatible flags + subcommands), i18n, terminal UI, build execution engine |

## Build & Verify

```sh
cargo build --release --bin rmerge
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## Usage

```sh
# System and Portage configuration summary
rmerge --info

# Search packages (name / name + description)
rmerge -s ripgrep
rmerge -S "text search"

# Pretend world upgrade with USE diffs
rmerge -pvuDN @world

# Download distfiles / binpkgs only (with GLEP 75 mirrors and Manifest verification)
rmerge -fv sys-apps/ripgrep

# Install from binary packages only (`-G` remote binhosts, `-K` local PKGDIR) or sync binhost indexes
rmerge -Gv sys-apps/ripgrep
rmerge --sync-binhosts

# Install with confirmation, parallel builds, multi-threaded downloads, and GPKG output
rmerge -avb -j4 -l8 --fetch-jobs 4 --download-threads 4 sys-apps/ripgrep

# Preview / remove unreachable packages
rmerge -pc
rmerge -ac

# Unmerge a package
rmerge -C app-misc/example

# Synchronize repositories in parallel and rebuild binary cache
rmerge --sync --fetch-jobs 4 --sync-timeout 300
rmerge cache

# Override UI language or target root
rmerge --lang zh -pv sys-apps/ripgrep
rmerge --lang en --root /mnt/gentoo --config-root /mnt/gentoo -pv @world
```

## Documentation

- [Architecture & Compatibility](docs/ARCHITECTURE.md)

## License

BSD 2-Clause License. See `LICENSE`.
