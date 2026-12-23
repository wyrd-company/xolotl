#!/usr/bin/env bash
# Record the Web UI product demo (docs/user/assets/demo.gif) using docs/web-ui-demo.sh,
# agent-browser, and ffmpeg. Usage:
#
#   docs/web-ui-demo.sh docs/web-ui-demo-record.sh docs/user/assets/demo.gif
set -euo pipefail

: "${XOLOTL_DEMO_URL:?Start this script with docs/web-ui-demo.sh}"
output=${1:?Pass the output GIF path}
mkdir -p -- "$(dirname -- "$output")"
output_dir=$(cd -- "$(dirname -- "$output")" && pwd)
output_path="$output_dir/$(basename -- "$output")"

scratch=$(mktemp -d /tmp/xolotl-demo-record.XXXXXX)
export AGENT_BROWSER_SOCKET_DIR="$scratch/sock"
mkdir -p "$AGENT_BROWSER_SOCKET_DIR"
export AGENT_BROWSER_DEFAULT_TIMEOUT=15000
session="xolotl-demo-rec-${scratch##*.}"

browser() {
  agent-browser --session "$session" "$@"
}
cleanup() {
  browser close >/dev/null 2>&1 || true
  rm -rf -- "$scratch"
}
trap cleanup EXIT

click() {
  browser find role "$1" click --name "$2" --exact
}
choose() {
  click combobox "$1"
  click option "$2"
  browser wait '[role="listbox"]' --state detached
}
pause() {
  sleep "$1"
}

if [[ -n ${XOLOTL_CAPTURE_CDP_PORT:-} ]]; then
  browser connect "$XOLOTL_CAPTURE_CDP_PORT"
fi

browser open "$XOLOTL_DEMO_URL/"
browser set viewport 1280 760
browser set media light reduced-motion
browser wait --text 'Sign in with your identity provider'

webm="$scratch/demo.webm"
browser record start "$webm"
pause 1.0

# 1. Sign in to the web UI
click link 'Sign in'
browser wait --text 'Reload from OpenBao'
click button 'Light theme'
pause 1.6

# 2. Inspect synthetic subscription and provider accounts
click link 'Accounts'
browser wait --text 'Team subscription'
pause 1.8

# 3. Create a policy (wait for Policies redirect to #/policies/devcontainer before clicking New policy)
click link 'Policies'
browser wait --fn 'window.location.hash.startsWith("#/policies/") && window.location.hash !== "#/policies/" && document.querySelector("a[href=\"#/policies/+new\"]") !== null'
click link 'New policy'
browser wait '#p-name:enabled'
browser find label Name fill build-agents --exact
browser find label Description fill 'Build and test the project' --exact
browser find role checkbox check --name 'local gateway' --exact
browser wait 'form button[type="submit"]:enabled'
pause 1.0
click button 'Create policy'
browser wait --text 'build-agents'
pause 1.6

# 4. Issue a client key into OpenBao (secret is never shown)
click link 'Client keys'
browser wait --text 'Issue a key'
choose Policy devcontainer
browser find label 'Client name' fill laptop --exact
browser find label 'Description (optional)' fill 'Laptop devcontainer' --exact
choose Expires Custom
browser find label 'Custom expiry' fill 36h --exact
click button 'Issue key'
browser wait --text 'Issued devcontainer/laptop'
browser wait --text 'Grant it this Vault policy'
pause 2.4

# 5. Review recorded traffic, sessions, and tool calls on Usage
click link 'Usage'
browser wait 'main > [data-slot="card"] tbody tr'
browser wait 'section[aria-labelledby="sessions-heading"] tbody tr'
pause 2.2

browser record stop

# Convert WebM recording to a crisp, palette-optimized looping GIF.
palette="$scratch/palette.png"
ffmpeg -y -v error -i "$webm" -vf "fps=10,scale=1200:-1:flags=lanczos,palettegen=stats_mode=diff" "$palette"
ffmpeg -y -v error -i "$webm" -i "$palette" -lavfi "fps=10,scale=1200:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=5" "$output_path"

ls -lh "$output_path"
