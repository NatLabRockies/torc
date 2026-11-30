#!/bin/bash
# shellcheck disable=SC2034  # CURRENT_TEST, CURRENT_WF_ID used by sourced test_framework.sh
# Test: action_job_gates
#
# Verifies:
#   - on_jobs_complete fired only after the retried gate job finished
#   - on_jobs_ready fired with one gate canceled and one ready (stage 2 was scheduled and ran)
#   - on_jobs_ready with every gate canceled never fired (no third allocation)
#   - on_jobs_complete with every gate canceled never fired

run_test_action_job_gates() {
    local wf_id="$1"
    CURRENT_TEST="action_job_gates"
    CURRENT_WF_ID="$wf_id"
    echo ""
    echo "── Test: action_job_gates (workflow $wf_id) ──"

    assert_workflow_complete "$wf_id"
    assert_job_status "$wf_id" "setup" "completed"
    assert_job_status "$wf_id" "flaky" "completed"
    assert_job_failed "$wf_id" "doomed"
    assert_job_status "$wf_id" "after_ok" "completed"
    assert_job_status "$wf_id" "after_doomed" "canceled"
    assert_job_status "$wf_id" "orphan_1" "canceled"
    assert_job_status "$wf_id" "orphan_2" "canceled"

    local flaky_id flaky_attempt
    flaky_id=$(get_job_id "$wf_id" "flaky")
    flaky_attempt=$(torc --url "$TORC_API_URL" -f json results list "$wf_id" 2>/dev/null \
        | jq -r "[.items[] | select(.job_id == $flaky_id)] | sort_by(.attempt_id) | last | .attempt_id // 0")
    assert_ge "${flaky_attempt:-0}" "2" "flaky attempt_id >= 2 (retry evidence)"

    # on_jobs_complete must not count the failed first attempt of a retried gate.
    local fired
    fired=$(find "$RUN_DIR/markers" -name 'action_job_gates_fired_*' -exec basename {} \; \
        2>/dev/null | sort | tr '\n' ' ')
    assert_eq "$fired" "action_job_gates_fired_after_retry " \
        "on_jobs_complete fired once, after the retried gate finished"

    assert_eq "$(find "$RUN_DIR/markers" -name 'action_job_gates_orphans_complete' | wc -l | tr -d ' ')" \
        "0" "on_jobs_complete did not fire for gates that were all canceled"
    assert_eq "$(count_actions "$wf_id" 'select(.trigger_type == "on_jobs_complete" and .executed)')" \
        "1" "one on_jobs_complete action executed (the one whose gates ran)"

    # Stage 1 and stage 2 only: the all-canceled on_jobs_ready action never schedules.
    assert_eq "$(count_scheduled_compute_nodes "$wf_id")" "2" "exactly 2 Slurm allocations"
    assert_eq "$(count_actions "$wf_id" 'select(.trigger_type == "on_jobs_ready" and .executed)')" \
        "1" "one on_jobs_ready action executed (the one with a ready gate)"
}
