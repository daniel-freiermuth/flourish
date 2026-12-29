-- What a job's run spent on its own work: the "new" tokens of the
-- conversation's turns (assistant messages, subagents' included), beside
-- `tokens_new`, everything it spent. They differ by omp's side calls: with
-- `auto` thinking omp pays the effort judgment of the first turn before
-- that turn, so a worker refused at it (`model_not_supported`, a rate
-- limit, an outage) has `tokens_new > 0` and did nothing. Whether an
-- attempt was a try at the work (`Store::resume_chain_stats`) reads this.
--
-- Nullable, and NULL on every row from before it: readers fall back to
-- `tokens_new` there (`COALESCE(tokens_worked, tokens_new, 0)`), which is
-- what they read before, so old rows keep their meaning.

ALTER TABLE jobs ADD COLUMN tokens_worked INTEGER;
