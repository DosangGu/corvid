expected_os=Linux
wsl_bootstrap=${CORVID_WSL_BOOTSTRAP:-}
unset CORVID_WSL_BOOTSTRAP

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

state_dir() {
    if [ -n "${XDG_STATE_HOME:-}" ]; then
        safe_abs_path "$XDG_STATE_HOME" || return 1
        printf '%s/corvid\n' "$XDG_STATE_HOME"
    else
        safe_abs_path "${HOME:-}" || return 1
        printf '%s/.local/state/corvid\n' "$HOME"
    fi
}

host_target() {
    case "$(uname -m)" in
        x86_64) printf 'x86_64-unknown-linux-musl\n' ;;
        aarch64|arm64) printf 'aarch64-unknown-linux-musl\n' ;;
        *) return 1 ;;
    esac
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

chmod_private() {
    chmod 700 -- "$1"
}

publish_binary() {
    ln -T -- "$1" "$2" 2>/dev/null
}
