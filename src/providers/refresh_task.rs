use std::time::Duration;

use crate::core::error::RefreshError;
use crate::core::model::ProviderKind;
use crate::core::state::{load_snapshot, AppState};
use crate::providers::adapter::{adapter_for, Credentials};
use crate::providers::queries::get_oauth_state;
use crate::providers::refresh_lock::{refresh_and_persist, with_refresh_lock};

const TICK: Duration = Duration::from_secs(6 * 60 * 60); // every 6 hours

pub fn spawn_background_refresh(state: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK);
        loop {
            interval.tick().await;
            refresh_due_providers(&state).await;
        }
    });
}

pub async fn refresh_due_providers(state: &AppState) {
    let snapshot = match load_snapshot(&state.db).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "background refresh: snapshot load failed");
            return;
        }
    };

    for provider in snapshot.providers.iter() {
        if !matches!(provider.kind, ProviderKind::OauthCodex) {
            continue;
        }
        let os = match get_oauth_state(&state.db, &provider.id).await {
            Ok(Some(os)) => os,
            _ => continue,
        };
        let creds = Credentials::from_provider_and_oauth(provider, Some(os));
        let adapter = adapter_for(provider, state.http.clone());
        // Refresh unconditionally, not only when the access token is near
        // expiry. A ended/revoked login (OpenAI's `refresh_token_invalidated`)
        // kills the refresh token while `access_expires_at` can still be days
        // away, so gating on expiry would leave a dead login undetected - and
        // shown "healthy" - until a live request happened to hit a 401. A
        // refresh per tick is the same rotate-and-persist the reactive path
        // does (under the same lock), and it also keeps the login alive.
        let result = with_refresh_lock(&state.refresh_locks, &provider.id, || async {
            refresh_and_persist(state, provider, adapter.as_ref(), &creds).await
        })
        .await;
        match result {
            Ok(_) => tracing::info!(provider = %provider.id, "background token refresh ok"),
            Err(RefreshError::InvalidGrant) => {
                // Permanent failure - the refresh token is dead and re-auth is required.
                // Mirrors the reactive refresh path in proxy::flow so a background-
                // discovered invalid_grant is just as visible via /admin/providers/:id/state
                // as one discovered by a live request.
                // Credential-level failure - dooms every model this
                // provider backs, not just whichever runtime_key exists
                // today. Models it hasn't served a request for yet have no
                // entry to mark here; they self-detect the same dead
                // credential on their own first live request instead.
                crate::core::runtime::mark_provider_misconfigured(&state.runtime, &provider.id);
                tracing::warn!(provider = %provider.id, "background token refresh: invalid_grant, re-auth required");
            }
            Err(e) => {
                tracing::warn!(provider = %provider.id, error = %e, "background token refresh failed")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::init_pool;
    use crate::core::state::{AppState, ConfigSnapshot, SecretOrigin};
    use std::sync::Arc;
    use std::time::Duration;

    async fn state_with(db: sqlx::SqlitePool) -> AppState {
        let cfg = crate::core::config::Config {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            sqlite_path: ":memory:".into(),
            shared_secret: "s".into(),
            seed_path: None,
            connect_timeout: Duration::from_secs(1),
            ttfb_timeout: Duration::from_secs(1),
            idle_timeout: Duration::from_secs(1),
            max_body_bytes: 1024,
            drain_timeout: Duration::from_secs(1),
            dataset_log_dir: std::path::PathBuf::from("dataset-logs"),
            media: Default::default(),
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (dataset_tx, _dataset_rx) = tokio::sync::mpsc::channel(8);
        AppState {
            db,
            http: reqwest::Client::new(),
            shared_secret: Arc::new(arc_swap::ArcSwap::from_pointee(cfg.shared_secret.clone())),
            config: Arc::new(cfg),
            secret_origin: SecretOrigin::SidecarFile,
            require_shared_secret: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            auth_mode_origin: crate::core::state::AuthModeOrigin::Default,
            snapshot: Arc::new(arc_swap::ArcSwap::from_pointee(ConfigSnapshot {
                providers: vec![],
                pools: vec![],
            })),
            runtime: Arc::new(dashmap::DashMap::new()),
            log_tx: tx,
            dataset_log_tx: dataset_tx,
            refresh_locks: Arc::new(dashmap::DashMap::new()),
            login_attempts: Arc::new(dashmap::DashMap::new()),
            discovered_models: Arc::new(dashmap::DashMap::new()),
            pool_rotation: Arc::new(dashmap::DashMap::new()),
            cf_access: None,
            media: Default::default(),
        }
    }

    #[tokio::test]
    async fn dead_login_is_flagged_even_when_the_access_token_is_not_near_expiry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                "{\"error\":{\"code\":\"refresh_token_invalidated\",\"message\":\"Your session has ended.\"}}",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let db = init_pool(":memory:").await.unwrap();
        let now = chrono::Utc::now();
        let provider = crate::core::model::Provider {
            id: "cx".into(),
            name: "cx".into(),
            wire_format: crate::core::model::WireFormat::OpenAi,
            kind: ProviderKind::OauthCodex,
            base_url: None,
            api_key: None,
            upstream_model: "gpt-5.5".into(),
            dataset_logging: false,
            default_reasoning_effort: None,
            created_at: now,
            updated_at: now,
        };
        crate::providers::queries::insert_provider(&db, &provider).await.unwrap();
        // Access token valid for days: needs_refresh() would say "no".
        crate::providers::queries::upsert_oauth_tokens(
            &db,
            "cx",
            Some("at"),
            Some("rt"),
            None,
            Some(now + chrono::Duration::days(5)),
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let state = state_with(db.clone()).await;

        let _env = crate::providers::adapter::codex::refresh::TOKEN_URL_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var("CODEX_TOKEN_URL", format!("{}/oauth/token", server.uri()));
        refresh_due_providers(&state).await;
        std::env::remove_var("CODEX_TOKEN_URL");

        let os = get_oauth_state(&db, "cx").await.unwrap().unwrap();
        assert!(os.needs_reauth_at.is_some(), "dead login must be flagged");
    }

    #[tokio::test]
    async fn refresh_due_providers_no_codex_is_noop() {
        let db = init_pool(":memory:").await.unwrap();
        let state = state_with(db).await;
        // No oauth_codex providers -> should complete without error/panic.
        refresh_due_providers(&state).await;
    }
}
