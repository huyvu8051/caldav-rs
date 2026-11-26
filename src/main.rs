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

    // No default. A hard-coded connection string is how a server quietly
    // writes into whatever happened to be listening on the developer's
    // machine -- this one pointed at a throwaway benchmark container for its
    // first day of life.
    let database_url = std::env::var("DATABASE_URL").map_err(|_| {
        "DATABASE_URL is not set. Example:\n           DATABASE_URL=postgres://caldav:secret@localhost/caldav cargo run"
    })?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(16)
        .connect(&database_url)
        .await?;
    let store = Store::new(pool);
    store.migrate().await.ok();

    // `caldav-rs adduser <name> <password> [calendar]` -- without this there
    // is no way to create an account outside the test harness, which is a
    // server nobody can log in to.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("adduser") {
        let [_, username, password, rest @ ..] = args.as_slice() else {
            return Err("usage: caldav-rs adduser <username> <password> [calendar-name]".into());
        };
        let hash = caldav_rs::auth::hash_password(password);
        let id = store.create_principal(username, username, &hash).await?;
        let calendar = rest.first().map(String::as_str).unwrap_or("personal");
        store.create_calendar(id, calendar, calendar, None).await?;
        println!("created {username} with calendar /calendars/{username}/{calendar}/");
        return Ok(());
    }

    // `caldav-rs adduser <name> <password> [calendar]` -- without this there
    // is no way to create an account outside the test harness, which makes a
    // server nobody can log in to.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("adduser") {
        let [_, username, password, rest @ ..] = args.as_slice() else {
            return Err("usage: caldav-rs adduser <username> <password> [calendar-name]".into());
        };
        let hash = caldav_rs::auth::hash_password(password);
        let id = store.create_principal(username, username, &hash).await?;
        let calendar = rest.first().map(String::as_str).unwrap_or("personal");
        store.create_calendar(id, calendar, calendar, None).await?;
        println!("created {username}, calendar at /calendars/{username}/{calendar}/");
        return Ok(());
    }

    let addr: SocketAddr = std::env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8099".into())
        .parse()?;
    tracing::info!(%addr, "caldav-rs listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, caldav_rs::router(AppState { store })).await?;
    Ok(())
}
