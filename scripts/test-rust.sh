#!/usr/bin/env sh
set -eu

# Keep the full Rust suite deterministic across platforms: cap default libtest
# concurrency to 4 on macOS shells whose post-raise descriptor limit stays
# below 1024 (or unknown), and scale to a bounded 4..=12 default elsewhere so
# multi-core hosts do not stall at 4 threads or saturate on 100+ core hosts.
# Keep this file LF-only through the repository attributes so POSIX shells can
# execute the same gate from Windows checkouts.

script_path=$0
case "$script_path" in
    */*|*\\*) ;;
    *)
        if [ -f "./$script_path" ]; then
            script_path="./$script_path"
        else
            resolved_script=$(command -v -- "$script_path" 2>/dev/null || true)
            case "$resolved_script" in
                */*|*\\*)
                    if [ -f "$resolved_script" ]; then
                        script_path=$resolved_script
                    else
                        echo "scripts/test-rust.sh could not resolve its script path from '$0' (resolved '$resolved_script' is not a file); invoke scripts/test-rust.sh with an explicit path or add its scripts directory to PATH." >&2
                        exit 127
                    fi
                    ;;
                *)
                    echo "scripts/test-rust.sh could not resolve its script path from '$0' in the current directory or PATH; invoke scripts/test-rust.sh with an explicit path or add its scripts directory to PATH." >&2
                    exit 127
                    ;;
            esac
        fi
        ;;
esac
repo_root=$(CDPATH= cd -- "$(dirname -- "$script_path")/.." && pwd)
cd -- "$repo_root"

target_fd_limit=${TERMAL_TEST_FD_LIMIT:-4096}
explicit_test_threads=${TERMAL_TEST_THREADS:-${RUST_TEST_THREADS:-}}

parse_positive_integer() {
    raw=$1
    ws_cr=$(printf '\r')
    ws_tab=$(printf '\t')
    ws_nl='
'
    while :; do
        case "$raw" in
            ' '*|"$ws_tab"*|"$ws_cr"*|"$ws_nl"*) raw=${raw#?} ;;
            *' '|*"$ws_tab"|*"$ws_cr"|*"$ws_nl") raw=${raw%?} ;;
            *) break ;;
        esac
    done
    case "$raw" in
        ''|*[!0-9]*) return 1 ;;
    esac
    trimmed=${raw#"${raw%%[!0]*}"}
    if [ -z "$trimmed" ]; then
        return 1
    fi
    case "$trimmed" in
        [0-9][0-9][0-9][0-9][0-9]*) printf '9999\n' ;;
        *) printf '%s\n' "$trimmed" ;;
    esac
}

require_positive_integer() {
    variable_name=$1
    variable_value=$2
    case "$variable_value" in
        ''|*[!0-9]*|0)
            echo "$variable_name must be a positive integer; got '$variable_value'." >&2
            exit 2
            ;;
    esac
    if ! parse_positive_integer "$variable_value" >/dev/null; then
        echo "$variable_name must be a positive integer; got '$variable_value'." >&2
        exit 2
    fi
}

detect_cpu_count() {
    host_os=$1
    case "$host_os" in
        Darwin*)
            if parsed=$(parse_positive_integer "$(sysctl -n hw.logicalcpu 2>/dev/null || true)"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            if parsed=$(parse_positive_integer "$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            ;;
        MINGW*|MSYS*|CYGWIN*)
            if parsed=$(parse_positive_integer "$(nproc 2>/dev/null || true)"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            if parsed=$(parse_positive_integer "$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            if parsed=$(parse_positive_integer "${NUMBER_OF_PROCESSORS:-}"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            ;;
        *)
            if parsed=$(parse_positive_integer "$(nproc 2>/dev/null || true)"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            if parsed=$(parse_positive_integer "$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            if parsed=$(parse_positive_integer "$(sysctl -n hw.logicalcpu 2>/dev/null || true)"); then
                printf '%s\n' "$parsed"
                return 0
            fi
            ;;
    esac
    return 1
}

default_test_threads() {
    fd_limit=$1
    host_os=$(uname -s 2>/dev/null || echo unknown)
    case "$host_os" in
        Darwin*)
            case "$fd_limit" in
                unlimited) ;;
                *)
                    if fd_num=$(parse_positive_integer "$fd_limit"); then
                        if [ "$fd_num" -lt 1024 ]; then
                            printf '4\n'
                            return 0
                        fi
                    else
                        printf '4\n'
                        return 0
                    fi
                    ;;
            esac
            ;;
    esac
    if cpus=$(detect_cpu_count "$host_os"); then
        half=$((cpus / 2))
        if [ "$half" -lt 4 ]; then
            printf '4\n'
        elif [ "$half" -gt 12 ]; then
            printf '12\n'
        else
            printf '%s\n' "$half"
        fi
    else
        printf '4\n'
    fi
}

require_positive_integer TERMAL_TEST_FD_LIMIT "$target_fd_limit"
if [ -n "$explicit_test_threads" ]; then
    require_positive_integer TERMAL_TEST_THREADS "$explicit_test_threads"
fi

current_soft_limit=$(ulimit -S -n 2>/dev/null || echo unknown)
hard_limit=$(ulimit -H -n 2>/dev/null || echo unknown)
desired_soft_limit=$target_fd_limit

case "$hard_limit" in
    ''|*[!0-9]*) ;;
    *)
        if [ "$hard_limit" -lt "$desired_soft_limit" ]; then
            desired_soft_limit=$hard_limit
        fi
        ;;
esac

case "$current_soft_limit" in
    ''|*[!0-9]*) ;;
    *)
        if [ "$current_soft_limit" -lt "$desired_soft_limit" ]; then
            if ! ulimit -S -n "$desired_soft_limit" 2>/dev/null; then
                echo "Warning: could not raise the file-descriptor soft limit from $current_soft_limit to $desired_soft_limit." >&2
            fi
        fi
        ;;
esac

effective_soft_limit=$(ulimit -S -n 2>/dev/null || echo unknown)

if [ -n "$explicit_test_threads" ]; then
    test_threads=$explicit_test_threads
else
    test_threads=$(default_test_threads "$effective_soft_limit")
fi

RUST_TEST_THREADS=$test_threads
export RUST_TEST_THREADS

# A caller can pin the toolchain explicitly. Otherwise, a WSL shell operating
# on a mounted Windows checkout prefers cargo.exe so the gate exercises the
# same path and permission semantics as the Windows application. Native POSIX
# and Git Bash keep their ordinary `cargo` resolution.
cargo_bin=
uses_windows_interop=false
if [ -n "${TERMAL_TEST_CARGO:-}" ]; then
    if ! cargo_bin=$(command -v "$TERMAL_TEST_CARGO" 2>/dev/null); then
        echo "TERMAL_TEST_CARGO was not found or is not executable: '$TERMAL_TEST_CARGO'." >&2
        exit 127
    fi
else
    case "$repo_root" in
        /mnt/[a-zA-Z]/*)
            if [ -n "${WSL_INTEROP:-}" ] && command -v cargo.exe >/dev/null 2>&1; then
                cargo_bin=$(command -v cargo.exe)
                uses_windows_interop=true
            fi
            ;;
    esac
fi
if [ -z "$cargo_bin" ] && command -v cargo >/dev/null 2>&1; then
    cargo_bin=$(command -v cargo)
fi
if [ -z "$cargo_bin" ]; then
    echo "cargo was not found; install Rust or add Cargo to PATH." >&2
    exit 127
fi

# Explicit TERMAL_TEST_CARGO overrides must receive the same WSL -> Win32
# environment forwarding as the auto-detected cargo.exe path.
if [ -n "${WSL_INTEROP:-}" ]; then
    case "$cargo_bin" in
        *.[eE][xX][eE]) uses_windows_interop=true ;;
    esac
fi

if [ "$uses_windows_interop" = true ]; then
    # WSL only forwards opted-in environment variables to Win32 children.
    # Preserve the wrapper's deterministic libtest cap and any selected
    # product temp root across that boundary.
    case ":${WSLENV:-}:" in
        *:RUST_TEST_THREADS:*|*:RUST_TEST_THREADS/*:*) ;;
        *) WSLENV="${WSLENV:+$WSLENV:}RUST_TEST_THREADS" ;;
    esac
    if [ -n "${TERMAL_TEST_USER_TEMP:-}" ]; then
        case "$TERMAL_TEST_USER_TEMP" in
            /*) TERMAL_TEST_USER_TEMP=$(wslpath -w "$TERMAL_TEST_USER_TEMP") ;;
        esac
        export TERMAL_TEST_USER_TEMP
        filtered_wslenv=
        old_ifs=$IFS
        IFS=:
        for wslenv_entry in ${WSLENV:-}; do
            case "$wslenv_entry" in
                ""|TERMAL_TEST_USER_TEMP|TERMAL_TEST_USER_TEMP/*) ;;
                *) filtered_wslenv="${filtered_wslenv:+$filtered_wslenv:}$wslenv_entry" ;;
            esac
        done
        IFS=$old_ifs
        WSLENV="${filtered_wslenv:+$filtered_wslenv:}TERMAL_TEST_USER_TEMP"
    fi
    export WSLENV
    fd_limit_note=" (wrapper shell only; not applied to cargo.exe)"
else
    fd_limit_note=
fi

# Keep the launcher alive to inspect and remove the run's temporary artifacts.
# Native Node supplies Windows paths to Windows Cargo, including under WSL;
# this avoids exporting a Linux /tmp path to a Win32 child.
temp_launcher="$repo_root/scripts/test-temp-root.mjs"
node_bin=node
if [ "$uses_windows_interop" = true ]; then
    node_bin=node.exe
fi
if ! command -v "$node_bin" >/dev/null 2>&1; then
    echo "$node_bin is required by scripts/test-rust.sh for test-temp containment; install Node.js (version in .nvmrc) and add it to PATH. See docs/test.md for wrapper and direct Cargo requirements." >&2
    exit 127
fi
if [ "$uses_windows_interop" = true ]; then
    temp_launcher=$(wslpath -w "$temp_launcher")
    cargo_bin=$(wslpath -w "$cargo_bin")
fi
echo "Rust test gate: cargo=$cargo_bin, fd soft limit=$effective_soft_limit$fd_limit_note, test threads=$test_threads"
exec "$node_bin" "$temp_launcher" --termal-cargo-test "$cargo_bin" test "$@"
