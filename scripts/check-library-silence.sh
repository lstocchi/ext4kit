#!/usr/bin/env bash
# The library never writes to the terminal or exits the process: warnings
# and progress go through `api::Events` and the returned reports. Only the
# `ext4kit` binary (crates/ext4kit-cli/src/main.rs) may print. Clippy
# enforces the print macros (the library's lib.rs denies
# print_stdout/print_stderr); this script adds the escape hatches and keeps
# a terminal, progress or argument-parsing crate out of the library's
# dependencies.
#
# Run from the repository root; no arguments. Exits non-zero on a finding.
set -euo pipefail

if grep -RnE 'io::(stdout|stderr)\(\)|process::(exit|abort)' crates/ext4kit/src \
    --include='*.rs'; then
    echo "error: library code writes to the terminal or exits the process" >&2
    exit 1
fi

# Any table can declare it (dependencies, target-specific dependencies,
# or a dotted `name.workspace` key). The CLI crate owns clap; the library
# must stay usable without a command-line parser.
if grep -Eq '^[[:space:]]*(indicatif|console|crossterm|termcolor|clap)[[:space:]]*[=.]' \
    crates/ext4kit/Cargo.toml; then
    echo "error: the library must not depend on a terminal, progress or argument-parsing crate" >&2
    exit 1
fi
