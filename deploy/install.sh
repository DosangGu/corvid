#!/bin/sh
# Corvid's user-scoped installer. Re-running this script updates the installation.
set -eu
umask 077

repository=DosangGu/corvid
release_version=
product=tui
install_root=
explicit_root=false
bin_dir=
source_dir=
expected_hash=

fail() { printf 'corvid: %s\n' "$*" >&2; exit 1; }
usage() {
    echo 'Usage: install.sh [--version VERSION] [--product tui|desktop] [--install-root DIR] [--bin-dir DIR] [--source-dir DIR]'
}
while [ "$#" -gt 0 ]; do
    case "$1" in
        --help|-h) usage; exit 0 ;;
        --version|--product|--install-root|--bin-dir|--source-dir|--archive-sha256)
            [ "$#" -ge 2 ] || fail "Missing value for $1"
            option=$1; value=$2; shift 2
            case "$option" in
                --version) release_version=${value#v} ;;
                --product) product=$value ;;
                --install-root) install_root=$value; explicit_root=true ;;
                --bin-dir) bin_dir=$value ;;
                --source-dir) source_dir=$value ;;
                --archive-sha256) expected_hash=$value ;;
            esac ;;
        *) fail "Unknown option: $1" ;;
    esac
done
platform=$(uname -s)
case "$platform:$(uname -m):$product" in
    Linux:x86_64:tui) target=x86_64-unknown-linux-musl ;;
    Linux:x86_64:desktop) target=x86_64-unknown-linux-gnu ;;
    Linux:aarch64:tui|Linux:arm64:tui) target=aarch64-unknown-linux-musl ;;
    Linux:aarch64:desktop|Linux:arm64:desktop) target=aarch64-unknown-linux-gnu ;;
    Darwin:arm64:tui|Darwin:arm64:desktop) target=aarch64-apple-darwin ;;
    *) fail 'Supported platforms: Linux x86_64/ARM64 and macOS Apple Silicon; products: tui, desktop.' ;;
esac
hash_tool=sha256sum
if [ "$platform" = Darwin ]; then hash_tool=shasum; fi
for tool in tar "$hash_tool" mktemp awk sed grep; do command -v "$tool" >/dev/null || fail "Install $tool first"; done
verify() {
    if [ "$platform" = Darwin ]; then shasum -a 256 -c "$1" >/dev/null; else sha256sum --status -c "$1"; fi
}
replace_link() {
    if [ "$platform" = Darwin ]; then mv -fh "$1" "$2"; else mv -Tf -- "$1" "$2"; fi
}
payload=
if [ "$platform:$product" = Darwin:desktop ]; then payload=Corvid.app/Contents/MacOS/; fi
if [ -z "$source_dir" ]; then command -v curl >/dev/null || fail 'Install curl first'; fi
fetch() {
    if [ -n "$source_dir" ]; then
        cp -- "$source_dir/$1" "$2"
    else
        curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
            --connect-timeout 15 --max-time 300 --retry 2 --max-filesize 1073741824 \
            "$base/$1" --output "$2"
    fi
}
if [ -z "$release_version" ]; then
    [ -z "$source_dir" ] || fail '--source-dir requires --version'
    metadata=$(curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
        --connect-timeout 15 --max-time 30 --max-filesize 1048576 "https://api.github.com/repos/$repository/releases/latest")
    release_version=$(printf '%s' "$metadata" | sed -n 's/.*"tag_name":[[:space:]]*"v\([^"]*\)".*/\1/p')
fi
printf '%s\n' "$release_version" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?$' || fail 'Invalid release version'
base="https://github.com/$repository/releases/download/v$release_version"
default_root=${XDG_DATA_HOME:-$HOME/.local/share}/corvid/$product
if [ "$platform" = Darwin ]; then default_root="$HOME/Library/Application Support/Corvid/install/$product"; fi
install_root=${install_root:-$default_root}
bin_dir=${bin_dir:-$HOME/.local/bin}
for path in "$install_root" "$bin_dir"; do
    case "$path" in /*) ;; *) fail 'Installation paths must be absolute' ;; esac
    case "$path" in *'
'*) fail 'Installation paths cannot contain newlines' ;; esac
done
mkdir -p -- "$install_root" "$bin_dir"
install_root=$(cd -- "$install_root" && pwd -P)
bin_dir=$(cd -- "$bin_dir" && pwd -P)
[ ! -d "$install_root/.install-lock" ] || fail "Another installation is running. If it was interrupted, remove $install_root/.install-lock and retry."
lock_mode=none
if command -v flock >/dev/null 2>&1; then
    exec 9>"$install_root/.install-lock"
    flock -n 9 || fail "Another installation is running."
    lock_mode=fd
elif command -v perl >/dev/null 2>&1; then
    exec 9>"$install_root/.install-lock"
    perl -MFcntl=:flock -e 'open(my $f, ">&=", 9) or exit 1; flock($f, LOCK_EX|LOCK_NB) or exit 2;' || fail "Another installation is running."
    lock_mode=fd
elif command -v python3 >/dev/null 2>&1; then
    exec 9>"$install_root/.install-lock"
    python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)' || fail "Another installation is running."
    lock_mode=fd
else
    mkdir -- "$install_root/.install-lock" 2>/dev/null || fail "Another installation is running. If it was interrupted, remove $install_root/.install-lock and retry."
    lock_mode=dir
fi
stage=
cleanup() {
    if [ -n "$stage" ]; then rm -rf -- "$stage"; fi
    if [ "$lock_mode" = fd ]; then
        exec 9>&- 2>/dev/null || true
        lock_mode=none
    elif [ "$lock_mode" = dir ]; then
        rmdir -- "$install_root/.install-lock"
        lock_mode=none
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
if [ -n "${CORVID_EXPECT_CURRENT:-}" ]; then
    [ "$(readlink "$install_root/current")" = "versions/$CORVID_EXPECT_CURRENT" ] || fail 'The active version changed while preparing this update'
fi
stage=$(mktemp -d "$install_root/.stage.XXXXXXXX")
archive="corvid-$product-$release_version-$target.tar.gz"
fetch "$archive.sha256" "$stage/checksum"
digest=$(awk 'NR == 1 {print $1}' "$stage/checksum")
printf '%s\n' "$digest" | grep -Eq '^[0-9a-f]{64}$' || fail 'Invalid archive checksum'
[ -z "$expected_hash" ] || [ "$digest" = "$expected_hash" ] || fail 'Release manifest and archive checksum disagree'
fetch "$archive" "$stage/archive.tar.gz"
printf '%s  %s\n' "$digest" archive.tar.gz > "$stage/check"
(cd -- "$stage" && verify check) || fail 'Archive SHA-256 mismatch'
tar -tzf "$stage/archive.tar.gz" > "$stage/entries"
if grep -Eq '(^/|(^|/)\.\.(/|$))' "$stage/entries"; then fail 'Unsafe archive path'; fi
tar -tvzf "$stage/archive.tar.gz" > "$stage/types"
awk 'substr($0,1,1) != "-" && substr($0,1,1) != "d" {exit 1}' "$stage/types" || fail 'Archive links are not supported'
mkdir -- "$stage/package"
tar -xzf "$stage/archive.tar.gz" --no-same-owner --no-same-permissions -C "$stage/package"
(cd -- "$stage/package" && verify files.sha256) || fail 'Package file checksum mismatch'
field() { sed -n "s/.*\"$1\":[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$stage/package/package.json"; }
[ "$(field version)" = "$release_version" ] && [ "$(field product)" = "$product" ] && [ "$(field target)" = "$target" ] || fail 'Package metadata mismatch'
retirement=false
if grep -Eq '"update_protocol":[[:space:]]*1([[:space:]]*[,}]|[[:space:]]*$)' "$stage/package/package.json"; then
    retirement=true
fi
chmod 755 "$stage/package/${payload}corvid"
[ "$("$stage/package/${payload}corvid" --version)" = "corvid $release_version" ] || fail 'Executable version mismatch'
if [ "$product" = desktop ]; then
    chmod 755 "$stage/package/${payload}corvid-desktop"
    if [ "$platform" = Darwin ]; then
        codesign --verify --deep --strict "$stage/package/Corvid.app" || fail 'App signature mismatch'
    else
        if [ -f "$stage/package/plugins/agent-deck/corvid-agent-deck" ]; then
            chmod 755 "$stage/package/plugins/agent-deck/corvid-agent-deck"
        fi
        if [ -f "$stage/package/plugins/ai-agents/corvid-ai-agents" ]; then
            chmod 755 "$stage/package/plugins/ai-agents/corvid-ai-agents"
        fi
        for daemon in "$stage/package"/daemon/*-unknown-linux-musl/corvid; do
            chmod 755 "$daemon"
        done
    fi
fi
# Older in-app updaters already pass local verified assets. Their running app
# is the shell's parent, which lets the new installer identify the exact copy.
if [ "$platform:$product" = Darwin:desktop ] && ! "$explicit_root" &&
   [ -n "$source_dir" ] && [ -n "$expected_hash" ] &&
   grep -Eq '"macos_bundle_update":[[:space:]]*true([[:space:]]*[,}]|[[:space:]]*$)' "$stage/package/package.json"; then
    status=0
    "$stage/package/Corvid.app/Contents/MacOS/corvid" replace-macos-bundle --caller "$PPID" || status=$?
    case "$status" in
        0) exit 0 ;;
        3) ;; # A standalone installer has no packaged Corvid caller.
        *) exit "$status" ;;
    esac
fi
receipt="{\"schema_version\":1,\"product\":\"$product\"}"
if [ -f "$install_root/install.json" ]; then
    [ "$(cat "$install_root/install.json")" = "$receipt" ] || fail 'This directory belongs to another installation'
    [ "$(cat "$install_root/bin-dir")" = "$bin_dir" ] || fail 'Use the original --bin-dir for this installation'
else
    [ ! -e "$install_root/current" ] && [ ! -e "$install_root/versions" ] || fail 'Unrecognized installation directory'
fi
commands=corvid
if [ "$product" = desktop ]; then commands='corvid corvid-desktop'; fi
for name in $commands; do
    destination="$bin_dir/$name"
    if [ -e "$destination" ] || [ -L "$destination" ]; then
        [ -L "$destination" ] && [ "$(readlink "$destination")" = "$install_root/current/$payload$name" ] || fail "$destination is managed by another installation. Choose another --bin-dir."
    fi
done
mkdir -p -- "$install_root/versions"
destination="$install_root/versions/$release_version"
if [ -e "$destination" ]; then
    cmp "$destination/files.sha256" "$stage/package/files.sha256" >/dev/null || fail 'An installed version has different contents; refusing to replace it'
    (cd -- "$destination" && verify files.sha256) || fail 'The installed version is damaged; move it aside before reinstalling'
else
    mv -- "$stage/package" "$destination"
fi
printf '%s\n' "$receipt" > "$stage/install.json"
printf '%s\n' "$bin_dir" > "$stage/bin-dir"
mv -f -- "$stage/install.json" "$install_root/install.json"
mv -f -- "$stage/bin-dir" "$install_root/bin-dir"
managed_app=false
if [ "$platform:$product" = Darwin:desktop ] &&
   grep -Eq '"macos_managed_bundle":[[:space:]]*true([[:space:]]*[,}]|[[:space:]]*$)' "$destination/package.json"; then
    managed_app=true
    if [ -L "$install_root/macos-app" ]; then
        app=$(readlink "$install_root/macos-app")
    else
        applications="$install_root"
        if [ "$install_root" = "$default_root" ]; then applications="$HOME/Applications"; fi
        mkdir -p -- "$applications"
        applications=$(cd -- "$applications" && pwd -P)
        app="$applications/Corvid.app"
        if [ -e "$app" ] || [ -L "$app" ]; then
            if [ ! -L "$app" ] || [ "$(readlink "$app")" != "$install_root/current/Corvid.app" ]; then
                app="$install_root/Corvid.app"
                [ ! -e "$app" ] && [ ! -L "$app" ] || fail "Existing $app belongs to another installation"
            fi
        fi
    fi
    "$destination/${payload}corvid" publish-macos-desktop --root "$install_root" --app "$app"
fi
ln -s "versions/$release_version" "$stage/current"
if "$retirement"; then touch "$install_root/.retirement-$release_version.pending"; fi
replace_link "$stage/current" "$install_root/current"
for name in $commands; do
    if [ ! -L "$bin_dir/$name" ]; then ln -s "$install_root/current/$payload$name" "$bin_dir/$name"; fi
done
if [ "$product" = desktop ] && [ -f "$destination/install-desktop.sh" ]; then
    sh "$destination/install-desktop.sh" "$install_root"
fi
printf 'Installed Corvid %s (%s).\n' "$release_version" "$product"
if [ "$platform:$product" = Darwin:desktop ] && ! "$managed_app"; then
    # Explicit installation roots stay self-contained (CI and portable installs).
    applications="$install_root"
    if [ "$install_root" = "$default_root" ]; then applications="$HOME/Applications"; fi
    mkdir -p "$applications"
    app="$applications/Corvid.app"
    if [ ! -e "$app" ] && [ ! -L "$app" ]; then
        ln -s "$install_root/current/Corvid.app" "$app"
    elif [ ! -L "$app" ] || [ "$(readlink "$app")" != "$install_root/current/Corvid.app" ]; then
        printf 'Open the updated app at %s/current/Corvid.app. Existing %s was preserved.\n' "$install_root" "$app"
    fi
fi
if ! "$managed_app"; then
    printf 'CORVID_EXECUTABLE=%s/%scorvid\n' "$destination" "$payload"
fi
case ":$PATH:" in *":$bin_dir:"*) ;; *) printf 'Add %s to PATH to run Corvid.\n' "$bin_dir" ;; esac
trap - EXIT INT TERM
cleanup
if "$retirement"; then "$destination/${payload}corvid" finish-update; fi
