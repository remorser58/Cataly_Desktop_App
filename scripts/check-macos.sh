#!/bin/sh
# Run the offline backend gate from an installed, native macOS toolchain.
set -eu

fail() { printf '%s\n' "$*" >&2; exit 1; }
feature=
engine=
live=no
case ${1:-} in
    --probe) feature=macos-probe ;;
    --probe-bundled) feature=macos-bundled-omp ;;
esac
if [ -n "$feature" ]; then
    shift
    case ${1:-} in
        /*) engine=$1; shift ;;
    esac
fi
[ "$#" -eq 0 ] || fail "Usage: $0 [--probe|--probe-bundled [/absolute/omp]]"
[ "$(/usr/bin/uname -s)" = Darwin ] || fail 'This gate requires native macOS.'
[ "$(/usr/bin/id -u)" != 0 ] || fail 'Run as an unprivileged developer account.'

translated=$(/usr/sbin/sysctl -in sysctl.proc_translated) || fail 'Cannot determine Rosetta status.'
case $translated in
    0|'') ;;
    *) fail 'Run without Rosetta translation.' ;;
esac
arm=$(/usr/sbin/sysctl -in hw.optional.arm64) || fail 'Cannot determine Mac hardware architecture.'
machine=$(/usr/bin/uname -m)
case "$machine:$arm" in
    arm64:1) native=aarch64-apple-darwin; arch=arm64 ;;
    x86_64:0|x86_64:) native=x86_64-apple-darwin; arch=x64 ;;
    *) fail 'Run natively on Apple Silicon or Intel macOS.' ;;
esac

# A bundled live check cannot pass by running the ordinary no-addon case.
if [ "$feature" = macos-bundled-omp ] && [ -n "$engine" ]; then
    addon=${engine%/*}/pi_natives.darwin-$arch.node
    if [ ! -f "$addon" ] || [ -L "$addon" ]; then
        fail "Missing regular pi_natives.darwin-$arch.node beside OMP."
    fi
    for component in "$engine" "$addon"; do
        /usr/bin/lipo "$component" -verify_arch "$machine" ||
            fail "Bundled OMP and its addon both need a native $machine slice."
        /usr/bin/codesign --verify --strict "$component" ||
            fail 'Bundled OMP or native addon signature verification failed.'
    done
fi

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
    directory_pages_return_800_names_once_in_bounded_sorted_pages \
    a_page_of_only_skipped_rows_stays_empty_and_the_stream_continues \
    cursors_reject_replay_other_windows_and_wrong_dirs_without_losing_the_stream \
    close_list_open_new_scans_and_window_close_release_the_stream \
    swapping_the_directory_or_root_path_between_pages_is_changed \
    case_aliases_neither_continue_nor_start_a_stream \
    long_unicode_names_carry_over_between_pages_without_loss \
    fork_selection_preserves_raw_bytes_and_scopes_snapshots_to_one_window \
    transcript_viewports_emit_matching_metadata_and_unmodified_text \
    partial_history_never_becomes_a_contiguous_transcript \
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
    bare_discovery_preserves_schema_one_bytes \
    schema_two_adds_only_static_limits_and_diagnostic_policies \
    discovery_rejects_invalid_schema_and_extra_arguments \
    the_launcher_refuses_every_role_and_receipt_discovery_omits \
    files_v2_native_client recovery_v2_native_client viewport_v2_native_client

cargo_native build -p cataly-host --bin cataly-host --example offline_review --example offline_recovery
built=$CARGO_TARGET_DIR/$native/debug
"$built/examples/offline_review" "$built/cataly-host"
"$built/examples/offline_recovery" "$built/cataly-host"
if [ -n "$feature" ]; then
    run_tests -p cataly-host --features "$feature" --bin cataly-host \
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
        bare_discovery_preserves_schema_one_bytes \
        schema_two_adds_only_static_limits_and_diagnostic_policies \
        discovery_rejects_invalid_schema_and_extra_arguments \
        the_launcher_refuses_every_role_and_receipt_discovery_omits \
        probe::darwin::tests::profile_refuses_network_fork_and_outside_files_in_a_real_child \
        probe::darwin::tests::descriptor_table_reports_open_files \
        tests::macos_engine_check_reports_missing \
        tests::macos_engine_rejects_relative_and_untrusted_paths \
        tests::macos_engine_denies_actions_without_writes \
        tests::macos_engine_rejects_receipt_before_resolving_host \
        tests::macos_engine_check_and_cli_use_confined_peer \
        tests::macos_probe_cli_reports_prepare_and_confinement \
        tests::macos_probe_cli_reports_rpc_and_shutdown_stages_without_engine_output \
        tests::macos_natives_sidecar_follows_build_opt_in \
        tests::macos_sessions_and_workspace_use_confined_peers \
        tests::macos_session_roles_reject_missing_engine_and_excess_capacity \
        probe::memory::darwin::tests::native_memory_sample_is_available
    if [ "$feature" = macos-bundled-omp ]; then
        require_passed \
            probe::darwin::tests::bundled_natives_are_mapped_only_when_bound \
            probe::darwin::tests::bundled_natives_never_widen_writers \
            probe::darwin::tests::bundled_natives_in_the_writable_home_are_isolation \
            tests::macos_bundled_natives_reject_unsafe_installs
    fi
    if [ -n "$engine" ]; then
        export CATALY_OMP="$engine"
        cargo_native test -p cataly-host --features "$feature" --test macos_probe -- \
            --ignored --exact tests::macos_engine_check_live_omp --format pretty --color never > "$report" ||
            { /bin/cat "$report" >&2; fail 'Live OMP diagnostic failed.'; }
        require_passed tests::macos_engine_check_live_omp
        live=yes
    fi
fi
printf 'Passed native macOS backend gate (%s, feature=%s, live=%s).\n' "$native" "${feature:-default}" "$live"
