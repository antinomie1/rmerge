# Architecture & Portage Compatibility

## Dependency DAG

```mermaid
graph TD
    rmerge --> rmerge-solver
    rmerge --> rmerge-ebuild
    rmerge --> rmerge-merge
    rmerge --> rmerge-fetch
    rmerge-solver --> rmerge-repo
    rmerge-ebuild --> rmerge-repo
    rmerge-merge --> rmerge-repo
    rmerge-fetch --> rmerge-repo
    rmerge-repo --> rmerge-config
    rmerge-config --> rmerge-pms
```

Each domain has a single authoritative crate:
- PMS syntax & version ordering: `rmerge-pms`
- Configuration & profile stacking: `rmerge-config`
- On-disk repositories, VDB, binpkg, digests, locks: `rmerge-repo`
- Dependency resolution & depclean: `rmerge-solver`
- Ebuild phase execution, IPC, sandbox: `rmerge-ebuild`
- Filesystem merge/unmerge & VDB commit: `rmerge-merge`
- Network download & sync: `rmerge-fetch`
- CLI, i18n, UI, orchestration: `rmerge`

## Solver Design (`rmerge-solver`)

- Built on `astral-pubgrub` (`0.7`).
- Package identity is partitioned by `(category/package, slot)` (`SolverPkg::Slot`), allowing concurrent Gentoo slots (e.g. `dev-lang/python:3.12` and `:3.13`) in a single resolution.
- Candidate versions inside each slot pool are sorted ascending by PMS Algorithm 3.1–3.7 and indexed by dense `u32`. PubGrub operates on `Ranges<u32>` so range intersections and complements execute as integer interval ops.
- `REQUIRED_USE` is validated per selected candidate before expanding dependencies.
- `|| ( ... )` groups prefer installed branches first, then left-to-right satisfiable branches.
- Blockers (`!`, `!!`) never pull unrequested packages into the dependency graph; active blockers matching planned actions are surfaced in the merge plan.
- Reverse-dependency conflict skipping: during `--update` / `--newuse` / `--changed-use`, fixed-point checks against installed VDB `RDEPEND` trees skip conflicting upgrades/rebuilds (preserving working VDB packages) and report the blocking dependent atom.
- Actionable conflict diagnostics: on unsatisfiable resolution, performs a relaxed traversal of the target dependency graph to surface copy-pasteable `/etc/portage/package.use` flag adjustments, `REQUIRED_USE` violations, and masked/unkeyworded candidates instead of raw internal solver indices.
- Binhost integration (`-k`/`-K`/`-g`/`-G`, `--binpkg-respect-use=y|n`, `--sync-binhosts`, `FEATURES="getbinpkg binpkg-request-signature getbinpkg-force-signature"`): loads `/usr/share/portage/config/binrepos.conf`, `/etc/portage/binrepos.conf` (multi-URI `sync-uri`, `location`, `priority`, `verify-signature`), and legacy `PORTAGE_BINHOST`; prioritizes third-party mirrors over official hosts; syncs remote `Packages` indexes with HTTP `If-Modified-Since`; matches by `CPV`/`SLOT`/effective `USE` and newest `BUILD_ID`; verifies `SIZE`/`BLAKE2B`/`SHA512`/`MD5` and GLEP 78 `OpenPGP` signatures; maintains local `${PKGDIR}/Packages` on `-b`/`buildpkg`.
- Post-solve Kahn topological sorting orders `BDEPEND`/`DEPEND`/`IDEPEND`/`RDEPEND` while deferring `PDEPEND` to break cycles deterministically.

## Indexing & Caching (`rmerge-repo`)

- Parallel scan of `metadata/md5-cache/<category>/<pf>` via `rayon` with `memchr` byte-slice parsing; overlays lacking `md5-cache` reuse valid `/var/cache/edb/dep` entries first and fall back to parallel clean-room `/bin/bash` metadata evaluation (with `inherit` eclass expansion).
- Serialized with `rkyv` to `/var/cache/rmerge/index.rkyv` (falling back to `$XDG_CACHE_HOME/rmerge/index.rkyv` for unprivileged users), validated against repository timestamps or git `HEAD`.
- `/var/db/pkg` (VDB) is loaded in parallel via `rayon`.

## Ebuild Runtime & Sandbox (`rmerge-ebuild`)

- Clean-room BSD-2-Clause shell helper library (`pms_shim.sh`) implements PMS EAPI 0–9 functions (`use*`, `ver_*`, `do*`, `new*`, `eapply*`, `econf`, `emake`, `unpack`, `inherit`, `EXPORT_FUNCTIONS`, `edo`, `pipestatus`).
- `has_version`, `best_version`, and `ver_test` invoke `rmerge __helper` over a per-build Unix domain socket (`${T}/rmerge.ipc`) served from in-memory VDB, eliminating Python startup overhead.
- Sandboxed phases re-exec `rmerge __sandbox-exec` (100% safe Rust): applies Linux Landlock LSM (read-only `/`, read-write only on build directories and standard device nodes) plus optional `unshare -r -n` network isolation before `CommandExt::exec("/bin/bash")`.

## Concurrency, Downloads & Subprocess Reliability

- **Multi-threaded downloading (`rmerge-fetch`)**:
  - Expands `GENTOO_MIRRORS` with third-party/regional mirrors prioritized ahead of official Gentoo hosts (`distfiles.gentoo.org`, `*.gentoo.org`, `distfiles.gentoozh.org`) using GLEP 75 BLAKE2B-hashed subdirectories (`<mirror>/distfiles/<2-hex>/<file>`) with flat fallback and `profiles/thirdpartymirrors` (`mirror://`) expansion before trying upstream `SRC_URI` endpoints (honoring `RESTRICT="mirror"` / `primaryuri`).
  - Displays live download URLs and per-file byte/speed/ETA progress bars (`indicatif::MultiProgress`), with non-TTY status fallback.
  - Concurrent multi-file pool (`--fetch-jobs`) across distfiles with mirror fallback and streaming Manifest verification; supports `-f`/`--fetchonly`.
  - Files >= 2 MiB on HTTP Range-capable mirrors automatically split across `--download-threads` parallel Range workers writing directly to offsets via safe `FileExt::write_all_at` (zero lock contention, zero merge copy); falls back seamlessly to resumable single-stream download otherwise.
- **Parallel DAG build scheduler (`rmerge`)**:
  - Prefetches all plan distfiles concurrently before building.
  - Dispatches ready packages whose `build_deps` are satisfied across up to `-j`/`--jobs` scoped worker threads with `/proc/loadavg` throttling (`-l`/`--load-average`).
  - Serializes `${D}` -> `${ROOT}` merge and VDB commit behind a single atomic gate so builds run in parallel with zero VDB races.
- **Non-hanging subprocess execution**:
  - Repository sync (`--sync`) runs `git` (`-c gc.auto=0 -c maintenance.auto=false`, `GIT_TERMINAL_PROMPT=0`, `http.lowSpeedLimit/Time`) and `rsync` (`--timeout=60`) concurrently with `stdin(Stdio::null())`, anonymous temporary files for output capture (immune to detached grandchild FD inheritance), and hard wall-clock timeouts (`--sync-timeout`).
  - Overlay metadata Bash evaluation and ebuild IPC sockets enforce strict timeouts so processes always exit cleanly.

## Portage On-Disk Compatibility

| Portage Path / Format | Support |
| :--- | :--- |
| `/etc/portage/make.conf` | Shell variable expansion, multiline quotes, `source`, incremental stacking over `make.defaults`; `EMERGE_DEFAULT_OPTS`, `INSTALL_MASK` (+ `FEATURES="nodoc noman noinfo"`), `ACCEPT_LICENSE` + `profiles/license_groups`, `GENTOO_MIRRORS`, `USE`/`USE_EXPAND`, `FEATURES` |
| `/etc/portage/make.profile`, `/etc/portage/profile` | Recursive `parent` (`repo:path` and relative), EAPI 9 inheritance, `packages`, `use.{mask,force}`, `package.{mask,use,use.mask,use.force}` |
| `/etc/portage/repos.conf`, `binrepos.conf` | Single file or directory, priority ordering |
| `/etc/portage/package.{use,accept_keywords,mask,unmask,license,env}` | Single file or directory, glob atoms (`*/*::repo`, `dev-qt/*`), `USE_EXPAND:` prefix syntax |
| `/var/db/pkg/<cat>/<pf>/` | Atomic `-MERGING-<pf>` staging; reads/writes `EAPI`, `PF`, `CATEGORY`, `SLOT`, `repository`, `USE`, `IUSE`, `KEYWORDS`, `LICENSE`, `*DEPEND`, `COUNTER`, `SIZE`, `BUILD_TIME`, `CONTENTS`, `NEEDED`, `NEEDED.ELF.2`, `PROVIDES`, `REQUIRES`, `environment.bz2`, `<pf>.ebuild` |
| `/var/lib/portage/world` | Atomic sorted read/write |
| `CONFIG_PROTECT` / `CONFIG_PROTECT_MASK` | Standard `._cfgNNNN_<name>` generation compatible with `dispatch-conf` and `etc-update` |
| Binary packages | GLEP 78 GPKG (`.gpkg.tar` read/write, zstd/xz/gz/bz2), legacy XPAK (`.tbz2` read), `Packages` index parser |
| Advisory locks | `rustix::fs::flock` on VDB and `${DISTDIR}/.locks` |
