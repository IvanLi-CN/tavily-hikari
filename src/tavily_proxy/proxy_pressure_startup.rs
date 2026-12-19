impl TavilyProxy {
    pub(crate) async fn record_server_pressure_event_without_schedule(
        &self,
        request_log_id: Option<i64>,
        created_at: i64,
        result_status: &str,
    ) -> Result<(), ProxyError> {
        self.record_server_pressure_event_inner(request_log_id, created_at, result_status)
            .await
    }

    pub(crate) async fn record_rebalance_audit_pressure_event(
        &self,
        request_log_id: i64,
        created_at: i64,
        result_status: &str,
    ) -> Result<(), ProxyError> {
        let source_event = self
            .store()?
            .fetch_server_pressure_event_for_request_log(request_log_id)
            .await?;
        if let Some(event) = source_event {
            self.record_server_pressure_event_without_schedule(
                Some(request_log_id),
                event.created_at,
                &event.result_status,
            )
            .await
        } else {
            self.record_server_pressure_event_from_deferred_audit(created_at, result_status)
                .await
        }
    }

    pub(crate) async fn record_control_materialized_rebalance_audit_pressure_event(
        &self,
        request_log_id: i64,
        created_at: i64,
        result_status: &str,
    ) -> Result<(), ProxyError> {
        let result = self
            .record_rebalance_audit_pressure_event(request_log_id, created_at, result_status)
            .await;
        match result {
            Ok(()) => self.schedule_observability_deferred_writer().await,
            Err(error) => {
                self.mark_server_pressure_rebuild_needed().await;
                return Err(error);
            }
        }
        Ok(())
    }

    pub(crate) async fn mark_server_pressure_rebuild_needed(&self) {
        let now = self.backend_time.now_ts();
        let mut writer = self.observability_deferred_writer.lock().await;
        writer.pressure_stale = true;
        writer.pressure_stale_since.get_or_insert(now);
        writer.pressure_rebuild_requested = true;
        writer.pressure_rebuild_required = true;
        drop(writer);
        self.ensure_server_pressure_rebuild_retry().await;
    }

    async fn ensure_server_pressure_rebuild_retry(&self) {
        let start = {
            let mut writer = self.observability_deferred_writer.lock().await;
            if writer.pressure_rebuild_retry_running {
                false
            } else {
                writer.pressure_rebuild_retry_running = true;
                true
            }
        };
        if !start {
            return;
        }
        let proxy = self.clone();
        tokio::spawn(async move {
            loop {
                proxy.spawn_server_pressure_buckets_rebuild_once();
                let pending = {
                    let mut writer = proxy.observability_deferred_writer.lock().await;
                    let pending = writer.pressure_rebuild_required
                        || writer.pressure_rebuild_requested;
                    if !pending {
                        writer.pressure_rebuild_retry_running = false;
                    }
                    pending
                };
                if !pending {
                    return;
                }
                proxy
                    .backend_time
                    .sleep(std::time::Duration::from_secs(1))
                    .await;
            }
        });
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
            writer.pressure_rebuild_required = true;
            writer.last_pressure_rebuild_started_at = None;
        }
        let started = self.spawn_server_pressure_buckets_rebuild_once();
        if !started {
            self.ensure_server_pressure_rebuild_retry().await;
        }
        started
    }

    pub async fn count_runnable_quota_sync_jobs(&self) -> Result<i64, ProxyError> {
        self.store()?.count_runnable_quota_sync_jobs().await
    }
}
