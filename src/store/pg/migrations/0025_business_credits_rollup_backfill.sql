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
-- Split charges are authoritative in `control.core_usage_events`: a materialized
-- `lease_settlement` event carries the consumed credits core actually charged, and a
-- user-scoped `quota_excess_debt` request event carries credits the local lease journal
-- could not meter. Request logs are not a complete ledger (retention prunes old split days
-- and some charged paths report no response-body credits), so this migration rebuilds the
-- rollup from those materialized events. The five bucket kinds use the same definitions
-- the live writer uses: five-minute and hour are epoch aligned, `day` is the server local
-- day from `app.local_timezone` (set on every pooled connection from the same zone Rust
-- uses), `utc_day` is the UTC day, and `month` is the UTC calendar month.
--
-- Range: the newest legacy bucket is `2026-12-09T16:35:00Z` and the newest legacy
-- `auth_token_logs.business_credits` row is `2026-12-09T16:36:49Z` (epoch second
-- 1796834209). Starting at 1796834210 keeps every legacy charge intact. The cutover
-- five-minute/hour/day/utc_day/month buckets overlap between the two eras, so every bucket
-- adds the split tail to any existing legacy value; buckets with no legacy row are plain
-- inserts. The legacy `billing_ledger`/`auth_token_logs` rows carry
-- `billing_subject = account:<id>` while split event payloads carry the resolved user id;
-- the rollup foreign key requires `core.users`, so rows whose user was deleted after the
-- fact are skipped.
--
-- Production size at the time of writing: about 62.9k credits across 60.4k materialized
-- settlement events for 467 users. The events are aggregated once into a temporary table
-- so the five statements do not scan the inbox five times; sqlx applies the migration
-- inside its startup transaction, before the router accepts ingest.

CREATE TEMP TABLE split_business_credit_charges ON COMMIT DROP AS
SELECT
    split_charges.user_id,
    split_charges.created_at,
    split_charges.credits
FROM (
    SELECT
        e.payload->>'subject_id' AS user_id,
        m.materialized_at AS created_at,
        (e.payload->'consumed'->>'credits')::bigint AS credits
    FROM control.core_usage_events e
    JOIN control.core_usage_materializations m ON m.event_id = e.event_id
    WHERE e.kind = 'lease_settlement'
      AND e.payload->>'scope' = 'user'
      AND COALESCE((e.payload->'consumed'->>'credits')::bigint, 0) > 0
      AND m.materialized_at >= 1796834210
    UNION ALL
    SELECT
        e.payload->>'account_id' AS user_id,
        m.materialized_at AS created_at,
        (e.payload->>'credits')::bigint AS credits
    FROM control.core_usage_events e
    JOIN control.core_usage_materializations m ON m.event_id = e.event_id
    WHERE e.kind = 'request_event'
      AND e.payload->>'operational_class' = 'quota_excess_debt'
      AND e.payload->>'account_id' IS NOT NULL
      AND COALESCE((e.payload->>'credits')::bigint, 0) > 0
      AND m.materialized_at >= 1796834210
) AS split_charges;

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
        c.user_id,
        (c.created_at / 300) * 300 AS bucket_start,
        SUM(c.credits) AS credits
    FROM split_business_credit_charges c
    JOIN core.users u ON u.id = c.user_id
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET
    value = account_usage_rollup_buckets.value + excluded.value,
    updated_at = excluded.updated_at;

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
        c.user_id,
        (c.created_at / 3600) * 3600 AS bucket_start,
        SUM(c.credits) AS credits
    FROM split_business_credit_charges c
    JOIN core.users u ON u.id = c.user_id
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET
    value = account_usage_rollup_buckets.value + excluded.value,
    updated_at = excluded.updated_at;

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
        c.user_id,
        EXTRACT(EPOCH FROM (
            date_trunc(
                'day',
                to_timestamp(c.created_at)
                    AT TIME ZONE coalesce(
                        nullif(current_setting('app.local_timezone', true), ''),
                        current_setting('TimeZone')
                    )
            ) AT TIME ZONE coalesce(
                nullif(current_setting('app.local_timezone', true), ''),
                current_setting('TimeZone')
            )
        ))::bigint AS bucket_start,
        SUM(c.credits) AS credits
    FROM split_business_credit_charges c
    JOIN core.users u ON u.id = c.user_id
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET
    value = account_usage_rollup_buckets.value + excluded.value,
    updated_at = excluded.updated_at;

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
        c.user_id,
        EXTRACT(EPOCH FROM date_trunc('day', to_timestamp(c.created_at)))::bigint
            AS bucket_start,
        SUM(c.credits) AS credits
    FROM split_business_credit_charges c
    JOIN core.users u ON u.id = c.user_id
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET
    value = account_usage_rollup_buckets.value + excluded.value,
    updated_at = excluded.updated_at;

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
        c.user_id,
        EXTRACT(EPOCH FROM date_trunc('month', to_timestamp(c.created_at)))::bigint
            AS bucket_start,
        SUM(c.credits) AS credits
    FROM split_business_credit_charges c
    JOIN core.users u ON u.id = c.user_id
    GROUP BY 1, 2
) AS src
ON CONFLICT (user_id, metric_kind, bucket_kind, bucket_start)
DO UPDATE SET
    value = account_usage_rollup_buckets.value + excluded.value,
    updated_at = excluded.updated_at;
