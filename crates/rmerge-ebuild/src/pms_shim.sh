#!/usr/bin/env bash
# Clean-room BSD-2-Clause PMS EAPI 0-9 shell helper library for rmerge.
# Implemented strictly from the Package Manager Specification (PMS).

set -o pipefail

# --- Output & Fatal Error Helpers (PMS Section 12.3.1, 12.3.5) ---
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
    local is_nonfatal=0
    if [[ "${1:-}" == "-n" ]]; then
        is_nonfatal=1
        shift
    fi
    local msg="${*:-command failed}"
    if [[ "$is_nonfatal" -eq 1 && "${RMERGE_NONFATAL}" == "1" ]]; then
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

# --- Sandbox Commands (PMS Section 12.3.3) ---
addread() {
    [[ -n "${T:-}" ]] && printf 'read %s\n' "$@" >> "${T}/rmerge.sandbox_rules" 2>/dev/null || true
}
addwrite() {
    [[ -n "${T:-}" ]] && printf 'write %s\n' "$@" >> "${T}/rmerge.sandbox_rules" 2>/dev/null || true
}
adddeny() {
    [[ -n "${T:-}" ]] && printf 'deny %s\n' "$@" >> "${T}/rmerge.sandbox_rules" 2>/dev/null || true
}
addpredict() {
    [[ -n "${T:-}" ]] && printf 'predict %s\n' "$@" >> "${T}/rmerge.sandbox_rules" 2>/dev/null || true
}

# --- USE & Set Helpers (PMS Section 12.3.6, 12.3.7; pure bash builtins, zero fork) ---
has() {
    local needle="$1"
    shift
    local item
    for item in "$@"; do
        [[ "$item" == "$needle" ]] && return 0
    done
    return 1
}

hasq() { has "$@"; }

hasv() {
    if has "$@"; then
        printf '%s\n' "$1"
        return 0
    fi
    return 1
}

in_iuse() {
    local flag="$1" item
    for item in ${IUSE:-} ${RMERGE_EFFECTIVE_IUSE:-}; do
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

useq() { use "$@"; }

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
        if [[ $# -ge 3 ]]; then
            if [[ "${EAPI:-8}" -ge 4 || -n "$3" ]]; then
                printf -- '--enable-%s=%s\n' "$opt" "$3"
            else
                printf -- '--enable-%s\n' "$opt"
            fi
        else
            printf -- '--enable-%s\n' "$opt"
        fi
    else
        if [[ $# -ge 4 && -n "$4" ]]; then
            printf -- '--disable-%s=%s\n' "$opt" "$4"
        else
            printf -- '--disable-%s\n' "$opt"
        fi
    fi
}

use_with() {
    local flag="$1" opt="${2:-${1#!}}"
    if use "$flag"; then
        if [[ $# -ge 3 ]]; then
            if [[ "${EAPI:-8}" -ge 4 || -n "$3" ]]; then
                printf -- '--with-%s=%s\n' "$opt" "$3"
            else
                printf -- '--with-%s\n' "$opt"
            fi
        else
            printf -- '--with-%s\n' "$opt"
        fi
    else
        if [[ $# -ge 4 && -n "$4" ]]; then
            printf -- '--without-%s=%s\n' "$opt" "$4"
        else
            printf -- '--without-%s\n' "$opt"
        fi
    fi
}

# --- Version Helpers (PMS Section 12.3.14) ---
# Splits version string $1 into parallel arrays:
#   _vcomps[1..n] = alphanumeric components ([0-9]+ or [A-Za-z]+)
#   _vseps[0..n]  = separators before/between/after components
_rmerge_ver_split() {
    local v="$1"
    _vcomps=("")
    _vseps=("")
    if [[ "$v" =~ ^([^0-9A-Za-z]*)(.*)$ ]]; then
        _vseps[0]="${BASH_REMATCH[1]}"
        v="${BASH_REMATCH[2]}"
    fi
    while [[ -n "$v" ]]; do
        if [[ "$v" =~ ^([0-9]+|[A-Za-z]+)([^0-9A-Za-z]*)(.*)$ ]]; then
            _vcomps+=("${BASH_REMATCH[1]}")
            _vseps+=("${BASH_REMATCH[2]}")
            v="${BASH_REMATCH[3]}"
        else
            break
        fi
    done
}

_rmerge_parse_ver_range() {
    local range="$1" max="$2"
    if [[ "$range" == *-* ]]; then
        _vstart="${range%-*}"
        _vend="${range#*-}"
        [[ -z "$_vstart" ]] && _vstart=1
        [[ -z "$_vend" ]] && _vend="$max"
    else
        _vstart="$range"
        _vend="$range"
    fi
}

ver_cut() {
    local range="$1" ver="${2:-${PV}}"
    local -a _vcomps=() _vseps=()
    local _vstart=0 _vend=0
    _rmerge_ver_split "$ver"
    local n=$(( ${#_vcomps[@]} - 1 ))
    _rmerge_parse_ver_range "$range" "$n"

    local out="" i
    if (( _vstart == 0 )); then
        out+="${_vseps[0]}"
        _vstart=1
    fi
    for (( i = _vstart; i <= _vend && i <= n; i++ )); do
        (( i < 1 )) && continue
        out+="${_vcomps[i]}"
        if (( i < _vend && i < n )); then
            out+="${_vseps[i]}"
        elif (( i == n && _vend > n )); then
            out+="${_vseps[n]}"
        fi
    done
    printf '%s\n' "$out"
}

ver_rs() {
    local -a args=("$@")
    local ver="${PV}"
    if (( ${#args[@]} % 2 == 1 )); then
        ver="${args[${#args[@]}-1]}"
        unset 'args[${#args[@]}-1]'
    fi
    local -a _vcomps=() _vseps=()
    local _vstart=0 _vend=0
    _rmerge_ver_split "$ver"
    local n=$(( ${#_vcomps[@]} - 1 ))

    local idx=0 range repl i
    while (( idx + 1 < ${#args[@]} )); do
        range="${args[idx]}"
        repl="${args[idx+1]}"
        idx=$(( idx + 2 ))
        _rmerge_parse_ver_range "$range" "$n"
        for (( i = _vstart; i <= _vend && i <= n; i++ )); do
            (( i < 0 )) && continue
            if (( (i == 0 || i == n) )) && [[ -z "${_vseps[i]}" ]]; then
                continue
            fi
            _vseps[i]="$repl"
        done
    done

    local out="${_vseps[0]}"
    for (( i = 1; i <= n; i++ )); do
        out+="${_vcomps[i]}${_vseps[i]}"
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

# --- Install Metadata Controls (PMS Section 12.3.10) ---
docompress() {
    [[ -n "${T:-}" ]] || return 0
    if [[ "${1:-}" == "-x" ]]; then
        shift
        printf 'exclude %s\n' "$@" >> "${T}/rmerge.docompress"
    else
        printf 'include %s\n' "$@" >> "${T}/rmerge.docompress"
    fi
}

dostrip() {
    [[ -n "${T:-}" ]] || return 0
    if [[ "${1:-}" == "-x" ]]; then
        shift
        printf 'exclude %s\n' "$@" >> "${T}/rmerge.dostrip"
    else
        printf 'include %s\n' "$@" >> "${T}/rmerge.dostrip"
    fi
}

# --- Fast IPC-Backed Package Queries (PMS Section 12.3.4) ---
has_version() {
    local root_mode="r"
    case "${1:-}" in
        -b|--host-root) root_mode="b"; shift ;;
        -d) root_mode="d"; shift ;;
        -r) root_mode="r"; shift ;;
    esac
    "${RMERGE_BIN}" __helper has-version --root-mode "$root_mode" "$1"
}

best_version() {
    local root_mode="r"
    case "${1:-}" in
        -b|--host-root) root_mode="b"; shift ;;
        -d) root_mode="d"; shift ;;
        -r) root_mode="r"; shift ;;
    esac
    "${RMERGE_BIN}" __helper best-version --root-mode "$root_mode" "$1"
}

# --- Install Helpers (PMS Section 12.3.9) ---
RMERGE_DESTTREE="/usr"
RMERGE_INSDESTTREE=""
RMERGE_EXEDESTTREE=""
RMERGE_DOCDESTTREE=""
RMERGE_INSOPTS=(-m0644)
RMERGE_EXEOPTS=(-m0755)
RMERGE_DIROPTS=(-m0755)
RMERGE_LIBOPTS=(-m0644)

into() { RMERGE_DESTTREE="$1"; }
insinto() { RMERGE_INSDESTTREE="$1"; }
exeinto() { RMERGE_EXEDESTTREE="$1"; }
docinto() { RMERGE_DOCDESTTREE="$1"; }
insopts() { RMERGE_INSOPTS=("$@"); }
exeopts() { RMERGE_EXEOPTS=("$@"); }
diropts() { RMERGE_DIROPTS=("$@"); }
libopts() { RMERGE_LIBOPTS=("$@"); }

dodir() {
    local d
    for d in "$@"; do
        install -d "${RMERGE_DIROPTS[@]}" "${ED%/}/${d#/}" || die -n "dodir $d failed"
    done
}

keepdir() {
    local d
    for d in "$@"; do
        dodir "$d"
        : > "${ED%/}/${d#/}/.keep_${CATEGORY}_${PN}-${SLOT%%/*}" || die -n "keepdir $d failed"
    done
}

# Internal helper for `new*` commands: supports `-` to read from stdin (PMS EAPI 8).
_rmerge_new_install() {
    local dest_dir="$1" src="$2" newname="$3"
    shift 3
    install -d "${RMERGE_DIROPTS[@]}" "$dest_dir" || die -n "mkdir $dest_dir failed"
    if [[ "$src" == "-" ]]; then
        local tmp="${T}/._rmerge_stdin_${$}_${RANDOM}"
        cat > "$tmp" || die -n "failed reading stdin for ${newname}"
        install "$@" "$tmp" "${dest_dir}/${newname}" || { rm -f "$tmp"; die -n "install stdin -> ${newname} failed"; }
        rm -f "$tmp"
    elif [[ -L "$src" ]]; then
        cp -P "$src" "${dest_dir}/${newname}" || die -n "install symlink ${src} -> ${newname} failed"
    else
        install "$@" "$src" "${dest_dir}/${newname}" || die -n "install ${src} -> ${newname} failed"
    fi
}

# Installs files/symlinks cleanly into $1 using remaining opts ($2..) after `--` separator.
_rmerge_install_items() {
    local dest="$1" recursive="$2"
    shift 2
    local -a iopts=()
    while [[ $# -gt 0 && "$1" != "--" ]]; do
        iopts+=("$1")
        shift
    done
    [[ "${1:-}" == "--" ]] && shift
    install -d "${RMERGE_DIROPTS[@]}" "$dest" || die -n "mkdir ${dest} failed"
    local item
    for item in "$@"; do
        if [[ -L "$item" ]]; then
            cp -P "$item" "$dest/" || die -n "install symlink ${item} failed"
        elif [[ -d "$item" ]]; then
            if [[ "$recursive" -eq 1 ]]; then
                cp -a "$item" "$dest/" || die -n "install dir ${item} failed"
            else
                die -n "refusing to install directory '${item}' without -r"
            fi
        else
            install "${iopts[@]}" "$item" "$dest/" || die -n "install ${item} failed"
        fi
    done
}

dobin() {
    _rmerge_install_items "${ED%/}/${RMERGE_DESTTREE#/}/bin" 0 "${RMERGE_EXEOPTS[@]}" -- "$@"
}

dosbin() {
    _rmerge_install_items "${ED%/}/${RMERGE_DESTTREE#/}/sbin" 0 "${RMERGE_EXEOPTS[@]}" -- "$@"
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
    _rmerge_install_items "${ED%/}/${RMERGE_INSDESTTREE#/}" "$recursive" "${RMERGE_INSOPTS[@]}" -- "$@"
}

newins() {
    _rmerge_new_install "${ED%/}/${RMERGE_INSDESTTREE#/}" "$1" "$2" "${RMERGE_INSOPTS[@]}"
}

doexe() {
    _rmerge_install_items "${ED%/}/${RMERGE_EXEDESTTREE#/}" 0 "${RMERGE_EXEOPTS[@]}" -- "$@"
}

newexe() {
    _rmerge_new_install "${ED%/}/${RMERGE_EXEDESTTREE#/}" "$1" "$2" "${RMERGE_EXEOPTS[@]}"
}

dolib() {
    _rmerge_install_items "${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)" 0 "${RMERGE_LIBOPTS[@]}" -- "$@"
}

dolib.so() {
    _rmerge_install_items "${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)" 0 -m0755 -- "$@"
}

newlib.so() {
    _rmerge_new_install "${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)" "$1" "$2" -m0755
}

dolib.a() {
    _rmerge_install_items "${ED%/}/${RMERGE_DESTTREE#/}/$(get_libdir)" 0 -m0644 -- "$@"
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
    _rmerge_install_items "${ED%/}/usr/include" "$recursive" -m0644 -- "$@"
}

newheader() {
    _rmerge_new_install "${ED%/}/usr/include" "$1" "$2" -m0644
}

dodoc() {
    local recursive=0
    if [[ "${1:-}" == "-r" ]]; then
        recursive=1
        shift
    fi
    _rmerge_install_items "${ED%/}/usr/share/doc/${PF}/${RMERGE_DOCDESTTREE#/}" "$recursive" -m0644 -- "$@"
}

newdoc() {
    _rmerge_new_install "${ED%/}/usr/share/doc/${PF}/${RMERGE_DOCDESTTREE#/}" "$1" "$2" -m0644
}

dohtml() {
    local recursive=0 prefix=""
    local -a items=()
    while [[ $# -gt 0 ]]; do
        case "$1" in
            -r) recursive=1; shift ;;
            -p) prefix="${2:-}"; shift 2 ;;
            -a|-A|-x|-f) shift 2 ;;
            -V) shift ;;
            --) shift; items+=("$@"); break ;;
            -*) shift ;;
            *) items+=("$1"); shift ;;
        esac
    done
    local dest="${ED%/}/usr/share/doc/${PF}/html${prefix:+/${prefix#/}}"
    _rmerge_install_items "$dest" "$recursive" -m0644 -- "${items[@]}"
}

doenvd() {
    _rmerge_install_items "${ED%/}/etc/env.d" 0 -m0644 -- "$@"
}

newenvd() {
    _rmerge_new_install "${ED%/}/etc/env.d" "$1" "$2" -m0644
}

doconfd() {
    _rmerge_install_items "${ED%/}/etc/conf.d" 0 -m0644 -- "$@"
}

newconfd() {
    _rmerge_new_install "${ED%/}/etc/conf.d" "$1" "$2" -m0644
}

doinitd() {
    _rmerge_install_items "${ED%/}/etc/init.d" 0 -m0755 -- "$@"
}

newinitd() {
    _rmerge_new_install "${ED%/}/etc/init.d" "$1" "$2" -m0755
}

domo() {
    local f base lang dest
    local prefix="${ED%/}/${RMERGE_DESTTREE#/}/share/locale"
    for f in "$@"; do
        base="$(basename "$f")"
        lang="${base%.mo}"
        dest="${prefix}/${lang}/LC_MESSAGES"
        install -d "${RMERGE_DIROPTS[@]}" "$dest" || die -n "domo mkdir failed"
        install -m0644 "$f" "${dest}/${PN}.mo" || die -n "domo ${f} failed"
    done
}

_rmerge_man_section() {
    local name="$1"
    # Strip compression extensions per PMS Section 12.3.9 before determining man section.
    case "${name,,}" in
        *.gz|*.bz2|*.xz|*.zst|*.lzma|*.lz|*.z) name="${name%.*}" ;;
    esac
    local ext="${name##*.}"
    if [[ "$ext" =~ ^([0-9nmlpf]) ]]; then
        printf '%s\n' "${BASH_REMATCH[1]}"
    else
        printf '%s\n' "$ext"
    fi
}

doman() {
    local forced_lang="" lang_set=0 f base stripped name_no_ext lang sec dest out_name
    while [[ "${1:-}" == -i18n=* ]]; do
        forced_lang="${1#-i18n=}"
        lang_set=1
        shift
    done
    for f in "$@"; do
        base="$(basename "$f")"
        sec="$(_rmerge_man_section "$base")"
        lang=""
        out_name="$base"
        if [[ "$lang_set" -eq 1 ]]; then
            lang="$forced_lang"
        else
            # Detect `<name>.<lang>.<sec>[.<comp>]` (e.g. `foo.de.1`, `foo.zh_CN.1.gz`)
            stripped="$base"
            local comp=""
            case "${stripped,,}" in
                *.gz|*.bz2|*.xz|*.zst|*.lzma|*.lz|*.z)
                    comp=".${stripped##*.}"
                    stripped="${stripped%.*}"
                    ;;
            esac
            local raw_ext="${stripped##*.}"
            name_no_ext="${stripped%.*}"
            if [[ "$name_no_ext" =~ ^(.+)\.([a-z]{2}(_[A-Z]{2})?)$ ]]; then
                out_name="${BASH_REMATCH[1]}.${raw_ext}${comp}"
                lang="${BASH_REMATCH[2]}"
            fi
        fi
        dest="${ED%/}/usr/share/man${lang:+/$lang}/man${sec}"
        install -d "${RMERGE_DIROPTS[@]}" "$dest" || die -n "doman mkdir failed"
        install -m0644 "$f" "${dest}/${out_name}" || die -n "doman ${f} failed"
    done
}

newman() {
    local src="$1" newname="$2"
    local sec
    sec="$(_rmerge_man_section "$newname")"
    _rmerge_new_install "${ED%/}/usr/share/man/man${sec}" "$src" "$newname" -m0644
}

doinfo() {
    _rmerge_install_items "${ED%/}/usr/share/info" 0 -m0644 -- "$@"
}

einstalldocs() {
    local d
    if [[ -n "${DOCS+set}" ]]; then
        if declare -p DOCS 2>/dev/null | grep -q 'declare -a'; then
            for d in "${DOCS[@]}"; do
                [[ -e "$d" || -L "$d" ]] && dodoc -r "$d"
            done
        else
            for d in ${DOCS}; do
                [[ -e "$d" || -L "$d" ]] && dodoc -r "$d"
            done
        fi
    else
        for d in README* ChangeLog AUTHORS NEWS TODO CHANGES THANKS BUGS FAQ CREDITS CHANGELOG; do
            if [[ -f "$d" && -s "$d" ]]; then
                dodoc "$d"
            fi
        done
    fi
    if [[ -n "${HTML_DOCS+set}" ]]; then
        local saved_docdest="${RMERGE_DOCDESTTREE}"
        docinto html
        if declare -p HTML_DOCS 2>/dev/null | grep -q 'declare -a'; then
            for d in "${HTML_DOCS[@]}"; do
                [[ -e "$d" || -L "$d" ]] && dodoc -r "$d"
            done
        else
            for d in ${HTML_DOCS}; do
                [[ -e "$d" || -L "$d" ]] && dodoc -r "$d"
            done
        fi
        RMERGE_DOCDESTTREE="${saved_docdest}"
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
    local link_dir
    link_dir="$(dirname "$link")"
    install -d "$link_dir" || die -n "dosym mkdir failed"
    if [[ "$rel" -eq 1 ]]; then
        # PMS EAPI 8: lexical relative path computation without dereferencing target symlinks.
        local rel_target
        if rel_target="$(realpath -m -s --relative-to="$link_dir" "${ED%/}/${target#/}" 2>/dev/null)"; then
            ln -snf "$rel_target" "$link" || die -n "dosym -r failed"
        else
            ln -snfr "${ED%/}/${target#/}" "$link" || die -n "dosym -r failed"
        fi
    else
        ln -snf "$target" "$link" || die -n "dosym failed"
    fi
}

dohard() {
    local src="${ED%/}/${1#/}" dst="${ED%/}/${2#/}"
    install -d "$(dirname "$dst")" || die -n "dohard mkdir failed"
    ln -f "$src" "$dst" || die -n "dohard failed"
}

dosed() {
    local expr="s:${ED%/}::g" f
    for f in "$@"; do
        if [[ -f "${ED%/}/${f#/}" ]]; then
            sed -i -e "$expr" "${ED%/}/${f#/}" || die -n "dosed ${f} failed"
        else
            expr="$f"
        fi
    done
}

fperms() {
    local -a opts=()
    while [[ "${1:-}" == -* ]]; do
        opts+=("$1")
        shift
    done
    local mode="$1"; shift
    local p
    for p in "$@"; do
        chmod "${opts[@]}" "$mode" "${ED%/}/${p#/}" || die -n "fperms failed"
    done
}

fowners() {
    local -a opts=()
    while [[ "${1:-}" == -* ]]; do
        opts+=("$1")
        shift
    done
    local owner="$1"; shift
    local p
    for p in "$@"; do
        chown "${opts[@]}" "$owner" "${ED%/}/${p#/}" || die -n "fowners failed"
    done
}

# --- Unpack, Patch, Configure & Build Helpers (PMS Section 12.3.8-12.3.13) ---
unpack() {
    local f src lower
    for f in "$@"; do
        if [[ "$f" == /* || "$f" == ./* ]]; then
            src="$f"
        else
            src="${DISTDIR}/${f}"
        fi
        [[ -f "$src" ]] || die -n "unpack: missing archive ${src}"
        lower="${src,,}"
        case "$lower" in
            *.tar.gz|*.tgz|*.tar.z) tar -xzf "$src" || die -n "unpack $src failed" ;;
            *.tar.bz2|*.tbz2|*.tbz) tar -xjf "$src" || die -n "unpack $src failed" ;;
            *.tar.xz|*.txz) tar -xJf "$src" || die -n "unpack $src failed" ;;
            *.tar.zst) tar --zstd -xf "$src" || die -n "unpack $src failed" ;;
            *.tar.lzma) tar --lzma -xf "$src" || die -n "unpack $src failed" ;;
            *.tar.lz) tar --lzip -xf "$src" || die -n "unpack $src failed" ;;
            *.tar) tar -xf "$src" || die -n "unpack $src failed" ;;
            *.zip|*.jar) unzip -qo "$src" || die -n "unpack $src failed" ;;
            *.7z) 7z x -y "$src" >/dev/null || die -n "unpack $src failed" ;;
            *.rar) unrar x -idq -o+ "$src" || die -n "unpack $src failed" ;;
            *.lha|*.lzh) lha xfq "$src" || die -n "unpack $src failed" ;;
            *.deb|*.a) ar x "$src" || die -n "unpack $src failed" ;;
            *.gz) gzip -dc "$src" > "$(basename "${src%.*}")" || die -n "unpack $src failed" ;;
            *.bz2) bzip2 -dc "$src" > "$(basename "${src%.*}")" || die -n "unpack $src failed" ;;
            *.xz) xz -dc "$src" > "$(basename "${src%.*}")" || die -n "unpack $src failed" ;;
            *.zst) zstd -dc "$src" > "$(basename "${src%.*}")" || die -n "unpack $src failed" ;;
            *.lzma) lzma -dc "$src" > "$(basename "${src%.*}")" || die -n "unpack $src failed" ;;
            *)
                # PMS Section 12.3.13: unrecognized formats MUST warn and be ignored (non-fatal).
                ewarn "unpack: ${src}: file format not recognized. Ignoring."
                ;;
        esac
    done
    # PMS Section 12.3.13: ensure unpacked files are readable.
    find . -mindepth 1 -maxdepth 1 -not -type l -exec chmod -R u+rwX,go+rX {} + 2>/dev/null || true
    return 0
}

eapply() {
    local -a patch_opts=()
    local has_p=0
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --) shift; break ;;
            -p*) has_p=1; patch_opts+=("$1"); shift ;;
            -*) patch_opts+=("$1"); shift ;;
            *) break ;;
        esac
    done
    [[ "$has_p" -eq 0 ]] && patch_opts=(-p1 "${patch_opts[@]}")

    [[ $# -gt 0 ]] || die -n "eapply: no patch files specified"
    local p f applied
    for p in "$@"; do
        if [[ -d "$p" ]]; then
            applied=0
            local old_lc="${LC_ALL:-}"
            LC_ALL=C
            for f in "$p"/*.patch "$p"/*.diff; do
                [[ -f "$f" ]] || continue
                einfo "Applying $(basename "$f")"
                patch "${patch_opts[@]}" -f -g0 -E --no-backup-if-mismatch -s < "$f" || die -n "eapply $f failed"
                applied=1
            done
            if [[ -n "$old_lc" ]]; then LC_ALL="$old_lc"; else unset LC_ALL; fi
            [[ "$applied" -eq 1 ]] || die -n "eapply: no .patch/.diff files in directory ${p}"
        elif [[ -f "$p" ]]; then
            einfo "Applying $(basename "$p")"
            patch "${patch_opts[@]}" -f -g0 -E --no-backup-if-mismatch -s < "$p" || die -n "eapply $p failed"
        else
            die -n "eapply: patch path not found: ${p}"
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
            local f
            for f in "$cand"/*.patch "$cand"/*.diff; do
                [[ -f "$f" ]] || continue
                eapply "$f"
            done
        fi
    done
}

econf() {
    local cfg="${ECONF_SOURCE:-.}/configure"
    [[ -x "$cfg" ]] || die -n "econf: ${cfg} not executable"
    local -a extra=()
    local help_out
    help_out="$("$cfg" --help 2>&1 || true)"
    [[ "$help_out" == *"--libdir="* ]] && extra+=(--libdir="/usr/$(get_libdir)")
    [[ "$help_out" == *"--datarootdir="* ]] && extra+=(--datarootdir=/usr/share)
    [[ "$help_out" == *"--docdir="* ]] && extra+=(--docdir="/usr/share/doc/${PF}")
    [[ "$help_out" == *"--htmldir="* ]] && extra+=(--htmldir="/usr/share/doc/${PF}/html")
    [[ "$help_out" == *"--disable-dependency-tracking"* ]] && extra+=(--disable-dependency-tracking)
    [[ "$help_out" == *"--disable-silent-rules"* ]] && extra+=(--disable-silent-rules)
    if [[ "${EAPI:-8}" -ge 7 && "$help_out" == *"--with-sysroot"* ]]; then
        extra+=(--with-sysroot="${ESYSROOT:-/}")
    fi
    local -a runner=("$cfg")
    [[ -n "${CONFIG_SHELL:-}" ]] && runner=("${CONFIG_SHELL}" "$cfg")
    "${runner[@]}" \
        --prefix=/usr \
        --build="${CBUILD:-${CHOST:-x86_64-pc-linux-gnu}}" \
        --host="${CHOST:-x86_64-pc-linux-gnu}" \
        --mandir=/usr/share/man \
        --infodir=/usr/share/info \
        --datadir=/usr/share \
        --sysconfdir=/etc \
        --localstatedir=/var/lib \
        "${extra[@]}" \
        ${EXTRA_ECONF:-} \
        "$@" || die -n "econf failed"
}

emake() {
    ${MAKE:-make} ${MAKEOPTS:-} "$@" || die -n "emake failed"
}

einstall() {
    emake \
        prefix="${ED%/}/usr" \
        datadir="${ED%/}/usr/share" \
        infodir="${ED%/}/usr/share/info" \
        localstatedir="${ED%/}/var/lib" \
        mandir="${ED%/}/usr/share/man" \
        sysconfdir="${ED%/}/etc" \
        libdir="${ED%/}/usr/$(get_libdir)" \
        "$@" install || die -n "einstall failed"
}

# --- Eclass Inheritance & Metadata Accumulation (PMS Section 10.2) ---
INHERITED=""
_RMERGE_ACC_IUSE=""
_RMERGE_ACC_REQUIRED_USE=""
_RMERGE_ACC_DEPEND=""
_RMERGE_ACC_RDEPEND=""
_RMERGE_ACC_BDEPEND=""
_RMERGE_ACC_IDEPEND=""
_RMERGE_ACC_PDEPEND=""
_RMERGE_ACC_SRC_URI=""
_RMERGE_ACC_LICENSE=""
_RMERGE_ACC_RESTRICT=""
_RMERGE_ACC_PROPERTIES=""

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

        local _s_iuse="${IUSE:-}" _s_req="${REQUIRED_USE:-}"
        local _s_dep="${DEPEND:-}" _s_rdep="${RDEPEND:-}" _s_bdep="${BDEPEND:-}" _s_idep="${IDEPEND:-}" _s_pdep="${PDEPEND:-}"
        local _s_uri="${SRC_URI:-}" _s_lic="${LICENSE:-}" _s_res="${RESTRICT:-}" _s_prop="${PROPERTIES:-}"
        unset IUSE REQUIRED_USE DEPEND RDEPEND BDEPEND IDEPEND PDEPEND SRC_URI LICENSE RESTRICT PROPERTIES

        source "$found" || die "inherit: failed sourcing ${found}"

        [[ -n "${IUSE:-}" ]] && _RMERGE_ACC_IUSE="${_RMERGE_ACC_IUSE:+${_RMERGE_ACC_IUSE} }${IUSE}"
        [[ -n "${REQUIRED_USE:-}" ]] && _RMERGE_ACC_REQUIRED_USE="${_RMERGE_ACC_REQUIRED_USE:+${_RMERGE_ACC_REQUIRED_USE} }${REQUIRED_USE}"
        [[ -n "${DEPEND:-}" ]] && _RMERGE_ACC_DEPEND="${_RMERGE_ACC_DEPEND:+${_RMERGE_ACC_DEPEND} }${DEPEND}"
        [[ -n "${RDEPEND:-}" ]] && _RMERGE_ACC_RDEPEND="${_RMERGE_ACC_RDEPEND:+${_RMERGE_ACC_RDEPEND} }${RDEPEND}"
        [[ -n "${BDEPEND:-}" ]] && _RMERGE_ACC_BDEPEND="${_RMERGE_ACC_BDEPEND:+${_RMERGE_ACC_BDEPEND} }${BDEPEND}"
        [[ -n "${IDEPEND:-}" ]] && _RMERGE_ACC_IDEPEND="${_RMERGE_ACC_IDEPEND:+${_RMERGE_ACC_IDEPEND} }${IDEPEND}"
        [[ -n "${PDEPEND:-}" ]] && _RMERGE_ACC_PDEPEND="${_RMERGE_ACC_PDEPEND:+${_RMERGE_ACC_PDEPEND} }${PDEPEND}"
        [[ -n "${SRC_URI:-}" ]] && _RMERGE_ACC_SRC_URI="${_RMERGE_ACC_SRC_URI:+${_RMERGE_ACC_SRC_URI} }${SRC_URI}"
        [[ -n "${LICENSE:-}" ]] && _RMERGE_ACC_LICENSE="${_RMERGE_ACC_LICENSE:+${_RMERGE_ACC_LICENSE} }${LICENSE}"
        if [[ "${EAPI:-8}" -ge 8 ]]; then
            [[ -n "${RESTRICT:-}" ]] && _RMERGE_ACC_RESTRICT="${_RMERGE_ACC_RESTRICT:+${_RMERGE_ACC_RESTRICT} }${RESTRICT}"
            [[ -n "${PROPERTIES:-}" ]] && _RMERGE_ACC_PROPERTIES="${_RMERGE_ACC_PROPERTIES:+${_RMERGE_ACC_PROPERTIES} }${PROPERTIES}"
        else
            [[ -n "${RESTRICT:-}" ]] && _RMERGE_ACC_RESTRICT="${RESTRICT}"
            [[ -n "${PROPERTIES:-}" ]] && _RMERGE_ACC_PROPERTIES="${PROPERTIES}"
        fi

        IUSE="${_s_iuse}"
        REQUIRED_USE="${_s_req}"
        DEPEND="${_s_dep}"
        RDEPEND="${_s_rdep}"
        BDEPEND="${_s_bdep}"
        IDEPEND="${_s_idep}"
        PDEPEND="${_s_pdep}"
        SRC_URI="${_s_uri}"
        LICENSE="${_s_lic}"
        RESTRICT="${_s_res}"
        PROPERTIES="${_s_prop}"
    done
}

EXPORT_FUNCTIONS() {
    local fn
    for fn in "$@"; do
        eval "${fn}() { ${ECLASS}_${fn} \"\$@\"; }"
    done
}

# --- Default PMS Phase Functions (PMS Section 9.1) ---
default_pkg_nofetch() {
    einfo "The following files must be fetched manually into ${DISTDIR}:"
    local f
    for f in ${A:-}; do
        einfo "  * ${f}"
    done
    return 0
}
default_src_unpack() {
    if [[ -n "${A:-}" ]]; then
        unpack ${A}
    fi
    return 0
}
default_src_prepare() {
    if [[ -n "${PATCHES+set}" ]]; then
        if declare -p PATCHES 2>/dev/null | grep -q 'declare -a'; then
            [[ "${#PATCHES[@]}" -gt 0 ]] && eapply "${PATCHES[@]}"
        elif [[ -n "${PATCHES}" ]]; then
            eapply ${PATCHES}
        fi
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
    local __rmerge_saved_merge_type="${MERGE_TYPE:-}"
    local __rmerge_saved_rep_vers="${REPLACING_VERSIONS:-}"
    local __rmerge_saved_rep_by="${REPLACED_BY_VERSION:-}"
    local __rmerge_saved_root="${ROOT:-}"
    local __rmerge_saved_eroot="${EROOT:-}"
    local __rmerge_saved_d="${D:-}"
    local __rmerge_saved_ed="${ED:-}"
    local __rmerge_saved_t="${T:-}"
    local __rmerge_saved_sock="${RMERGE_IPC_SOCK:-}"
    local __rmerge_saved_bin="${RMERGE_BIN:-}"

    # Per PMS Section 11.1: source the ebuild once on the initial phase and restore the
    # captured environment (including eclass readonly variables & functions) on subsequent phases.
    if [[ -n "${__rmerge_env_file}" && -f "${__rmerge_env_file}" && "${__rmerge_phase_func}" != "pkg_setup" && "${__rmerge_phase_func}" != "pkg_pretend" ]]; then
        source "${__rmerge_env_file}" 2>/dev/null || true
    elif [[ -n "${__rmerge_ebuild_file}" && -f "${__rmerge_ebuild_file}" ]]; then
        source "${__rmerge_ebuild_file}" || die "failed sourcing ${__rmerge_ebuild_file}"
        # Accumulate eclass metadata variables per PMS Section 10.2.
        [[ -n "${_RMERGE_ACC_IUSE}" ]] && IUSE="${_RMERGE_ACC_IUSE}${IUSE:+ ${IUSE}}"
        [[ -n "${_RMERGE_ACC_REQUIRED_USE}" ]] && REQUIRED_USE="${_RMERGE_ACC_REQUIRED_USE}${REQUIRED_USE:+ ${REQUIRED_USE}}"
        [[ -n "${_RMERGE_ACC_DEPEND}" ]] && DEPEND="${_RMERGE_ACC_DEPEND}${DEPEND:+ ${DEPEND}}"
        [[ -n "${_RMERGE_ACC_RDEPEND}" ]] && RDEPEND="${_RMERGE_ACC_RDEPEND}${RDEPEND:+ ${RDEPEND}}"
        [[ -n "${_RMERGE_ACC_BDEPEND}" ]] && BDEPEND="${_RMERGE_ACC_BDEPEND}${BDEPEND:+ ${BDEPEND}}"
        [[ -n "${_RMERGE_ACC_IDEPEND}" ]] && IDEPEND="${_RMERGE_ACC_IDEPEND}${IDEPEND:+ ${IDEPEND}}"
        [[ -n "${_RMERGE_ACC_PDEPEND}" ]] && PDEPEND="${_RMERGE_ACC_PDEPEND}${PDEPEND:+ ${PDEPEND}}"
        [[ -n "${_RMERGE_ACC_SRC_URI}" ]] && SRC_URI="${_RMERGE_ACC_SRC_URI}${SRC_URI:+ ${SRC_URI}}"
        [[ -n "${_RMERGE_ACC_LICENSE}" ]] && LICENSE="${_RMERGE_ACC_LICENSE}${LICENSE:+ ${LICENSE}}"
        if [[ "${EAPI:-8}" -ge 8 ]]; then
            [[ -n "${_RMERGE_ACC_RESTRICT}" ]] && RESTRICT="${_RMERGE_ACC_RESTRICT}${RESTRICT:+ ${RESTRICT}}"
            [[ -n "${_RMERGE_ACC_PROPERTIES}" ]] && PROPERTIES="${_RMERGE_ACC_PROPERTIES}${PROPERTIES:+ ${PROPERTIES}}"
        fi
    fi

    # Restore authoritative phase-specific PMS Section 11.1 variables.
    EBUILD_PHASE="${__rmerge_saved_phase}"
    EBUILD_PHASE_FUNC="${__rmerge_saved_phase_func}"
    [[ -n "${__rmerge_saved_merge_type}" ]] && MERGE_TYPE="${__rmerge_saved_merge_type}"
    REPLACING_VERSIONS="${__rmerge_saved_rep_vers}"
    REPLACED_BY_VERSION="${__rmerge_saved_rep_by}"
    ROOT="${__rmerge_saved_root}"
    EROOT="${__rmerge_saved_eroot}"
    [[ -n "${__rmerge_saved_d}" ]] && D="${__rmerge_saved_d}"
    [[ -n "${__rmerge_saved_ed}" ]] && ED="${__rmerge_saved_ed}"
    [[ -n "${__rmerge_saved_t}" ]] && T="${__rmerge_saved_t}"
    [[ -n "${__rmerge_saved_sock}" ]] && RMERGE_IPC_SOCK="${__rmerge_saved_sock}"
    [[ -n "${__rmerge_saved_bin}" ]] && RMERGE_BIN="${__rmerge_saved_bin}"

    if [[ "${__rmerge_phase_func}" == src_* && "${__rmerge_phase_func}" != "src_unpack" ]]; then
        if [[ -d "${S:-}" ]]; then
            cd "${S}" || die "cannot cd to ${S}"
        elif [[ -d "${WORKDIR:-}" ]]; then
            cd "${WORKDIR}" || die "cannot cd to ${WORKDIR}"
        fi
    elif [[ -d "${WORKDIR:-}" ]]; then
        cd "${WORKDIR}" || die "cannot cd to ${WORKDIR}"
    fi

    if declare -F "${__rmerge_phase_func}" >/dev/null 2>&1; then
        "${__rmerge_phase_func}"
    elif declare -F "default_${__rmerge_phase_func}" >/dev/null 2>&1; then
        "default_${__rmerge_phase_func}"
    fi

    # Persist environment for subsequent phases & Portage-compatible environment.bz2,
    # preserving eclass/ebuild readonly variables while excluding bash's own internal variables.
    if [[ -n "${__rmerge_env_file}" && "${__rmerge_phase_func}" != "pkg_pretend" ]]; then
        {
            declare -p 2>/dev/null \
                | grep -Ev '^declare -[a-zA-Z-]* (__rmerge_[A-Za-z0-9_]*|BASH[A-Za-z0-9_]*|COMP_WORDBREAKS|DIRSTACK|EPOCHREALTIME|EPOCHSECONDS|EUID|FUNCNAME|GROUPS|HISTCMD|HOSTNAME|HOSTTYPE|IFS|LINENO|MACHTYPE|OLDPWD|OPTERR|OPTIND|OSTYPE|PIPESTATUS|PPID|PWD|RANDOM|SECONDS|SHELLOPTS|SHLVL|SRANDOM|UID|EBUILD_PHASE|EBUILD_PHASE_FUNC)(=|$)' \
                || true
            declare -f 2>/dev/null || true
        } > "${__rmerge_env_file}"
    fi
}
