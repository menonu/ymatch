use backend::matching;
use backend::notifications;
use backend::routes;
use backend::storage;

use sqlx::postgres::PgPoolOptions;
use std::net::SocketAddr;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

/// Log filter from `RUST_LOG`; `debug` when it is unset or empty.
fn log_filter(rust_log: Option<&str>) -> EnvFilter {
    EnvFilter::new(rust_log.filter(|v| !v.is_empty()).unwrap_or("debug"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(log_filter(std::env::var("RUST_LOG").ok().as_deref()))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let db_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&db_url)
        .await
        .expect("Failed to connect to Postgres");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("Failed to run migrations");

    tracing::info!("Migrations applied successfully!");

    // Web Push + VAPID (ADR 0015). No-op log-only when VAPID_PRIVATE_KEY unset.
    notifications::init_from_env();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);

    let image_storage = storage::create_storage();
    let upload_dir = std::env::var("UPLOAD_DIR").unwrap_or_else(|_| "./uploads".to_string());
    tracing::info!("Image storage backend: local (UPLOAD_DIR={})", upload_dir);

    let app = routes::create_router(pool.clone(), image_storage);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;

    let matching_pool = pool.clone();
    let matching_interval_secs: u64 = std::env::var("MATCHING_INTERVAL_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(matching_interval_secs));
        loop {
            interval.tick().await;
            tracing::info!("Running periodic matching algorithm...");
            match matching::run_matching_algorithm(&matching_pool).await {
                Ok(count) => {
                    if count > 0 {
                        tracing::info!("Created {} new matches automatically.", count);
                    }
                }
                Err(e) => {
                    tracing::error!("Error during automatic matching: {}", e);
                }
            }
        }
    });

    axum::serve(listener, app).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::log_filter;

    #[test]
    fn rust_log_is_honored() {
        // #607: a hardcoded `debug` directive used to override this.
        assert_eq!(log_filter(Some("info")).to_string(), "info");
        assert_eq!(
            log_filter(Some("info,sqlx=warn")).to_string(),
            "sqlx=warn,info"
        );
    }

    #[test]
    fn rust_log_defaults_to_debug() {
        assert_eq!(log_filter(None).to_string(), "debug");
        assert_eq!(log_filter(Some("")).to_string(), "debug");
    }
}
