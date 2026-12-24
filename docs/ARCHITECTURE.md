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
- Binhost integration (`--getbinpkg` / `FEATURES="getbinpkg"`): filtered `Packages` index matching over `/var/cache/edb/binhost` and `${PKGDIR}`, honoring `EMERGE_DEFAULT_OPTS` `--usepkg-exclude` / `--getbinpkg-exclude`.
- Post-solve Kahn topological sorting orders `BDEPEND`/`DEPEND`/`IDEPEND`/`RDEPEND` while deferring `PDEPEND` to break cycles deterministically.

## Indexing & Caching (`rmerge-repo`)

- Parallel scan of `metadata/md5-cache/<category>/<pf>` via `rayon` with `memchr` byte-slice parsing; overlays lacking `md5-cache` reuse valid `/var/cache/edb/dep` entries first and fall back to parallel clean-room `/bin/bash` metadata evaluation (with `inherit` eclass expansion).
- Serialized with `rkyv` to `/var/cache/rmerge/index.rkyv` (falling back to `$XDG_CACHE_HOME/rmerge/index.rkyv` for unprivileged users), validated against repository timestamps or git `HEAD`.
- `/var/db/pkg` (VDB) is loaded in parallel via `rayon`.

## Ebuild Runtime & Sandbox (`rmerge-ebuild`)

- Clean-room BSD-2-Clause shell helper library (`pms_shim.sh`) implements PMS EAPI 0–9 functions (`use*`, `ver_*`, `do*`, `new*`, `eapply*`, `econf`, `emake`, `unpack`, `inherit`, `EXPORT_FUNCTIONS`, `edo`, `pipestatus`).
- `has_version`, `best_version`, and `ver_test` invoke `rmerge __helper` over a per-build Unix domain socket (`${T}/rmerge.ipc`) served from in-memory VDB, eliminating Python startup overhead.
- Sandboxed phases re-exec `rmerge __sandbox-exec` (100% safe Rust): applies Linux Landlock LSM (read-only `/`, read-write only on build directories and standard device nodes) plus optional `unshare -r -n` network isolation before `CommandExt::exec("/bin/bash")`.

## Portage On-Disk Compatibility

| Portage Path / Format | Support |
| :--- | :--- |
| `/etc/portage/make.conf` | Shell variable expansion, multiline quotes, `source`, incremental stacking over `make.defaults` |
| `/etc/portage/make.profile`, `/etc/portage/profile` | Recursive `parent` (`repo:path` and relative), EAPI 9 inheritance, `packages`, `use.{mask,force}`, `package.{mask,use,use.mask,use.force}` |
| `/etc/portage/repos.conf`, `binrepos.conf` | Single file or directory, priority ordering |
| `/etc/portage/package.{use,accept_keywords,mask,unmask,license,env}` | Single file or directory, glob atoms (`*/*::repo`, `dev-qt/*`), `USE_EXPAND:` prefix syntax |
| `/var/db/pkg/<cat>/<pf>/` | Atomic `-MERGING-<pf>` staging; reads/writes `EAPI`, `PF`, `CATEGORY`, `SLOT`, `repository`, `USE`, `IUSE`, `KEYWORDS`, `LICENSE`, `*DEPEND`, `COUNTER`, `SIZE`, `BUILD_TIME`, `CONTENTS`, `NEEDED`, `NEEDED.ELF.2`, `PROVIDES`, `REQUIRES`, `environment.bz2`, `<pf>.ebuild` |
| `/var/lib/portage/world` | Atomic sorted read/write |
| `CONFIG_PROTECT` / `CONFIG_PROTECT_MASK` | Standard `._cfgNNNN_<name>` generation compatible with `dispatch-conf` and `etc-update` |
| Binary packages | GLEP 78 GPKG (`.gpkg.tar` read/write, zstd/xz/gz/bz2), legacy XPAK (`.tbz2` read), `Packages` index parser |
| Advisory locks | `rustix::fs::flock` on VDB and `${DISTDIR}/.locks` |
