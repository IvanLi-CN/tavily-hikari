---
title: PostgreSQL parallel-query shared-memory sizing
module: tavily-hikari
problem_type: postgresql_runtime_configuration
component: postgresql-parallel-query
tags:
  - postgresql
  - testing
  - shared-memory
status: active
related_files:
  - docs/agents/testing.md
---

# PostgreSQL parallel-query shared-memory sizing

## Failure mode

Docker containers default to a 64 MiB `/dev/shm`, independent of the host's available memory. PostgreSQL's `dynamic_shared_memory_type=posix` uses this filesystem for parallel-query coordination; a parallel worker may need a 16 MiB segment. When a parallel plan cannot allocate the required segment, the statement fails with `could not resize shared memory segment ... to 16777216 bytes: No space left on device`. The failure depends on whether the planner chooses a parallel plan and how much dynamic shared memory it allocates; serial plans on the same server can succeed, while a 64 MiB `/dev/shm` cannot satisfy a plan that needs more than that.

## Measurement

On PostgreSQL 18 Alpine containers, each limited to 1 GiB memory and with no published ports or attached volumes, a forced parallel hash join between two three-million-row tables reproduced the difference. The 64 MiB `/dev/shm` run failed with:

```text
ERROR: could not resize shared memory segment "/PostgreSQL.2044218492" to 16777216 bytes: No space left on device
```

With a 1 GiB `/dev/shm`, `EXPLAIN (ANALYZE)` launched both planned workers and completed:

```text
Workers Planned: 2
Workers Launched: 2
Execution Time: 1074.770 ms
```

Both probes used the same query and planner settings, including `max_parallel_workers_per_gather=2`, `min_parallel_table_scan_size=1kB`, and zero `parallel_setup_cost` and `parallel_tuple_cost`. The 64 MiB error occurred during execution instead of producing a completed `EXPLAIN` record; the successful plan is the comparison record for the larger allocation.

## Fix

Give PostgreSQL test containers `--shm-size=1g`. This sizes the container's shared-memory filesystem for parallel plans; it does not increase the container's 1 GiB memory limit. Do not rely on the host's memory size to determine the container's `/dev/shm` capacity.
