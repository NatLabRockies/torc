-- Reverse 20261130000000_on_jobs_complete_runnable_gates: runnable_count is kept for
-- on_jobs_ready only, as in 20261126000000_add_workflow_action_job.

DROP TRIGGER IF EXISTS job_status_updates_action_gates;
DROP TRIGGER IF EXISTS job_delete_updates_action_gates;

UPDATE workflow_action_gate SET runnable_count = 0 WHERE trigger_type = 'on_jobs_complete';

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
