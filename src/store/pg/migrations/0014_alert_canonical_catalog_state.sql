-- Seed the canonical catalog state singleton.
--
-- SQLite created this row from the retired schema bootstrap; the PostgreSQL migration chain
-- seeded the Groups state but missed the catalog state. A fresh PostgreSQL deployment then
-- failed the catalog warm with `canonical alert catalog state is unavailable`. Existing
-- deployments keep their row; new ones need it before a catalog build can advance.

INSERT INTO observability.admin_alert_canonical_catalog_state (singleton) VALUES (1)
    ON CONFLICT (singleton) DO NOTHING;