#!/bin/bash
# shellcheck disable=SC2034  # CURRENT_TEST, CURRENT_WF_ID used by sourced test_framework.sh
# Test: action_reinit_rearm
#
# The first run leaves stage2_flaky failed. This test resets it with --reinit, re-submits, and
# verifies:
#   - only the on_jobs_ready action gating the reset job is re-armed
#   - `torc submit <id>` schedules exactly one new allocation and the job completes
#   - on_workflow_start and the on_jobs_complete action on the untouched stage 1 do not re-fire

run_test_action_reinit_rearm() {
    local wf_id="$1"
    CURRENT_TEST="action_reinit_rearm"
    CURRENT_WF_ID="$wf_id"
    echo ""
    echo "── Test: action_reinit_rearm (workflow $wf_id) ──"

    # First run: stage 2 was scheduled by on_jobs_ready and stage2_flaky failed.
    assert_workflow_complete "$wf_id"
    assert_job_status "$wf_id" "stage1_job" "completed"
    assert_job_status "$wf_id" "stage2_ok" "completed"
    assert_job_failed "$wf_id" "stage2_flaky"
    assert_eq "$(count_scheduled_compute_nodes "$wf_id")" "2" "2 Slurm allocations after first run"

    # Reset the failed job. The reset is refused while the stage 2 worker is still shutting
    # down, so retry for a few minutes instead of forcing it.
    local elapsed=0 reset_ok=1
    while [ "$elapsed" -lt 300 ]; do
        if torc --url "$TORC_API_URL" jobs reset-status --status failed --workflow-id "$wf_id" \
            --reinit --no-prompts > "$RUN_DIR/action_reinit_rearm_reset.log" 2>&1; then
            reset_ok=0
            break
        fi
        sleep 15
        elapsed=$((elapsed + 15))
    done
    FAILURE_EXTRA_DEBUG=$(cat "$RUN_DIR/action_reinit_rearm_reset.log" 2>/dev/null || true)
    assert_true "$reset_ok" "reset-status --reinit succeeded"
    FAILURE_EXTRA_DEBUG=""
    [ "$reset_ok" -eq 0 ] || return

    assert_job_status "$wf_id" "stage2_flaky" "ready"
    assert_eq "$(count_actions "$wf_id" 'select(.executed | not) | .trigger_type')" \
        "1" "exactly one action re-armed"
    assert_eq "$(count_actions "$wf_id" 'select(.trigger_type == "on_jobs_ready" and (.executed | not))')" \
        "1" "the re-armed action is the on_jobs_ready action gating the reset job"

    # Re-submit: fires the re-armed action only.
    local submit_rc=0
    torc --url "$TORC_API_URL" submit "$wf_id" --no-prompts \
        > "$RUN_DIR/action_reinit_rearm_submit.log" 2>&1 || submit_rc=$?
    assert_true "$submit_rc" "torc submit <id> succeeded"
    poll_workflow "$wf_id" 900 || true

    assert_workflow_complete "$wf_id"
    assert_all_jobs_completed "$wf_id" 3
    assert_eq "$(count_scheduled_compute_nodes "$wf_id")" "3" \
        "exactly 1 new Slurm allocation (3 total)"
    assert_eq "$(wc -l < "$RUN_DIR/markers/action_reinit_rearm_stage1_complete" | tr -d ' ')" \
        "1" "on_jobs_complete action on untouched stage 1 ran once"
}
