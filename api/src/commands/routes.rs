use axum::Router;
use sea_orm::{ConnectOptions, Database};
use std::collections::BTreeMap;
use std::time::Duration;

use std::sync::Arc;

use crate::{
    app::App,
    config::Config,
    environment::Environment,
    job_queue::JobQueue,
    mailer::Mailer,
    metrics::{self, collector::CollectorRegistry},
    rate_limiting::RateLimitState,
    sync::queue::SyncQueue,
    sync::registry::SyncRegistry,
    websocket::connections::Connections,
};

/// Handle the `routes` command - displays all registered application routes.
pub async fn handle_routes_command<ExtraConfig>(
    config: Config<ExtraConfig>,
    app_router: fn(App<ExtraConfig>) -> Router,
) where
    ExtraConfig: Clone + Default + Send + Sync + 'static,
{
    println!("📍 Application Routes\n");

    let app = create_app_for_routes(config).await;
    let router = crate::router::router(app, app_router);
    extract_and_print_routes(router);
}

async fn create_app_for_routes<ExtraConfig>(config: Config<ExtraConfig>) -> App<ExtraConfig> {
    let mut opt = ConnectOptions::new(config.database.url.clone());
    opt.max_connections(1)
        .connect_timeout(Duration::from_secs(5))
        .acquire_timeout(Duration::from_secs(5));

    let db = Database::connect(opt)
        .await
        .expect("Failed to connect to database for route inspection");

    App {
        shutdown: crate::shutdown::Shutdown::never(),
        rate_limit_state: RateLimitState::new(config.rate_limiting.clone()),
        storage: crate::storage::FileStorage::from_config(&config.storage),
        prometheus_handle: metrics::setup_metrics(),
        metrics_collectors: Arc::new(CollectorRegistry::default()),
        config,
        environment: Environment::Development,
        db,
        mailer: Mailer::mock(),
        job_queue: JobQueue::mock(),
        sync_queue: SyncQueue::mock(),
        sync_registry: Arc::new(SyncRegistry::new()),
        websocket_connections: Connections::new(),
        job_failure_handler: None,
        user_data_deleter: None,
        error_reporter: crate::error_reporting::reporter::ErrorReporter::disabled(),
        skip_default_cors: false,
        websocket_request_handler: None,
        web_app: None,
    }
}

fn extract_and_print_routes(router: Router) {
    // Use debug output to extract routes
    let debug_output = format!("{:?}", router);

    // Uncomment for debugging:
    // eprintln!("Debug output:\n{}\n", debug_output);

    // Extract paths and their HTTP methods from the debug output
    let routes = extract_routes_with_methods(&debug_output);

    if routes.is_empty() {
        println!("No routes found. The router might be using nested or dynamic routing.");
        println!("\n💡 Tip: Check your app_router function implementation for route definitions.");
        return;
    }

    // Print header
    println!("{:<40} {:<40} DESCRIPTION", "METHOD(S)", "PATH");
    println!("{}", "─".repeat(100));

    // Group routes by path for better readability
    let mut routes_vec: Vec<_> = routes.into_iter().collect();
    routes_vec.sort_by(|a, b| a.0.cmp(&b.0));

    for (path, methods) in routes_vec {
        let description = match path.as_str() {
            "/liveness" => "Health check (liveness probe)",
            "/readiness" => "Health check (readiness probe)",
            "/ws" => "WebSocket endpoint",
            p if p.starts_with("/api/") => "Application endpoint",
            _ => "",
        };

        let methods_str = methods.join(", ");
        println!("{:<40} {:<40} {}", methods_str, path, description);
    }
}

fn extract_routes_with_methods(debug_output: &str) -> BTreeMap<String, Vec<String>> {
    let mut route_methods: BTreeMap<String, Vec<String>> = BTreeMap::new();

    // First, extract the path mappings: RouteId -> path
    let mut route_id_to_path: BTreeMap<String, String> = BTreeMap::new();

    if let Some(paths_start) = debug_output.find("Node { paths: {") {
        let paths_section = &debug_output[paths_start..];
        if let Some(paths_end) = paths_section.find("} }") {
            let paths_content = &paths_section[15..paths_end];

            for part in paths_content.split("RouteId(") {
                if let Some(closing_paren) = part.find("):") {
                    let route_id = part[..closing_paren].trim().to_string();

                    if let Some(quote_start) = part.find('"') {
                        if let Some(quote_end) = part[quote_start + 1..].find('"') {
                            let path = &part[quote_start + 1..quote_start + 1 + quote_end];
                            if !path.contains("__private__") && !path.is_empty() && path != "/" {
                                route_id_to_path.insert(route_id, path.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    // Now extract the methods for each RouteId from the MethodRouter sections
    for (route_id, path) in route_id_to_path {
        // Look for the RouteId in the routes section with its MethodRouter
        let pattern = format!("RouteId({}): MethodRouter", route_id);
        if let Some(method_router_start) = debug_output.find(&pattern) {
            let method_section = &debug_output[method_router_start..];

            // Find the allow_header which contains the allowed methods
            if let Some(allow_header_start) = method_section.find("allow_header: Bytes(b\"") {
                const PREFIX: &str = "allow_header: Bytes(b\"";
                let allow_section = &method_section[allow_header_start + PREFIX.len()..];
                if let Some(allow_end) = allow_section.find('"') {
                    let methods_str = &allow_section[..allow_end];

                    // Parse methods; Axum includes HEAD when GET is present
                    let mut methods: Vec<String> = methods_str
                        .split(',')
                        .map(|m| m.trim().to_string())
                        .collect();

                    methods.dedup();

                    route_methods.insert(path, methods);
                }
            }
        }
    }

    route_methods
}
