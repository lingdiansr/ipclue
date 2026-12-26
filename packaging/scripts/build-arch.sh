#!/usr/bin/env bash
set -euo pipefail

version="${1:?usage: build-arch.sh <version> [output-dir]}"
out="${2:-dist/packages}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
mkdir -p "$out"
out_abs="$(cd "$out" && pwd)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

source_tar="$work/ipclue-${version}.tar.gz"
"$root/packaging/scripts/make-source-tarball.sh" "$version" "$source_tar"
source_sha="$(sha256sum "$source_tar" | awk '{print $1}')"

cp "$root/packaging/arch/PKGBUILD.in" "$work/PKGBUILD"
cp "$root/packaging/arch/ipclue.install" "$work/ipclue.install"
sed -i -e "s/@VERSION@/${version}/g" -e "s/@SOURCE_SHA256@/${source_sha}/g" "$work/PKGBUILD"

( cd "$work" && makepkg --noconfirm --nodeps --cleanbuild )

shopt -s nullglob
packages=( "$work"/*.pkg.tar.zst )
if (( ${#packages[@]} == 0 )); then
  echo "build-arch: makepkg produced no .pkg.tar.zst" >&2
  exit 1
fi
cp "${packages[0]}" "$out_abs/"
echo "Built $(basename "${packages[0]}") -> $out_abs"
