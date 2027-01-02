//! Compose projects that already exist in a folder on this server. Everything
//! that touches the folder runs in [`compose_project`]'s own unit; these routes
//! only pass the request on.

use axum::{http::StatusCode, routing::post, Json, Router};

use super::AppState;
use crate::services::compose_project::{self, Action, DeployRequest, Reply, Target};

type Answer = (StatusCode, Json<serde_json::Value>);

fn answer(result: Result<Reply, String>) -> Answer {
    match result {
        Ok(reply) => (
            StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(reply.body),
        ),
        Err(e) => {
            tracing::error!("Compose project: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": e })))
        }
    }
}

/// POST /compose-projects/inspect — Check a project's settings, change nothing.
async fn inspect(Json(body): Json<Target>) -> Answer {
    answer(compose_project::outside_sandbox(&Action::Inspect(body)).await)
}

/// POST /compose-projects/deploy — Move a project to another version.
async fn deploy(Json(body): Json<DeployRequest>) -> Answer {
    tracing::info!("Compose project deploy: {:?} to {:?}", body.target.directory, body.version);
    answer(compose_project::outside_sandbox(&Action::Deploy(body)).await)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/compose-projects/inspect", post(inspect))
        .route("/compose-projects/deploy", post(deploy))
}
