#!/usr/bin/env bash
# Builds Argus for Linux and copies the program, without its symbols, to a file.
# Usage: build.sh <quick | release> <output file>
# `scripts/build.mjs` makes the Windows programs: their linker, helpers and
# service have no part here.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
cargo build --locked --profile "$1" -p argus --bin argus
strip -o "$2" "${CARGO_TARGET_DIR:-target}/$1/argus"
