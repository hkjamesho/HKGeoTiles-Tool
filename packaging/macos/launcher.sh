#!/bin/sh
set -u

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
BIN="$HERE/hkgeotiles"
URL="http://127.0.0.1:8765/"
LOG_DIR="$HOME/Library/Logs/HKGeotiles Tool"
LOG="$LOG_DIR/launch.log"
mkdir -p "$LOG_DIR"

# Reuse a healthy server from an earlier launch instead of showing a port error.
if /usr/bin/curl -fsS --max-time 2 "$URL" >/dev/null 2>&1; then
  /usr/bin/open "$URL"
  exit 0
fi

"$BIN" >"$LOG" 2>&1 &
PID=$!

# Wait briefly for the server rather than silently returning to Finder.
i=0
while [ "$i" -lt 50 ]; do
  if /usr/bin/curl -fsS --max-time 1 "$URL" >/dev/null 2>&1; then
    /usr/bin/open "$URL"
    exit 0
  fi
  if ! /bin/kill -0 "$PID" 2>/dev/null; then
    wait "$PID"
    STATUS=$?
    if [ "$STATUS" -eq 0 ]; then STATUS=1; fi
    DETAILS=$(/usr/bin/tail -c 3500 "$LOG")
    /usr/bin/osascript - "$DETAILS" <<'APPLESCRIPT'
on run argv
  display dialog "HKGeotiles Tool could not start. See ~/Library/Logs/HKGeotiles Tool/launch.log for details." & return & return & item 1 of argv buttons {"OK"} default button "OK" with icon stop with title "HKGeotiles Tool"
end run
APPLESCRIPT
    exit "$STATUS"
  fi
  /bin/sleep 0.1
  i=$((i + 1))
done

# If a previous server answered late, keep the existing process and still give feedback.
if /usr/bin/curl -fsS --max-time 2 "$URL" >/dev/null 2>&1; then
  /usr/bin/open "$URL"
  exit 0
fi

/usr/bin/osascript - "$LOG" <<'APPLESCRIPT'
on run argv
  display dialog "HKGeotiles Tool is taking longer than expected to start. Check the server log at:" & return & item 1 of argv buttons {"OK"} default button "OK" with icon caution with title "HKGeotiles Tool"
end run
APPLESCRIPT
exit 1
