expected_os=Darwin

no_allow_acl() {
    acl_output=$(/bin/ls -led "$1") || return 1
    printf '%s\n' "$acl_output" | while IFS= read -r line; do
        case "$line" in
            *[0-9]:\ *)
                case " ${line#*: } " in
                    *' deny '*) ;;
                    *) return 1 ;;
                esac
                ;;
        esac
    done
}

no_write_acl() {
    acl_output=$(/bin/ls -led "$1") || return 1
    printf '%s\n' "$acl_output" | while IFS= read -r line; do
        case "$line" in
            *[0-9]:\ *)
                rest=${line#*: }
                principal=${rest%% *}
                attrs=${rest#"$principal"}
                case " $attrs " in
                    *' deny '*) ;;
                    *' allow '*)
                        perms=${attrs#* allow }
                        case ",$perms," in
                            *,write,*|*,append,*|*,add_file,*|*,add_subdirectory,*|*,delete,*|*,delete_child,*|*,writeattr,*|*,writeextattr,*|*,writesecurity,*|*,chown,*)
                                return 1
                                ;;
                        esac
                        ;;
                    *) return 1 ;;
                esac
                ;;
        esac
    done
}

safe_parent_dir() (
    parent=$1
    uid=$2
    [ -d "$parent" ] && [ ! -L "$parent" ] || return 1
    owner=$(stat -f %u "$parent") || return 1
    mode=$(stat -f %Lp "$parent") || return 1
    { [ "$owner" = 0 ] || [ "$owner" = "$uid" ]; } || return 1
    [ "$((0$mode & 022))" -eq 0 ] || return 1
    no_write_acl "$parent"
)

safe_home() {
    safe_abs_path "${HOME:-}" || return 1
    user=$(id -u) || return 1
    [ "$(stat -f %u "$HOME")" = "$user" ] || return 1
    safe_parents "$HOME" "$user"
}

private_dir() {
    [ -d "$1" ] && [ ! -L "$1" ] &&
        [ "$(stat -f %u:%Lp "$1")" = "$user:700" ] &&
        no_allow_acl "$1"
}

private_file() {
    [ -f "$1" ] && [ ! -L "$1" ] &&
        [ "$(stat -f %u:%Lp "$1")" = "$user:700" ] &&
        no_allow_acl "$1"
}

state_dir() {
    safe_abs_path "${HOME:-}" || return 1
    printf '%s/Library/Application Support/Corvid/daemon\n' "$HOME"
}

host_target() {
    [ "$(uname -m)" = arm64 ] && printf 'aarch64-apple-darwin\n'
}

prepare_runtime() {
    if [ -n "${CORVID_RUNTIME_DIR:-}" ]; then return; fi
    unset CORVID_RUNTIME_DIR
    safe_home || exit 71
    boot=$(sysctl -n kern.bootsessionuuid) || exit 71
    case "$boot" in ''|*[!a-fA-F0-9-]*) exit 71 ;; esac
    [ "${#boot}" -eq 36 ] || exit 71
    # Keep the boot-scoped directory short enough for Unix socket paths.
    export CORVID_RUNTIME_DIR="$root/r-$(printf '%.16s' "$boot")"
}

verify_payload() {
    [ "$(wc -c < "$1")" -eq "$size" ] || return 1
    digest=$(shasum -a 256 < "$1") || return 1
    [ "${digest%% *}" = "$sha" ]
}

chmod_private() {
    chmod 700 "$1"
}

publish_binary() {
    { [ ! -d "$2" ] && ln -h "$1" "$2"; } 2>/dev/null
}
