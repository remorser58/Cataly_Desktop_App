#!/bin/sh
# Run the offline backend gate from an installed, native macOS toolchain.
set -eu

fail() { printf '%s\n' "$*" >&2; exit 1; }
probe=false
engine=
if [ "${1:-}" = --probe ]; then
    probe=true
    shift
    case ${1:-} in
        /*) engine=$1; shift ;;
    esac
fi
[ "$#" -eq 0 ] || fail "Usage: $0 [--probe [/absolute/omp]]"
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
run_tests() {
    if ! cargo_native test "$@" -- --format pretty --color never > "$report"; then
        /bin/cat "$report" >&2
        fail 'The native backend tests failed.'
    fi
    /bin/cat "$report"
}

# A missing cfg-gated test, ignored test, or empty test binary is not a pass.
require_passed() {
    for name do
        /usr/bin/grep -Fxq "test $name ... ok" "$report" || fail "Required native test did not pass: $name"
    done
}

run_tests -p cataly-core -p cataly-protocol -p cataly-host --tests
require_passed \
    connection::tests::unavailable_roles_do_not_exchange_openings_or_resume \
    macos_rejects_unavailable_roles_before_even_resolving_the_host \
    macos_accepts_system_paths_but_not_links_or_writable_ancestors \
    project::darwin::long_unicode_names_produce_a_partial_listing_that_fits_the_wire \
    probe::receipt::storage::batch_names_cannot_resolve_through_an_alias_or_escape_the_directory \
    oversized_requests_keep_review_state_and_request_ids \
    review_reopens_verify_before_using_warm_snapshots_and_keep_old_pins \
    continued_review_pins_original_session_and_needs_the_exact_ancestor \
    pending_receipt_round_trips_and_existing_targets_are_preserved \
    backup_rejects_busy_linked_and_damaged_sources_without_partial_targets \
    probe::local::journal::snapshot::tests::nested_busy_or_unlisted_sources_leave_no_destination \
    probe::local::journal::writer::competing_writer_and_replacement_do_not_inherit_authority \
    aliased_spellings_never_reach_or_nest_inside_the_records \
    probe::local::journal::snapshot::stage::tests::late_dangling_link_at_the_target_is_never_replaced \
    discovery_reports_this_builds_roles_and_limits_without_claiming_readiness \
    the_launcher_refuses_every_role_and_receipt_discovery_omits \
    files_v2_native_client recovery_v2_native_client viewport_v2_native_client

cargo_native build -p cataly-host --bin cataly-host --example offline_review --example offline_recovery
built=$CARGO_TARGET_DIR/$native/debug
"$built/examples/offline_review" "$built/cataly-host"
"$built/examples/offline_recovery" "$built/cataly-host"
if "$probe"; then
    run_tests -p cataly-host --features macos-probe --bin cataly-host \
        --test host_launch --test desktop --test native_wire --test macos_probe --test capabilities
    require_passed engine_v2_native_client \
        workspace_v2_native_client_without_hints \
        workspace_v2_native_client_failed_session_with_hints \
        session_watch_is_available_without_starting_a_worker \
        raw_clients_sharing_one_socket_stay_snapshot_only \
        ipc::tests::duplicated_hint_restores_control_and_a_distinct_writer_is_nonblocking \
        probe::sessions::changes::tests::collapses_rearms_and_disables \
        probe::sessions::changes::tests::full_socket_disables_hints_without_waiting \
        probe::sessions::end_tests::losing_one_engine_keeps_the_other_rows_decodable \
        discovery_reports_this_builds_roles_and_limits_without_claiming_readiness \
        the_launcher_refuses_every_role_and_receipt_discovery_omits \
        probe::darwin::tests::profile_refuses_network_fork_and_outside_files_in_a_real_child \
        probe::darwin::tests::descriptor_table_reports_open_files \
        tests::macos_engine_check_reports_missing \
        tests::macos_engine_rejects_relative_and_untrusted_paths \
        tests::macos_engine_denies_actions_without_writes \
        tests::macos_engine_rejects_receipt_before_resolving_host \
        tests::macos_engine_check_and_cli_use_confined_peer \
        tests::macos_sessions_and_workspace_use_confined_peers \
        tests::macos_session_roles_reject_missing_engine_and_excess_capacity \
        probe::memory::darwin::tests::native_memory_sample_is_available
    if [ -n "$engine" ]; then
        export CATALY_OMP="$engine"
        cargo_native test -p cataly-host --features macos-probe --test macos_probe -- \
            --ignored --exact tests::macos_engine_check_live_omp --format pretty --color never > "$report" ||
            { /bin/cat "$report" >&2; fail 'Live OMP diagnostic failed.'; }
        require_passed tests::macos_engine_check_live_omp
    fi
fi
printf 'Passed native macOS backend gate (%s, probe=%s).\n' "$native" "$probe"
