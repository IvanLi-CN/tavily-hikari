impl TavilyProxy {
    pub(crate) async fn record_control_materialized_rebalance_audit_pressure_event(
        &self,
        created_at: i64,
        result_status: &str,
    ) -> Result<(), ProxyError> {
        let result = self
            .record_server_pressure_event_from_deferred_audit(created_at, result_status)
            .await;
        if result.is_err() {
            self.mark_server_pressure_rebuild_needed().await;
        }
        result
    }

    pub(crate) async fn mark_server_pressure_rebuild_needed(&self) {
        let now = self.backend_time.now_ts();
        let mut writer = self.observability_deferred_writer.lock().await;
        writer.pressure_stale = true;
        writer.pressure_stale_since.get_or_insert(now);
        writer.pressure_rebuild_requested = true;
    }

    #[doc(hidden)]
    pub async fn spawn_server_pressure_buckets_rebuild_if_stale_on_startup(&self) -> bool {
        let Some(store) = self.key_store.get().cloned() else {
            return false;
        };
        let now = self.backend_time.now_ts();
        match store.server_pressure_buckets_need_rebuild(now).await {
            Ok(true) => {}
            Ok(false) => return false,
            Err(err) => {
                tracing::warn!(
                    component = "analysis_pressure",
                    event = "server_pressure_buckets_startup_check_failed",
                    err = %err,
                    "could not determine whether pressure buckets need a startup rebuild"
                );
                return false;
            }
        }
        {
            let mut writer = self.observability_deferred_writer.lock().await;
            writer.pressure_stale = true;
            writer.pressure_stale_since = Some(now);
            writer.pressure_rebuild_requested = true;
            writer.last_pressure_rebuild_started_at = None;
        }
        self.spawn_server_pressure_buckets_rebuild_once()
    }

    pub async fn count_runnable_quota_sync_jobs(&self) -> Result<i64, ProxyError> {
        self.store()?.count_runnable_quota_sync_jobs().await
    }
}
