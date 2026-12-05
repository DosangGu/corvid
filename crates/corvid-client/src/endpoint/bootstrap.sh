# Use predictable output for bootstrap validation without changing the locale
# inherited by the daemon and its interactive shells.
runtime_lc_all_set=${LC_ALL+x}
runtime_lc_all=${LC_ALL-}
export LC_ALL=C

restore_runtime_locale() {
    if [ "$runtime_lc_all_set" = x ]; then
        export LC_ALL="$runtime_lc_all"
    else
        unset LC_ALL
    fi
}

root=${HOME:-}/.corvid
wsl_bootstrap=${CORVID_WSL_BOOTSTRAP:-}
unset CORVID_WSL_BOOTSTRAP

safe_abs_path() {
    case ${1:-}/ in
        /|*//*|*/./*|*/../*) return 1 ;;
        /*) ;;
        *) return 1 ;;
    esac
}

safe_parent_dir() (
    parent=$1
    uid=$2
    [ -d "$parent" ] && [ ! -L "$parent" ] || return 1
    metadata=$(stat -c %u:%a -- "$parent") || return 1
    owner=${metadata%:*}
    mode=${metadata#*:}
    { [ "$owner" = 0 ] || [ "$owner" = "$uid" ]; } || return 1
    [ "$((0$mode & 022))" -eq 0 ]
)

safe_parents() (
    parent=$1
    uid=$2
    case $parent in /*) ;; *) return 1 ;; esac
    while [ -n "$parent" ]; do
        case ${parent##*/} in
            ''|.) ;;
            ..) return 1 ;;
            *) safe_parent_dir "$parent" "$uid" || return 1 ;;
        esac
        parent=${parent%/*}
    done
)

safe_existing_ancestors() (
    target=$1
    uid=$2
    safe_abs_path "$target" || return 1
    p=$target
    while [ -n "$p" ]; do
        if [ -e "$p" ] || [ -L "$p" ]; then
            safe_parents "$p" "$uid"
            return $?
        fi
        p=${p%/*}
    done
    return 1
)

safe_home() {
    safe_abs_path "${HOME:-}" || return 1
    user=$(id -u) || return 1
    [ "$(stat -c %u -- "$HOME")" = "$user" ] || return 1
    safe_parents "$HOME" "$user"
}

safe_xdg_runtime() (
    uid=$(id -u) || return 1
    safe_parents "$XDG_RUNTIME_DIR" "$uid" || return 1
    runtime=$XDG_RUNTIME_DIR/corvid
    [ ! -L "$runtime" ] || return 1
    [ ! -e "$runtime" ] || {
        [ -d "$runtime" ] && [ "$(stat -c %u:%a -- "$runtime")" = "$uid:700" ]
    }
)

private_dir() {
    [ -d "$1" ] && [ ! -L "$1" ] &&
        [ "$(stat -c %u:%a -- "$1")" = "$user:700" ]
}

private_file() {
    [ -f "$1" ] && [ ! -L "$1" ] &&
        [ "$(stat -c %u:%a -- "$1")" = "$user:700" ]
}

private_root() {
    private_dir "$root"
}

state_dir() {
    if [ -n "${XDG_STATE_HOME:-}" ]; then
        safe_abs_path "$XDG_STATE_HOME" || return 1
        printf '%s/corvid\n' "$XDG_STATE_HOME"
    else
        safe_abs_path "${HOME:-}" || return 1
        printf '%s/.local/state/corvid\n' "$HOME"
    fi
}

ensure_dir_step() {
    dir=$1
    require_private=$2
    if [ -e "$dir" ] || [ -L "$dir" ]; then
        if [ "$require_private" = 1 ]; then
            private_dir "$dir" || return 1
        else
            safe_parent_dir "$dir" "$user" || return 1
        fi
    else
        mkdir -m 700 -- "$dir" 2>/dev/null || [ -d "$dir" ] || return 1
        if [ "$require_private" = 1 ]; then
            private_dir "$dir" || return 1
        else
            safe_parent_dir "$dir" "$user" || return 1
        fi
    fi
}

ensure_store_target_dir() {
    sdir=$1
    tver=$2
    arch=$3
    safe_existing_ancestors "$sdir" "$user" || return 1
    # Ensure intermediate state directories exist safely without following symlinks.
    acc=''
    rest=${sdir#/}
    while [ -n "$rest" ]; do
        seg=${rest%%/*}
        if [ "$seg" = "$rest" ]; then rest=''; else rest=${rest#"$seg/"}; fi
        acc="$acc/$seg"
        if [ "$acc" = "$sdir" ]; then
            ensure_dir_step "$acc" 0 || return 1
        elif [ ! -e "$acc" ] && [ ! -L "$acc" ]; then
            mkdir -m 700 -- "$acc" 2>/dev/null || [ -d "$acc" ] || return 1
            safe_parent_dir "$acc" "$user" || return 1
        fi
    done
    ensure_dir_step "$sdir/daemon-bin" 1 || return 1
    ensure_dir_step "$sdir/daemon-bin/$tver" 1 || return 1
    ensure_dir_step "$sdir/daemon-bin/$tver/$arch" 1 || return 1
}

valid_ident_chars() {
    case $1 in ''|*[!A-Za-z0-9-]*) return 1 ;; esac
}

valid_uint() {
    case $1 in
        '') return 1 ;;
        0) return 0 ;;
        0*) return 1 ;;
        *[!0-9]*) return 1 ;;
    esac
    [ "${#1}" -le 18 ]
}

valid_semver() {
    v=$1
    [ -n "$v" ] || return 1
    cp=${v%%+*}
    if [ "$cp" != "$v" ]; then
        build=${v#"$cp+"}
        [ -n "$build" ] || return 1
        rem=$build
        while :; do
            id=${rem%%.*}
            valid_ident_chars "$id" || return 1
            [ "$id" != "$rem" ] || break
            rem=${rem#"$id."}
        done
    fi
    core=${cp%%-*}
    if [ "$core" != "$cp" ]; then
        pre=${cp#"$core-"}
        [ -n "$pre" ] || return 1
        rem=$pre
        while :; do
            id=${rem%%.*}
            valid_ident_chars "$id" || return 1
            case $id in *[!0-9]*) ;; *) valid_uint "$id" || return 1 ;; esac
            [ "$id" != "$rem" ] || break
            rem=${rem#"$id."}
        done
    fi
    c1=${core%%.*}
    rest=${core#"$c1."}
    [ "$rest" != "$core" ] || return 1
    c2=${rest%%.*}
    c3=${rest#"$c2."}
    [ "$c3" != "$rest" ] || return 1
    case $c3 in *.*) return 1 ;; esac
    valid_uint "$c1" && valid_uint "$c2" && valid_uint "$c3"
}

ver_gt() {
    a=${1%%+*}
    b=${2%%+*}
    ca=${a%%-*}
    cb=${b%%-*}
    pa=''; if [ "$ca" != "$a" ]; then pa=${a#"$ca-"}; fi
    pb=''; if [ "$cb" != "$b" ]; then pb=${b#"$cb-"}; fi

    a1=${ca%%.*}; ar=${ca#"$a1."}; a2=${ar%%.*}; a3=${ar#"$a2."}
    b1=${cb%%.*}; br=${cb#"$b1."}; b2=${br%%.*}; b3=${br#"$b2."}
    if [ "$a1" -ne "$b1" ]; then [ "$a1" -gt "$b1" ]; return $?; fi
    if [ "$a2" -ne "$b2" ]; then [ "$a2" -gt "$b2" ]; return $?; fi
    if [ "$a3" -ne "$b3" ]; then [ "$a3" -gt "$b3" ]; return $?; fi

    if [ -z "$pa" ] && [ -z "$pb" ]; then return 1; fi
    if [ -z "$pa" ]; then return 0; fi
    if [ -z "$pb" ]; then return 1; fi

    ra=$pa
    rb=$pb
    while :; do
        ia=${ra%%.*}
        ib=${rb%%.*}
        na=0; case $ia in *[!0-9]*) ;; *) na=1 ;; esac
        nb=0; case $ib in *[!0-9]*) ;; *) nb=1 ;; esac
        if [ "$na" = 1 ] && [ "$nb" = 1 ]; then
            if [ "$ia" -ne "$ib" ]; then [ "$ia" -gt "$ib" ]; return $?; fi
        elif [ "$na" = 1 ]; then
            return 1
        elif [ "$nb" = 1 ]; then
            return 0
        elif [ "$ia" != "$ib" ]; then
            awk 'BEGIN { exit !(ARGV[1] > ARGV[2]) }' "$ia" "$ib"
            return $?
        fi
        has_a=0; if [ "$ia" != "$ra" ]; then has_a=1; ra=${ra#"$ia."}; fi
        has_b=0; if [ "$ib" != "$rb" ]; then has_b=1; rb=${rb#"$ib."}; fi
        if [ "$has_a" = 0 ] && [ "$has_b" = 0 ]; then return 1; fi
        if [ "$has_a" = 0 ]; then return 1; fi
        if [ "$has_b" = 0 ]; then return 0; fi
    done
}

linux_target() {
    case "$(uname -m)" in
        x86_64) printf 'x86_64-unknown-linux-musl\n' ;;
        aarch64|arm64) printf 'aarch64-unknown-linux-musl\n' ;;
        *) return 1 ;;
    esac
}

path_daemon() {
    command -v corvidd >/dev/null 2>&1 && printf 'corvidd\n'
}

path_cli() {
    command -v corvid >/dev/null 2>&1 && printf 'corvid\n'
}

managed_binary() {
    private_file "$root/corvid"
}

managed_daemon() {
    user=$(id -u) || return 1
    if sdir=$(state_dir 2>/dev/null); then
        store="$sdir/daemon-bin"
        if [ -e "$store" ] || [ -L "$store" ]; then
            safe_parents "$sdir" "$user" && private_dir "$store" || exit 71
            if arch=$(linux_target 2>/dev/null); then
                best_ver=''
                best_bin=''
                for ver_dir in "$store"/*; do
                    [ -e "$ver_dir" ] || [ -L "$ver_dir" ] || continue
                    ver_name=${ver_dir##*/}
                    valid_semver "$ver_name" || continue
                    private_dir "$ver_dir" || continue
                    tdir="$ver_dir/$arch"
                    private_dir "$tdir" || continue
                    cand="$tdir/corvidd"
                    private_file "$cand" || continue
                    if [ -z "$best_ver" ] || ver_gt "$ver_name" "$best_ver"; then
                        best_ver=$ver_name
                        best_bin=$cand
                    fi
                done
                if [ -n "$best_bin" ]; then
                    printf '%s\n' "$best_bin"
                    return 0
                fi
            fi
        fi
    fi
    if [ -e "$root/corvid" ] || [ -L "$root/corvid" ]; then
        safe_home && private_root && managed_binary || exit 71
        printf '%s\n' "$root/corvid"
        return 0
    fi
    return 1
}

prepare_runtime() {
    if [ -n "${CORVID_RUNTIME_DIR:-}" ]; then return; fi
    unset CORVID_RUNTIME_DIR
    # WSLg can set XDG_RUNTIME_DIR below a writable shared mount.
    if [ -n "${XDG_RUNTIME_DIR:-}" ] &&
        { [ "$wsl_bootstrap" != 1 ] || safe_xdg_runtime; }; then
        return
    fi
    safe_home || exit 71
    IFS= read -r boot < /proc/sys/kernel/random/boot_id || exit 71
    case "$boot" in ''|*[!a-f0-9-]*) exit 71 ;; esac
    [ "${#boot}" -eq 36 ] || exit 71
    # Keep the boot-scoped directory short enough for Unix socket paths.
    export CORVID_RUNTIME_DIR="$root/r-$(printf '%.23s' "$boot")"
}

verify_payload() {
    [ "$(wc -c < "$1")" -eq "$size" ] || return 1
    digest=$(sha256sum < "$1") || return 1
    [ "${digest%% *}" = "$sha" ]
}

# Persisted SSH and WSL endpoints can resolve either installation after reconnecting.
if [ "$1" = auto ]; then
    shift
    if path_daemon >/dev/null; then
        set -- path "$@"
    elif managed_daemon >/dev/null; then
        set -- managed "$@"
    elif path_cli >/dev/null; then
        set -- path-cli "$@"
    else
        printf 'corvid: not found\n' >&2
        exit 127
    fi
fi

case "$1" in
    probe)
        [ "$(uname -s)" = Linux ] || exit 70
        if path_daemon >/dev/null; then
            printf 'path\n'
        elif managed_daemon >/dev/null; then
            printf 'managed\n'
        elif path_cli >/dev/null; then
            printf 'path-cli\n'
        else
            case "$(uname -m)" in x86_64|aarch64|arm64) printf 'missing\n' ;; *) exit 70 ;; esac
        fi
        ;;
    install|upgrade)
        [ "$(uname -s)" = Linux ] || exit 70
        arch=$(linux_target) || exit 70
        if path_daemon >/dev/null; then exit 74; fi
        target_version=${2:-}
        valid_semver "$target_version" || exit 72
        user=$(id -u) || exit 71
        sdir=$(state_dir) || exit 71
        umask 077
        ensure_store_target_dir "$sdir" "$target_version" "$arch" || exit 71
        dest_dir="$sdir/daemon-bin/$target_version/$arch"
        read -r size sha || exit 72
        case "$size" in ''|*[!0-9]*) exit 72 ;; esac
        case "$sha" in ''|*[!a-f0-9]*) exit 72 ;; esac
        [ "${#size}" -le 8 ] && [ "$size" -gt 0 ] && [ "$size" -le 33554432 ] &&
            [ "${#sha}" -eq 64 ] || exit 72
        stage=$(mktemp "$dest_dir/.corvidd.XXXXXXXX") || exit 73
        trap 'rm -f -- "$stage"' 0
        trap 'exit 73' HUP INT TERM
        head -c "$size" > "$stage" && verify_payload "$stage" || exit 72
        chmod 700 -- "$stage" || exit 73
        if [ "$1" = upgrade ]; then
            prepare_runtime
            version=$3
            host=${4:-}
            set -- upgrade --managed-ssh-from "$version"
            if [ -n "$host" ]; then set -- "$@" --expected-host "$host"; fi
            restore_runtime_locale
            "$stage" "$@"
        else
            # Publish the verified inode without replacing another installation.
            if ! ln -T -- "$stage" "$dest_dir/corvidd" 2>/dev/null; then
                private_file "$dest_dir/corvidd" && verify_payload "$dest_dir/corvidd" || exit 74
            fi
        fi
        ;;
    path)
        shift
        if ! binary=$(path_daemon); then
            printf 'corvid: not found\n' >&2
            exit 127
        fi
        prepare_runtime
        restore_runtime_locale
        exec "$binary" "$@"
        ;;
    path-cli)
        shift
        if ! binary=$(path_cli); then
            printf 'corvid: not found\n' >&2
            exit 127
        fi
        prepare_runtime
        restore_runtime_locale
        exec "$binary" "$@"
        ;;
    managed)
        shift
        if ! binary=$(managed_daemon); then
            printf 'corvid: not found\n' >&2
            exit 127
        fi
        prepare_runtime
        restore_runtime_locale
        exec "$binary" "$@"
        ;;
    *) exit 73 ;;
esac
