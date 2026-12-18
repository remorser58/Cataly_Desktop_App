#!/bin/sh
# Run the offline backend gate from an installed, native macOS toolchain.
set -eu

fail() { printf '%s\n' "$*" >&2; exit 1; }
[ "$#" -eq 0 ] || fail "Usage: $0"
[ "$(/usr/bin/uname -s)" = Darwin ] || fail 'This gate requires native macOS.'
[ "$(/usr/bin/id -u)" != 0 ] || fail 'Run as an unprivileged developer account.'

translated=$(/usr/sbin/sysctl -in sysctl.proc_translated) || fail 'Cannot determine Rosetta status.'
case $translated in
    0|'') ;;
    *) fail 'Run without Rosetta translation.' ;;
esac
arm=$(/usr/sbin/sysctl -in hw.optional.arm64) || fail 'Cannot determine Mac hardware architecture.'
case "$(/usr/bin/uname -m):$arm" in
    arm64:1) native=aarch64-apple-darwin ;;
    x86_64:0|x86_64:) native=x86_64-apple-darwin ;;
    *) fail 'Run natively on Apple Silicon or Intel macOS.' ;;
esac

case ${HOME:-} in
    /*) ;;
    *) fail 'HOME must be an absolute path.' ;;
esac
unset CDPATH
home_root=$(cd -P "$HOME" && pwd -P)
cd -P "$(/usr/bin/dirname "$0")/.."

# Frozen Cargo operations must not be preceded by rustup installing a toolchain.
export RUSTUP_AUTO_INSTALL=0
for tool in cargo rustc; do
    version=$("$tool" -vV) || fail 'An installed native toolchain is required.'
    printf '%s\n' "$version" | /usr/bin/grep -Fxq "host: $native" ||
        fail "$tool does not report the native host triple $native."
done

umask 077
scratch=$(/usr/bin/mktemp -d "$home_root/.cataly-macos.XXXXXXXX")
cleanup() {
    code=$?
    trap - 0
    /bin/rm -rf "$scratch" || exit 1
    exit "$code"
}
trap cleanup 0
trap 'exit 1' HUP INT TERM
export CARGO_TARGET_DIR="$scratch/target" TMPDIR="$scratch/tmp"
/bin/mkdir "$TMPDIR"

cargo_native() {
    subcommand=$1
    shift
    cargo "$subcommand" --frozen --target "$native" "$@"
}
report=$scratch/native-tests.log
if cargo_native test -p cataly-core -p cataly-protocol -p cataly-host --tests -- --format pretty --color never > "$report"; then
    /bin/cat "$report"
else
    /bin/cat "$report" >&2
    fail 'The native backend tests failed.'
fi

# A missing cfg-gated test, ignored test, or empty test binary is not a pass.
for name in \
    connection::tests::unavailable_roles_do_not_exchange_openings_or_resume \
    macos_rejects_unavailable_roles_before_even_resolving_the_host \
    macos_accepts_system_paths_but_not_links_or_writable_ancestors \
    project::darwin::long_unicode_names_produce_a_partial_listing_that_fits_the_wire \
    probe::receipt::storage::batch_names_cannot_resolve_through_an_alias_or_escape_the_directory \
    oversized_requests_keep_review_state_and_request_ids \
    review_reopens_verify_before_using_warm_snapshots_and_keep_old_pins \
    continued_review_pins_original_session_and_needs_the_exact_ancestor \
    files_v2_native_client recovery_v2_native_client viewport_v2_native_client; do
    /usr/bin/grep -Fxq "test $name ... ok" "$report" || fail "Required native test did not pass: $name"
done

cargo_native build -p cataly-host --bin cataly-host --example offline_review --example offline_recovery
built=$CARGO_TARGET_DIR/$native/debug
"$built/examples/offline_review" "$built/cataly-host"
"$built/examples/offline_recovery" "$built/cataly-host"
printf 'Passed native macOS backend gate (%s).\n' "$native"
