# Kayzel's changes to RomP

This is [RompEmu/RomP](https://github.com/RompEmu/RomP) with the changes below. `main` carries them. The last upstream commit is `5fbaab15d4318116dc47fa5da21e71cc10bec0ee`, past `v0.25.0`. Sync future releases, skipping tags already in our history.

## What must survive a sync

Paths without a folder are in `crates/romp-app/src/`. Each row names the tests that fail when the change is lost. Keep the test when the code around it moves.

### Covers

| What a person sees | Where | Tests |
| --- | --- | --- |
| Every cover is whole, sharp and in even rows. A cover of another shape sits on a blurred copy of itself. Posters are the default; real boxes are a setting. | `covers.rs`: `Room::fit`, `shrink`, `tint`, `BACKDROP_BLUR`; `grid.rs`; `app/card_covers.rs`; `GameCard` in `ui/app.slint` | `covers_fit_whole_in_their_room_at_every_scale`, `a_shrunk_cover_keeps_all_four_edges`, `cards_are_made_from_the_large_cover_once_and_again_for_a_sharper_screen`, `covers_are_posters_unless_real_boxes_are_chosen` |
| Covers never come from another server, because a cached file's name starts with its server. A late answer never replaces a newer cover. | `covers.rs`, `covers/cache.rs` | `regression_servers_never_share_art`, `regression_only_the_latest_cover_for_this_scale_can_replace_the_picture`, `pairing_switches_saves_and_releases_the_previous_players_cover_requests` |
| Scrolling a large library does not fill the memory or the disk. | `covers.rs`, `covers/cache.rs`, `return_large_buffers` in `main.rs` | `covers_on_screen_and_beside_it_all_stay_loaded`, `least_recently_used_files_go_first_across_servers_except_visible_games`, `review_another_windows_new_thumbnails_survive_pruning`, `regression_bound_raster_decoding` |

### Saves

| Rule | Where | Tests |
| --- | --- | --- |
| **Order.** A game runs until its emulator is gone. Its save is read and sent after that, and only when it is known to be whole. | `session.rs`, `app/game.rs`, `app/save_sync.rs`, `channels.rs`, `sync.rs` | `random_save_orders`, `stopping_waits_until_the_emulator_is_gone_and_its_save_written`, `only_a_save_known_to_be_whole_is_trusted`, `a_save_written_while_it_uploads_is_not_recorded_as_sent`, `a_game_whose_window_closed_runs_until_its_emulator_is_gone` |
| **Whole files.** After a crash at any step a save is the old one or the new one. | `swap.rs`: `replace`, `recover`; `crates/romp-proto/src/save_file.rs`: `write` | `a_save_is_whole_after_two_kills_in_a_row_at_any_step`, `a_save_is_the_old_one_or_the_new_one_wherever_replacing_it_breaks`, `a_replaced_file_is_on_the_disk_before_its_name_and_the_name_before_it_returns` |
| **Questions.** An answer is only about the save that was shown. A save that came later is never replaced. A question left open comes back. | `channels.rs`, `saves.rs`: `answer_save` | `a_save_that_arrives_after_the_answer_is_not_replaced`, `an_answer_is_only_about_the_save_it_was_asked_about`, `keeping_this_computers_save_waits_for_a_whole_backup`, `a_question_left_unanswered_comes_back_with_the_next_sync` |
| **Folder per account.** Two RomM accounts or servers never share saves. The first account at an address keeps the folder older versions used. While it is not known whose the saves are, nothing starts or syncs. | `accounts.rs`: `claim`, `SignIn`; `paths.rs`: `server_saves_dir`; `store.rs` | `another_account_on_the_same_server_starts_with_nothing_synced`, `nothing_starts_or_syncs_while_it_is_not_known_whose_the_saves_here_are`, `one_bad_copy_is_repaired_and_two_damaged_copies_leave_the_folder_unconfirmed`, `probe_two_servers_find_their_own_old_saves` |
| **Claims and holds.** Pairing copies every older save for good before it claims the folder, away from the window's thread. A game played before its folder was confirmed asks before it syncs. | `saves.rs`: `before_claim`, `mark_claimed_folders`, `before_change`, `permanent_copy`, `hold`, `begin_play`, `end_play`, `needs_answer` | `revision_claim_keeps_both_games_permanently`, `restarting_a_personal_sign_in_never_claims_the_original_folder`, `probe_two_damaged_records_never_authorize_an_upload`, `upgrade_offline_play_and_reconnect`, `keep_local_copies_numeric_saves_off_ui_thread_without_locking_store`, `sign_out_during_before_claim_aborts_claim_without_gap` |
| **Global save lock.** One RomP at a time changes a save folder, across windows and processes. A child process that inherited the file does not keep the lock. | `accounts.rs`: `lock` (`.romp-lock`), called from `saves.rs` and `saves/port.rs` | `a_child_with_the_same_file_handle_does_not_keep_the_lock`, `port_outlives_romp_keeps_lock_and_recovers_save` |
| **Folder saves cut short.** A save folder an emulator did not finish replaces neither the last whole save nor the synced one. | `title_saves.rs`, `saves.rs`: `keep_cut_short` | `a_save_folder_cut_short_replaces_neither_the_last_whole_save_nor_what_was_synced`, `a_save_with_a_file_that_cannot_go_in_a_zip_is_refused_whole` |
| **Files of one name.** Two versions of a game keep separate saves when only their folder or letter case differs. | `saves.rs`: `file_variant` | `files_of_one_name_in_different_folders_keep_saves_of_their_own`, `files_named_alike_but_for_letter_case_keep_saves_of_their_own`, `regression_no_shared_fallback_on_disk_full` |
| **Short saves.** A save of a size the core does not expect is backed up before the first write over it, and the game's page says so. Upstream's `SramLayout` decides which sizes are expected. Save memory that appears after the start gets the save then. | `crates/romp-runner/src/state.rs`: `load_sram`, `load_late_sram`, `memory_appeared`, `back_up`, `save_not_read`, `start_writing`; `SramLayout` and `Sram` from upstream | `a_save_of_another_size_is_backed_up_before_the_first_write_over_it`, `incompatible_saves_are_left_untouched_until_they_are_backed_up`, `save_memory_that_appears_late_gets_the_save_and_never_replaces_it`, `late_save_memory_loads_the_sizes_its_layout_knows`, `late_save_memory_can_create_a_save_and_gets_the_one_that_is_there`, `late_save_memory_with_no_save_is_written_whole_once_even_if_it_shrinks`, `late_save_memory_that_did_not_change_leaves_a_save_it_could_not_take`, `a_save_that_cannot_be_read_late_stays_until_it_is_backed_up`, `save_memory_written_beside_the_game_is_what_is_saved`, `a_short_save_is_written_by_the_writer_thread_at_its_own_size` |

### Games, ports and the server

| What a person sees | Where | Tests |
| --- | --- | --- |
| A download that is empty or cut short is never used. | `download.rs`, `cores.rs`, `rpcs3.rs` | `an_empty_or_cut_answer_is_never_a_whole_file`, `a_failed_system_install_never_publishes_the_marker` |
| An archive unpacks beside the old game and replaces it only when every file is there. A bad name or a full disk is reported before the old game is touched. | `crates/romp-unpack`: `extract`, `Stage`, `Room`; `crates/romp-runner/src/archive.rs` | `an_archive_with_a_refused_name_writes_nothing_and_says_which`, `a_failed_second_rename_puts_the_old_game_back`, `preflight_counts_whole_clusters_for_every_file`, `a_failed_replacement_preserves_the_previous_disc_and_its_saves`, `a_dead_runner_cannot_publish_half_a_disc`, `cancelling_mid_disc_keeps_the_download_and_the_previous_game` |
| The sign-in goes only to the RomM server, below its path. An address without a scheme means HTTPS. | `romm/client.rs` | `the_sign_in_goes_to_the_server_alone`, `the_sign_in_stays_under_the_path_romm_is_at`, `an_address_without_a_scheme_means_https_only` |
| Switch games play in Lichii. Other games play in runners from `runners.toml` or as native ports ([docs/runners.md](docs/runners.md)). | `lichii.rs`, `runners.rs`, `app/outside.rs` | `runners_toml_maps_platforms_to_programs`, `a_port_starts_from_its_manifest_and_syncs_its_own_saves`, `a_port_can_never_reach_outside_its_folder`, `settings_are_seeded_once_and_the_players_stay` |
| A port's saves change with the player, and its files stay locked while it plays. | `saves/port.rs`: `PortLock`, `prepare_port` | `neon_4_another_window_cannot_switch_or_delete_a_live_port`, `port_download_owner_then_guest`, `revision_port_switch_packs_before_sync_and_removes_absent_entries` |
| A port is over when its whole process tree is. When Windows can't put it in a job, it does not start. When the system stops saying what runs, the save stays locked and unsynced until RomP restarts, and the page says so. An emulator is over when its own process is, whatever it leaves running. | `external.rs`: `launch_tree` and `wait_for_all` for ports, `launch` for emulators; `external_lost` in `app/game.rs` | `a_program_is_not_over_while_the_system_cannot_say`, `a_port_romp_lost_track_of_keeps_its_save_locked_until_romp_quits`, `a_port_that_cannot_be_put_in_a_job_does_not_run` (Windows only), `launch_waits_for_child_after_parent_exits`, `emulator_launch_does_not_wait_for_outliving_child`, `launch_does_not_hang_when_detached_grandchild_keeps_stderr` |
| Buttons wrap in narrow windows, hints are readable in the light theme, and a withdrawn install does not hide the next one. | `ui/app.slint`, `app/installs.rs` | `game_actions_wrap_above_the_status`, `light_theme_hints_have_light_ink_on_the_dark_bar`, `withdrawn_cards_follow_the_queue`, `withdrawing_a_queued_install_keeps_the_previous_result` |
| The runner on a teal tile appears on the desktop and in the user guide. | Run `bun packaging/icon/icon.ts` to draw the app icons, `docs/site/public/favicon.png` and `docs/site/src/assets/logo.png`. | `packaging/icon/icon.test.ts` checks each file. The ZIP build checks the icon in `romp.exe`. |

Limit: on Linux and macOS a port's process tree is its process group. A child that starts its own group or session (`setsid`, a daemon) is not waited for, and its later writes to the save are not synced. Windows has no such gap, because a job holds every child.

### Updates and builds

| What must stay | Where | Tests |
| --- | --- | --- |
| Updates and their notes come from `https://releases.kayzel.com/romp`, and RomP never asks upstream's release page. Versions sort by upstream version, then build, and only a `-kayzel.` version is an update. | `updates.rs`: `FEED`, `newer`, `latest`; `app/updates.rs`; `whats_new.rs` | `updates_come_from_this_forks_https_feed`, `versions_sort_by_upstream_then_build`, `an_upstream_release_is_never_an_update`, `this_build_is_one_of_the_forks_versions`, `this_versions_notes_are_in_the_changelog_it_was_built_with` |
| A download is checked by size and SHA-256, and by the names, number and size of the files in it, before anything is replaced. | `updates.rs`: `MAX_FEED`, `MAX_FILE`; `self_update.rs`: `download`, `prepare`, `unpack`; `packaging/windows/files.txt` | `a_changed_short_long_or_failed_download_leaves_nothing`, `a_feed_or_a_file_that_is_too_large_is_refused`, `an_answer_that_never_ends_is_given_up_on`, `a_zip_with_a_name_that_is_not_romps_is_refused_whole`, `a_zip_that_unpacks_to_too_much_is_refused` |
| `romp.exe` and its libraries are there at every step of an update. All old files are in `.romp-update/old` before the first is replaced, and nothing changes them after that. They go only once the version the feed named has had its window open; any other version puts them back. A file that is not the update's, or is missing, undoes the update. An undo that can't finish opens no RomP, says where the old files are, and is tried again at the next start. If the new `romp.exe` can't start at all and nothing undid it, copy `.romp-update/old` over RomP's folder by hand: [docs/releasing.md](docs/releasing.md#what-happens-on-the-computer) has the steps. | `self_update.rs`: `Phase`, `swap`, `undo`, `accept`, `settle`, `say_stuck`, `started`, `finish`, `hand_over`, `give_way`; `finish_update` and `settle` in `main.rs` | `two_kills_at_any_step_leave_all_old_or_all_new_files` and the two after it, `the_backup_shares_no_file_with_the_romp_that_runs`, `a_second_helper_leaves_the_backup_of_the_first_one`, `a_staged_file_that_goes_missing_undoes_the_update`, `an_undo_that_cannot_finish_is_tried_again_and_says_where_the_old_files_are`, `a_start_decides_by_phase_lock_version_files_and_whether_it_can_write` (the table of every start), `a_new_version_that_misses_a_file_does_not_end_the_update`, `a_file_that_goes_missing_while_the_new_version_opens_undoes_the_update`, `a_new_version_whose_file_changes_before_it_opens_is_closed`, `only_the_version_the_update_named_ends_it`, `a_wrong_version_gives_way_to_the_old_one`, `a_new_version_that_stops_before_it_opens_gives_way_to_the_old_one`, `a_new_version_that_is_another_one_gives_way_to_the_old_one`, `a_romp_that_starts_leaves_an_update_that_is_under_way_alone`, `another_window_leaves_a_download_alone` |
| RomP never updates or cleans up when its data folder and `.romp-update` are inside one another, also through links. | `self_update.rs`: `installed`, `is_apart`, `are_apart` | `no_update_where_the_data_and_the_update_folder_are_inside_one_another`, `links_do_not_hide_that_the_data_is_in_the_update_folder` |
| When an update is available, both the library bar and General settings offer **Update**. Close the game first. | `UpdateActions` in `ui/app.slint`, `app/updates.rs` | `settings_can_install_the_update_it_tells_about` |
| A failed update check is silent at the start and one line on Check now. | `app/updates.rs` | `check_now_says_one_line_and_starting_says_nothing` |
| One script builds the Windows ZIP. It publishes only the ZIP whose hash follows `--publish`, from a commit GitHub has, under a version the server does not have. | `packaging/windows/release.ts`, [docs/releasing.md](docs/releasing.md) | `packaging/windows/release.test.ts`, and the ZIP build under Release |
| The Windows build works from Linux with MinGW. | `[target.x86_64-pc-windows-gnu]` in `.cargo/config.toml` | `bun packaging/windows/release.ts` must link both programs. |
| The AppImage carries no upstream update address, and no message tells anyone to run `brew upgrade`. | `Makefile`, `.github/workflows/build.yml`, `app/updates.rs` | `git grep -nE 'gh-releases-zsync\|brew upgrade romp' -- Makefile .github '*.rs' '*.slint'` finds nothing. |

## Where upstream changed the same thing

| Upstream | Which wins, and why |
| --- | --- |
| `22d0e6b`, `5fbaab1` handle GBA save sizes, short Genesis Plus GX saves and empty PicoDrive saves. | Upstream's `SramLayout` knows which bytes to load and write. Keep our writer thread and `save_file::write` for crash recovery. Keep `only_known_gba_sizes_can_load_into_a_larger_region`, `genesis_plus_gx_reopens_short_saves_and_leaves_padding_alone` and `an_erased_picodrive_save_leaves_one_that_was_not_read_alone`. |
| `3022c25` stops the game for an unexpected save size. | Our version lets the player start and backs up the save before overwriting it. An unreadable save still stops the game. Keep `incompatible_saves_are_left_untouched_until_they_are_backed_up`. |
| `3022c25` skips an existing save if memory appears late. | Our version loads the save then so the player can keep playing. Keep `late_save_memory_can_create_a_save_and_gets_the_one_that_is_there`. |
| `3339619`, `16cdaab` send a second launch to the open window. | Keep both behaviors. In `main.rs`, run `finish_update` and `self_update::settle` before `instance::claim`. Release the guard before `self_update::hand_over` so the new process can start. Open the log after the claim unless an update is under way. Keep `link`, `update_failed` and `finish_update` in `Args`, and wait for `may_quit`. See `a_romp_that_handed_over_during_an_update_waits_until_the_other_one_opened`. |
| `16cdaab`, `e783f23` check that the game's page is still open. | Use upstream's `visible_game_id` and `finish_preparing` so questions stay with the right game. Keep our sync errors on the page. See `conflicts_stay_on_the_launching_page`. |
| Upstream's updater and messages | Keep our feed so an upstream build cannot replace this one. See `updates_come_from_this_forks_https_feed`. |
| Upstream's version in `Cargo.toml` | Add our build number so the updater can order releases. See `versions_sort_by_upstream_then_build`. |

## Checks before every release

Run these in order on Linux. Fleet's `adopted.json` has the commands. Set `CARGO_INCREMENTAL=0` for Cargo and run one build at a time.

1. `make fmt-check file-sizes` checks Rust formatting and the 5 MiB file limit.
2. `make translations-check` regenerates both templates with `slint-tr-extractor` 1.18.1 and `xtr` 0.1.11 and checks for changes.
3. `CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets --locked --config 'build.warnings="deny"' -- -D warnings` rejects Linux warnings.
4. Repeat check 3 with `--target x86_64-pc-windows-gnu` after `clippy` and the MinGW environment from `packaging/windows/release.ts` to check Windows code.
5. `CARGO_INCREMENTAL=0 TMPDIR=/tmp ROMP_SAVE_ORDERS=5000 cargo test --workspace --locked --no-fail-fast` exercises the workspace and 5,000 save orders. Only `live_server_sync` is ignored. It needs a real RomM server.
6. `bun test packaging` checks the icons and release script.

No known failures. Reproduce a failure on the previous commit before attributing it to the base.

## Release

Use `<upstream version>-kayzel.<build>`. Increment the build for each release and restart at 1 when the upstream version changes. Set it in `Cargo.toml`, update `Cargo.lock` with `cargo check` and add a section to `CHANGELOG.md` for the in-app notes.

On a clean, pushed commit that passed all six checks, run `CARGO_INCREMENTAL=0 bun packaging/windows/release.ts` once. It links the release programs and verifies the ZIP. A debug runner cannot link because MinGW lacks `msvcrtd`.

Unzip that file on Windows with a separate data folder. Start RomP, play a game, quit and check its save. Keep the previous version. Publish the exact ZIP you tried without rebuilding. Set `RELEASE_URL` and `RELEASE_TOKEN` as described in [Releasing RomP](docs/releasing.md).

```sh
bun packaging/windows/release.ts --publish <SHA-256 of the tested ZIP>
```

The script verifies the hash in `dist/windows`. The ZIP is unsigned. The same server supplies both the download and its hash, so the hash only detects damage.

Read the feed back and compare `version` and `sha256` with the build. A 204 means no release and a 404 means no app.

```sh
curl -fsS https://releases.kayzel.com/romp/stable/release.json
```

To withdraw a release, replace the example version below with the bad one. Read the feed again to confirm it offers the previous version or returns 204.

```sh
curl -fsS -X DELETE -H "Authorization: Bearer $RELEASE_TOKEN" "$RELEASE_URL/releases/stable/0.25.1-kayzel.5"
```

RomP never downgrades. For players who already installed a bad build, publish a fix with a higher build number.
