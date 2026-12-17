set +e
out="$RUNNER_TEMP/xt-out"
mkdir -p "$GITHUB_WORKSPACE/xt-cache" "$out"
src="$GITHUB_WORKSPACE/src"
# With a cache, the command runs in a checkout kept in it, moved with git checkout:
# files that didn't change keep their times, so a build there stays warm.
if [ "${XT_SPEC_CACHE:-none}" != none ]; then
	kept="$GITHUB_WORKSPACE/xt-cache/src"
	{ [ -d "$kept/.git" ] || git init -q "$kept"; } &&
		git -C "$kept" fetch -q --no-tags --depth=1 "$src" HEAD &&
		git -C "$kept" checkout -q --force --detach FETCH_HEAD &&
		git -C "$kept" clean -q -ffd &&
		src="$kept"
fi
(umask 077 && printf '%s' "$XT_SPEC_ENV" >"$RUNNER_TEMP/xt.env")
set -a
. "$RUNNER_TEMP/xt.env"
set +a
rm -f "$RUNNER_TEMP/xt.env"
# Files an earlier run kept (--input) go where they were, in the command's directory.
if [ -d "$RUNNER_TEMP/xt-in" ]; then
	mkdir -p "$src/$XT_SPEC_DIR" &&
		{ cp -Rl "$RUNNER_TEMP/xt-in/." "$src/$XT_SPEC_DIR/" 2>/dev/null || cp -R "$RUNNER_TEMP/xt-in/." "$src/$XT_SPEC_DIR/"; } &&
		rm -rf "$RUNNER_TEMP/xt-in" &&
		echo "xt: the earlier run's kept files are in place"
fi
token="xt-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
echo "::stop-commands::$token"
nonce="$XT_SPEC_NONCE"
unset XT_SPEC_NONCE
echo "xt-begin $nonce"
(
	cd "$src" || exit 125
	if [ -n "$XT_SPEC_SETUP" ]; then
		export XT_ENV="$RUNNER_TEMP/xt-setup.env"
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
	exec bash -c "$XT_SPEC_COMMAND"
) </dev/null 2>&1
rc=$?
if [ -n "$XT_SPEC_RESULTS" ]; then
	mkdir -p "$RUNNER_TEMP/xt-results"
	if (cd "$src/$XT_SPEC_DIR" && python3 -I -c {{COLLECT}} "$XT_SPEC_RESULTS" "$XT_RUN_ID" "$rc" "$RUNNER_TEMP/xt-results/results.zip"); then
		echo "results=yes" >>"$GITHUB_OUTPUT"
	else
		echo "xt: could not gather results (Python 3 is required)" >&2
	fi
fi
if [ -n "$XT_SPEC_FETCH" ] && cd "$src/$XT_SPEC_DIR" 2>/dev/null; then
	found=0
	IFS='
'
	for p in $XT_SPEC_FETCH; do
		if [ -e "$p" ]; then
			mkdir -p "$out/$(dirname "$p")" && cp -R "$p" "$out/$p" && found=1
		else
			echo "xt: nothing matches $p"
		fi
	done
	unset IFS
	[ "$found" = 1 ] && echo "fetched=yes" >>"$GITHUB_OUTPUT"
fi
# Files for a later run (--keep), only from a command that succeeded. Moved, not
# copied: they may be large, and nothing here needs them after.
if [ "$rc" = 0 ] && [ -n "${XT_SPEC_KEEP:-}" ] && cd "$src/$XT_SPEC_DIR" 2>/dev/null; then
	keep="$RUNNER_TEMP/xt-keep"
	any=0
	IFS='
'
	for p in $XT_SPEC_KEEP; do
		if [ -e "$p" ]; then
			mkdir -p "$keep/$(dirname "$p")" && mv "$p" "$keep/$p" && any=1
		else
			echo "xt: nothing to keep at $p"
		fi
	done
	unset IFS
	[ "$any" = 1 ] && echo "kept=yes" >>"$GITHUB_OUTPUT"
fi
printf '\nxt-exit %s %s\n' "$nonce" "$rc"
echo "::$token::"
exit 0
