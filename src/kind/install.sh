# Install a single immutable helper. The first successful link wins. Concurrent
# installers verify that exact file, and never replace an existing version.
set -eu
umask 077
work=$1 repo=$2 sum=$3
mkdir -p "$work/run" "$work/helpers"
if [ -n "$repo" ]; then
    # Recovery pins the original helper without a checkout. Do not block
    # recovery or cancellation when the owner switches queue policy.
    if [ -e "$work/queue.toml" ] && [ "${6:-}" != queue ]; then
        echo "xt: this worker requires worker_queue = true" >&2
        exit 125
    fi
    # Multiple slots can arrive on an empty host together. Only the
    # creator initialises the shared repo. Its directory appears before
    # Git can receive a push, so other slots must await a usable repo.
    if [ ! -d "$repo" ]; then
        if mkdir "$repo" 2>/dev/null; then
            git init -q --bare "$repo"
        else
            [ -d "$repo" ] || { echo "xt: cannot create SSH repository" >&2; exit 125; }
        fi
    fi
    attempts=0
    until [ -f "$repo/config" ] && [ -f "$repo/HEAD" ] &&
        [ "$(git --git-dir="$repo" rev-parse --is-bare-repository 2>/dev/null)" = true ]; do
        attempts=$((attempts + 1))
        [ "$attempts" -lt 100 ] || { echo "xt: SSH repository is not ready" >&2; exit 125; }
        sleep 0.1
    done
fi
path=$work/helpers/$sum.$4
verify() {
    [ -f "$1" ] && [ ! -L "$1" ] || return 1
    if command -v sha256sum >/dev/null; then
        actual=$(sha256sum <"$1") || return 1
    else
        actual=$(shasum -a 256 <"$1") || return 1
    fi
    [ "${actual%% *}" = "$sum" ]
}
if [ "$5" = check ] && [ ! -e "$path" ]; then
    printf missing
    exit 0
fi
if [ ! -e "$path" ]; then
    tmp=$(mktemp "$work/helpers/upload.XXXXXXXX")
    trap 'rm -f "$tmp"' EXIT
    cat >"$tmp"
    verify "$tmp" || exit 125
    chmod 500 "$tmp"
    ln "$tmp" "$path" 2>/dev/null || [ -f "$path" ]
else
    cat >/dev/null
fi
verify "$path" || { echo "xt: SSH helper checksum mismatch" >&2; exit 125; }

# A foreign build could not run during release verification on the client.
# Exercise the exact uploaded helper on this host before receiving source.
if [ -n "${7:-}" ]; then
    [ "$("$path" "$7" version "$work" </dev/null)" = "$sum" ] || {
        echo "xt: native worker failed protocol or digest check" >&2
        exit 125
    }
fi
