#!/usr/bin/env bash
set -euo pipefail

version="${1:?usage: build-rpm.sh <version> [output-dir]}"
out="${2:-dist/packages}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
mkdir -p "$out"
out_abs="$(cd "$out" && pwd)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

source_tar="$work/ipclue-${version}.tar.gz"
"$root/packaging/scripts/make-source-tarball.sh" "$version" "$source_tar"

rpmdir="$work/rpmbuild"
mkdir -p "$rpmdir"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
cp "$source_tar" "$rpmdir/SOURCES/ipclue-${version}.tar.gz"
cp "$root/packaging/common/ipclue.sysusers" "$rpmdir/SOURCES/ipclue.sysusers"
sed -e "s/@VERSION@/${version}/g" "$root/packaging/rpm/ipclue.spec.in" > "$rpmdir/SPECS/ipclue.spec"

rpmbuild --define "_topdir $rpmdir" -bb "$rpmdir/SPECS/ipclue.spec"

shopt -s nullglob
rpms=( "$rpmdir"/RPMS/*/ipclue-*.rpm )
if (( ${#rpms[@]} == 0 )); then
  echo "build-rpm: rpmbuild produced no .rpm" >&2
  exit 1
fi
cp "${rpms[0]}" "$out_abs/"
echo "Built $(basename "${rpms[0]}") -> $out_abs"
