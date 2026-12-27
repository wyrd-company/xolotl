#!/usr/bin/env bash
# Print the Homebrew formula of a xolotl release from the release chain's SHA256SUMS.
#
#   formula.sh <release tag> <version> <SHA256SUMS path> [base URL]
set -euo pipefail

release=${1:?release}
version=${2:?version}
sums=${3:?SHA256SUMS}
base=${4:-https://github.com/wyrd-company/xolotl/releases/download/$release}

[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || {
  echo "not a release version: $version" >&2
  exit 1
}

digest() {
  local name="xolotl-$version-$1.tar.gz"
  awk -v name="$name" '
    { sub(/^\*/, "", $2) }
    $2 == name && $1 ~ /^[0-9a-f]{64}$/ { digest = $1; found++ }
    END {
      if (found != 1) {
        print "SHA256SUMS does not list " name " once" > "/dev/stderr"
        exit 1
      }
      print digest
    }
  ' "$sums"
}

mac_arm=$(digest aarch64-apple-darwin)
linux_arm=$(digest aarch64-unknown-linux-gnu)
linux_intel=$(digest x86_64-unknown-linux-gnu)

cat <<FORMULA
class Xolotl < Formula
  desc "LLM subscription proxy and AI gateway backed by OpenBao"
  homepage "https://github.com/wyrd-company/xolotl"
  url "$base/xolotl-$version-aarch64-apple-darwin.tar.gz"
  sha256 "$mac_arm"
  license "Apache-2.0"

  on_macos do
    depends_on arch: :arm
  end

  on_linux do
    on_arm do
      url "$base/xolotl-$version-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "$linux_arm"
    end

    on_intel do
      url "$base/xolotl-$version-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "$linux_intel"
    end
  end

  def install
    bin.install "xolotl"
    prefix.install_metafiles
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/xolotl --version")
  end
end
FORMULA
