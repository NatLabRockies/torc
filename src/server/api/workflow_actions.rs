//! Workflow action-related API endpoints

use crate::server::transport_types::context_types::{ApiError, Has, XSpanIdString};
use async_trait::async_trait;
use log::{debug, error, info, warn};
use sqlx::Row;
use std::collections::{HashMap, HashSet};

use crate::server::api_responses::{
    ClaimActionResponse, CreateWorkflowActionResponse, DeleteWorkflowActionResponse,
    GetPendingActionsResponse, GetWorkflowActionsResponse, ReportActionResultResponse,
    ResetActionResponse, SuppressActionResponse, UpdateWorkflowActionResponse,
};

use crate::models;
use crate::models::JobStatus;

use super::{
    ApiContext, begin_immediate, database_error_with_msg, database_lock_aware_error,
    message_error_response, resource_not_found_response,
};

// Trigger conditions for job-gated actions. Each action's gate jobs are rows in
// workflow_action_job. workflow_action_gate.unsatisfied_count is the number of gates that do not
// satisfy the trigger, and runnable_count is the number of gates past blocked that were not
// canceled. SQL triggers (migrations 20261126000000_add_workflow_action_job and
// 20261130000000_on_jobs_complete_runnable_gates) keep both current on every job status change
// and job delete, in the same transaction, so a poll only compares counts.
//
// Status ints are pinned by `test_status_ints_match_sql`: 0 uninitialized, 1 blocked,
// 5 completed, 6 failed, 7 canceled, 8 terminated. (9 disabled is deprecated and never set.)
//
// An action triggers when no gate is unsatisfied and at least one gate is runnable:
// - on_jobs_ready: every gate is past uninitialized/blocked (ready, pending, running,
//   pending_failed, terminal).
// - on_jobs_complete: every gate is terminal. pending_failed is not complete: the action waits
//   for AI classification to settle the job.
// - Runnable: a gate canceled because a blocking job failed (cancel_on_blocking_job_failure) does
//   not hold the action back, but an action whose gates were all canceled has nothing to run (or
//   nothing that ran) and never fires. Neither does one whose gate jobs were all deleted. With
//   cancel_on_blocking_job_failure = false such a gate becomes ready and counts as runnable.
//
// Event triggers (on_workflow_start, on_workflow_complete, on_worker_*) have no job state; for them
// `trigger_count >= required_triggers` is an armed flag set by `arm_event_actions`.
macro_rules! gate_satisfied {
    () => {
        "CASE a.trigger_type WHEN 'on_jobs_ready' THEN j.status NOT IN (0, 1) \
         ELSE j.status IN (5, 6, 7, 8) END"
    };
}

/// Gates counted in `runnable_count`: past blocked, not canceled.
macro_rules! gate_runnable {
    () => {
        "j.status NOT IN (0, 1, 7)"
    };
}

macro_rules! is_job_gated {
    () => {
        "a.trigger_type IN ('on_jobs_ready', 'on_jobs_complete')"
    };
}

/// How far a job-gated action is from triggering, from its `workflow_action_gate` row `ag`: the
/// unsatisfied gates, plus 1 when none is unsatisfied but the action must not fire: no gate is
/// runnable (all canceled or deleted), or the workflow is canceled, since canceling it makes its
/// running jobs terminal. 0 means triggered. Needs the `workflow_action` row as `a`.
macro_rules! gate_shortfall {
    () => {
        "ag.unsatisfied_count + (ag.unsatisfied_count = 0 AND (ag.runnable_count = 0 \
         OR EXISTS (SELECT 1 FROM workflow w WHERE w.id = a.workflow_id AND w.is_canceled = 1)))"
    };
}

/// True when the action's trigger condition holds now.
macro_rules! action_triggered {
    () => {
        concat!(
            "(CASE WHEN ",
            is_job_gated!(),
            " THEN (SELECT ",
            gate_shortfall!(),
            " = 0 FROM workflow_action_gate ag WHERE ag.action_id = a.id) \
             ELSE a.trigger_count >= a.required_triggers END)"
        )
    };
}

/// Columns for `action_from_row`. A job-gated action has no stored count: its `trigger_count` is
/// `required_triggers - gate_shortfall`, floored at 0. That is the number of satisfied gates only
/// when `required_triggers` equals the gate count, which `create_workflow_action` ensures. It
/// reaches `required_triggers` exactly when `action_triggered!` holds, so clients comparing
/// `trigger_count >= required_triggers` agree with the server.
macro_rules! action_columns {
    () => {
        concat!(
            "a.id, a.workflow_id, a.trigger_type, a.action_type, a.action_config, a.job_ids, \
             CASE WHEN ",
            is_job_gated!(),
            " THEN MAX(a.required_triggers - COALESCE((SELECT ",
            gate_shortfall!(),
            " FROM workflow_action_gate ag WHERE ag.action_id = a.id), a.required_triggers), 0) \
             ELSE a.trigger_count END AS trigger_count, \
             a.required_triggers, a.executed, a.executed_at, a.executed_by, a.persistent, \
             a.is_recovery, a.state, a.error"
        )
    };
}

/// Remove deleted gate jobs from their actions' `job_ids` and `required_triggers`, so an export
/// of the workflow does not carry ids that no longer exist. `deleted_ids` is a SQL query selecting
/// the ids of the jobs being deleted, with `?1` bound to `arg`. Call it in the transaction that
/// deletes the jobs, before the delete (it reads `workflow_action_job`). `required_triggers` stays
/// at least 1 so an action with no gates left never looks triggered.
pub async fn prune_deleted_gates(
    conn: &mut sqlx::SqliteConnection,
    deleted_ids: &'static str,
    arg: i64,
) -> Result<(), ApiError> {
    let sql = format!(
        "UPDATE workflow_action SET \
         job_ids = (SELECT json_group_array(g.value) FROM json_each(workflow_action.job_ids) g \
                    WHERE g.value NOT IN ({deleted_ids})), \
         required_triggers = MAX((SELECT COUNT(*) FROM json_each(workflow_action.job_ids) g \
                                  WHERE g.value NOT IN ({deleted_ids})), 1) \
         WHERE id IN (SELECT action_id FROM workflow_action_job WHERE job_id IN ({deleted_ids}))"
    );
    // deleted_ids is a literal from the caller; job ids are bound.
    sqlx::query(sqlx::AssertSqlSafe(&*sql))
        .bind(arg)
        .execute(&mut *conn)
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to prune deleted gate jobs"))?;
    Ok(())
}

/// Record a job-gated action's gate jobs in `workflow_action_job` and its `workflow_action_gate`
/// counts from their current statuses. Gate ids that do not exist count as
/// unsatisfied, and an action with no gates gets 1, so neither triggers. Call it in the
/// transaction that inserts the action: later status changes are applied by the SQL trigger.
pub async fn link_action_gates(
    conn: &mut sqlx::SqliteConnection,
    action_id: i64,
) -> Result<(), ApiError> {
    sqlx::query(concat!(
        "INSERT OR IGNORE INTO workflow_action_job (action_id, job_id) \
         SELECT a.id, j.id FROM workflow_action a \
         JOIN json_each(a.job_ids) g \
         JOIN job j ON j.id = g.value AND j.workflow_id = a.workflow_id \
         WHERE a.id = ? AND ",
        is_job_gated!()
    ))
    .bind(action_id)
    .execute(&mut *conn)
    .await
    .map_err(|e| database_error_with_msg(e, "Failed to record action gate jobs"))?;
    sqlx::query(concat!(
        "INSERT OR REPLACE INTO workflow_action_gate \
         (action_id, trigger_type, unsatisfied_count, runnable_count) \
         SELECT a.id, a.trigger_type, MAX(\
         COALESCE((SELECT COUNT(DISTINCT g.value) FROM json_each(a.job_ids) g), 0), 1) \
         - (SELECT COUNT(*) FROM workflow_action_job l JOIN job j ON j.id = l.job_id \
            WHERE l.action_id = a.id AND ",
        gate_satisfied!(),
        "), (SELECT COUNT(*) FROM workflow_action_job l JOIN job j ON j.id = l.job_id \
            WHERE l.action_id = a.id AND ",
        gate_runnable!(),
        ") FROM workflow_action a WHERE a.id = ? AND ",
        is_job_gated!()
    ))
    .bind(action_id)
    .execute(&mut *conn)
    .await
    .map_err(|e| database_error_with_msg(e, "Failed to count unsatisfied action gates"))?;
    Ok(())
}

/// `SELECT <action columns> <rest>` as a static string.
macro_rules! concat_select {
    ($rest:literal) => {
        concat!("SELECT ", action_columns!(), " ", $rest)
    };
}

/// Read one action with its derived trigger state.
pub async fn read_action(
    conn: &mut sqlx::SqliteConnection,
    workflow_id: i64,
    action_id: i64,
) -> Result<Option<models::WorkflowActionModel>, ApiError> {
    let row = sqlx::query(concat_select!(
        "FROM workflow_action a WHERE a.id = ? AND a.workflow_id = ?"
    ))
    .bind(action_id)
    .bind(workflow_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| database_error_with_msg(e, "Failed to fetch workflow action"))?;
    row.map(|r| action_from_row(&r))
        .transpose()
        .map_err(ApiError)
}

/// Build a [`models::WorkflowActionModel`] from a `workflow_action` row that selected every column.
fn action_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<models::WorkflowActionModel, String> {
    let action_config_str: String = row.get("action_config");
    let action_config: serde_json::Value = serde_json::from_str(&action_config_str)
        .map_err(|e| format!("Failed to parse action_config: {}", e))?;
    // Deserialize job_ids from JSON string to Vec<i64>
    let job_ids_str: Option<String> = row.get("job_ids");
    let job_ids: Option<Vec<i64>> = job_ids_str.and_then(|s| serde_json::from_str(&s).ok());
    Ok(models::WorkflowActionModel {
        id: Some(row.get("id")),
        workflow_id: row.get("workflow_id"),
        trigger_type: row.get("trigger_type"),
        action_type: row.get("action_type"),
        action_config,
        job_ids,
        trigger_count: row.get("trigger_count"),
        required_triggers: row.get("required_triggers"),
        executed: row.get::<i32, _>("executed") != 0,
        executed_at: row.get("executed_at"),
        executed_by: row.get("executed_by"),
        persistent: row.get::<i32, _>("persistent") != 0,
        is_recovery: row.get::<i32, _>("is_recovery") != 0,
        state: row.get("state"),
        error: row.get("error"),
    })
}

/// Validate action_config based on action_type
fn validate_action_config(
    action_type: &str,
    action_config: &serde_json::Value,
) -> Result<(), String> {
    let config_obj = action_config
        .as_object()
        .ok_or("action_config must be an object")?;

    match action_type {
        "run_commands" => {
            // Only "commands" field is allowed
            if config_obj.len() != 1 || !config_obj.contains_key("commands") {
                return Err(
                    "For action_type 'run_commands', only 'commands' field is allowed".to_string(),
                );
            }

            // Must be an array of strings
            let commands = config_obj
                .get("commands")
                .ok_or("'commands' field is required")?;
            let commands_array = commands.as_array().ok_or("'commands' must be an array")?;

            // Cannot be empty
            if commands_array.is_empty() {
                return Err("'commands' array cannot be empty".to_string());
            }

            // All elements must be strings
            for (i, cmd) in commands_array.iter().enumerate() {
                if !cmd.is_string() {
                    return Err(format!("'commands[{}]' must be a string", i));
                }
            }

            Ok(())
        }
        "schedule_nodes" => {
            let allowed_fields = [
                "scheduler_id",
                "scheduler_type",
                "num_allocations",
                "start_one_worker_per_node",
                "max_parallel_jobs",
            ];

            // Check for unsupported fields
            for key in config_obj.keys() {
                if !allowed_fields.contains(&key.as_str()) {
                    return Err(format!(
                        "Unsupported field '{}' for action_type 'schedule_nodes'. Allowed fields: {}",
                        key,
                        allowed_fields.join(", ")
                    ));
                }
            }

            // Validate field types if present
            if let Some(scheduler_id) = config_obj.get("scheduler_id")
                && !scheduler_id.is_i64()
                && !scheduler_id.is_u64()
            {
                return Err("'scheduler_id' must be an integer".to_string());
            }

            if let Some(scheduler_type) = config_obj.get("scheduler_type")
                && !scheduler_type.is_string()
            {
                return Err("'scheduler_type' must be a string".to_string());
            }

            if let Some(num_allocations) = config_obj.get("num_allocations")
                && !num_allocations.is_i64()
                && !num_allocations.is_u64()
            {
                return Err("'num_allocations' must be an integer".to_string());
            }

            if let Some(start_one_worker_per_node) = config_obj.get("start_one_worker_per_node")
                && !start_one_worker_per_node.is_boolean()
            {
                return Err("'start_one_worker_per_node' must be a boolean".to_string());
            }

            if let Some(max_parallel_jobs) = config_obj.get("max_parallel_jobs")
                && !max_parallel_jobs.is_i64()
                && !max_parallel_jobs.is_u64()
            {
                return Err("'max_parallel_jobs' must be an integer".to_string());
            }

            Ok(())
        }
        _ => {
            // For other action types, we don't validate the config
            Ok(())
        }
    }
}

/// Trait defining workflow action-related API operations
#[async_trait]
pub trait WorkflowActionsApi<C> {
    /// Create a workflow action
    async fn create_workflow_action(
        &self,
        workflow_id: i64,
        body: models::WorkflowActionModel,
        context: &C,
    ) -> Result<CreateWorkflowActionResponse, ApiError>;

    /// Get all workflow actions for a workflow
    async fn get_workflow_actions(
        &self,
        workflow_id: i64,
        context: &C,
    ) -> Result<GetWorkflowActionsResponse, ApiError>;

    /// Get pending (unexecuted) workflow actions for a workflow
    async fn get_pending_actions(
        &self,
        workflow_id: i64,
        trigger_types: Option<Vec<String>>,
        context: &C,
    ) -> Result<GetPendingActionsResponse, ApiError>;

    /// Atomically claim a workflow action for execution
    /// compute_node_id is optional - if None, executed_by will be NULL (used for submission from login nodes)
    async fn claim_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        compute_node_id: Option<i64>,
        context: &C,
    ) -> Result<ClaimActionResponse, ApiError>;

    /// Mark an action suppressed so it is never claimed, without executing it.
    async fn suppress_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        context: &C,
    ) -> Result<SuppressActionResponse, ApiError>;

    /// Record the outcome of a claimed action.
    async fn report_action_result(
        &self,
        workflow_id: i64,
        action_id: i64,
        body: models::WorkflowActionResultRequest,
        context: &C,
    ) -> Result<ReportActionResultResponse, ApiError>;

    /// Re-arm a failed, suppressed, or claimed action so it can be claimed again.
    async fn reset_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        context: &C,
    ) -> Result<ResetActionResponse, ApiError>;

    /// Update action_config for an existing workflow action (partial update)
    async fn update_workflow_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        updates: serde_json::Value,
        context: &C,
    ) -> Result<UpdateWorkflowActionResponse, ApiError>;

    /// Delete a single workflow action
    async fn delete_workflow_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        context: &C,
    ) -> Result<DeleteWorkflowActionResponse, ApiError>;
}

/// Implementation of workflow actions API for the server
#[derive(Clone)]
pub struct WorkflowActionsApiImpl {
    pub context: ApiContext,
}

impl WorkflowActionsApiImpl {
    pub fn new(context: ApiContext) -> Self {
        Self { context }
    }
}

#[async_trait]
impl<C> WorkflowActionsApi<C> for WorkflowActionsApiImpl
where
    C: Has<XSpanIdString> + Send + Sync,
{
    /// Create a workflow action
    async fn create_workflow_action(
        &self,
        workflow_id: i64,
        mut body: models::WorkflowActionModel,
        context: &C,
    ) -> Result<CreateWorkflowActionResponse, ApiError> {
        debug!(
            "create_workflow_action(workflow_id={}) - X-Span-ID: {:?}",
            workflow_id,
            context.get().0.clone()
        );

        // Ensure workflow_id in body matches parameter
        body.workflow_id = workflow_id;

        // Validate action_config based on action_type
        if let Err(validation_error) =
            validate_action_config(&body.action_type, &body.action_config)
        {
            error!("Invalid action_config: {}", validation_error);
            return Ok(
                CreateWorkflowActionResponse::UnprocessableContentErrorResponse(
                    message_error_response(format!("Invalid action_config: {}", validation_error)),
                ),
            );
        }

        // BEGIN IMMEDIATE so a gate job cannot be deleted between the validation below and
        // link_action_gates: a gate without a link row would hold the action back forever.
        let mut tx = begin_immediate(&self.context.pool)
            .await
            .map_err(|e| database_lock_aware_error(e, "Failed to begin transaction"))?;

        // A job-gated action's gates must be distinct, existing jobs in this workflow. A missing,
        // empty or foreign gate list would leave the action unable to fire, and a duplicate would
        // make required_triggers overstate the gate count, so reject them here.
        if body.trigger_type == "on_jobs_ready" || body.trigger_type == "on_jobs_complete" {
            let ids = body.job_ids.as_deref().unwrap_or_default();
            let mut unique = ids.to_vec();
            unique.sort_unstable();
            unique.dedup();
            let msg = if unique.is_empty() {
                Some("job_ids must not be empty for a job-based trigger".to_string())
            } else if unique.len() != ids.len() {
                Some("job_ids must not contain duplicate ids".to_string())
            } else {
                let found: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM job WHERE workflow_id = ? \
                     AND id IN (SELECT value FROM json_each(?))",
                )
                .bind(workflow_id)
                .bind(serde_json::to_string(&unique).expect("serialize job_ids"))
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| database_error_with_msg(e, "Failed to validate job_ids"))?;
                (found != unique.len() as i64).then(|| {
                    format!(
                        "job_ids contains {} id(s) that are not jobs in workflow {}",
                        unique.len() as i64 - found,
                        workflow_id
                    )
                })
            };
            if let Some(msg) = msg {
                error!(
                    "Invalid workflow action for workflow_id={}: {}",
                    workflow_id, msg
                );
                return Ok(
                    CreateWorkflowActionResponse::UnprocessableContentErrorResponse(
                        message_error_response(msg),
                    ),
                );
            }
        }

        // Convert action_config to JSON string for storage
        let action_config_str = body.action_config.to_string();

        // Calculate required_triggers based on trigger type and job_ids
        // Job-based triggers need one per (validated, distinct) gate job; others need 1.
        let required_triggers =
            if body.trigger_type == "on_jobs_ready" || body.trigger_type == "on_jobs_complete" {
                body.job_ids.as_ref().map_or(1, |ids| ids.len() as i64)
            } else {
                1
            };

        // Convert job_ids to JSON array format for database storage
        let job_ids_json: Option<String> = body
            .job_ids
            .as_ref()
            .map(|ids| serde_json::to_string(ids).expect("Failed to serialize job_ids"));

        let result = sqlx::query(
            "INSERT INTO workflow_action (workflow_id, trigger_type, action_type, action_config, job_ids, trigger_count, required_triggers, executed, persistent, is_recovery)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(body.workflow_id)
        .bind(&body.trigger_type)
        .bind(&body.action_type)
        .bind(&action_config_str)
        .bind(job_ids_json.as_ref())
        .bind(body.trigger_count)
        .bind(required_triggers)
        .bind(if body.executed { 1 } else { 0 })
        .bind(if body.persistent { 1 } else { 0 })
        .bind(if body.is_recovery { 1 } else { 0 })
        .execute(&mut *tx)
        .await;

        match result {
            Ok(result) => {
                let id = result.last_insert_rowid();
                link_action_gates(&mut tx, id).await?;
                let action = read_action(&mut tx, workflow_id, id)
                    .await?
                    .ok_or_else(|| ApiError(format!("Created action {} not found", id)))?;
                tx.commit()
                    .await
                    .map_err(|e| database_error_with_msg(e, "Failed to commit workflow action"))?;
                debug!("Created workflow action with id={}", id);

                Ok(CreateWorkflowActionResponse::SuccessfulResponse(action))
            }
            Err(e) => {
                error!("Failed to create workflow action: {}", e);
                Ok(CreateWorkflowActionResponse::DefaultErrorResponse(
                    message_error_response(format!("Failed to create workflow action: {}", e)),
                ))
            }
        }
    }

    /// Get all workflow actions for a workflow
    async fn get_workflow_actions(
        &self,
        workflow_id: i64,
        context: &C,
    ) -> Result<GetWorkflowActionsResponse, ApiError> {
        debug!(
            "get_workflow_actions(workflow_id={}) - X-Span-ID: {:?}",
            workflow_id,
            context.get().0.clone()
        );

        let rows = sqlx::query(concat_select!(
            "FROM workflow_action a WHERE a.workflow_id = ? ORDER BY a.id"
        ))
        .bind(workflow_id)
        .fetch_all(self.context.pool.as_ref())
        .await;

        match rows {
            Ok(rows) => {
                let actions: Result<Vec<models::WorkflowActionModel>, String> =
                    rows.into_iter().map(|row| action_from_row(&row)).collect();

                match actions {
                    Ok(actions) => Ok(GetWorkflowActionsResponse::SuccessfulResponse(actions)),
                    Err(e) => {
                        error!("Failed to parse workflow actions: {}", e);
                        Ok(GetWorkflowActionsResponse::DefaultErrorResponse(
                            message_error_response(format!(
                                "Failed to parse workflow actions: {}",
                                e
                            )),
                        ))
                    }
                }
            }
            Err(e) => {
                error!("Failed to get workflow actions: {}", e);
                Ok(GetWorkflowActionsResponse::DefaultErrorResponse(
                    message_error_response(format!("Failed to get workflow actions: {}", e)),
                ))
            }
        }
    }

    /// Get pending (unexecuted) workflow actions for a workflow
    async fn get_pending_actions(
        &self,
        workflow_id: i64,
        trigger_types: Option<Vec<String>>,
        context: &C,
    ) -> Result<GetPendingActionsResponse, ApiError> {
        debug!(
            "get_pending_actions(workflow_id={}, trigger_types={:?}) - X-Span-ID: {:?}",
            workflow_id,
            trigger_types,
            context.get().0.clone()
        );

        let pending_sql = concat!(
            "SELECT ",
            action_columns!(),
            " FROM workflow_action a WHERE a.workflow_id = ? AND a.executed = 0 AND ",
            action_triggered!()
        );
        let rows = match trigger_types {
            Some(ref types) if types.is_empty() => Ok(Vec::new()),
            Some(ref types) => {
                let placeholders = types.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
                let query_str = format!(
                    "{} AND a.trigger_type IN ({}) ORDER BY a.id",
                    pending_sql, placeholders
                );
                let mut query = sqlx::query(sqlx::AssertSqlSafe(&*query_str)).bind(workflow_id);
                for trigger_type in types {
                    query = query.bind(trigger_type);
                }
                query.fetch_all(self.context.pool.as_ref()).await
            }
            None => {
                let query_str = format!("{} ORDER BY a.id", pending_sql);
                sqlx::query(sqlx::AssertSqlSafe(&*query_str))
                    .bind(workflow_id)
                    .fetch_all(self.context.pool.as_ref())
                    .await
            }
        };

        match rows {
            Ok(rows) => {
                let actions: Result<Vec<models::WorkflowActionModel>, String> =
                    rows.into_iter().map(|row| action_from_row(&row)).collect();

                match actions {
                    Ok(actions) => Ok(GetPendingActionsResponse::SuccessfulResponse(actions)),
                    Err(e) => {
                        error!("Failed to parse pending actions: {}", e);
                        Ok(GetPendingActionsResponse::DefaultErrorResponse(
                            message_error_response(format!(
                                "Failed to parse pending actions: {}",
                                e
                            )),
                        ))
                    }
                }
            }
            Err(e) => {
                error!("Failed to get pending actions: {}", e);
                Ok(GetPendingActionsResponse::DefaultErrorResponse(
                    message_error_response(format!("Failed to get pending actions: {}", e)),
                ))
            }
        }
    }

    /// Atomically claim a workflow action for execution
    async fn claim_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        compute_node_id: Option<i64>,
        context: &C,
    ) -> Result<ClaimActionResponse, ApiError> {
        debug!(
            "claim_action(workflow_id={}, action_id={}, compute_node_id={:?}) - X-Span-ID: {:?}",
            workflow_id,
            action_id,
            compute_node_id,
            context.get().0.clone()
        );

        // Verify action exists and belongs to this workflow
        let action_check = sqlx::query(
            "SELECT workflow_id, executed, persistent, state FROM workflow_action WHERE id = ?",
        )
        .bind(action_id)
        .fetch_optional(self.context.pool.as_ref())
        .await;

        let is_persistent = match action_check {
            Ok(Some(record)) => {
                let workflow_id_col: i64 = record.get("workflow_id");
                let executed_col: i32 = record.get("executed");
                let persistent_col: i32 = record.get("persistent");
                let state_col: Option<String> = record.get("state");

                if workflow_id_col != workflow_id {
                    return Ok(ClaimActionResponse::NotFoundErrorResponse(
                        message_error_response(format!(
                            "Action {} does not belong to workflow {}",
                            action_id, workflow_id
                        )),
                    ));
                }
                // A persistent action keeps executed = 0 across claims, so executed = 1 means it
                // was suppressed; a non-persistent one was claimed or suppressed.
                if executed_col != 0 {
                    return Ok(ClaimActionResponse::ConflictResponse(claim_conflict(
                        action_id,
                        state_col.as_deref(),
                    )));
                }
                persistent_col != 0
            }
            Ok(None) => {
                return Ok(ClaimActionResponse::NotFoundErrorResponse(
                    resource_not_found_response("Action", action_id),
                ));
            }
            Err(e) => {
                return Err(database_error_with_msg(
                    e,
                    "Failed to check workflow action",
                ));
            }
        };

        // Atomically claim the action
        let now = chrono::Utc::now().to_rfc3339();

        // For persistent actions, don't mark as executed so other workers can claim it
        // For non-persistent actions, mark as executed
        // Both statements require executed = 0, so a concurrent suppress wins or loses atomically.
        // They do not re-check the trigger: clients before HTTP API 1.1.0 suppress an action by
        // claiming it before it fires (`slurm regenerate`, `recover`, `submit`), and must still be
        // able to.
        let result = if is_persistent {
            // For persistent actions, record the claim but keep executed=0 so other workers can
            // claim it. state/error hold the latest claim's outcome.
            // Note: This simple implementation doesn't track which compute nodes have claimed it
            // A more robust implementation would use a separate workflow_action_claims table
            sqlx::query(
                "UPDATE workflow_action \
                 SET executed_at = ?, state = 'claimed', error = NULL \
                 WHERE id = ? AND executed = 0",
            )
            .bind(&now)
            .bind(action_id)
            .execute(self.context.pool.as_ref())
            .await
        } else {
            sqlx::query(
                "UPDATE workflow_action \
                 SET executed = 1, executed_at = ?, executed_by = ?, state = 'claimed', \
                     error = NULL \
                 WHERE id = ? AND executed = 0",
            )
            .bind(&now)
            .bind(compute_node_id)
            .bind(action_id)
            .execute(self.context.pool.as_ref())
            .await
        };

        match result {
            Ok(result) => {
                let claimed = result.rows_affected() > 0;
                if claimed {
                    info!(
                        "Successfully claimed action {} for compute node {:?} (persistent={})",
                        action_id, compute_node_id, is_persistent
                    );
                    let response = serde_json::json!({"claimed": true, "action_id": action_id});
                    Ok(ClaimActionResponse::SuccessfulResponse(response))
                } else {
                    // Claimed or suppressed between the check above and the update.
                    let state = self
                        .fetch_action(workflow_id, action_id)
                        .await?
                        .and_then(|a| a.state);
                    Ok(ClaimActionResponse::ConflictResponse(claim_conflict(
                        action_id,
                        state.as_deref(),
                    )))
                }
            }
            Err(e) => {
                error!("Failed to claim action: {}", e);
                Ok(ClaimActionResponse::DefaultErrorResponse(
                    message_error_response(format!("Failed to claim action: {}", e)),
                ))
            }
        }
    }

    /// Mark an action suppressed (`executed = 1, state = suppressed`). Idempotent. A persistent
    /// action can be suppressed in any state, since a claim never consumes it; a non-persistent one
    /// only while unclaimed.
    async fn suppress_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        context: &C,
    ) -> Result<SuppressActionResponse, ApiError> {
        debug!(
            "suppress_action(workflow_id={}, action_id={}) - X-Span-ID: {:?}",
            workflow_id,
            action_id,
            context.get().0.clone()
        );
        let result = sqlx::query(
            "UPDATE workflow_action SET executed = 1, state = 'suppressed', error = NULL
             WHERE id = ? AND workflow_id = ?
             AND (persistent = 1 OR executed = 0 OR state = 'suppressed')",
        )
        .bind(action_id)
        .bind(workflow_id)
        .execute(self.context.pool.as_ref())
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to suppress workflow action"))?;
        let Some(action) = self.fetch_action(workflow_id, action_id).await? else {
            return Ok(SuppressActionResponse::NotFoundErrorResponse(
                resource_not_found_response("Action", action_id),
            ));
        };
        if result.rows_affected() == 0 {
            return Ok(SuppressActionResponse::ConflictResponse(
                message_error_response(format!(
                    "Action {} cannot be suppressed: it is already {}",
                    action_id,
                    action.state.as_deref().unwrap_or("claimed")
                )),
            ));
        }
        info!(
            "Suppressed workflow action workflow_id={} action_id={}",
            workflow_id, action_id
        );
        Ok(SuppressActionResponse::SuccessfulResponse(action))
    }

    /// Record a claimed action's outcome: `succeeded`, or `failed` with an error. For persistent
    /// actions this is the latest outcome. Rejected unless the action has been claimed.
    async fn report_action_result(
        &self,
        workflow_id: i64,
        action_id: i64,
        body: models::WorkflowActionResultRequest,
        context: &C,
    ) -> Result<ReportActionResultResponse, ApiError> {
        debug!(
            "report_action_result(workflow_id={}, action_id={}, success={}) - X-Span-ID: {:?}",
            workflow_id,
            action_id,
            body.success,
            context.get().0.clone()
        );
        if body.success && body.error.is_some() {
            return Ok(
                ReportActionResultResponse::UnprocessableContentErrorResponse(
                    message_error_response(
                        "error is only allowed when success is false".to_string(),
                    ),
                ),
            );
        }
        let state = if body.success { "succeeded" } else { "failed" };
        let result = sqlx::query(
            "UPDATE workflow_action SET state = ?, error = ?
             WHERE id = ? AND workflow_id = ? AND state IN ('claimed', 'succeeded', 'failed')",
        )
        .bind(state)
        .bind(&body.error)
        .bind(action_id)
        .bind(workflow_id)
        .execute(self.context.pool.as_ref())
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to record workflow action result"))?;
        let Some(action) = self.fetch_action(workflow_id, action_id).await? else {
            return Ok(ReportActionResultResponse::NotFoundErrorResponse(
                resource_not_found_response("Action", action_id),
            ));
        };
        if result.rows_affected() == 0 {
            return Ok(ReportActionResultResponse::ConflictResponse(
                message_error_response(format!(
                    "Action {} has no claim to report a result for (state: {})",
                    action_id,
                    action.state.as_deref().unwrap_or("none")
                )),
            ));
        }
        if body.success {
            info!(
                "Action succeeded workflow_id={} action_id={}",
                workflow_id, action_id
            );
        } else {
            warn!(
                "Action failed workflow_id={} action_id={} error={}",
                workflow_id,
                action_id,
                body.error.as_deref().unwrap_or("")
            );
        }
        Ok(ReportActionResultResponse::SuccessfulResponse(action))
    }

    /// Re-arm an action: clear `executed`, `state`, `error`, and the claim record so it can be
    /// claimed again. Rejected for a succeeded action; a no-op for one that was never claimed.
    async fn reset_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        context: &C,
    ) -> Result<ResetActionResponse, ApiError> {
        debug!(
            "reset_action(workflow_id={}, action_id={}) - X-Span-ID: {:?}",
            workflow_id,
            action_id,
            context.get().0.clone()
        );
        let result = sqlx::query(
            "UPDATE workflow_action
             SET executed = 0, executed_at = NULL, executed_by = NULL, state = NULL, error = NULL
             WHERE id = ? AND workflow_id = ? AND (state IS NULL OR state != 'succeeded')",
        )
        .bind(action_id)
        .bind(workflow_id)
        .execute(self.context.pool.as_ref())
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to reset workflow action"))?;
        let Some(action) = self.fetch_action(workflow_id, action_id).await? else {
            return Ok(ResetActionResponse::NotFoundErrorResponse(
                resource_not_found_response("Action", action_id),
            ));
        };
        if result.rows_affected() == 0 {
            return Ok(ResetActionResponse::ConflictResponse(
                message_error_response(format!(
                    "Action {} already succeeded and cannot be reset",
                    action_id
                )),
            ));
        }
        info!(
            "Reset workflow action workflow_id={} action_id={}",
            workflow_id, action_id
        );
        Ok(ResetActionResponse::SuccessfulResponse(action))
    }

    /// Update action_config for an existing workflow action (partial update)
    async fn update_workflow_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        updates: serde_json::Value,
        context: &C,
    ) -> Result<UpdateWorkflowActionResponse, ApiError> {
        debug!(
            "update_workflow_action(workflow_id={}, action_id={}) - X-Span-ID: {:?}",
            workflow_id,
            action_id,
            context.get().0.clone()
        );

        // Build merge map for the partial update
        let update_map = match updates.as_object() {
            Some(map) => map.clone(),
            None => {
                return Ok(
                    UpdateWorkflowActionResponse::UnprocessableContentErrorResponse(
                        message_error_response("updates body must be a JSON object".to_string()),
                    ),
                );
            }
        };

        if update_map.is_empty() {
            return Ok(
                UpdateWorkflowActionResponse::UnprocessableContentErrorResponse(
                    message_error_response("updates body has no fields to merge".to_string()),
                ),
            );
        }

        // Fetch the existing action (the full row so we can return the updated model
        // without an extra round trip).
        let existing = sqlx::query(concat_select!(
            "FROM workflow_action a WHERE a.id = ? AND a.workflow_id = ?"
        ))
        .bind(action_id)
        .bind(workflow_id)
        .fetch_optional(self.context.pool.as_ref())
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to fetch workflow action"))?;

        let row = match existing {
            Some(row) => row,
            None => {
                return Ok(UpdateWorkflowActionResponse::NotFoundErrorResponse(
                    resource_not_found_response("Action", action_id),
                ));
            }
        };

        let action_type: String = row.get("action_type");
        let existing_config_str: String = row.get("action_config");
        // A malformed/non-object stored config is server-side data corruption, not a
        // client request problem -- fail loudly with a 500 (and log) rather than
        // silently treating it as an empty object, which would drop every existing
        // field on the merge.
        let mut merged: serde_json::Value = match serde_json::from_str(&existing_config_str) {
            Ok(value) => value,
            Err(e) => {
                error!(
                    "stored action_config is not valid JSON for workflow_id={} action_id={}: {}",
                    workflow_id, action_id, e
                );
                return Ok(UpdateWorkflowActionResponse::DefaultErrorResponse(
                    message_error_response("stored action_config is not valid JSON".to_string()),
                ));
            }
        };

        // Merge update fields on top of existing config
        match merged.as_object_mut() {
            Some(existing_obj) => {
                for (key, value) in update_map {
                    existing_obj.insert(key, value);
                }
            }
            None => {
                error!(
                    "stored action_config is not a JSON object for workflow_id={} action_id={}",
                    workflow_id, action_id
                );
                return Ok(UpdateWorkflowActionResponse::DefaultErrorResponse(
                    message_error_response("stored action_config is not a JSON object".to_string()),
                ));
            }
        }

        // Validate the merged config against the action_type
        if let Err(validation_error) = validate_action_config(&action_type, &merged) {
            return Ok(
                UpdateWorkflowActionResponse::UnprocessableContentErrorResponse(
                    message_error_response(format!("Invalid action_config: {}", validation_error)),
                ),
            );
        }

        // Persist the updated config
        let merged_str = merged.to_string();
        if let Err(e) = sqlx::query(
            "UPDATE workflow_action SET action_config = ? WHERE id = ? AND workflow_id = ?",
        )
        .bind(&merged_str)
        .bind(action_id)
        .bind(workflow_id)
        .execute(self.context.pool.as_ref())
        .await
        {
            error!("Failed to update workflow action: {}", e);
            return Ok(UpdateWorkflowActionResponse::DefaultErrorResponse(
                message_error_response(format!("Failed to update workflow action: {}", e)),
            ));
        }

        // Build the updated model from the row we already have plus the merged config.
        let mut updated = match action_from_row(&row) {
            Ok(action) => action,
            Err(e) => {
                return Ok(UpdateWorkflowActionResponse::DefaultErrorResponse(
                    message_error_response(e),
                ));
            }
        };
        updated.action_config = merged;

        Ok(UpdateWorkflowActionResponse::SuccessfulResponse(updated))
    }

    /// Delete a single workflow action
    async fn delete_workflow_action(
        &self,
        workflow_id: i64,
        action_id: i64,
        context: &C,
    ) -> Result<DeleteWorkflowActionResponse, ApiError> {
        debug!(
            "delete_workflow_action(workflow_id={}, action_id={}) - X-Span-ID: {:?}",
            workflow_id,
            action_id,
            context.get().0.clone()
        );

        // Scope the delete to the workflow so an action_id from another workflow
        // cannot be removed (and so a mismatch reports not-found rather than 0 rows).
        let result =
            match sqlx::query("DELETE FROM workflow_action WHERE id = ? AND workflow_id = ?")
                .bind(action_id)
                .bind(workflow_id)
                .execute(self.context.pool.as_ref())
                .await
            {
                Ok(result) => result,
                Err(e) => {
                    return Err(database_error_with_msg(
                        e,
                        "Failed to delete workflow action",
                    ));
                }
            };

        if result.rows_affected() == 0 {
            return Ok(DeleteWorkflowActionResponse::NotFoundErrorResponse(
                resource_not_found_response("Action", action_id),
            ));
        }

        info!(
            "Deleted workflow action workflow_id={} action_id={}",
            workflow_id, action_id
        );
        Ok(DeleteWorkflowActionResponse::SuccessfulResponse(
            serde_json::json!({"message": "Workflow action deleted successfully"}),
        ))
    }
}

/// 409 body for a claim that lost: the action is already claimed, finished, or suppressed.
fn claim_conflict(action_id: i64, state: Option<&str>) -> models::ErrorResponse {
    let state = state.unwrap_or("claimed");
    models::ErrorResponse::new(serde_json::json!({
        "message": format!("Action {} already {}", action_id, state),
        "claimed": false,
        "state": state,
    }))
}

/// Helper methods for workflow actions (not part of the trait)
impl WorkflowActionsApiImpl {
    /// Fetch one action of a workflow, or None if it does not exist in that workflow.
    async fn fetch_action(
        &self,
        workflow_id: i64,
        action_id: i64,
    ) -> Result<Option<models::WorkflowActionModel>, ApiError> {
        let mut conn = self
            .context
            .pool
            .acquire()
            .await
            .map_err(|e| database_error_with_msg(e, "Failed to acquire connection"))?;
        read_action(&mut conn, workflow_id, action_id).await
    }

    /// Arm this workflow's actions of an event trigger type (`on_workflow_start`,
    /// `on_workflow_complete`, `on_worker_start`, `on_worker_complete`) by setting
    /// `trigger_count = required_triggers`. Idempotent, so two callers observing the same event
    /// (e.g. both completion paths seeing the workflow complete) cannot double count. Job-gated
    /// triggers are not armed here: they are evaluated from job state when actions are read.
    pub async fn arm_event_actions(
        &self,
        workflow_id: i64,
        trigger_type: &str,
    ) -> Result<(), ApiError> {
        let result = sqlx::query(
            "UPDATE workflow_action SET trigger_count = required_triggers \
             WHERE workflow_id = ? AND trigger_type = ? AND trigger_count < required_triggers",
        )
        .bind(workflow_id)
        .bind(trigger_type)
        .execute(self.context.pool.as_ref())
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to arm workflow actions"))?;
        if result.rows_affected() > 0 {
            info!(
                "Armed {} {} action(s) workflow_id={}",
                result.rows_affected(),
                trigger_type,
                workflow_id
            );
        }
        Ok(())
    }

    /// Reset workflow actions for reinitialization, inside the initialize transaction.
    ///
    /// First deletes any recovery actions (created by `torc slurm regenerate`), then, for each
    /// remaining action, clears the event-trigger armed flag (`trigger_count = 0`; the last
    /// statement here arms `on_workflow_start` / `on_worker_*` again) and decides whether to **re-arm** it (clear
    /// `executed`/`state` so it can fire again in the new run) or **keep** its `executed`/`state`
    /// (including `suppressed`). A never-fired action keeps `executed = 0` either way.
    ///
    /// Per trigger:
    ///
    /// - `on_jobs_ready` / `on_jobs_complete` → **re-arm iff this initialize reset at least one of
    ///   the action's gate jobs** (`reset_gate_job_ids`, computed by the caller with
    ///   [`reset_gate_job_ids`]: gates the initialize touched that end `Ready` or `Blocked`, i.e.
    ///   jobs that will become ready again in the new run). Gates left untouched — still complete, still `Ready`
    ///   from before — mean the event is not recurring, and re-firing would duplicate its
    ///   side effect (a second allocation, a re-run command). This holds for a full initialize too:
    ///   `torc workflows init` resets every job first, so every gate shows up as reset.
    /// - `on_workflow_start` → **keep** on a partial reinitialize (`only_uninitialized = true`): a
    ///   reinitialize is not a new start. A full initialize re-arms it.
    /// - `on_workflow_complete`, `on_worker_start`, `on_worker_complete` → **re-arm**; they recur
    ///   every run.
    pub async fn reset_actions_for_reinitialize(
        &self,
        conn: &mut sqlx::SqliteConnection,
        workflow_id: i64,
        only_uninitialized: bool,
        reset_gate_job_ids: &HashSet<i64>,
    ) -> Result<(), ApiError> {
        debug!(
            "reset_actions_for_reinitialize(workflow_id={}, only_uninitialized={}, reset_gates={})",
            workflow_id,
            only_uninitialized,
            reset_gate_job_ids.len()
        );

        let deleted =
            sqlx::query("DELETE FROM workflow_action WHERE workflow_id = ? AND is_recovery = 1")
                .bind(workflow_id)
                .execute(&mut *conn)
                .await
                .map_err(|e| database_error_with_msg(e, "Failed to delete recovery actions"))?
                .rows_affected();
        if deleted > 0 {
            info!(
                "Deleted {} recovery action(s) for workflow_id={}",
                deleted, workflow_id
            );
        }

        let actions = sqlx::query(
            "SELECT id, trigger_type, action_type, job_ids FROM workflow_action WHERE workflow_id = ?",
        )
        .bind(workflow_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to fetch workflow actions"))?;

        for action_row in actions {
            let action_id: i64 = action_row.get("id");
            let trigger_type: String = action_row.get("trigger_type");
            let action_type: String = action_row.get("action_type");
            let job_ids_str: Option<String> = action_row.get("job_ids");

            let is_job_gated =
                matches!(trigger_type.as_str(), "on_jobs_ready" | "on_jobs_complete");
            let job_ids: Vec<i64> = match job_ids_str.as_deref() {
                Some(s) if is_job_gated => serde_json::from_str(s).unwrap_or_else(|e| {
                    error!(
                        "Failed to parse job_ids JSON '{}' for action {}: {}",
                        s, action_id, e
                    );
                    vec![]
                }),
                _ => vec![],
            };

            let keep_executed = match trigger_type.as_str() {
                "on_workflow_start" => only_uninitialized,
                "on_jobs_ready" | "on_jobs_complete" => {
                    !job_ids.is_empty() && !job_ids.iter().any(|id| reset_gate_job_ids.contains(id))
                }
                _ => false,
            };

            let query = if keep_executed {
                sqlx::query("UPDATE workflow_action SET trigger_count = 0 WHERE id = ?")
            } else {
                sqlx::query(
                    "UPDATE workflow_action SET executed = 0, executed_at = NULL, executed_by = NULL, \
                     state = NULL, error = NULL, trigger_count = 0 WHERE id = ?",
                )
            };
            query
                .bind(action_id)
                .execute(&mut *conn)
                .await
                .map_err(|e| {
                    database_error_with_msg(
                        e,
                        "Failed to update workflow action during reinitialize",
                    )
                })?;
            debug!(
                "Reinit workflow_id={} action_id={} (trigger_type={}, action_type={}): \
                 kept_executed={}",
                workflow_id, action_id, trigger_type, action_type, keep_executed
            );
        }

        // The workflow has started and workers may start now: arm those event triggers here, in
        // the initialize transaction, so an initialize that commits always leaves them armed.
        sqlx::query(
            "UPDATE workflow_action SET trigger_count = required_triggers \
             WHERE workflow_id = ? \
             AND trigger_type IN ('on_workflow_start', 'on_worker_start', 'on_worker_complete')",
        )
        .bind(workflow_id)
        .execute(&mut *conn)
        .await
        .map_err(|e| database_error_with_msg(e, "Failed to arm workflow actions"))?;

        Ok(())
    }
}

/// Current status of every gate job of this workflow's job-gated actions, keyed by job id.
/// `initialize_jobs` reads this before and during its status changes to work out which gates the
/// initialize reset.
pub async fn gate_job_statuses(
    conn: &mut sqlx::SqliteConnection,
    workflow_id: i64,
) -> Result<HashMap<i64, i64>, ApiError> {
    let rows = sqlx::query_as::<_, (i64, i64)>(
        "SELECT DISTINCT j.id, j.status FROM workflow_action a \
         JOIN workflow_action_job l ON l.action_id = a.id \
         JOIN job j ON j.id = l.job_id \
         WHERE a.workflow_id = ?",
    )
    .bind(workflow_id)
    .fetch_all(conn)
    .await
    .map_err(|e| database_error_with_msg(e, "Failed to read action gate jobs"))?;
    Ok(rows.into_iter().collect())
}

/// Gate jobs this initialize reset: they end `Ready` or `Blocked` (they will become ready in the
/// new run) and either the uninitialize step touched them (`uninitialized_mid`: gates that were
/// `Uninitialized` after it, which includes transitive descendants of reset jobs) or their status
/// changed (`before` vs `after`, e.g. a `Ready` gate pushed back to `Blocked`, or a running gate
/// swept back to `Ready`). An untouched gate, whatever its status, is not reset.
pub fn reset_gate_job_ids(
    before: &HashMap<i64, i64>,
    uninitialized_mid: &HashSet<i64>,
    after: &HashMap<i64, i64>,
) -> HashSet<i64> {
    let runnable = [
        JobStatus::Ready.to_int() as i64,
        JobStatus::Blocked.to_int() as i64,
    ];
    after
        .iter()
        .filter(|(id, status)| {
            runnable.contains(status)
                && (uninitialized_mid.contains(id) || before.get(id) != Some(status))
        })
        .map(|(id, _)| *id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The trigger SQL hard-codes job status ints; fail if `JobStatus` renumbers them.
    #[test]
    fn test_status_ints_match_sql() {
        let ints = [
            (JobStatus::Uninitialized, 0),
            (JobStatus::Blocked, 1),
            (JobStatus::Completed, 5),
            (JobStatus::Failed, 6),
            (JobStatus::Canceled, 7),
            (JobStatus::Terminated, 8),
        ];
        for (status, n) in ints {
            assert_eq!(status.to_int(), n, "{status:?}");
        }
        assert!(gate_satisfied!().contains("NOT IN (0, 1)"));
        assert!(gate_satisfied!().contains("IN (5, 6, 7, 8)"));
        // The SQL trigger that maintains unsatisfied_count must use the same status sets.
        let migration = include_str!(
            "../../../torc-server/migrations/20261130000000_on_jobs_complete_runnable_gates.up.sql"
        );
        assert!(migration.contains("NEW.status IN (0, 1)"));
        assert!(migration.contains("NEW.status NOT IN (5, 6, 7, 8)"));
        assert!(gate_runnable!().contains("NOT IN (0, 1, 7)"));
        assert!(migration.contains("NEW.status NOT IN (0, 1, 7)"));
        assert!(migration.contains("OLD.status NOT IN (0, 1, 7)"));
    }
}
