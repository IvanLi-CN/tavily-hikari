# SQLite test triage

Scope: every test under `src/tests/` and `src/server/tests/` whose body contains a
SQLite-only construct (`PRAGMA`, `INDEXED BY`, `EXPLAIN QUERY PLAN`, `unixepoch(`,
`sqlite_pool()`, `SqlitePoolOptions`/`SqliteConnectOptions`/`SqliteConnection`,
`open_sqlite_pool`/`connect_sqlite_test_pool`, or a `temp_db_path` file used for
assertions). 203 tests matched: 51 `ignore`, 152 `port`.

Verdicts: `ignore` means the assertion is about SQLite machinery (query plan, schema
migration, WAL/FK pragma, writer lock, pool pressure) that PostgreSQL cannot exhibit;
`port` means the assertion is product behaviour whose SQLite fixture or readback must be
repointed at PostgreSQL. Module names are file stems; no stem is shared between the two
test roots.

Most ignored tests by module:

- `log_catalog_and_dashboard_sse`: 6
- `request_kind_and_core`: 5
- `maintenance_control_admission`: 4
- `jobs_and_request_log_retention`: 3
- `upstream_reconciliation_engine`: 3

| test module | test name | SQLite-only construct | verdict | reason |
| --- | --- | --- | --- | --- |
| admin_analysis_pressure | analysis_pressure_snapshot_requires_admin_auth_and_exposes_expected_shape | connect_sqlite_test_pool | port | reseed on PG |
| admin_logs_and_summary | api_key_detail_requires_admin_auth | SqlitePoolOptions | port | reseed on PG |
| admin_logs_and_summary | admin_key_list_supports_pagination_filters_and_facets | connect_sqlite_test_pool | port | reseed on PG |
| admin_logs_and_summary | public_summary_hides_quarantined_and_temporary_isolated_counts_without_admin_auth | connect_sqlite_test_pool | port | reseed on PG |
| admin_logs_and_summary | dashboard_overview_returns_lightweight_segments | connect_sqlite_test_pool | port | reseed on PG |
| admin_logs_and_summary | dashboard_overview_degrades_optional_feeds_without_failing_core_summary | connect_sqlite_test_pool | port | reseed on PG |
| admin_logs_and_summary | summary_windows_returns_today_yesterday_and_month_buckets | connect_sqlite_test_pool | port | reseed on PG |
| admin_logs_and_summary | admin_logs_endpoint_returns_unfiltered_and_filtered_pages | connect_sqlite_test_pool | port | reseed on PG |
| admin_logs_and_summary | admin_logs_cursor_and_catalog_endpoints_expose_retention_without_blocking_page_counts | connect_sqlite_test_pool | port | reseed on PG |
| admin_token_filters_and_maintenance | maintenance_worker_limits_remote_http_attempts_to_one_active_request | connect_sqlite_test_pool | port | reseed on PG |
| admin_token_filters_and_maintenance | manual_quota_sync_bypasses_an_aged_reconciliation_turn | connect_sqlite_test_pool | port | reseed on PG |
| admin_token_filters_and_maintenance | maintenance_worker_can_finish_request_logs_gc_while_quota_sync_waits_on_remote_io | connect_sqlite_test_pool | port | reseed on PG |
| admin_token_filters_and_maintenance | revoking_user_sessions_does_not_break_builtin_admin_session | SqlitePoolOptions | port | reseed on PG |
| admin_users_and_tokens | admin_dashboard_sse_snapshot_refreshes_when_recent_alerts_change | SqlitePoolOptions | port | reseed on PG |
| admin_users_and_tokens | account_usage_rollup_queries_use_bounded_indexes_for_active_user_ranking_and_series | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| admin_users_and_tokens | admin_user_management_lists_details_and_updates_quota | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| admin_users_and_tokens | admin_unbound_token_usage_lists_only_unbound_tokens_with_search_sort_and_pagination | connect_sqlite_test_pool | port | reseed on PG |
| admin_users_and_tokens | admin_token_log_views_include_business_credits | SqlitePoolOptions | port | reseed on PG |
| admin_users_and_tokens | admin_user_rankings_http_and_sse_include_identity_and_windowed_leaderboards | connect_sqlite_test_pool | port | reseed on PG |
| admin_users_and_tokens | admin_user_rankings_http_and_sse_surface_stale_fallback_snapshots | SqliteConnectOptions | port | reseed on PG |
| admin_users_shadow_daily_projection | list_users_reports_shadow_daily_usage_as_confirmed_or_projected | SqlitePoolOptions | port | reseed on PG |
| admin_users_shadow_daily_projection | list_users_hides_actual_only_projection_until_compare_ready | SqlitePoolOptions | port | reseed on PG |
| admin_users_shadow_daily_projection | list_users_keeps_shadow_projection_during_precise_cutover_pending | SqlitePoolOptions | port | reseed on PG |
| admin_users_shadow_daily_projection | list_users_keeps_shadow_projection_after_precise_cutover_until_shadow_settles | SqlitePoolOptions | port | reseed on PG |
| admin_users_shadow_daily_projection | list_users_keeps_persisted_shadow_projection_after_gates_turn_off | SqlitePoolOptions | port | reseed on PG |
| admin_users_shadow_daily_projection | list_users_keeps_persisted_shadow_projection_confirmed_when_actual_only_window_pending | SqlitePoolOptions | port | reseed on PG |
| alerts_and_ha_dashboard_defaults | alerts_endpoints_default_to_all_history_while_dashboard_recent_alerts_stays_24h | connect_sqlite_test_pool | port | reseed on PG |
| alerts_and_ha_dashboard_defaults | admin_alerts_canonical_events_use_bounded_projection_reads | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| alerts_and_ha_dashboard_defaults | admin_alerts_warm_discards_a_snapshot_after_source_advance | connect_sqlite_test_pool | port | reseed on PG |
| alerts_and_ha_dashboard_defaults | admin_alerts_canonical_read_waits_for_history_projection_coverage | connect_sqlite_test_pool | port | reseed on PG |
| alerts_and_ha_dashboard_defaults | admin_privacy_status_uses_a_dedicated_read_session_outside_bulk_admission | connect_sqlite_test_pool | ignore | bulk-admission permit required |
| alerts_and_ha_dashboard_defaults | alerts_and_dashboard_recent_alerts_include_api_key_exhausted_and_job_failed | connect_sqlite_test_pool | port | reseed on PG |
| api_keys_and_registration | api_keys_batch_does_not_override_existing_group | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | api_keys_batch_structured_items_store_first_registration_metadata | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | api_keys_batch_structured_items_persist_assigned_proxy_hint_without_registration_metadata | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | api_keys_batch_registration_metadata_does_not_eagerly_prewarm_forward_proxy_geo_cache | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | forward_proxy_geo_refresh_job_records_scheduled_job_and_skips_direct | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | forward_proxy_geo_refresh_scheduler_runs_immediately_before_24h_sleep | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | forward_proxy_geo_refresh_scheduler_rechecks_due_state_without_busy_looping | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | forward_proxy_geo_refresh_scheduler_skips_immediate_run_when_runtime_is_fresh | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | api_keys_batch_structured_items_ignore_stale_assigned_proxy_hint_without_registration_metadata | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | api_keys_batch_structured_items_ignore_direct_assigned_proxy_hint_without_registration_metadata | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | api_keys_batch_updates_existing_registration_metadata_without_overriding_group | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | user_profile_and_user_token_reflect_linuxdo_session | connect_sqlite_test_pool | port | reseed on PG |
| api_keys_and_registration | user_token_events_stream_snapshot_and_enforce_owner_scope | connect_sqlite_test_pool | port | reseed on PG |
| api_keys_and_registration | post_linuxdo_auth_persists_preferred_token_id_in_oauth_state | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | linuxdo_callback_binds_preferred_without_unbinding_existing_end_to_end | SqlitePoolOptions | port | reseed on PG |
| api_keys_and_registration | linuxdo_callback_redirects_first_time_user_when_registration_is_disabled | SqlitePoolOptions | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_snapshot_serves_last_good_while_quota_recovery_runs | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_releases_loading_after_quota_recovery_restart_budget | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_snapshot_event_emits_latest_log_cursor_from_rebuilt_snapshot | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_snapshot_ignores_retained_out_request_logs_in_freshness_probe | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_freshness_notices_same_second_rollup_updates | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_freshness_tracks_time_driven_stale_key_transitions | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_snapshot_rebuilds_when_displayed_log_signature_changes | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_snapshot_rebuilds_when_trend_only_log_window_changes | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_snapshot_does_not_reuse_recent_cache_after_freshness_changes | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_snapshot_rebuilds_when_previous_month_lifecycle_changes | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_overview_snapshot_patches_contiguous_quota_samples | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_recent_job_changes_patch_last_good_without_a_full_overview_rebuild | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_future_quota_sample_patches_when_it_enters_the_window | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_quota_backfill_recovers_in_background_from_last_good | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | dashboard_quota_baseline_backfill_recovers_from_source_revision | connect_sqlite_test_pool | port | reseed on PG |
| dashboard_overview_snapshot | admin_dashboard_sse_snapshot_refreshes_when_quota_totals_change | SqlitePoolOptions | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_callback_persists_refresh_token_and_sync_metadata | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_callback_rejects_inactive_users_before_creating_session | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_callback_records_sync_failure_when_refresh_token_persistence_fails | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_user_sync_job_refreshes_trust_level_and_keeps_old_refresh_token_when_provider_does_not_rotate_it | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_user_sync_job_rejects_existing_browser_sessions_for_deactivated_users | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_user_sync_job_records_invalid_grant_and_preserves_existing_trust_level | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_user_sync_job_marks_run_error_when_rotated_refresh_token_persist_fails | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | linuxdo_user_sync_job_noops_without_refresh_token_crypt_key | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | tavily_http_search_dev_open_admin_fallback_keeps_project_header_without_primary_pin | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | tavily_http_search_hikari_routing_key_is_internal_and_takes_affinity_precedence | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | tavily_http_search_dev_open_admin_explicit_token_charges_bound_account | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | api_keys_bulk_actions_soft_delete_selected_keys | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | api_keys_bulk_actions_clear_quarantine_skips_non_quarantined_keys | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | manual_sync_usage_endpoint_allows_non_active_keys_and_preserves_failed_quota_data | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | api_keys_bulk_actions_sync_usage_handles_mixed_statuses_and_failures | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | api_keys_bulk_actions_sync_usage_streams_progress_events | connect_sqlite_test_pool | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | api_keys_validate_items_probe_usage_through_selected_proxy_node | SqlitePoolOptions | port | reseed on PG |
| linuxdo_oauth_and_admin_keys | api_keys_batch_reports_statuses_and_is_partial_success | SqlitePoolOptions | port | reseed on PG |
| log_catalog_and_dashboard_sse | key_and_token_logs_catalog_scope_and_cache_ttl_work | connect_sqlite_test_pool | port | reseed on PG |
| log_catalog_and_dashboard_sse | log_endpoints_allow_combining_binding_and_selection_filters | connect_sqlite_test_pool | port | reseed on PG |
| log_catalog_and_dashboard_sse | admin_and_key_log_details_return_scoped_bodies_while_list_pages_keep_null_payloads | connect_sqlite_test_pool | port | reseed on PG |
| log_catalog_and_dashboard_sse | admin_logs_endpoint_uses_canonical_request_kind_for_filters_and_view_metadata | connect_sqlite_test_pool | port | reseed on PG |
| log_catalog_and_dashboard_sse | api_keys_schema_upgrade_backfills_created_at_best_effort | SqlitePoolOptions | ignore | schema upgrade backfill |
| log_catalog_and_dashboard_sse | admin_dashboard_sse_snapshot_includes_overview_segments | connect_sqlite_test_pool | port | reseed on PG |
| log_catalog_and_dashboard_sse | request_logs_legacy_api_key_migration_preserves_request_log_foreign_keys | PRAGMA | ignore | foreign-key migration check |
| log_catalog_and_dashboard_sse | request_logs_legacy_api_key_migration_rolls_back_when_fk_check_fails | PRAGMA | ignore | foreign-key migration check |
| log_catalog_and_dashboard_sse | request_logs_migration_ignores_unrelated_auth_token_log_orphans | PRAGMA | ignore | foreign-key migration check |
| log_catalog_and_dashboard_sse | request_logs_not_null_api_key_migration_preserves_references_and_accepts_null_keys | PRAGMA | ignore | foreign-key migration check |
| log_catalog_and_dashboard_sse | api_keys_created_at_backfill_only_runs_once | SqlitePoolOptions | ignore | one-shot backfill marker |
| log_catalog_and_dashboard_sse | compute_signatures_tracks_quarantined_key_count | SqlitePoolOptions | port | reseed on PG |
| mcp_billing_and_sessions | mcp_dev_open_admin_explicit_token_charges_bound_account | connect_sqlite_test_pool | port | reseed on PG |
| mcp_billing_and_sessions | mcp_tools_call_tavily_search_returns_upstream_response_when_billing_write_fails_after_upstream_success | SqlitePoolOptions | port | reseed on PG |
| mcp_billing_and_sessions | mcp_tools_call_tavily_search_business_calls_reservation_survives_auth_token_log_write_failure | connect_sqlite_test_pool | port | reseed on PG |
| mcp_billing_and_sessions | mcp_tools_call_tavily_search_retries_pending_billing_when_sqlite_writer_lock_releases | SqliteConnectOptions | ignore | writer-lock retry |
| mcp_billing_and_sessions | mcp_control_logs_record_gateway_diagnostics | connect_sqlite_test_pool | port | reseed on PG |
| mcp_billing_and_sessions | mcp_pinned_key_unavailable_revokes_session_and_requires_reconnect | connect_sqlite_test_pool | port | reseed on PG |
| mcp_billing_and_sessions | mcp_pinned_exhausted_key_keeps_existing_session_alive | connect_sqlite_test_pool | port | reseed on PG |
| mcp_billing_and_sessions | mcp_rebind_invalidates_previous_sessions | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_primary_rebind_only_revokes_sessions_on_the_old_key | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_session_affinity_pool_balances_new_sessions_and_keeps_existing_sessions_alive | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_session_affinity_pool_balances_concurrent_initializes | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_session_gc_deletes_expired_and_old_revoked_records_after_seven_days | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_follow_up_retries_once_after_retry_after_and_keeps_session_pinned | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_initialize_rebalance_enabled_uses_local_facade | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_rebalance_control_plane_lists_stay_local_and_return_empty_results | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | observed_client_ip_requests_skip_empty_rebalance_control_plane_logs | connect_sqlite_test_pool | port | reseed on PG |
| mcp_rebalance_and_follow_up | mcp_rebalance_tools_call_search_uses_http_upstream_and_strict_headers | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | tavily_http_research_result_returns_error_when_pinned_key_unavailable_without_fallback | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | tavily_http_research_result_uses_exhausted_pinned_key_even_when_other_key_is_active | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | tavily_http_research_result_keeps_prefixed_usage_base_path | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | tavily_http_research_result_reuses_key_selected_by_research_create | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | tavily_http_research_result_prefers_request_id_affinity_over_project_affinity | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | tavily_http_research_result_returns_500_when_owner_lookup_fails | SqlitePoolOptions | port | reseed on PG |
| research_result_and_mcp_subpath | tavily_http_research_result_proxy_error_is_non_billable | SqlitePoolOptions | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_subpath_rejects_authenticated_requests_locally_and_persists_null_key_logs | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_subpath_keeps_missing_and_invalid_token_401_responses | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_subpath_dev_open_admin_fallback_requires_explicit_token | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_non_tool_calls_are_ignored_by_business_quota | SqlitePoolOptions | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_session_delete_405_stays_non_billable_even_when_business_quota_is_exhausted | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_session_delete_non_405_keeps_billable_error_semantics | connect_sqlite_test_pool | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_resources_subscribe_and_unsubscribe_are_ignored_by_business_quota | SqlitePoolOptions | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_tools_call_non_tavily_tool_is_ignored_by_business_quota | SqlitePoolOptions | port | reseed on PG |
| research_result_and_mcp_subpath | mcp_initialize_and_ping_are_ignored_by_business_quota | SqlitePoolOptions | port | reseed on PG |
| system_settings_and_forward_proxy | standby_runtime_start_flag_recovers_after_failed_start_retry | SqliteConnectOptions | ignore | busy-timeout failure |
| system_settings_and_forward_proxy | concurrent_runtime_start_waits_for_failed_attempt_before_returning | SqliteConnectOptions | ignore | busy-timeout failure |
| system_settings_and_forward_proxy | startup_without_restored_runtime_still_waits_for_subscription_readiness | connect_sqlite_test_pool | port | reseed on PG |
| system_settings_and_forward_proxy | mcp_rebalance_tools_call_rejects_invalid_arguments_locally | connect_sqlite_test_pool | port | reseed on PG |
| system_settings_and_forward_proxy | mcp_rebalance_unknown_tool_logs_canonical_failure_kind | connect_sqlite_test_pool | port | reseed on PG |
| system_settings_and_forward_proxy | admin_system_status_reports_compare_phase_and_active_upstream_mcp_sessions | connect_sqlite_test_pool | port | reseed on PG |
| system_settings_and_forward_proxy | admin_mcp_session_bindings_endpoints_filter_and_revoke_only_upstream_sessions | connect_sqlite_test_pool | port | reseed on PG |
| system_settings_reconciliation_status | admin_system_status_reports_reconciliation_diagnostic_timestamps | SqlitePoolOptions | port | reseed on PG |
| tavily_http_search | tavily_http_search_returns_upstream_response_when_billing_write_fails_after_upstream_success | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_search_defers_billing_when_quota_subject_lock_is_lost_before_settle | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_search_business_calls_reservation_survives_auth_token_log_write_failure | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_search_hourly_any_limit_429_is_non_billable_and_excluded_from_rollup | SqlitePoolOptions | port | reseed on PG |
| tavily_http_search | tavily_http_search_replaces_body_api_key_with_tavily_key | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_search_default_api_rebalance_disabled_uses_legacy_project_affinity_effect | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_search_api_rebalance_enabled_uses_generic_selector | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_search_api_rebalance_disabled_uses_legacy_primary | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_research_result_uses_upstream_bearer_and_request_id_path | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search | tavily_http_research_result_encodes_request_id_path_segment_for_upstream | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search_timing | tavily_http_search_returns_429_when_quota_exhausted_and_logs_token_attempt | connect_sqlite_test_pool | port | reseed on PG |
| tavily_http_search_timing | tavily_http_search_serializes_bound_tokens_but_not_distinct_accounts | connect_sqlite_test_pool | port | reseed on PG |
| token_log_details | token_log_details_return_linked_bodies_and_page_results_keep_null_payloads | connect_sqlite_test_pool | port | reseed on PG |
| token_log_details | token_log_details_return_null_bodies_when_no_request_log_is_linked | connect_sqlite_test_pool | port | reseed on PG |
| upstream_support_and_manual_jobs | manual_jobs_trigger_coalesces_running_job_and_returns_representative_row | SqlitePoolOptions | port | reseed on PG |
| upstream_support_and_manual_jobs | manual_request_logs_gc_trigger_rejects_without_a_synthetic_job_when_admission_fails | SqlitePoolOptions | ignore | write-lock admission |
| upstream_support_and_manual_jobs | manual_sync_usage_times_out_and_finishes_job_with_error | SqlitePoolOptions | port | reseed on PG |
| account_quota_and_billing | linuxdo_system_tag_defaults_follow_env_changes_without_overwriting_customized_system_tags | temp_db_path | port | reseed on PG |
| account_quota_and_billing | begin_immediate_sqlite_connection_takes_write_lock_up_front | SqliteConnectOptions | ignore | BEGIN IMMEDIATE lock primitive |
| account_quota_and_billing | dropped_immediate_transaction_never_returns_polluted_connection_to_pool | SqlitePoolOptions | ignore | pool transaction state |
| account_quota_and_billing | manual_key_breakage_fanout_attributes_bound_subjects_as_breakers | temp_db_path | port | reseed on PG |
| account_quota_schema_migration | startup_migrates_legacy_quota_schema_to_semantic_columns | PRAGMA | ignore | quota schema migration |
| account_quota_schema_migration | startup_quota_schema_migration_is_idempotent | PRAGMA | ignore | quota schema migration |
| alert_projection | admin_alerts_canonical_groups_copy_uses_fixed_source_membership | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| alert_projection | alert_projection_recent_summary_does_not_silently_truncate_events | temp_db_path | port | reseed on PG |
| dashboard_month_series | dashboard_rollup_bucket_metrics_can_use_non_86400_second_day_bounds | temp_db_path | port | reseed on PG |
| dashboard_rollup_integrity | integrity_defers_when_a_sqlite_writer_holds_the_sidecar | temp_db_path | ignore | defers on writer lock |
| dashboard_rollup_integrity | integrity_gc_finalizes_an_interrupted_day_end_after_reopen | temp_db_path | port | reseed on PG |
| dashboard_rollup_integrity | integrity_gc_migrates_legacy_reaudit_without_resetting_its_cursor | temp_db_path | port | reseed on PG |
| jobs_and_request_log_retention | quota_subject_lock_retries_transient_sqlite_write_lock | SqlitePoolOptions | ignore | write-lock retry |
| jobs_and_request_log_retention | auth_token_logs_gc_runs_passive_checkpoint_after_deletes | PRAGMA | ignore | WAL checkpoint assertion |
| jobs_and_request_log_retention | request_log_policy_drops_non_business_body_but_keeps_metadata | connect_sqlite_test_pool | port | reseed on PG |
| jobs_and_request_log_retention | standalone_request_logs_gc_initializes_meta_and_blocks_unsealed_legacy_rows | SqliteConnectOptions | ignore | legacy file schema |
| maintenance_control_admission | foreground_manual_enqueue_waits_for_short_pool_pressure | temp_db_path | ignore | pool-pressure admission |
| maintenance_control_admission | scheduler_queue_reads_defer_before_waiting_behind_a_saturated_pool | temp_db_path | ignore | pool-pressure admission |
| maintenance_control_admission | reconciliation_candidate_preparation_defers_before_a_saturated_pool | temp_db_path | ignore | pool-pressure admission |
| maintenance_control_admission | reconciliation_claim_fence_and_run_marker_use_control_budget | temp_db_path | ignore | pool-pressure admission |
| maintenance_queue_performance | request_log_body_gc_candidate_query_uses_time_cursor_index | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| observability_and_lifecycle | announcements_migrate_legacy_title_body_rows_into_content_only_markdown | SqliteConnectOptions | ignore | legacy announcements migration |
| proxy_affinity_runtime_geo | add_or_undelete_key_with_status_keeps_tx_clean_after_insert_failure | SqlitePoolOptions | ignore | trigger and transaction pollution |
| request_kind_and_core | successful_request_logs_do_not_backfill_failure_kind | connect_sqlite_test_pool | port | reseed on PG |
| request_kind_and_core | user_tokens_share_persistent_primary_key_affinity_after_restart | open_sqlite_pool | port | reseed on PG |
| request_kind_and_core | token_primary_rebind_falls_back_to_exhausted_key_when_no_other_active_keys_exist | open_sqlite_pool | port | reseed on PG |
| request_kind_and_core | token_primary_rebind_prefers_active_key_over_existing_exhausted_primary | open_sqlite_pool | port | reseed on PG |
| request_kind_and_core | startup_reruns_request_kind_migration_after_request_log_self_heal | PRAGMA | ignore | request_logs self-heal |
| request_kind_and_core | request_kind_database_migration_claim_reads_state_without_write_lock | temp_db_path | ignore | write-lock claim |
| request_kind_and_core | request_kind_database_migration_retries_after_transient_write_lock | connect_sqlite_test_pool | ignore | write-lock retry |
| request_kind_and_core | request_kind_backfill_batch_retries_after_transient_write_lock | SqliteConnectOptions | ignore | write-lock retry |
| request_kind_and_core | request_kind_database_migration_uses_persisted_upper_bounds | temp_db_path | ignore | request_kind migration |
| request_rollup | startup_preserves_existing_usage_buckets_when_request_value_columns_are_added | PRAGMA | ignore | column-add migration |
| request_rollup | startup_request_value_backfill_preserves_existing_breakdown_for_pruned_buckets | open_sqlite_pool | ignore | schema backfill |
| request_rollup_public_metrics | public_success_breakdown_returns_durable_data_while_flush_is_inflight | SqliteConnectOptions | ignore | write-lock contention |
| request_rollup_public_metrics | request_stats_background_flush_defers_before_pool_acquire_and_preserves_pending_delta | temp_db_path | ignore | pool-pressure admission |
| upstream_reconciliation_continuation | reconciliation_work_projection_uses_period_index | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| upstream_reconciliation_engine | remote_attempt_admission_defer_releases_rate_attempt_reservation | unixepoch() | port | unixepoch() in seed |
| upstream_reconciliation_engine | abandoned_rate_attempt_marker_is_recovered_before_next_reservation | unixepoch() | port | unixepoch() in seed |
| upstream_reconciliation_engine | reconciliation_projection_is_cancellation_safe | connect_sqlite_test_pool | ignore | writer-lock cancel |
| upstream_reconciliation_engine | claimed_engine_run_reaches_a_safe_boundary_after_the_caller_is_cancelled | connect_sqlite_test_pool | ignore | writer-lock cancel |
| upstream_reconciliation_engine | unclaimed_projection_preserves_typed_defer | connect_sqlite_test_pool | ignore | sqlite_pressure defer |
| upstream_reconciliation_projection | reconciliation_research_selector_rotates_with_a_claim_fenced_cursor | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| upstream_reconciliation_projection | reconciliation_projection_preserves_global_min_across_backfill_pages | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| usage_series_and_backfills | request_user_id_backfill_runs_in_resumable_batches | temp_db_path | ignore | no PostgreSQL helper yet |
| user_pressure_analysis | analysis_pressure_rebuild_source_slice_uses_the_time_cursor_index | EXPLAIN QUERY PLAN | ignore | query plan assertion |
| user_tokens_and_pending_billing | user_token_bindings_migration_supports_multi_binding_without_backfill | SqlitePoolOptions | ignore | table rebuild migration |
| user_tokens_and_pending_billing | pending_billing_request_log_metadata_persists_binding_and_selection_effects | connect_sqlite_test_pool | port | reseed on PG |
| user_tokens_and_pending_billing | startup_migration_preserves_legacy_mcp_session_retry_key_effects | connect_sqlite_test_pool | ignore | effect-bucket migration |
| user_tokens_and_pending_billing_effect_bucket_cases | startup_migration_repairs_partially_migrated_effect_bucket_rows | connect_sqlite_test_pool | ignore | effect-bucket migration |
| user_tokens_and_pending_billing_effect_bucket_cases | effect_bucket_migration_precheck_ignores_main_request_logs_leftovers | connect_sqlite_test_pool | ignore | effect-bucket migration |
