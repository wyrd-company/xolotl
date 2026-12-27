#!/usr/bin/env bash
# Validate the release formula before publishing it to the tap.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
formula_script="$repo/.github/actions/homebrew-formula/formula.sh"
scratch=$(mktemp -d)
tap=
cleanup() {
  if [[ -n $tap ]]; then brew untap --force "$tap" >/dev/null 2>&1 || true; fi
  rm -rf "$scratch"
}
trap cleanup EXIT

sums="$scratch/SHA256SUMS"
targets=(aarch64-apple-darwin aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu)
: >"$sums"
for target in "${targets[@]}"; do
  digest=$(printf '%s' "$target" | shasum -a 256 | cut -d' ' -f1)
  printf '%s  xolotl-1.2.3-%s.tar.gz\n' "$digest" "$target" >>"$sums"
done

formula="$scratch/xolotl.rb"
"$formula_script" 1.2.3 1.2.3 "$sums" >"$formula"
for target in "${targets[@]}"; do
  digest=$(printf '%s' "$target" | shasum -a 256 | cut -d' ' -f1)
  url="https://github.com/wyrd-company/xolotl/releases/download/1.2.3/xolotl-1.2.3-$target.tar.gz"
  grep -A1 -F "url \"$url\"" "$formula" | grep -qF "sha256 \"$digest\""
done
if grep -Eq '^[[:space:]]*version[[:space:]]' "$formula"; then
  echo 'Formula must not contain a version line' >&2
  exit 1
fi
"$formula_script" 1.2.3 1.2.3 "$sums" file:///dist >"$scratch/local.rb"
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
expect_fail 'not a release version' "$formula_script" v1.2.3 v1.2.3 "$sums"
grep -v 'aarch64-apple-darwin' "$sums" >"$scratch/missing"
expect_fail 'SHA256SUMS does not list' "$formula_script" 1.2.3 1.2.3 "$scratch/missing"
printf 'invalid  xolotl-1.2.3-aarch64-apple-darwin.tar.gz\n' >"$scratch/invalid"
expect_fail 'SHA256SUMS does not list' "$formula_script" 1.2.3 1.2.3 "$scratch/invalid"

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
