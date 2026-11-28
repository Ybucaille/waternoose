#!/bin/sh
# Fetches Xenia's PPC instruction tests (BSD-3-Clause, not committed) with a sparse clone.
# Usage: fetch.sh [DIR]   (default: target/xenia-tests at the workspace root)
# The tests end up in DIR/src/xenia/cpu/ppc/testing; the oracle test reads XENIA_TESTS=DIR
# (see docs/recomp.md section 15).
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
dir=${1:-$root/target/xenia-tests}
if [ -d "$dir/.git" ]; then
    git -C "$dir" pull --ff-only -q
else
    git clone -q --depth 1 --filter=blob:none --sparse https://github.com/xenia-project/xenia "$dir"
    git -C "$dir" sparse-checkout set src/xenia/cpu/ppc/testing
fi
echo "$dir/src/xenia/cpu/ppc/testing"
