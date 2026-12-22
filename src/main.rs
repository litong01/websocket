//! WebSocket server: Kinde auth, rooms (name + password), join then broadcast.

mod auth;
mod config;
mod room;
mod ws;

use axum::{
    extract::{ws::WebSocketUpgrade, State},
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get},
    Router,
};
use axum_extra::TypedHeader;
use headers::{authorization::Bearer, Authorization};
use std::sync::Arc;
use tokio::sync::RwLock;
use tower_http::cors::{Any, CorsLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::auth::{KindeManagementClient, KindeValidator};
use crate::config::Config;
use crate::room::RoomStore;
use crate::ws::handle_socket;

#[derive(Clone)]
struct AppState {
    validator: Arc<KindeValidator>,
    kinde_mgmt: Option<Arc<KindeManagementClient>>,
    store: Arc<RwLock<RoomStore>>,
    idle_timeout_secs: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = Config::from_env();
    let validator = Arc::new(KindeValidator::new(
        &config.kinde_domain,
        config.kinde_audience.clone(),
    ));
    validator.refresh_jwks().await?;

    let kinde_mgmt = match (config.kinde_m2m_client_id, config.kinde_m2m_client_secret) {
        (Some(client_id), Some(client_secret)) => Some(Arc::new(KindeManagementClient::new(
            &config.kinde_domain,
            client_id,
            client_secret,
        ))),
        _ => {
            tracing::warn!(
                "KINDE_M2M_CLIENT_ID / KINDE_M2M_CLIENT_SECRET not set; DELETE /account will return 503"
            );
            None
        }
    };

    let store = Arc::new(RwLock::new(RoomStore::new()));
    let state = AppState {
        validator,
        kinde_mgmt,
        store,
        idle_timeout_secs: config.idle_timeout_secs,
    };

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::DELETE, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]);

    let app = Router::new()
        .route("/time", get(time_handler))
        .route("/ws", get(ws_handler))
        .route("/account", delete(delete_account_handler))
        .layer(cors)
        .with_state(state);

    let addr = format!("{}:{}", config.host, config.port);
    tracing::info!("listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    auth: Option<TypedHeader<Authorization<Bearer>>>,
    State(state): State<AppState>,
) -> Response {
    let auth = match auth {
        Some(TypedHeader(a)) => a,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                "missing Authorization: Bearer <token> header",
            )
                .into_response();
        }
    };
    let token = auth.token().to_string();
    ws.on_upgrade(move |socket| {
        handle_socket(
            socket,
            token,
            state.validator,
            state.store,
            state.idle_timeout_secs,
        )
    })
    .into_response()
}

/// Delete the authenticated user's own Kinde account via the Kinde Management API.
async fn delete_account_handler(
    auth: Option<TypedHeader<Authorization<Bearer>>>,
    State(state): State<AppState>,
) -> Response {
    let auth = match auth {
        Some(TypedHeader(a)) => a,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                "missing Authorization: Bearer <token> header",
            )
                .into_response();
        }
    };

    let claims = match state.validator.validate(auth.token()).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("delete_account auth failed: {}", e);
            return (StatusCode::UNAUTHORIZED, "invalid or expired token").into_response();
        }
    };

    let mgmt = match state.kinde_mgmt {
        Some(ref m) => m,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "account deletion is not configured",
            )
                .into_response();
        }
    };

    match mgmt.delete_user(&claims.sub).await {
        Ok(()) => {
            tracing::info!(user_id = %claims.sub, "deleted Kinde user account");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            tracing::error!(user_id = %claims.sub, "failed to delete Kinde user: {}", e);
            (StatusCode::BAD_GATEWAY, "failed to delete account").into_response()
        }
    }
}

/// Server time in UTC (ISO 8601). No auth required. Use for client clock sync.
async fn time_handler() -> impl IntoResponse {
    #[derive(serde::Serialize)]
    struct TimeResponse {
        utc: String,
    }
    let utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    axum::Json(TimeResponse { utc })
}
