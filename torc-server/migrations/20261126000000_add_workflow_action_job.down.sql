-- Reverse 20261126000000_add_workflow_action_job. Plain drops; no recreate.

-- The up server does not maintain workflow_action.trigger_count for job-gated actions. Write back
-- what get_workflow_actions reported (required_triggers - shortfall, floored at 0) so the older
-- server sees the same triggered state.
UPDATE workflow_action
SET trigger_count = MAX(required_triggers - (g.unsatisfied_count + (g.unsatisfied_count = 0
    AND NOT CASE g.trigger_type
        WHEN 'on_jobs_ready' THEN g.runnable_count > 0
        ELSE EXISTS (SELECT 1 FROM workflow_action_job l WHERE l.action_id = g.action_id) END)), 0)
FROM workflow_action_gate g
WHERE g.action_id = workflow_action.id;

DROP TRIGGER IF EXISTS job_delete_updates_action_gates;
DROP TRIGGER IF EXISTS job_status_updates_action_gates;
DROP TABLE IF EXISTS workflow_action_gate;
DROP INDEX IF EXISTS idx_workflow_action_job_job_id;
DROP TABLE IF EXISTS workflow_action_job;
