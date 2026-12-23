#!/usr/bin/env bash
# Validate the release formula before publishing it to the tap.
set -euo pipefail

scripts=$(cd "$(dirname "$0")" && pwd)
scratch=$(mktemp -d)
tap=
cleanup() {
  if [[ -n $tap ]]; then brew untap --force "$tap" >/dev/null 2>&1 || true; fi
  rm -rf "$scratch"
}
trap cleanup EXIT

sums="$scratch/sums"
mkdir "$sums"
targets=(aarch64-apple-darwin aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu)
for target in "${targets[@]}"; do
  digest=$(printf '%s' "$target" | shasum -a 256 | cut -d' ' -f1)
  printf '%s  xolotl-1.2.3-%s.tar.gz\n' "$digest" "$target" >"$sums/xolotl-1.2.3-$target.tar.gz.sha256"
done

formula="$scratch/xolotl.rb"
"$scripts/homebrew-formula.sh" 1.2.3 "$sums" >"$formula"
for target in "${targets[@]}"; do
  digest=$(printf '%s' "$target" | shasum -a 256 | cut -d' ' -f1)
  url="https://github.com/wyrd-company/xolotl/releases/download/1.2.3/xolotl-1.2.3-$target.tar.gz"
  grep -A1 -F "url \"$url\"" "$formula" | grep -qF "sha256 \"$digest\""
done
if grep -Eq '^[[:space:]]*version[[:space:]]' "$formula"; then
  echo 'Formula must not contain a version line' >&2
  exit 1
fi
"$scripts/homebrew-formula.sh" 1.2.3 "$sums" file:///dist >"$scratch/local.rb"
grep -qF 'url "file:///dist/xolotl-1.2.3-x86_64-unknown-linux-gnu.tar.gz"' "$scratch/local.rb"

expect_fail() {
  local reason=$1
  shift
  if "$@" >"$scratch/out" 2>&1; then
    echo "Expected failure: $*" >&2
    exit 1
  fi
  grep -qF "$reason" "$scratch/out"
}
expect_fail 'not a release version' "$scripts/homebrew-formula.sh" v1.2.3 "$sums"
rm "$sums/xolotl-1.2.3-aarch64-apple-darwin.tar.gz.sha256"
expect_fail 'No such file' "$scripts/homebrew-formula.sh" 1.2.3 "$sums"
printf 'invalid\n' >"$sums/xolotl-1.2.3-aarch64-apple-darwin.tar.gz.sha256"
expect_fail 'no SHA-256 digest' "$scripts/homebrew-formula.sh" 1.2.3 "$sums"

if ! command -v brew >/dev/null && [[ -x /home/linuxbrew/.linuxbrew/bin/brew ]]; then
  export PATH="/home/linuxbrew/.linuxbrew/bin:$PATH"
fi
if [[ ${GITHUB_ACTIONS:-} == true ]] && ! command -v brew >/dev/null; then
  echo "Homebrew is required in GitHub Actions" >&2
  exit 1
fi

if command -v brew >/dev/null; then
  export XDG_CONFIG_HOME="$scratch/config" HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_ENV_HINTS=1
  tap="xolotl-release-test-$(basename "$scratch" | tr '[:upper:]' '[:lower:]' | tr -cd '[:alnum:]')/check"
  brew tap-new --no-git "$tap"
  cp "$formula" "$(brew --repository "$tap")/Formula/xolotl.rb"
  brew trust --tap "$tap" >/dev/null 2>&1 || true
  echo "Running brew style --formula"
  brew style --formula "$tap/xolotl"
  echo "Running brew audit --formula"
  brew audit --formula "$tap/xolotl"
elif command -v ruby >/dev/null; then
  ruby -c "$formula"
else
  echo 'Neither brew nor ruby is installed' >&2
  exit 1
fi
echo 'All release formula checks passed'
