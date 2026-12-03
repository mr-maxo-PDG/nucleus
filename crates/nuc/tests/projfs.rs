//! Views through Windows ProjFS and a daemon the CLI starts on demand. Where ProjFS is off,
//! every test here fails with the instructions to enable it; none skips.
#![cfg(windows)]

mod common;

use common::scenarios::{self as s, Kind};

#[test]
fn projfs_reads_and_lists() {
    s::reads_and_lists(Kind::Platform)
}

#[test]
fn projfs_status_then_submit_lands_exactly_those() {
    s::status_then_submit_lands_exactly_those(Kind::Platform)
}

#[test]
fn projfs_sync_applies_another_writer_and_keeps_conflicts() {
    s::sync_applies_another_writer_and_keeps_conflicts(Kind::Platform)
}

#[test]
fn projfs_a_refused_submit_leaves_the_view_untouched() {
    s::a_refused_submit_leaves_the_view_untouched(Kind::Platform)
}

#[test]
fn projfs_a_killed_daemon_restarts_serves_reads_and_catches_edits_made_while_down() {
    s::a_restarted_daemon_serves_reads_and_catches_edits_made_while_down(Kind::Platform)
}

#[test]
fn projfs_two_views_share_one_object_per_blob() {
    s::two_views_share_one_object_per_blob(Kind::Platform)
}

#[test]
fn projfs_unview_refuses_unsubmitted_changes_and_leaves_files() {
    s::unview_refuses_unsubmitted_changes_and_leaves_files(Kind::Platform)
}

#[test]
fn projfs_a_view_needs_an_empty_folder() {
    s::a_view_needs_an_empty_folder(Kind::Platform)
}

#[test]
fn projfs_deleted_and_renamed_folders_show_their_files() {
    s::deleted_and_renamed_folders_show_their_files(Kind::Platform)
}

#[test]
fn projfs_a_rename_onto_a_tracked_file_is_seen() {
    s::a_rename_onto_a_tracked_file_is_seen(Kind::Platform)
}

#[test]
fn projfs_a_file_a_sync_cannot_update_stays_behind_until_it_can() {
    s::a_file_a_sync_cannot_update_stays_behind_until_it_can(Kind::Platform)
}

#[test]
fn projfs_a_synced_file_gets_a_newer_timestamp_and_others_keep_theirs() {
    s::a_synced_file_gets_a_newer_timestamp_and_others_keep_theirs(Kind::Platform)
}

#[test]
fn projfs_a_new_empty_folder_stays_watched() {
    s::a_new_empty_folder_stays_watched(Kind::Platform)
}

#[test]
fn projfs_a_folder_removed_upstream_keeps_untracked_files() {
    s::a_folder_removed_upstream_keeps_untracked_files(Kind::Platform)
}

#[test]
fn projfs_upstream_changes_reach_a_folder_made_here() {
    s::upstream_changes_reach_a_folder_made_here(Kind::Platform)
}

#[test]
fn projfs_a_file_deleted_while_the_daemon_is_down_stays_deleted() {
    s::a_delete_made_while_the_daemon_is_down_is_kept(Kind::Platform, s::Deleted::File)
}

#[test]
fn projfs_a_file_in_a_folder_deleted_while_the_daemon_is_down_stays_deleted() {
    s::a_delete_made_while_the_daemon_is_down_is_kept(Kind::Platform, s::Deleted::FileInFolder)
}

#[test]
fn projfs_a_folder_deleted_while_the_daemon_is_down_stays_deleted() {
    s::a_delete_made_while_the_daemon_is_down_is_kept(Kind::Platform, s::Deleted::Folder)
}

#[test]
fn projfs_a_restart_after_a_submit_shows_no_phantom_removals() {
    s::a_restart_after_a_submit_shows_no_phantom_removals(Kind::Platform)
}

#[test]
fn projfs_a_folder_deleted_and_landed_takes_files_added_later() {
    s::a_folder_deleted_and_landed_takes_files_added_later(Kind::Platform, false)
}

#[test]
fn projfs_a_nested_folder_deleted_and_landed_takes_files_added_later() {
    s::a_folder_deleted_and_landed_takes_files_added_later(Kind::Platform, true)
}

#[test]
fn projfs_a_file_added_under_a_folder_deleted_here_arrives() {
    s::a_file_added_under_a_folder_deleted_here_arrives(Kind::Platform, false)
}

#[test]
fn projfs_a_file_added_under_a_folder_deleted_while_down_arrives() {
    s::a_file_added_under_a_folder_deleted_here_arrives(Kind::Platform, true)
}

#[test]
fn projfs_an_upstream_file_on_a_tombstone_is_kept_deleted_while_down() {
    s::an_upstream_file_on_a_tombstone_is_kept_deleted_while_down()
}

#[test]
fn projfs_a_file_deleted_while_down_and_made_again_is_kept() {
    s::a_file_deleted_while_down_and_made_again_is_kept(false)
}

#[test]
fn projfs_a_file_deleted_while_down_and_restored_is_kept() {
    s::a_file_deleted_while_down_and_made_again_is_kept(true)
}

#[test]
fn projfs_a_behind_file_saved_after_the_sync_is_a_conflict() {
    s::a_behind_file_saved_after_the_sync_is_a_conflict(Kind::Platform)
}

#[test]
fn projfs_a_conflict_of_a_resumed_sync_is_reported() {
    s::a_conflict_of_a_resumed_sync_is_reported(Kind::Platform)
}

#[test]
fn projfs_a_renamed_executable_stays_executable() {
    s::a_renamed_executable_stays_executable(Kind::Platform)
}

#[test]
fn projfs_a_failed_fetch_into_a_folder_made_here_leaves_nothing() {
    s::a_failed_fetch_into_a_folder_made_here_leaves_nothing()
}

#[test]
fn projfs_a_failed_fetch_under_a_folder_deleted_here_arrives_later() {
    s::a_failed_fetch_under_a_folder_deleted_here_arrives_later()
}

#[test]
fn projfs_a_kill_inside_a_submit_leaves_the_landed_file() {
    s::a_kill_inside_a_submit_leaves_the_landed_file()
}

#[test]
fn projfs_a_kill_while_placing_serves_the_base_until_resolved() {
    s::a_kill_while_placing_serves_the_base_until_resolved()
}

#[test]
fn projfs_a_kill_while_recording_a_kill_while_placing_keeps_the_conflict() {
    s::a_kill_while_recording_a_kill_while_placing_keeps_the_conflict()
}

#[test]
fn projfs_a_file_deleted_in_a_folder_never_confirmed_is_a_removal() {
    s::a_file_deleted_in_a_folder_never_confirmed_is_a_removal()
}

#[test]
fn projfs_a_file_deleted_in_a_folder_never_confirmed_conflicts_with_an_upstream_change() {
    s::a_file_deleted_in_a_folder_never_confirmed_conflicts_with_an_upstream_change()
}

#[test]
fn projfs_a_deletion_after_a_kill_while_placing_lands_once_resolved() {
    s::a_deletion_after_a_kill_while_placing_lands_once_resolved()
}

#[test]
fn projfs_a_kill_while_placing_found_by_an_open_serves_the_base() {
    s::a_kill_while_placing_found_by_an_open_serves_the_base()
}

#[test]
fn projfs_a_kill_while_placing_takes_a_sync_it_could_not_check() {
    s::a_kill_while_placing_takes_a_sync_it_could_not_check()
}

#[test]
fn projfs_a_confirmed_placement_deleted_while_stopped_is_a_deletion() {
    s::a_confirmed_placement_deleted_while_stopped_is_a_deletion()
}

#[test]
fn projfs_a_sync_failing_to_start_moves_nothing() {
    s::a_sync_failing_to_start_moves_nothing()
}

#[test]
fn projfs_a_touch_the_db_failed_to_record_survives_a_restart() {
    s::a_touch_the_db_failed_to_record_survives_a_restart()
}

#[test]
fn projfs_a_touch_racing_an_untouch_survives_a_restart() {
    s::a_touch_racing_an_untouch_survives_a_restart()
}

#[test]
fn projfs_a_folder_tombstone_left_by_a_failure_is_cleared_later() {
    s::a_folder_tombstone_left_by_a_failure_is_cleared_later()
}

#[test]
fn projfs_a_touched_path_projected_by_a_sync_is_not_placed_by_status() {
    s::a_touched_path_projected_by_a_sync_is_not_placed_by_status()
}

#[test]
fn projfs_only_what_is_read_is_placed() {
    s::only_what_is_read_is_placed()
}

#[test]
fn projfs_a_leftover_temporary_file_is_removed_at_start() {
    s::a_leftover_temporary_file_is_removed_at_start(Kind::Platform)
}

#[test]
fn projfs_an_executable_in_a_renamed_folder_made_here_stays_executable() {
    s::an_executable_in_a_renamed_folder_made_here_stays_executable()
}

#[test]
fn projfs_a_file_made_where_a_renamed_one_was_deleted_is_new() {
    s::a_file_made_where_a_renamed_one_was_deleted_is_new()
}

#[test]
fn projfs_a_folder_replaced_by_a_file_is_both_changes() {
    s::a_folder_replaced_by_a_file_is_both_changes(Kind::Platform, false)
}

#[test]
fn projfs_a_folder_replaced_by_a_file_then_emptied_upstream() {
    s::a_folder_replaced_by_a_file_is_both_changes(Kind::Platform, true)
}

#[test]
fn projfs_a_tombstone_a_failed_replacement_did_not_make_is_kept() {
    s::a_tombstone_a_failed_replacement_did_not_make_is_kept()
}

#[test]
fn projfs_a_kill_inside_a_swap_is_finished_at_start() {
    s::a_kill_inside_a_swap_is_finished_at_start()
}

#[test]
fn projfs_a_placement_that_failed_to_confirm_is_confirmed_later() {
    s::a_placement_that_failed_to_confirm_is_confirmed_later()
}

#[test]
fn projfs_a_stuck_temporary_file_is_skipped_and_removed_later() {
    s::a_stuck_temporary_file_is_skipped_and_removed_later()
}

#[test]
fn projfs_an_upstream_file_under_a_file_made_over_its_folder_is_a_conflict() {
    s::an_upstream_file_under_a_file_made_over_its_folder_is_a_conflict()
}

#[test]
fn projfs_a_missing_file_under_a_file_made_over_its_folder_is_a_conflict() {
    s::a_missing_file_under_a_file_made_over_its_folder_is_a_conflict()
}

#[test]
fn projfs_paths_under_an_unlistable_folder_are_reported() {
    s::paths_under_an_unlistable_folder_are_reported()
}

#[test]
fn projfs_an_edit_a_sync_cannot_look_at_is_not_overwritten() {
    s::an_edit_a_sync_cannot_look_at_is_not_overwritten()
}

#[test]
fn projfs_a_deletion_a_sync_could_not_check_is_a_conflict() {
    s::a_deletion_a_sync_could_not_check_is_a_conflict()
}

#[test]
fn projfs_a_file_made_where_a_renamed_folder_was_is_new() {
    s::a_file_made_where_a_renamed_folder_was_is_new()
}

#[test]
fn projfs_a_renamed_executable_saved_by_renaming_over_it_stays_executable() {
    s::a_renamed_executable_saved_by_renaming_over_it_stays_executable()
}

#[test]
fn projfs_a_file_never_read_beside_an_unchecked_edit_is_not_a_conflict() {
    s::a_file_never_read_beside_an_unchecked_edit_is_not_a_conflict()
}

#[test]
fn projfs_files_never_read_in_a_folder_unlistable_at_start_are_not_conflicts() {
    s::files_never_read_in_a_folder_unlistable_at_start_are_not_conflicts()
}

#[test]
fn projfs_an_unchecked_file_under_a_folder_deleted_here_arrives() {
    s::an_unchecked_file_under_a_folder_deleted_here_arrives()
}

#[test]
fn projfs_an_unchecked_edit_deleted_while_down_in_an_unlistable_folder_is_a_conflict() {
    s::an_unchecked_edit_deleted_while_down_in_an_unlistable_folder_is_a_conflict()
}

#[test]
fn projfs_a_file_first_read_after_an_unchecked_sync_is_edited_on_the_new_version() {
    s::a_file_first_read_after_an_unchecked_sync_is_edited_on_the_new_version()
}

#[test]
fn projfs_a_read_file_a_sync_could_not_check_is_updated_later() {
    s::a_read_file_a_sync_could_not_check_is_updated_later()
}

#[test]
fn projfs_a_deletion_not_yet_checked_is_not_brought_back_by_an_open() {
    s::a_deletion_not_yet_checked_is_not_brought_back_by_an_open()
}

#[test]
fn projfs_a_deletion_not_yet_checked_is_not_brought_back_by_an_open_after_listing_returns() {
    s::a_deletion_not_yet_checked_is_not_brought_back_by_an_open_after_listing_returns()
}

#[test]
fn projfs_a_deletion_whose_check_fails_is_not_taken_for_up_to_date() {
    s::a_deletion_whose_check_fails_is_not_taken_for_up_to_date()
}

#[test]
fn projfs_two_opens_racing_on_a_deletion_not_yet_checked_bring_nothing_back() {
    s::two_opens_racing_on_a_deletion_not_yet_checked_bring_nothing_back()
}

#[test]
fn projfs_an_open_racing_the_check_of_a_deletion_brings_nothing_back() {
    s::an_open_racing_the_check_of_a_deletion_brings_nothing_back()
}

#[test]
fn projfs_an_open_while_a_deletion_is_recorded_brings_nothing_back() {
    s::an_open_while_a_deletion_is_recorded_brings_nothing_back()
}

#[test]
fn projfs_a_check_while_a_deletion_is_recorded_brings_nothing_back() {
    s::a_check_while_a_deletion_is_recorded_brings_nothing_back()
}

#[test]
fn projfs_an_edit_under_a_folder_whose_check_fails_is_not_taken_for_up_to_date() {
    s::an_edit_under_a_folder_whose_check_fails_is_not_taken_for_up_to_date()
}

#[test]
fn projfs_a_conflict_blocks_submit_until_resolved() {
    s::a_conflict_blocks_submit_until_resolved(Kind::Platform)
}

#[test]
fn projfs_a_conflict_blocks_a_submit_of_other_paths() {
    s::a_conflict_blocks_a_submit_of_other_paths(Kind::Platform)
}

#[test]
fn projfs_resolving_a_path_not_in_conflict_changes_nothing() {
    s::resolving_a_path_not_in_conflict_changes_nothing(Kind::Platform)
}

#[test]
fn projfs_resolve_takes_paths_from_the_current_folder() {
    s::resolve_takes_paths_from_the_current_folder(Kind::Platform)
}

#[test]
fn projfs_resolving_a_deletion_against_a_change_lands_the_deletion() {
    s::resolving_a_deletion_against_a_change_lands_the_deletion()
}

#[test]
fn projfs_resolving_a_file_added_under_a_file_made_over_its_folder_lands_the_file() {
    s::resolving_a_file_added_under_a_file_made_over_its_folder_lands_the_file()
}

#[test]
fn projfs_resolving_an_edit_renamed_upstream_lands_the_edit() {
    s::resolving_an_edit_renamed_upstream_lands_the_edit()
}

#[test]
fn projfs_resolving_an_unverified_conflict_is_refused() {
    s::resolving_an_unverified_conflict_is_refused()
}

#[test]
fn projfs_resolving_a_conflict_that_cannot_be_read_is_refused() {
    s::resolving_a_conflict_that_cannot_be_read_is_refused()
}

#[test]
fn projfs_a_kill_inside_a_resolve_leaves_each_path_resolved_or_in_conflict() {
    s::a_kill_inside_a_resolve_leaves_each_path_resolved_or_in_conflict()
}

#[test]
fn projfs_resolving_a_missing_file_under_a_file_made_over_its_folder_lands_the_file() {
    s::resolving_a_missing_file_under_a_file_made_over_its_folder_lands_the_file()
}

#[test]
fn projfs_daemon_log_traces_notifications_and_an_empty_submit() {
    s::daemon_log_traces_notifications_and_an_empty_submit()
}

#[test]
fn projfs_a_first_run_makes_its_home() {
    s::a_first_run_makes_its_home()
}

#[test]
fn projfs_a_failing_test_keeps_its_daemon_log() {
    s::a_failing_test_keeps_its_daemon_log()
}

#[test]
fn projfs_a_sync_killed_before_forgetting_hidden_paths_forgets_them_on_resume() {
    s::a_sync_killed_before_forgetting_hidden_paths_forgets_them_on_resume()
}

#[test]
fn projfs_a_view_killed_before_its_row_is_written_stays_listed_until_restart() {
    s::a_view_killed_before_its_row_is_written_stays_listed_until_restart()
}

#[test]
fn projfs_an_unview_killed_after_its_row_is_gone_stays_listed_until_restart() {
    s::an_unview_killed_after_its_row_is_gone_stays_listed_until_restart()
}

#[test]
fn projfs_a_sync_forgets_hidden_paths_the_base_dropped() {
    s::a_sync_forgets_hidden_paths_the_base_dropped()
}

#[test]
fn projfs_ignored_paths_the_base_lacks_are_not_changes() {
    s::ignored_paths_the_base_lacks_are_not_changes(Kind::Platform)
}

#[test]
fn projfs_a_gitignore_edit_un_ignoring_a_folder_shows_its_files() {
    s::a_gitignore_edit_un_ignoring_a_folder_shows_its_files(Kind::Platform)
}

#[test]
fn projfs_unview_leaves_ignored_files_without_force() {
    s::unview_leaves_ignored_files_without_force(Kind::Platform)
}

#[test]
fn projfs_unview_releases_the_folder_while_its_daemon_runs() {
    s::unview_releases_the_folder_while_its_daemon_runs(Kind::Platform)
}

#[test]
fn projfs_unview_leaves_no_marker_folder_after_a_sync_placed_files() {
    s::unview_leaves_no_marker_folder_after_a_sync_placed_files(Kind::Platform)
}

#[test]
fn projfs_unview_keeps_a_stash_holding_files() {
    s::unview_keeps_a_stash_holding_files(Kind::Platform)
}

#[test]
fn projfs_a_forced_unview_of_a_view_that_failed_to_start_empties_tmp() {
    s::a_forced_unview_of_a_view_that_failed_to_start_empties_tmp(Kind::Platform)
}

#[test]
fn projfs_a_relative_home_reaches_the_daemon_it_starts() {
    s::a_relative_home_reaches_the_daemon_it_starts(Kind::Platform)
}

#[test]
fn projfs_a_gitignore_change_shows_what_it_un_ignores_anywhere() {
    s::a_gitignore_change_shows_what_it_un_ignores_anywhere(Kind::Platform)
}

#[test]
fn projfs_a_second_gitignore_edit_shows_what_it_un_ignores() {
    s::a_second_gitignore_edit_shows_what_it_un_ignores(Kind::Platform)
}

#[test]
fn projfs_a_file_cut_to_nothing_is_modified() {
    s::a_file_cut_to_nothing_is_modified(Kind::Platform)
}

#[test]
fn projfs_union_ledgers_appended_by_two_views_land_with_both_rows() {
    s::union_ledgers_appended_by_two_views_land_with_both_rows(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_is_merged_by_the_sync_a_refused_submit_needs() {
    s::a_union_ledger_is_merged_by_the_sync_a_refused_submit_needs(Kind::Platform)
}

#[test]
fn projfs_what_git_would_not_union_merge_stays_a_conflict() {
    s::what_git_would_not_union_merge_stays_a_conflict(Kind::Platform)
}

#[test]
fn projfs_line_endings_follow_gitattributes_at_status_and_submit() {
    s::line_endings_follow_gitattributes_at_status_and_submit(Kind::Platform)
}

#[test]
fn projfs_a_line_ending_rewrite_takes_an_upstream_change() {
    s::a_line_ending_rewrite_takes_an_upstream_change(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_saved_with_crlf_is_merged() {
    s::a_union_ledger_saved_with_crlf_is_merged(Kind::Platform)
}

#[test]
fn projfs_an_attributes_edit_reaches_a_file_found_clean() {
    s::an_attributes_edit_reaches_a_file_found_clean(Kind::Platform)
}

#[test]
fn projfs_an_upstream_attributes_change_reaches_a_file_found_clean() {
    s::an_upstream_attributes_change_reaches_a_file_found_clean(Kind::Platform)
}

#[test]
fn projfs_a_deleted_gitattributes_no_longer_converts() {
    s::a_deleted_gitattributes_no_longer_converts(Kind::Platform)
}

#[test]
fn projfs_a_line_ending_rewrite_left_behind_is_updated() {
    s::a_line_ending_rewrite_left_behind_is_updated(Kind::Platform)
}

#[test]
fn projfs_a_gitattributes_left_behind_keeps_its_rules() {
    s::a_gitattributes_left_behind_keeps_its_rules(Kind::Platform)
}

#[test]
fn projfs_a_union_merge_keeps_what_upstream_cut_from_the_old_base() {
    s::a_union_merge_keeps_what_upstream_cut_from_the_old_base(Kind::Platform)
}

#[test]
fn projfs_a_union_merge_takes_the_attributes_of_the_new_base() {
    s::a_union_merge_takes_the_attributes_of_the_new_base(Kind::Platform)
}

#[test]
fn projfs_a_union_merge_whose_bit_is_not_theirs_stays_a_conflict() {
    s::a_union_merge_whose_bit_is_not_theirs_stays_a_conflict(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_a_sync_could_not_read_is_merged_later() {
    s::a_union_ledger_a_sync_could_not_read_is_merged_later(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_left_behind_whose_bit_is_not_theirs_stays_a_conflict() {
    s::a_union_ledger_left_behind_whose_bit_is_not_theirs_stays_a_conflict(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_left_behind_merges_a_bit_upstream_flipped() {
    s::a_union_ledger_left_behind_merges_a_bit_upstream_flipped(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_left_behind_takes_a_renamed_in_bit_from_the_version_left_behind() {
    s::a_union_ledger_left_behind_takes_a_renamed_in_bit_from_the_version_left_behind(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_a_sync_could_not_write_is_merged_later() {
    s::a_union_ledger_a_sync_could_not_write_is_merged_later(Kind::Platform)
}

#[test]
fn projfs_a_union_ledger_left_behind_by_an_older_nuc_merges_with_theirs_bit() {
    s::a_union_ledger_left_behind_by_an_older_nuc_merges_with_theirs_bit(Kind::Platform)
}

#[test]
fn projfs_grep_searches_the_base_and_the_views_own_edits() {
    s::grep_searches_the_base_and_the_views_own_edits(Kind::Platform)
}

#[test]
fn projfs_mcp_grep_answers_as_claude_codes_grep() {
    common::claude_grep::mcp_grep_answers_as_claude_codes_grep(Kind::Platform, &common::claude_grep::CLAUDE_2_1_319)
}

#[test]
fn projfs_mcp_grep_answers_as_claude_code_2_1_321s_grep() {
    common::claude_grep::mcp_grep_answers_as_claude_codes_grep(Kind::Platform, &common::claude_grep::CLAUDE_2_1_321)
}

#[test]
fn projfs_discard_undoes_added_modified_and_removed() {
    s::discard_undoes_added_modified_and_removed(Kind::Platform, false)
}

#[test]
fn projfs_discard_undoes_an_added_file_saved_with_crlf() {
    s::discard_undoes_added_modified_and_removed(Kind::Platform, true)
}

#[test]
fn projfs_discard_returns_a_modified_file_to_the_provider() {
    s::discard_returns_a_modified_file_to_the_provider(Kind::Platform)
}

#[test]
fn projfs_discard_clears_a_deleted_folder_without_hydrating_it() {
    s::discard_clears_a_deleted_folder_without_hydrating_it(Kind::Platform)
}

#[test]
fn projfs_discard_restores_a_file_deleted_while_the_daemon_was_down() {
    s::discard_restores_a_delete_made_while_the_daemon_was_down(Kind::Platform, s::Deleted::File)
}

#[test]
fn projfs_discard_restores_a_file_in_a_folder_deleted_while_the_daemon_was_down() {
    s::discard_restores_a_delete_made_while_the_daemon_was_down(Kind::Platform, s::Deleted::FileInFolder)
}

#[test]
fn projfs_discard_restores_a_folder_deleted_while_the_daemon_was_down() {
    s::discard_restores_a_delete_made_while_the_daemon_was_down(Kind::Platform, s::Deleted::Folder)
}

#[test]
fn projfs_discard_undoes_a_conflict_and_a_later_submit_lands() {
    s::discard_undoes_a_conflict_and_a_later_submit_lands(Kind::Platform)
}

#[test]
fn projfs_discard_leaves_a_held_open_file_and_reports_it() {
    s::discard_leaves_a_held_open_file_and_reports_it(Kind::Platform, false)
}

#[test]
fn projfs_discard_leaves_a_held_open_file_in_conflict_and_its_conflict() {
    s::discard_leaves_a_held_open_file_and_reports_it(Kind::Platform, true)
}

#[test]
fn projfs_discard_puts_a_behind_file_at_the_base_without_merging() {
    s::discard_puts_a_behind_file_at_the_base_without_merging(Kind::Platform)
}

#[test]
fn projfs_discard_forgets_a_renamed_in_executable_bit() {
    s::discard_forgets_a_renamed_in_executable_bit(Kind::Platform)
}

#[test]
fn projfs_discard_on_a_clean_view_does_nothing() {
    s::discard_on_a_clean_view_does_nothing(Kind::Platform)
}

#[test]
fn projfs_discard_leaves_ignored_files_and_their_folders() {
    s::discard_leaves_ignored_files_and_their_folders(Kind::Platform)
}

#[test]
fn projfs_discard_undoes_a_file_put_over_a_folder() {
    s::discard_undoes_a_file_put_over_a_folder(Kind::Platform)
}

#[test]
fn projfs_discard_removes_an_empty_folder_the_user_made_over_a_deleted_one() {
    s::discard_removes_an_empty_folder_the_user_made_over_a_deleted_one(Kind::Platform)
}

#[test]
fn projfs_discard_keeps_a_folder_holding_an_ignored_file_but_restores_its_files() {
    s::discard_keeps_a_folder_holding_an_ignored_file_but_restores_its_files(Kind::Platform)
}

#[test]
fn projfs_discard_restores_a_file_deleted_while_running_as_a_placeholder() {
    s::discard_restores_a_file_deleted_while_running_as_a_placeholder(Kind::Platform)
}

#[test]
fn projfs_discard_twice_in_the_gate_shape() {
    s::discard_twice_in_the_gate_shape(Kind::Platform)
}

#[test]
fn projfs_discard_finishes_a_half_done_change_first() {
    s::discard_finishes_a_half_done_change_first()
}

#[test]
fn projfs_discard_leaves_an_unfinished_change_it_cannot_check() {
    s::discard_leaves_an_unfinished_change_it_cannot_check()
}

#[test]
fn projfs_discard_retries_a_folder_tombstone_it_could_not_clear() {
    s::discard_retries_a_folder_tombstone_it_could_not_clear()
}

#[test]
fn projfs_discard_waits_for_a_command_holding_the_view() {
    s::discard_waits_for_a_command_holding_the_view()
}

#[test]
fn projfs_discard_puts_back_a_file_a_folder_was_made_over() {
    s::discard_puts_back_a_file_a_folder_was_made_over(Kind::Platform)
}

#[test]
fn projfs_discard_removes_a_junction_but_not_what_it_points_at() {
    s::discard_removes_a_junction_but_not_what_it_points_at(Kind::Platform, false)
}

#[test]
fn projfs_discard_removes_a_junction_made_over_a_deleted_folder() {
    s::discard_removes_a_junction_but_not_what_it_points_at(Kind::Platform, true)
}

#[test]
fn projfs_discard_reports_an_empty_folder_it_cannot_remove() {
    s::discard_reports_an_empty_folder_it_cannot_remove(Kind::Platform)
}

#[test]
fn projfs_discard_reports_a_file_it_can_read_but_not_replace() {
    s::discard_reports_a_file_it_can_read_but_not_replace()
}

#[test]
fn projfs_discard_puts_back_a_file_renamed_to_another_case() {
    s::discard_puts_back_a_file_renamed_to_another_case(Kind::Platform)
}

#[test]
fn projfs_a_case_rename_lands_as_a_removal_and_an_addition() {
    s::a_case_rename_lands_as_a_removal_and_an_addition(Kind::Platform)
}

#[test]
fn projfs_a_non_ascii_case_rename_lands_as_a_removal_and_an_addition() {
    s::a_non_ascii_case_rename_lands_as_a_removal_and_an_addition(Kind::Platform)
}

#[test]
fn projfs_names_ntfs_keeps_apart_are_separate_files() {
    s::names_ntfs_keeps_apart_are_separate_files(Kind::Platform)
}

#[test]
fn projfs_discard_clears_a_read_only_bit() {
    s::discard_clears_a_read_only_bit(Kind::Platform)
}

#[test]
fn projfs_discard_resets_base_files_changed_but_for_their_bytes() {
    s::discard_resets_base_files_changed_but_for_their_bytes()
}

#[test]
fn projfs_discard_removes_a_junction_made_over_a_file() {
    s::discard_removes_a_junction_made_over_a_file(Kind::Platform)
}

#[test]
fn projfs_discard_acts_on_nothing_through_a_link_it_could_not_remove() {
    s::discard_acts_on_nothing_through_a_link_it_could_not_remove(Kind::Platform)
}

#[test]
fn projfs_discard_leaves_folders_under_a_path_it_could_not_check() {
    s::discard_leaves_folders_under_a_path_it_could_not_check()
}

#[test]
fn projfs_discard_and_sync_never_write_through_a_hardlink() {
    s::discard_and_sync_never_write_through_a_hardlink(Kind::Platform)
}

#[test]
fn projfs_a_union_merge_never_writes_through_a_hardlink() {
    s::a_union_merge_never_writes_through_a_hardlink(Kind::Platform)
}

#[test]
fn projfs_discard_clears_a_read_only_bit_on_an_unwritten_file() {
    s::discard_clears_a_read_only_bit_on_an_unwritten_file(Kind::Platform)
}

#[test]
fn projfs_discard_resets_unwritten_placeholders_given_a_stream_or_attribute() {
    s::discard_resets_unwritten_placeholders_given_a_stream_or_attribute()
}

#[test]
fn projfs_start_never_lists_through_a_link_for_files_placed_under_it() {
    s::start_never_lists_through_a_link_for_files_placed_under_it()
}

#[test]
fn projfs_a_kill_inside_a_merge_puts_the_old_file_back() {
    s::a_kill_inside_a_merge_puts_the_old_file_back()
}

#[test]
fn projfs_a_read_only_file_swapped_out_leaves_nothing_in_the_stash() {
    s::a_read_only_file_swapped_out_leaves_nothing_in_the_stash()
}

#[test]
fn projfs_discard_keeps_base_folders_a_file_was_added_to() {
    s::discard_keeps_base_folders_a_file_was_added_to(Kind::Platform)
}

#[test]
fn projfs_discard_resets_base_folders_given_attributes_or_streams() {
    s::discard_resets_base_folders_given_attributes_or_streams(Kind::Platform)
}

#[test]
fn projfs_discard_resets_files_changed_while_the_daemon_was_down() {
    s::discard_resets_files_changed_while_the_daemon_was_down(Kind::Platform)
}

#[test]
fn projfs_discard_resets_base_files_given_attributes_a_new_view_lacks() {
    s::discard_resets_base_files_given_attributes_a_new_view_lacks(Kind::Platform)
}

#[test]
fn projfs_discard_replaces_a_base_file_hardlinked_with_its_own_bytes() {
    s::discard_replaces_a_base_file_hardlinked_with_its_own_bytes(Kind::Platform)
}

#[test]
fn projfs_discard_resets_files_it_wrote_whole_once_changed_but_for_their_bytes() {
    s::discard_resets_files_it_wrote_whole_once_changed_but_for_their_bytes(Kind::Platform)
}

#[test]
fn projfs_a_sync_removes_a_dropped_folder_discard_left_changed() {
    s::a_sync_removes_a_dropped_folder_discard_left_changed()
}

#[test]
fn projfs_discard_resets_unread_placeholders_without_hydrating_them() {
    s::discard_resets_unread_placeholders_without_hydrating_them()
}

#[test]
fn projfs_a_file_made_while_a_merge_is_undone_is_kept() {
    s::a_file_made_while_a_merge_is_undone_is_kept()
}

#[test]
fn projfs_a_pre_submit_hook_grades_exactly_what_lands() {
    s::a_pre_submit_hook_grades_exactly_what_lands(Kind::Platform)
}
