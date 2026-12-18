-- Backfill observability fields lost by early core/control usage materialization.
--
-- Before RequestEvent carried upstream_operation and counts_business_quota, control
-- projected core request events with NULL upstream_operation. Pressure analysis and its
-- source rebuild only read rows with a non-NULL upstream_operation, so every core request
-- disappeared from server pressure buckets even though it was present in request_logs.
--
-- The retained request_logs table is a few hundred thousand rows, but only rows whose
-- operation is NULL are touched. The predicate avoids rewriting already-populated rows and
-- avoids TOAST bodies; keep this as two bounded set-based updates so the migration finishes
-- quickly inside sqlx's migration transaction.

UPDATE observability.request_logs
SET upstream_operation = 'mcp'
WHERE upstream_operation IS NULL
  AND (
    path = '/mcp'
    OR path LIKE '/mcp/%'
    OR request_kind_key LIKE 'mcp:%'
  );

UPDATE observability.request_logs
SET upstream_operation = CASE request_kind_key
    WHEN 'api:search' THEN 'http_search'
    WHEN 'api:extract' THEN 'http_extract'
    WHEN 'api:crawl' THEN 'http_crawl'
    WHEN 'api:map' THEN 'http_map'
END
WHERE upstream_operation IS NULL
  AND request_kind_key IN ('api:search', 'api:extract', 'api:crawl', 'api:map');

-- The split materializer stopped touching core.api_keys.last_used_at on ordinary requests,
-- which stopped hot quota sync from selecting active keys and froze summary.last_activity.
-- Rebuild the latest use per key from the retained request logs in one aggregate.
UPDATE core.api_keys AS k
SET last_used_at = s.max_used_at
FROM (
    SELECT api_key_id, MAX(created_at) AS max_used_at
    FROM observability.request_logs
    WHERE api_key_id IS NOT NULL
      AND api_key_id <> ''
    GROUP BY api_key_id
) AS s
WHERE k.id = s.api_key_id
  AND (k.last_used_at IS NULL OR k.last_used_at < s.max_used_at);
