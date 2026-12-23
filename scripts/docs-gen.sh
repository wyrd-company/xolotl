#!/usr/bin/env bash
# Regenerate (default) or verify (--check) Xolotl's generated CLI, configuration,
# and HTTP API reference pages, published definition copies, and downloadable examples.
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"

mode="--write"
if [[ ${1:-} == "--check" ]]; then
  mode="--check"
elif [[ $# -gt 0 ]]; then
  echo "usage: scripts/docs-gen.sh [--check]" >&2
  exit 2
fi

cargo run --quiet --locked --example gen_docs -- "$mode"
