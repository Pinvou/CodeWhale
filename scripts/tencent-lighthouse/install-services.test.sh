#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp_dir="$(mktemp -d)"
trap 'rm -rf "${tmp_dir}"' EXIT

fixture="${tmp_dir}/repo"
fake_bin="${tmp_dir}/bin"
fake_fs="${tmp_dir}/fake-fs"
install_root="${tmp_dir}/opt/codewhale"
mkdir -p "${fixture}/scripts/tencent-lighthouse" "${fixture}/integrations" \
  "${fixture}/deploy/tencent-lighthouse" "${fake_bin}" "${fake_fs}" "${install_root}"

cp "${repo_root}/scripts/tencent-lighthouse/install-services.sh" \
  "${fixture}/scripts/tencent-lighthouse/install-services.sh"
# Sandbox only the copied script's root gate; fake install/sudo keep all writes in tmp_dir.
sed -i.bak 's/\[\[ "${EUID}" -ne 0 \]\]/[[ "${FAKE_INSTALL_TEST_BYPASS_ROOT:-0}" != "1" \&\& "${EUID}" -ne 0 ]]/' \
  "${fixture}/scripts/tencent-lighthouse/install-services.sh"
rm -f "${fixture}/scripts/tencent-lighthouse/install-services.sh.bak"
grep -q 'FAKE_INSTALL_TEST_BYPASS_ROOT' "${fixture}/scripts/tencent-lighthouse/install-services.sh"

for pkg in bridge-core feishu-bridge telegram-bridge; do
  cp -R "${repo_root}/integrations/${pkg}" "${fixture}/integrations/${pkg}"
  rm -rf "${fixture}/integrations/${pkg}/node_modules"
done
cp -R "${repo_root}/deploy/tencent-lighthouse/systemd" "${fixture}/deploy/tencent-lighthouse/systemd"
cp -R "${repo_root}/deploy/tencent-lighthouse/examples" "${fixture}/deploy/tencent-lighthouse/examples"

# Local developer leftovers that must never be promoted into the install root.
printf 'local env secret\n' >"${fixture}/integrations/telegram-bridge/.env"
mkdir -p "${fixture}/integrations/telegram-bridge/node_modules/local-sentinel"
printf 'host-only module\n' >"${fixture}/integrations/telegram-bridge/node_modules/local-sentinel/index.js"

cat >"${fake_bin}/sudo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "-u" ]]; then
  shift 2
fi
exec "$@"
EOF

cat >"${fake_bin}/npm" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
prefix=""
while (($# > 0)); do
  case "$1" in
    --prefix) prefix="$2"; shift 2 ;;
    *) shift ;;
  esac
done
[[ -n "${prefix}" ]] || { echo "fake npm expected --prefix" >&2; exit 2; }
if [[ "${FAKE_NPM_FAIL:-0}" == "1" ]]; then
  echo "simulated npm failure" >&2
  exit 42
fi
mkdir -p "${prefix}/node_modules"
EOF

cat >"${fake_bin}/chown" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF

cat >"${fake_bin}/systemctl" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF

cat >"${fake_bin}/install" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
dir_mode=0
positionals=()
while (($# > 0)); do
  case "$1" in
    -d) dir_mode=1; shift ;;
    -m|-o|-g) [[ $# -ge 2 ]] || exit 2; shift 2 ;;
    -*) echo "fake install: unsupported flag $1" >&2; exit 2 ;;
    *) positionals+=("$1"); shift ;;
  esac
done
[[ ${#positionals[@]} -ge 1 ]] || exit 2
last_index=$((${#positionals[@]} - 1))
raw_dest="${positionals[$last_index]}"
case "${raw_dest}" in
  /etc/*|/var/lib/*) dest="${FAKE_FS_ROOT}${raw_dest}" ;;
  *) dest="${raw_dest}" ;;
esac
if [[ "${dir_mode}" -eq 1 ]]; then
  mkdir -p "${dest}"
  exit 0
fi
[[ "${last_index}" -eq 1 ]] || { echo "fake install: expected one source" >&2; exit 2; }
mkdir -p "$(dirname "${dest}")"
cp "${positionals[0]}" "${dest}"
EOF
chmod +x "${fake_bin}/sudo" "${fake_bin}/npm" "${fake_bin}/chown" "${fake_bin}/systemctl" "${fake_bin}/install"

run_install() {
  local bridge="$1" npm_fail="${2:-0}"
  FAKE_INSTALL_TEST_BYPASS_ROOT=1 \
  FAKE_FS_ROOT="${fake_fs}" \
  FAKE_NPM_FAIL="${npm_fail}" \
  CODEWHALE_USER="$(id -un)" \
  CODEWHALE_ROOT="${install_root}" \
  CODEWHALE_BRIDGE="${bridge}" \
  PATH="${fake_bin}:${PATH}" \
    bash "${fixture}/scripts/tencent-lighthouse/install-services.sh" >/dev/null
}

assert_no_leftover_dirs() {
  local path
  shopt -s nullglob
  for path in "${install_root}"/*.stage.* "${install_root}"/*.previous.*; do
    echo "leftover staging/previous dir: ${path}" >&2
    exit 1
  done
  shopt -u nullglob
}

assert_importable() {
  local lib_path="$1"
  env -i PATH="${PATH}" HOME="${tmp_dir}/home" TARGET_LIB="file://${lib_path}" \
    node --input-type=module -e 'await import(process.env.TARGET_LIB)'
}

# Negative control: a bridge-only copy reproduces ERR_MODULE_NOT_FOUND.
mkdir -p "${tmp_dir}/old-layout/bridge"
cp -R "${fixture}/integrations/telegram-bridge/." "${tmp_dir}/old-layout/bridge/"
if assert_importable "${tmp_dir}/old-layout/bridge/src/lib.mjs" 2>"${tmp_dir}/old-layout.err"; then
  echo "negative control unexpectedly imported bridge without bridge-core" >&2
  exit 1
fi
grep -q 'bridge-core/src/lib.mjs' "${tmp_dir}/old-layout.err"

# Fresh staged installs for both supported bridges resolve bridge-core from inside BRIDGE_DST.
run_install feishu
run_install telegram

telegram_dst="${install_root}/telegram-bridge"
feishu_dst="${install_root}/bridge"
assert_importable "${telegram_dst}/src/lib.mjs"
assert_importable "${feishu_dst}/src/lib.mjs"
[[ -d "${telegram_dst}/bridge-core" ]]
[[ -f "${telegram_dst}/bridge-core/src/lib.mjs" ]]
[[ -L "${telegram_dst}/src" ]]
[[ ! -e "${install_root}/bridge-core" ]] || { echo "unexpected shared top-level bridge-core" >&2; exit 1; }
[[ ! -e "${telegram_dst}/.env" ]] || { echo "local .env leaked into staged install" >&2; exit 1; }
[[ -f "${telegram_dst}/.env.example" ]] || { echo ".env.example missing from staged install" >&2; exit 1; }
[[ ! -e "${telegram_dst}/telegram-bridge/node_modules/local-sentinel" ]] || {
  echo "local node_modules leaked into staged install" >&2
  exit 1
}
env -i PATH="${PATH}" node "${telegram_dst}/scripts/validate-config.mjs" --help >/dev/null
env -i PATH="${PATH}" node "${feishu_dst}/scripts/validate-config.mjs" --help >/dev/null

# A failing npm ci/install must leave the live bridge and neighboring bridge untouched.
printf 'live feishu sentinel\n' >"${feishu_dst}/feishu-bridge/LIVE_SENTINEL"
printf 'live telegram marker\n' >"${telegram_dst}/telegram-bridge/LIVE_SENTINEL"
printf '\n// pending update marker\n' >>"${fixture}/integrations/telegram-bridge/src/lib.mjs"
if run_install telegram 1 2>"${tmp_dir}/npm-fail.err"; then
  echo "install unexpectedly succeeded when npm failed" >&2
  exit 1
fi
[[ -f "${telegram_dst}/telegram-bridge/LIVE_SENTINEL" ]]
[[ -f "${feishu_dst}/feishu-bridge/LIVE_SENTINEL" ]]
if grep -q 'pending update marker' "${telegram_dst}/src/lib.mjs"; then
  echo "failed npm promoted partial source into live bridge" >&2
  exit 1
fi
assert_no_leftover_dirs

# A broken bridge-core fails the pre-promotion smoke load and keeps the previous tree.
cp "${fixture}/integrations/bridge-core/src/lib.mjs" "${tmp_dir}/bridge-core-lib.orig"
printf 'throw new Error("broken bridge-core");\n' | cat - "${tmp_dir}/bridge-core-lib.orig" \
  >"${fixture}/integrations/bridge-core/src/lib.mjs"
if run_install telegram 0 2>"${tmp_dir}/broken-core.err"; then
  echo "install unexpectedly succeeded with broken bridge-core" >&2
  exit 1
fi
grep -q 'broken bridge-core' "${tmp_dir}/broken-core.err"
[[ -f "${telegram_dst}/telegram-bridge/LIVE_SENTINEL" ]]
if grep -q 'pending update marker' "${telegram_dst}/src/lib.mjs"; then
  echo "broken bridge-core promoted partial source into live bridge" >&2
  exit 1
fi
assert_no_leftover_dirs

# Restoring bridge-core promotes the update and preserves the neighboring bridge.
cp "${tmp_dir}/bridge-core-lib.orig" "${fixture}/integrations/bridge-core/src/lib.mjs"
run_install telegram
grep -q 'pending update marker' "${telegram_dst}/src/lib.mjs"
[[ -f "${feishu_dst}/feishu-bridge/LIVE_SENTINEL" ]]
assert_importable "${telegram_dst}/src/lib.mjs"
assert_no_leftover_dirs

echo "install-services staged bridge-core tests passed"
