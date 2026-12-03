-- `Store::chain_status` walks a chain from its origin to every attempt that
-- continues it (`jobs.resumed_from = <id>`) and asks, for each attempt,
-- whether a work item points at it (`finding_work`/`repo_work`
-- `.checkpoint_job_id = <id>`). None of the three columns had an index, so
-- SQLite built an automatic one for the walk and scanned both work tables
-- per attempt, on every call. The workspace sweep makes that call for each
-- of the thousands of directories under `jobs/`: on a copy of the
-- live database (about 10,000 jobs) one call took 4.3 ms, and 0.05 ms with
-- these three indexes.
--
-- Partial: most jobs continue nothing and most work items hold no
-- checkpoint, and only a non-NULL value is ever looked up.

CREATE INDEX jobs_resumed_from ON jobs(resumed_from)
  WHERE resumed_from IS NOT NULL;
CREATE INDEX finding_work_checkpoint ON finding_work(checkpoint_job_id)
  WHERE checkpoint_job_id IS NOT NULL;
CREATE INDEX repo_work_checkpoint ON repo_work(checkpoint_job_id)
  WHERE checkpoint_job_id IS NOT NULL;
