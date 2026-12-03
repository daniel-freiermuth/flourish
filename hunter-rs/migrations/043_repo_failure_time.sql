-- When a repo's work last failed, epoch ms: set with every counted failure
-- (`Store::record_repo_failure`), read only while the streak runs. A repo
-- whose `sync` keeps failing for a cause that stops the whole repo (Git
-- LFS, a clone that cannot be made: `scheduler::REPO_STOPS`) is passed
-- over by every tier until a pause after that failure has passed, so a
-- forge that is down for minutes is not asked again on every cycle and
-- does not hold the repo within seconds (WORK-MODEL.md §17).
--
-- Nullable: a row from before has no time, which means no pause.

ALTER TABLE repo_work ADD COLUMN last_failure_at INTEGER;
