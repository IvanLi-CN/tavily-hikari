use super::*;

#[test]
fn linuxdo_credit_recharge_adds_hourly_daily_and_monthly_quota() {
    let base = AccountQuotaLimits {
        business_calls_1h_limit: 20,
        daily_credits_limit: 30,
        monthly_credits_limit: 40,
        inherits_defaults: false,
    };
    let resolution = build_account_quota_resolution_with_recharge(
        base,
        Vec::new(),
        LinuxDoCreditRechargeQuotaDelta::default(),
        linuxdo_credit_recharge_quota_delta(2000),
        LinuxDoCreditRechargeQuotaDelta::default(),
    );

    assert_eq!(resolution.effective.business_calls_1h_limit, 60);
    assert_eq!(resolution.effective.daily_credits_limit, 230);
    assert_eq!(resolution.effective.monthly_credits_limit, 2040);
    let recharge = resolution
        .breakdown
        .iter()
        .find(|entry| entry.kind == "entitlement_month")
        .expect("monthly entitlement row");
    assert_eq!(recharge.business_calls_1h_delta, 40);
    assert_eq!(recharge.daily_credits_delta, 200);
    assert_eq!(recharge.monthly_credits_delta, 2000);
}

#[tokio::test]
async fn account_entitlements_add_monthly_and_permanent_quota_without_frontend_leak() {
    let db_path = temp_db_path("account-entitlements-quota");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "account-entitlements-quota".to_string(),
            username: Some("entitlements".to_string()),
            name: Some("Entitlements".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");
    proxy
        .update_account_business_quota_limits(&user.user_id, 10, 20, 30)
        .await
        .expect("set base quota");
    let month_start = start_of_local_month_utc_ts(Local::now());
    let now = Utc::now().timestamp();
    proxy
        .create_account_entitlement(&AccountEntitlementRecord {
            id: 0,
            user_id: user.user_id.clone(),
            scope_kind: ACCOUNT_ENTITLEMENT_SCOPE_MONTH.to_string(),
            month_start,
            business_calls_1h_delta: 4,
            daily_credits_delta: 5,
            monthly_credits_delta: 6,
            backend_note: "backend monthly".to_string(),
            frontend_note: "frontend monthly".to_string(),
            source_kind: ACCOUNT_ENTITLEMENT_SOURCE_KIND_ADMIN.to_string(),
            source_id: "admin-test-month".to_string(),
            actor_user_id: Some("actor-1".to_string()),
            actor_display_name: Some("Actor One".to_string()),
            created_at: now,
        })
        .await
        .expect("create monthly entitlement");
    proxy
        .create_account_entitlement(&AccountEntitlementRecord {
            id: 0,
            user_id: user.user_id.clone(),
            scope_kind: ACCOUNT_ENTITLEMENT_SCOPE_PERMANENT.to_string(),
            month_start: 0,
            business_calls_1h_delta: -1,
            daily_credits_delta: 7,
            monthly_credits_delta: 8,
            backend_note: "backend permanent".to_string(),
            frontend_note: "frontend permanent".to_string(),
            source_kind: ACCOUNT_ENTITLEMENT_SOURCE_KIND_ADMIN.to_string(),
            source_id: "admin-test-permanent".to_string(),
            actor_user_id: None,
            actor_display_name: Some("Actor Two".to_string()),
            created_at: now + 1,
        })
        .await
        .expect("create permanent entitlement");

    let summary = proxy
        .user_dashboard_summary(&user.user_id, None)
        .await
        .expect("dashboard summary");
    assert_eq!(summary.business_calls_1h.limit, 113);
    assert_eq!(summary.daily_credits_limit, 532);
    assert_eq!(summary.monthly_credits_limit, 5044);
    assert_eq!(summary.recharge.current_month_entitlement_credits, 0);

    let entitlements = proxy
        .list_account_entitlements(&user.user_id, None, None, None, 10)
        .await
        .expect("list entitlements");
    assert_eq!(entitlements.len(), 2);
    assert!(
        entitlements
            .iter()
            .any(|entry| entry.frontend_note == "frontend monthly")
    );
    let month_filtered_entitlements = proxy
        .list_account_entitlements(
            &user.user_id,
            None,
            Some(month_start),
            Some(shift_local_month_start_utc_ts(month_start, 1)),
            10,
        )
        .await
        .expect("list entitlements with month range");
    assert_eq!(month_filtered_entitlements.len(), 2);
    assert!(month_filtered_entitlements.iter().any(|entry| {
        entry.scope_kind == ACCOUNT_ENTITLEMENT_SCOPE_PERMANENT && entry.month_start == 0
    }));
    let month_only_entitlements = proxy
        .list_account_entitlements(
            &user.user_id,
            Some(ACCOUNT_ENTITLEMENT_SCOPE_MONTH),
            Some(month_start),
            Some(shift_local_month_start_utc_ts(month_start, 1)),
            10,
        )
        .await
        .expect("list monthly entitlements with month range");
    assert_eq!(month_only_entitlements.len(), 1);
    assert_eq!(
        month_only_entitlements[0].scope_kind,
        ACCOUNT_ENTITLEMENT_SCOPE_MONTH
    );

    let bulk_deltas = proxy
        .key_store
        .sum_account_entitlement_deltas_for_users(std::slice::from_ref(&user.user_id), month_start)
        .await
        .expect("bulk entitlement deltas");
    let (base_delta, monthly_delta, permanent_delta) = bulk_deltas
        .get(&user.user_id)
        .copied()
        .expect("user deltas");
    assert_eq!(base_delta.hourly_delta, 0);
    assert_eq!(base_delta.daily_delta, 0);
    assert_eq!(base_delta.monthly_delta, 0);
    assert_eq!(monthly_delta.hourly_delta, 4);
    assert_eq!(monthly_delta.daily_delta, 5);
    assert_eq!(monthly_delta.monthly_delta, 6);
    assert_eq!(permanent_delta.hourly_delta, -1);
    assert_eq!(permanent_delta.daily_delta, 7);
    assert_eq!(permanent_delta.monthly_delta, 8);

    let permanent_only_user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "account-entitlements-permanent-only".to_string(),
            username: Some("permanent_only".to_string()),
            name: Some("Permanent Only".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert permanent-only user");
    proxy
        .create_account_entitlement(&AccountEntitlementRecord {
            id: 0,
            user_id: permanent_only_user.user_id.clone(),
            scope_kind: ACCOUNT_ENTITLEMENT_SCOPE_PERMANENT.to_string(),
            month_start: 0,
            business_calls_1h_delta: 1,
            daily_credits_delta: 2,
            monthly_credits_delta: 3,
            backend_note: "backend permanent only".to_string(),
            frontend_note: "frontend permanent only".to_string(),
            source_kind: ACCOUNT_ENTITLEMENT_SOURCE_KIND_ADMIN.to_string(),
            source_id: "admin-test-permanent-only".to_string(),
            actor_user_id: None,
            actor_display_name: Some("Actor Three".to_string()),
            created_at: now + 2,
        })
        .await
        .expect("create permanent-only entitlement");
    let permanent_only_summary = proxy
        .account_entitlement_summary(&permanent_only_user.user_id)
        .await
        .expect("permanent-only entitlement summary");
    assert_eq!(permanent_only_summary.effective_until_month_start, None);

    let _ = std::fs::remove_file(db_path);
}

#[test]
fn linuxdo_credit_recharge_price_config_enforces_normal_and_test_ranges() {
    let normal = LinuxDoCreditRechargePriceConfig::normal();
    assert_eq!(
        linuxdo_credit_recharge_money_cents(1000, 1, normal),
        Some(5_000)
    );
    assert_eq!(
        linuxdo_credit_recharge_money_cents(2000, 3, normal),
        Some(30_000)
    );
    assert_eq!(
        linuxdo_credit_recharge_money_cents(20_000, 12, normal),
        Some(1_200_000)
    );
    assert_eq!(linuxdo_credit_recharge_money_cents(1, 1, normal), None);
    assert_eq!(linuxdo_credit_recharge_money_cents(21_000, 1, normal), None);
    assert_eq!(linuxdo_credit_recharge_money_cents(1000, 13, normal), None);

    let test = LinuxDoCreditRechargePriceConfig::test_price();
    assert_eq!(linuxdo_credit_recharge_money_cents(1, 1, test), Some(100));
    assert_eq!(linuxdo_credit_recharge_money_cents(2, 1, test), None);
    assert_eq!(linuxdo_credit_recharge_money_cents(1, 2, test), None);
    assert_eq!(
        linuxdo_credit_recharge_money_cents(1000, 1, test),
        Some(5_000)
    );
    assert_eq!(linuxdo_credit_recharge_quota_delta(1).hourly_delta, 1);
    assert_eq!(linuxdo_credit_recharge_quota_delta(1).daily_delta, 1);
}

#[tokio::test]
async fn linuxdo_credit_recharge_entitlement_starts_from_payment_month() {
    let db_path = temp_db_path("linuxdo-recharge-payment-month");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-payment-month".to_string(),
            username: Some("payment_month".to_string()),
            name: Some("Payment Month".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");
    let payment_month = start_of_local_month_utc_ts(Local::now());
    let previous_month = shift_local_month_start_utc_ts(payment_month, -1);
    let next_month = shift_local_month_start_utc_ts(payment_month, 1);
    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_payment_month".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
        credits: 1000,
        months: 2,
        money_cents: 10_000,
        quote_month_start: payment_month,
        final_money_cents: 10_000,
        final_hourly_delta: 20,
        final_daily_delta: 100,
        final_monthly_delta: 1000,
        month_end_clamp_applied: false,
        quote_snapshot_json: None,
        trade_no: None,
        payment_url: None,
        order_name: "Payment month recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(payment_month - 60),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(payment_month - 60),
        created_at: payment_month - 60,
        updated_at: payment_month - 60,
        paid_at: None,
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");
    proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-payment-month",
            "ok=1",
            payment_month + 60,
        )
        .await
        .expect("apply recharge payment");
    for index in 0..25 {
        let index_i64 = i64::from(index);
        proxy
            .create_account_entitlement(&AccountEntitlementRecord {
                id: 0,
                user_id: user.user_id.clone(),
                scope_kind: ACCOUNT_ENTITLEMENT_SCOPE_MONTH.to_string(),
                month_start: shift_local_month_start_utc_ts(payment_month, 2 + index),
                business_calls_1h_delta: 0,
                daily_credits_delta: 0,
                monthly_credits_delta: 10 + index_i64,
                backend_note: format!("admin future month {index}"),
                frontend_note: format!("admin future frontend {index}"),
                source_kind: ACCOUNT_ENTITLEMENT_SOURCE_KIND_ADMIN.to_string(),
                source_id: format!("admin-future-{index}"),
                actor_user_id: Some("admin-actor".to_string()),
                actor_display_name: Some("Admin Actor".to_string()),
                created_at: payment_month + 120 + index_i64,
            })
            .await
            .expect("create future admin entitlement");
    }
    let audit = proxy
        .linuxdo_credit_recharge_admin_audit(&user.user_id)
        .await
        .expect("load recharge audit");
    assert_eq!(audit.effective_until_month_start, Some(next_month));
    let months: Vec<i64> = audit
        .entitlements
        .iter()
        .map(|entry| entry.month_start)
        .collect();
    assert_eq!(months.len(), 2);
    assert!(!months.contains(&previous_month));
    assert!(months.contains(&payment_month));
    assert!(months.contains(&next_month));
    let entitlement_rows = proxy
        .list_account_entitlements(
            &user.user_id,
            Some(ACCOUNT_ENTITLEMENT_SCOPE_MONTH),
            None,
            None,
            40,
        )
        .await
        .expect("list unified entitlements");
    assert_eq!(entitlement_rows.len(), 27);
    assert_eq!(
        entitlement_rows
            .iter()
            .filter(|entry| {
                entry.source_kind == ACCOUNT_ENTITLEMENT_SOURCE_KIND_RECHARGE
                    && entry.source_id == order.out_trade_no
            })
            .count(),
        2
    );

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn user_billing_month_summaries_split_recharge_and_admin_adjustments() {
    let db_path = temp_db_path("user-billing-month-summaries");
    let db_str = db_path.to_string_lossy().to_string();
    let (backend_time, manual_clock) = crate::BackendTime::manual_from_ts(1_751_010_400);
    let proxy = TavilyProxy::with_options_and_time(
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &db_str,
        TavilyProxyOptions::from_database_path(&db_str),
        backend_time,
    )
    .await
    .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "user-billing-month-summaries".to_string(),
            username: Some("billing_months".to_string()),
            name: Some("Billing Months".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");

    let quote_month_start = start_of_local_month_utc_ts(manual_clock.local_now());
    let next_month_start = shift_local_month_start_utc_ts(quote_month_start, 1);
    proxy
        .create_account_entitlement(&AccountEntitlementRecord {
            id: 0,
            user_id: user.user_id.clone(),
            scope_kind: ACCOUNT_ENTITLEMENT_SCOPE_MONTH.to_string(),
            month_start: quote_month_start,
            business_calls_1h_delta: 4,
            daily_credits_delta: 5,
            monthly_credits_delta: 6,
            backend_note: "billing month adjustment".to_string(),
            frontend_note: "billing month adjustment".to_string(),
            source_kind: ACCOUNT_ENTITLEMENT_SOURCE_KIND_ADMIN.to_string(),
            source_id: "billing-month-adjustment".to_string(),
            actor_user_id: Some("admin".to_string()),
            actor_display_name: Some("Admin".to_string()),
            created_at: manual_clock.now_ts(),
        })
        .await
        .expect("create admin monthly entitlement");

    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_billing_month_summary".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
        credits: 1000,
        months: 2,
        money_cents: 10_000,
        quote_month_start,
        final_money_cents: 10_000,
        final_hourly_delta: 20,
        final_daily_delta: 100,
        final_monthly_delta: 1000,
        month_end_clamp_applied: false,
        quote_snapshot_json: None,
        trade_no: None,
        payment_url: None,
        order_name: "Billing month summary recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(manual_clock.now_ts()),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(manual_clock.now_ts()),
        created_at: manual_clock.now_ts(),
        updated_at: manual_clock.now_ts(),
        paid_at: None,
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");
    proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-billing-month-summary",
            "ok=1",
            manual_clock.now_ts() + 60,
        )
        .await
        .expect("apply recharge payment");

    let months = proxy
        .list_user_billing_month_summaries(&user.user_id, quote_month_start, next_month_start)
        .await
        .expect("list user billing month summaries");
    assert_eq!(months.len(), 2);

    let current = months
        .iter()
        .find(|item| item.month_start == quote_month_start)
        .expect("current month summary");
    assert_eq!(current.recharge_credits, 1000);
    assert_eq!(current.recharge_delta.hourly_delta, 20);
    assert_eq!(current.recharge_delta.daily_delta, 100);
    assert_eq!(current.recharge_delta.monthly_delta, 1000);
    assert_eq!(current.adjustment_delta.hourly_delta, 4);
    assert_eq!(current.adjustment_delta.daily_delta, 5);
    assert_eq!(current.adjustment_delta.monthly_delta, 6);

    let next = months
        .iter()
        .find(|item| item.month_start == next_month_start)
        .expect("next month summary");
    assert_eq!(next.recharge_credits, 1000);
    assert_eq!(next.recharge_delta.hourly_delta, 20);
    assert_eq!(next.recharge_delta.daily_delta, 100);
    assert_eq!(next.recharge_delta.monthly_delta, 1000);
    assert_eq!(next.adjustment_delta.hourly_delta, 0);
    assert_eq!(next.adjustment_delta.daily_delta, 0);
    assert_eq!(next.adjustment_delta.monthly_delta, 0);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_recharge_clamp_only_applies_to_current_month_entitlement() {
    let db_path = temp_db_path("linuxdo-recharge-clamp-schedule-entitlement");
    let db_str = db_path.to_string_lossy().to_string();
    let (backend_time, manual_clock) = crate::BackendTime::manual_from_ts(1_751_269_200);
    let proxy = TavilyProxy::with_options_and_time(
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &db_str,
        TavilyProxyOptions::from_database_path(&db_str),
        backend_time,
    )
    .await
    .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-clamp-schedule".to_string(),
            username: Some("clamp_schedule".to_string()),
            name: Some("Clamp Schedule".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");

    let quote_month_start = start_of_local_month_utc_ts(manual_clock.local_now());
    let quote = linuxdo_credit_recharge_quote(
        1000,
        2,
        LinuxDoCreditRechargePriceConfig::normal(),
        quote_month_start,
        manual_clock.now_ts(),
    )
    .expect("quote");
    assert!(quote.month_end_clamp_applied);
    assert!(quote.current_month_final_monthly_delta < quote.full_month_monthly_delta);
    assert_eq!(quote.schedule.len(), 2);

    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_clamp_schedule".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
        credits: 1000,
        months: 2,
        money_cents: quote.full_order_money_cents,
        quote_month_start,
        final_money_cents: quote.final_order_money_cents,
        final_hourly_delta: quote.current_month_final_hourly_delta,
        final_daily_delta: quote.current_month_final_daily_delta,
        final_monthly_delta: quote.current_month_final_monthly_delta,
        month_end_clamp_applied: true,
        quote_snapshot_json: Some(
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "source": "server_quote",
                "request": {
                    "credits": 1000,
                    "months": 2,
                },
                "quote": quote,
            }))
            .expect("serialize recharge quote snapshot"),
        ),
        trade_no: None,
        payment_url: None,
        order_name: "Clamp schedule recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(manual_clock.now_ts()),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(manual_clock.now_ts()),
        created_at: manual_clock.now_ts(),
        updated_at: manual_clock.now_ts(),
        paid_at: None,
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");
    proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-clamp-schedule",
            "ok=1",
            manual_clock.now_ts() + 60,
        )
        .await
        .expect("apply recharge payment");

    let audit = proxy
        .linuxdo_credit_recharge_admin_audit(&user.user_id)
        .await
        .expect("load recharge audit");
    assert_eq!(audit.entitlements.len(), 2);
    let current = audit
        .entitlements
        .iter()
        .find(|entry| entry.month_start == quote.schedule[0].month_start)
        .expect("current month entitlement");
    assert_eq!(current.credits, order.credits);
    assert_eq!(current.monthly_delta, quote.schedule[0].monthly_delta);
    let next = audit
        .entitlements
        .iter()
        .find(|entry| entry.month_start == quote.schedule[1].month_start)
        .expect("next month entitlement");
    assert_eq!(next.credits, order.credits);
    assert_eq!(next.monthly_delta, quote.schedule[1].monthly_delta);
    assert_eq!(next.monthly_delta, quote.full_month_monthly_delta);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_recharge_expired_orders_can_settle_within_cancel_window() {
    let db_path = temp_db_path("linuxdo-recharge-expired-in-window-settle");
    let db_str = db_path.to_string_lossy().to_string();
    let (backend_time, manual_clock) = crate::BackendTime::manual_from_ts(1_751_269_200);
    let proxy = TavilyProxy::with_options_and_time(
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &db_str,
        TavilyProxyOptions::from_database_path(&db_str),
        backend_time,
    )
    .await
    .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-expired-in-window".to_string(),
            username: Some("expired_in_window".to_string()),
            name: Some("Expired In Window".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");

    let quote_month_start = start_of_local_month_utc_ts(manual_clock.local_now());
    let quote = linuxdo_credit_recharge_quote(
        1000,
        1,
        LinuxDoCreditRechargePriceConfig::normal(),
        quote_month_start,
        manual_clock.now_ts(),
    )
    .expect("quote");
    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_expired_in_window".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
        credits: 1000,
        months: 1,
        money_cents: quote.full_order_money_cents,
        quote_month_start,
        final_money_cents: quote.final_order_money_cents,
        final_hourly_delta: quote.current_month_final_hourly_delta,
        final_daily_delta: quote.current_month_final_daily_delta,
        final_monthly_delta: quote.current_month_final_monthly_delta,
        month_end_clamp_applied: quote.month_end_clamp_applied,
        quote_snapshot_json: Some(
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "source": "server_quote",
                "request": {
                    "credits": 1000,
                    "months": 1,
                },
                "quote": quote,
            }))
            .expect("serialize recharge quote snapshot"),
        ),
        trade_no: None,
        payment_url: Some("https://example.test/pay/in-window".to_string()),
        order_name: "Expired in-window recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(manual_clock.now_ts()),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(manual_clock.now_ts()),
        created_at: manual_clock.now_ts(),
        updated_at: manual_clock.now_ts(),
        paid_at: None,
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");

    manual_clock.advance_wall(std::time::Duration::from_secs(
        (LINUXDO_CREDIT_RECHARGE_PAY_EXPIRE_SECS + 5) as u64,
    ));
    let expired_rows = proxy
        .expire_due_linuxdo_credit_recharge_orders(manual_clock.now_ts(), 10)
        .await
        .expect("expire due recharge orders");
    assert_eq!(expired_rows, 1);
    let expired = proxy
        .get_linuxdo_credit_recharge_order(&order.out_trade_no)
        .await
        .expect("load expired order")
        .expect("expired order exists");
    assert_eq!(expired.status, LINUXDO_CREDIT_RECHARGE_STATUS_EXPIRED);
    assert!(expired.payment_url.is_none());

    let settled = proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-expired-in-window",
            "ok=1",
            manual_clock.now_ts(),
        )
        .await
        .expect("settle expired recharge order");
    assert_eq!(settled.status, LINUXDO_CREDIT_RECHARGE_STATUS_PAID);

    let replayed = proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-expired-in-window",
            "ok=2",
            manual_clock.now_ts() + 60,
        )
        .await
        .expect("replay settled recharge notify");
    assert_eq!(replayed.status, LINUXDO_CREDIT_RECHARGE_STATUS_PAID);

    let audit = proxy
        .linuxdo_credit_recharge_admin_audit(&user.user_id)
        .await
        .expect("load recharge audit");
    assert_eq!(audit.entitlements.len(), 1);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_recharge_cross_month_success_enters_system_refunding() {
    let db_path = temp_db_path("linuxdo-recharge-expired-duplicate-notify");
    let db_str = db_path.to_string_lossy().to_string();
    let (backend_time, manual_clock) = crate::BackendTime::manual_from_ts(1_751_269_200);
    let proxy = TavilyProxy::with_options_and_time(
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &db_str,
        TavilyProxyOptions::from_database_path(&db_str),
        backend_time,
    )
    .await
    .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-expired-duplicate".to_string(),
            username: Some("expired_duplicate".to_string()),
            name: Some("Expired Duplicate".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");

    let quote_month_start = start_of_local_month_utc_ts(manual_clock.local_now());
    let quote = linuxdo_credit_recharge_quote(
        1000,
        1,
        LinuxDoCreditRechargePriceConfig::normal(),
        quote_month_start,
        manual_clock.now_ts(),
    )
    .expect("quote");
    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_expired_duplicate".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
        credits: 1000,
        months: 1,
        money_cents: quote.full_order_money_cents,
        quote_month_start,
        final_money_cents: quote.final_order_money_cents,
        final_hourly_delta: quote.current_month_final_hourly_delta,
        final_daily_delta: quote.current_month_final_daily_delta,
        final_monthly_delta: quote.current_month_final_monthly_delta,
        month_end_clamp_applied: quote.month_end_clamp_applied,
        quote_snapshot_json: Some(
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "source": "server_quote",
                "request": {
                    "credits": 1000,
                    "months": 1,
                },
                "quote": quote,
            }))
            .expect("serialize recharge quote snapshot"),
        ),
        trade_no: None,
        payment_url: None,
        order_name: "Expired duplicate recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(manual_clock.now_ts()),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(manual_clock.now_ts()),
        created_at: manual_clock.now_ts(),
        updated_at: manual_clock.now_ts(),
        paid_at: None,
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");

    let next_month = shift_local_month_start_utc_ts(quote_month_start, 1);
    let first_paid_at = next_month + 60;
    let refunding = proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-expired-duplicate",
            "ok=1",
            first_paid_at,
        )
        .await
        .expect("system refund recharge order");
    assert_eq!(refunding.status, LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDING);
    assert_eq!(
        refunding.refund_actor.as_deref(),
        Some(LINUXDO_CREDIT_RECHARGE_SYSTEM_REFUND_ACTOR)
    );

    let retried = proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-expired-duplicate",
            "ok=2",
            first_paid_at + 120,
        )
        .await
        .expect("replay recharge notify");
    assert_eq!(retried.status, LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDING);

    let audit = proxy
        .linuxdo_credit_recharge_admin_audit(&user.user_id)
        .await
        .expect("load recharge audit");
    assert!(audit.entitlements.is_empty());

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_recharge_cancelled_orders_enter_system_refunding() {
    let db_path = temp_db_path("linuxdo-recharge-cancelled-late-payment");
    let db_str = db_path.to_string_lossy().to_string();
    let (backend_time, manual_clock) = crate::BackendTime::manual_from_ts(1_751_269_200);
    let proxy = TavilyProxy::with_options_and_time(
        Vec::<String>::new(),
        DEFAULT_UPSTREAM,
        &db_str,
        TavilyProxyOptions::from_database_path(&db_str),
        backend_time,
    )
    .await
    .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-cancelled-late".to_string(),
            username: Some("cancelled_late".to_string()),
            name: Some("Cancelled Late".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");

    let quote_month_start = start_of_local_month_utc_ts(manual_clock.local_now());
    let quote = linuxdo_credit_recharge_quote(
        1000,
        1,
        LinuxDoCreditRechargePriceConfig::normal(),
        quote_month_start,
        manual_clock.now_ts(),
    )
    .expect("quote");
    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_cancelled_late".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
        credits: 1000,
        months: 1,
        money_cents: quote.full_order_money_cents,
        quote_month_start,
        final_money_cents: quote.final_order_money_cents,
        final_hourly_delta: quote.current_month_final_hourly_delta,
        final_daily_delta: quote.current_month_final_daily_delta,
        final_monthly_delta: quote.current_month_final_monthly_delta,
        month_end_clamp_applied: quote.month_end_clamp_applied,
        quote_snapshot_json: None,
        trade_no: None,
        payment_url: Some("https://example.test/pay/cancelled".to_string()),
        order_name: "Cancelled late recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(manual_clock.now_ts()),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(manual_clock.now_ts()),
        created_at: manual_clock.now_ts(),
        updated_at: manual_clock.now_ts(),
        paid_at: None,
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");

    manual_clock.advance_wall(std::time::Duration::from_secs(
        (LINUXDO_CREDIT_RECHARGE_CANCEL_AFTER_SECS + 5) as u64,
    ));
    let cancelled_rows = proxy
        .cancel_due_linuxdo_credit_recharge_orders(manual_clock.now_ts(), 10)
        .await
        .expect("cancel due recharge orders");
    assert_eq!(cancelled_rows, 1);
    let cancelled = proxy
        .get_linuxdo_credit_recharge_order(&order.out_trade_no)
        .await
        .expect("load cancelled order")
        .expect("cancelled order exists");
    assert_eq!(cancelled.status, LINUXDO_CREDIT_RECHARGE_STATUS_CANCELLED);
    assert!(cancelled.payment_url.is_none());
    assert_eq!(cancelled.cancelled_at, Some(manual_clock.now_ts()));

    let refunding = proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-cancelled-late",
            "ok=1",
            manual_clock.now_ts(),
        )
        .await
        .expect("late cancelled recharge payment");
    assert_eq!(refunding.status, LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDING);
    assert_eq!(
        refunding.refund_actor.as_deref(),
        Some(LINUXDO_CREDIT_RECHARGE_SYSTEM_REFUND_ACTOR)
    );

    let audit = proxy
        .linuxdo_credit_recharge_admin_audit(&user.user_id)
        .await
        .expect("load recharge audit");
    assert!(audit.entitlements.is_empty());

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_admin_recharge_user_groups_are_paginated() {
    let db_path = temp_db_path("linuxdo-recharge-admin-group-pagination");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    let now = Utc::now().timestamp();
    let mut user_ids = Vec::new();
    for index in 0..3 {
        let user = proxy
            .upsert_oauth_account(&OAuthAccountProfile {
                provider: "linuxdo".to_string(),
                provider_user_id: format!("linuxdo-recharge-admin-group-{index}"),
                username: Some(format!("group_user_{index}")),
                name: Some(format!("Group User {index}")),
                avatar_template: None,
                active: true,
                trust_level: Some(2),
                raw_payload_json: None,
            })
            .await
            .expect("upsert oauth user");
        user_ids.push(user.user_id.clone());
        proxy
            .create_linuxdo_credit_recharge_order(&LinuxDoCreditRechargeOrder {
                out_trade_no: format!("ldc_group_page_{index}"),
                user_id: user.user_id,
                status: LINUXDO_CREDIT_RECHARGE_STATUS_PAID.to_string(),
                credits: 1000,
                months: 1,
                money_cents: 5_000,
                quote_month_start: now,
                final_money_cents: 5_000,
                final_hourly_delta: 20,
                final_daily_delta: 100,
                final_monthly_delta: 1000,
                month_end_clamp_applied: false,
                quote_snapshot_json: None,
                trade_no: Some(format!("trade-group-page-{index}")),
                payment_url: None,
                order_name: "Grouped pagination recharge".to_string(),
                notify_payload: None,
                pay_expires_at: linuxdo_credit_recharge_pay_expires_at(now - index),
                cancel_after_at: linuxdo_credit_recharge_cancel_after_at(now - index),
                created_at: now - index,
                updated_at: now - index,
                paid_at: Some(now - index),
                cancelled_at: None,
                refunded_at: None,
                refund_actor: None,
                refund_payload: None,
                refund_retry_after_at: None,
                refund_attempts: 0,
                last_notify_at: None,
                last_error: None,
            })
            .await
            .expect("create recharge order");
    }

    let query = LinuxDoCreditRechargeAdminListQuery {
        user_query: None,
        status: None,
        start_at: None,
        end_at: None,
        sort: "createdAt".to_string(),
        order: "desc".to_string(),
        page: 2,
        per_page: 1,
    };
    let total_groups = proxy
        .count_admin_linuxdo_credit_recharge_user_groups(&query)
        .await
        .expect("count grouped recharge users");
    assert_eq!(total_groups, 3);
    let groups = proxy
        .list_admin_linuxdo_credit_recharge_user_groups(&query)
        .await
        .expect("list grouped recharge users");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].user_id, user_ids[1]);
    assert_eq!(groups[0].order_count, 1);

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_refund_reservation_blocks_duplicate_refunds() {
    let db_path = temp_db_path("linuxdo-recharge-refund-reservation");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-refund-reservation".to_string(),
            username: Some("refund_reservation".to_string()),
            name: Some("Refund Reservation".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");
    let now = Utc::now().timestamp();
    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_refund_reservation".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PAID.to_string(),
        credits: 1000,
        months: 1,
        money_cents: 5_000,
        quote_month_start: now,
        final_money_cents: 5_000,
        final_hourly_delta: 20,
        final_daily_delta: 100,
        final_monthly_delta: 1000,
        month_end_clamp_applied: false,
        quote_snapshot_json: None,
        trade_no: Some("trade-refund-reservation".to_string()),
        payment_url: None,
        order_name: "Refund reservation recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(now - 60),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(now - 60),
        created_at: now - 60,
        updated_at: now - 60,
        paid_at: Some(now - 30),
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");

    let reserved = proxy
        .reserve_linuxdo_credit_recharge_order_refund(&order.out_trade_no, now)
        .await
        .expect("reserve refund");
    assert_eq!(reserved.status, LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDING);
    let duplicate = proxy
        .reserve_linuxdo_credit_recharge_order_refund(&order.out_trade_no, now + 1)
        .await
        .expect_err("duplicate refund reservation rejected");
    assert!(
        duplicate.to_string().contains("refunding"),
        "unexpected duplicate error: {duplicate}"
    );

    proxy
        .release_linuxdo_credit_recharge_order_refund_reservation(
            &order.out_trade_no,
            "refund endpoint unavailable",
            now + 2,
        )
        .await
        .expect("release reservation");
    let released = proxy
        .get_linuxdo_credit_recharge_order(&order.out_trade_no)
        .await
        .expect("read released order")
        .expect("order exists");
    assert_eq!(released.status, LINUXDO_CREDIT_RECHARGE_STATUS_PAID);
    assert_eq!(
        released.last_error.as_deref(),
        Some("refund endpoint unavailable")
    );

    proxy
        .reserve_linuxdo_credit_recharge_order_refund(&order.out_trade_no, now + 3)
        .await
        .expect("reserve refund again");
    let marked = proxy
        .mark_linuxdo_credit_recharge_order_refund_external_succeeded(
            &order.out_trade_no,
            "admin",
            "{\"phase\":\"externalSucceeded\",\"response\":{\"code\":1}}",
            now + 4,
        )
        .await
        .expect("mark external refund success");
    assert_eq!(marked.status, LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDING);
    assert_eq!(marked.refund_actor.as_deref(), Some("admin"));
    assert_eq!(
        marked.last_error.as_deref(),
        Some("external refund succeeded; local finalize pending")
    );
    let refunded = proxy
        .refund_linuxdo_credit_recharge_order(
            &order.out_trade_no,
            LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDED,
            "admin",
            "{\"code\":1}",
            now + 5,
            false,
        )
        .await
        .expect("complete refund");
    assert_eq!(refunded.status, LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDED);

    let after_refund = proxy
        .reserve_linuxdo_credit_recharge_order_refund(&order.out_trade_no, now + 6)
        .await
        .expect_err("refunded order cannot be reserved again");
    assert!(
        after_refund.to_string().contains("refunded"),
        "unexpected refunded error: {after_refund}"
    );

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_payment_callback_does_not_resurrect_refunded_order() {
    let db_path = temp_db_path("linuxdo-recharge-refund-no-resurrect");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-refund-no-resurrect".to_string(),
            username: Some("refund_no_resurrect".to_string()),
            name: Some("Refund No Resurrect".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");
    let now = Utc::now().timestamp();
    let quote_month_start = start_of_local_month_utc_ts(Local::now());
    let order = LinuxDoCreditRechargeOrder {
        out_trade_no: "ldc_refund_no_resurrect".to_string(),
        user_id: user.user_id.clone(),
        status: LINUXDO_CREDIT_RECHARGE_STATUS_PENDING.to_string(),
        credits: 1000,
        months: 1,
        money_cents: 5_000,
        quote_month_start,
        final_money_cents: 5_000,
        final_hourly_delta: 20,
        final_daily_delta: 100,
        final_monthly_delta: 1000,
        month_end_clamp_applied: false,
        quote_snapshot_json: None,
        trade_no: None,
        payment_url: None,
        order_name: "Refund no resurrect recharge".to_string(),
        notify_payload: None,
        pay_expires_at: linuxdo_credit_recharge_pay_expires_at(now - 60),
        cancel_after_at: linuxdo_credit_recharge_cancel_after_at(now - 60),
        created_at: now - 60,
        updated_at: now - 60,
        paid_at: None,
        cancelled_at: None,
        refunded_at: None,
        refund_actor: None,
        refund_payload: None,
        refund_retry_after_at: None,
        refund_attempts: 0,
        last_notify_at: None,
        last_error: None,
    };
    proxy
        .create_linuxdo_credit_recharge_order(&order)
        .await
        .expect("create recharge order");
    proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-refund-no-resurrect",
            "paid=1",
            now - 30,
        )
        .await
        .expect("apply payment");
    proxy
        .reserve_linuxdo_credit_recharge_order_refund(&order.out_trade_no, now)
        .await
        .expect("reserve refund");
    proxy
        .refund_linuxdo_credit_recharge_order(
            &order.out_trade_no,
            LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDED,
            "admin",
            "{\"code\":1}",
            now + 1,
            true,
        )
        .await
        .expect("complete refund");

    let after_refund_audit = proxy
        .linuxdo_credit_recharge_admin_audit(&user.user_id)
        .await
        .expect("audit after refund");
    assert!(after_refund_audit.entitlements.is_empty());

    let replayed = proxy
        .apply_linuxdo_credit_recharge_payment(
            &order.out_trade_no,
            "trade-refund-no-resurrect",
            "paid=1&replay=1",
            now + 2,
        )
        .await
        .expect("replayed callback");
    assert_eq!(replayed.status, LINUXDO_CREDIT_RECHARGE_STATUS_REFUNDED);
    assert_eq!(replayed.notify_payload.as_deref(), Some("paid=1&replay=1"));
    let replayed_audit = proxy
        .linuxdo_credit_recharge_admin_audit(&user.user_id)
        .await
        .expect("audit after replay");
    assert!(replayed_audit.entitlements.is_empty());

    let _ = std::fs::remove_file(db_path);
}

#[tokio::test]
async fn linuxdo_credit_recharge_backfill_uses_historical_order_month() {
    let db_path = temp_db_path("linuxdo-recharge-backfill-historical-month");
    let db_str = db_path.to_string_lossy().to_string();
    let proxy = TavilyProxy::with_endpoint(Vec::<String>::new(), DEFAULT_UPSTREAM, &db_str)
        .await
        .expect("proxy created");
    let user = proxy
        .upsert_oauth_account(&OAuthAccountProfile {
            provider: "linuxdo".to_string(),
            provider_user_id: "linuxdo-recharge-backfill-legacy".to_string(),
            username: Some("legacy_backfill".to_string()),
            name: Some("Legacy Backfill".to_string()),
            avatar_template: None,
            active: true,
            trust_level: Some(2),
            raw_payload_json: None,
        })
        .await
        .expect("upsert oauth user");
    let created_at = 1_735_718_400;
    let paid_at = created_at + 3_600;
    let expected_quote_month_start = start_of_local_month_utc_ts(
        Utc.timestamp_opt(paid_at, 0)
            .single()
            .expect("paid_at timestamp")
            .with_timezone(&Local),
    );

    sqlx::query(
        r#"
        INSERT INTO linuxdo_credit_recharge_orders (
            out_trade_no, user_id, status, credits, months, money_cents,
            trade_no, payment_url, order_name, notify_payload, created_at, updated_at,
            paid_at, refunded_at, refund_actor, refund_payload, last_notify_at, last_error
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)
        "#,
    )
    .bind("ldc_legacy_backfill")
    .bind(&user.user_id)
    .bind(LINUXDO_CREDIT_RECHARGE_STATUS_PAID)
    .bind(1000_i64)
    .bind(1_i64)
    .bind(5_000_i64)
    .bind("trade-legacy-backfill")
    .bind(Option::<String>::None)
    .bind("Legacy recharge")
    .bind(Option::<String>::None)
    .bind(created_at)
    .bind(created_at)
    .bind(paid_at)
    .bind(Option::<i64>::None)
    .bind(Option::<String>::None)
    .bind(Option::<String>::None)
    .bind(Option::<i64>::None)
    .bind(Option::<String>::None)
    .execute(proxy.key_store.pg().expect("pg pool"))
    .await
    .expect("insert legacy recharge order");

    proxy
        .key_store
        .ensure_linuxdo_credit_recharge_schema()
        .await
        .expect("backfill recharge schema");
    let order = proxy
        .get_linuxdo_credit_recharge_order("ldc_legacy_backfill")
        .await
        .expect("load backfilled order")
        .expect("order exists");
    assert_eq!(order.quote_month_start, expected_quote_month_start);
    assert_eq!(order.final_money_cents, 5_000);
    assert!(!order.month_end_clamp_applied);

    let _ = std::fs::remove_file(db_path);
}
