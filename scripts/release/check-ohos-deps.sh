#!/usr/bin/env bash
# Guard the OpenHarmony target dependency graph.
#
# This check intentionally does not require an OpenHarmony SDK or sysroot. It
# only asks Cargo to resolve the codewhale-tui dependency graph for the OHOS
# target and fails if crates known to break or be unsupported on OHOS re-enter
# that graph. It also proves the OHOS target activates the rquickjs-sys
# `bindgen` feature for codewhale-workflow-js, which is the only reason the
# crate compiles for a target with no pre-generated QuickJS bindings.
set -euo pipefail

cd "$(dirname "$0")/../.."

target="${1:-aarch64-unknown-linux-ohos}"
package="${CODEWHALE_OHOS_DEP_PACKAGE:-codewhale-tui}"
workflow_js_package="${CODEWHALE_OHOS_WORKFLOW_JS_PACKAGE:-codewhale-workflow-js}"

require_literal() {
  local file="$1"
  local literal="$2"
  local description="$3"

  if ! grep -qF -- "${literal}" "${file}"; then
    echo "::error::OHOS environment contract lost ${description}: ${file}" >&2
    return 1
  fi
}

require_pattern() {
  local file="$1"
  local pattern="$2"
  local description="$3"

  if ! grep -Eq -- "${pattern}" "${file}"; then
    echo "::error::OHOS environment contract lost ${description}: ${file}" >&2
    return 1
  fi
}

# Cargo invokes its configured linker directly. On Windows that entry point
# must be the repository launcher, not the SDK's bare clang.exe, so the final
# Rust link receives the OHOS target, sysroot, and musl flags as reliably as C,
# C++, and bindgen invocations do. This is a static, no-SDK contract check; the
# launcher delegates to the PowerShell compiler wrapper that validates the SDK
# and preserves Cargo's linker arguments and exit status. The launcher must
# also re-quote each argument it forwards: cmd's %* expansion strips the quotes
# rustc puts around arguments containing spaces, so a spaced SDK path (for
# example the default "D:\DevEco Studio\..." install) would otherwise arrive at
# clang with --sysroot split on the space.
require_literal \
  scripts/ohos-env.ps1 \
  '$linker = [System.IO.Path]::Combine($PSScriptRoot, "ohos", "ohos-clang.cmd")' \
  "the repository-local linker launcher"
require_literal \
  scripts/ohos-env.ps1 \
  '$env:CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_LINKER = $linker' \
  "Cargo's target-specific linker assignment"
require_literal \
  scripts/ohos-env.ps1 \
  '$env:OHOS_NATIVE_SDK = $sdk' \
  "the absolute SDK path inherited by Cargo"
require_literal \
  scripts/ohos/ohos-clang.cmd \
  'ohos-clang.ps1' \
  "the cmd-to-PowerShell delegation"
require_literal \
  scripts/ohos/ohos-clang.cmd \
  '-File "%OHOS_LINKER_SCRIPT%" %ARGS%' \
  "linker argument forwarding"
require_literal \
  scripts/ohos/ohos-clang.cmd \
  'set "ARGS=%ARGS% "%~1""' \
  "argument re-quoting for space-containing paths"
require_literal \
  scripts/ohos/ohos-clang.cmd \
  'exit /b %ERRORLEVEL%' \
  "PowerShell exit-status propagation"
require_literal \
  scripts/ohos/ohos-clang.ps1 \
  '& $clang -target aarch64-linux-ohos "--sysroot=$sysroot" -D__MUSL__ @args' \
  "the target/sysroot/musl linker flags"
require_literal \
  scripts/ohos/ohos-clang.ps1 \
  'exit $LASTEXITCODE' \
  "native linker exit-status propagation"
require_pattern \
  scripts/ohos-env.sh \
  '^export OHOS_NATIVE_SDK="?[$]sdk"?$' \
  "the POSIX absolute SDK export"
require_pattern \
  scripts/ohos-env.sh \
  '^cmake_toolchain="?[$]sdk/build/cmake/ohos[.]toolchain[.]cmake"?$' \
  "the POSIX SDK CMake toolchain path"
require_pattern \
  scripts/ohos-env.sh \
  '^export CMAKE_TOOLCHAIN_FILE_aarch64_unknown_linux_ohos="?[$]cmake_toolchain"?$' \
  "the POSIX CMAKE_TOOLCHAIN_FILE target assignment"
require_pattern \
  scripts/ohos-env.ps1 \
  '^\$cmakeSdkToolchain = .*\[System\.IO\.Path\]::Combine\([$]sdk, "?build"?, "?cmake"?, "?ohos\.toolchain\.cmake"?\)' \
  "the Windows SDK CMake toolchain path"
require_pattern \
  scripts/ohos-env.ps1 \
  '^Set-Item -Path "?Env:CMAKE_TOOLCHAIN_FILE_[$]target"? -Value "?[$]cmakeSdkToolchain"?$' \
  "the Windows CMAKE_TOOLCHAIN_FILE target assignment"
require_pattern \
  scripts/ohos-env.ps1 \
  '^[[:space:]]*\$env:CMAKE_GENERATOR = "?Ninja"?[[:space:]]*$' \
  "the Windows OHOS CMake generator default"

if grep -qF -- '$env:CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_LINKER = $clang' scripts/ohos-env.ps1; then
  echo "::error::OHOS Windows Cargo linker points directly at clang.exe instead of the target-aware wrapper." >&2
  exit 1
fi

# The POSIX setup script must work under /bin/sh (dash on Ubuntu, bash on
# macOS) as well as from any directory and with a relative or spaced SDK path,
# exporting absolute SDK/toolchain paths that Cargo can pass to build scripts
# running in crate directories.
repo_root="$PWD"
ohos_smoke_parent="$(mktemp -d)"
trap 'rm -rf "$ohos_smoke_parent"' EXIT
ohos_smoke_dir="$ohos_smoke_parent/sdk with spaces"
mkdir -p "$ohos_smoke_dir/llvm/bin" "$ohos_smoke_dir/llvm/lib" "$ohos_smoke_dir/sysroot" "$ohos_smoke_dir/build/cmake"
: > "$ohos_smoke_dir/llvm/bin/clang"
: > "$ohos_smoke_dir/llvm/bin/clang++"
: > "$ohos_smoke_dir/llvm/bin/llvm-ar"
: > "$ohos_smoke_dir/llvm/lib/libclang.so"
: > "$ohos_smoke_dir/build/cmake/ohos.toolchain.cmake"
ohos_expected_sdk="$(CDPATH= cd -- "$ohos_smoke_dir" && pwd)"
ohos_smoke_out="$(cd "$ohos_smoke_parent" && OHOS_NATIVE_SDK="sdk with spaces" /bin/sh -c \
  '. "$1" >/dev/null; printf "%s\n%s\n" "$OHOS_NATIVE_SDK" "$CMAKE_TOOLCHAIN_FILE_aarch64_unknown_linux_ohos"' \
  _ "$repo_root/scripts/ohos-env.sh")"
if [ "${ohos_smoke_out}" != "$(printf '%s\n%s' "$ohos_expected_sdk" "$ohos_expected_sdk/build/cmake/ohos.toolchain.cmake")" ]; then
  echo "::error::scripts/ohos-env.sh did not export absolute SDK/toolchain paths from a relative spaced SDK under /bin/sh: ${ohos_smoke_out}" >&2
  exit 1
fi
rm -rf "$ohos_smoke_parent"
trap - EXIT

# The PowerShell setup script gets the same treatment when pwsh is available
# (ubuntu-latest runners ship it): the Ninja generator default and the
# absolute toolchain export are behavioral contracts, not just lines to grep.
if command -v pwsh >/dev/null 2>&1; then
  ohos_pwsh_parent="$(mktemp -d)"
  trap 'rm -rf "$ohos_pwsh_parent"' EXIT
  ohos_pwsh_sdk="$ohos_pwsh_parent/ps sdk with spaces"
  mkdir -p "$ohos_pwsh_sdk/llvm/bin" "$ohos_pwsh_sdk/llvm/lib" "$ohos_pwsh_sdk/sysroot" "$ohos_pwsh_sdk/build/cmake"
  : > "$ohos_pwsh_sdk/llvm/bin/clang.exe"
  : > "$ohos_pwsh_sdk/llvm/bin/clang++.exe"
  : > "$ohos_pwsh_sdk/llvm/bin/llvm-ar.exe"
  : > "$ohos_pwsh_sdk/llvm/bin/libclang.dll"
  : > "$ohos_pwsh_sdk/sysroot/.keep"
  : > "$ohos_pwsh_sdk/build/cmake/ohos.toolchain.cmake"
  ohos_pwsh_rc=0
  (cd "$ohos_pwsh_parent" && OHOS_NATIVE_SDK="ps sdk with spaces" \
    OHOS_PWSH_SCRIPT="$repo_root/scripts/ohos-env.ps1" pwsh -NoProfile -Command '
. "$env:OHOS_PWSH_SCRIPT"
if ($env:CMAKE_GENERATOR -ne "Ninja") { exit 2 }
$toolchain = $env:CMAKE_TOOLCHAIN_FILE_aarch64_unknown_linux_ohos
if (-not $toolchain) { exit 3 }
# Canonicalize with PowerShell Resolve-Path just like ohos-env.ps1 does (macOS
# /var is a symlink to /private/var, which mktemp -d does not resolve).
$expectedSdk = (Resolve-Path -LiteralPath (Join-Path (Get-Location).Path "ps sdk with spaces")).Path
$normExpected = $expectedSdk.Replace("\", "/")
$normToolchain = $toolchain.Replace("\", "/")
$normExpectedToolchain = (Join-Path $expectedSdk "build/cmake/ohos.toolchain.cmake").Replace("\", "/")
if ($normToolchain -ne $normExpectedToolchain) { exit 4 }
if ((Split-Path -Leaf $toolchain) -ne "ohos.toolchain.cmake") { exit 5 }
if ($env:OHOS_NATIVE_SDK.Replace("\", "/") -ne $normExpected) { exit 6 }
$linker = $env:CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_LINKER
if (-not $linker -or -not (Split-Path -Leaf $linker).StartsWith("ohos-clang")) { exit 7 }
exit 0
') || ohos_pwsh_rc=$?
  if [ "$ohos_pwsh_rc" -ne 0 ]; then
    echo "::error::scripts/ohos-env.ps1 failed the pwsh smoke (Ninja default + absolute exports) from a relative spaced SDK: exit $ohos_pwsh_rc" >&2
    exit 1
  fi
  rm -rf "$ohos_pwsh_parent"
  trap - EXIT
fi

echo "OHOS environment and linker wrapper contract OK."

cargo_tree_with_retry() {
  local package="$1"
  shift
  local attempt
  local max_attempts="${CODEWHALE_OHOS_DEP_RETRIES:-3}"
  local delay_seconds="${CODEWHALE_OHOS_DEP_RETRY_DELAY_SECONDS:-10}"
  local err_file
  local output
  local status

  if ! [[ "${max_attempts}" =~ ^[0-9]+$ ]] || ((max_attempts < 1)); then
    echo "CODEWHALE_OHOS_DEP_RETRIES must be an integer greater than or equal to 1." >&2
    return 1
  fi

  err_file="$(mktemp)"
  for ((attempt = 1; attempt <= max_attempts; attempt++)); do
    if output="$(
      cargo tree \
        --locked \
        --package "${package}" \
        --target "${target}" \
        --prefix none \
        "$@" \
        2>"${err_file}"
    )"; then
      rm -f "${err_file}"
      printf '%s\n' "${output}"
      return 0
    else
      status=$?
    fi

    cat "${err_file}" >&2
    if ((attempt >= max_attempts)); then
      rm -f "${err_file}"
      return "${status}"
    fi
    echo "cargo tree for OHOS dependency graph failed (attempt ${attempt}/${max_attempts}); retrying in ${delay_seconds}s..." >&2
    sleep "${delay_seconds}"
  done
}

tree="$(cargo_tree_with_retry "${package}" --all-features --no-dedupe)"

disallowed="$(
  grep -E '^(nix v0\.(28|29)\.|portable-pty v|starlark v|arboard v|keyring v)' <<<"${tree}" || true
)"

if [[ -n "${disallowed}" ]]; then
  {
    echo "::error::OHOS target graph for ${package} includes unsupported dependencies:"
    echo "${disallowed}"
    echo
    echo "The OpenHarmony port avoids the rustyline/starlark/portable-pty/nix chain"
    echo "by target-gating those crates away from target_env=ohos. Keep this graph"
    echo "clean unless a real OHOS-compatible dependency update lands."
  } >&2
  exit 1
fi

echo "OHOS dependency graph OK for ${package} on ${target}."

# codewhale-workflow-js only compiles for OHOS because its
# `cfg(target_env = "ohos")` dependency gate activates rquickjs's `bindgen`
# feature, which forwards to rquickjs-sys so QuickJS bindings are generated at
# build time. Resolve the feature graph for the OHOS target (pure metadata, no
# SDK or target toolchain needed) and fail loudly if either feature edge
# disappears — for example because the target gate was dropped or an rquickjs
# upgrade renamed the feature.
workflow_js_features="$(cargo_tree_with_retry "${workflow_js_package}" --edges features)"

if ! grep -qF 'rquickjs feature "bindgen"' <<<"${workflow_js_features}" \
  || ! grep -qF 'rquickjs-sys feature "bindgen"' <<<"${workflow_js_features}"; then
  {
    echo "::error::OHOS target graph for ${workflow_js_package} lost the rquickjs bindgen feature edges:"
    grep -E '^(rquickjs|rquickjs-sys|rquickjs-core|bindgen)( v| feature)' <<<"${workflow_js_features}" || true
    echo
    echo "crates/workflow-js/Cargo.toml must keep activating rquickjs's \`bindgen\`"
    echo "feature under cfg(target_env = \"ohos\"); rquickjs ships no pre-generated"
    echo "QuickJS bindings for OpenHarmony, so without that edge the crate cannot"
    echo "compile for ${target}."
  } >&2
  exit 1
fi

echo "OHOS rquickjs-sys bindgen feature edge OK for ${workflow_js_package} on ${target}."
