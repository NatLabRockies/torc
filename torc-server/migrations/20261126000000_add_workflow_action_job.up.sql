-- Job-gated workflow action gates as rows, plus per-action counts kept current by triggers on job.
-- Polls compare the counts instead of scanning the gate list.
--
-- The counts live in their own small table: updating them on workflow_action would rewrite that
-- row, including its job_ids JSON (100+ KB for a large gate), on every gate status change.
--
-- Status sets (ints pinned by a unit test in src/server/api/workflow_actions.rs):
-- - unsatisfied_count, gates that do not satisfy the trigger:
--   - on_jobs_ready: status IN (0, 1)                    -- uninitialized / blocked
--   - on_jobs_complete: status NOT IN (5, 6, 7, 8)       -- not terminal
-- - runnable_count (on_jobs_ready only), gates past blocked that were not canceled:
--   status NOT IN (0, 1, 7). A gate canceled because a blocking job failed
--   (cancel_on_blocking_job_failure) no longer blocks the action but cannot fire it on its own:
--   on_jobs_ready needs unsatisfied_count = 0 and runnable_count > 0.
-- - on_jobs_complete also needs at least one workflow_action_job row, so deleting every gate job
--   does not fire the action (checked at read time in src/server/api/workflow_actions.rs).
--
-- New tables and triggers only; the workflow_action schema is not changed (see CLAUDE.md migration
-- warning).

CREATE TABLE workflow_action_job (
    action_id INTEGER NOT NULL REFERENCES workflow_action(id) ON DELETE CASCADE,
    job_id INTEGER NOT NULL REFERENCES job(id) ON DELETE CASCADE,
    PRIMARY KEY (action_id, job_id)
) WITHOUT ROWID;

CREATE INDEX idx_workflow_action_job_job_id ON workflow_action_job(job_id);

-- trigger_type is copied from workflow_action (immutable) so the job triggers read one table.
CREATE TABLE workflow_action_gate (
    action_id INTEGER PRIMARY KEY REFERENCES workflow_action(id) ON DELETE CASCADE,
    trigger_type TEXT NOT NULL,
    unsatisfied_count INTEGER NOT NULL,
    runnable_count INTEGER NOT NULL DEFAULT 0
);

-- Backfill existing job-gated actions. Gate ids that no longer exist get no row and count as
-- unsatisfied; an action with no gates gets 1, so neither ever triggers.
INSERT OR IGNORE INTO workflow_action_job (action_id, job_id)
SELECT a.id, j.id
FROM workflow_action a
JOIN json_each(a.job_ids) g
JOIN job j ON j.id = g.value AND j.workflow_id = a.workflow_id
WHERE a.trigger_type IN ('on_jobs_ready', 'on_jobs_complete') AND a.job_ids IS NOT NULL;

INSERT INTO workflow_action_gate (action_id, trigger_type, unsatisfied_count, runnable_count)
SELECT a.id, a.trigger_type,
    MAX(COALESCE((SELECT COUNT(DISTINCT g.value) FROM json_each(a.job_ids) g), 0), 1)
    - (SELECT COUNT(*) FROM workflow_action_job l JOIN job j ON j.id = l.job_id
       WHERE l.action_id = a.id
         AND CASE a.trigger_type WHEN 'on_jobs_ready' THEN j.status NOT IN (0, 1)
             ELSE j.status IN (5, 6, 7, 8) END),
    (SELECT COUNT(*) FROM workflow_action_job l JOIN job j ON j.id = l.job_id
     WHERE l.action_id = a.id AND a.trigger_type = 'on_jobs_ready'
       AND j.status NOT IN (0, 1, 7))
FROM workflow_action a
WHERE a.trigger_type IN ('on_jobs_ready', 'on_jobs_complete');

-- Older servers stored required_triggers = 0 for an empty gate list. At 0 the derived trigger_count
-- (floored at 0) would look triggered to clients although the action never fires.
UPDATE workflow_action SET required_triggers = 1
WHERE trigger_type IN ('on_jobs_ready', 'on_jobs_complete') AND required_triggers < 1;

-- Adjust the gating actions' counts by the old/new status difference, in the transaction that
-- changes the status. The WHEN guard is one index probe, so jobs that gate no action pay almost
-- nothing; actions whose counts did not change are skipped.
CREATE TRIGGER job_status_updates_action_gates
AFTER UPDATE OF status ON job
WHEN OLD.status IS NOT NEW.status
    AND EXISTS (SELECT 1 FROM workflow_action_job WHERE job_id = NEW.id)
BEGIN
    UPDATE workflow_action_gate
    SET unsatisfied_count = unsatisfied_count + CASE trigger_type
            WHEN 'on_jobs_ready' THEN (NEW.status IN (0, 1)) - (OLD.status IN (0, 1))
            ELSE (NEW.status NOT IN (5, 6, 7, 8)) - (OLD.status NOT IN (5, 6, 7, 8)) END,
        runnable_count = runnable_count + CASE trigger_type
            WHEN 'on_jobs_ready'
                THEN (NEW.status NOT IN (0, 1, 7)) - (OLD.status NOT IN (0, 1, 7))
            ELSE 0 END
    FROM workflow_action_job l
    WHERE l.job_id = NEW.id AND workflow_action_gate.action_id = l.action_id
      AND CASE trigger_type
        WHEN 'on_jobs_ready' THEN (NEW.status IN (0, 1)) != (OLD.status IN (0, 1))
            OR (NEW.status NOT IN (0, 1, 7)) != (OLD.status NOT IN (0, 1, 7))
        ELSE (NEW.status NOT IN (5, 6, 7, 8)) != (OLD.status NOT IN (5, 6, 7, 8)) END;
END;

-- A deleted gate job no longer gates its actions: take it out of their counts before the
-- workflow_action_job rows cascade away, so the remaining gates can still trigger the action.
CREATE TRIGGER job_delete_updates_action_gates
BEFORE DELETE ON job
WHEN EXISTS (SELECT 1 FROM workflow_action_job WHERE job_id = OLD.id)
BEGIN
    UPDATE workflow_action_gate
    SET unsatisfied_count = unsatisfied_count - CASE trigger_type
            WHEN 'on_jobs_ready' THEN OLD.status IN (0, 1)
            ELSE OLD.status NOT IN (5, 6, 7, 8) END,
        runnable_count = runnable_count - (trigger_type = 'on_jobs_ready'
            AND OLD.status NOT IN (0, 1, 7))
    FROM workflow_action_job l
    WHERE l.job_id = OLD.id AND workflow_action_gate.action_id = l.action_id;
END;
