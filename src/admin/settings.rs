use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::core::config;
use crate::core::error::AppError;
use crate::core::state::{AppState, AuthModeOrigin, SecretOrigin};
use crate::telemetry::dataset_prune::{self, PruneStatus};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/admin/settings/shared-secret",
            get(get_shared_secret).patch(patch_shared_secret),
        )
        .route(
            "/admin/settings/auth-mode",
            get(get_auth_mode).patch(patch_auth_mode),
        )
        .route("/admin/settings/security-status", get(get_security_status))
        .route("/admin/settings/images", get(get_images).patch(patch_images))
        .route(
            "/admin/settings/dataset-prune",
            get(get_dataset_prune).patch(patch_dataset_prune),
        )
        .route("/admin/settings/dataset-prune/run", post(run_dataset_prune))
}

#[derive(Debug, Deserialize)]
struct DatasetPrunePatch {
    enabled: Option<bool>,
    interval_hours: Option<u32>,
    min_age_days: Option<u32>,
    keep_original: Option<bool>,
}

async fn get_dataset_prune(State(s): State<AppState>) -> Result<Json<PruneStatus>, AppError> {
    dataset_prune::status(&s.db)
        .await
        .map(Json)
        .map_err(|e| AppError::Internal(e.to_string()))
}

async fn patch_dataset_prune(
    State(s): State<AppState>,
    Json(body): Json<DatasetPrunePatch>,
) -> Result<Json<PruneStatus>, AppError> {
    let mut cur = dataset_prune::load_settings(&s.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if let Some(v) = body.enabled {
        cur.enabled = v;
    }
    if let Some(v) = body.keep_original {
        cur.keep_original = v;
    }
    if let Some(v) = body.interval_hours {
        if !(1..=dataset_prune::MAX_INTERVAL_HOURS).contains(&v) {
            return Err(AppError::BadRequest(format!(
                "interval_hours must be between 1 and {}",
                dataset_prune::MAX_INTERVAL_HOURS
            )));
        }
        cur.interval_hours = v;
    }
    if let Some(v) = body.min_age_days {
        if !(1..=dataset_prune::MAX_MIN_AGE_DAYS).contains(&v) {
            return Err(AppError::BadRequest(format!(
                "min_age_days must be between 1 and {}",
                dataset_prune::MAX_MIN_AGE_DAYS
            )));
        }
        cur.min_age_days = v;
    }
    dataset_prune::save_settings(&s.db, &cur)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    get_dataset_prune(State(s)).await
}

/// Runs one pass now (ignoring `enabled` and the schedule, honouring
/// `min_age_days`); 409 while another pass is still running.
async fn run_dataset_prune(State(s): State<AppState>) -> Result<Json<PruneStatus>, AppError> {
    match dataset_prune::run_once(&s).await {
        Ok(Some(_)) => get_dataset_prune(State(s)).await,
        Ok(None) => Err(AppError::Conflict("a prune is already running".to_string())),
        Err(e) => Err(AppError::Internal(e.to_string())),
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ImagesSettings {
    images_enabled: bool,
}

async fn get_images(State(s): State<AppState>) -> Json<ImagesSettings> {
    Json(ImagesSettings { images_enabled: s.media.images_enabled() })
}

/// Off by default: image generation drains Codex subscription quota fast.
async fn patch_images(
    State(s): State<AppState>,
    Json(body): Json<ImagesSettings>,
) -> Result<Json<ImagesSettings>, AppError> {
    crate::core::settings::set_bool(&s.db, crate::media::IMAGES_ENABLED_SETTING, body.images_enabled)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    s.media
        .images_enabled
        .store(body.images_enabled, std::sync::atomic::Ordering::Relaxed);
    Ok(Json(body))
}

#[derive(Debug, Deserialize)]
struct SharedSecretQuery {
    #[serde(default)]
    reveal: bool,
}

#[derive(Debug, Deserialize)]
struct SharedSecretPatch {
    shared_secret: String,
}

#[derive(Debug, Serialize)]
struct SharedSecretResponse {
    shared_secret: String,
    masked: bool,
    origin: SecretOrigin,
}

#[derive(Debug, Serialize)]
struct AuthModeResponse {
    require_shared_secret: bool,
    origin: AuthModeOrigin,
}

#[derive(Debug, Deserialize)]
struct AuthModePatch {
    require_shared_secret: bool,
}

fn mask_secret(secret: &str) -> String {
    let tail = secret
        .chars()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();

    if tail.is_empty() {
        "***".to_string()
    } else {
        format!("***{tail}")
    }
}

fn shared_secret_response(
    secret: &str,
    reveal: bool,
    origin: SecretOrigin,
) -> SharedSecretResponse {
    SharedSecretResponse {
        shared_secret: if reveal {
            secret.to_string()
        } else {
            mask_secret(secret)
        },
        masked: !reveal,
        origin,
    }
}

async fn get_shared_secret(
    State(s): State<AppState>,
    Query(q): Query<SharedSecretQuery>,
) -> Result<Json<SharedSecretResponse>, AppError> {
    let secret = s.shared_secret.load();
    Ok(Json(shared_secret_response(
        secret.as_str(),
        q.reveal,
        s.secret_origin,
    )))
}

/// Whether either fast-path default from onboarding (see
/// `core::config::DEFAULT_SHARED_SECRET`/`DEFAULT_ADMIN_PASSWORD`) is still
/// in place - drives the admin UI's warning banner (frontend App.tsx). Never
/// exposes either secret's value, only these two booleans.
#[derive(Debug, Serialize)]
struct SecurityStatusResponse {
    shared_secret_is_default: bool,
    admin_password_is_default: bool,
    require_shared_secret: bool,
    listen_addr_is_loopback: bool,
}

async fn get_security_status(
    State(s): State<AppState>,
) -> Result<Json<SecurityStatusResponse>, AppError> {
    let shared_secret_is_default = s.shared_secret.load().as_str() == config::DEFAULT_SHARED_SECRET;
    let admin_password_is_default = crate::onboarding::admin_password_is_default(&s.db)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(Json(SecurityStatusResponse {
        shared_secret_is_default,
        admin_password_is_default,
        require_shared_secret: s
            .require_shared_secret
            .load(std::sync::atomic::Ordering::Relaxed),
        listen_addr_is_loopback: config::listen_addr_is_loopback(&s.config.listen_addr),
    }))
}

async fn get_auth_mode(State(s): State<AppState>) -> Result<Json<AuthModeResponse>, AppError> {
    Ok(Json(AuthModeResponse {
        require_shared_secret: s
            .require_shared_secret
            .load(std::sync::atomic::Ordering::Relaxed),
        origin: s.auth_mode_origin,
    }))
}

async fn patch_auth_mode(
    State(s): State<AppState>,
    Json(body): Json<AuthModePatch>,
) -> Result<Json<AuthModeResponse>, AppError> {
    if matches!(s.auth_mode_origin, AuthModeOrigin::Env) {
        return Err(AppError::Conflict(
            "ROUTER_REQUIRE_SHARED_SECRET is set; change or unset the environment variable instead"
                .to_string(),
        ));
    }

    crate::core::settings::set_bool(&s.db, "require_shared_secret", body.require_shared_secret)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    s.require_shared_secret.store(
        body.require_shared_secret,
        std::sync::atomic::Ordering::Relaxed,
    );

    Ok(Json(AuthModeResponse {
        require_shared_secret: body.require_shared_secret,
        origin: s.auth_mode_origin,
    }))
}

/// SEC-14: the shared secret is the admin credential; the generated one is
/// 64 hex chars. Env-provided secrets aren't checked (operator's call).
pub const MIN_SHARED_SECRET_LEN: usize = 32;

async fn patch_shared_secret(
    State(s): State<AppState>,
    Json(body): Json<SharedSecretPatch>,
) -> Result<Json<SharedSecretResponse>, AppError> {
    if matches!(s.secret_origin, SecretOrigin::Env) {
        return Err(AppError::Conflict(
            "ROUTER_SHARED_SECRET is set; change or unset the environment variable instead"
                .to_string(),
        ));
    }

    let new_secret = body.shared_secret.trim().to_string();
    if new_secret.chars().count() < MIN_SHARED_SECRET_LEN {
        return Err(AppError::BadRequest(format!(
            "shared_secret must be at least {MIN_SHARED_SECRET_LEN} characters              (it is the admin credential)"
        )));
    }

    config::persist_secret(&s.config.sqlite_path, &new_secret)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    s.shared_secret.store(Arc::new(new_secret.clone()));

    Ok(Json(shared_secret_response(
        &new_secret,
        false,
        s.secret_origin,
    )))
}
