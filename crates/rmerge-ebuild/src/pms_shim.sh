#!/usr/bin/env bash
# Clean-room BSD-2-Clause PMS EAPI 0-9 shell helper library for rmerge.
# Implemented strictly from the Package Manager Specification (PMS).

set -o pipefail

# --- Output & Fatal Error Helpers ---
einfo() { printf ' * %s\n' "$*"; }
einfon() { printf ' * %s' "$*"; }
elog() { printf ' * %s\n' "$*"; }
ewarn() { printf ' * WARN: %s\n' "$*" >&2; }
eqawarn() { printf ' * QA: %s\n' "$*" >&2; }
eerror() { printf ' * ERROR: %s\n' "$*" >&2; }
ebegin() { printf ' * %s ...\n' "$*"; }
debug-print() { :; }
debug-print-function() { :; }
debug-print-section() { :; }
eend() {
    local ret="${1:-0}"
    shift 2>/dev/null || true
    if [[ "$ret" -ne 0 && $# -gt 0 ]]; then
        eerror "$*"
    fi
    return "$ret"
}

RMERGE_NONFATAL=0
nonfatal() {
    local RMERGE_NONFATAL=1
    "$@"
}

die() {
    local msg="${*:-command failed}"
    if [[ "${RMERGE_NONFATAL}" == "1" ]]; then
        ewarn "nonfatal: ${msg}"
        return 1
    fi
    eerror "DIE: ${msg}"
    exit 1
}

assert() {
    local p=("${PIPESTATUS[@]}")
    local x
    for x in "${p[@]}"; do
        if [[ "$x" -ne 0 ]]; then
            die "${*:-pipeline failed (status: ${p[*]})}"
        fi
    done
    return 0
}

# EAPI 9: pipestatus [-v]
pipestatus() {
    local statuses=("${PIPESTATUS[@]}")
    local verbose=0
    if [[ "${1:-}" == "-v" ]]; then
        verbose=1
    fi
    local rc=0 s
    for s in "${statuses[@]}"; do
        if [[ "$s" -ne 0 ]]; then
            rc="$s"
        fi
    done
    if [[ "$verbose" -eq 1 ]]; then
        printf '%s\n' "${statuses[*]}"
    fi
    return "$rc"
}

# EAPI 9: edo
edo() {
    printf ' >>> %s\n' "$*"
    "$@" || die "edo failed: $*"
}

# --- USE & Set Helpers (pure bash builtins, zero fork) ---
has() {
    local needle="$1"
    shift
    local item
    for item in "$@"; do
        [[ "$item" == "$needle" ]] && return 0
    done
    return 1
}

in_iuse() {
    local flag="$1" item
    for item in ${IUSE:-}; do
        item="${item#+}"
        item="${item#-}"
        [[ "$item" == "$flag" ]] && return 0
    done
    return 1
}

use() {
    local flag="$1" neg=0
    if [[ "$flag" == !* ]]; then
        neg=1
        flag="${flag#!}"
    fi
    if has "$flag" ${USE:-}; then
        [[ "$neg" -eq 0 ]]
    else
        [[ "$neg" -eq 1 ]]
    fi
}

use_if_iuse() {
    in_iuse "$1" && use "$1"
}

usev() {
    local flag="$1"
    local out="${2:-${flag#!}}"
    if use "$flag"; then
        printf '%s\n' "$out"
        return 0
    fi
    return 1
}

usex() {
    local flag="$1"
    local t1="${2:-yes}" f1="${3:-no}" t2="${4:-}" f2="${5:-}"
    if use "$flag"; then
        printf '%s%s\n' "$t1" "$t2"
    else
        printf '%s%s\n' "$f1" "$f2"
    fi
}

use_enable() {
    local flag="$1" opt="${2:-${1#!}}"
    if use "$flag"; then
        printf -- '--enable-%s%s\n' "$opt" "${3:+=$3}"
    else
        printf -- '--disable-%s%s\n' "$opt" "${4:+=$4}"
    fi
}

use_with() {
    local flag="$1" opt="${2:-${1#!}}"
    if use "$flag"; then
        printf -- '--with-%s%s\n' "$opt" "${3:+=$3}"
    else
        printf -- '--without-%s%s\n' "$opt" "${4:+=$4}"
    fi
}

# --- Version Helpers (PMS Section 12.3.14) ---
ver_cut() {
    local range="$1" ver="${2:-${PV}}"
    local -a comp=()
    local rest="$ver"
    while [[ -n "$rest" ]]; do
        if [[ "$rest" =~ ^([0-9]+|[A-Za-z]+|[^0-9A-Za-z]+)(.*)$ ]]; then
            comp+=("${BASH_REMATCH[1]}")
            rest="${BASH_REMATCH[2]}"
        else
            break
        fi
    done
    # Index 1-based over alphanumeric components (odd indices in alternating sep/comp)
    local -a parts=()
    local c
    for c in "${comp[@]}"; do
        if [[ "$c" =~ ^[0-9A-Za-z]+$ ]]; then
            parts+=("$c")
        fi
    done
    local start end
    if [[ "$range" == *-* ]]; then
        start="${range%-*}"
        end="${range#*-}"
        [[ -z "$start" ]] && start=1
        [[ -z "$end" ]] && end="${#parts[@]}"
    else
        start="$range"
        end="$range"
    fi
    local out="" i
    for (( i = start; i <= end && i <= ${#parts[@]}; i++ )); do
        (( i < 1 )) && continue
        [[ -n "$out" ]] && out+="."
        out+="${parts[i-1]}"
    done
    printf '%s\n' "$out"
}

ver_test() {
    local v1 op v2
    if [[ $# -eq 2 ]]; then
        v1="${PVR}" op="$1" v2="$2"
    else
        v1="$1" op="$2" v2="$3"
    fi
    "${RMERGE_BIN}" __helper ver-test "$v1" "$op" "$v2"
}

ver_replacing() {
    local op="$1" ver="$2" r
    for r in ${REPLACING_VERSIONS:-}; do
        if ver_test "$r" "$op" "$ver"; then
            return 0
        fi
    done
    return 1
}

get_libdir() {
    local abi="${ABI:-${DEFAULT_ABI:-amd64}}"
    local var="LIBDIR_${abi}"
    printf '%s\n' "${!var:-lib64}"
}

docompress() { :; }
dostrip() { :; }

# --- Fast IPC-Backed Package Queries ---
has_version() {
    local flag=""
    if [[ "${1:-}" == -* ]]; then
        flag="$1"
        shift
    fi
    "${RMERGE_BIN}" __helper has-version "$1"
}

best_version() {
    if [[ "${1:-}" == -* ]]; then
        shift
    fi
    "${RMERGE_BIN}" __helper best-version "$1"
}

# --- Install Helpers (PMS Section 12.3.9) ---
RMERGE_DESTTREE="/usr"
RMERGE_INSDESTTREE=""
RMERGE_EXEDESTTREE=""
RMERGE_DOCDESTTREE=""
RMERGE_INSOPTS=(-m0644)
RMERGE_EXEOPTS=(-m0755)
RMERGE_DIROPTS=(-m0755)

into() { RMERGE_DESTTREE="$1"; }
insinto() { RMERGE_INSDESTTREE="$1"; }
exeinto() { RMERGE_EXEDESTTREE="$1"; }
docinto() { RMERGE_DOCDESTTREE="$1"; }
insopts() { RMERGE_INSOPTS=("$@"); }
exeopts() { RMERGE_EXEOPTS=("$@"); }
diropts() { RMERGE_DIROPTS=("$@"); }

dodir() {
    local d
    for d in "$@"; do
        install -d "${RMERGE_DIROPTS[@]}" "${ED%/}/${d#/}" || die "dodir $d failed"
    done
}

keepdir() {
    local d
    for d in "$@"; do
        dodir "$d"
        : > "${ED%/}/${d#/}/.keep_${CATEGORY}_${PN}-${SLOT%%/*}" || die "keepdir $d failed"
    done
}

# Internal helper for `new*` commands: supports `-` to read from stdin (PMS EAPI 8).
_rmerge_new_install() {
    local dest_dir="$1" src="$2" newname="$3"
    shift 3
    install -d "${RMERGE_DIROPTS[@]}" "$dest_dir" || die "mkdir $dest_dir failed"
    if [[ "$src" == "-" ]]; then
        local tmp="${T}/._rmerge_stdin_${$}_${RANDOM}"
        cat > "$tmp" || die "failed reading stdin for ${newname}"
        install "$@" "$tmp" "${dest_dir}/${newname}" || { rm -f "$tmp"; die "install stdin -> ${newname} failed"; }
        rm -f "$tmp"
    else
        install "$@" "$src" "${dest_dir}/${newname}" || die "install ${src} -> ${newname} failed"
    fi
}

dobin() {
    local dest="${ED%/}/${RMERGE_DESTTREE#/}/bin"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "dobin mkdir failed"
    install "${RMERGE_EXEOPTS[@]}" "$@" "$dest/" || die "dobin failed"
}

dosbin() {
    local dest="${ED%/}/${RMERGE_DESTTREE#/}/sbin"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "dosbin mkdir failed"
    install "${RMERGE_EXEOPTS[@]}" "$@" "$dest/" || die "dosbin failed"
}

newbin() {
    _rmerge_new_install "${ED%/}/${RMERGE_DESTTREE#/}/bin" "$1" "$2" "${RMERGE_EXEOPTS[@]}"
}

newsbin() {
    _rmerge_new_install "${ED%/}/${RMERGE_DESTTREE#/}/sbin" "$1" "$2" "${RMERGE_EXEOPTS[@]}"
}

doins() {
    local recursive=0
    if [[ "${1:-}" == "-r" ]]; then
        recursive=1
        shift
    fi
    local dest="${ED%/}/${RMERGE_INSDESTTREE#/}"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doins mkdir failed"
    if [[ "$recursive" -eq 1 ]]; then
        cp -a "$@" "$dest/" || die "doins -r failed"
    else
        install "${RMERGE_INSOPTS[@]}" "$@" "$dest/" || die "doins failed"
    fi
}

newins() {
    _rmerge_new_install "${ED%/}/${RMERGE_INSDESTTREE#/}" "$1" "$2" "${RMERGE_INSOPTS[@]}"
}

doexe() {
    local dest="${ED%/}/${RMERGE_EXEDESTTREE#/}"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doexe mkdir failed"
    install "${RMERGE_EXEOPTS[@]}" "$@" "$dest/" || die "doexe failed"
}

newexe() {
    _rmerge_new_install "${ED%/}/${RMERGE_EXEDESTTREE#/}" "$1" "$2" "${RMERGE_EXEOPTS[@]}"
}

dolib.so() {
    local dest="${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "dolib.so mkdir failed"
    install -m0755 "$@" "$dest/" || die "dolib.so failed"
}

newlib.so() {
    _rmerge_new_install "${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)" "$1" "$2" -m0755
}

dolib.a() {
    local dest="${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "dolib.a mkdir failed"
    install -m0644 "$@" "$dest/" || die "dolib.a failed"
}

newlib.a() {
    _rmerge_new_install "${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)" "$1" "$2" -m0644
}

doheader() {
    local recursive=0
    if [[ "${1:-}" == "-r" ]]; then
        recursive=1
        shift
    fi
    local dest="${ED%/}/usr/include"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doheader mkdir failed"
    if [[ "$recursive" -eq 1 ]]; then
        cp -a "$@" "$dest/" || die "doheader -r failed"
    else
        install -m0644 "$@" "$dest/" || die "doheader failed"
    fi
}

dodoc() {
    local recursive=0
    if [[ "${1:-}" == "-r" ]]; then
        recursive=1
        shift
    fi
    local dest="${ED%/}/usr/share/doc/${PF}/${RMERGE_DOCDESTTREE#/}"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "dodoc mkdir failed"
    if [[ "$recursive" -eq 1 ]]; then
        cp -a "$@" "$dest/" || die "dodoc -r failed"
    else
        install -m0644 "$@" "$dest/" || die "dodoc failed"
    fi
}

newdoc() {
    _rmerge_new_install "${ED%/}/usr/share/doc/${PF}/${RMERGE_DOCDESTTREE#/}" "$1" "$2" -m0644
}

doenvd() {
    local dest="${ED%/}/etc/env.d"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doenvd mkdir failed"
    install -m0644 "$@" "$dest/" || die "doenvd failed"
}

newenvd() {
    _rmerge_new_install "${ED%/}/etc/env.d" "$1" "$2" -m0644
}

doconfd() {
    local dest="${ED%/}/etc/conf.d"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doconfd mkdir failed"
    install -m0644 "$@" "$dest/" || die "doconfd failed"
}

newconfd() {
    _rmerge_new_install "${ED%/}/etc/conf.d" "$1" "$2" -m0644
}

doinitd() {
    local dest="${ED%/}/etc/init.d"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doinitd mkdir failed"
    install -m0755 "$@" "$dest/" || die "doinitd failed"
}

newinitd() {
    _rmerge_new_install "${ED%/}/etc/init.d" "$1" "$2" -m0755
}

doman() {
    local lang="" f base sec dest
    while [[ "${1:-}" == -i18n=* ]]; do
        lang="${1#-i18n=}"
        shift
    done
    for f in "$@"; do
        base="$(basename "$f")"
        sec="${base##*.}"
        dest="${ED%/}/usr/share/man${lang:+/$lang}/man${sec}"
        install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doman mkdir failed"
        install -m0644 "$f" "$dest/" || die "doman failed"
    done
}

newman() {
    local src="$1" newname="$2"
    local sec="${newname##*.}"
    _rmerge_new_install "${ED%/}/usr/share/man/man${sec}" "$src" "$newname" -m0644
}

doinfo() {
    local dest="${ED%/}/usr/share/info"
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die "doinfo mkdir failed"
    install -m0644 "$@" "$dest/" || die "doinfo failed"
}

einstalldocs() {
    local d
    if [[ -n "${DOCS:-}" ]]; then
        for d in "${DOCS[@]}"; do
            [[ -e "$d" ]] && dodoc -r "$d"
        done
    else
        for d in README* ChangeLog AUTHORS NEWS TODO CHANGES THANKS BUGS FAQ CREDITS CHANGELOG; do
            if [[ -f "$d" && -s "$d" ]]; then
                dodoc "$d"
            fi
        done
    fi
    return 0
}

dosym() {
    local rel=0
    if [[ "${1:-}" == "-r" ]]; then
        rel=1
        shift
    fi
    local target="$1" link="${ED%/}/${2#/}"
    install -d "$(dirname "$link")" || die "dosym mkdir failed"
    if [[ "$rel" -eq 1 ]]; then
        ln -snfr "${ED%/}/${target#/}" "$link" || die "dosym -r failed"
    else
        ln -snf "$target" "$link" || die "dosym failed"
    fi
}

fperms() {
    local mode="$1"; shift
    local p
    for p in "$@"; do
        chmod "$mode" "${ED%/}/${p#/}" || die "fperms failed"
    done
}

fowners() {
    local owner="$1"; shift
    local p
    for p in "$@"; do
        chown "$owner" "${ED%/}/${p#/}" || die "fowners failed"
    done
}

# --- Unpack, Patch, Configure & Build Helpers ---
unpack() {
    local f src lower
    for f in "$@"; do
        if [[ "$f" == /* || "$f" == ./* ]]; then
            src="$f"
        else
            src="${DISTDIR}/${f}"
        fi
        [[ -f "$src" ]] || die "unpack: missing archive ${src}"
        lower="${src,,}"
        case "$lower" in
            *.tar.gz|*.tgz|*.tar.z) tar -xzf "$src" || die "unpack $src failed" ;;
            *.tar.bz2|*.tbz2|*.tbz) tar -xjf "$src" || die "unpack $src failed" ;;
            *.tar.xz|*.txz) tar -xJf "$src" || die "unpack $src failed" ;;
            *.tar.zst) tar --zstd -xf "$src" || die "unpack $src failed" ;;
            *.tar.lzma) tar --lzma -xf "$src" || die "unpack $src failed" ;;
            *.tar.lz) tar --lzip -xf "$src" || die "unpack $src failed" ;;
            *.tar) tar -xf "$src" || die "unpack $src failed" ;;
            *.zip|*.jar) unzip -qo "$src" || die "unpack $src failed" ;;
            *.7z) 7z x -y "$src" >/dev/null || die "unpack $src failed" ;;
            *.deb|*.a) ar x "$src" || die "unpack $src failed" ;;
            *.gz) gzip -dc "$src" > "$(basename "${src%.*}")" || die "unpack $src failed" ;;
            *.bz2) bzip2 -dc "$src" > "$(basename "${src%.*}")" || die "unpack $src failed" ;;
            *.xz) xz -dc "$src" > "$(basename "${src%.*}")" || die "unpack $src failed" ;;
            *.zst) zstd -dc "$src" > "$(basename "${src%.*}")" || die "unpack $src failed" ;;
            *)
                # PMS Section 12.3.13: unrecognized formats MUST warn and be ignored (non-fatal).
                ewarn "unpack: ${src}: file format not recognized. Ignoring."
                ;;
        esac
    done
    return 0
}

eapply() {
    local p
    for p in "$@"; do
        if [[ -d "$p" ]]; then
            local f
            for f in "$p"/*.patch "$p"/*.diff; do
                [[ -f "$f" ]] || continue
                einfo "Applying $(basename "$f")"
                patch -p1 -f -s < "$f" || die "eapply $f failed"
            done
        elif [[ -f "$p" ]]; then
            einfo "Applying $(basename "$p")"
            patch -p1 -f -s < "$p" || die "eapply $p failed"
        fi
    done
}

RMERGE_USER_PATCHES_APPLIED=0
eapply_user() {
    [[ "${RMERGE_USER_PATCHES_APPLIED}" -eq 1 ]] && return 0
    RMERGE_USER_PATCHES_APPLIED=1
    local base="${RMERGE_USER_PATCHES_DIR:-}"
    [[ -n "$base" ]] || return 0
    local cand
    for cand in "${base}/${PN}" "${base}/${P}" "${base}/${PF}"; do
        if [[ -d "$cand" ]]; then
            eapply "$cand"
        fi
    done
}

econf() {
    local cfg="${ECONF_SOURCE:-.}/configure"
    [[ -x "$cfg" ]] || die "econf: ${cfg} not executable"
    local -a extra=()
    local help_out
    help_out="$("$cfg" --help 2>&1 || true)"
    [[ "$help_out" == *"--libdir="* ]] && extra+=(--libdir="/usr/$(get_libdir)")
    [[ "$help_out" == *"--datarootdir="* ]] && extra+=(--datarootdir=/usr/share)
    [[ "$help_out" == *"--docdir="* ]] && extra+=(--docdir="/usr/share/doc/${PF}")
    [[ "$help_out" == *"--htmldir="* ]] && extra+=(--htmldir="/usr/share/doc/${PF}/html")
    "$cfg" \
        --prefix=/usr \
        --build="${CBUILD:-${CHOST:-x86_64-pc-linux-gnu}}" \
        --host="${CHOST:-x86_64-pc-linux-gnu}" \
        --mandir=/usr/share/man \
        --infodir=/usr/share/info \
        --datadir=/usr/share \
        --sysconfdir=/etc \
        --localstatedir=/var/lib \
        "${extra[@]}" \
        "$@" || die "econf failed"
}

emake() {
    ${MAKE:-make} ${MAKEOPTS:-} "$@" || die "emake failed"
}

# --- Eclass Inheritance & Exported Phase Dispatch ---
INHERITED=""
inherit() {
    local ec dir found
    local IFS=':'
    local -a search_dirs=(${RMERGE_ECLASS_DIRS:-})
    unset IFS
    for ec in "$@"; do
        if has "$ec" ${INHERITED}; then
            continue
        fi
        found=""
        for dir in "${search_dirs[@]}"; do
            if [[ -f "${dir}/${ec}.eclass" ]]; then
                found="${dir}/${ec}.eclass"
                break
            fi
        done
        [[ -n "$found" ]] || die "inherit: eclass '${ec}' not found"
        local ECLASS="$ec"
        INHERITED="${INHERITED:+$INHERITED }${ec}"
        source "$found" || die "inherit: failed sourcing ${found}"
    done
}

EXPORT_FUNCTIONS() {
    local fn
    for fn in "$@"; do
        eval "${fn}() { ${ECLASS}_${fn} \"\$@\"; }"
    done
}

# --- Default PMS Phase Functions ---
default_src_unpack() {
    if [[ -n "${A:-}" ]]; then
        unpack ${A}
    fi
    return 0
}
default_src_prepare() {
    if [[ -n "${PATCHES:-}" ]]; then
        eapply "${PATCHES[@]}"
    fi
    eapply_user
    return 0
}
default_src_configure() {
    if [[ -x "${ECONF_SOURCE:-.}/configure" ]]; then
        econf
    fi
    return 0
}
default_src_compile() {
    if [[ -f Makefile || -f GNUmakefile || -f makefile ]]; then
        emake
    fi
    return 0
}
default_src_test() {
    if [[ -f Makefile || -f GNUmakefile || -f makefile ]]; then
        emake check 2>/dev/null || emake test 2>/dev/null || true
    fi
    return 0
}
default_src_install() {
    if [[ -f Makefile || -f GNUmakefile || -f makefile ]]; then
        emake DESTDIR="${D}" install
    fi
    einstalldocs
    return 0
}

default() {
    local fn="default_${EBUILD_PHASE_FUNC}"
    if declare -F "$fn" >/dev/null 2>&1; then
        "$fn" "$@"
    fi
}

# --- Phase Entrypoint ---
rmerge_run_phase() {
    local __rmerge_ebuild_file="$1"
    local __rmerge_phase_func="$2"
    local __rmerge_env_file="${RMERGE_ENV_FILE:-}"
    local __rmerge_saved_phase="${EBUILD_PHASE:-}"
    local __rmerge_saved_phase_func="${EBUILD_PHASE_FUNC:-}"

    # Restore previous phase environment if present (preserving current phase identity)
    if [[ -n "${__rmerge_env_file}" && -f "${__rmerge_env_file}" && "${__rmerge_phase_func}" != "pkg_setup" ]]; then
        source "${__rmerge_env_file}" 2>/dev/null || true
    fi
    EBUILD_PHASE="${__rmerge_saved_phase}"
    EBUILD_PHASE_FUNC="${__rmerge_saved_phase_func}"

    source "${__rmerge_ebuild_file}" || die "failed sourcing ${__rmerge_ebuild_file}"

    if [[ "${__rmerge_phase_func}" == src_* && "${__rmerge_phase_func}" != "src_unpack" ]]; then
        if [[ -d "${S}" ]]; then
            cd "${S}" || die "cannot cd to ${S}"
        else
            cd "${WORKDIR}" || die "cannot cd to ${WORKDIR}"
        fi
    else
        cd "${WORKDIR}" || die "cannot cd to ${WORKDIR}"
    fi

    if declare -F "${__rmerge_phase_func}" >/dev/null 2>&1; then
        "${__rmerge_phase_func}"
    elif declare -F "default_${__rmerge_phase_func}" >/dev/null 2>&1; then
        "default_${__rmerge_phase_func}"
    fi

    # Persist environment for subsequent phases & Portage-compatible environment.bz2
    if [[ -n "${__rmerge_env_file}" ]]; then
        {
            declare -p 2>/dev/null \
                | grep -Ev '^declare -[a-zA-Z]*r ' \
                | grep -Ev '^declare -[a-zA-Z-]* (__rmerge_|BASH|EUID|FUNCNAME|GROUPS|LINENO|OLDPWD|PIPESTATUS|PPID|PWD|SHLVL|UID|EBUILD_PHASE)' \
                || true
            declare -f 2>/dev/null || true
        } > "${__rmerge_env_file}"
    fi
}
