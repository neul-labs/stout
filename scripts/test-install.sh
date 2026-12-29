#!/bin/bash
# shellcheck disable=SC2016
# Tests for the target selection in install.sh. No network access needed.
# Usage: bash scripts/test-install.sh

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_SH="$ROOT/install.sh"

unset STOUT_TARGET STOUT_VERSION
export STOUT_NO_MODIFY_PATH=1

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export TMPDIR="$WORK"
export HOME="$WORK"
export STUB_LOG="$WORK/calls.log"
BIN="$WORK/bin"
OUT="$WORK/out.log"
FAILURES=0

# shellcheck source=install.sh
source "$INSTALL_SH"

pass() { echo "ok   - $1"; }
fail() {
    echo "FAIL - $1" >&2
    FAILURES=$((FAILURES + 1))
}

assert_eq() {
    local name="$1" expected="$2" actual="$3"
    if [ "$expected" = "$actual" ]; then
        pass "$name"
    else
        fail "$name: expected '$expected', got '$actual'"
    fi
}

assert_contains() {
    local name="$1" needle="$2" haystack="$3"
    case "$haystack" in
        *"$needle"*) pass "$name" ;;
        *) fail "$name: '$needle' not found in: $haystack" ;;
    esac
}

# Create a fake executable in $BIN
stub() {
    local name="$1"
    shift
    printf '#!%s\n%s\n' "$BASH" "$*" > "$BIN/$name"
    chmod +x "$BIN/$name"
}

# Reset the sandbox PATH for the given OS and architecture
setup() {
    rm -rf "$BIN"
    mkdir "$BIN"
    : > "$STUB_LOG"

    local tool
    for tool in mktemp rm grep sed; do
        ln -s "$(command -v "$tool")" "$BIN/$tool"
    done

    stub uname "case \"\$1\" in -s) echo $1 ;; -m) echo $2 ;; esac"
    stub cargo 'echo "cargo $*" >> "$STUB_LOG"'
    # Serve a fake latest release; record and refuse every other download
    stub curl 'echo "curl $2" >> "$STUB_LOG"
case "$2" in
    *api.github.com*) echo "\"tag_name\": \"v0.0.0\"," ;;
    *) exit 22 ;;
esac'
    hash -r
}

stub_getconf() { stub getconf "echo 'glibc $1'"; }

stub_ldd_glibc() {
    stub ldd "echo 'ldd (Ubuntu GLIBC $1-0ubuntu3.8) $1'; echo 'Copyright (C) 2022 Free Software Foundation, Inc.'"
}

stub_ldd_musl() {
    stub ldd "echo 'musl libc (x86_64)' >&2; echo 'Version 1.2.4' >&2; exit 1"
}

# Run main in the sandbox and set RESULT to the requested target or "cargo"
run_installer() {
    local status calls
    : > "$STUB_LOG"
    set +e
    ( set -e; PATH="$BIN"; main ) > "$OUT" 2>&1
    status=$?
    set -e
    OUTPUT="$(cat "$OUT")"
    calls="$(cat "$STUB_LOG")"

    if [ "$status" -ne 0 ]; then
        RESULT="exit $status: $OUTPUT"
    elif [[ "$calls" =~ stout-([^/]+)\.tar\.gz ]]; then
        RESULT="${BASH_REMATCH[1]}"
    elif [ "$calls" = "cargo install stout" ]; then
        RESULT="cargo"
    else
        RESULT="unexpected calls: $calls"
    fi
}

libc() { ( PATH="$BIN"; detect_libc ); }

lt() { if version_lt "$1" "$2"; then echo yes; else echo no; fi; }

GNU_X86="x86_64-unknown-linux-gnu"
MUSL_X86="x86_64-unknown-linux-musl"
GNU_ARM="aarch64-unknown-linux-gnu"

# Version comparison
assert_eq "2.4 < 2.39" yes "$(lt 2.4 2.39)"
assert_eq "2.39 < 2.4 is false" no "$(lt 2.39 2.4)"
assert_eq "2.39 < 2.39 is false" no "$(lt 2.39 2.39)"
assert_eq "2.35 < 2.39" yes "$(lt 2.35 2.39)"
assert_eq "3.0 < 2.39 is false" no "$(lt 3.0 2.39)"
assert_eq "2.39 < 3.0" yes "$(lt 2.39 3.0)"
assert_eq "2.3.4 < 2.39" yes "$(lt 2.3.4 2.39)"

# glibc via getconf
setup Linux x86_64
stub_getconf 2.35
assert_eq "detect glibc from getconf" 2.35 "$(libc)"
run_installer
assert_eq "glibc 2.35 x86_64 -> musl" "$MUSL_X86" "$RESULT"
assert_contains "musl choice is explained" "glibc 2.35 found" "$OUTPUT"

for v in 2.39 2.41; do
    setup Linux x86_64
    stub_getconf "$v"
    run_installer
    assert_eq "glibc $v x86_64 -> gnu" "$GNU_X86" "$RESULT"
done

setup Linux x86_64
stub_getconf 2.41
stub_ldd_glibc 2.35
assert_eq "getconf is preferred over ldd" 2.41 "$(libc)"

# musl
setup Linux x86_64
stub_ldd_musl
assert_eq "detect musl from ldd" musl "$(libc)"
run_installer
assert_eq "musl x86_64 -> musl" "$MUSL_X86" "$RESULT"
assert_contains "musl choice is explained" "musl libc found" "$OUTPUT"

setup Linux x86_64
stub getconf 'echo "getconf: GNU_LIBC_VERSION: unknown variable" >&2; exit 1'
stub_ldd_musl
run_installer
assert_eq "failing getconf + musl ldd -> musl" "$MUSL_X86" "$RESULT"

# aarch64
setup Linux aarch64
stub_getconf 2.35
run_installer
assert_eq "glibc 2.35 aarch64 -> cargo fallback" cargo "$RESULT"
assert_contains "aarch64 warning names the floor" "2.39+" "$OUTPUT"
assert_contains "aarch64 warning suggests cargo" "cargo install stout" "$OUTPUT"

setup Linux aarch64
stub_ldd_musl
run_installer
assert_eq "musl aarch64 -> cargo fallback" cargo "$RESULT"

setup Linux aarch64
stub_getconf 2.39
run_installer
assert_eq "glibc 2.39 aarch64 -> gnu" "$GNU_ARM" "$RESULT"

# ldd fallback
setup Linux x86_64
stub_ldd_glibc 2.35
assert_eq "detect glibc from ldd" 2.35 "$(libc)"
run_installer
assert_eq "no getconf, ldd glibc 2.35 -> musl" "$MUSL_X86" "$RESULT"

setup Linux x86_64
stub ldd "echo 'ldd (GNU libc) 2.39'"
assert_eq "detect glibc from upstream ldd" 2.39 "$(libc)"

# Unknown libc
setup Linux x86_64
assert_eq "no getconf or ldd -> unknown" unknown "$(libc)"
run_installer
assert_eq "unknown libc -> gnu" "$GNU_X86" "$RESULT"

setup Linux aarch64
stub ldd "echo 'ldd: unrecognized option' >&2; exit 1"
assert_eq "unrecognized ldd -> unknown" unknown "$(libc)"
run_installer
assert_eq "unknown libc aarch64 -> gnu" "$GNU_ARM" "$RESULT"

# Override
setup Linux x86_64
stub_getconf 2.35
STOUT_TARGET="$GNU_X86" run_installer
assert_eq "STOUT_TARGET overrides x86_64" "$GNU_X86" "$RESULT"

setup Linux aarch64
stub_getconf 2.35
STOUT_TARGET="$GNU_ARM" run_installer
assert_eq "STOUT_TARGET overrides aarch64" "$GNU_ARM" "$RESULT"

# macOS ignores libc detection
setup Darwin arm64
stub_getconf 2.35
run_installer
assert_eq "macOS target unchanged" aarch64-apple-darwin "$RESULT"

# main runs when executed or piped, but not when sourced
setup Linux aarch64
stub_getconf 2.35
OUTPUT="$(PATH="$BIN" "$BASH" "$INSTALL_SH" 2>&1)" || true
assert_contains "bash install.sh runs main" "installed successfully via cargo" "$OUTPUT"
OUTPUT="$(PATH="$BIN" "$BASH" < "$INSTALL_SH" 2>&1)" || true
assert_contains "piped install.sh runs main" "installed successfully via cargo" "$OUTPUT"
OUTPUT="$(PATH="$BIN" "$BASH" -c 'source "$1"; echo sourced' "$BASH" "$INSTALL_SH" 2>&1)" || true
assert_eq "sourced install.sh skips main" sourced "$OUTPUT"

if [ "$FAILURES" -ne 0 ]; then
    echo "$FAILURES test(s) failed" >&2
    exit 1
fi
echo "All tests passed"
