#!/usr/bin/env bash
# Exercise the install/uninstall path contract without building or touching a
# real home directory. In addition to dry-run path coverage, this performs one
# real DESTDIR round trip from a prebuilt binary fixture.

set -Eeuo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
INSTALLER="${SCRIPT_DIR}/install.sh"
UNINSTALLER="${SCRIPT_DIR}/uninstall.sh"
TEST_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/ember-install-paths.XXXXXX")"
TEST_HOME="${TEST_ROOT}/home"
TEST_PATH="/usr/bin:/bin"
APP_ID="io.github.beamiter.ember"

# Keep default-path assertions independent of the caller's desktop session.
export XDG_DATA_HOME=

trap 'rm -rf -- "${TEST_ROOT}"' EXIT
mkdir -p "${TEST_HOME}"

install_dry_run() {
    local destdir="$1"
    shift
    env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${destdir}" \
        CARGO_TARGET_DIR= XDG_DATA_HOME= "${INSTALLER}" --dry-run "$@"
}

uninstall_dry_run() {
    local destdir="$1"
    shift
    env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${destdir}" \
        XDG_DATA_HOME= "${UNINSTALLER}" --dry-run "$@"
}

assert_contains() {
    local label="$1" output="$2" expected="$3"
    if [[ "${output}" != *"${expected}"* ]]; then
        printf 'FAIL: %s did not contain %q\n%s\n' "${label}" "${expected}" "${output}" >&2
        exit 1
    fi
}

assert_same() {
    local label="$1" actual="$2" expected="$3"
    if [[ "${actual}" != "${expected}" ]]; then
        printf 'FAIL: %s differed between identical dry runs\n' "${label}" >&2
        exit 1
    fi
}

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

assert_regular_file() {
    local label="$1" path="$2"
    [[ -f "${path}" ]] || fail "${label} is not a regular file: ${path}"
}

assert_mode() {
    local label="$1" path="$2" expected="$3" actual
    actual="$(stat -c '%a' -- "${path}")"
    [[ "${actual}" == "${expected}" ]] \
        || fail "${label} mode was ${actual}, expected ${expected}: ${path}"
}

assert_absent() {
    local label="$1" path="$2"
    [[ ! -e "${path}" && ! -L "${path}" ]] \
        || fail "${label} was not removed: ${path}"
}

assert_install_uninstall_pair() {
    local label="$1" expected_binary="$2"
    shift 2
    local install_output uninstall_output expected_dir
    install_output="$(install_dry_run "" "$@")"
    mkdir -p "$(dirname -- "${expected_binary}")"
    touch "${expected_binary}"
    uninstall_output="$(uninstall_dry_run "" "$@")"
    expected_dir="${expected_binary%/ember}"

    assert_contains "${label} install" "${install_output}" \
        "Installed ember to ${expected_binary}"
    assert_contains "${label} uninstall target" "${uninstall_output}" \
        "${expected_binary}"
    assert_contains "${label} uninstall" "${uninstall_output}" \
        "Removed ember from ${expected_dir}"
}

# The displayed PATH handoff is executable shell syntax. An apostrophe,
# dollar, backtick, space, and relative/empty existing PATH components must
# remain literal data. Assert the whole command before evaluating the fixture.
path_hint_bin="${TEST_ROOT}/shell hint '\$ \`"
path_hint_existing="relative/bin:${TEST_PATH}:"
path_hint_output="$(
    env HOME="${TEST_HOME}" PATH="${path_hint_existing}" DESTDIR= \
        CARGO_TARGET_DIR= XDG_CONFIG_HOME= XDG_DATA_HOME= \
        "${INSTALLER}" --dry-run --binary "${TEST_ROOT}/unused-fixture" \
        --bin-dir "${path_hint_bin}" --no-desktop
)"
# Match the literal PATH expansion in the displayed command.
# shellcheck disable=SC2016
printf -v expected_path_hint '  export PATH=%q:"$PATH"' "${path_hint_bin}"
assert_contains "shell-safe PATH handoff" "${path_hint_output}" "${expected_path_hint}"
[[ "${path_hint_output}" != *"echo 'export PATH="* ]] \
    || fail "PATH handoff retained a breakable nested echo quote"
path_hint_command=""
while IFS= read -r path_hint_line; do
    if [[ "${path_hint_line}" == '  export PATH='* ]]; then
        [[ -z "${path_hint_command}" ]] || fail "installer emitted multiple PATH commands"
        path_hint_command="${path_hint_line}"
    fi
done <<<"${path_hint_output}"
[[ "${path_hint_command}" == "${expected_path_hint}" ]] \
    || fail "installer PATH handoff differed from its escaped form"
/bin/bash -n <<<"${path_hint_command}" || fail "PATH handoff is invalid Bash syntax"
path_hint_actual="$(
    PATH="${path_hint_existing}" /bin/bash --noprofile --norc -c \
        "${path_hint_command}"$'\n''printf "%s" "$PATH"'
)"
[[ "${path_hint_actual}" == "${path_hint_bin}:${path_hint_existing}" ]] \
    || fail "PATH handoff expanded directory bytes or changed the existing PATH"

default_install="$(install_dry_run "")"
assert_install_uninstall_pair \
    "default" "${TEST_HOME}/.local/bin/ember"
assert_same "default reinstall plan" "$(install_dry_run "")" "${default_install}"

custom_prefix="${TEST_ROOT}/prefix"
assert_install_uninstall_pair \
    "explicit prefix" "${custom_prefix}/bin/ember" \
    --prefix "${custom_prefix}"

custom_bin="${TEST_ROOT}/custom-bin"
assert_install_uninstall_pair \
    "explicit bin dir" "${custom_bin}/ember" \
    --bin-dir="${custom_bin}"

combined_prefix="${TEST_ROOT}/combined-prefix"
combined_bin="${TEST_ROOT}/combined-bin"
assert_install_uninstall_pair \
    "combined overrides" "${combined_bin}/ember" \
    --prefix="${combined_prefix}" --bin-dir "${combined_bin}"

custom_data="${TEST_ROOT}/custom-data"
custom_data_install="$(install_dry_run "" --data-dir "${custom_data}")"
assert_contains "explicit data dir install" "${custom_data_install}" \
    "${custom_data}/applications/${APP_ID}.desktop"
mkdir -p "${custom_data}/applications"
touch "${custom_data}/applications/${APP_ID}.desktop"
custom_data_uninstall="$(uninstall_dry_run "" --data-dir "${custom_data}")"
assert_contains "explicit data dir uninstall" "${custom_data_uninstall}" \
    "${custom_data}/applications/${APP_ID}.desktop"

xdg_data="${TEST_ROOT}/xdg-data"
xdg_data_install="$(
    env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR= \
        CARGO_TARGET_DIR= XDG_DATA_HOME="${xdg_data}" \
        "${INSTALLER}" --dry-run
)"
assert_contains "XDG data dir install" "${xdg_data_install}" \
    "${xdg_data}/applications/${APP_ID}.desktop"
mkdir -p "${xdg_data}/applications"
touch "${xdg_data}/applications/${APP_ID}.desktop"
xdg_data_uninstall="$(
    env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR= \
        XDG_DATA_HOME="${xdg_data}" "${UNINSTALLER}" --dry-run
)"
assert_contains "XDG data dir uninstall" "${xdg_data_uninstall}" \
    "${xdg_data}/applications/${APP_ID}.desktop"

# DESTDIR changes only where files are staged. The launcher must retain the
# runtime path, and uninstall must prepend the same staging root.
stage_root="${TEST_ROOT}/stage"
runtime_prefix="/opt/ember-contract"
runtime_bin="${runtime_prefix}/bin"
mkdir -p "${stage_root}${runtime_bin}"
touch "${stage_root}${runtime_bin}/ember"

stage_install="$(install_dry_run "${stage_root}/" --prefix "${runtime_prefix}")"
stage_uninstall="$(uninstall_dry_run "${stage_root}/" --prefix "${runtime_prefix}")"
assert_contains "DESTDIR staged install" "${stage_install}" \
    "Staged file: ${stage_root}${runtime_bin}/ember"
assert_contains "DESTDIR launcher" "${stage_install}" \
    "Exec=${runtime_bin}/ember"
assert_contains "DESTDIR staged uninstall" "${stage_uninstall}" \
    "${stage_root}${runtime_bin}/ember"
assert_contains "DESTDIR runtime summary" "${stage_uninstall}" \
    "Removed ember from ${runtime_bin}"

stage_custom_bin="/opt/ember-contract-libexec"
mkdir -p "${stage_root}${stage_custom_bin}"
touch "${stage_root}${stage_custom_bin}/ember"
stage_custom_install="$(
    install_dry_run "${stage_root}" \
        --prefix "${runtime_prefix}" --bin-dir "${stage_custom_bin}"
)"
stage_custom_uninstall="$(
    uninstall_dry_run "${stage_root}" \
        --prefix "${runtime_prefix}" --bin-dir "${stage_custom_bin}"
)"
assert_contains "DESTDIR custom-bin install" "${stage_custom_install}" \
    "Staged file: ${stage_root}${stage_custom_bin}/ember"
assert_contains "DESTDIR custom-bin launcher" "${stage_custom_install}" \
    "Exec=${stage_custom_bin}/ember"
assert_contains "DESTDIR custom-bin uninstall" "${stage_custom_uninstall}" \
    "${stage_root}${stage_custom_bin}/ember"

# A release archive or distro packager can use the same installer without a
# Rust toolchain. Exercise actual copies and modes in a private staging root,
# and prove that launcher paths never leak DESTDIR into runtime metadata.
prebuilt_dir="${TEST_ROOT}/prebuilt"
prebuilt_binary="${prebuilt_dir}/ember"
roundtrip_stage="${TEST_ROOT}/roundtrip-stage"
roundtrip_prefix='/opt/ember release \dir $'
roundtrip_bin="${roundtrip_prefix}/bin"
roundtrip_share='/opt/ember data \dir $'
mkdir -p "${prebuilt_dir}"
printf '#!/bin/sh\nprintf "ember release fixture\\n"\n' >"${prebuilt_binary}"
chmod 0600 "${prebuilt_binary}"

roundtrip_install="$(
    env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${roundtrip_stage}" \
        "${INSTALLER}" --binary "${prebuilt_binary}" --prefix "${roundtrip_prefix}" \
        --data-dir "${roundtrip_share}" \
        2>&1
)"
assert_contains "prebuilt install selects fixture" "${roundtrip_install}" \
    "Using prebuilt ember binary: ${prebuilt_binary}"
assert_contains "prebuilt install skips staged cache refresh" "${roundtrip_install}" \
    "Staged install (DESTDIR set); skipping desktop cache refresh."

installed_binary="${roundtrip_stage}${roundtrip_bin}/ember"
installed_desktop="${roundtrip_stage}${roundtrip_share}/applications/${APP_ID}.desktop"
installed_metainfo="${roundtrip_stage}${roundtrip_share}/metainfo/${APP_ID}.metainfo.xml"
installed_svg="${roundtrip_stage}${roundtrip_share}/icons/hicolor/scalable/apps/${APP_ID}.svg"
installed_png_128="${roundtrip_stage}${roundtrip_share}/icons/hicolor/128x128/apps/${APP_ID}.png"
installed_png_256="${roundtrip_stage}${roundtrip_share}/icons/hicolor/256x256/apps/${APP_ID}.png"

for installed_file in \
    "${installed_binary}" \
    "${installed_desktop}" \
    "${installed_metainfo}" \
    "${installed_svg}" \
    "${installed_png_128}" \
    "${installed_png_256}"; do
    assert_regular_file "staged install output" "${installed_file}"
done
cmp -- "${prebuilt_binary}" "${installed_binary}" \
    || fail "staged binary differs from the prebuilt input"
assert_mode "staged binary" "${installed_binary}" 755
for public_file in \
    "${installed_desktop}" \
    "${installed_metainfo}" \
    "${installed_svg}" \
    "${installed_png_128}" \
    "${installed_png_256}"; do
    assert_mode "staged public resource" "${public_file}" 644
done

expected_exec='Exec="/opt/ember release \\\\dir \\$/bin/ember"'
[[ "$(grep -Fxc "${expected_exec}" "${installed_desktop}")" == 2 ]] \
    || fail "desktop main/action Exec paths do not match the runtime binary"
expected_try_exec='TryExec=/opt/ember release \\dir $/bin/ember'
grep -Fxq "${expected_try_exec}" "${installed_desktop}" \
    || fail "desktop TryExec path does not match the runtime binary"
if grep -Fq "${roundtrip_stage}" "${installed_desktop}"; then
    fail "desktop entry leaked DESTDIR into a runtime path"
fi
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "${installed_desktop}"
fi

env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${roundtrip_stage}" \
    "${UNINSTALLER}" --prefix "${roundtrip_prefix}" \
    --data-dir "${roundtrip_share}" >/dev/null
for removed_file in \
    "${installed_binary}" \
    "${installed_desktop}" \
    "${installed_metainfo}" \
    "${installed_svg}" \
    "${installed_png_128}" \
    "${installed_png_256}"; do
    assert_absent "staged uninstall target" "${removed_file}"
done
assert_regular_file "prebuilt source after uninstall" "${prebuilt_binary}"

# Atomic replacement must replace a destination symlink itself, never follow it
# and overwrite an unrelated target. It must also leave no staging artifacts.
symlink_victim="${TEST_ROOT}/must-not-change"
printf 'victim\n' >"${symlink_victim}"
mkdir -p "$(dirname -- "${installed_binary}")"
ln -s -- "${symlink_victim}" "${installed_binary}"
env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${roundtrip_stage}" \
    "${INSTALLER}" --binary "${prebuilt_binary}" --prefix "${roundtrip_prefix}" \
    --no-desktop >/dev/null
assert_regular_file "atomically replaced destination" "${installed_binary}"
[[ ! -L "${installed_binary}" ]] \
    || fail "binary install followed or retained the destination symlink"
[[ "$(<"${symlink_victim}")" == victim ]] \
    || fail "binary install overwrote the destination symlink target"
cmp -- "${prebuilt_binary}" "${installed_binary}" \
    || fail "atomically replaced binary differs from its source"
shopt -s nullglob
binary_temps=("${installed_binary%/*}/.ember.install."*)
desktop_temps=("${roundtrip_stage}${roundtrip_share}/applications/.${APP_ID}.desktop.install."*)
shopt -u nullglob
(( ${#binary_temps[@]} == 0 )) || fail "binary install left temporary files"
(( ${#desktop_temps[@]} == 0 )) || fail "desktop install left temporary files"
env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${roundtrip_stage}" \
    "${UNINSTALLER}" --prefix "${roundtrip_prefix}" >/dev/null

# The pinned descriptor must name a non-empty artifact. Fail before creating
# the staged binary directory so a typo cannot leave a partial installation.
empty_prebuilt="${prebuilt_dir}/empty-ember"
: >"${empty_prebuilt}"
empty_stage="${TEST_ROOT}/empty-stage"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${empty_stage}" \
    "${INSTALLER}" --binary "${empty_prebuilt}" --prefix /opt/empty-ember \
    --no-desktop >"${TEST_ROOT}/empty-prebuilt.log" 2>&1; then
    fail "installer accepted an empty prebuilt binary"
fi
assert_contains "empty prebuilt file diagnostic" \
    "$(<"${TEST_ROOT}/empty-prebuilt.log")" "prebuilt binary must not be empty"
assert_absent "empty prebuilt staged target" \
    "${empty_stage}/opt/empty-ember/bin/ember"

# Existing symlink ancestors are forbidden only inside a non-root DESTDIR.
# This catches staging escape attempts before the binary commit.
ancestor_stage="${TEST_ROOT}/ancestor-stage"
ancestor_victim="${TEST_ROOT}/ancestor-victim"
mkdir -p "${ancestor_stage}" "${ancestor_victim}"
ln -s -- "${ancestor_victim}" "${ancestor_stage}/opt"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${ancestor_stage}" \
    "${INSTALLER}" --binary "${prebuilt_binary}" --prefix /opt/escaped-ember \
    --no-desktop >"${TEST_ROOT}/ancestor.log" 2>&1; then
    fail "installer accepted a symbolic-link ancestor below DESTDIR"
fi
assert_contains "staging ancestor diagnostic" "$(<"${TEST_ROOT}/ancestor.log")" \
    "symbolic-link ancestor"
[[ -z "$(find "${ancestor_victim}" -mindepth 1 -print -quit)" ]] \
    || fail "staging ancestor validation wrote outside DESTDIR"

# Public resources use the same atomic replacement rule as the binary: replace
# a hostile destination link itself and never touch its target.
# All nested resource directories need the same preflight as the data root.
# The applications case also pins the legacy-launcher deletion boundary.
for resource_link in \
    applications metainfo icons icons/hicolor icons/hicolor/scalable/apps \
    icons/hicolor/128x128/apps icons/hicolor/256x256/apps; do
    nested_root="$(mktemp -d "${TEST_ROOT}/nested-resource.XXXXXX")"
    nested_stage="${nested_root}/stage"
    nested_victim="${nested_root}/outside"
    nested_link="${nested_stage}/opt/ember/share/${resource_link}"
    mkdir -p "$(dirname -- "${nested_link}")" "${nested_victim}"
    ln -s -- "${nested_victim}" "${nested_link}"
    printf 'outside legacy launcher\n' \
        >"${nested_victim}/io.github.beamiter.jterm2.desktop"
    if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${nested_stage}" \
        "${INSTALLER}" --binary "${prebuilt_binary}" --prefix /opt/ember \
        >"${nested_root}/install.log" 2>&1; then
        fail "installer accepted nested resource symlink: ${resource_link}"
    fi
    assert_contains "nested resource diagnostic" "$(<"${nested_root}/install.log")" \
        "symbolic-link ancestor"
    assert_absent "binary before failed resource preflight" \
        "${nested_stage}/opt/ember/bin/ember"
    [[ "$(<"${nested_victim}/io.github.beamiter.jterm2.desktop")" == \
        'outside legacy launcher' ]] || fail "installer deleted an outside legacy launcher"
    [[ "$(find "${nested_victim}" -mindepth 1 -maxdepth 1 | wc -l)" -eq 1 ]] \
        || fail "installer wrote resource files outside DESTDIR"
done

resource_stage="${TEST_ROOT}/resource-stage"
resource_prefix="/opt/ember-resource"
resource_victim="${TEST_ROOT}/resource-victim"
resource_metainfo="${resource_stage}${resource_prefix}/share/metainfo/${APP_ID}.metainfo.xml"
printf 'resource victim\n' >"${resource_victim}"
mkdir -p "$(dirname -- "${resource_metainfo}")"
ln -s -- "${resource_victim}" "${resource_metainfo}"
env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${resource_stage}" \
    "${INSTALLER}" --binary "${prebuilt_binary}" --prefix "${resource_prefix}" >/dev/null
assert_regular_file "atomically replaced metainfo" "${resource_metainfo}"
[[ ! -L "${resource_metainfo}" ]] || fail "metainfo destination remained a symlink"
[[ "$(<"${resource_victim}")" == "resource victim" ]] \
    || fail "metainfo install overwrote a symlink target"
env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${resource_stage}" \
    "${UNINSTALLER}" --prefix "${resource_prefix}" >/dev/null

# A failed resource publication or final binary rename must restore the whole
# previous generation, including inode ownership and modes. These are explicit
# fault injections; the installed files are controlled synthetic fixtures.
for failure_at in 2 6; do
    transaction_root="${TEST_ROOT}/transaction-${failure_at}"
    transaction_stage="${transaction_root}/stage"
    transaction_prefix="/opt/ember-transaction"
    transaction_tools="${transaction_root}/tools"
    transaction_state="${transaction_root}/mv-count"
    mkdir -p "${transaction_tools}"
    env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${transaction_stage}" \
        "${INSTALLER}" --binary "${prebuilt_binary}" \
        --prefix "${transaction_prefix}" --no-config >/dev/null
    transaction_share="${transaction_stage}${transaction_prefix}/share"
    transaction_targets=(
        "${transaction_share}/applications/${APP_ID}.desktop"
        "${transaction_share}/metainfo/${APP_ID}.metainfo.xml"
        "${transaction_share}/icons/hicolor/scalable/apps/${APP_ID}.svg"
        "${transaction_share}/icons/hicolor/128x128/apps/${APP_ID}.png"
        "${transaction_share}/icons/hicolor/256x256/apps/${APP_ID}.png"
        "${transaction_stage}${transaction_prefix}/bin/ember"
    )
    transaction_identities=()
    for index in "${!transaction_targets[@]}"; do
        printf 'previous generation %s\n' "${index}" >"${transaction_targets[index]}"
        chmod 0600 "${transaction_targets[index]}"
        transaction_identities+=("$(stat -c '%d:%i:%u:%g' -- "${transaction_targets[index]}")")
    done
    # shellcheck disable=SC2016
    printf '%s\n' \
        '#!/bin/sh' \
        'set -eu' \
        'state=${EMBER_TRANSACTION_STATE:?}' \
        'count=0' \
        '[ ! -f "$state" ] || read -r count <"$state"' \
        'count=$((count + 1))' \
        'printf "%s\n" "$count" >"$state"' \
        'if [ "$count" -eq "${EMBER_TRANSACTION_FAIL_AT:?}" ]; then' \
        '    : >"$state.fired"' \
        '    exit 74' \
        'fi' \
        'exec /usr/bin/mv "$@"' \
        >"${transaction_tools}/mv"
    chmod 0755 "${transaction_tools}/mv"
    if env HOME="${TEST_HOME}" PATH="${transaction_tools}:${TEST_PATH}" \
        DESTDIR="${transaction_stage}" EMBER_TRANSACTION_STATE="${transaction_state}" \
        EMBER_TRANSACTION_FAIL_AT="${failure_at}" \
        "${INSTALLER}" --binary "${prebuilt_binary}" \
        --prefix "${transaction_prefix}" --no-config \
        >"${transaction_root}/failure.log" 2>&1; then
        fail "installer accepted generation publication failure ${failure_at}"
    fi
    [[ -f "${transaction_state}.fired" ]] || fail "transaction injection did not run"
    for index in "${!transaction_targets[@]}"; do
        [[ "$(<"${transaction_targets[index]}")" == "previous generation ${index}" ]] \
            || fail "transaction failure changed ${transaction_targets[index]}"
        [[ "$(stat -c '%a' -- "${transaction_targets[index]}")" == 600 ]] \
            || fail "transaction failure changed a previous mode"
        [[ "$(stat -c '%d:%i:%u:%g' -- "${transaction_targets[index]}")" == \
            "${transaction_identities[index]}" ]] \
            || fail "transaction failure changed a previous inode or owner"
    done
    [[ -z "$(find "${transaction_stage}" \( -name '*.install.*' -o -name '*.rollback.*' \) -print -quit)" ]] \
        || fail "transaction rollback left staging or backup artifacts"
done

# Force a signal after the same-directory temporary has been populated but
# before rename. EXIT cleanup must remove the temp and leave the old target.
interrupt_tools="${TEST_ROOT}/interrupt-tools"
interrupt_stage="${TEST_ROOT}/interrupt-stage"
interrupt_prefix="/opt/ember-interrupt"
interrupt_binary="${interrupt_stage}${interrupt_prefix}/bin/ember"
mkdir -p "${interrupt_tools}" "$(dirname -- "${interrupt_binary}")"
printf 'old interrupt ember\n' >"${interrupt_binary}"
# The single-quoted parameter references belong to the generated helper.
# shellcheck disable=SC2016
printf '%s\n' \
    '#!/bin/sh' \
    'set -eu' \
    '/usr/bin/cat "$@"' \
    'kill -TERM "${PPID}"' \
    >"${interrupt_tools}/cat"
chmod 0755 "${interrupt_tools}/cat"
if {
    env HOME="${TEST_HOME}" PATH="${interrupt_tools}:${TEST_PATH}" \
        DESTDIR="${interrupt_stage}" "${INSTALLER}" --binary "${prebuilt_binary}" \
        --prefix "${interrupt_prefix}" --no-desktop
} >"${TEST_ROOT}/interrupt.log" 2>&1; then
    fail "interrupted installer unexpectedly succeeded"
fi
[[ "$(<"${interrupt_binary}")" == 'old interrupt ember' ]] \
    || fail "pre-rename interruption replaced the old binary"
shopt -s nullglob
interrupt_temps=("${interrupt_binary%/*}/.ember.install."*)
shopt -u nullglob
(( ${#interrupt_temps[@]} == 0 )) \
    || fail "pre-rename interruption left a binary temporary"

prebuilt_symlink="${prebuilt_dir}/ember-link"
ln -s -- "${prebuilt_binary}" "${prebuilt_symlink}"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${roundtrip_stage}" \
    "${INSTALLER}" --binary "${prebuilt_symlink}" --prefix "${roundtrip_prefix}" \
    >"${TEST_ROOT}/symlink-binary.log" 2>&1; then
    fail "installer accepted a symlinked prebuilt binary"
fi
assert_contains "symlinked prebuilt diagnostic" \
    "$(<"${TEST_ROOT}/symlink-binary.log")" \
    "prebuilt binary must not be a symbolic link: ${prebuilt_symlink}"
assert_regular_file "symlink target after rejection" "${prebuilt_binary}"

missing_binary="${TEST_ROOT}/does-not-exist/ember"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${roundtrip_stage}" \
    "${INSTALLER}" --binary "${missing_binary}" --prefix "${roundtrip_prefix}" \
    >"${TEST_ROOT}/missing-binary.log" 2>&1; then
    fail "installer accepted a missing prebuilt binary"
fi
assert_contains "missing prebuilt diagnostic" \
    "$(<"${TEST_ROOT}/missing-binary.log")" \
    "prebuilt binary is not a regular file: ${missing_binary}"

if install_dry_run "" --binary= >"${TEST_ROOT}/empty-binary.log" 2>&1; then
    fail "installer accepted an empty --binary path"
fi
assert_contains "empty prebuilt diagnostic" \
    "$(<"${TEST_ROOT}/empty-binary.log")" \
    "--binary must not be empty"

if install_dry_run "" --prefix '/opt/ember=invalid' \
    >"${TEST_ROOT}/invalid-desktop-path.log" 2>&1; then
    fail "installer accepted '=' in a desktop executable path"
fi
assert_contains "invalid desktop executable diagnostic" \
    "$(<"${TEST_ROOT}/invalid-desktop-path.log")" \
    "desktop executable path must not contain '='"

if install_dry_run "" --prefix '/opt/ember%invalid' \
    >"${TEST_ROOT}/percent-desktop-path.log" 2>&1; then
    fail "installer accepted '%' in a desktop executable path"
fi
assert_contains "invalid percent executable diagnostic" \
    "$(<"${TEST_ROOT}/percent-desktop-path.log")" \
    "desktop executable path must not contain '%'"

invalid_stage="${TEST_ROOT}/invalid-desktop-stage"
invalid_prefix='/opt/ember=invalid'
sentinel_binary="${invalid_stage}${invalid_prefix}/bin/ember"
mkdir -p "$(dirname -- "${sentinel_binary}")"
printf 'old ember\n' >"${sentinel_binary}"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${invalid_stage}" \
    "${INSTALLER}" --binary "${prebuilt_binary}" --prefix "${invalid_prefix}" \
    >"${TEST_ROOT}/desktop-preflight.log" 2>&1; then
    fail "installer accepted an invalid desktop executable path"
fi
[[ "$(<"${sentinel_binary}")" == 'old ember' ]] \
    || fail "desktop preflight failure replaced the old binary"

for bad_path in '/opt/ember/../escape' '/opt/ember/'$'bad\npath'; do
    if install_dry_run "${stage_root}" --prefix "${bad_path}" \
        >"${TEST_ROOT}/bad-install-path.log" 2>&1; then
        fail "installer accepted unsafe prefix ${bad_path@Q}"
    fi
    if uninstall_dry_run "${stage_root}" --prefix "${bad_path}" \
        >"${TEST_ROOT}/bad-uninstall-path.log" 2>&1; then
        fail "uninstaller accepted unsafe prefix ${bad_path@Q}"
    fi
done
assert_contains "parent path diagnostic" \
    "$(install_dry_run "${stage_root}" --prefix '/opt/ember/../escape' 2>&1 || true)" \
    "--prefix must not contain '..' path components"

if install_dry_run "${stage_root}/../escape" --prefix /opt/ember \
    >"${TEST_ROOT}/bad-destdir.log" 2>&1; then
    fail "installer accepted a DESTDIR with a parent component"
fi
assert_contains "DESTDIR parent diagnostic" "$(<"${TEST_ROOT}/bad-destdir.log")" \
    "DESTDIR must not contain '..' path components"

for command in install_dry_run uninstall_dry_run; do
    for option in --bin-dir= --data-dir=; do
        if "${command}" "" "${option}" >"${TEST_ROOT}/empty-option.log" 2>&1; then
            fail "${command} accepted an empty ${option}"
        fi
        assert_contains "empty option diagnostic" \
            "$(<"${TEST_ROOT}/empty-option.log")" \
            "${option%=} must not be empty"
    done
done

# `/` is a meaningful, explicitly supplied staging root even though removing
# its trailing slash yields an empty concatenation prefix.
root_stage_install="$(install_dry_run / --prefix /opt/ember-root)"
assert_contains "root DESTDIR cache policy" "${root_stage_install}" \
    "Staged install (DESTDIR set); skipping desktop cache refresh."
assert_contains "root DESTDIR summary" "${root_stage_install}" \
    "Staged file: /opt/ember-root/bin/ember"

# Lexically harmless dot components and Unicode remain valid path spellings.
portable_path='/opt/./火焰 terminal'
assert_contains "Unicode path accepted" \
    "$(install_dry_run "${stage_root}" --prefix "${portable_path}")" \
    "Installed ember to ${portable_path}/bin/ember"

uninstall_link_stage="${TEST_ROOT}/uninstall-link-stage"
uninstall_link_victim="${TEST_ROOT}/uninstall-link-victim"
uninstall_link_prefix="/opt/ember-uninstall-link"
mkdir -p "${uninstall_link_stage}" \
    "${uninstall_link_victim}/ember-uninstall-link/bin"
printf 'outside ember\n' \
    >"${uninstall_link_victim}/ember-uninstall-link/bin/ember"
ln -s -- "${uninstall_link_victim}" "${uninstall_link_stage}/opt"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" \
    DESTDIR="${uninstall_link_stage}" "${UNINSTALLER}" \
    --prefix "${uninstall_link_prefix}" >"${TEST_ROOT}/uninstall-link.log" 2>&1; then
    fail "uninstaller followed a symbolic-link ancestor below DESTDIR"
fi
assert_contains "uninstall ancestor diagnostic" \
    "$(<"${TEST_ROOT}/uninstall-link.log")" \
    "staged uninstall path contains a symbolic-link ancestor"
[[ "$(<"${uninstall_link_victim}/ember-uninstall-link/bin/ember")" == \
    'outside ember' ]] || fail "uninstaller removed a file outside DESTDIR"

# A symlinked DESTDIR root used to evade `-L` when spelled as `link/.` or with
# repeated trailing separators. Normalize that spelling and inspect the full
# existing root chain before install or uninstall can touch the victim.
root_link="${TEST_ROOT}/destdir-root-link"
root_victim="${TEST_ROOT}/destdir-root-victim"
root_prefix="/opt/ember-destdir-root"
root_binary="${root_victim}${root_prefix}/bin/ember"
mkdir -p "${root_victim}"
ln -s -- "${root_victim}" "${root_link}"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${root_link}/." \
    "${INSTALLER}" --binary "${prebuilt_binary}" --prefix "${root_prefix}" \
    --no-desktop >"${TEST_ROOT}/root-link-install.log" 2>&1; then
    fail "installer accepted a symlinked DESTDIR root disguised with /."
fi
assert_contains "symlinked DESTDIR install diagnostic" \
    "$(<"${TEST_ROOT}/root-link-install.log")" \
    "DESTDIR path contains a symbolic-link component"
[[ -z "$(find "${root_victim}" -mindepth 1 -print -quit)" ]] \
    || fail "symlinked DESTDIR install wrote outside its staging boundary"

mkdir -p "$(dirname -- "${root_binary}")"
printf 'outside root ember\n' >"${root_binary}"
if env HOME="${TEST_HOME}" PATH="${TEST_PATH}" DESTDIR="${root_link}//" \
    "${UNINSTALLER}" --prefix "${root_prefix}" \
    >"${TEST_ROOT}/root-link-uninstall.log" 2>&1; then
    fail "uninstaller accepted a symlinked DESTDIR root with trailing separators"
fi
assert_contains "symlinked DESTDIR uninstall diagnostic" \
    "$(<"${TEST_ROOT}/root-link-uninstall.log")" \
    "DESTDIR path contains a symbolic-link component"
[[ "$(<"${root_binary}")" == 'outside root ember' ]] \
    || fail "symlinked DESTDIR uninstall removed an outside binary"

printf 'install/uninstall path contract: ok\n'

# Exercise the shared repeat-install and recoverable configuration policy.
bash "${SCRIPT_DIR}/test-install-upgrade.sh"
