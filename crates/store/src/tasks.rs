//! Scheduled-task persistence.
//!
//! Ports the storage half of `src/task_scheduler.py` and its create/update
//! routes onto the `scheduled_tasks` table from the baseline schema. The
//! scheduling *decisions* live in `odysseus-services::tasks`; this module only
//! writes rows and answers owner-scoped queries.
//!
//! # Ownership is enforced here, not trusted from the caller
//!
//! Every operation takes `owner: Option<&str>`. `None` is the documented
//! single-user mode (auth disabled, loopback bypass, unconfigured first run):
//! no filter is applied. `Some(user)` is strict — a row with a different
//! owner, including a NULL/empty (shared) owner, is reported as
//! [`TaskError::NotFound`]. A distinct "forbidden" would confirm the row
//! exists, which is the existence oracle `AGENTS.md` §7 forbids.
//!
//! # Synchronous, with IO left to the caller
//!
//! Everything here is a plain `&Connection` operation. Async callers must go
//! through [`crate::blocking::with_conn`] so a SQLite connection never lives
//! across an `await` (D11). No function starts a thread, starts a loop or
//! reads the wall clock: the caller supplies `now_secs` for timestamps and
//! `next_run` as already-computed text.

use {
    rusqlite::{
        Connection, OptionalExtension, Row, params, params_from_iter, types::Value as SqlValue,
    },
    thiserror::Error,
};

use crate::{StoreError, datetime};

/// A persisted task, with every column of the `scheduled_tasks` table.
///
/// Timestamp fields hold the raw text SQLAlchemy writes
/// (`YYYY-MM-DD HH:MM:SS.ffffff`); they are opaque here so a row written by
/// Python round-trips unchanged.
#[derive(Debug, Clone)]
pub struct Task {
    /// Primary key (a UUID v4 string).
    pub id: String,
    /// The account that owns the row. `None` is a shared/legacy row.
    pub owner: Option<String>,
    /// Display name.
    pub name: String,
    /// LLM prompt, for `llm` and `research` tasks.
    pub prompt: Option<String>,
    /// `llm`, `action` or `research`.
    pub task_type: String,
    /// Built-in action name, for `action` tasks.
    pub action: Option<String>,
    /// `once`, `daily`, `weekly`, `monthly`, `cron` or `NULL`.
    pub schedule: Option<String>,
    /// `HH:MM` wall-clock time.
    pub scheduled_time: Option<String>,
    /// Day of week (0 = Monday) or day of month.
    pub scheduled_day: Option<i64>,
    /// Exact one-off instant, in SQLAlchemy timestamp text.
    pub scheduled_date: Option<String>,
    /// `schedule`, `event` or `webhook`.
    pub trigger_type: String,
    /// Event name, for event-triggered tasks.
    pub trigger_event: Option<String>,
    /// Fire every N matching events.
    pub trigger_count: Option<i64>,
    /// Events seen so far toward `trigger_count`.
    pub trigger_counter: i64,
    /// Next scheduled instant, in SQLAlchemy timestamp text.
    pub next_run: Option<String>,
    /// Last execution instant.
    pub last_run: Option<String>,
    /// `active`, `paused` or `completed`.
    pub status: String,
    /// Where a run's output is delivered.
    pub output_target: String,
    /// Chat session that receives output.
    pub session_id: Option<String>,
    /// Model override.
    pub model: Option<String>,
    /// Endpoint override.
    pub endpoint_url: Option<String>,
    /// Number of completed runs.
    pub run_count: i64,
    /// Five-field cron expression.
    pub cron_expression: Option<String>,
    /// Task fired after this one in a chain.
    pub then_task_id: Option<String>,
    /// Secret URL token for webhook-triggered tasks.
    pub webhook_token: Option<String>,
    /// Crew member whose timezone the schedule uses.
    pub crew_member_id: Option<String>,
    /// Retained for schema compatibility (no foreign key in Python).
    pub character_id: Option<String>,
    /// Maximum agent-loop steps; `None` means unlimited.
    pub max_steps: Option<i64>,
    /// Whether results are emailed to the character address.
    pub email_results: bool,
    /// Whether a completion raises a browser notification.
    pub notifications_enabled: bool,
    /// Creation timestamp.
    pub created_at: Option<String>,
    /// Last-update timestamp.
    pub updated_at: Option<String>,
}

/// Values supplied when creating a task.
///
/// Defaults mirror the Python `TaskCreate` model and ORM: `llm`, `schedule`
/// trigger, `session` output, `email_results = true`, and no counter values.
#[derive(Debug, Clone, Default)]
pub struct NewTask {
    /// Display name; the web layer generates one when it is blank.
    pub name: String,
    /// LLM/research prompt.
    pub prompt: Option<String>,
    /// `llm`, `action` or `research` (empty means `llm`).
    pub task_type: String,
    /// Built-in action name.
    pub action: Option<String>,
    /// Schedule kind; empty means unscheduled.
    pub schedule: String,
    /// `HH:MM` wall-clock time.
    pub scheduled_time: Option<String>,
    /// Day of week (0 = Monday) or day of month.
    pub scheduled_day: Option<i64>,
    /// Exact one-off instant, in SQLAlchemy timestamp text.
    pub scheduled_date: Option<String>,
    /// `schedule`, `event` or `webhook` (empty means `schedule`).
    pub trigger_type: String,
    /// Event name.
    pub trigger_event: Option<String>,
    /// Fire every N matching events.
    pub trigger_count: Option<i64>,
    /// Already-computed next run, in SQLAlchemy timestamp text.
    pub next_run: Option<String>,
    /// Output target (empty means `session`).
    pub output_target: String,
    /// Chat session receiving output.
    pub session_id: Option<String>,
    /// Model override.
    pub model: Option<String>,
    /// Endpoint override.
    pub endpoint_url: Option<String>,
    /// Five-field cron expression.
    pub cron_expression: Option<String>,
    /// Chained task id, already ownership-checked by the caller.
    pub then_task_id: Option<String>,
    /// Webhook secret; minted by the caller with a CSPRNG.
    pub webhook_token: Option<String>,
    /// Linked crew member.
    pub crew_member_id: Option<String>,
    /// Retained character id.
    pub character_id: Option<String>,
    /// Maximum agent-loop steps.
    pub max_steps: Option<i64>,
    /// Email results to the character address (`true` when omitted).
    pub email_results: Option<bool>,
    /// Browser completion notification (default depends on task type).
    pub notifications_enabled: Option<bool>,
}

/// Fields accepted when updating a task.
///
/// `None` means "leave this column alone", matching the Python route's
/// `if body.x is not None` guards.
#[derive(Debug, Clone, Default)]
pub struct TaskPatch {
    /// New display name.
    pub name: Option<String>,
    /// New prompt.
    pub prompt: Option<String>,
    /// New task type.
    pub task_type: Option<String>,
    /// New action name.
    pub action: Option<String>,
    /// New schedule kind.
    pub schedule: Option<String>,
    /// New `HH:MM` time.
    pub scheduled_time: Option<String>,
    /// New weekday/day-of-month.
    pub scheduled_day: Option<i64>,
    /// New one-off instant.
    pub scheduled_date: Option<String>,
    /// New trigger type.
    pub trigger_type: Option<String>,
    /// New event name.
    pub trigger_event: Option<String>,
    /// New trigger count.
    pub trigger_count: Option<i64>,
    /// Reset the event counter.
    pub trigger_counter: Option<i64>,
    /// New next run.
    pub next_run: Option<String>,
    /// New last-run value.
    pub last_run: Option<String>,
    /// New status.
    pub status: Option<String>,
    /// New output target.
    pub output_target: Option<String>,
    /// New session id.
    pub session_id: Option<String>,
    /// New model.
    pub model: Option<String>,
    /// New endpoint.
    pub endpoint_url: Option<String>,
    /// New run count.
    pub run_count: Option<i64>,
    /// New cron expression.
    pub cron_expression: Option<String>,
    /// New chained task.
    pub then_task_id: Option<String>,
    /// New webhook secret.
    pub webhook_token: Option<String>,
    /// New crew member link.
    pub crew_member_id: Option<String>,
    /// New character id.
    pub character_id: Option<String>,
    /// New maximum step count.
    pub max_steps: Option<i64>,
    /// New email-results flag.
    pub email_results: Option<bool>,
    /// New notification flag.
    pub notifications_enabled: Option<bool>,
}

/// A task-store failure.
#[derive(Debug, Error)]
pub enum TaskError {
    /// No task with that id is visible to the caller. An owner mismatch is
    /// deliberately the same error as a missing row.
    #[error("Task not found")]
    NotFound,

    /// No entropy was available to mint a task id.
    #[error("no entropy for task id")]
    NoEntropy,

    /// Opening the database failed.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// A bare SQLite failure from a prepared statement.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Result alias for task operations.
pub type TaskResult<T> = std::result::Result<T, TaskError>;

/// Synchronous task operations on one connection.
///
/// Construct this inside a [`crate::blocking::with_conn`] closure; the borrow
/// is deliberately short-lived so the connection cannot escape the task.
#[derive(Debug)]
pub struct TaskStore<'conn> {
    conn: &'conn Connection,
}

impl<'conn> TaskStore<'conn> {
    /// Wraps a connection.
    #[must_use]
    pub const fn new(conn: &'conn Connection) -> Self {
        Self { conn }
    }

    /// Creates a task owned by `owner`, returning the stored row.
    ///
    /// `now_secs` is supplied by the caller's injected clock. Timestamp
    /// columns are written in SQLAlchemy's naive-UTC text format so the
    /// Python can still read this database.
    ///
    /// # Errors
    ///
    /// [`TaskError::NoEntropy`] when the platform cannot supply random bytes,
    /// [`TaskError::NotFound`] never (this is a create), and
    /// [`TaskError::Store`] / [`TaskError::Sqlite`] on a database failure.
    pub fn create(&self, owner: Option<&str>, new: &NewTask, now_secs: i64) -> TaskResult<Task> {
        let owner = scoped_owner(owner);
        if let Some(target) = &new.then_task_id {
            self.visible_chain_target(owner, target)?;
        }
        let id = new_id()?;
        let now = datetime::format_micros(now_secs.saturating_mul(1_000_000));
        let task_type = if new.task_type.is_empty() {
            "llm"
        } else {
            &new.task_type
        };
        let trigger_type = if new.trigger_type.is_empty() {
            "schedule"
        } else {
            &new.trigger_type
        };
        let output_target = if new.output_target.is_empty() {
            "session"
        } else {
            &new.output_target
        };
        let schedule = non_empty(new.schedule.as_str());
        let notifications_enabled = new.notifications_enabled.unwrap_or(task_type != "action");
        // Python marks a schedule-triggered task with no computable next run
        // completed at creation, so the loop never waits on it forever.
        let status = if trigger_type == "schedule" && new.next_run.is_none() {
            "completed"
        } else {
            "active"
        };
        self.conn.execute(
            "INSERT INTO scheduled_tasks (\
                id, owner, name, prompt, task_type, action, schedule, scheduled_time, \
                scheduled_day, scheduled_date, trigger_type, trigger_event, trigger_count, \
                trigger_counter, next_run, last_run, status, output_target, session_id, model, \
                endpoint_url, run_count, cron_expression, then_task_id, webhook_token, \
                crew_member_id, character_id, max_steps, email_results, notifications_enabled, \
                created_at, updated_at\
             ) VALUES (\
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, \
                ?9, ?10, ?11, ?12, ?13, 0, \
                ?14, NULL, ?15, ?16, ?17, ?18, \
                ?19, 0, ?20, ?21, ?22, \
                ?23, ?24, ?25, ?26, ?27, \
                ?28, ?28\
             )",
            params![
                id,
                owner,
                new.name,
                new.prompt,
                task_type,
                new.action,
                schedule,
                new.scheduled_time,
                new.scheduled_day,
                new.scheduled_date,
                trigger_type,
                new.trigger_event,
                new.trigger_count,
                new.next_run,
                status,
                output_target,
                new.session_id,
                new.model,
                new.endpoint_url,
                new.cron_expression,
                new.then_task_id,
                new.webhook_token,
                new.crew_member_id,
                new.character_id,
                new.max_steps,
                new.email_results.unwrap_or(true),
                notifications_enabled,
                now,
            ],
        )?;
        self.get(owner, &id)
    }

    /// Reads one task, or [`TaskError::NotFound`] when it is absent or not the
    /// caller's.
    ///
    /// # Errors
    ///
    /// See [`TaskError`]. A mismatched owner is deliberately the same error as
    /// a missing row.
    pub fn get(&self, owner: Option<&str>, id: &str) -> TaskResult<Task> {
        let owner = scoped_owner(owner);
        let mut sql = String::from("SELECT * FROM scheduled_tasks WHERE id = ?");
        let mut params: Vec<SqlValue> = vec![SqlValue::Text(id.to_owned())];
        if let Some(owner) = owner {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        self.conn
            .query_row(&sql, params_from_iter(params), map_task)
            .optional()?
            .ok_or(TaskError::NotFound)
    }

    /// Refuses a chain target the caller cannot see.
    ///
    /// The Python route returns 403 for a cross-owner chain, which confirms
    /// the target exists. Here it is a plain not-found, so the two cases are
    /// indistinguishable to the caller (`AGENTS.md` §7).
    fn visible_chain_target(&self, owner: Option<&str>, target: &str) -> TaskResult<()> {
        let mut sql = String::from("SELECT 1 FROM scheduled_tasks WHERE id = ?");
        let mut params: Vec<SqlValue> = vec![SqlValue::Text(target.to_owned())];
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        let found: Option<i64> = self
            .conn
            .query_row(&sql, params_from_iter(params), |row| row.get(0))
            .optional()?;
        found.map_or(Err(TaskError::NotFound), |_| Ok(()))
    }

    /// Lists tasks, owner-scoped and optionally filtered by status.
    ///
    /// # Errors
    ///
    /// [`TaskError::Sqlite`] on a query failure.
    pub fn list(&self, owner: Option<&str>, status: Option<&str>) -> TaskResult<Vec<Task>> {
        let mut sql = String::from("SELECT * FROM scheduled_tasks WHERE 1 = 1");
        let mut params: Vec<SqlValue> = Vec::new();
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        if let Some(status) = status {
            sql.push_str(" AND status = ?");
            params.push(SqlValue::Text(status.to_owned()));
        }
        sql.push_str(" ORDER BY created_at DESC, id ASC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), map_task)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(TaskError::from)
    }

    /// Applies a patch to one task, returning the updated row.
    ///
    /// # Errors
    ///
    /// [`TaskError::NotFound`] on a missing/mismatched row, or a database
    /// failure. The owner predicate is part of the `UPDATE` itself, so a row
    /// cannot be changed by a caller who raced a delete/reassign.
    pub fn update(
        &self,
        owner: Option<&str>,
        id: &str,
        patch: &TaskPatch,
        now_secs: i64,
    ) -> TaskResult<Task> {
        let mut task = self.get(owner, id)?;
        if let Some(target) = &patch.then_task_id {
            self.visible_chain_target(owner, target)?;
        }
        patch.apply(&mut task);
        task.updated_at = Some(datetime::format_micros(now_secs.saturating_mul(1_000_000)));
        let mut sql = String::from(
            "UPDATE scheduled_tasks SET \
                name = ?1, prompt = ?2, task_type = ?3, action = ?4, schedule = ?5, \
                scheduled_time = ?6, scheduled_day = ?7, scheduled_date = ?8, \
                trigger_type = ?9, trigger_event = ?10, trigger_count = ?11, \
                trigger_counter = ?12, next_run = ?13, last_run = ?14, status = ?15, \
                output_target = ?16, session_id = ?17, model = ?18, endpoint_url = ?19, \
                run_count = ?20, cron_expression = ?21, then_task_id = ?22, \
                webhook_token = ?23, crew_member_id = ?24, character_id = ?25, \
                max_steps = ?26, email_results = ?27, notifications_enabled = ?28, \
                updated_at = ?29 WHERE id = ?30",
        );
        let mut params: Vec<SqlValue> = task_values(&task);
        params.push(SqlValue::Text(id.to_owned()));
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        self.conn.execute(&sql, params_from_iter(params))?;
        self.get(owner, id)
    }

    /// Deletes one task the caller owns.
    ///
    /// # Errors
    ///
    /// [`TaskError::NotFound`] on a missing/mismatched row, or a database
    /// failure.
    pub fn delete(&self, owner: Option<&str>, id: &str) -> TaskResult<()> {
        let mut sql = String::from("DELETE FROM scheduled_tasks WHERE id = ?1");
        let mut params: Vec<SqlValue> = vec![SqlValue::Text(id.to_owned())];
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        if self.conn.execute(&sql, params_from_iter(params))? == 0 {
            return Err(TaskError::NotFound);
        }
        Ok(())
    }

    /// Returns due, active tasks ordered by `next_run`, skipping `exclude`.
    ///
    /// `now_utc` is SQLAlchemy timestamp text supplied by the caller's clock;
    /// `exclude` holds task ids already executing. Every value is bound.
    ///
    /// # Errors
    ///
    /// [`TaskError::Sqlite`] on a query failure.
    pub fn due(
        &self,
        owner: Option<&str>,
        now_utc: &str,
        exclude: &[&str],
        limit: i64,
    ) -> TaskResult<Vec<Task>> {
        let mut sql = String::from(
            "SELECT * FROM scheduled_tasks WHERE status = 'active' \
             AND next_run IS NOT NULL AND next_run <= ?",
        );
        let mut params: Vec<SqlValue> = vec![SqlValue::Text(now_utc.to_owned())];
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        if !exclude.is_empty() {
            sql.push_str(" AND id NOT IN (");
            for (index, id) in exclude.iter().enumerate() {
                if index > 0 {
                    sql.push(',');
                }
                sql.push('?');
                params.push(SqlValue::Text((*id).to_owned()));
            }
            sql.push(')');
        }
        sql.push_str(" ORDER BY next_run ASC LIMIT ?");
        params.push(SqlValue::Integer(limit.max(0)));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), map_task)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(TaskError::from)
    }

    /// The earliest active `next_run` visible to the caller, if any.
    ///
    /// This is the query behind the loop's adaptive sleep; it deliberately
    /// returns text so the caller can parse it with its injected clock.
    ///
    /// # Errors
    ///
    /// [`TaskError::Sqlite`] on a query failure.
    pub fn next_due(&self, owner: Option<&str>) -> TaskResult<Option<String>> {
        let mut sql = String::from(
            "SELECT MIN(next_run) FROM scheduled_tasks \
             WHERE status = 'active' AND next_run IS NOT NULL",
        );
        let mut params: Vec<SqlValue> = Vec::new();
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        self.conn
            .query_row(&sql, params_from_iter(params), |row| row.get(0))
            .map_err(TaskError::from)
    }

    /// Records a completed run: refresh `last_run`, replace `next_run`, bump
    /// `run_count`, and set `status` (`completed` for a finished `once` task).
    ///
    /// # Errors
    ///
    /// [`TaskError::NotFound`] on a missing/mismatched row, or a database
    /// failure. The counter is incremented in SQL, so two concurrent runs
    /// cannot lose an increment.
    pub fn complete_run(
        &self,
        owner: Option<&str>,
        id: &str,
        now_secs: i64,
        next_run: Option<&str>,
        status: &str,
    ) -> TaskResult<Task> {
        let now = datetime::format_micros(now_secs.saturating_mul(1_000_000));
        let mut sql = String::from(
            "UPDATE scheduled_tasks SET last_run = ?1, next_run = ?2, \
             run_count = run_count + 1, status = ?3, updated_at = ?4 WHERE id = ?5",
        );
        let mut params: Vec<SqlValue> = vec![
            SqlValue::Text(now),
            next_run.map_or(SqlValue::Null, |text| SqlValue::Text(text.to_owned())),
            SqlValue::Text(status.to_owned()),
            SqlValue::Text(datetime::format_micros(now_secs.saturating_mul(1_000_000))),
            SqlValue::Text(id.to_owned()),
        ];
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        if self.conn.execute(&sql, params_from_iter(params))? == 0 {
            return Err(TaskError::NotFound);
        }
        self.get(owner, id)
    }

    /// Sets `next_run` without incrementing the run counter (deferral,
    /// foreground defer, and event/webhook next-run clearing).
    ///
    /// # Errors
    ///
    /// [`TaskError::NotFound`] on a missing/mismatched row, or a database
    /// failure.
    pub fn set_next_run(
        &self,
        owner: Option<&str>,
        id: &str,
        next_run: Option<&str>,
        now_secs: i64,
    ) -> TaskResult<Task> {
        let mut sql =
            String::from("UPDATE scheduled_tasks SET next_run = ?1, updated_at = ?2 WHERE id = ?3");
        let now = datetime::format_micros(now_secs.saturating_mul(1_000_000));
        let mut params: Vec<SqlValue> = vec![
            next_run.map_or(SqlValue::Null, |text| SqlValue::Text(text.to_owned())),
            SqlValue::Text(now),
            SqlValue::Text(id.to_owned()),
        ];
        if let Some(owner) = scoped_owner(owner) {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        if self.conn.execute(&sql, params_from_iter(params))? == 0 {
            return Err(TaskError::NotFound);
        }
        self.get(owner, id)
    }
}

impl TaskPatch {
    fn apply(&self, task: &mut Task) {
        if let Some(name) = &self.name {
            task.name.clone_from(name);
        }
        if let Some(prompt) = &self.prompt {
            task.prompt = Some(prompt.clone());
        }
        if let Some(task_type) = &self.task_type {
            task.task_type.clone_from(task_type);
        }
        if let Some(action) = &self.action {
            task.action = Some(action.clone());
        }
        if let Some(schedule) = &self.schedule {
            task.schedule = non_empty(schedule);
        }
        if let Some(scheduled_time) = &self.scheduled_time {
            task.scheduled_time = Some(scheduled_time.clone());
        }
        if let Some(scheduled_day) = self.scheduled_day {
            task.scheduled_day = Some(scheduled_day);
        }
        if let Some(scheduled_date) = &self.scheduled_date {
            task.scheduled_date = Some(scheduled_date.clone());
        }
        if let Some(trigger_type) = &self.trigger_type {
            task.trigger_type.clone_from(trigger_type);
        }
        if let Some(trigger_event) = &self.trigger_event {
            task.trigger_event = Some(trigger_event.clone());
        }
        if let Some(trigger_count) = self.trigger_count {
            task.trigger_count = Some(trigger_count);
        }
        if let Some(trigger_counter) = self.trigger_counter {
            task.trigger_counter = trigger_counter;
        }
        if let Some(next_run) = &self.next_run {
            task.next_run = Some(next_run.clone());
        }
        if let Some(last_run) = &self.last_run {
            task.last_run = Some(last_run.clone());
        }
        if let Some(status) = &self.status {
            task.status.clone_from(status);
        }
        if let Some(output_target) = &self.output_target {
            task.output_target.clone_from(output_target);
        }
        if let Some(session_id) = &self.session_id {
            task.session_id = Some(session_id.clone());
        }
        if let Some(model) = &self.model {
            task.model = Some(model.clone());
        }
        if let Some(endpoint_url) = &self.endpoint_url {
            task.endpoint_url = Some(endpoint_url.clone());
        }
        if let Some(run_count) = self.run_count {
            task.run_count = run_count;
        }
        if let Some(cron_expression) = &self.cron_expression {
            task.cron_expression = Some(cron_expression.clone());
        }
        if let Some(then_task_id) = &self.then_task_id {
            task.then_task_id = Some(then_task_id.clone());
        }
        if let Some(webhook_token) = &self.webhook_token {
            task.webhook_token = Some(webhook_token.clone());
        }
        if let Some(crew_member_id) = &self.crew_member_id {
            task.crew_member_id = Some(crew_member_id.clone());
        }
        if let Some(character_id) = &self.character_id {
            task.character_id = Some(character_id.clone());
        }
        if let Some(max_steps) = self.max_steps {
            task.max_steps = Some(max_steps);
        }
        if let Some(email_results) = self.email_results {
            task.email_results = email_results;
        }
        if let Some(notifications_enabled) = self.notifications_enabled {
            task.notifications_enabled = notifications_enabled;
        }
    }
}

/// The 28 mutable values, in the exact order the `UPDATE` statement binds.
fn task_values(task: &Task) -> Vec<SqlValue> {
    vec![
        SqlValue::Text(task.name.clone()),
        optional_text(task.prompt.as_deref()),
        SqlValue::Text(task.task_type.clone()),
        optional_text(task.action.as_deref()),
        optional_text(task.schedule.as_deref()),
        optional_text(task.scheduled_time.as_deref()),
        task.scheduled_day.map_or(SqlValue::Null, SqlValue::Integer),
        optional_text(task.scheduled_date.as_deref()),
        SqlValue::Text(task.trigger_type.clone()),
        optional_text(task.trigger_event.as_deref()),
        task.trigger_count.map_or(SqlValue::Null, SqlValue::Integer),
        SqlValue::Integer(task.trigger_counter),
        optional_text(task.next_run.as_deref()),
        optional_text(task.last_run.as_deref()),
        SqlValue::Text(task.status.clone()),
        SqlValue::Text(task.output_target.clone()),
        optional_text(task.session_id.as_deref()),
        optional_text(task.model.as_deref()),
        optional_text(task.endpoint_url.as_deref()),
        SqlValue::Integer(task.run_count),
        optional_text(task.cron_expression.as_deref()),
        optional_text(task.then_task_id.as_deref()),
        optional_text(task.webhook_token.as_deref()),
        optional_text(task.crew_member_id.as_deref()),
        optional_text(task.character_id.as_deref()),
        task.max_steps.map_or(SqlValue::Null, SqlValue::Integer),
        SqlValue::Integer(i64::from(task.email_results)),
        SqlValue::Integer(i64::from(task.notifications_enabled)),
        optional_text(task.updated_at.as_deref()),
    ]
}

fn optional_text(value: Option<&str>) -> SqlValue {
    value.map_or(SqlValue::Null, |text| SqlValue::Text(text.to_owned()))
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn map_task(row: &Row<'_>) -> std::result::Result<Task, rusqlite::Error> {
    Ok(Task {
        id: row.get("id")?,
        owner: row.get("owner")?,
        name: row.get("name")?,
        prompt: row.get("prompt")?,
        task_type: row
            .get::<_, Option<String>>("task_type")?
            .unwrap_or_else(|| String::from("llm")),
        action: row.get("action")?,
        schedule: row.get("schedule")?,
        scheduled_time: row.get("scheduled_time")?,
        scheduled_day: row.get("scheduled_day")?,
        scheduled_date: row.get("scheduled_date")?,
        trigger_type: row
            .get::<_, Option<String>>("trigger_type")?
            .unwrap_or_else(|| String::from("schedule")),
        trigger_event: row.get("trigger_event")?,
        trigger_count: row.get("trigger_count")?,
        trigger_counter: row.get::<_, Option<i64>>("trigger_counter")?.unwrap_or(0),
        next_run: row.get("next_run")?,
        last_run: row.get("last_run")?,
        status: row
            .get::<_, Option<String>>("status")?
            .unwrap_or_else(|| String::from("active")),
        output_target: row
            .get::<_, Option<String>>("output_target")?
            .unwrap_or_else(|| String::from("session")),
        session_id: row.get("session_id")?,
        model: row.get("model")?,
        endpoint_url: row.get("endpoint_url")?,
        run_count: row.get::<_, Option<i64>>("run_count")?.unwrap_or(0),
        cron_expression: row.get("cron_expression")?,
        then_task_id: row.get("then_task_id")?,
        webhook_token: row.get("webhook_token")?,
        crew_member_id: row.get("crew_member_id")?,
        character_id: row.get("character_id")?,
        max_steps: row.get("max_steps")?,
        email_results: row.get::<_, Option<i64>>("email_results")?.unwrap_or(1) != 0,
        notifications_enabled: row
            .get::<_, Option<i64>>("notifications_enabled")?
            .unwrap_or(1)
            != 0,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// An empty owner is the documented single-user mode, i.e. no owner.
fn scoped_owner(owner: Option<&str>) -> Option<&str> {
    owner.filter(|name| !name.is_empty())
}

/// Mints a UUID v4, failing closed when there is no entropy.
fn new_id() -> TaskResult<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| TaskError::NoEntropy)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}
#[cfg(test)]
mod tests {
    use {
        super::{NewTask, TaskError, TaskPatch, TaskStore},
        crate::Store,
        std::{mem::size_of, path::PathBuf},
    };

    const NOW: i64 = 1_781_000_000;
    const NEXT: &str = "2026-06-08 09:00:00.000000";

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(PathBuf::from(dir.path()).join("app.db"));
        store.migrate().expect("migrate");
        (dir, store)
    }

    fn new_task(name: &str) -> NewTask {
        NewTask {
            name: String::from(name),
            ..NewTask::default()
        }
    }

    #[test]
    fn create_round_trips_every_written_value() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        // The two FK columns in this test must point at real rows: SQLite
        // enforces both foreign keys, and a fabricated id would be refused.
        conn.execute(
            "INSERT INTO sessions (id, name, endpoint_url, model, created_at, updated_at) \
             VALUES ('sess-1', 's', 'http://localhost', 'm', ?1, ?1)",
            [crate::datetime::format(NOW)],
        )
        .expect("session");
        let tasks = TaskStore::new(&conn);
        let chain_target = tasks
            .create(Some("alice"), &new_task("chain target"), NOW)
            .expect("chain target");
        let created = tasks
            .create(
                Some("alice"),
                &NewTask {
                    name: String::from("Nightly digest"),
                    prompt: Some(String::from("summarise")),
                    task_type: String::from("research"),
                    action: Some(String::from("digest")),
                    schedule: String::from("monthly"),
                    scheduled_time: Some(String::from("09:00")),
                    scheduled_day: Some(31),
                    scheduled_date: Some(String::from("2026-07-01 08:00:00.000000")),
                    trigger_type: String::from("schedule"),
                    trigger_event: Some(String::from("session_created")),
                    trigger_count: Some(5),
                    next_run: Some(String::from(NEXT)),
                    output_target: String::from("session"),
                    session_id: Some(String::from("sess-1")),
                    model: Some(String::from("gpt-x")),
                    endpoint_url: Some(String::from("http://localhost:11434/v1")),
                    cron_expression: Some(String::from("0 9 * * *")),
                    then_task_id: Some(chain_target.id.clone()),
                    webhook_token: Some(String::from("secret-token")),
                    crew_member_id: Some(String::from("crew-1")),
                    character_id: Some(String::from("char-1")),
                    max_steps: Some(12),
                    email_results: Some(false),
                    notifications_enabled: Some(false),
                },
                NOW,
            )
            .expect("create");

        assert_eq!(created.owner.as_deref(), Some("alice"));
        assert_eq!(created.name, "Nightly digest");
        assert_eq!(created.prompt.as_deref(), Some("summarise"));
        assert_eq!(created.task_type, "research");
        assert_eq!(created.action.as_deref(), Some("digest"));
        assert_eq!(created.schedule.as_deref(), Some("monthly"));
        assert_eq!(created.scheduled_time.as_deref(), Some("09:00"));
        assert_eq!(created.scheduled_day, Some(31));
        assert_eq!(
            created.scheduled_date.as_deref(),
            Some("2026-07-01 08:00:00.000000")
        );
        assert_eq!(created.trigger_type, "schedule");
        assert_eq!(created.trigger_event.as_deref(), Some("session_created"));
        assert_eq!(created.trigger_count, Some(5));
        assert_eq!(created.trigger_counter, 0);
        assert_eq!(created.next_run.as_deref(), Some(NEXT));
        assert_eq!(created.last_run, None);
        assert_eq!(created.status, "active");
        assert_eq!(created.output_target, "session");
        assert_eq!(created.session_id.as_deref(), Some("sess-1"));
        assert_eq!(created.model.as_deref(), Some("gpt-x"));
        assert_eq!(
            created.endpoint_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(created.run_count, 0);
        assert_eq!(created.cron_expression.as_deref(), Some("0 9 * * *"));
        assert_eq!(
            created.then_task_id.as_deref(),
            Some(chain_target.id.as_str())
        );
        assert_eq!(created.webhook_token.as_deref(), Some("secret-token"));
        assert_eq!(created.crew_member_id.as_deref(), Some("crew-1"));
        assert_eq!(created.character_id.as_deref(), Some("char-1"));
        assert_eq!(created.max_steps, Some(12));
        assert!(!created.email_results);
        assert!(!created.notifications_enabled);
        assert_eq!(created.created_at, created.updated_at);
        assert!(
            created
                .created_at
                .as_deref()
                .is_some_and(|value| value.contains(' ') && value.contains('.'))
        );
    }

    #[test]
    fn defaults_match_the_python_orm_and_create_route() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        let llm = tasks
            .create(None, &new_task("llm"), NOW)
            .expect("create llm");
        assert_eq!(llm.task_type, "llm");
        assert_eq!(llm.trigger_type, "schedule");
        assert_eq!(llm.output_target, "session");
        assert_eq!(llm.status, "completed"); // no computable next run
        assert!(llm.email_results);
        assert!(llm.notifications_enabled);
        assert_eq!(llm.owner, None);

        let action = tasks
            .create(
                None,
                &NewTask {
                    name: String::from("action"),
                    task_type: String::from("action"),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create action");
        assert!(!action.notifications_enabled, "built-in actions are quiet");
        let event = tasks
            .create(
                None,
                &NewTask {
                    name: String::from("event"),
                    trigger_type: String::from("event"),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create event");
        assert_eq!(event.status, "active", "event tasks need no next_run");
    }

    #[test]
    fn all_six_schedule_kinds_and_three_task_types_round_trip() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        for kind in [
            None,
            Some("once"),
            Some("daily"),
            Some("weekly"),
            Some("monthly"),
            Some("cron"),
        ] {
            for task_type in ["llm", "action", "research"] {
                let created = tasks
                    .create(
                        Some("alice"),
                        &NewTask {
                            name: String::from("kind"),
                            schedule: kind.unwrap_or_default().to_owned(),
                            task_type: task_type.to_owned(),
                            ..NewTask::default()
                        },
                        NOW,
                    )
                    .expect("create");
                let read = tasks.get(Some("alice"), &created.id).expect("get");
                assert_eq!(read.schedule.as_deref(), kind);
                assert_eq!(read.task_type, task_type);
            }
        }
        assert_eq!(tasks.list(Some("alice"), None).expect("list").len(), 18);
    }

    #[test]
    fn cross_owner_read_write_and_delete_are_all_not_found() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        let alice = tasks
            .create(Some("alice"), &new_task("private"), NOW)
            .expect("create");
        let bob = tasks
            .create(Some("bob"), &new_task("bob's"), NOW)
            .expect("create");

        assert!(matches!(
            tasks.get(Some("bob"), &alice.id),
            Err(TaskError::NotFound)
        ));
        assert!(matches!(
            tasks.get(Some("alice"), &bob.id),
            Err(TaskError::NotFound)
        ));
        assert!(matches!(
            tasks.update(
                Some("bob"),
                &alice.id,
                &TaskPatch {
                    name: Some(String::from("stolen")),
                    ..TaskPatch::default()
                },
                NOW
            ),
            Err(TaskError::NotFound)
        ));
        assert!(matches!(
            tasks.delete(Some("bob"), &alice.id),
            Err(TaskError::NotFound)
        ));
        assert!(matches!(
            tasks.complete_run(Some("bob"), &alice.id, NOW, Some(NEXT), "active"),
            Err(TaskError::NotFound)
        ));
        assert!(matches!(
            tasks.set_next_run(Some("bob"), &alice.id, None, NOW),
            Err(TaskError::NotFound)
        ));
        assert_eq!(
            tasks.get(Some("alice"), &alice.id).expect("get").name,
            "private"
        );
        assert_eq!(tasks.get(Some("bob"), &bob.id).expect("get").name, "bob's");

        assert_eq!(tasks.list(Some("alice"), None).expect("list").len(), 1);
        assert_eq!(tasks.list(Some("bob"), None).expect("list").len(), 1);
        assert_eq!(tasks.list(Some("carol"), None).expect("list").len(), 0);
        // Single-user mode deliberately sees every row.
        assert_eq!(tasks.list(None, None).expect("list").len(), 2);
        assert!(tasks.get(None, &alice.id).is_ok());
        // An empty owner string is single-user mode, not an empty account.
        assert_eq!(tasks.list(Some(""), None).expect("list").len(), 2);
    }

    #[test]
    fn chaining_to_another_owners_task_is_not_found() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        let bobs_task = tasks
            .create(Some("bob"), &new_task("bob's"), NOW)
            .expect("create");
        let alices_task = tasks
            .create(Some("alice"), &new_task("alice's"), NOW)
            .expect("create");
        assert!(matches!(
            tasks.create(
                Some("alice"),
                &NewTask {
                    name: String::from("thief"),
                    then_task_id: Some(bobs_task.id.clone()),
                    ..NewTask::default()
                },
                NOW,
            ),
            Err(TaskError::NotFound)
        ));
        assert!(matches!(
            tasks.update(
                Some("alice"),
                &alices_task.id,
                &TaskPatch {
                    then_task_id: Some(bobs_task.id.clone()),
                    ..TaskPatch::default()
                },
                NOW,
            ),
            Err(TaskError::NotFound)
        ));
        assert_eq!(
            tasks
                .get(Some("alice"), &alices_task.id)
                .expect("get")
                .then_task_id,
            None
        );
        // A single-user caller may chain any row, since there is no owner gate.
        let shared = tasks
            .create(
                None,
                &NewTask {
                    name: String::from("shared chain"),
                    then_task_id: Some(bobs_task.id),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create");
        assert!(shared.then_task_id.is_some());
    }

    #[test]
    fn update_changes_only_supplied_fields_and_respects_owner() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        let created = tasks
            .create(Some("alice"), &new_task("original"), NOW)
            .expect("create");
        let updated = tasks
            .update(
                Some("alice"),
                &created.id,
                &TaskPatch {
                    status: Some(String::from("paused")),
                    cron_expression: Some(String::from("*/5 * * * *")),
                    ..TaskPatch::default()
                },
                NOW + 60,
            )
            .expect("update");
        assert_eq!(updated.name, "original");
        assert_eq!(updated.status, "paused");
        assert_eq!(updated.cron_expression.as_deref(), Some("*/5 * * * *"));
        assert_eq!(updated.created_at, created.created_at);
        assert_ne!(updated.updated_at, created.updated_at);
    }

    #[test]
    fn due_query_filters_status_owner_next_run_and_executing_ids() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        let due_now = "2026-06-08 10:00:00.000000";
        let early = tasks
            .create(
                Some("alice"),
                &NewTask {
                    name: String::from("early"),
                    next_run: Some(String::from(NEXT)),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create");
        let later = tasks
            .create(
                Some("alice"),
                &NewTask {
                    name: String::from("later"),
                    next_run: Some(String::from("2026-06-09 09:00:00.000000")),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create");
        let paused = tasks
            .create(
                Some("alice"),
                &NewTask {
                    name: String::from("paused"),
                    next_run: Some(String::from(NEXT)),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create");
        tasks
            .update(
                Some("alice"),
                &paused.id,
                &TaskPatch {
                    status: Some(String::from("paused")),
                    ..TaskPatch::default()
                },
                NOW,
            )
            .expect("pause");
        let other = tasks
            .create(
                Some("bob"),
                &NewTask {
                    name: String::from("bob's"),
                    next_run: Some(String::from(NEXT)),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create");

        let due = tasks.due(Some("alice"), due_now, &[], 10).expect("due");
        assert_eq!(
            due.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(),
            [early.id.as_str()]
        );
        assert!(
            tasks
                .due(Some("carol"), due_now, &[], 10)
                .expect("due")
                .is_empty()
        );
        assert!(
            tasks
                .due(Some("alice"), "2026-06-01 00:00:00.000000", &[], 10)
                .expect("due")
                .is_empty()
        );
        let skipped = tasks
            .due(Some("alice"), due_now, &[early.id.as_str()], 10)
            .expect("due");
        assert_eq!(skipped.len(), 0, "executing ids are excluded");
        assert_eq!(tasks.due(None, due_now, &[], 10).expect("due").len(), 2);
        assert_eq!(tasks.due(None, due_now, &[], 0).expect("due").len(), 0);
        assert!(later.next_run > early.next_run);
        assert_ne!(other.owner.as_deref(), Some("alice"));
    }

    #[test]
    fn next_due_is_the_earliest_active_row_and_owner_scoped() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        assert_eq!(tasks.next_due(Some("alice")).expect("next_due"), None);
        for (owner, name, next) in [
            ("alice", "late", "2026-06-10 09:00:00.000000"),
            ("alice", "early", NEXT),
            ("bob", "bob", "2026-06-01 09:00:00.000000"),
        ] {
            tasks
                .create(
                    Some(owner),
                    &NewTask {
                        name: String::from(name),
                        next_run: Some(String::from(next)),
                        ..NewTask::default()
                    },
                    NOW,
                )
                .expect("create");
        }
        assert_eq!(
            tasks.next_due(Some("alice")).expect("next_due").as_deref(),
            Some(NEXT)
        );
        assert_eq!(
            tasks.next_due(Some("bob")).expect("next_due").as_deref(),
            Some("2026-06-01 09:00:00.000000")
        );
        assert_eq!(
            tasks.next_due(None).expect("next_due").as_deref(),
            Some("2026-06-01 09:00:00.000000")
        );
    }

    #[test]
    fn complete_run_and_set_next_run_update_only_the_documented_columns() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        let created = tasks
            .create(
                Some("alice"),
                &NewTask {
                    name: String::from("runme"),
                    schedule: String::from("once"),
                    next_run: Some(String::from(NEXT)),
                    ..NewTask::default()
                },
                NOW,
            )
            .expect("create");
        let done = tasks
            .complete_run(Some("alice"), &created.id, NOW + 30, None, "completed")
            .expect("complete_run");
        assert_eq!(done.run_count, 1);
        assert_eq!(done.status, "completed");
        assert_eq!(done.next_run, None);
        assert_eq!(done.name, "runme");
        assert_eq!(done.schedule.as_deref(), Some("once"));
        assert_eq!(
            done.last_run.as_deref(),
            Some(crate::datetime::format_micros((NOW + 30).saturating_mul(1_000_000)).as_str()),
            "last_run is written in SQLAlchemy text form"
        );

        let deferred = tasks
            .set_next_run(Some("alice"), &created.id, Some(NEXT), NOW + 60)
            .expect("set_next_run");
        assert_eq!(deferred.next_run.as_deref(), Some(NEXT));
        assert_eq!(deferred.run_count, 1, "deferral must not count as a run");
        assert_eq!(deferred.status, "completed");
        tasks
            .delete(Some("alice"), &created.id)
            .expect("delete own row");
        assert!(matches!(
            tasks.get(Some("alice"), &created.id),
            Err(TaskError::NotFound)
        ));
        assert!(tasks.delete(Some("alice"), &created.id).is_err());
    }

    #[test]
    fn stored_values_are_not_normalised_or_rejected() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let tasks = TaskStore::new(&conn);
        for value in [
            "2026-06-08T09:00:00",
            "2026-06-08 09:00:00.123456",
            "nonsense",
            "",
        ] {
            let created = tasks
                .create(
                    Some("alice"),
                    &NewTask {
                        name: String::from("raw"),
                        scheduled_time: Some(String::from(value)),
                        ..NewTask::default()
                    },
                    NOW,
                )
                .expect("create");
            assert_eq!(created.scheduled_time.as_deref(), Some(value));
        }
    }

    #[test]
    fn task_layout_has_a_size_ceiling() {
        // A per-task struct with a new field must not silently grow: rows are
        // long-lived and many-instance (AGENTS.md §11/§12.1).
        assert!(
            size_of::<super::Task>() <= 760,
            "size = {}",
            size_of::<super::Task>()
        );
    }
}
