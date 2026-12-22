#!/usr/bin/env bash
# Builds the optional builder images for git2pkg.
#
#   ./build.sh             # all images
#   ./build.sh arch        # a single one
#
# git2pkg detects existing images automatically (`git2pkg-builder:<family>`)
# and then skips the package installation inside the build.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
engine=${GIT2PKG_ENGINE:-}
if [ -z "$engine" ]; then
  if command -v podman >/dev/null 2>&1; then
    engine=podman
  else
    engine=docker
  fi
fi

targets=("$@")
if [ ${#targets[@]} -eq 0 ]; then
  mapfile -t targets < <(find "$here" -maxdepth 1 -name '*.Dockerfile' -printf '%f\n' \
    | sed 's/\.Dockerfile$//' | sort)
fi

for name in "${targets[@]}"; do
  dockerfile="$here/$name.Dockerfile"
  if [ ! -f "$dockerfile" ]; then
    echo "unknown builder image: $name" >&2
    exit 1
  fi
  echo "==> git2pkg-builder:$name"
  "$engine" build -t "git2pkg-builder:$name" -f "$dockerfile" "$here"
done
