#!/usr/bin/env bash
set -euo pipefail

version="${1:?usage: build-deb.sh <version> [output-dir]}"
out="${2:-dist/packages}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
mkdir -p "$out"
out_abs="$(cd "$out" && pwd)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

source_tar="$work/ipclue-${version}.tar.gz"
"$root/packaging/scripts/make-source-tarball.sh" "$version" "$source_tar"
mkdir -p "$work/src"
tar -C "$work/src" -xzf "$source_tar"

source_dir="$work/src/ipclue-${version}"
cp -a "$root/packaging/debian" "$source_dir/debian"
cp "$root/packaging/common/ipclue.sysusers" "$source_dir/debian/ipclue.sysusers"
chmod 755 "$source_dir/debian/rules" "$source_dir/debian/postinst" "$source_dir/debian/prerm" "$source_dir/debian/postrm"
release_date="${SOURCE_DATE_EPOCH:-$(date +%s)}"
changelog_date="$(LC_ALL=C date -Ru -d "@${release_date}")"
sed -e "s/@VERSION@/${version}/g" -e "s/@DATE@/${changelog_date}/g" \
  "$root/packaging/debian/changelog.in" > "$source_dir/debian/changelog"

( cd "$source_dir" && DEB_BUILD_OPTIONS="nocheck noautodbgsym" dpkg-buildpackage -b -us -uc -d )

shopt -s nullglob
debs=( "$work"/src/ipclue_"${version}"-*.deb )
if (( ${#debs[@]} == 0 )); then
  echo "build-deb: dpkg-buildpackage produced no .deb" >&2
  exit 1
fi
cp "${debs[0]}" "$out_abs/"
echo "Built $(basename "${debs[0]}") -> $out_abs"
