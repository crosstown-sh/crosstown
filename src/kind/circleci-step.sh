set +e
art="$HOME/xt-art"
mkdir -p "$art/files" "$HOME/xt-cache"
# CircleCI caps a parameter at 512 characters, so the spec comes in parts.
spec=""
for i in $(seq -w 0 63); do
	eval "spec=\$spec\${XT_SPEC_$i:-}"
done
(umask 077 && printf '%s' "$spec" | base64 -d >"$HOME/xt-spec.sh")
. "$HOME/xt-spec.sh"
rm -f "$HOME/xt-spec.sh"
(umask 077 && printf '%s' "$XT_SPEC_ENV" >"$HOME/xt.env")
set -a
. "$HOME/xt.env"
set +a
rm -f "$HOME/xt.env"
src="$HOME/src"
# With a cache, the command runs in a checkout kept in it, moved with git checkout:
# files that didn't change keep their times, so a build there stays warm.
if [ "${XT_SPEC_CACHE:-none}" != none ]; then
	kept="$HOME/xt-cache/src"
	{ [ -d "$kept/.git" ] || git init -q "$kept"; } &&
		git -C "$kept" fetch -q --no-tags --depth=1 "$src" HEAD &&
		git -C "$kept" checkout -q --force --detach FETCH_HEAD &&
		git -C "$kept" clean -q -ffd &&
		src="$kept"
fi
# The setup and the command stop at the run's limit (XT_SPEC_LIMIT seconds, then KILL
# 30 s later), so the most minutes the job can bill are known before it starts, as
# GitHub's job timeout bounds them there. timeout(1) signals its whole process group.
xt_body() {
	cd "$src" || exit 125
	if [ -n "$XT_SPEC_SETUP" ]; then
		export XT_ENV="$HOME/xt-setup.env"
		(umask 077 && : >"$XT_ENV")
		bash -c "$XT_SPEC_SETUP" || {
			rc=$?
			rm -f "$XT_ENV"
			echo "xt: setup failed with exit $rc"
			exit 125
		}
		set -a
		. "$XT_ENV"
		set +a
		rm -f "$XT_ENV"
		unset XT_ENV
	fi
	cd "$src/$XT_SPEC_DIR" || {
		echo "xt: the snapshot has no directory $XT_SPEC_DIR"
		exit 125
	}
	c=$XT_SPEC_COMMAND
	unset XT_SPEC_SETUP XT_SPEC_DIR XT_SPEC_COMMAND src
	exec bash -c "$c"
}
export -f xt_body
export src XT_SPEC_SETUP XT_SPEC_DIR XT_SPEC_COMMAND
if [ -n "${XT_SPEC_LIMIT:-}" ]; then
	timeout -k 30 "$XT_SPEC_LIMIT" bash -c xt_body </dev/null 2>&1 | tee "$art/log.txt"
	rc=${PIPESTATUS[0]}
	[ "$rc" = 124 ] && echo "xt: the run reached its limit of ${XT_SPEC_LIMIT} s" | tee -a "$art/log.txt"
else
	bash -c xt_body </dev/null 2>&1 | tee "$art/log.txt"
	rc=${PIPESTATUS[0]}
fi
if [ -n "$XT_SPEC_RESULTS" ]; then
	if (cd "$src/$XT_SPEC_DIR" && python3 -I -c {{COLLECT}} "$XT_SPEC_RESULTS" "$XT_RUN_ID" "$rc" "$art/results.zip"); then
		:
	else
		echo "xt: could not gather results (Python 3 is required)" >&2
	fi
fi
if [ -n "$XT_SPEC_FETCH" ] && cd "$src/$XT_SPEC_DIR" 2>/dev/null; then
	IFS='
'
	for p in $XT_SPEC_FETCH; do
		if [ -e "$p" ]; then
			mkdir -p "$art/files/$(dirname "$p")" && cp -R "$p" "$art/files/$p"
		else
			echo "xt: nothing matches $p" | tee -a "$art/log.txt"
		fi
	done
	unset IFS
fi
echo "$rc" >"$art/exit-code"
exit 0
