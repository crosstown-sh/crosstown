#!/bin/sh
# Make the public repository's single-commit tree from this checkout's HEAD.
#
#   sh scripts/publish-tree.sh --check  scan HEAD against the denylist and stop
#   sh scripts/publish-tree.sh OUT_DIR  scan, then export HEAD into OUT_DIR and
#                                       commit it as the only commit on main
#
# It refuses if the working tree has uncommitted or untracked changes, or if
# anything in HEAD matches the denylist below. OUT_DIR must not exist. The new
# commit's tree is checked against HEAD's, so what's published is exactly what
# was scanned. It never pushes: it prints the push command for you to run.
#
# The denylist comes from the publication audit. Brackets in the
# patterns, such as bo[x]3, keep this file from matching itself.
set -eu

remote=git@github.com:crosstown-sh/crosstown.git
repo=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
export LC_ALL=C

usage() {
    echo "usage: $0 --check | OUT_DIR" >&2
    exit 2
}
[ $# -eq 1 ] || usage
case $1 in
    --check) out= ;;
    -*) usage ;;
    *) out=$1 ;;
esac

git -C "$repo" rev-parse --verify --quiet HEAD >/dev/null || { echo "No commit to publish in $repo" >&2; exit 1; }
dirty=$(git -C "$repo" status --porcelain --untracked-files=normal)
if [ -n "$dirty" ]; then
    echo "Refusing: the working tree has uncommitted or untracked changes. Commit or remove them first:" >&2
    printf '%s\n' "$dirty" | sed 's/^/  /' >&2
    exit 1
fi
head=$(git -C "$repo" rev-parse HEAD)
short=$(git -C "$repo" rev-parse --short=12 HEAD)
found=0

# rule NAME ERE [SKIP_PATHS_ERE [SKIP_MATCH_ERE]]
# Reports path:line for each match in HEAD, never the matched text.
rule() {
    hits=$(git -C "$repo" grep -I -n -o -E --no-color -e "$2" "$head" -- 2>/dev/null | sed "s/^$head://" || true)
    if [ -n "${3:-}" ] && [ -n "$hits" ]; then
        hits=$(printf '%s\n' "$hits" | grep -vE "^($3):" || true)
    fi
    if [ -n "${4:-}" ] && [ -n "$hits" ]; then
        hits=$(printf '%s\n' "$hits" | grep -vE "^[^:]+:[0-9]+:($4)\$" || true)
    fi
    if [ -n "$hits" ]; then
        printf '%s\n' "$hits" | cut -d: -f1,2 | sort -u | sed "s/^/  $1: /" >&2
        found=1
    fi
}

# Secrets. The skipped files hold disposable test keys and the vendors'
# published examples, reviewed in the audit.
rule private-key '-----BEGIN [A-Z ]*PRIVATE KEY( BLOCK)?-----' \
    'tests/data/oci-test-key\.pem|scripts/release-key\.py|src/external/driver/aws\.rs|src/kind/oci_sign\.rs'
rule aws-access-key '(AKIA|ASIA)[A-Z0-9]{16}' '' 'AKIAIOSFODNN7EXAMPLE|AKIAOTHERKEY[0-9]+'
rule github-token 'gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{40,}'
rule slack-token 'xox[abprs]-[A-Za-z0-9-]{10,}|hooks\.slack\.com/services/[A-Za-z0-9/]+'
rule api-key 'sk-ant-[A-Za-z0-9_-]{20,}|[rs]k_live_[A-Za-z0-9]{10,}|AIza[0-9A-Za-z_-]{35}|tskey-[a-z]+-[A-Za-z0-9-]{10,}|npm_[A-Za-z0-9]{36}|do[por]_v1_[a-f0-9]{64}|lin_(api|oauth)_[A-Za-z0-9]{20,}|CCIPAT_[A-Za-z0-9_]{10,}|AGE-SECRET-KEY-1[0-9A-Z]{20,}'
rule jwt 'eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{5,}'
rule signed-url 'X-Amz-Signature=[0-9a-f]{64}|X-Goog-Signature=[0-9a-f]{20,}|[?&]sig=[A-Za-z0-9%]{16,}'
rule oracle-ocid 'ocid1\.[a-z0-9]+\.oc[0-9]\.[a-z0-9-]*\.[a-z0-9]{40,}' 'src/kind/oci_sign\.rs'

# Infrastructure and personal paths.
rule tailnet-host '[A-Za-z0-9.-]*\.ts\.net' '' '[A-Za-z0-9.-]*example\.ts\.net'
rule user-path '/Users/[A-Za-z0-9._-]+' '' '/Users/(me|u|ci|runner|you|name|Shared)'
rule home-path '/home/[A-Za-z0-9._-]+' '' '/home/(me|x|ci|builder|pilot|crosstown|fixture|runner|user|ubuntu|opc|ec2-user)'

# Internal project names, tickets and pilot machines.
rule internal-name '[Cc][Pp]12[Rr]|[Ff]([Oo]|ó|Ó)[Ii][Rr]|_platform-ki[t]|bo[x]3|[Dd]emesn[e]|mattblai[r]'
rule ticket 'TT[S]-[0-9]+|linear\.ap[p]/'

# Files that should never be published.
names=$(git -C "$repo" ls-tree -r --name-only "$head" |
    grep -E '(^|/)(\.env(\..*)?|id_(rsa|ecdsa|ed25519)(\.pub)?|[^/]*\.(p12|p8|pfx|key|keystore|jks|mobileprovision|pem))$|^\.circleci/info\.yml$' |
    grep -vE '^tests/data/oci-test-key\.pem$' || true)
if [ -n "$names" ]; then
    printf '%s\n' "$names" | sed 's/^/  file: /' >&2
    found=1
fi

if [ "$found" -ne 0 ]; then
    echo "Refusing: HEAD $short matches the publication denylist above." >&2
    exit 1
fi
echo "HEAD $short passes the publication denylist."
[ -n "$out" ] || exit 0

if [ -e "$out" ]; then
    echo "Refusing: $out already exists. Name a new directory." >&2
    exit 1
fi
mkdir -p -- "$out"
out=$(CDPATH='' cd -- "$out" && pwd)
cleanup() { rm -rf -- "$out"; }
trap cleanup EXIT
if git -C "$out" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    echo "Refusing: $out is inside a Git working tree. Choose a directory outside any repository." >&2
    exit 1
fi

git -C "$repo" archive --format=tar "$head" | tar -x -f - -C "$out"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$out/Cargo.toml" | head -n 1)
git -C "$out" init -q -b main
git -C "$out" add -A
git -C "$out" -c core.hooksPath=/dev/null commit -q --no-verify -m "Crosstown ${version:-release}"
if [ "$(git -C "$out" rev-parse 'HEAD^{tree}')" != "$(git -C "$repo" rev-parse "$head^{tree}")" ]; then
    echo "Refusing: the exported tree differs from HEAD's. Check .gitattributes for export rules." >&2
    exit 1
fi
trap - EXIT

echo "Made $out: one commit on main, $(git -C "$out" ls-files | wc -l | tr -d ' ') files, same tree as HEAD."
git -C "$out" log --format='Author: %an <%ae>%nMessage: %s' -1
echo "Nothing has been pushed. Check the commit, then push it yourself:"
echo "  git -C '$out' remote add origin $remote"
echo "  git -C '$out' push -u origin main"
