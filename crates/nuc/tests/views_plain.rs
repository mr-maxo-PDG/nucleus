//! The view logic and daemon against the plain test double, so it runs where ProjFS is off.

mod common;

use common::scenarios::{self as s, Kind};

#[test]
fn reads_and_lists() {
    s::reads_and_lists(Kind::Plain)
}

#[test]
fn status_then_submit_lands_exactly_those() {
    s::status_then_submit_lands_exactly_those(Kind::Plain)
}

#[test]
fn sync_applies_another_writer_and_keeps_conflicts() {
    s::sync_applies_another_writer_and_keeps_conflicts(Kind::Plain)
}

#[test]
fn a_refused_submit_leaves_the_view_untouched() {
    s::a_refused_submit_leaves_the_view_untouched(Kind::Plain)
}

#[test]
fn a_restarted_daemon_serves_reads_and_catches_edits_made_while_down() {
    s::a_restarted_daemon_serves_reads_and_catches_edits_made_while_down(Kind::Plain)
}

#[test]
fn two_views_share_one_object_per_blob() {
    s::two_views_share_one_object_per_blob(Kind::Plain)
}

#[test]
fn unview_refuses_unsubmitted_changes_and_leaves_files() {
    s::unview_refuses_unsubmitted_changes_and_leaves_files(Kind::Plain)
}

#[test]
fn a_view_needs_an_empty_folder() {
    s::a_view_needs_an_empty_folder(Kind::Plain)
}

#[test]
fn a_command_outside_a_view_says_so() {
    let home = tempfile::tempdir().unwrap();
    let out = common::nuc(home.path(), home.path(), None, &["status"]);
    assert!(!out.status.success());
    assert!(common::stderr(&out).contains("not inside a view"), "{}", common::stderr(&out));
}

#[test]
fn a_daemon_refuses_a_wrong_token() {
    let home = tempfile::tempdir().unwrap();
    let handle = nuc::daemon::serve(home.path(), std::sync::Arc::new(nuc::view::plain::Plain)).unwrap();
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let res = agent.get(format!("http://127.0.0.1:{}/views", handle.info.port)).header("x-nuc-token", "guess").call().unwrap();
    assert_eq!(res.status(), 401);
    let second = nuc::daemon::serve(home.path(), std::sync::Arc::new(nuc::view::plain::Plain));
    assert!(second.is_err(), "a second daemon on one home must refuse");
    handle.stop().unwrap();
}

#[test]
fn deleted_and_renamed_folders_show_their_files() {
    s::deleted_and_renamed_folders_show_their_files(Kind::Plain)
}

#[test]
fn a_rename_onto_a_tracked_file_is_seen() {
    s::a_rename_onto_a_tracked_file_is_seen(Kind::Plain)
}

#[test]
fn a_file_a_sync_cannot_update_stays_behind_until_it_can() {
    s::a_file_a_sync_cannot_update_stays_behind_until_it_can(Kind::Plain)
}

#[test]
fn a_synced_file_gets_a_newer_timestamp_and_others_keep_theirs() {
    s::a_synced_file_gets_a_newer_timestamp_and_others_keep_theirs(Kind::Plain)
}

#[test]
fn a_new_empty_folder_stays_watched() {
    s::a_new_empty_folder_stays_watched(Kind::Plain)
}

#[test]
fn a_folder_removed_upstream_keeps_untracked_files() {
    s::a_folder_removed_upstream_keeps_untracked_files(Kind::Plain)
}

#[test]
fn a_save_racing_a_submit_is_kept() {
    s::a_save_racing_a_submit_is_kept()
}

#[test]
fn upstream_changes_reach_a_folder_made_here() {
    s::upstream_changes_reach_a_folder_made_here(Kind::Plain)
}

#[test]
fn a_file_deleted_while_the_daemon_is_down_stays_deleted() {
    s::a_delete_made_while_the_daemon_is_down_is_kept(Kind::Plain, s::Deleted::File)
}

#[test]
fn a_file_in_a_folder_deleted_while_the_daemon_is_down_stays_deleted() {
    s::a_delete_made_while_the_daemon_is_down_is_kept(Kind::Plain, s::Deleted::FileInFolder)
}

#[test]
fn a_folder_deleted_while_the_daemon_is_down_stays_deleted() {
    s::a_delete_made_while_the_daemon_is_down_is_kept(Kind::Plain, s::Deleted::Folder)
}

#[test]
fn a_view_that_fails_to_start_is_stopped() {
    s::a_view_that_fails_to_start_is_stopped()
}

#[test]
fn a_folder_deleted_and_landed_takes_files_added_later() {
    s::a_folder_deleted_and_landed_takes_files_added_later(Kind::Plain, false)
}

#[test]
fn a_nested_folder_deleted_and_landed_takes_files_added_later() {
    s::a_folder_deleted_and_landed_takes_files_added_later(Kind::Plain, true)
}

#[test]
fn a_file_added_under_a_folder_deleted_here_arrives() {
    s::a_file_added_under_a_folder_deleted_here_arrives(Kind::Plain, false)
}

#[test]
fn a_behind_file_saved_after_the_sync_is_a_conflict() {
    s::a_behind_file_saved_after_the_sync_is_a_conflict(Kind::Plain)
}

#[test]
fn a_conflict_of_a_resumed_sync_is_reported() {
    s::a_conflict_of_a_resumed_sync_is_reported(Kind::Plain)
}

#[test]
fn a_renamed_executable_stays_executable() {
    s::a_renamed_executable_stays_executable(Kind::Plain)
}

#[test]
fn a_leftover_temporary_file_is_removed_at_start() {
    s::a_leftover_temporary_file_is_removed_at_start(Kind::Plain)
}

#[test]
fn a_path_that_cannot_be_checked_is_reported() {
    s::a_path_that_cannot_be_checked_is_reported()
}

#[test]
fn a_folder_replaced_by_a_file_is_both_changes() {
    s::a_folder_replaced_by_a_file_is_both_changes(Kind::Plain, false)
}

#[test]
fn a_folder_replaced_by_a_file_then_emptied_upstream() {
    s::a_folder_replaced_by_a_file_is_both_changes(Kind::Plain, true)
}

#[test]
fn a_conflict_blocks_submit_until_resolved() {
    s::a_conflict_blocks_submit_until_resolved(Kind::Plain)
}

#[test]
fn a_conflict_blocks_a_submit_of_other_paths() {
    s::a_conflict_blocks_a_submit_of_other_paths(Kind::Plain)
}

#[test]
fn resolving_a_path_not_in_conflict_changes_nothing() {
    s::resolving_a_path_not_in_conflict_changes_nothing(Kind::Plain)
}

#[test]
fn resolve_takes_paths_from_the_current_folder() {
    s::resolve_takes_paths_from_the_current_folder(Kind::Plain)
}

#[test]
fn ignored_paths_the_base_lacks_are_not_changes() {
    s::ignored_paths_the_base_lacks_are_not_changes(Kind::Plain)
}

#[test]
fn a_gitignore_edit_un_ignoring_a_folder_shows_its_files() {
    s::a_gitignore_edit_un_ignoring_a_folder_shows_its_files(Kind::Plain)
}

#[test]
fn unview_leaves_ignored_files_without_force() {
    s::unview_leaves_ignored_files_without_force(Kind::Plain)
}

#[test]
fn unview_keeps_a_stash_holding_files() {
    s::unview_keeps_a_stash_holding_files(Kind::Plain)
}

#[test]
fn a_forced_unview_of_a_view_that_failed_to_start_empties_tmp() {
    s::a_forced_unview_of_a_view_that_failed_to_start_empties_tmp(Kind::Plain)
}

#[test]
fn a_gitignore_change_shows_what_it_un_ignores_anywhere() {
    s::a_gitignore_change_shows_what_it_un_ignores_anywhere(Kind::Plain)
}

#[test]
fn a_second_gitignore_edit_shows_what_it_un_ignores() {
    s::a_second_gitignore_edit_shows_what_it_un_ignores(Kind::Plain)
}

#[test]
fn a_file_cut_to_nothing_is_modified() {
    s::a_file_cut_to_nothing_is_modified(Kind::Plain)
}

#[test]
fn union_ledgers_appended_by_two_views_land_with_both_rows() {
    s::union_ledgers_appended_by_two_views_land_with_both_rows(Kind::Plain)
}

#[test]
fn a_union_ledger_is_merged_by_the_sync_a_refused_submit_needs() {
    s::a_union_ledger_is_merged_by_the_sync_a_refused_submit_needs(Kind::Plain)
}

#[test]
fn what_git_would_not_union_merge_stays_a_conflict() {
    s::what_git_would_not_union_merge_stays_a_conflict(Kind::Plain)
}

#[test]
fn line_endings_follow_gitattributes_at_status_and_submit() {
    s::line_endings_follow_gitattributes_at_status_and_submit(Kind::Plain)
}

#[test]
fn a_line_ending_rewrite_takes_an_upstream_change() {
    s::a_line_ending_rewrite_takes_an_upstream_change(Kind::Plain)
}

#[test]
fn a_union_ledger_saved_with_crlf_is_merged() {
    s::a_union_ledger_saved_with_crlf_is_merged(Kind::Plain)
}

#[test]
fn an_attributes_edit_reaches_a_file_found_clean() {
    s::an_attributes_edit_reaches_a_file_found_clean(Kind::Plain)
}

#[test]
fn an_upstream_attributes_change_reaches_a_file_found_clean() {
    s::an_upstream_attributes_change_reaches_a_file_found_clean(Kind::Plain)
}

#[test]
fn a_deleted_gitattributes_no_longer_converts() {
    s::a_deleted_gitattributes_no_longer_converts(Kind::Plain)
}

#[test]
fn a_line_ending_rewrite_left_behind_is_updated() {
    s::a_line_ending_rewrite_left_behind_is_updated(Kind::Plain)
}

#[test]
fn a_gitattributes_left_behind_keeps_its_rules() {
    s::a_gitattributes_left_behind_keeps_its_rules(Kind::Plain)
}

#[test]
fn a_union_merge_keeps_what_upstream_cut_from_the_old_base() {
    s::a_union_merge_keeps_what_upstream_cut_from_the_old_base(Kind::Plain)
}

#[test]
fn a_union_merge_takes_the_attributes_of_the_new_base() {
    s::a_union_merge_takes_the_attributes_of_the_new_base(Kind::Plain)
}

#[test]
fn a_save_racing_a_union_merge_is_kept() {
    s::a_save_racing_a_union_merge_is_kept()
}

#[test]
fn a_union_merge_whose_bit_is_not_theirs_stays_a_conflict() {
    s::a_union_merge_whose_bit_is_not_theirs_stays_a_conflict(Kind::Plain)
}

#[test]
fn a_union_ledger_a_sync_could_not_read_is_merged_later() {
    s::a_union_ledger_a_sync_could_not_read_is_merged_later(Kind::Plain)
}

#[test]
fn a_union_ledger_left_behind_whose_bit_is_not_theirs_stays_a_conflict() {
    s::a_union_ledger_left_behind_whose_bit_is_not_theirs_stays_a_conflict(Kind::Plain)
}

#[test]
fn a_union_ledger_left_behind_merges_a_bit_upstream_flipped() {
    s::a_union_ledger_left_behind_merges_a_bit_upstream_flipped(Kind::Plain)
}

#[test]
fn a_union_ledger_left_behind_takes_a_renamed_in_bit_from_the_version_left_behind() {
    s::a_union_ledger_left_behind_takes_a_renamed_in_bit_from_the_version_left_behind(Kind::Plain)
}

#[test]
fn a_union_ledger_a_sync_could_not_write_is_merged_later() {
    s::a_union_ledger_a_sync_could_not_write_is_merged_later(Kind::Plain)
}

#[test]
fn a_union_ledger_left_behind_by_an_older_nuc_merges_with_theirs_bit() {
    s::a_union_ledger_left_behind_by_an_older_nuc_merges_with_theirs_bit(Kind::Plain)
}

#[test]
fn grep_searches_the_base_and_the_views_own_edits() {
    s::grep_searches_the_base_and_the_views_own_edits(Kind::Plain)
}

#[test]
fn mcp_grep_answers_as_claude_codes_grep() {
    common::claude_grep::mcp_grep_answers_as_claude_codes_grep(Kind::Plain, &common::claude_grep::CLAUDE_2_1_319)
}

#[test]
fn mcp_grep_answers_as_claude_code_2_1_321s_grep() {
    common::claude_grep::mcp_grep_answers_as_claude_codes_grep(Kind::Plain, &common::claude_grep::CLAUDE_2_1_321)
}

#[test]
fn discard_undoes_added_modified_and_removed() {
    s::discard_undoes_added_modified_and_removed(Kind::Plain, false)
}

#[test]
fn discard_undoes_an_added_file_saved_with_crlf() {
    s::discard_undoes_added_modified_and_removed(Kind::Plain, true)
}

#[test]
fn discard_returns_a_modified_file_to_the_provider() {
    s::discard_returns_a_modified_file_to_the_provider(Kind::Plain)
}

#[test]
fn discard_clears_a_deleted_folder_without_hydrating_it() {
    s::discard_clears_a_deleted_folder_without_hydrating_it(Kind::Plain)
}

#[test]
fn discard_restores_a_file_deleted_while_the_daemon_was_down() {
    s::discard_restores_a_delete_made_while_the_daemon_was_down(Kind::Plain, s::Deleted::File)
}

#[test]
fn discard_restores_a_file_in_a_folder_deleted_while_the_daemon_was_down() {
    s::discard_restores_a_delete_made_while_the_daemon_was_down(Kind::Plain, s::Deleted::FileInFolder)
}

#[test]
fn discard_restores_a_folder_deleted_while_the_daemon_was_down() {
    s::discard_restores_a_delete_made_while_the_daemon_was_down(Kind::Plain, s::Deleted::Folder)
}

#[test]
fn discard_undoes_a_conflict_and_a_later_submit_lands() {
    s::discard_undoes_a_conflict_and_a_later_submit_lands(Kind::Plain)
}

#[test]
fn discard_leaves_a_held_open_file_and_reports_it() {
    s::discard_leaves_a_held_open_file_and_reports_it(Kind::Plain, false)
}

#[test]
fn discard_leaves_a_held_open_file_in_conflict_and_its_conflict() {
    s::discard_leaves_a_held_open_file_and_reports_it(Kind::Plain, true)
}

#[test]
fn discard_puts_a_behind_file_at_the_base_without_merging() {
    s::discard_puts_a_behind_file_at_the_base_without_merging(Kind::Plain)
}

#[test]
fn discard_forgets_a_renamed_in_executable_bit() {
    s::discard_forgets_a_renamed_in_executable_bit(Kind::Plain)
}

#[test]
fn discard_on_a_clean_view_does_nothing() {
    s::discard_on_a_clean_view_does_nothing(Kind::Plain)
}

#[test]
fn discard_leaves_ignored_files_and_their_folders() {
    s::discard_leaves_ignored_files_and_their_folders(Kind::Plain)
}

#[test]
fn discard_undoes_a_file_put_over_a_folder() {
    s::discard_undoes_a_file_put_over_a_folder(Kind::Plain)
}

#[test]
fn discard_removes_an_empty_folder_the_user_made_over_a_deleted_one() {
    s::discard_removes_an_empty_folder_the_user_made_over_a_deleted_one(Kind::Plain)
}

#[test]
fn discard_keeps_a_folder_holding_an_ignored_file_but_restores_its_files() {
    s::discard_keeps_a_folder_holding_an_ignored_file_but_restores_its_files(Kind::Plain)
}

#[test]
fn discard_restores_a_file_deleted_while_running_as_a_placeholder() {
    s::discard_restores_a_file_deleted_while_running_as_a_placeholder(Kind::Plain)
}

#[test]
fn discard_twice_in_the_gate_shape() {
    s::discard_twice_in_the_gate_shape(Kind::Plain)
}

#[test]
fn discard_is_refused_outside_a_view_and_on_a_view_that_is_not_running() {
    s::discard_is_refused_outside_a_view_and_on_a_view_that_is_not_running()
}

#[test]
fn discard_puts_back_a_file_a_folder_was_made_over() {
    s::discard_puts_back_a_file_a_folder_was_made_over(Kind::Plain)
}

#[test]
fn discard_removes_a_junction_but_not_what_it_points_at() {
    s::discard_removes_a_junction_but_not_what_it_points_at(Kind::Plain, false)
}

#[test]
fn discard_removes_a_junction_made_over_a_deleted_folder() {
    s::discard_removes_a_junction_but_not_what_it_points_at(Kind::Plain, true)
}

#[test]
fn discard_reports_an_empty_folder_it_cannot_remove() {
    s::discard_reports_an_empty_folder_it_cannot_remove(Kind::Plain)
}

#[test]
fn discard_removes_empty_folders_made_while_the_daemon_was_down() {
    s::discard_removes_empty_folders_made_while_the_daemon_was_down()
}

#[test]
fn discard_puts_back_a_file_renamed_to_another_case() {
    s::discard_puts_back_a_file_renamed_to_another_case(Kind::Plain)
}

#[test]
fn a_case_rename_lands_as_a_removal_and_an_addition() {
    s::a_case_rename_lands_as_a_removal_and_an_addition(Kind::Plain)
}

#[test]
fn a_non_ascii_case_rename_lands_as_a_removal_and_an_addition() {
    s::a_non_ascii_case_rename_lands_as_a_removal_and_an_addition(Kind::Plain)
}

#[test]
fn status_lists_changes_by_their_lowercase() {
    s::status_lists_changes_by_their_lowercase(Kind::Plain)
}

#[test]
fn names_ntfs_keeps_apart_are_separate_files() {
    s::names_ntfs_keeps_apart_are_separate_files(Kind::Plain)
}

#[test]
fn discard_puts_back_a_folder_renamed_to_another_case() {
    s::discard_puts_back_a_folder_renamed_to_another_case()
}

#[test]
fn discard_clears_a_read_only_bit() {
    s::discard_clears_a_read_only_bit(Kind::Plain)
}

#[test]
fn discard_removes_a_junction_made_over_a_file() {
    s::discard_removes_a_junction_made_over_a_file(Kind::Plain)
}

#[test]
fn discard_acts_on_nothing_through_a_link_it_could_not_remove() {
    s::discard_acts_on_nothing_through_a_link_it_could_not_remove(Kind::Plain)
}

#[test]
fn discard_and_sync_never_write_through_a_hardlink() {
    s::discard_and_sync_never_write_through_a_hardlink(Kind::Plain)
}

#[test]
fn a_union_merge_never_writes_through_a_hardlink() {
    s::a_union_merge_never_writes_through_a_hardlink(Kind::Plain)
}

#[test]
fn start_never_lists_a_folder_through_a_link() {
    s::start_never_lists_a_folder_through_a_link()
}

#[test]
fn discard_clears_a_read_only_bit_on_an_unwritten_file() {
    s::discard_clears_a_read_only_bit_on_an_unwritten_file(Kind::Plain)
}

#[test]
fn discard_keeps_base_folders_a_file_was_added_to() {
    s::discard_keeps_base_folders_a_file_was_added_to(Kind::Plain)
}

#[test]
fn discard_resets_base_folders_given_attributes_or_streams() {
    s::discard_resets_base_folders_given_attributes_or_streams(Kind::Plain)
}

#[test]
fn discard_resets_files_changed_while_the_daemon_was_down() {
    s::discard_resets_files_changed_while_the_daemon_was_down(Kind::Plain)
}

#[test]
fn discard_resets_base_files_given_attributes_a_new_view_lacks() {
    s::discard_resets_base_files_given_attributes_a_new_view_lacks(Kind::Plain)
}

#[test]
fn discard_replaces_a_base_file_hardlinked_with_its_own_bytes() {
    s::discard_replaces_a_base_file_hardlinked_with_its_own_bytes(Kind::Plain)
}

#[test]
fn discard_resets_files_it_wrote_whole_once_changed_but_for_their_bytes() {
    s::discard_resets_files_it_wrote_whole_once_changed_but_for_their_bytes(Kind::Plain)
}

#[test]
fn discard_never_takes_a_folder_through_an_ignored_link_for_the_users() {
    s::discard_never_takes_a_folder_through_an_ignored_link_for_the_users()
}

#[test]
fn a_pre_submit_hook_grades_exactly_what_lands() {
    s::a_pre_submit_hook_grades_exactly_what_lands(Kind::Plain)
}
