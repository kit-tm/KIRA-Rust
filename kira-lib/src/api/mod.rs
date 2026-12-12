//! REST-Server implementation

use std::{
    net::SocketAddr,
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    routing::get,
};
use kira_r2kad::{
    domain::protocol_event::DebugEvent,
    use_cases::ApiEvent,
};
use tokio::{
    sync::mpsc,
    time::timeout,
};
#[cfg(feature = "swagger_doc")]
use utoipa::OpenApi;
#[cfg(feature = "swagger_doc")]
use utoipa_swagger_ui::SwaggerUi;

/// How long a request waits for the answer of the R²/KAD instance.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Starts a REST API-server based on the provided [ApiConfig].
///
/// The routes are defined as follows:
///   - GET `/_dev/uln-table`, `/_dev/routing-table`, `/_dev/vicinity-graph`: Debug dumps.
///
/// The routes are documented with the [OpenAPI Specification](https://swagger.io/resources/open-api/).
/// To view this documentation use the route `/swagger-ui/`.
///
/// # Arguments
///
/// * `api_config` - The [ApiConfig] containing the server configuration.
pub async fn start_http_server(api_config: ApiConfig) {
    log::info!("Starting api server on {}...", api_config.address);

    let api_state = ApiState {
        sender: api_config.sender,
    };

    #[cfg(feature = "swagger_doc")]
    let swagger = SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", ApiDoc::openapi());

    let app: Router<ApiState> = Router::new();

    #[cfg(feature = "swagger_doc")]
    let app = app.merge(swagger);

    let app = app
        .route("/_dev/uln-table", get(dump_un_table))
        .route("/_dev/routing-table", get(dump_routing_table))
        .route("/_dev/vicinity-graph", get(dump_vicinity_graph))
        .with_state(api_state);

    let listener = tokio::net::TcpListener::bind(&api_config.address)
        .await
        .unwrap();
    axum::serve(listener, app.into_make_service())
        .await
        .unwrap()
}

#[cfg(feature = "swagger_doc")]
#[derive(OpenApi)]
#[openapi(
    paths(),
    tags(
        (name = "", description = "")
    )
)]
struct ApiDoc;

#[derive(Clone)]
struct ApiState {
    sender: mpsc::Sender<DebugEvent>,
}

/// The configuration for the API-Server used by [start_http_server].
pub struct ApiConfig {
    address: SocketAddr,
    sender: mpsc::Sender<DebugEvent>,
}

impl ApiConfig {
    /// Creates a new `ApiConfig` instance.
    ///
    /// # Arguments
    ///
    /// * `address` - The [SocketAddr] to bind the server to.
    /// * `sender` - The [mpsc::Sender] used to send created [DebugEvent]s by the server.
    ///
    /// # Returns
    ///
    /// A new [ApiConfig] instance.
    pub fn new(address: SocketAddr, sender: mpsc::Sender<DebugEvent>) -> ApiConfig {
        ApiConfig { address, sender }
    }
}

/// Passes the API event to the R²/KAD instance and returns its debug dump.
async fn dump(
    state: &ApiState,
    event: impl FnOnce(mpsc::UnboundedSender<String>) -> ApiEvent,
) -> Result<String, (StatusCode, String)> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let unavailable = |message: &str| (StatusCode::SERVICE_UNAVAILABLE, message.to_string());
    state
        .sender
        .send(DebugEvent::Api(event(tx)))
        .await
        .map_err(|_| unavailable("routing daemon stopped"))?;
    match timeout(REQUEST_TIMEOUT, rx.recv()).await {
        Ok(Some(dump)) => Ok(dump),
        Ok(None) => Err(unavailable("request was not answered")),
        Err(_) => Err((StatusCode::GATEWAY_TIMEOUT, "request timed out".to_string())),
    }
}

async fn dump_un_table(State(state): State<ApiState>) -> Result<String, (StatusCode, String)> {
    dump(&state, ApiEvent::ULNTable).await
}

async fn dump_routing_table(State(state): State<ApiState>) -> Result<String, (StatusCode, String)> {
    dump(&state, ApiEvent::RoutingTable).await
}

async fn dump_vicinity_graph(
    State(state): State<ApiState>,
) -> Result<String, (StatusCode, String)> {
    dump(&state, ApiEvent::VicinityGraph).await
}
