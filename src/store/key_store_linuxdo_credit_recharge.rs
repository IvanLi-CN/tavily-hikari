#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinuxDoCreditRechargeQuoteSnapshot {
    quote: LinuxDoCreditRechargeQuote,
}

fn parse_linuxdo_credit_recharge_quote_snapshot(raw: &str) -> Option<LinuxDoCreditRechargeQuote> {
    serde_json::from_str::<LinuxDoCreditRechargeQuoteSnapshot>(raw)
        .map(|snapshot| snapshot.quote)
        .or_else(|_| serde_json::from_str::<LinuxDoCreditRechargeQuote>(raw))
        .ok()
}

fn legacy_recharge_quote_month_start(
    created_at: i64,
    paid_at: Option<i64>,
    fallback_now: chrono::DateTime<Utc>,
) -> i64 {
    let anchor_ts = paid_at.unwrap_or(created_at);
    let local_time = Utc
        .timestamp_opt(anchor_ts, 0)
        .single()
        .unwrap_or(fallback_now)
        .with_timezone(&Local);
    start_of_local_month_utc_ts(local_time)
}

fn recharge_order_cancel_after_at(order: &LinuxDoCreditRechargeOrder) -> i64 {
    if order.cancel_after_at > 0 {
        order.cancel_after_at
    } else {
        linuxdo_credit_recharge_cancel_after_at(order.created_at)
    }
}

impl KeyStore {
    pub(crate) async fn ensure_linuxdo_credit_recharge_schema(&self) -> Result<(), ProxyError> {
        self.ensure_linuxdo_credit_recharge_schema_pg().await
    }

    async fn backfill_linuxdo_credit_recharge_orders_v1(&self) -> Result<(), ProxyError> {
        self.backfill_linuxdo_credit_recharge_orders_v1_pg().await
    }

    async fn backfill_linuxdo_credit_recharge_orders_v2(&self) -> Result<(), ProxyError> {
        self.backfill_linuxdo_credit_recharge_orders_v2_pg().await
    }

    async fn backfill_linuxdo_credit_recharge_entitlements_v1(&self) -> Result<(), ProxyError> {
        self.backfill_linuxdo_credit_recharge_entitlements_v1_pg()
            .await
    }

    pub(crate) async fn create_linuxdo_credit_recharge_order(
        &self,
        order: &LinuxDoCreditRechargeOrder,
    ) -> Result<(), ProxyError> {
        self.create_linuxdo_credit_recharge_order_pg(order).await
    }

    pub(crate) async fn update_linuxdo_credit_recharge_order_payment_url(
        &self,
        out_trade_no: &str,
        payment_url: &str,
        updated_at: i64,
    ) -> Result<(), ProxyError> {
        self.update_linuxdo_credit_recharge_order_payment_url_pg(
            out_trade_no,
            payment_url,
            updated_at,
        )
        .await
    }

    pub(crate) async fn mark_linuxdo_credit_recharge_order_failed(
        &self,
        out_trade_no: &str,
        message: &str,
        updated_at: i64,
    ) -> Result<(), ProxyError> {
        self.mark_linuxdo_credit_recharge_order_failed_pg(out_trade_no, message, updated_at)
            .await
    }

    pub(crate) async fn fetch_linuxdo_credit_recharge_order(
        &self,
        out_trade_no: &str,
    ) -> Result<Option<LinuxDoCreditRechargeOrder>, ProxyError> {
        self.fetch_linuxdo_credit_recharge_order_pg(out_trade_no)
            .await
    }

    pub(crate) async fn list_linuxdo_credit_recharge_orders_for_user(
        &self,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<LinuxDoCreditRechargeOrder>, ProxyError> {
        self.list_linuxdo_credit_recharge_orders_for_user_pg(user_id, limit)
            .await
    }

    pub(crate) async fn has_linuxdo_credit_recharge_orders(&self) -> Result<bool, ProxyError> {
        self.has_linuxdo_credit_recharge_orders_pg().await
    }

    pub(crate) async fn count_admin_linuxdo_credit_recharge_orders(
        &self,
        query: &LinuxDoCreditRechargeAdminListQuery,
    ) -> Result<i64, ProxyError> {
        self.count_admin_linuxdo_credit_recharge_orders_pg(query)
            .await
    }

    pub(crate) async fn count_admin_linuxdo_credit_recharge_user_groups(
        &self,
        query: &LinuxDoCreditRechargeAdminListQuery,
    ) -> Result<i64, ProxyError> {
        self.count_admin_linuxdo_credit_recharge_user_groups_pg(query)
            .await
    }

    pub(crate) async fn list_admin_linuxdo_credit_recharge_orders(
        &self,
        query: &LinuxDoCreditRechargeAdminListQuery,
    ) -> Result<Vec<LinuxDoCreditRechargeAdminOrder>, ProxyError> {
        self.list_admin_linuxdo_credit_recharge_orders_pg(query)
            .await
    }

    pub(crate) async fn list_admin_linuxdo_credit_recharge_user_groups(
        &self,
        query: &LinuxDoCreditRechargeAdminListQuery,
    ) -> Result<Vec<LinuxDoCreditRechargeAdminUserGroup>, ProxyError> {
        self.list_admin_linuxdo_credit_recharge_user_groups_pg(query)
            .await
    }

    pub(crate) async fn expire_due_linuxdo_credit_recharge_orders(
        &self,
        expired_at: i64,
        limit: i64,
    ) -> Result<i64, ProxyError> {
        self.expire_due_linuxdo_credit_recharge_orders_pg(expired_at, limit)
            .await
    }

    pub(crate) async fn cancel_due_linuxdo_credit_recharge_orders(
        &self,
        cancelled_at: i64,
        limit: i64,
    ) -> Result<i64, ProxyError> {
        self.cancel_due_linuxdo_credit_recharge_orders_pg(cancelled_at, limit)
            .await
    }

    pub(crate) async fn linuxdo_credit_recharge_lifecycle_due(
        &self,
        now: i64,
    ) -> Result<bool, ProxyError> {
        self.linuxdo_credit_recharge_lifecycle_due_pg(now).await
    }

    pub(crate) async fn list_linuxdo_credit_recharge_system_refund_candidates(
        &self,
        now: i64,
        limit: i64,
    ) -> Result<Vec<LinuxDoCreditRechargeOrder>, ProxyError> {
        self.list_linuxdo_credit_recharge_system_refund_candidates_pg(now, limit)
            .await
    }

    pub(crate) async fn mark_linuxdo_credit_recharge_order_system_refund_failure(
        &self,
        out_trade_no: &str,
        attempts: i64,
        retry_after_at: i64,
        message: &str,
        updated_at: i64,
    ) -> Result<LinuxDoCreditRechargeOrder, ProxyError> {
        self.mark_linuxdo_credit_recharge_order_system_refund_failure_pg(
            out_trade_no,
            attempts,
            retry_after_at,
            message,
            updated_at,
        )
        .await
    }

    pub(crate) async fn apply_linuxdo_credit_recharge_payment(
        &self,
        out_trade_no: &str,
        trade_no: &str,
        notify_payload: &str,
        paid_at: i64,
    ) -> Result<LinuxDoCreditRechargeOrder, ProxyError> {
        self.apply_linuxdo_credit_recharge_payment_pg(
            out_trade_no,
            trade_no,
            notify_payload,
            paid_at,
        )
        .await
    }

    pub(crate) async fn refund_linuxdo_credit_recharge_order(
        &self,
        out_trade_no: &str,
        next_status: &str,
        refund_actor: &str,
        refund_payload: &str,
        refunded_at: i64,
        revoke_entitlements: bool,
    ) -> Result<LinuxDoCreditRechargeOrder, ProxyError> {
        self.refund_linuxdo_credit_recharge_order_pg(
            out_trade_no,
            next_status,
            refund_actor,
            refund_payload,
            refunded_at,
            revoke_entitlements,
        )
        .await
    }

    pub(crate) async fn mark_linuxdo_credit_recharge_order_refund_external_succeeded(
        &self,
        out_trade_no: &str,
        refund_actor: &str,
        refund_payload: &str,
        updated_at: i64,
    ) -> Result<LinuxDoCreditRechargeOrder, ProxyError> {
        self.mark_linuxdo_credit_recharge_order_refund_external_succeeded_pg(
            out_trade_no,
            refund_actor,
            refund_payload,
            updated_at,
        )
        .await
    }

    pub(crate) async fn reserve_linuxdo_credit_recharge_order_refund(
        &self,
        out_trade_no: &str,
        reserved_at: i64,
    ) -> Result<LinuxDoCreditRechargeOrder, ProxyError> {
        self.reserve_linuxdo_credit_recharge_order_refund_pg(out_trade_no, reserved_at)
            .await
    }

    pub(crate) async fn release_linuxdo_credit_recharge_order_refund_reservation(
        &self,
        out_trade_no: &str,
        message: &str,
        updated_at: i64,
    ) -> Result<(), ProxyError> {
        self.release_linuxdo_credit_recharge_order_refund_reservation_pg(
            out_trade_no,
            message,
            updated_at,
        )
        .await
    }

    pub(crate) async fn sum_linuxdo_credit_recharge_entitlements_for_month(
        &self,
        user_id: &str,
        month_start: i64,
    ) -> Result<LinuxDoCreditRechargeQuotaDelta, ProxyError> {
        self.sum_linuxdo_credit_recharge_entitlements_for_month_pg(user_id, month_start)
            .await
    }

    pub(crate) async fn sum_linuxdo_credit_recharge_entitlements_for_users(
        &self,
        user_ids: &[String],
        month_start: i64,
    ) -> Result<HashMap<String, LinuxDoCreditRechargeQuotaDelta>, ProxyError> {
        self.sum_linuxdo_credit_recharge_entitlements_for_users_pg(user_ids, month_start)
            .await
    }

    pub(crate) async fn account_entitlement_summary_for_user(
        &self,
        user_id: &str,
        current_month_start: i64,
    ) -> Result<AccountEntitlementSummary, ProxyError> {
        self.account_entitlement_summary_for_user_pg(user_id, current_month_start)
            .await
    }

    pub(crate) async fn linuxdo_credit_recharge_summary_for_user(
        &self,
        user_id: &str,
        current_month_start: i64,
    ) -> Result<LinuxDoCreditRechargeSummary, ProxyError> {
        self.linuxdo_credit_recharge_summary_for_user_pg(user_id, current_month_start)
            .await
    }

    pub(crate) async fn list_account_entitlements_for_user(
        &self,
        user_id: &str,
        scope_kind: Option<&str>,
        start_month: Option<i64>,
        end_month_before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AccountEntitlementRecord>, ProxyError> {
        self.list_account_entitlements_for_user_pg(
            user_id,
            scope_kind,
            start_month,
            end_month_before,
            limit,
        )
        .await
    }

    pub(crate) async fn list_linuxdo_credit_recharge_entitlements_for_user(
        &self,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<LinuxDoCreditRechargeEntitlement>, ProxyError> {
        self.list_linuxdo_credit_recharge_entitlements_for_user_pg(user_id, limit)
            .await
    }

    pub(crate) async fn list_user_billing_month_summaries_for_user(
        &self,
        user_id: &str,
        start_month: i64,
        end_month: i64,
    ) -> Result<Vec<UserBillingMonthSummary>, ProxyError> {
        self.list_user_billing_month_summaries_for_user_pg(user_id, start_month, end_month)
            .await
    }

    pub(crate) async fn linuxdo_credit_recharge_admin_audit(
        &self,
        user_id: &str,
        current_month_start: i64,
    ) -> Result<LinuxDoCreditRechargeAdminAudit, ProxyError> {
        let summary = self
            .linuxdo_credit_recharge_summary_for_user(user_id, current_month_start)
            .await?;
        Ok(LinuxDoCreditRechargeAdminAudit {
            current_month_entitlement_credits: summary.current_month_entitlement_credits,
            current_month_entitlement_hourly_delta: summary.current_month_entitlement_hourly_delta,
            current_month_entitlement_daily_delta: summary.current_month_entitlement_daily_delta,
            current_month_entitlement_monthly_delta: summary
                .current_month_entitlement_monthly_delta,
            effective_until_month_start: summary.effective_until_month_start,
            orders: self
                .list_linuxdo_credit_recharge_orders_for_user(user_id, 10)
                .await?,
            entitlements: self
                .list_linuxdo_credit_recharge_entitlements_for_user(user_id, 24)
                .await?,
        })
    }

    pub(crate) async fn create_account_entitlement(
        &self,
        record: &AccountEntitlementRecord,
    ) -> Result<AccountEntitlementRecord, ProxyError> {
        self.create_account_entitlement_pg(record).await
    }

    pub(crate) async fn sum_account_entitlement_deltas_for_month(
        &self,
        user_id: &str,
        month_start: i64,
    ) -> Result<LinuxDoCreditRechargeQuotaDelta, ProxyError> {
        self.sum_account_entitlement_deltas_for_month_pg(user_id, month_start)
            .await
    }

    pub(crate) async fn sum_account_entitlement_deltas_for_users(
        &self,
        user_ids: &[String],
        current_month_start: i64,
    ) -> Result<
        HashMap<
            String,
            (
                LinuxDoCreditRechargeQuotaDelta,
                LinuxDoCreditRechargeQuotaDelta,
                LinuxDoCreditRechargeQuotaDelta,
            ),
        >,
        ProxyError,
    > {
        self.sum_account_entitlement_deltas_for_users_pg(user_ids, current_month_start)
            .await
    }

    pub(crate) async fn sum_account_entitlement_deltas_for_scope(
        &self,
        user_id: &str,
        scope_kind: &str,
    ) -> Result<LinuxDoCreditRechargeQuotaDelta, ProxyError> {
        self.sum_account_entitlement_deltas_for_scope_pg(user_id, scope_kind)
            .await
    }
}
