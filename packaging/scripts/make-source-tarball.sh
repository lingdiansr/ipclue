#!/usr/bin/env bash
set -euo pipefail

version="${1:?usage: make-source-tarball.sh <version> <output>}"
output="${2:?usage: make-source-tarball.sh <version> <output>}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

mkdir -p "$(dirname "$output")"
tar -C "$root" \
  --exclude='./.git' \
  --exclude='./target' \
  --exclude='./dist' \
  --exclude='__pycache__' \
  --exclude='*.pyc' \
  --transform="s,^\.,ipclue-${version}," \
  -czf "$output" .
