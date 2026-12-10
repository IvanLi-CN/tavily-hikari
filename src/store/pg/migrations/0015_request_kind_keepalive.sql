-- Teach the request-kind canonicalisation functions about `mcp:keepalive`.
--
-- The Rust classifier already emits `mcp:keepalive` for an empty or whitespace-only
-- `/mcp` payload, but `request_kind_is_canonical` did not list it. The insert trigger
-- therefore treated the value as legacy and rewrote it through the stored-kind
-- fallback, which maps an unknown `mcp:*` key on `/mcp` to `mcp:unknown-method`.
-- The row then lost its keepalive identity and re-entered dashboard rollups.
--
-- `0002_triggers.sql` is already applied in deployed databases, so replace the three
-- functions here instead of editing the original migration.

CREATE OR REPLACE FUNCTION observability.request_kind_label(kind text)
RETURNS text
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN lower(trim(coalesce(kind, ''))) = 'api:search' THEN 'API | search'
        WHEN lower(trim(coalesce(kind, ''))) = 'api:extract' THEN 'API | extract'
        WHEN lower(trim(coalesce(kind, ''))) = 'api:crawl' THEN 'API | crawl'
        WHEN lower(trim(coalesce(kind, ''))) = 'api:map' THEN 'API | map'
        WHEN lower(trim(coalesce(kind, ''))) = 'api:research' THEN 'API | research'
        WHEN lower(trim(coalesce(kind, ''))) = 'api:research-result' THEN 'API | research result'
        WHEN lower(trim(coalesce(kind, ''))) = 'api:usage' THEN 'API | usage'
        WHEN lower(trim(coalesce(kind, ''))) = 'api:unknown-path' THEN 'API | unknown path'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:search' THEN 'MCP | search'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:extract' THEN 'MCP | extract'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:crawl' THEN 'MCP | crawl'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:map' THEN 'MCP | map'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:research' THEN 'MCP | research'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:batch' THEN 'MCP | batch'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:initialize' THEN 'MCP | initialize'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:ping' THEN 'MCP | ping'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:keepalive' THEN 'MCP | keepalive'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:tools/list' THEN 'MCP | tools/list'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:session-delete-unsupported'
            THEN 'MCP | session delete unsupported'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:unsupported-path'
            THEN 'MCP | unsupported path'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:unknown-payload'
            THEN 'MCP | unknown payload'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:unknown-method'
            THEN 'MCP | unknown method'
        WHEN lower(trim(coalesce(kind, ''))) = 'mcp:third-party-tool'
            THEN 'MCP | third-party tool'
        WHEN lower(trim(coalesce(kind, ''))) LIKE 'mcp:resources/%'
            OR lower(trim(coalesce(kind, ''))) LIKE 'mcp:prompts/%'
            OR lower(trim(coalesce(kind, ''))) LIKE 'mcp:notifications/%'
            THEN 'MCP | ' || substr(lower(trim(coalesce(kind, ''))), 5)
        ELSE trim(coalesce(kind, ''))
    END;
$$;

CREATE OR REPLACE FUNCTION observability.request_kind_is_canonical(kind text)
RETURNS boolean
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT coalesce(kind, '') IN (
               'api:search',
               'api:extract',
               'api:crawl',
               'api:map',
               'api:research',
               'api:research-result',
               'api:usage',
               'api:unknown-path',
               'mcp:search',
               'mcp:extract',
               'mcp:crawl',
               'mcp:map',
               'mcp:research',
               'mcp:batch',
               'mcp:initialize',
               'mcp:ping',
               'mcp:keepalive',
               'mcp:tools/list',
               'mcp:session-delete-unsupported',
               'mcp:unsupported-path',
               'mcp:unknown-payload',
               'mcp:unknown-method',
               'mcp:third-party-tool'
           )
        OR coalesce(kind, '') ILIKE 'mcp:resources/%'
        OR coalesce(kind, '') ILIKE 'mcp:prompts/%'
        OR coalesce(kind, '') ILIKE 'mcp:notifications/%';
$$;

CREATE OR REPLACE FUNCTION observability.request_kind_stored_fallback(
    request_path text,
    stored_kind text
)
RETURNS text
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN path = '/api/tavily/search' THEN 'api:search'
        WHEN path = '/api/tavily/extract' THEN 'api:extract'
        WHEN path = '/api/tavily/crawl' THEN 'api:crawl'
        WHEN path = '/api/tavily/map' THEN 'api:map'
        WHEN path = '/api/tavily/research' THEN 'api:research'
        WHEN path = '/api/tavily/usage' THEN 'api:usage'
        WHEN path LIKE '/api/tavily/research/%' THEN 'api:research-result'
        WHEN path LIKE '/mcp/%' THEN 'mcp:unsupported-path'
        WHEN stored_key IN (
                'api:search',
                'api:extract',
                'api:crawl',
                'api:map',
                'api:research',
                'api:research-result',
                'api:usage',
                'api:unknown-path',
                'mcp:search',
                'mcp:extract',
                'mcp:crawl',
                'mcp:map',
                'mcp:research',
                'mcp:batch',
                'mcp:initialize',
                'mcp:ping',
                'mcp:keepalive',
                'mcp:tools/list',
                'mcp:session-delete-unsupported',
                'mcp:unsupported-path',
                'mcp:unknown-payload',
                'mcp:unknown-method',
                'mcp:third-party-tool'
            )
            OR stored_key LIKE 'mcp:resources/%'
            OR stored_key LIKE 'mcp:prompts/%'
            OR stored_key LIKE 'mcp:notifications/%'
            THEN stored_key
        WHEN stored_key LIKE 'api:raw:%'
            OR (path NOT LIKE '/mcp%' AND path NOT LIKE '/api/tavily/%')
            THEN 'api:unknown-path'
        WHEN stored_key LIKE 'mcp:tool:%' THEN 'mcp:third-party-tool'
        WHEN stored_key = 'mcp:tools/call' OR stored_key LIKE 'mcp:raw:%'
            THEN 'mcp:unknown-payload'
        WHEN stored_key LIKE 'mcp:%' AND path = '/mcp' THEN 'mcp:unknown-method'
        WHEN path = '/mcp' THEN 'mcp:unknown-payload'
        ELSE 'api:unknown-path'
    END
    FROM (
        SELECT lower(coalesce(request_path, '')) AS path,
               lower(trim(coalesce(stored_kind, ''))) AS stored_key
    ) AS fields;
$$;
