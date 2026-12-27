#!/bin/sh
# Builds and runs the probe for the address space of docs/amd64.md.
set -eu
cd "$(dirname "$0")"
out="${TMPDIR:-/tmp}/amd64-probe"
clang -O2 -Wall -o "$out" probe.c -framework Hypervisor
codesign -s - -f --entitlements ent.plist "$out"
"$out"
