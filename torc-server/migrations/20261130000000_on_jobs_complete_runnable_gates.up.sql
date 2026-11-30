-- on_jobs_complete now follows on_jobs_ready: it does not fire when every gate job was canceled
-- (for example a whole stage canceled because an upstream job failed), since nothing ran.
--
-- runnable_count is therefore kept for both trigger types: gates past blocked that were not
-- canceled, status NOT IN (0, 1, 7). A job-gated action triggers when unsatisfied_count = 0 and
-- runnable_count > 0. That also covers "every gate job was deleted" (no gates, so no runnable
-- gate), which on_jobs_complete used to check with a workflow_action_job lookup.
--
-- Triggers and counts only; no table is recreated.

DROP TRIGGER job_status_updates_action_gates;
DROP TRIGGER job_delete_updates_action_gates;

UPDATE workflow_action_gate
SET runnable_count = (
    SELECT COUNT(*) FROM workflow_action_job l JOIN job j ON j.id = l.job_id
    WHERE l.action_id = workflow_action_gate.action_id AND j.status NOT IN (0, 1, 7))
WHERE trigger_type = 'on_jobs_complete';

CREATE TRIGGER job_status_updates_action_gates
AFTER UPDATE OF status ON job
WHEN OLD.status IS NOT NEW.status
    AND EXISTS (SELECT 1 FROM workflow_action_job WHERE job_id = NEW.id)
BEGIN
    UPDATE workflow_action_gate
    SET unsatisfied_count = unsatisfied_count + CASE trigger_type
            WHEN 'on_jobs_ready' THEN (NEW.status IN (0, 1)) - (OLD.status IN (0, 1))
            ELSE (NEW.status NOT IN (5, 6, 7, 8)) - (OLD.status NOT IN (5, 6, 7, 8)) END,
        runnable_count = runnable_count
            + (NEW.status NOT IN (0, 1, 7)) - (OLD.status NOT IN (0, 1, 7))
    FROM workflow_action_job l
    WHERE l.job_id = NEW.id AND workflow_action_gate.action_id = l.action_id
      AND ((NEW.status NOT IN (0, 1, 7)) != (OLD.status NOT IN (0, 1, 7))
        OR CASE trigger_type
            WHEN 'on_jobs_ready' THEN (NEW.status IN (0, 1)) != (OLD.status IN (0, 1))
            ELSE (NEW.status NOT IN (5, 6, 7, 8)) != (OLD.status NOT IN (5, 6, 7, 8)) END);
END;

CREATE TRIGGER job_delete_updates_action_gates
BEFORE DELETE ON job
WHEN EXISTS (SELECT 1 FROM workflow_action_job WHERE job_id = OLD.id)
BEGIN
    UPDATE workflow_action_gate
    SET unsatisfied_count = unsatisfied_count - CASE trigger_type
            WHEN 'on_jobs_ready' THEN OLD.status IN (0, 1)
            ELSE OLD.status NOT IN (5, 6, 7, 8) END,
        runnable_count = runnable_count - (OLD.status NOT IN (0, 1, 7))
    FROM workflow_action_job l
    WHERE l.job_id = OLD.id AND workflow_action_gate.action_id = l.action_id;
END;
