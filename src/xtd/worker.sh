# xtd holds the slot from before checkout through process group cleanup.
IFS= read -r gate && [ "$gate" = go ] || exit 125
# In offer mode only the readiness frame may reach the client before launch.
if [ -n "$7" ]; then
    exec 8<&0 9>&1 7>&2 >/dev/null 2>/dev/null
fi
if [ -n "${11}" ]; then exec <&1; else exec </dev/null; fi
set -u
repo=$1 slot=$2 commit=$3 run=$4 rel=$5 private=$6
src=$slot/src
mkdir -p "$slot" || exit 125
if [ "$8" = machine ]; then
    # Keep machine-owned files out of the disposable Git checkout.
    src=$slot/machine
    [ ! -L "$src" ] && mkdir -p "$src" || exit 125
    if [ -n "${10}" ]; then printf '%s none' "${10}" > "$9" || exit 125; fi
elif [ "$8" = reuse ]; then
    [ -e "$src/.git" ] || { echo "xt: no lease checkout, use --sync" >&2; exit 125; }
else
    if [ -n "${10}" ]; then : > "$9" || exit 125; fi
    if [ -e "$src/.git" ]; then
        git -C "$src" checkout -q --force --detach "$commit" && git -C "$src" clean -q -ffd
    else
        rm -rf "$src" && git --git-dir="$repo" worktree prune &&
            git --git-dir="$repo" worktree add -q --detach "$src" "$commit"
    fi || {
        echo "xt: couldn't check out the snapshot" >&2
        exit 125
    }
    git --git-dir="$repo" update-ref refs/heads/xt/base "$commit" || exit 125
    git --git-dir="$repo" update-ref -d "refs/heads/xt/$run" "$commit" || exit 125
    if [ -n "${10}" ]; then printf '%s %s' "${10}" "$commit" > "$9" || exit 125; fi
fi
cd "$src" || exit 125
set -a
. "$6/env" || exit 125
set +a
rm -f "$6/env"
if [ -s "$6/setup" ]; then
    export XT_ENV="$6/setup-env"
    bash "$6/setup" 8<&- 9>&- 7>&- || {
        echo "xt: setup failed with exit $?" >&2
        exit 125
    }
    set -a
    . "$6/setup-env" || exit 125
    set +a
    rm -f "$6/setup-env"
    unset XT_ENV
fi
cd "$5" || { echo "xt: the snapshot has no directory $5" >&2; exit 125; }
if [ -n "$7" ]; then
    type -P -- "$7" >/dev/null || exit 125
    printf 'ready %s\n' "$4" >&9 || exit 125
    IFS= read -r gate <&8 && [ "$gate" = launch ] || exit 125
    exec >&9 2>&7 9>&- 7>&- 8<&-
fi
exec bash "$6/command"
