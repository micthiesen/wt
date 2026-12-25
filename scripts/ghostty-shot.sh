#!/usr/bin/env bash
# ghostty-shot.sh: screenshot a tui-test.sh probe as it looks in real Ghostty,
# without taking the person's focus.
#
#   scripts/ghostty-shot.sh <probe> <out.png> [cols] [rows]
#
# A tmux text capture cannot show glyph width or colour, so TUI changes are
# looked at in Ghostty (AGENTS.md). This opens a background Ghostty window
# with the person's own config (font, theme, padding) at cols x rows cells,
# attached to the probe's tmux session, captures that window alone by its
# window id (screencapture -l), and closes only the window it opened. It
# never takes focus: a guard hands focus straight back to whatever was
# frontmost whenever the new Ghostty process is. Start the probe first, at the same size:
#
#   scripts/fixture.sh probe shot 150 45
#   scripts/tui-test.sh keys shot j j          # put it in the state to show
#   scripts/ghostty-shot.sh shot /tmp/board.png 150 45
#
# Needs macOS, Ghostty in /Applications, swift (Xcode command line tools),
# and Screen Recording and Accessibility permission for the calling
# terminal. A locked screen captures nothing: the script exits 1 and says
# so; `scripts/tui-test.sh snap-color` is the weaker fallback.
set -euo pipefail

probe="${1:?usage: ghostty-shot.sh <probe> <out.png> [cols] [rows]}"
out="${2:?usage: ghostty-shot.sh <probe> <out.png> [cols] [rows]}"
cols="${3:-150}" rows="${4:-45}"
SOCK=wt-tui-test
APP=/Applications/Ghostty.app
[ -d "$APP" ] || { echo "Ghostty is not installed at $APP" >&2; exit 1; }
tmux -L "$SOCK" has-session -t "$probe" 2>/dev/null \
  || { echo "no probe named $probe: start one with scripts/fixture.sh probe $probe $cols $rows" >&2; exit 1; }
# The probe's status line would take a row the board has at that size.
tmux -L "$SOCK" set -t "$probe" status off >/dev/null

work="$(mktemp -d "${TMPDIR:-/tmp}/ghostty-shot.XXXXXX")"
ghostty_pid=""
guard_pid=""
cleanup() {
  touch "$work/stop"
  [ -n "$ghostty_pid" ] && kill "$ghostty_pid" 2>/dev/null || true
  [ -n "$guard_pid" ] && kill "$guard_pid" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

cat > "$work/attach.sh" <<ATTACH
#!/bin/sh
unset TMUX
exec tmux -L $SOCK attach -t $probe
ATTACH
chmod +x "$work/attach.sh"

# Hands focus back to the app that had it whenever a Ghostty process this
# script started is frontmost, until told to stop.
cat > "$work/guard.js" <<'GUARD'
function run(argv) {
  const events = Application('System Events')
  const front0 = Number(argv[0])
  const existing = String(argv[1] || '').split(',').filter(Boolean).map(Number)
  const stop = argv[2]
  const app = Application.currentApplication()
  app.includeStandardAdditions = true
  const deadline = Date.now() + 30000
  while (Date.now() < deadline) {
    try { app.doShellScript('test -e ' + stop); return 'stopped' } catch (error) {}
    try {
      const front = events.processes.whose({ frontmost: true })()[0]
      const pid = front ? front.unixId() : 0
      if (front && pid !== front0 && front.name().toLowerCase() === 'ghostty' && existing.indexOf(pid) < 0) {
        events.processes.whose({ unixId: front0 })()[0].frontmost = true
      }
    } catch (error) {}
    delay(0.05)
  }
  return 'timed out'
}
GUARD

cat > "$work/windows.swift" <<'SWIFT'
import CoreGraphics
let list = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as! [[String: Any]]
for window in list {
  let owner = window[kCGWindowOwnerPID as String] as? Int ?? 0
  let number = window[kCGWindowNumber as String] as? Int ?? 0
  let layer = window[kCGWindowLayer as String] as? Int ?? -1
  let bounds = window[kCGWindowBounds as String] as? [String: Any] ?? [:]
  let height = bounds["Height"] as? Double ?? 0
  // Ghostty also has a blank window without a title that is never shown.
  let titled = window[kCGWindowName as String] as? String == "wt-ghostty-shot"
  if layer == 0 && height > 100 && titled { print(owner, number) }
}
SWIFT

cat > "$work/locked.swift" <<'SWIFT'
import CoreGraphics
let session = CGSessionCopyCurrentDictionary() as? [String: Any] ?? [:]
print((session["CGSSessionScreenIsLocked"] as? Bool ?? false) ? "locked" : "unlocked")
SWIFT
if [ "$(swift "$work/locked.swift")" = locked ]; then
  echo "the screen is locked, so there is nothing to capture; use scripts/tui-test.sh snap-color $probe for now" >&2
  exit 1
fi

front="$(osascript -l JavaScript -e "Application('System Events').processes.whose({frontmost: true})()[0].unixId()")"
before="$(pgrep -x ghostty | paste -sd, - || true)"
osascript -l JavaScript "$work/guard.js" "$front" "$before" "$work/stop" >/dev/null 2>&1 &
guard_pid=$!

# Started as its own process rather than through `open`: a Ghostty that
# LaunchServices starts in the background (`open -g`) opens no window.
"$APP/Contents/MacOS/ghostty" \
  --window-width="$cols" --window-height="$rows" \
  --window-save-state=never --confirm-close-surface=false \
  --quit-after-last-window-closed=true --title="wt-ghostty-shot" \
  -e "$work/attach.sh" >/dev/null 2>&1 &

# The new Ghostty process, then its window once the board has drawn.
for _ in $(seq 1 50); do
  ghostty_pid="$(pgrep -x ghostty | grep -vxF -f <(tr , '\n' <<<"$before") | head -1 || true)"
  [ -n "$ghostty_pid" ] && break
  sleep 0.2
done
[ -n "$ghostty_pid" ] || { echo "Ghostty did not start" >&2; exit 1; }
window=""
for _ in $(seq 1 50); do
  window="$(swift "$work/windows.swift" | awk -v pid="$ghostty_pid" '$1 == pid { print $2; exit }')"
  [ -n "$window" ] && break
  sleep 0.2
done
[ -n "$window" ] || { echo "no Ghostty window appeared" >&2; exit 1; }
sleep "${GHOSTTY_SHOT_SETTLE:-2}"

mkdir -p "$(dirname "$out")"
rm -f "$out"
if ! screencapture -x -o -l "$window" "$out" || [ ! -s "$out" ]; then
  echo "screencapture failed: the screen may be locked, or the terminal lacks Screen Recording permission" >&2
  exit 1
fi
echo "$out"
