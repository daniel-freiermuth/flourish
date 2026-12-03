#!/usr/bin/env bash
# Run the command with no `omp` on PATH, as CI has it (it installs none), so
# a test that quietly needs the operator's omp fails here as it does there:
#
#   scripts/in-delegated-cgroup.sh scripts/without-omp.sh cargo nextest run --profile ci
#
# Every PATH directory holding an `omp` is replaced, for the command, by a
# directory of symlinks to all its other entries. No namespace, no mount:
# the uid, file ownership, cgroups and the tests' own sandboxes are as
# outside. (Masking the file in a mount namespace breaks the overlays the
# tests' sandboxes make over a directory holding the mask.)
set -euo pipefail

if [ $# -eq 0 ]; then
  echo "usage: $0 <command> [args...]" >&2
  exit 2
fi

shadow=$(mktemp -d "${TMPDIR:-/tmp}/without-omp.XXXXXX")
trap 'rm -rf "$shadow"' EXIT

path=
n=0
IFS=: read -r -a dirs <<<"$PATH"
for dir in "${dirs[@]}"; do
  if [ -n "$dir" ] && [ -e "$dir/omp" ]; then
    n=$((n + 1))
    copy="$shadow/$n"
    mkdir "$copy"
    for entry in "$dir"/* "$dir"/.[!.]*; do
      name=${entry##*/}
      if [ -e "$entry" ] && [ "$name" != omp ]; then
        ln -s "$entry" "$copy/$name"
      fi
    done
    dir=$copy
  fi
  path=${path:+$path:}$dir
done

status=0
PATH=$path "$@" || status=$?
exit "$status"
