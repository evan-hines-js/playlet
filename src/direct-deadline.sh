# Fixed argv wrapper for operator-provided GNU/Linux service images.
set -eu
nanoseconds=$(/bin/date +%s%N)
case "$nanoseconds" in *[!0-9]*|"") exit 125 ;; esac
remaining=$(($1 - ${nanoseconds%??????}))
[ "$remaining" -gt 0 ] || exit 124
shift
exec /usr/bin/timeout --signal=KILL "$(printf '%d.%03d' "$((remaining / 1000))" "$((remaining % 1000))")" "$@"
