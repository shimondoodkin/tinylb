#!/usr/bin/env bash
# Build the multi-arch (linux/amd64 + linux/arm64) tinylb image and push it.
#
# Usage:
#   ./docker-publish.sh             # uses version from Cargo.toml, tags :latest too
#   ./docker-publish.sh 0.3.0       # explicit version
#   IMAGE=ghcr.io/owner/tinylb ./docker-publish.sh   # override registry/name
#   PLATFORMS=linux/amd64 ./docker-publish.sh        # override platforms
#
# Requires:
#   - docker with buildx, logged into the target registry (`docker login`)
#   - run from the repo root
# The Dockerfile cross-compiles natively (tonistiigi/xx), so no QEMU/binfmt
# setup is needed for arm64.

set -euo pipefail
cd "$(dirname "$0")"

IMAGE="${IMAGE:-doodkin/tinylb}"
PLATFORMS="${PLATFORMS:-linux/amd64,linux/arm64}"
BUILDER="${BUILDER:-tinylb-multi}"
VERSION="${1:-$(grep '^version' Cargo.toml | head -1 | cut -d'"' -f2)}"

if [[ -z "$VERSION" ]]; then
  echo "ERROR: could not determine version. Pass it explicitly: ./docker-publish.sh <version>" >&2
  exit 1
fi

# Multi-platform builds need a docker-container builder.
if ! docker buildx inspect "$BUILDER" >/dev/null 2>&1; then
  echo "==> Creating buildx builder $BUILDER..."
  docker buildx create --name "$BUILDER" --driver docker-container >/dev/null
fi

echo "==> Building and pushing $IMAGE:$VERSION and :latest for $PLATFORMS..."
docker buildx build --builder "$BUILDER" \
  --platform "$PLATFORMS" \
  -t "$IMAGE:$VERSION" -t "$IMAGE:latest" \
  --push .

echo ""
echo "Done. Verify with:"
echo "  docker buildx imagetools inspect $IMAGE:$VERSION"
