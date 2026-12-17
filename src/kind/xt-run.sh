#!/usr/bin/env bash
# The far side of an xt ssh target; xt installs it in the target's work dir.
#
#   run    <work_dir> <workspace> <slot> <run> <commit> <dir> <setup> <command>
#          (the run's environment arrives on stdin)
#   cancel <work_dir> <workspace> <slot> <run>
#   status <work_dir> <workspace> <slot> <run>
#   fetch  <dir> <pattern>...   (a tar of the matching files on stdout)
#
# A slot runs one thing at a time, whatever its workspace, so its state is
# run/<slot>.*: the run in it, its process group, its exit.
set -u

say() { printf 'xt: %s\n' "$*" >&2; }

alive() { [ -n "${1:-}" ] && kill -0 -- "-$1" 2>/dev/null; }

# End a process group: TERM, then KILL to whatever is left after a grace period
# in seconds. Returns once the group is gone.
end_group() {
	alive "$1" || return 0
	kill -TERM -- "-$1" 2>/dev/null
	local i=0
	while alive "$1" && [ "$i" -lt $(($2 * 5)) ]; do
		sleep 0.2
		i=$((i + 1))
	done
	if alive "$1"; then
		kill -KILL -- "-$1" 2>/dev/null
		i=0
		while alive "$1" && [ "$i" -lt 10 ]; do
			sleep 0.2
			i=$((i + 1))
		done
	fi
	return 0
}

new_session() {
	if command -v setsid >/dev/null 2>&1; then
		setsid -w "$@"
	else
		perl -MPOSIX -e 'POSIX::setsid() or die "setsid: $!\n"; exec @ARGV or die "exec: $!\n"' "$@"
	fi
}

mode=${1:-}
shift || true

case "$mode" in
run)
	W=$1 WS=$2 N=$3 RUN=$4 COMMIT=$5 DIR=$6 SETUP=$7 LINE=$8
	REPO="$W/$WS.git" SLOT="$W/$WS/s$N"
	SRC="$SLOT/src" F="$W/run/$N" CANCEL="$W/run/cancel-$RUN"
	mkdir -p "$W/run" "$SLOT" || exit 125
	chmod 700 "$W/run"
	# Only a complete frame authorizes launch. EOF from a dead client is
	# never permission to source a partially transferred environment.
	IFS= read -r -d '' environment || exit 125
	private="$W/run/private-$RUN"
	(umask 077 && mkdir "$private") || exit 125
	forget() {
		rm -f "$private/env" "$private/setup-env"
		rmdir "$private" 2>/dev/null || [ ! -d "$private" ]
	}
	trap forget EXIT
	(umask 077 && printf %s "$environment" >"$private/env") || exit 125
	unset environment
	old=$(cat "$F.pgid" 2>/dev/null)
	if alive "$old"; then
		was=$(cat "$F.run" 2>/dev/null)
		printf '%s slot %s: %s ended by %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$N" "${was:-unknown}" "$RUN" >>"$W/run/takeovers.log"
		say "slot $N still had run ${was:-unknown}; ending it"
		end_group "$old" 5
	fi
	printf '%s\n' "$RUN" >"$F.run"
	: >"$F.pgid"
	rm -f "$F.exit"
	find "$W/run" -name 'cancel-*' -mtime +1 -delete 2>/dev/null
	if [ -e "$SRC/.git" ]; then
		git -C "$SRC" checkout -q --force --detach "$COMMIT" && git -C "$SRC" clean -q -ffd
	else
		rm -rf "$SRC" && git --git-dir="$REPO" worktree prune &&
			git --git-dir="$REPO" worktree add -q --detach "$SRC" "$COMMIT"
	fi || {
		say "couldn't check out the snapshot in slot $N"
		exit 125
	}
	git --git-dir="$REPO" update-ref refs/heads/xt/base "$COMMIT"
	git --git-dir="$REPO" update-ref -d "refs/heads/xt/$RUN" 2>/dev/null
	new_session bash "$0" inner "$F" "$SRC" "$DIR" "$SETUP" "$LINE" "$CANCEL" "$private" </dev/null &
	wait "$!"
	rc=$?
	# Whatever the command left running in its group goes with it.
	pg=$(cat "$F.pgid" 2>/dev/null)
	[ -n "$pg" ] && end_group "$pg" 5
	forget || exit 125
	trap - EXIT
	printf '%s %s\n' "$RUN" "$rc" >"$F.exit"
	: >"$F.pgid"
	rm -f "$CANCEL"
	exit "$rc"
	;;
inner)
	F=$1 SRC=$2 DIR=$3 SETUP=$4 LINE=$5 CANCEL=$6 private=$7
	echo $$ >"$F.pgid"
	# A cancel that came before this run could be stopped: it never starts.
	[ -e "$CANCEL" ] && exit 130
	set -a
	. "$private/env" || exit 125
	set +a
	rm -f "$private/env"
	cd "$SRC" || exit 125
	if [ -n "$SETUP" ]; then
		# setup passes variables on to the command by appending NAME=value lines to $XT_ENV.
		export XT_ENV="$private/setup-env"
		(umask 077 && : >"$XT_ENV")
		bash -c "$SETUP" || {
			rc=$?
			rm -f "$XT_ENV"
			say "setup failed with exit $rc"
			exit 125
		}
		set -a
		. "$XT_ENV"
		set +a
		rm -f "$XT_ENV"
		unset XT_ENV
	fi
	cd "$SRC/$DIR" || {
		say "the snapshot has no directory $DIR"
		exit 125
	}
	exec bash -c "$LINE"
	;;
cancel)
	W=$1 N=$3 RUN=$4 F="$1/run/$3"
	mkdir -p "$W/run"
	# Lasting: a run that hasn't started its command yet sees it and doesn't.
	: >"$W/run/cancel-$RUN"
	[ "$(cat "$F.run" 2>/dev/null)" = "$RUN" ] || exit 0
	i=0
	pg=$(cat "$F.pgid" 2>/dev/null)
	while [ -z "$pg" ] && [ ! -e "$F.exit" ] && [ "$i" -lt 100 ]; do
		sleep 0.1
		pg=$(cat "$F.pgid" 2>/dev/null)
		i=$((i + 1))
	done
	[ -n "$pg" ] && end_group "$pg" 10
	# Done when the run has recorded its end.
	i=0
	while ! grep -q "^$RUN " "$F.exit" 2>/dev/null && [ "$i" -lt 150 ]; do
		sleep 0.1
		i=$((i + 1))
	done
	grep -q "^$RUN " "$F.exit" 2>/dev/null || exit 125
	[ ! -d "$W/run/private-$RUN" ] || exit 125
	alive "$pg" && exit 125
	exit 0
	;;
status)
	RUN=$4 F="$1/run/$3"
	if read -r r c <"$F.exit" 2>/dev/null && [ "$r" = "$RUN" ]; then
		echo "exit $c"
	elif [ "$(cat "$F.run" 2>/dev/null)" = "$RUN" ] && alive "$(cat "$F.pgid" 2>/dev/null)"; then
		echo running
	else
		echo unknown
	fi
	;;
fetch)
	cd "$1" || exit 125
	shift
	list=$(mktemp) || exit 125
	# No field splitting, only the glob: each pattern stays one word.
	IFS=''
	for p in "$@"; do
		found=0
		for f in $p; do
			if [ -e "$f" ] || [ -L "$f" ]; then
				# NUL-separated, and ./ first so no name reads as an option.
				printf './%s\0' "$f"
				found=1
			fi
		done
		[ "$found" = 1 ] || say "nothing matches $p"
	done >"$list"
	unset IFS
	if tar --version 2>/dev/null | grep -q 'GNU tar'; then
		tar --null --verbatim-files-from -cf - -T "$list"
	else
		tar --null -cf - -T "$list"
	fi
	rc=$?
	rm -f "$list"
	exit "$rc"
	;;
*)
	say "xt-run.sh: unknown mode ${mode:-(none)}"
	exit 125
	;;
esac
