-- Backfill the account business-credit rollups the split materializer never wrote.
--
-- Before the core/control split, `TavilyProxy::charge_token_quota` wrote every charge into
-- `core.account_usage_rollup_buckets` alongside `core.billing_ledger`. The split cut core
-- requests over to the usage spool: control projects `business_credits` into
-- `observability.request_logs` and the dashboard 60s/day rollups, but nothing wrote the
-- account rollup the admin user rankings read. Every `business_credits` bucket older than
-- the cutover therefore has no row after `2026-12-09T16:36:49Z`, so the `积分` ranking is
-- empty while `主要调用` and `IP` keep working.
--
-- `0024` already populated `observability.request_logs.business_credits` for the same
-- history, so this migration only rebuilds the rollup from that source. The five bucket
-- kinds use the same definitions the live writer uses: five-minute and hour are epoch
-- aligned, `day` is the server local day from `app.local_timezone` (set on every pooled
-- connection from the same zone Rust uses), `utc_day` is the UTC day, and `month` is the
-- UTC calendar month. `value` is replaced for the bucket kinds with no legacy overlap;
-- the cutover month adds the split tail to the legacy month total because both eras share
-- the same UTC month bucket. The source row set is fixed history, and sqlx applies the
-- migration once.
--
-- Range: the newest legacy bucket is `2026-12-09T16:35:00Z` and the newest legacy
-- `auth_token_logs.business_credits` row is `2026-12-09T16:36:49Z` (epoch second
-- 1796834209). Starting at 1796834210 keeps every legacy bucket untouched, so the rollup
-- stays the union of the legacy ledger history and the split history.
-- The legacy `billing_ledger`/`auth_token_logs` rows carry `billing_subject = account:<id>`
-- while the split rows carry the already-resolved `request_user_id`; the rollup foreign key
-- requires `core.users`, so rows whose user was deleted after the fact are skipped.
--
-- Production size at the time of writing: 31,327 source rows, 467 users, 14,212 buckets,
-- and one dry run of exactly these five statements completed in 3.5 s. sqlx applies the
-- migration inside its startup transaction, before the router accepts ingest, so the only
-- concurrent writers are the control projections this statement summarizes.

INSERT INTO core.account_usage_rollup_buckets
    (user_id, metric_kind, bucket_kind, bucket_start, value, updated_at)
SELECT
    src.user_id,
    'business_credits',
    'five_minute',
    src.bucket_start,
    src.credits,
    EXTRACT(EPOCH FROM now())::bigint
FROM (
    SELECT
        rl.request_user_id AS user_id,
        (rl.created_at / 300) * 300 AS bucket_start,
        SUM(rl.business_credits) AS credits
    FROM observability.request_logs rl
    JOIN core.users u ON u.id = rl.request_user_id
    WHERE rl.business_credits > 0
      AND rl.created_at >= 1796834210
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at;

INSERT INTO core.account_usage_rollup_buckets
    (user_id, metric_kind, bucket_kind, bucket_start, value, updated_at)
SELECT
    src.user_id,
    'business_credits',
    'hour',
    src.bucket_start,
    src.credits,
    EXTRACT(EPOCH FROM now())::bigint
FROM (
    SELECT
        rl.request_user_id AS user_id,
        (rl.created_at / 3600) * 3600 AS bucket_start,
        SUM(rl.business_credits) AS credits
    FROM observability.request_logs rl
    JOIN core.users u ON u.id = rl.request_user_id
    WHERE rl.business_credits > 0
      AND rl.created_at >= 1796834210
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at;

INSERT INTO core.account_usage_rollup_buckets
    (user_id, metric_kind, bucket_kind, bucket_start, value, updated_at)
SELECT
    src.user_id,
    'business_credits',
    'day',
    src.bucket_start,
    src.credits,
    EXTRACT(EPOCH FROM now())::bigint
FROM (
    SELECT
        rl.request_user_id AS user_id,
        EXTRACT(EPOCH FROM (
            date_trunc(
                'day',
                to_timestamp(rl.created_at)
                    AT TIME ZONE current_setting('app.local_timezone')
            ) AT TIME ZONE current_setting('app.local_timezone')
        ))::bigint AS bucket_start,
        SUM(rl.business_credits) AS credits
    FROM observability.request_logs rl
    JOIN core.users u ON u.id = rl.request_user_id
    WHERE rl.business_credits > 0
      AND rl.created_at >= 1796834210
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at;

INSERT INTO core.account_usage_rollup_buckets
    (user_id, metric_kind, bucket_kind, bucket_start, value, updated_at)
SELECT
    src.user_id,
    'business_credits',
    'utc_day',
    src.bucket_start,
    src.credits,
    EXTRACT(EPOCH FROM now())::bigint
FROM (
    SELECT
        rl.request_user_id AS user_id,
        EXTRACT(EPOCH FROM date_trunc('day', to_timestamp(rl.created_at)))::bigint
            AS bucket_start,
        SUM(rl.business_credits) AS credits
    FROM observability.request_logs rl
    JOIN core.users u ON u.id = rl.request_user_id
    WHERE rl.business_credits > 0
      AND rl.created_at >= 1796834210
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at;

INSERT INTO core.account_usage_rollup_buckets
    (user_id, metric_kind, bucket_kind, bucket_start, value, updated_at)
SELECT
    src.user_id,
    'business_credits',
    'month',
    src.bucket_start,
    src.credits,
    EXTRACT(EPOCH FROM now())::bigint
FROM (
    SELECT
        rl.request_user_id AS user_id,
        EXTRACT(EPOCH FROM date_trunc('month', to_timestamp(rl.created_at)))::bigint
            AS bucket_start,
        SUM(rl.business_credits) AS credits
    FROM observability.request_logs rl
    JOIN core.users u ON u.id = rl.request_user_id
    WHERE rl.business_credits > 0
      AND rl.created_at >= 1796834210
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
-- The cutover month already holds the legacy charges before 2026-12-09T16:36:49Z; the
-- split tail must be added to it, not replace it. Every other bucket kind has no overlap.
DO UPDATE SET
    value = account_usage_rollup_buckets.value + excluded.value,
    updated_at = excluded.updated_at;
