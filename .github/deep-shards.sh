#!/usr/bin/env bash
# Shards of the deep property-test job in `.github/workflows/ci.yml`. The job's
# matrix is generated from the table below, so this is the only list.
#
#   deep-shards.sh matrix        JSON list of shard names; fails if a test file has no shard
#   deep-shards.sh check SHARD   checks that each test of SHARD's file is in exactly one shard
#   deep-shards.sh run SHARD     runs SHARD's tests in release mode (set PROPTEST_CASES)
#
# Each table line is: shard name, crate directory, test file in `<crate>/tests`
# (or `lib` for the crate's unit tests, where only the tests a shard names run deep),
# then libtest name filters. Filters match substrings, so anchor them (`inv09_`,
# not `inv9`); none means the whole file. The filter `--rest` selects every test
# of the file that no other shard of the file selects, so a new test always runs
# somewhere; give it a shard of its own group if it is slow. Every test file of
# the model needs a shard; other crates list only the files worth a deep run.
#
# The invariant groups are spread so that the shards take about the same time;
# the measurements are in the comment on the `deep` job.
set -euo pipefail

SHARDS='
invariants-1    model invariants      inv01_ inv04_ inv07_
invariants-2    model invariants      inv02_ inv03_ inv13_
invariants-3    model invariants      inv05_ inv14_ inv16_
invariants-4    model invariants      inv08_ inv21_
invariants-5    model invariants      inv09_ inv12_
invariants-6    model invariants      inv10_ inv17_ inv18_
invariants-7    model invariants      inv06_ inv19_ inv20_ inv22_
invariants-8    model invariants      --rest
recovery        model recovery_histories
edge_cases      model edge_cases
rules           model rules
open_questions  model open_questions
durability      model durability
self_repair     model self_repair
model           model model
labels          model labels
label-calls     model label_calls
names           model names
provisional     model provisional
gates           model gates
starts          model starts
gate-properties model gate_properties
gate-edges      model gate_edges
gate-seed       model gate_seed
gate-reset      model gate_reset
release         model release
file-lost       model file_lost
kvik-release-loss kvik release_loss_model
cli-verify-loss cli   verify_loss
cli-verify-rebuild cli verify_rebuild
cuts            model cuts
log-properties  log   properties
log-fuzz-inputs log   fuzz_inputs
log-generation  log   generation
log-batches     log   batches
log-batch-assembly log batch_assembly
log-model       log   model_differential
log-histories   log   model_histories
log-writer      log   writer
log-recovery    log   recovery    --rest
log-kill-long   log   recovery    --ignored kill_loop_long
log-reader      log   reader
log-reader-swap log   reader_swap
log-seal-describe log seal_describe
log-scan-bound  log   scan_bound
log-segment-fit log   segment_fit
log-short-segment log short_segment
log-lost-end    log   lost_end
log-pacing      log   pacing
log-directories log   directories
log-reread      log   directories_reread
log-scan-differential log scan_differential
log-body-check  log   body_check
log-label-entry log   label_entry
log-cursor-checkpoint log cursor_checkpoint
kvik-windows    kvik  windows
kvik-consumers  kvik  consumer_properties --rest
kvik-consumers-gates kvik consumer_properties gate_deliveries_follow_the_model_
kvik-gates-durable kvik gates_durable
kvik-consumer-crashes kvik consumer_crash_differential --rest
kvik-consumer-crashes-release kvik consumer_crash_differential release::deliveries_after_releases_and_crashes_
kvik-consumer-crashes-starts kvik consumer_crash_differential release_starts::
kvik-patterns   kvik  patterns
kvik-differential kvik durable_differential --rest
kvik-differential-small kvik durable_differential small_windows_decide_
kvik-differential-maintained kvik durable_differential compaction_release_damage_
kvik-loss-open  kvik  durable_losses_open
kvik-stray-copies kvik stray_copies_property
kvik-loss-served kvik durable_losses_served
kvik-provisional kvik provisional
kvik-edge-values kvik edge_values
kvik-edge-config kvik edge_config
kvik-restore-plan kvik restore_plan_model
kvik-restore-drill kvik restore_drill
kvik-saved-points kvik saved_points --rest
kvik-saved-points-01 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_01
kvik-saved-points-02 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_02
kvik-saved-points-03 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_03
kvik-saved-points-04 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_04
kvik-saved-points-05 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_05
kvik-saved-points-06 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_06
kvik-saved-points-07 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_07
kvik-saved-points-08 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_08
kvik-saved-points-09 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_09
kvik-saved-points-10 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_10
kvik-saved-points-11 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_11
kvik-saved-points-12 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_12
kvik-saved-points-13 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_13
kvik-saved-points-14 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_14
kvik-saved-points-15 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_15
kvik-saved-points-16 kvik saved_points saved_points_follow_the_model_over_power_losses_and_damage_part_16
chunk-properties chunk properties
chunk-fuzz-inputs chunk fuzz_inputs
chunk-file-properties chunk file_properties
files-records   files records
files-manifest  files manifest
files-critical  files manifest_critical
files-parts     files restore_parts
files-rebuild   files rebuild
files-fuzz      files fuzz_inputs
files-compaction files compaction_rule
files-judged    files judged_catalogue
files-cold      files cold_records
files-moves     files move_plan
files-unlink    files unlink_check
files-restated  files restate_append
files-withdrawn files withdrawn_segment
files-release   files release_backup
files-retire    files retire_check
tree-properties tree properties
tree-fuzz-inputs tree fuzz_inputs
tree-refusals   tree refusals
tree-set        tree set
tree-part-file  tree part_file
tree-write      tree  lib         write::stop_tests::t1_t5_t6_t8_ left_out::tests::equal_sets_
backup-envelope backup envelope
backup-fuzz     backup fuzz_inputs
backup-keys     backup keys
backup-upload   backup upload_histories
backup-queue    backup upload_queue_equivalence
backup-queue-view backup lib    upload::queue::tests::the_kept_view_equals_one_worked_out_from_the_whole_catalogue_after_any_records
backup-compacted backup upload_compacted
backup-check    backup bucket_check_model
backup-plan     backup restore_plan
backup-restore  backup restore_properties
backup-chain    backup restore_chain_properties
backup-marker   backup marker
export-layout   export layout
export-compacted export compacted
log-lookup      log   lib         reader::ahead::tests:: reader::tests::lookup_properties:: reader::tests::search_holding:: reader::spans::tests::the_slots_chosen_include_every_segment_whose_index_meets_the_range reader::spans::tests::coarsening_only_adds_candidates reader::spans::tests::reach_before_never_understates_the_last_reach reader::tests::spans_lookup::walk::
log-units       log   lib         scan::tests::nonzero_end_finds_the_last_non_zero_byte writer::seg_index::tests:: crc::tests::every_split_ reseal::tests::the_plan_keeps_every_verified_batch_and_seals_as_counted directory::joins::tests::merged_ranges_answer_
kvik-units      kvik  lib         durable::by_id::tests::
kvik-loss-states kvik lib         durable::acks::tests::model_states::
kvik-scrub      kvik  lib         durable::scrub::tests::schedule::
kvik-repair     kvik  lib         durable::repair::segment::tests::the_decision_is_the_tables_row_ durable::repair::segment::loss_tests::properties::after_the_region_records_
kvik-copy-wait  kvik  lib         durable::manifest::tests::released_start::copy_repair::table::
kvik-rebuild    kvik  lib         durable::repair::rebuild::properties::
kvik-holes      kvik  lib         durable::repair::segment::hole::property::
kvik-holes-consumers kvik lib    durable::repair::segment::hole::tests::consumer_property::
kvik-holes-store kvik lib        durable::repair::segment::hole::tests::whole_store_property::
kvik-backup-attach kvik lib      durable::backup::tests::runs::the_store_port_puts_what_the_direct_port_puts_for_any_history
kvik-wfold      kvik  lib         wfold::tests:: wfold::node_tests::
kvik-ingest     kvik  lib         durable::ingest::
kvik-tree-reads kvik  lib         durable::tree::reads::a_ durable::tree::reads::charts_equal_ durable::tree::reads::charts_through_the_tree_equal_the_fact_path_for_every_ durable::tree::reads::limits:: durable::tree::reads::blocks::a_ durable::tree::reads::blocks::lookups_ durable::tree::reads::minutes:: durable::tree::reads::window_reads::
kvik-tree-reads-1 kvik lib     durable::tree::reads::generated::charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_1
kvik-tree-reads-2 kvik lib     durable::tree::reads::generated::charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_2
kvik-tree-reads-3 kvik lib     durable::tree::reads::generated::charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_3
kvik-tree-reads-4 kvik lib     durable::tree::reads::generated::charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_4
kvik-tree-levels-1 kvik lib    durable::tree::reads::levels::charts_at_roll_up_steps_equal_every_level_and_the_fact_path_on_generated_histories_part_1
kvik-tree-levels-2 kvik lib    durable::tree::reads::levels::charts_at_roll_up_steps_equal_every_level_and_the_fact_path_on_generated_histories_part_2
kvik-tree-reads-blocks-1 kvik lib durable::tree::reads::blocks::the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_1
kvik-tree-reads-blocks-2 kvik lib durable::tree::reads::blocks::the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_2
kvik-tree-reads-blocks-3 kvik lib durable::tree::reads::blocks::the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_3
kvik-tree-reads-blocks-4 kvik lib durable::tree::reads::blocks::the_block_cache_never_passes_its_cap_and_charts_equal_the_fact_path_part_4
kvik-restore-full kvik lib       --ignored the_150000_segment_bucket_restores_and_reads_the_same_as_its_source
kvik-tree-released kvik lib     durable::tree::released_rebuild_tests::
kvik-tree-paced kvik  lib         durable::tree::paced_tests::paced_
kvik-tree-bound kvik  lib         durable::tree::bound_tests::the_bounded_set_covers_every_mark_ durable::tree::dirty::escalate_tests:: durable::tree::dirty::within::
kvik-wfold-tree kvik  lib         durable::wfold_tree::tests::generated::the_tree_backed_fold_
kvik-wide-funnels kvik lib        durable::deliver::wide_tests::generated::wide_funnels_deliver_
kvik-wide-losses kvik lib         durable::deliver::wide_tests::loss_generated::wide_windows_over_losses_ durable::deliver::wide_tests::loss_generated::again::wide_windows_over_losses_
kvik-fold       kvik  lib         durable::derived::tests::
kvik-restored-tail kvik lib     durable::restore::open_tests::damage_tests::tail_tests::every_position_of_
kvik-pmap       kvik  lib         durable::read::pmap::
kvik-held-view  kvik  lib         durable::read::chunks::held::
kvik-views      kvik  lib         durable::read::tests::concurrent_calls_
kvik-chunk-split kvik lib      durable::read::chunk_source::split::chunks_and_tail_equal_the_log_alone_
kvik-chunk-tail kvik lib       durable::read::chunk_source::tail::reads_while_the_compacted_prefix_moves_
kvik-reader-restores kvik lib    durable::reader::tests::restores::a_kept_reader_
kvik-latest     kvik  lib         durable::read::latest::
kvik-live-released kvik lib      durable::manifest::tests::released_start::live_released::histories::
kvik-live       kvik  lib         durable::read::live::differential:: durable::read::live::froms_model:: durable::read::live::rows_model::
kvik-live-charts kvik lib        durable::read::live::charts_model::
kvik-fast       kvik  lib         durable::fast::tests::the_stream_says_ durable::fast::tests::after::a_lag_never_points_past_
kvik-saved      kvik  lib         durable::saved::tests::s1_
kvik-seed       kvik  lib         durable::seed::tests::a_seeded_start_gives_what_the_start_from_the_whole_log_gives
kvik-gate-replay kvik lib         durable::manifest::tests::released_start::gate_replay::model::
kvik-gate-replay-lost kvik lib    durable::manifest::tests::released_start::gate_replay::lost::
kvik-quiet-deliver kvik lib      durable::quiet_deliver::d2_a_consumer_taken_sees_every_batch_acknowledged_after_the_take_once
kvik-commit-times kvik lib       durable::deliver::commit_times_tests::
kvik-compact    kvik  lib         durable::compact::tests::every_input_position_lands_in_exactly_one_output_where_the_model_places_it
kvik-gates-core kvik  lib         gates::differential::
kvik-gates-starts kvik lib        gates::seed_tests:: gates::window_tests::
kvik-gates      kvik  lib         backend::gates::tests::the_model_backend_delivers_what_judge_computes_from_its_log
kvik-gates-apart-1 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_1
kvik-gates-apart-2 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_2
kvik-gates-apart-3 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_3
kvik-gates-apart-4 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_4
kvik-gates-apart-5 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_5
kvik-gates-apart-6 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_6
kvik-gates-apart-7 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_7
kvik-gates-apart-8 kvik lib       durable::gates::start_tests::differential::a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_8
kvik-gates-history kvik lib      durable::gates::tests::judging::bounded_history_reads_
kvik-self-repair kvik lib        backend::repair_tests::properties::the_in_memory_backend_equals_the_model_over_self_repair_histories
kvik-repair-matrix kvik lib      durable::repair_matrix::histories::the_durable_store_equals_the_model_over_generated_file_faults
kvik-repair-matrix-copies kvik lib durable::repair_matrix::copy_histories::the_durable_store_equals_the_model_over_generated_faults_with_a_bucket
'

cd "$(dirname "$0")/.."

rows() { grep -v '^[[:space:]]*$' <<<"$SHARDS"; }

crate_of() {
    rows | awk -v s="$1" '$1 == s { print $2; found = 1 } END { exit !found }' ||
        { echo "unknown shard: ${1:-}" >&2; exit 2; }
}

file_of() { crate_of "$1" >/dev/null && rows | awk -v s="$1" '$1 == s { print $3 }'; }

# The package name of a crate directory, from its manifest.
package_of() { sed -n 's/^name = "\(.*\)"$/\1/p' "$1/Cargo.toml" | head -n 1; }

# The shard's own table filters, space-separated.
own_filters() { rows | awk -v s="$1" '$1 == s { for (i = 4; i <= NF; i++) printf "%s ", $i }'; }

# The libtest arguments that select the shard's tests (no filter contains a space).
filters_of() {
    local shard=$1 crate file name f
    crate=$(crate_of "$shard")
    file=$(file_of "$shard")
    case " $(own_filters "$shard")" in
    *" --rest "*)
        # Skip everything the file's other shards select.
        for name in $(rows | awk -v c="$crate" -v t="$file" -v s="$shard" '$2 == c && $3 == t && $1 != s { print $1 }'); do
            for f in $(own_filters "$name"); do printf -- '--skip %s ' "$f"; done
        done
        ;;
    *) own_filters "$shard" ;;
    esac
}

cargo_test() {
    local crate=$1
    shift
    cargo test --locked --release -p "$(package_of "$crate")" "$@"
}

# The cargo target of a test file: an integration test, or `lib` for the unit tests.
target_of() { if [[ $1 == lib ]]; then echo --lib; else echo --test "$1"; fi; }

# Names of the tests the arguments select, sorted.
list() {
    local crate=$1 file=$2
    shift 2
    # shellcheck disable=SC2046 # the target is two words on purpose
    cargo_test "$crate" --quiet $(target_of "$file") -- --list "$@" | sed -n 's/: test$//p' | sort
}

case "${1:-}" in
matrix)
    for path in model/tests/*.rs; do
        file=$(basename "$path" .rs)
        rows | awk -v t="$file" '$2 == "model" && $3 == t { found = 1 } END { exit !found }' ||
            { echo "model/tests/$file.rs has no deep shard" >&2; exit 1; }
    done
    for name in $(rows | awk '$3 != "lib" { print $1 }'); do
        test="$(crate_of "$name")/tests/$(file_of "$name")"
        [[ -f $test.rs || -f $test/main.rs ]] ||
            { echo "shard $name names a missing test file" >&2; exit 1; }
    done
    rows | awk 'BEGIN { printf "[" } { printf "%s\"%s\"", (NR > 1 ? "," : ""), $1 } END { print "]" }'
    ;;
check)
    crate=$(crate_of "${2:-}")
    file=$(file_of "$2")
    if [[ $file == lib ]]; then
        # A crate's unit tests are many; a `lib` shard answers for the tests its filters name.
        # shellcheck disable=SC2046 # filters are split on spaces on purpose
        all=$(list "$crate" "$file" $(own_filters "$2"))
    else
        all=$(list "$crate" "$file")
    fi
    if [[ -z $all && $file == lib ]]; then
        echo "no unit test of $crate matches the filters of $2: $(own_filters "$2")" >&2
        exit 1
    fi
    [[ -n $all ]] || { echo "no tests listed for $crate/tests/$file.rs" >&2; exit 1; }
    selected=
    for name in $(rows | awk -v c="$crate" -v t="$file" '$2 == c && $3 == t { print $1 }'); do
        # shellcheck disable=SC2046 # filters are split on spaces on purpose
        one=$(list "$crate" "$file" $(filters_of "$name"))
        echo "$name: $(grep -c . <<<"$one" || true) tests"
        selected+="$one"$'\n'
    done
    selected=$(grep . <<<"$selected" | sort || true)
    if [[ $file == lib ]]; then
        # Unit tests run deep only where a shard names them; each named filter must select a test.
        for f in $(own_filters "$2"); do
            [[ -n $(list "$crate" "$file" "$f") ]] || { echo "filter $f selects no unit test" >&2; exit 1; }
        done
        all=$selected
    fi
    missing=$(comm -23 <(echo "$all") <(uniq <<<"$selected"))
    twice=$(uniq -d <<<"$selected")
    [[ -z $missing ]] || printf 'In no shard of %s:\n%s\n' "$file" "$missing" >&2
    [[ -z $twice ]] || printf 'In more than one shard of %s:\n%s\n' "$file" "$twice" >&2
    [[ -z $missing && -z $twice ]] || exit 1
    where="$crate/tests/$file.rs"
    [[ $file != lib ]] || where="$crate unit tests"
    echo "$where: all $(grep -c . <<<"$all") tests, each in exactly one shard"
    ;;
run)
    crate=$(crate_of "${2:-}")
    file=$(file_of "$2")
    # shellcheck disable=SC2046 # filters and the target are split on spaces on purpose
    cargo_test "$crate" $(target_of "$file") -- $(filters_of "$2")
    ;;
*)
    sed -n '5,7s/^#  *//p' "$0" >&2
    exit 2
    ;;
esac
