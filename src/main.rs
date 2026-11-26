use caldav_rs::store::pg::Store;
use caldav_rs::AppState;
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .init();

    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:bench@127.0.0.1:55432/caldav".into());
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(16)
        .connect(&database_url)
        .await?;
    let store = Store::new(pool);
    store.migrate().await.ok();

    let addr: SocketAddr =
        std::env::var("BIND").unwrap_or_else(|_| "0.0.0.0:8099".into()).parse()?;
    tracing::info!(%addr, "caldav-rs listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, caldav_rs::router(AppState { store })).await?;
    Ok(())
}
