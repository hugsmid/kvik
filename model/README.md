# kvik-model

A deliberately simple, slow, in-memory implementation of the semantics in [`docs/spec.md`](../docs/spec.md). No
files, no performance work. It shows that the rules are consistent and is the oracle the engine is tested
against. Sums and integrals use exact rationals, so tree nodes, merges and windows are compared with direct
computation for exact equality.

| Area | Module |
|---|---|
| Series registry, kinds (interval series with length and phase), aliases, retirement, versioned series, timing, expected interval, record on change, counter rules, lateness bound | `registry` |
| Series labels: versions over effective time and position, the label views, withdrawal, the duplicate rule, `declare`, limits at the call only, orphaned label entries, limit notices | `labels` |
| Facts, quality, flags, `t_source`, positions, rank | `types` |
| Current, as-of and history views (direct scans) | `view` |
| Summary nodes, direct computation, `merge`, window edge stretches, density rule, credit limit, counter steps and rate, apportioned interval amounts | `summary` |
| Summary tree (1-minute and 15-minute levels, stored where the density rule keeps them), windows (interval windows included), sliding cache | `tree` |
| Calendar days and months: spans in the site zone (an effective-dated log of zone entries) or a named zone, zone identity after links, the tzdata version, calendar files of stored day and month nodes, calendar windows and results as window evaluations | `calendar` |
| Direct window and calendar oracles | `oracle` |
| Recovery entries, reset stamps, reset points, the list of losses with acknowledgements, and the saved-point check, as pure functions of the log and the manifest | `recovery` |
| Conditions with an injected monotonic clock; condition state, transitions and resume from a latch | `condition` |
| Gates on one stream (spec §6 Gates): levels with hysteresis and holds, sets, change, staleness, window inputs, `Each` over patterns; judgement on the commit clock with stable transition identities, and resume from latches with the replay bound | `gate` |
| The fast path (§4 Provisional streams): calls handed to provisional streams before their sync, the watermark, withdrawal; unbounded, so a stream never lags | `provisional` |
| Ingest (durability levels: flagged batches acknowledged and delivered once written, synced by `sync_log`; lateness, future readings, invalid values, the clock before synchronisation, retirement, interval phase), duplicates, commit with crash points, durable mark (in the page cache and as last synced, every commit or timed), recovery by boot id (rules 1–3: stale marks, recovery entries at F with reset stamps and id floors, gaps, power losses and remounts that lose acknowledged batches, lost marks and cursor files), losses and their acknowledgement, saved points, delivery (run-time routes, condition funnels and timer deliveries, cursors and latches, catch-up, resync, reset points carrying `forget_above` and waiting for their confirmation), compaction and compaction of compacted files, atomic manifest records, the withdrawal of a segment recorded lost whole (`engine::withdraw`), reader leases and cuts, retirement, tiers, backup, tree checkpoints, generations, stepwise restore | `engine` (the start's recovery in `engine::recovery`, injected faults in `engine::faults`) |

The model does not yet follow every rule of the specification; [`OPEN-QUESTIONS.md`](OPEN-QUESTIONS.md) lists where
it differs, and the open questions in the specification itself. It has no timing: group commit's schedule and its
sync budget (`spec.md` §3 Group commit) are tested on the log crate's writer (`log/tests/pacing.rs`).

## Tests

| File | Covers |
|---|---|
| `tests/invariants.rs` | Property tests for the invariants of spec §10, named after them (`invNN_…`), and guards (`…_coverage`) that check the generators reach the states each invariant is about |
| `tests/recovery_histories.rs` | Invariants 25–27, one property each, and invariant 1 at every step, over crash and restart histories (`arb_rop`: the timed mark sync, consumers taking and confirming, crashes, power losses losing acknowledged batches, remounts, lost marks and cursor files, corruption, failed start syncs, acknowledgements, compaction, uploads, tier moves and time passing, and self-repair: damaged sealed segments, objects lost in the bucket, evicted objects lost and judged, damage while stopped then swapped, closing and corruptions seen, with the check that a position once readable stops being readable only inside a loss not restored in full), guarded by `recovery_generator_coverage`; the steps are in `tests/recovery_histories/ops.rs` |
| `tests/edge_cases.rs` | The edge-case rows of spec §9, named after them (`row_NN_…`); rows 28, 28a and 28b are in `tests/rules.rs` |
| `tests/rules.rs` | Other rules, named after their section; the `s5_7_…` and `s6_calendar_…` tests cover calendar results, spans pinned by hand, zone identity and calendar windows; the `s7_…` tests cover per-series chunks, atomic manifest records, merging compacted files, the grace period, leases and readers' cuts; the `s3_low_mark_…`, `s8_files_…`, `s8_retention_…` and `s8_fill_…` tests cover moves to cold; in `tests/rules/tiers.rs`, the rule that no fill level and no bucket state takes a fact off the local tiers, guarded by `s8_local_tiers_generator_coverage`, and a cold tier that goes away; the `s2_2_…` and `s2_5_…` tests cover lateness, future readings, the clock and readings recorded without a value, `s5_1_density_rule` and `s6_rate_…` the density rule and rate; the `s3_timed_…`, `s3_remount_…`, `s3_lost_mark_…` and `s3_missing_cursor_…` tests cover the timed mark sync and recovery under rules 1 and 3, and `s8_acknowledging_…` the acknowledgement of a loss; the `s2_…`, `s4_outranked_…`, `s5_6_…` and `s8_version_index_…` tests cover the duplicate rule and versioned series (rank, refusals, outranked facts in delivery and the tree, the version index during a restore); the `s4_…` and `s6_…` delivery tests cover run-time routes, `resync` on resume, after a recovery on a new boot, after a restore and in place of a replay that is too far behind, condition deliveries and latches, with properties for delivery identity, resync order and no gap within a session; the `s8_…` tests cover tree checkpoints, generations and restore steps 1–4, including rows 28 and 28b, and row 28a at three points: before the record, during step 1, and between later downloads (a download is atomic in the model) |
| `tests/durability.rs` | Durability levels (§2.1 `durability`, §3 Batches, Commit, Recovery rules 1 and 3; Q-170, Q-251): flagged batches acknowledged and delivered once written, a mixed batch at the default level, a same-boot start keeping flagged batches, power losses removing them, the cursor and the seal syncing them first, the losses after a failed sync, flags forgotten with their batches |
| `tests/self_repair.rs` | Self-repair (spec §8): the loss life cycle and closing records, re-send requests, manual acknowledgement, a loss restored in full from its copy and lost again, a loss of files closed once each is listed again, the alert on every corruption until it is seen, repeated corruption, and the scheduled check of the bucket with its lost-object rule (Q-82, Q-85, Q-240 to Q-248); in `tests/self_repair/file_copies.rs`, losses of files restored from their copies (Q-12876, Q-12879); in `tests/self_repair/withdrawn.rs`, the withdrawal of a segment whose every position is recorded lost (Q-13009, Q-13086); in `tests/self_repair/properties.rs`, property tests of the rulings over repair histories and of the lost-object rule over lookup times, guarded by `s8_self_repair_history_coverage`; both sets are replayed through the in-memory store and compared with the model in `kvik/src/backend/repair_tests.rs` |
| `tests/labels.rs` | Series labels (§2.1 Labels, §2.3 Label views): changes, corrections, removals, withdrawals, future changes, the duplicate rule, refusals, retired series, orphaned entries, `declare`, the key and version limits, entry sizes; properties that the label set is independent of the order of calls, that as-of P equals a replay cut at P (also across a restore), that a withdrawal reads as no change whatever is corrected before it, that history never shrinks and that replay under a lowered limit applies every entry, guarded by `labels_generator_coverage`; the properties are in `tests/labels/properties.rs` |
| `tests/provisional.rs` | Provisional streams (§4, Q-1109): every call delivered ends durable or withdrawn over histories of faulty commits, crashes, power losses and remounts, a durable one is kept or its loss reported by a reset point, and consumers receive the same with streams open as without |
| `tests/gates.rs` | Gates (spec §6 Gates), one test per rule: levels, holds both ways, jumps, sets, change, staleness, future, bad and outranked facts, windows, `Each`, identities, refusals and resume |
| `tests/gate_properties.rs` | Gate properties over generated histories: id order and instance chains, crossings and holds, staleness, `Each` membership, prefix stability, and exact resume after a restart |
| `tests/gate_seed.rs` | The seed at a gate's start (Q-1145, Q-1390, Q-1560, Q-1561), one test per rule: the look-back, holds counted, backfilled, outranked, bad and future facts, staleness; and a property that a seeded start judges as the same gate watched at the look-back's start, guarded by `seed_generator_coverage` |
| `tests/gate_edges.rs` | Gate edges: arrivals and staleness (bad and valueless readings, a series that never reports), unknown values breaking holds, `Each` room freeing, the replay bound from the checkpoint and at its facts edge, and the duration maximum |
| `tests/open_questions.rs` | One test per open question that the model can show (`qNN_…`) |
| `tests/model.rs` | Model behaviour where it implements a simpler rule than the specification |

## Release under a recorded file loss

The model's release check and file-lost call follow the store's rules by range (Q-9260): holders are the live
compacted files whose span meets the segment, a file-scoped loss never holds a segment, a lost file stands in for
a holder, and the hold runs from the loss record. With no backup, `Model::remove_retired` removes retired inputs
(Q-9262). Store-only states, not modelled (Q-9265):

| Store state | Pinned by |
|---|---|
| A crash or tear inside the call | the store's crash matrix for an abandoning call |
| A residence record written, the segment not yet unlinked | `a_segment_recorded_before_the_call_is_held_again_at_its_unlink` |
| An unlink not durable, the segment back | `a_segment_back_under_a_recorded_file_loss_is_released_again` |
| A power loss while releasing an abandoned segment | the store's power-loss matrix for that release |
| A rebuild that loses the loss record (Q-8016) | `a_rebuild_that_lost_the_record_of_an_abandoned_file_restates_no_loss_while_its_segments_are_local` |
| `JobHolds`, `ListingFailed`, `Unreadable`, `ManifestHeld`, `Backup` | the store's file-lost call tests |

## Coverage

Every invariant has a property test and every edge-case row a test whose doc comment cites it, except those whose "Not shown in the model" cell says they are not yet modelled. Properties over
`arb_op` are guarded by `generator_coverage`; those over `arb_lossy_op` (the properties whose names mention lost
ranges, kept beside their plain versions) by `lossy_generator_coverage`; those over `arb_rop` by
`recovery_generator_coverage`. "Pins" names the
open question ([`OPEN-QUESTIONS.md`](OPEN-QUESTIONS.md)) whose answer a test fixes for now; "Not shown in the model"
names the clauses the model cannot show, why, and the roadmap item that tests them in the engine.

### Invariants (spec §10)

| # | Property tests | File | Generator guards | Pins | Not shown in the model |
|---|---|---|---|---|---|
| 1 | `inv01_positions_gap_free_across_restarts`, `inv01_only_restore_starts_generation`, `inv01_gap_free_except_lost_ranges`; checked at every step of the recovery histories of `inv25_…`, `inv26_…` and `inv27_…` (lost ranges described by a recovery entry) | `invariants.rs`; `recovery_histories.rs` | `generator_coverage`, `restore_generator_coverage`, `lossy_generator_coverage`, `recovery_generator_coverage` |  |  |
| 2 | `inv02_delivered_iff_durable`, `inv02_routed_positions_delivered_or_resynced`, `inv02_resync_excused_by_locality_when_issued`, `inv02_delivered_iff_durable_except_lost_ranges` | `invariants.rs` | `generator_coverage`, `delivery_generator_coverage`, `lossy_generator_coverage` |  | The exception for a tail truncated by rule 3 has no property of its own: the recovery histories of 25–27 deliver positions that are then truncated and assigned again (`recovery_generator_coverage`), and `row_07c_…` pins one by hand. Orphaned facts routed to none (§2.1): a lost range never holds a definition in the model (Q-33, roadmap 6.2). The exception for a flagged batch delivered once written (§3 Commit): `inv02_delivered_iff_durable` draws some series at the `written` level and accepts a delivered position that a recovery entry then resets; `tests/durability.rs` pins the cases by hand. |
| 3 | `inv03_delivery_in_position_order`, `inv03_fact_deliveries_in_order_among_other_deliveries`, `inv03_delivery_in_position_order_with_lost_ranges` | `invariants.rs` | `generator_coverage`, `delivery_generator_coverage`, `lossy_generator_coverage` |  |  |
| 4 | `inv04_current_view_over_all_tiers`, `inv04_current_view_over_all_tiers_with_lost_ranges` | `invariants.rs` | `generator_coverage`, `lossy_generator_coverage` |  | Orphaned facts (§2.1, Q-33): a lost range never holds a definition in the model, so none arises (roadmap 6.2) |
| 5 | `inv05_tree_nodes_equal_direct`, `inv05_tree_nodes_equal_direct_with_lost_ranges`, `inv05_stored_levels_follow_the_density_rule`, `inv05_interval_levels_stored_only_where_no_interval_crosses_an_edge`, `inv05_calendar_nodes_equal_direct` | `invariants.rs` | `generator_coverage`, `params_generator_covers_every_density_level`, `interval_generator_coverage`, `calendar_generator_coverage`, `lossy_generator_coverage` |  |  |
| 6 | `inv06_merge_associative_and_direct` | `invariants.rs` | `params_generator_covers_every_density_level` |  |  |
| 7 | `inv07_windows_equal_direct`, `inv07_calendar_results_equal_direct`, `inv07_window_examples_at_quarter_edges` | `invariants.rs` | `params_generator_covers_every_density_level`, `calendar_generator_coverage` |  | Results flagged `approximate_edges`: no edge moves in the model (see `OPEN-QUESTIONS.md`; roadmap 7.3 and 8.3) |
| 8 | `inv08_rebuild_equals_live`, `inv08_rebuild_equals_live_with_lost_ranges`, `inv08_calendar_rebuild_equals_live` | `invariants.rs` | `generator_coverage`, `calendar_generator_coverage`, `lossy_generator_coverage` |  | A lost range holding a registry entry (Q-33): refused by the fault injection. Adopting a tzdata release at open (Q-76, settled): the model differs (see `OPEN-QUESTIONS.md`); `q76_…` in `open_questions.rs` expects the model's result |
| 9 | `inv09_tiering_backup_restore_preserve_facts`, `inv09_stepwise_restore_from_checkpoint`, `inv09_files_preserve_positions_outside_lost_ranges`; `s10_9_restore_preserves_backed_up_positions` | `invariants.rs`; `rules.rs` | `generator_coverage`, `restore_generator_coverage`, `lossy_generator_coverage` |  | A restore across a lost range: the bucket does not carry lost-range records, so the model reads a gap (see `OPEN-QUESTIONS.md`; restore, roadmap 8.3); a listed file lost or corrupted in the bucket during a restore (Q-39 (e)): not modelled |
| 10 | `inv10_no_operation_reduces_facts`, `inv10_only_lost_ranges_remove_facts` | `invariants.rs` | `generator_coverage`, `lossy_generator_coverage` |  | A tail truncated by rule 3: the recovery histories of 25–27 lose acknowledged batches above the last synced mark and with the mark lost, and list each `possible_loss` (27), with no property of their own for 10; a corrupt manifest record (Q-52) and a loss in the bucket during a restore (Q-39 (e)): not modelled. Flagged batches lost by a power loss: `tests/durability.rs` and the recovery histories of 25–27 (`possible_loss`, Q-251); lost by a remount, or evicted after a failed sync before a same-boot restart, open (Q-250, Q-254: `q250_…`, `q254_…`). `s4_a_position_is_given_again_only_after_a_forget_above_below_it` (recovery histories) checks that a reused position always follows a `resync` whose `forget_above` lies below it, with Q-250's remounts excluded. |
| 11 | `inv11_nothing_observed_beyond_mark`, `inv11_nothing_observed_beyond_mark_with_lost_ranges`, `inv11_no_delivery_of_any_kind_beyond_mark` | `invariants.rs` | `generator_coverage`, `delivery_generator_coverage`, `lossy_generator_coverage` |  | After a remount or a power loss under the timed mark sync, a start whose sync fails leaves sealed segments above the mark it reverted to, and the model's views read them (nothing is delivered then). A consumer observing a flagged batch beyond the mark (§3 Commit): `inv11_nothing_observed_beyond_mark` draws some series at the `written` level and accepts a position of a flagged batch on disk; the other two keep every series at the default level. |
| 12 | `inv12_no_file_leaves_a_tier_without_a_verified_copy` | `invariants.rs` | `files_generator_coverage` |  |  |
| 13 | `inv13_cursor_and_latch_never_ahead_of_confirmation`; `s6_latch_moves_on_confirmation_only` | `invariants.rs`; `rules.rs` | `delivery_generator_coverage` |  | The cursor file synced at most every 1 s: the model writes it at once (roadmap 5.2) |
| 14 | `inv14_no_epoch_lists_two_files_with_one_position`; `q71_log_segment_and_its_chunks_listed_in_one_epoch` | `invariants.rs`; `open_questions.rs` | `files_generator_coverage` |  |  |
| 15 | `inv15_dropped_iff_identical_without_revise` | `invariants.rs` | `dup_generator_coverage` |  | The revised-key index outside a restore (Q-72, settled): the model differs (see `OPEN-QUESTIONS.md`); `q72_…` in `open_questions.rs` expects the model's result |
| 16 | `inv16_resume_delivers_each_condition_once_in_resync`; `s6_held_for_true_while_down_delivered_in_resync` | `invariants.rs`; `rules.rs` | `delivery_generator_coverage` |  | The exception for a condition unknown during a restore (Q-49 (b)): not modelled |
| 17 | `inv17_counter_increase_adds_over_adjacent_windows`, `inv17_state_transitions_add_over_adjacent_windows`, `inv17_counter_days_add_up_to_their_month` | `invariants.rs` | `params_generator_covers_every_density_level`; DST months by construction |  |  |
| 18 | `inv18_nothing_credited_past_now_or_staleness`, `inv18_interval_reading_valid_for_its_interval_only` | `invariants.rs` | `params_generator_covers_every_density_level`, `interval_generator_coverage` |  |  |
| 19 | `inv19_resubmission_never_changes_a_current_fact`, `inv19_resubmission_across_a_restore` | `invariants.rs` | `inv19_generator_coverage`, `dup_generator_coverage` |  |  |
| 20 | `inv20_scheduled_and_forecast_facts_never_future_or_out_of_order_late` | `invariants.rs` | `timed_generator_coverage` |  |  |
| 21 | `inv21_scheduled_and_forecast_windows_independent_of_now`, `inv21_tree_windows_independent_of_now` | `invariants.rs` | `timed_generator_coverage`, `params_generator_covers_every_density_level` |  | The clause for a calendar-length interval series (Q-45): not yet modelled (follow-up item) |
| 22 | `inv22_interval_sums_add_over_adjacent_windows`, `inv22_interval_days_add_up_to_their_month` | `invariants.rs` | `interval_generator_coverage`; zones and months by construction |  | Displaced readings (Q-45): not yet modelled (follow-up item). The counts clause (Q-81): no property yet (follow-up item) |
| 23 | — | — | — |  | Calendar-length interval series (Q-45): not yet modelled (follow-up item) |
| 24 | `inv24_late_against_the_lateness_reference`; `q74_a_far_future_reading_leaves_later_on_time_readings_on_time`; `s2_2_an_unsynchronised_fact_leaves_the_lateness_reference_live_and_after_a_restart` | `invariants.rs`; `open_questions.rs`; `rules.rs` | `timed_generator_coverage`, `timed_unsynced_generator_coverage` |  | Positions set aside and lost ranges: not exercised. A tree checkpoint carries only the latest recorded `t`, which stands in for the lateness reference while a restore brings detail back (see `OPEN-QUESTIONS.md`) |
| 25 | `inv25_nothing_above_forget_above_before_the_reset_point_is_confirmed`; `s4_resync_for_a_cursor_behind_the_log_waits_for_its_confirmation`, `s4_bounded_catch_up_delivers_a_reset_point_across_calls`, `s4_a_consumer_past_a_range_recorded_at_run_time_gets_one_plain_resync` | `recovery_histories.rs`; `rules.rs`; `starts.rs` | `recovery_generator_coverage` |  | A lost range recorded at run time for the open segment (row 11a): the model records none. Starts (`Model::start_consumer`: now, time, saved point) and the `NoCursor` resync of a lost cursor file are drawn in the histories (`ROp::Start`) and pinned in `starts.rs` (Q-131). Not modelled: a missing cursor file (as against unreadable) of a consumer never routed, which the durable backend starts as new (Q-1620) |
| 26 | `inv26_nothing_names_a_position_above_the_last_synced_mark` | `recovery_histories.rs` | `recovery_generator_coverage` |  | The cursor file synced at most every 1 s: the model writes it at once on confirmation, forcing a mark sync first where it must (roadmap 5.2). The histories write cursors, compaction, merge, tier-move, checkpoint and acknowledgement records; latches (no condition funnel in them) and the restore record are not exercised |
| 27 | `inv27_losses_are_never_lost_and_acknowledging_changes_only_health`; `s8_acknowledging_a_loss_ends_only_the_degraded_state`, `s11_a_found_loss_stays_reported_after_the_mark_is_lost`; `s8_self_repair_…` | `recovery_histories.rs`; `rules.rs`; `self_repair.rs` | `recovery_generator_coverage` |  | Across restores and manifest rebuilds: a restore record does not carry the losses of the generations it restores from, and manifest records are never corrupted in the model (see `OPEN-QUESTIONS.md`; roadmap 6.3 and 8.3). A range reported as found by a start that could not write is in no file until recorded, and a later start may report it under its own entry (Q-124 (d)); the property follows recorded losses. A recorded range never grows in the model, so a loss whose range grows and its new acknowledgement are not shown. Self-repair (§8): closing records are written by the explicit step `Model::repair`, a lost range recorded at run time is followed by a restart in the histories (Q-33 requirement 1), a torn closing record is not shown (manifest records are atomic in the model), and an object corrupted in the bucket, as against lost, is not modelled |
| 29 | `s8_no_fill_level_and_no_bucket_state_moves_a_fact_off_the_local_tiers`; `s8_without_a_cold_copy_nothing_moves_at_any_age_or_fill`, `s8_a_cold_tier_that_is_away_makes_its_files_not_local_and_loses_nothing`, `s7_retired_files_stay_on_hot_while_their_cold_copies_are_away` | `rules.rs` (`rules/tiers.rs`) | `s8_local_tiers_generator_coverage` | Q-12800, Q-12801 | The clauses for a lost range, positions set aside, a restore and a quarantined file: the histories have no damage and no restore. The store has no mover yet (after 1.0); its planner is tested in `files/tests/move_plan.rs` |

### Edge-case rows (spec §9)

| Row | Tests | File | Pins | Not shown in the model |
|---|---|---|---|---|
| 1 | `row_01_same_t_different_value_becomes_current`, `row_01_property` | `edge_cases.rs` |  |  |
| 2 | `row_02_identical_repeat_dropped_and_counted` | `edge_cases.rs` |  |  |
| 2a | `row_02a_replay_of_earlier_value_dropped_unless_revise`, `row_01_property` | `edge_cases.rs` |  |  |
| 2b | `row_02b_repeat_whose_current_fact_is_off_every_local_tier` | `edge_cases.rs` |  |  |
| 2c | `row_02c_replay_never_reverts_a_versioned_correction` | `edge_cases.rs` |  | A replay whose facts are off every tier while the revised-key index holds them (Q-72, settled): the model records it unchecked, and the test's off-tier case and `q72_…` expect the model's result |
| 2d | `row_02d_lower_changed_at_is_outranked` | `edge_cases.rs` |  |  |
| 3 | `row_03_late_reading_flagged_tree_updated_no_retroactive_trigger` | `edge_cases.rs` |  |  |
| 4 | `row_04_future_reading_recorded_suspect_excluded_until_its_time`; `q74_a_far_future_reading_leaves_later_on_time_readings_on_time` | `edge_cases.rs`; `open_questions.rs` |  |  |
| 4a | `q74_a_far_future_reading_leaves_later_on_time_readings_on_time` | `open_questions.rs` |  | A tree checkpoint carries only the latest recorded `t` (see `OPEN-QUESTIONS.md`) |
| 5 | `row_05_stuck_or_past_clock_is_late_and_reported` | `edge_cases.rs` |  |  |
| 6 | `row_06_two_readings_in_one_second` | `edge_cases.rs` |  |  |
| 7 | `row_07_process_crash_after_write_before_sync`; `s3_missing_mark_counts_as_different_boot`, `s3_recovery_writes_mark_after_reboot`, `s3_missing_cursor_file_is_named_by_the_recovery_entry`, `s3_damaged_bytes_beyond_a_same_boot_mark_are_a_reset_point`, `s3_damaged_and_complete_batches_beyond_a_same_boot_mark_are_one_reset`, `s3_a_start_whose_sync_fails_sends_no_condition_delivery` | `edge_cases.rs`; `rules.rs` |  | Adoption of an entry a start cut short wrote, and the last batch written again: file layout (kill loop, `log/tests/recovery.rs`) |
| 7a | `row_07a_power_loss_after_write_before_sync`; `s4_resync_after_rule_3_recovery_before_later_positions`, `s3_timed_mark_sync_forced_by_a_definition_and_a_cursor`, `s3_remount_truncates_one_acknowledged_batch_or_finds_the_mark_stale`, `s3_lost_mark_and_tail_leave_a_gap_described_by_the_entry` | `edge_cases.rs`; `rules.rs` |  | Bytes of a torn tail: the model counts batches (power-loss rig) |
| 7b | `row_07b_export_continued_by_position_across_a_power_loss`; `s7_saved_point_and_a_lost_range_recorded_with_the_mark_lost`, `s7_saved_points_across_a_gap_and_its_lost_entry` | `edge_cases.rs`; `rules.rs` |  | `Reader::check` in the engine: `kvik/tests/saved_points.rs` `row_07b_…`. `Start::Position` goes through `Model::check_point` on the model backend (`starts.rs` `a_point_void_above_a_power_loss_…`) |
| 7c | `row_07c_crash_on_the_same_boot_after_a_rule_3_recovery` | `edge_cases.rs` |  | Crash points inside a start (kill loop, `log/tests/recovery.rs`) |
| 8 | `row_08_crash_after_sync_before_delivery`, `row_08_crash_during_delivery_after_mark` | `edge_cases.rs` |  |  |
| 9 | `row_09_crash_during_compaction`, `row_09_failed_recovery_sync_discards_nothing` | `edge_cases.rs` |  | Crash points in real files (kill loop, roadmap 6.2) |
| 10 | `row_10_crash_around_the_manifest_record` | `edge_cases.rs` |  | Crash points in real files (kill loop, roadmap 6.3) |
| 11 | `row_11_corrupt_sealed_file_quarantined_and_restored_from_tier`; `s8_corrupt_log_segment_with_no_other_copy_loses_range`, `s8_corrupt_log_segment_found_while_read_only_or_stopped_is_recorded_later` | `edge_cases.rs`; `rules.rs` |  | Losing only the damaged region and copying the valid batches to a new segment, which ends the error: the model loses the whole segment (recorded as a lost range, `data_lost`) and its quarantine stays fatal; compacting again from kept inputs (roadmap 6.3 and 8.1) |
| 11a | `row_11a_corrupt_block_inside_the_open_segment`, `row_11a_corrupt_block_below_an_old_boots_mark`, `row_11a_failed_recovery_sync_reports_the_range_as_found`, `row_11a_failed_same_boot_recovery_sync_reports_the_range_as_found`, `row_11a_fault_injection_limits`; `s11_a_found_loss_stays_reported_after_the_mark_is_lost` | `edge_cases.rs`; `rules.rs` | Q-33 | A block found corrupt at run time (reported when found; for the open segment, recorded by the next start that can write); damaged bytes in real files (fault injection, roadmap 4.5) |
| 12 | `row_12_sync_error_read_only_fatal_restart_truncates` | `edge_cases.rs` |  | Injected sync errors in real files (roadmap 4.5) |
| 12a | `row_12a_mark_lost_on_the_same_boot_after_a_failed_sync` | `edge_cases.rs` |  | The last batch written again before the sync, and a page whose writeback failed: file layout (engine fault tests on the page-tracking file system, roadmap 4.5) |
| 13 | `row_13_disk_fills_degrade_then_ingest_waits_nothing_deleted` | `edge_cases.rs` |  | ENOSPC from compaction: the model pauses at the low mark first (fault injection, roadmap 4.5) |
| 14 | `row_14_consumer_slower_than_stream_catches_up_from_log`; `s4_no_gap_no_repeat_within_a_session` | `edge_cases.rs`; `rules.rs` |  | Throughput under load (roadmap 5.5) |
| 15 | `row_15_consumer_down_for_a_day` | `edge_cases.rs` |  |  |
| 16 | `row_16_condition_true_while_consumer_down`; `s6_held_for_true_while_down_delivered_in_resync` | `edge_cases.rs`; `rules.rs` |  |  |
| 17 | `row_17_series_goes_silent` | `edge_cases.rs` |  |  |
| 17a | `row_17a_record_on_change_keep_alive_never_stale` | `edge_cases.rs` | Q-73 |  |
| 18 | `row_18_counter_reset_increase_across_nodes` | `edge_cases.rs` |  |  |
| 18a | `row_18a_counter_wraps_glitches_low_or_is_silent_for_hours` | `edge_cases.rs` |  |  |
| 19 | `row_19_correction_changes_min_max` | `edge_cases.rs` |  |  |
| 20 | `row_20_dst_days`, `row_20_days_with_midnight_in_a_gap_or_twice`, `row_20_dst_transition_days_explicit` | `edge_cases.rs` |  | Days around a site-zone change to another offset (Q-75, settled): the model differs (see `OPEN-QUESTIONS.md`); `q75_…` in `open_questions.rs` expects the model's result |
| 20a | `row_20a_no_calendar_node_without_a_stored_15_minute_level`, `row_20a_interval_series_of_30_minutes_has_no_calendar_node`, `row_20a_calendar_results_without_a_stored_level_are_windows_over_facts` | `edge_cases.rs` |  |  |
| 21 | `row_21_site_zone_change_rebuilds_from_its_effective_time`, `row_21_tzdata_change_rebuilds_the_affected_days` | `edge_cases.rs` |  | A real tzdata release: the model replaces one zone's rules (see `OPEN-QUESTIONS.md`; roadmap 7.3). Adopting a release at open (Q-76, settled): the model differs, and `row_21_tzdata_…` expects the model's result between the install and the rebuild |
| 21a | `row_21a_named_zone_with_a_historical_offset`, `row_21a_interval_series_in_named_zones` | `edge_cases.rs` |  |  |
| 22 | `row_22_system_clock_jump_timers_unaffected` | `edge_cases.rs` |  |  |
| 22a | `row_22a_host_clock_not_yet_synchronised` | `edge_cases.rs` |  |  |
| 23 | `row_23_series_renamed_alias_fact` | `edge_cases.rs` |  |  |
| 24 | `row_24_unit_or_kind_change_is_new_series` | `edge_cases.rs` |  |  |
| 25 | `row_25_series_retired_at_t_r` | `edge_cases.rs` |  |  |
| 26 | `row_26_reader_holds_an_old_epoch` | `edge_cases.rs` |  | A reader in a second process: its lease, renewal, expiry and void leases are in `log/tests/reader.rs` (roadmap 4.6); files kept for an old epoch need retired files (roadmap 6.3); a held cut keeps them in the model (`s7_a_held_cut_…` in `rules.rs`) |
| 27 | `row_27_bucket_unreachable_for_days` | `edge_cases.rs` |  | A real bucket (roadmap 8.2) |
| 28 | `s8_restore_claims_next_generation_from_sequence_1`, `s8_restore_from_latest_checkpoint_at_or_below_restored_end`, `s8_restoring_queries_at_one_minute_resolution`, `s8_restored_end_before_first_gap`, `s8_detail_back_verifies_checkpoint_and_removes_label` | `rules.rs` |  | Positions set aside are not reported and their ids not reserved; fact reads do not fetch on demand (restore drill, roadmap 8.3) |
| 28a | `s8_restart_after_record_resumes_in_its_generation`, `s8_crash_before_record_restarts_with_next_generation`, `s8_crash_during_step_1_finishes_it_before_ingest`; `inv09_stepwise_restore_from_checkpoint` | `rules.rs`; `invariants.rs` |  | A crash inside a download: a download is atomic in the model (kill loop, roadmap 8.3) |
| 28b | `s8_two_restores_from_one_bucket_claim_different_generations`, `s8_superseded_writer_stops_uploading`, `s8_drill_is_read_only_and_claims_nothing` | `rules.rs` |  | Two concurrent restores: the model does not read the claims again after uploading its record (fault injection, roadmap 8.3) |
| 29 | `row_29_late_fact_for_span_without_local_detail`; `s8_replayed_minute_without_its_detail_is_stale` | `edge_cases.rs`; `rules.rs` |  |  |
| 30 | `row_30_series_ceiling` | `edge_cases.rs` |  | Memory per series (load test, roadmap 10.1) |
| 31 | `row_31_nan_or_infinite_recorded_as_bad_without_value`; `s2_5_absent_recorded_bad_whatever_quality_supplied`, `s2_4_absent_compared_by_supplied_quality`, `s2_5_absent_changes_no_summary_or_live_state` | `edge_cases.rs`; `rules.rs` |  | A decimal value out of range: the model has no decimal series (before roadmap 5.1) |
| 32 | `row_32_newer_format_refused` | `edge_cases.rs` |  | Golden files (roadmap 4.2) |
| 33 | `row_33_emit_from_a_delivery_does_not_block_and_a_cycle_is_not_rejected` | `edge_cases.rs` |  | **Partial.** Emitting off the writer thread: the model is synchronous (roadmap 5.2). `emits` and the cycle test (Q-78, settled): not yet modelled (follow-up item), and the test pins the model's gap, a cycle accepted |
| 34 | `row_34_route_added_while_catching_up` | `edge_cases.rs` |  |  |
| 35 | `row_35_window_with_no_new_data_or_edge_in_open_minute` | `edge_cases.rs` |  |  |
| 36 | `row_36_scheduled_value_for_tomorrow`; `s5_4_stale_for_on_a_scheduled_series` | `edge_cases.rs`; `rules.rs` |  |  |
| 37 | `row_37_forecast_reissued` | `edge_cases.rs` |  |  |
| 37b | `row_37b_forecast_source_falls_silent` | `edge_cases.rs` |  |  |
| 38 | `row_38_window_over_tomorrow_on_scheduled_or_forecast_series` | `edge_cases.rs` |  |  |
| 39 | `row_39_window_ending_after_now_on_an_observed_series` | `edge_cases.rs` |  |  |
| 40 | `row_40_interval_reading_off_its_phase` | `edge_cases.rs` |  | The calendar-length clauses and the duplicate before the phase check (Q-45): not yet modelled (follow-up item) |
| 41 | `row_41_window_edge_inside_an_interval` | `edge_cases.rs` |  |  |
| 42 | `row_42_interval_missing` | `edge_cases.rs` |  |  |
| 43 | — | — |  | Calendar-length interval series (Q-45): not yet modelled (follow-up item) |
| 44 | — | — |  | Calendar-length interval series (Q-45): not yet modelled (follow-up item) |
| 45 | — | — |  | Calendar-length interval series (Q-45), and an interval zone dropped or become a link (Q-80): not yet modelled (follow-up item) |
| 46 | — | — |  | Calendar-length interval series (Q-45): not yet modelled (follow-up item) |

```bash
cargo test --release                         # faster
PROPTEST_CASES=10000 cargo test --release    # the deep CI cases on pull requests (40,000 nightly)
../.github/deep-shards.sh run invariants-5   # one shard of that run; set PROPTEST_CASES the same way
cargo run --example basic
```
