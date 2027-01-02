//! Move a Docker Compose project that already exists on a server to a new
//! image version, from the panel or from GitHub Actions with an OIDC token.
//!
//! The panel stores where the project is and which variable in its `.env` holds
//! the version. The agent changes that variable, runs `docker compose`, waits for
//! one service to be healthy and puts the old version back when it is not.
//! Nothing is cloned or built, and deleting a project here only forgets it.
//!
//! Routes:
//! - `/api/compose-projects…` — the projects, their deploys and the trust policy (admin).
//! - `POST /api/oidc/github/compose-projects/{id}/deploy` — start a deploy (token).
//! - `GET  /api/oidc/github/compose-projects/{id}/deploys/{deploy_id}` — its progress (token).
//!
//! The token checks are `oidc_deploy`'s. What differs is that the version comes
//! from the token's tag, and that a deploy's state is a database row, so it
//! survives a panel restart.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

use crate::auth::{AuthUser, ServerScope};
use crate::error::{agent_error, err, internal_error, require_admin, ApiError};
use crate::routes::databases::run_to_completion;
use crate::routes::is_valid_name;
use crate::routes::oidc_deploy::{
    claims_refusal, idempotency_key, required_bearer, spend_jti, trust_view, verified_claims, CheckedTrust,
    GithubClaims, Policy, TrustBody, TRIGGERED_BY as TRIGGERED_BY_OIDC,
};
use crate::services::agent::{AgentError, AgentHandle};
use crate::services::{activity, notifications, security_hardening};
use crate::AppState;

const TRIGGERED_BY_MANUAL: &str = "manual";
/// What a deploy may take besides its health waits. Above the agent's own limits
/// (30 minutes for the pull, 15 for `up` and 15 for the rollback's `up`), so that
/// its answer is what ends the wait.
const DEPLOY_WORK_SECS: u64 = 75 * 60;
/// A `running` row older than any deploy can last was orphaned: its outcome could
/// not be written. Above `DEPLOY_WORK_SECS` plus two of the longest health waits.
const ORPHANED_AFTER: &str = "2 hours";

#[derive(Serialize, sqlx::FromRow, Clone)]
pub struct ComposeProject {
    pub id: Uuid,
    #[serde(skip)]
    pub user_id: Uuid,
    pub server_id: Uuid,
    pub name: String,
    pub directory: String,
    pub env_var: String,
    pub service: String,
    pub tag_prefix: String,
    pub health_timeout_secs: i32,
    pub current_version: Option<String>,
    pub status: String,
    pub last_deployed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct ComposeProjectDeploy {
    pub id: Uuid,
    pub version: String,
    pub previous_version: Option<String>,
    pub status: String,
    pub rolled_back: bool,
    pub error: Option<String>,
    pub steps: serde_json::Value,
    pub triggered_by: String,
    pub details: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

const DEPLOY_SELECT: &str = "SELECT id, version, previous_version, status, rolled_back, error, steps, \
    triggered_by, details, created_at, finished_at FROM compose_project_deploys";

// ── Settings ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ProjectBody {
    pub name: String,
    /// The selected server when absent. Cannot change afterwards.
    #[serde(default)]
    pub server_id: Option<Uuid>,
    pub directory: String,
    pub env_var: String,
    pub service: String,
    #[serde(default = "default_tag_prefix")]
    pub tag_prefix: String,
    #[serde(default = "default_health_timeout")]
    pub health_timeout_secs: i32,
}

fn default_tag_prefix() -> String {
    "v".into()
}

fn default_health_timeout() -> i32 {
    120
}

fn is_valid_directory(s: &str) -> bool {
    s.len() > 1
        && s.len() <= 1024
        && s.starts_with('/')
        && s.split('/').all(|part| part != "..")
        && !s.chars().any(char::is_control)
}

fn is_valid_env_var(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_valid_service(s: &str) -> bool {
    s.len() <= 128
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A Docker tag.
fn is_valid_version(s: &str) -> bool {
    s.len() <= 128
        && s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// May be empty; otherwise characters that a git tag can start with.
fn is_valid_tag_prefix(s: &str) -> bool {
    s.len() <= 32
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | '@'))
}

/// The version a tag ref names, or why it names none.
fn version_from_ref(git_ref: &str, tag_prefix: &str) -> Result<String, String> {
    let tag = git_ref
        .strip_prefix("refs/tags/")
        .ok_or_else(|| format!("ref '{git_ref}' is not a tag, and the version comes from the tag"))?;
    let version = tag
        .strip_prefix(tag_prefix)
        .ok_or_else(|| format!("tag '{tag}' does not start with '{tag_prefix}'"))?;
    if !is_valid_version(version) {
        return Err(format!("'{version}', from tag '{tag}', is not a valid image tag"));
    }
    Ok(version.to_string())
}

impl ProjectBody {
    fn checked(mut self) -> Result<Self, ApiError> {
        let bad = |msg: &str| Err(err(StatusCode::BAD_REQUEST, msg));
        self.name = self.name.trim().to_string();
        self.directory = self.directory.trim().trim_end_matches('/').to_string();
        self.env_var = self.env_var.trim().to_string();
        self.service = self.service.trim().to_string();
        self.tag_prefix = self.tag_prefix.trim().to_string();
        if !is_valid_name(&self.name) {
            return bad("Name must be 1-64 letters, digits, '-' or '_', starting with a letter or digit");
        }
        if !is_valid_directory(&self.directory) {
            return bad("Directory must be an absolute path without '..'");
        }
        if !is_valid_env_var(&self.env_var) {
            return bad("Version variable must be a variable name such as IMAGE_TAG");
        }
        if !is_valid_service(&self.service) {
            return bad("Service must be the name of a Compose service");
        }
        if !is_valid_tag_prefix(&self.tag_prefix) {
            return bad("Tag prefix must be at most 32 letters, digits or any of . _ - / + @");
        }
        if !(10..=900).contains(&self.health_timeout_secs) {
            return bad("Health timeout must be between 10 and 900 seconds");
        }
        Ok(self)
    }
}

// ── Agent ───────────────────────────────────────────────────────────────────

/// What the agent found in a project's folder: that it can be deployed, and the
/// version it is on.
async fn inspect(agent: &AgentHandle, directory: &str, env_var: &str, service: &str) -> Result<Option<String>, ApiError> {
    let found = agent
        .post(
            "/compose-projects/inspect",
            Some(serde_json::json!({ "directory": directory, "env_var": env_var, "service": service })),
        )
        .await
        .map_err(|e| match e {
            // The agent answers 404 for nothing but a route it does not have.
            AgentError::Status(404, _) => err(
                StatusCode::PRECONDITION_FAILED,
                "The agent on that server is too old for Compose projects. Update that server's agent, then retry.",
            ),
            e => agent_error("compose project inspect", e),
        })?;
    Ok(found
        .get("current_version")
        .and_then(|v| v.as_str())
        .map(without_nul)
        .filter(|v| !v.is_empty()))
}

/// PostgreSQL stores no NUL, in text or in JSONB, and a container may print one.
fn without_nul(s: &str) -> String {
    s.replace('\0', "")
}

#[derive(Serialize, Deserialize)]
struct Step {
    step: String,
    #[serde(default)]
    label: String,
    status: String,
    #[serde(default)]
    output: Option<String>,
}

#[derive(Deserialize)]
struct AgentOutcome {
    success: bool,
    #[serde(default)]
    previous_version: Option<String>,
    #[serde(default)]
    rolled_back: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    steps: Vec<Step>,
}

/// How a deploy ended, as its row records it.
struct Outcome {
    status: &'static str,
    previous_version: Option<String>,
    rolled_back: bool,
    error: Option<String>,
    steps: Vec<Step>,
}

impl Outcome {
    fn without_result(status: &'static str, error: String) -> Self {
        Self { status, previous_version: None, rolled_back: false, error: Some(error), steps: Vec::new() }
    }
}

fn outcome_of(answer: Result<serde_json::Value, AgentError>) -> Outcome {
    let unknown = |why: &str| {
        Outcome::without_result(
            "unknown",
            format!("{why}, so the outcome of this deploy is not known. Check the containers on the server."),
        )
    };
    let body = match answer {
        Ok(body) => body,
        Err(e) => {
            tracing::warn!("Compose project deploy got no result: {e}");
            return match &e {
                AgentError::Status(404, _) => Outcome::without_result(
                    "failed",
                    "The agent on that server is too old for Compose projects. Nothing was changed.".into(),
                ),
                // A 4xx is the agent declining before it changed anything.
                AgentError::Status(..) if let Some((_, why)) = crate::error::agent_actionable(&e) => {
                    Outcome::without_result("failed", without_nul(&why))
                }
                AgentError::CircuitOpen(_) | AgentError::NotFound(_) => Outcome::without_result(
                    "failed",
                    "The server became unreachable before the deploy started. Nothing was changed.".into(),
                ),
                AgentError::Status(..) => unknown("The agent reported an internal error"),
                _ => unknown("The connection to the agent was lost or timed out"),
            };
        }
    };
    let Ok(r) = serde_json::from_value::<AgentOutcome>(body) else {
        return unknown("The agent's answer could not be read");
    };
    Outcome {
        status: if r.success { "succeeded" } else { "failed" },
        // Empty when the variable had no value.
        previous_version: r.previous_version.as_deref().map(without_nul).filter(|v| !v.is_empty()),
        rolled_back: r.rolled_back,
        error: if r.success {
            None
        } else {
            Some(r.error.as_deref().map(without_nul).unwrap_or_else(|| "The deploy failed".into()))
        },
        steps: r
            .steps
            .into_iter()
            .map(|s| Step {
                step: without_nul(&s.step),
                label: without_nul(&s.label),
                status: without_nul(&s.status),
                output: s.output.as_deref().map(without_nul),
            })
            .collect(),
    }
}

// ── Projects ────────────────────────────────────────────────────────────────

async fn owned_project(state: &AppState, id: Uuid, user_id: Uuid) -> Result<ComposeProject, ApiError> {
    sqlx::query_as("SELECT * FROM compose_projects WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| internal_error("compose project", e))?
        .ok_or_else(not_found)
}

fn not_found() -> ApiError {
    err(StatusCode::NOT_FOUND, "Compose project not found")
}

fn name_taken_or_internal(e: sqlx::Error) -> ApiError {
    if e.as_database_error().is_some_and(|d| d.is_unique_violation()) {
        err(StatusCode::CONFLICT, "A Compose project with this name already exists on this server")
    } else {
        internal_error("compose project", e)
    }
}

/// GET /api/compose-projects — the caller's projects on the selected server.
pub async fn list(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    ServerScope(server_id, _agent): ServerScope,
) -> Result<Json<Vec<ComposeProject>>, ApiError> {
    require_admin(&claims.role)?;
    let projects = sqlx::query_as(
        "SELECT * FROM compose_projects WHERE user_id = $1 AND server_id = $2 ORDER BY created_at DESC LIMIT 200",
    )
    .bind(claims.sub)
    .bind(server_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| internal_error("list compose projects", e))?;
    Ok(Json(projects))
}

/// POST /api/compose-projects — register a project that exists on a server.
pub async fn create(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    ServerScope(scope_id, scope_agent): ServerScope,
    headers: HeaderMap,
    Json(body): Json<ProjectBody>,
) -> Result<(StatusCode, Json<ComposeProject>), ApiError> {
    require_admin(&claims.role)?;
    let body = body.checked()?;

    let (server_id, agent) = match body.server_id {
        Some(sid) if sid != scope_id => {
            let owned: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM servers WHERE id = $1 AND user_id = $2)")
                .bind(sid)
                .bind(claims.sub)
                .fetch_one(&state.db)
                .await
                .map_err(|e| internal_error("compose project", e))?;
            if !owned {
                return Err(err(StatusCode::FORBIDDEN, "Server not found or access denied"));
            }
            (sid, project_agent(&state, sid, &body.name).await?)
        }
        _ => (scope_id, scope_agent),
    };
    let current_version = inspect(&agent, &body.directory, &body.env_var, &body.service).await?;

    let project: ComposeProject = sqlx::query_as(
        "INSERT INTO compose_projects \
           (user_id, server_id, name, directory, env_var, service, tag_prefix, health_timeout_secs, current_version) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING *",
    )
    .bind(claims.sub)
    .bind(server_id)
    .bind(&body.name)
    .bind(&body.directory)
    .bind(&body.env_var)
    .bind(&body.service)
    .bind(&body.tag_prefix)
    .bind(body.health_timeout_secs)
    .bind(&current_version)
    .fetch_one(&state.db)
    .await
    .map_err(name_taken_or_internal)?;

    let ip = crate::routes::client_ip(&headers);
    activity::log_activity(
        &state.db, claims.sub, &claims.email, "compose_project.create",
        Some("compose_project"), Some(&project.name), Some(&project.directory), ip.as_deref(), claims.key_id,
    ).await;
    Ok((StatusCode::CREATED, Json(project)))
}

async fn project_agent(state: &AppState, server_id: Uuid, name: &str) -> Result<AgentHandle, ApiError> {
    state.agents.for_server(server_id).await.map_err(|e| {
        tracing::warn!("Compose project {name}: server {server_id} unreachable ({e})");
        err(StatusCode::BAD_GATEWAY, "The server this project lives on is unreachable")
    })
}

/// GET /api/compose-projects/{id}
pub async fn get_one(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<ComposeProject>, ApiError> {
    require_admin(&claims.role)?;
    Ok(Json(owned_project(&state, id, claims.sub).await?))
}

/// PUT /api/compose-projects/{id} — replace the settings, checked on the server first.
pub async fn update(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<ProjectBody>,
) -> Result<Json<ComposeProject>, ApiError> {
    require_admin(&claims.role)?;
    let existing = owned_project(&state, id, claims.sub).await?;
    let body = body.checked()?;
    if body.server_id.is_some_and(|s| s != existing.server_id) {
        return Err(err(StatusCode::BAD_REQUEST, "A Compose project cannot move to another server"));
    }

    let agent = project_agent(&state, existing.server_id, &existing.name).await?;
    let current_version = inspect(&agent, &body.directory, &body.env_var, &body.service).await?;

    // Not while a deploy runs: what it records at the end is about the old folder.
    let project: ComposeProject = sqlx::query_as(
        "UPDATE compose_projects SET name = $2, directory = $3, env_var = $4, service = $5, tag_prefix = $6, \
           health_timeout_secs = $7, current_version = $8, updated_at = NOW() \
         WHERE id = $1 AND status <> 'deploying' RETURNING *",
    )
    .bind(id)
    .bind(&body.name)
    .bind(&body.directory)
    .bind(&body.env_var)
    .bind(&body.service)
    .bind(&body.tag_prefix)
    .bind(body.health_timeout_secs)
    .bind(&current_version)
    .fetch_optional(&state.db)
    .await
    .map_err(name_taken_or_internal)?
    .ok_or_else(|| err(StatusCode::CONFLICT, "A deploy of this project is running. Try again when it has finished."))?;

    let ip = crate::routes::client_ip(&headers);
    activity::log_activity(
        &state.db, claims.sub, &claims.email, "compose_project.update",
        Some("compose_project"), Some(&project.name), Some(&project.directory), ip.as_deref(), claims.key_id,
    ).await;
    Ok(Json(project))
}

/// DELETE /api/compose-projects/{id} — forget the project. The folder and the
/// containers are left as they are.
pub async fn remove(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_admin(&claims.role)?;
    let project = owned_project(&state, id, claims.sub).await?;
    let removed = sqlx::query("DELETE FROM compose_projects WHERE id = $1 AND status <> 'deploying'")
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(|e| internal_error("remove compose project", e))?;
    if removed.rows_affected() == 0 {
        return Err(err(StatusCode::CONFLICT, "A deploy of this project is running. Try again when it has finished."));
    }

    let ip = crate::routes::client_ip(&headers);
    activity::log_activity(
        &state.db, claims.sub, &claims.email, "compose_project.remove",
        Some("compose_project"), Some(&project.name), None, ip.as_deref(), claims.key_id,
    ).await;
    security_hardening::audit_log(
        &state.db, "compose_project.remove", Some(&claims.email), ip.as_deref(),
        Some("compose_project"), Some(&project.name), None, None, "warning", claims.key_id,
    ).await;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ── Deploys ─────────────────────────────────────────────────────────────────

/// What a verified token adds to a deploy.
struct TokenUse<'a> {
    jti: &'a str,
    claims: &'a GithubClaims,
    key: Option<&'a str>,
}

enum Begun {
    Started { deploy_id: Uuid, project: Box<ComposeProject> },
    /// This `Idempotency-Key` already started a deploy.
    Repeat { deploy_id: Uuid, version: String },
}

async fn started_with_key(
    conn: &mut sqlx::PgConnection,
    project_id: Uuid,
    key: &str,
) -> Result<Option<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as("SELECT id, version FROM compose_project_deploys WHERE compose_project_id = $1 AND idempotency_key = $2")
        .bind(project_id)
        .bind(key)
        .fetch_optional(conn)
        .await
}

/// Take the deploy lock, spend the token and record the deploy, all or nothing.
/// An early return drops the transaction, which rolls it back.
async fn begin(
    db: &sqlx::PgPool,
    project_id: Uuid,
    version: &str,
    on_server: Option<&str>,
    token: Option<&TokenUse<'_>>,
) -> Result<Begun, ApiError> {
    let fail = |e| internal_error("compose project deploy lock", e);
    let mut tx = db.begin().await.map_err(fail)?;

    // The row lock makes starts of one project take turns, so a repeat that races
    // the first request finds its deploy below instead of a spent token.
    let locked: Option<Uuid> = sqlx::query_scalar("SELECT id FROM compose_projects WHERE id = $1 FOR UPDATE")
        .bind(project_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
    if locked.is_none() {
        return Err(not_found());
    }

    if let Some(t) = token {
        if let Some(key) = t.key
            && let Some((deploy_id, version)) = started_with_key(&mut tx, project_id, key).await.map_err(fail)?
        {
            return Ok(Begun::Repeat { deploy_id, version });
        }
        if !spend_jti(&mut tx, t.jti, t.claims.exp).await.map_err(fail)? {
            return Err(err(StatusCode::UNAUTHORIZED, "Rejected: this token has already started a deploy"));
        }
        // Pins the repository's numeric id on first use. No row when the trust was
        // disabled or changed since the token was checked against it.
        let trusted = sqlx::query(
            "UPDATE compose_project_oidc_trusts \
             SET repository_id = COALESCE(repository_id, $2), last_used_at = NOW() \
             WHERE compose_project_id = $1 AND enabled AND lower(repository) = lower($3) \
               AND (repository_id IS NULL OR repository_id = $2)",
        )
        .bind(project_id)
        .bind(&t.claims.repository_id)
        .bind(&t.claims.repository)
        .execute(&mut *tx)
        .await
        .map_err(fail)?;
        if trusted.rows_affected() == 0 {
            return Err(no_trust());
        }
    }

    sqlx::query(&format!(
        "UPDATE compose_project_deploys SET status = 'unknown', finished_at = NOW(), \
           error = 'The outcome of this deploy could not be recorded. Check the containers on the server.' \
         WHERE compose_project_id = $1 AND status = 'running' AND created_at < NOW() - INTERVAL '{ORPHANED_AFTER}'"
    ))
    .bind(project_id)
    .execute(&mut *tx)
    .await
    .map_err(fail)?;

    let deploy_id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO compose_project_deploys \
           (compose_project_id, version, previous_version, triggered_by, details, idempotency_key) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (compose_project_id) WHERE status = 'running' DO NOTHING RETURNING id",
    )
    .bind(project_id)
    .bind(version)
    .bind(on_server)
    .bind(if token.is_some() { TRIGGERED_BY_OIDC } else { TRIGGERED_BY_MANUAL })
    .bind(token.map(|t| t.claims.details()))
    .bind(token.and_then(|t| t.key))
    .fetch_optional(&mut *tx)
    .await
    .map_err(fail)?;
    let Some(deploy_id) = deploy_id else {
        return Err(err(StatusCode::CONFLICT, "Deploy already in progress"));
    };

    let project: ComposeProject = sqlx::query_as(
        "UPDATE compose_projects SET status = 'deploying', current_version = $2, \
           updated_at = NOW() WHERE id = $1 RETURNING *",
    )
    .bind(project_id)
    .bind(on_server)
    .fetch_one(&mut *tx)
    .await
    .map_err(fail)?;
    tx.commit().await.map_err(fail)?;
    Ok(Begun::Started { deploy_id, project: Box::new(project) })
}

/// Run a deploy that [`begin`] recorded, and record how it ended.
fn spawn_deploy(db: sqlx::PgPool, agent: AgentHandle, project: Box<ComposeProject>, deploy_id: Uuid, version: String) {
    tokio::spawn(async move {
        let answer = agent
            .post_long(
                "/compose-projects/deploy",
                Some(serde_json::json!({
                    "directory": project.directory,
                    "env_var": project.env_var,
                    "service": project.service,
                    "version": version,
                    "health_timeout_secs": project.health_timeout_secs,
                })),
                DEPLOY_WORK_SECS + 2 * project.health_timeout_secs.max(0) as u64,
            )
            .await;
        let outcome = outcome_of(answer);

        // A row left `running` blocks the project, so a database that is away for
        // a moment must not lose the outcome.
        for wait in [1, 5, 15, 60, 0] {
            match finish(&db, project.id, deploy_id, &version, &outcome).await {
                Ok(()) => break,
                Err(e) => tracing::error!("Could not record the end of Compose project deploy {deploy_id}: {e}"),
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }

        tracing::info!("Deploy of Compose project {} to {version}: {}", project.name, outcome.status);
        if let Some(why) = &outcome.error {
            report_failure(&db, &project, &version, &outcome, why).await;
        }
    });
}

async fn finish(
    db: &sqlx::PgPool,
    project_id: Uuid,
    deploy_id: Uuid,
    version: &str,
    outcome: &Outcome,
) -> Result<(), sqlx::Error> {
    let succeeded = outcome.status == "succeeded";
    let mut tx = db.begin().await?;
    // The project first, as `begin` does: the two never wait for each other.
    sqlx::query("SELECT 1 FROM compose_projects WHERE id = $1 FOR UPDATE").bind(project_id).execute(&mut *tx).await?;
    let recorded = sqlx::query(
        "UPDATE compose_project_deploys SET status = $2, previous_version = COALESCE($3, previous_version), \
           rolled_back = $4, error = $5, steps = $6, finished_at = NOW() \
         WHERE id = $1 AND status = 'running'",
    )
    .bind(deploy_id)
    .bind(outcome.status)
    .bind(&outcome.previous_version)
    .bind(outcome.rolled_back)
    .bind(&outcome.error)
    .bind(serde_json::to_value(&outcome.steps).unwrap_or_else(|_| serde_json::json!([])))
    .execute(&mut *tx)
    .await?;
    if recorded.rows_affected() == 1 {
        sqlx::query(
            "UPDATE compose_projects SET status = $2, current_version = COALESCE($3, current_version), \
               last_deployed_at = CASE WHEN $4 THEN NOW() ELSE last_deployed_at END, updated_at = NOW() \
             WHERE id = $1",
        )
        .bind(project_id)
        .bind(if succeeded { "idle" } else { "failed" })
        // After a failure the agent has put the previous version back in `.env`.
        .bind(if succeeded { Some(version) } else { outcome.previous_version.as_deref() })
        .bind(succeeded)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

async fn report_failure(db: &sqlx::PgPool, project: &ComposeProject, version: &str, outcome: &Outcome, why: &str) {
    let name = &project.name;
    let (title, what) = match outcome.status {
        "unknown" => ("Deploy outcome unknown", "may not have been deployed"),
        _ => ("Deploy failed", "could not be deployed"),
    };
    let message = format!(
        "Compose project '{name}' {what} to {version}: {why}{}",
        if outcome.rolled_back { " The previous version is running." } else { "" }
    );
    notifications::notify_panel(
        db, Some(project.user_id), &format!("{title}: {name}"), &message,
        "critical", "deploy", Some("/git-deploys"),
    ).await;
    if let Some(channels) = notifications::get_user_channels(db, project.user_id, None).await {
        let html = format!("<p>{}</p>", crate::helpers::html_escape(&message));
        notifications::send_notification(db, &channels, &format!("{title}: {name}"), &message, &html, None).await;
    }
}

/// Deploys run in a task of the process that started them, so after a start none
/// is running, and what became of those recorded as running is not known.
pub async fn finalize_running_on_startup(db: &sqlx::PgPool) {
    let orphaned = sqlx::query(
        "WITH orphaned AS (\
           UPDATE compose_project_deploys SET status = 'unknown', finished_at = NOW(), \
             error = 'The panel restarted during this deploy, so its outcome is not known. \
Check the containers on the server.' \
           WHERE status = 'running') \
         UPDATE compose_projects SET status = 'failed', updated_at = NOW() WHERE status = 'deploying'",
    )
    .execute(db)
    .await;
    match orphaned {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::warn!("{} Compose project deploy(s) were cut off by a panel restart", r.rows_affected());
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("Could not close interrupted Compose project deploys: {e}"),
    }
}

#[derive(Deserialize)]
pub struct DeployBody {
    pub version: String,
}

/// POST /api/compose-projects/{id}/deploy — move the project to a version.
pub async fn deploy(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<DeployBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    require_admin(&claims.role)?;
    let project = owned_project(&state, id, claims.sub).await?;
    let version = body.version.trim().to_string();
    if !is_valid_version(&version) {
        return Err(err(StatusCode::BAD_REQUEST, "Version must be an image tag such as 1.5.1"));
    }

    let agent = project_agent(&state, project.server_id, &project.name).await?;
    let on_server = inspect(&agent, &project.directory, &project.env_var, &project.service).await?;

    // In a task of its own: a caller that hangs up cancels this handler, and the
    // project must not be left locked with nothing deploying it.
    let deploy_id = run_to_completion(async move {
        let Begun::Started { deploy_id, project } = begin(&state.db, id, &version, on_server.as_deref(), None).await?
        else {
            return Err(err(StatusCode::CONFLICT, "Deploy already in progress"));
        };
        let name = project.name.clone();
        spawn_deploy(state.db.clone(), agent, project, deploy_id, version.clone());
        let ip = crate::routes::client_ip(&headers);
        activity::log_activity(
            &state.db, claims.sub, &claims.email, "compose_project.deploy",
            Some("compose_project"), Some(&name), Some(&format!("version={version}")), ip.as_deref(), claims.key_id,
        ).await;
        Ok(deploy_id)
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(serde_json::json!({ "deploy_id": deploy_id }))))
}

/// GET /api/compose-projects/{id}/deploys — newest first.
pub async fn deploys(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<ComposeProjectDeploy>>, ApiError> {
    require_admin(&claims.role)?;
    owned_project(&state, id, claims.sub).await?;
    let rows = sqlx::query_as(&format!(
        "{DEPLOY_SELECT} WHERE compose_project_id = $1 ORDER BY created_at DESC LIMIT 50"
    ))
    .bind(id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| internal_error("compose project deploys", e))?;
    Ok(Json(rows))
}

async fn project_deploy(state: &AppState, id: Uuid, deploy_id: Uuid) -> Result<ComposeProjectDeploy, ApiError> {
    sqlx::query_as(&format!("{DEPLOY_SELECT} WHERE id = $1 AND compose_project_id = $2"))
        .bind(deploy_id)
        .bind(id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| internal_error("compose project deploy", e))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "Unknown deploy"))
}

/// GET /api/compose-projects/{id}/deploys/{deploy_id}
pub async fn deploy_detail(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    Path((id, deploy_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<ComposeProjectDeploy>, ApiError> {
    require_admin(&claims.role)?;
    owned_project(&state, id, claims.sub).await?;
    Ok(Json(project_deploy(&state, id, deploy_id).await?))
}

// ── GitHub Actions (OIDC) ───────────────────────────────────────────────────

#[derive(Serialize, sqlx::FromRow)]
pub struct ProjectTrust {
    pub compose_project_id: Uuid,
    pub repository: String,
    pub repository_id: Option<String>,
    pub ref_pattern: String,
    pub environment: Option<String>,
    pub audience: String,
    pub enabled: bool,
    pub last_used_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

fn is_tag_pattern(s: &str) -> bool {
    s.strip_prefix("refs/tags/").is_some_and(|tag| !tag.is_empty())
}

/// GET /api/compose-projects/{id}/oidc — the trust policy, or `null` when there is none.
pub async fn get_trust(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_admin(&claims.role)?;
    owned_project(&state, id, claims.sub).await?;
    let trust: Option<ProjectTrust> =
        sqlx::query_as("SELECT * FROM compose_project_oidc_trusts WHERE compose_project_id = $1")
            .bind(id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| internal_error("compose project trust", e))?;
    Ok(trust_view(trust, &state.config.base_url))
}

/// PUT /api/compose-projects/{id}/oidc — create or replace the trust policy.
pub async fn put_trust(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<TrustBody>,
) -> Result<Json<ProjectTrust>, ApiError> {
    require_admin(&claims.role)?;
    let project = owned_project(&state, id, claims.sub).await?;
    let CheckedTrust { repository, ref_pattern, environment, audience, enabled } =
        body.checked(&state.config.base_url)?;
    let Some(ref_pattern) = ref_pattern.filter(|p| is_tag_pattern(p)) else {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "Ref must be a tag such as 'refs/tags/v*': the version to deploy is read from the tag",
        ));
    };

    // Changing the repository drops the pinned id: it belonged to the old one.
    let trust: ProjectTrust = sqlx::query_as(
        "INSERT INTO compose_project_oidc_trusts AS t \
           (compose_project_id, repository, ref_pattern, environment, audience, enabled) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (compose_project_id) DO UPDATE SET \
           repository_id = CASE WHEN lower(t.repository) = lower(EXCLUDED.repository) THEN t.repository_id END, \
           repository = EXCLUDED.repository, ref_pattern = EXCLUDED.ref_pattern, \
           environment = EXCLUDED.environment, audience = EXCLUDED.audience, \
           enabled = EXCLUDED.enabled, updated_at = NOW() \
         RETURNING *",
    )
    .bind(id)
    .bind(&repository)
    .bind(&ref_pattern)
    .bind(&environment)
    .bind(&audience)
    .bind(enabled)
    .fetch_one(&state.db)
    .await
    .map_err(|e| internal_error("compose project trust", e))?;

    let ip = crate::routes::client_ip(&headers);
    let details = format!(
        "repository={repository} ref={ref_pattern} environment={} enabled={enabled}",
        environment.as_deref().unwrap_or("(any)"),
    );
    activity::log_activity(
        &state.db, claims.sub, &claims.email, "compose_project.oidc_trust.set",
        Some("compose_project"), Some(&project.name), Some(&details), ip.as_deref(), claims.key_id,
    ).await;
    security_hardening::audit_log(
        &state.db, "compose_project.oidc_trust.set", Some(&claims.email), ip.as_deref(),
        Some("compose_project"), Some(&project.name), Some(&details), None, "warning", claims.key_id,
    ).await;
    Ok(Json(trust))
}

/// DELETE /api/compose-projects/{id}/oidc — remove the trust policy.
pub async fn delete_trust(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_admin(&claims.role)?;
    let project = owned_project(&state, id, claims.sub).await?;
    sqlx::query("DELETE FROM compose_project_oidc_trusts WHERE compose_project_id = $1")
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(|e| internal_error("compose project trust", e))?;
    let ip = crate::routes::client_ip(&headers);
    activity::log_activity(
        &state.db, claims.sub, &claims.email, "compose_project.oidc_trust.remove",
        Some("compose_project"), Some(&project.name), None, ip.as_deref(), claims.key_id,
    ).await;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Uniform for "no such project", "no policy" and "policy disabled", so an
/// unauthenticated caller learns nothing about which ids exist.
fn no_trust() -> ApiError {
    err(StatusCode::NOT_FOUND, "No GitHub OIDC trust is configured for this project")
}

async fn verify(state: &AppState, headers: &HeaderMap, id: Uuid) -> Result<(ComposeProject, GithubClaims), ApiError> {
    let token = required_bearer(headers)?;
    let trust: ProjectTrust =
        sqlx::query_as("SELECT * FROM compose_project_oidc_trusts WHERE compose_project_id = $1 AND enabled")
            .bind(id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| internal_error("oidc verify", e))?
            .ok_or_else(no_trust)?;
    let claims = verified_claims(token, &trust.audience).await?;
    let project: ComposeProject = sqlx::query_as("SELECT * FROM compose_projects WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| internal_error("oidc verify", e))?
        .ok_or_else(no_trust)?;

    let policy = Policy {
        repository: &trust.repository,
        repository_id: trust.repository_id.as_deref(),
        ref_pattern: &trust.ref_pattern,
        environment: trust.environment.as_deref(),
    };
    if let Some(why) = claims_refusal(&policy, &claims) {
        return Err(refused(&project, &why));
    }
    Ok((project, claims))
}

fn refused(project: &ComposeProject, why: &str) -> ApiError {
    tracing::warn!("GitHub OIDC deploy of Compose project {} refused: {why}", project.name);
    err(StatusCode::FORBIDDEN, &format!("Rejected: {why}"))
}

fn accepted(id: Uuid, deploy_id: Uuid, name: &str, version: &str) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "deploy_id": deploy_id,
            "name": name,
            "version": version,
            "status_url": format!("/api/oidc/github/compose-projects/{id}/deploys/{deploy_id}"),
            "message": "Deployment started",
        })),
    )
}

/// POST /api/oidc/github/compose-projects/{id}/deploy — deploy the version the
/// token's tag names. The request body is not read.
///
/// With an `Idempotency-Key` header, a repeat answers with the deploy the first
/// request started: the caller may never have seen that answer.
pub async fn oidc_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let (project, claims) = verify(&state, &headers, id).await?;
    // See `deploy`: a caller that hangs up must cancel nothing.
    run_to_completion(oidc_start(state, headers, project, claims)).await
}

async fn oidc_start(
    state: AppState,
    headers: HeaderMap,
    project: ComposeProject,
    claims: GithubClaims,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let id = project.id;
    let Some(jti) = claims.jti.as_deref() else {
        return Err(err(StatusCode::UNAUTHORIZED, "Rejected: token has no jti"));
    };

    // Before anything that can refuse: a repeat asks about a deploy that already
    // started, and may well carry the token that started it.
    let key = idempotency_key(&headers);
    if let Some(key) = key.as_deref() {
        let mut conn = state.db.acquire().await.map_err(|e| internal_error("oidc deploy", e))?;
        if let Some((deploy_id, version)) =
            started_with_key(&mut conn, id, key).await.map_err(|e| internal_error("oidc deploy", e))?
        {
            return Ok(accepted(id, deploy_id, &project.name, &version));
        }
    }

    let version = version_from_ref(&claims.git_ref, &project.tag_prefix).map_err(|why| refused(&project, &why))?;

    let agent = project_agent(&state, project.server_id, &project.name).await?;
    let on_server = inspect(&agent, &project.directory, &project.env_var, &project.service)
        .await
        .map_err(|(status, body)| {
            tracing::warn!("GitHub OIDC deploy of Compose project {} refused: {}", project.name, body.0);
            if status == StatusCode::UNPROCESSABLE_ENTITY {
                // The reason names paths and settings of the server, and a workflow
                // log is public for a public repository.
                err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "The project cannot be deployed as it is on the server. Deploy it from the panel to see why.",
                )
            } else {
                (status, body)
            }
        })?;

    let token = TokenUse { jti, claims: &claims, key: key.as_deref() };
    let (deploy_id, project) = match begin(&state.db, id, &version, on_server.as_deref(), Some(&token)).await? {
        Begun::Started { deploy_id, project } => (deploy_id, project),
        Begun::Repeat { deploy_id, version } => return Ok(accepted(id, deploy_id, &project.name, &version)),
    };
    let (owner, name) = (project.user_id, project.name.clone());
    spawn_deploy(state.db.clone(), agent, project, deploy_id, version.clone());

    let email: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
        .bind(owner)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let details = claims.details();
    let ip = crate::routes::client_ip(&headers);
    activity::log_activity(
        &state.db, owner, &email, "compose_project.oidc_deploy",
        Some("compose_project"), Some(&name), Some(&details), ip.as_deref(), None,
    ).await;
    tracing::info!("GitHub OIDC deploy of Compose project {name} started: {details}");
    Ok(accepted(id, deploy_id, &name, &version))
}

/// The steps as a CI job may see them. Their output can contain a credential, and
/// a workflow log is public for a public repository.
fn public_steps(steps: &serde_json::Value) -> Vec<serde_json::Value> {
    let steps = steps.as_array().map(Vec::as_slice).unwrap_or_default();
    steps
        .iter()
        .map(|s| serde_json::json!({ "step": s["step"], "label": s["label"], "status": s["status"] }))
        .collect()
}

/// GET /api/oidc/github/compose-projects/{id}/deploys/{deploy_id} — progress of a
/// deploy that a workflow started.
pub async fn oidc_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, deploy_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify(&state, &headers, id).await?;
    let d = project_deploy(&state, id, deploy_id).await?;
    if d.triggered_by != TRIGGERED_BY_OIDC {
        return Err(err(StatusCode::NOT_FOUND, "Unknown deploy"));
    }
    Ok(Json(serde_json::json!({
        "deploy_id": d.id,
        "state": d.status,
        "steps": public_steps(&d.steps),
        "version": d.version,
        "previous_version": d.previous_version,
        "rolled_back": d.rolled_back,
        "commit": null,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comes_from_the_tag() {
        assert_eq!(version_from_ref("refs/tags/v1.5.1", "v").as_deref(), Ok("1.5.1"));
        assert_eq!(version_from_ref("refs/tags/v1.5.1", "").as_deref(), Ok("v1.5.1"));
        assert_eq!(version_from_ref("refs/tags/api/v2.0", "api/v").as_deref(), Ok("2.0"));
        // Only one prefix is removed.
        assert_eq!(version_from_ref("refs/tags/vv1", "v").as_deref(), Ok("v1"));
    }

    #[test]
    fn a_ref_that_names_no_version_says_why() {
        assert!(version_from_ref("refs/heads/v1.5.1", "v").unwrap_err().contains("not a tag"));
        assert!(version_from_ref("refs/tags/1.5.1", "v").unwrap_err().contains("does not start with 'v'"));
        assert!(version_from_ref("refs/tags/v", "v").unwrap_err().contains("not a valid image tag"));
        assert!(version_from_ref("refs/tags/v1/2", "v").is_err());
        assert!(version_from_ref("refs/tags/v1+build", "v").is_err());
        assert!(version_from_ref("refs/tags/v-1", "v").is_err());
        assert!(version_from_ref("", "").is_err());
    }

    #[test]
    fn versions() {
        for ok in ["1.5.1", "_x", "latest", "1.0-rc.1", &"a".repeat(128)] {
            assert!(is_valid_version(ok), "{ok}");
        }
        for bad in ["", ".1", "-1", "1 2", "1\n2", "a:b", "a@b", "$(id)", "é", &"a".repeat(129)] {
            assert!(!is_valid_version(bad), "{bad:?}");
        }
    }

    #[test]
    fn only_tags_can_be_trusted() {
        assert!(is_tag_pattern("refs/tags/v*"));
        assert!(is_tag_pattern("refs/tags/v1.0.0"));
        assert!(!is_tag_pattern("refs/tags/"));
        assert!(!is_tag_pattern("refs/heads/main"));
        assert!(!is_tag_pattern("refs/tags"));
    }

    fn body() -> ProjectBody {
        ProjectBody {
            name: "my-app".into(),
            server_id: None,
            directory: "/home/ubuntu/projects/my-app/".into(),
            env_var: "IMAGE_TAG".into(),
            service: "app".into(),
            tag_prefix: "v".into(),
            health_timeout_secs: 120,
        }
    }

    #[test]
    fn settings_are_normalised_and_checked() {
        let ok = body().checked().unwrap_or_else(|_| panic!("refused"));
        assert_eq!(ok.directory, "/home/ubuntu/projects/my-app");
        let refused = |change: fn(&mut ProjectBody)| {
            let mut b = body();
            change(&mut b);
            b.checked().is_err()
        };
        assert!(refused(|b| b.name = "a b".into()));
        assert!(refused(|b| b.directory = "relative".into()));
        assert!(refused(|b| b.directory = "/".into()));
        assert!(refused(|b| b.directory = "/srv/../etc".into()));
        assert!(refused(|b| b.directory = "/srv/a\nb".into()));
        assert!(refused(|b| b.env_var = "1TAG".into()));
        assert!(refused(|b| b.env_var = "".into()));
        assert!(refused(|b| b.env_var = "A=B".into()));
        assert!(refused(|b| b.env_var = "A".repeat(65)));
        assert!(refused(|b| b.service = "-app".into()));
        assert!(refused(|b| b.service = "".into()));
        assert!(refused(|b| b.tag_prefix = "v ersion".into()));
        assert!(refused(|b| b.tag_prefix = "v".repeat(33)));
        assert!(refused(|b| b.health_timeout_secs = 9));
        assert!(refused(|b| b.health_timeout_secs = 901));
        assert!(!refused(|b| b.tag_prefix = "".into()));
    }

    #[test]
    fn an_answer_that_never_came_is_not_a_failure() {
        let status = |e| outcome_of(Err(e)).status;
        assert_eq!(status(AgentError::Request("timed out".into())), "unknown");
        assert_eq!(status(AgentError::Connection("reset".into())), "unknown");
        assert_eq!(status(AgentError::Status(500, "{}".into())), "unknown");
        assert_eq!(outcome_of(Ok(serde_json::json!({}))).status, "unknown");
        assert_eq!(status(AgentError::Response("connection closed".into())), "unknown");
        // Declined, or never asked: nothing changed on the server.
        assert_eq!(status(AgentError::Status(409, r#"{"error":"busy"}"#.into())), "failed");
        let declined = outcome_of(Err(AgentError::Status(422, r#"{"error":"no .env"}"#.into())));
        assert_eq!((declined.status, declined.error.as_deref()), ("failed", Some("no .env")));
        assert_eq!(status(AgentError::Status(404, String::new())), "failed");
        assert_eq!(status(AgentError::CircuitOpen("open".into())), "failed");
    }

    #[test]
    fn an_empty_previous_version_is_none() {
        let o = outcome_of(Ok(serde_json::json!({ "success": true, "previous_version": "" })));
        assert_eq!(o.previous_version, None);
    }

    #[test]
    fn nul_bytes_do_not_reach_the_database() {
        let o = outcome_of(Ok(serde_json::json!({
            "success": false, "rolled_back": true, "previous_version": "1.0", "error": "a\u{0}b",
            "steps": [{ "step": "up", "label": "Start", "status": "error", "output": "x\u{0}y" }],
        })));
        assert_eq!(o.status, "failed");
        assert!(o.rolled_back);
        assert_eq!(o.error.as_deref(), Some("ab"));
        assert_eq!(o.steps[0].output.as_deref(), Some("xy"));
    }

    #[test]
    fn step_output_never_reaches_a_workflow_log() {
        let steps = serde_json::json!([{ "step": "pull", "label": "Pull", "status": "error", "output": "token=s3cret" }]);
        let out = serde_json::to_string(&public_steps(&steps)).unwrap_or_default();
        assert!(out.contains("Pull") && !out.contains("s3cret") && !out.contains("output"));
    }
}
