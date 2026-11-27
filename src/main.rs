use caldav_rs::store::pg::Store;
use caldav_rs::AppState;
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Held for the whole of `main` so the batch processors get their chance
    // to flush on the way out. `None` when no OTLP endpoint is configured --
    // in which case this installed exactly the stdout subscriber the server
    // has always had, and there is nothing to flush.
    let _otel = caldav_rs::telemetry::init();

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
    // Not `.ok()`. A migration that fails leaves a server running against a
    // schema that is missing or half-built, and the first symptom is a 500 on
    // a request rather than a line in the startup log.
    store.migrate().await?;

    // `caldav-rs adduser <name> <password> [calendar]` -- without this there
    // is no way to create an account outside the test harness, which is a
    // server nobody can log in to.
    //
    // Once the portal is provisioning accounts, prefer its rotate endpoint
    // over re-running this with a new password. The portal keeps a copy of
    // the password so it can show it again; this command changes the hash
    // here and tells nobody, so the portal would go on displaying a password
    // that no longer works. Nothing in either service detects that.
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

    let state = AppState { store };

    // Provisioning, if it is configured at all, listens somewhere the Ingress
    // does not route. See src/admin.rs for why a token alone is not the
    // answer: `path: /` with `pathType: Prefix` means anything on the main
    // router is reachable from caldav.opendiy.vn.
    //
    // No token, no listener. A server that was never given one should not
    // have an admin surface whose password is the empty string.
    let admin = match std::env::var("ADMIN_TOKEN") {
        Ok(token) if !token.is_empty() => {
            let bind: SocketAddr = std::env::var("ADMIN_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8100".into())
                .parse()?;
            let router = caldav_rs::admin::router(caldav_rs::admin::AdminState {
                app: state.clone(),
                token,
            });
            let listener = tokio::net::TcpListener::bind(bind).await?;
            tracing::info!(%bind, "admin listener up");
            Some(tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, router).await {
                    tracing::error!(error = %e, "admin listener stopped");
                }
            }))
        }
        _ => {
            tracing::info!("ADMIN_TOKEN not set; no admin listener");
            None
        }
    };

    let addr: SocketAddr = std::env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8099".into())
        .parse()?;
    tracing::info!(%addr, "caldav-rs listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, caldav_rs::router(state)).await?;
    if let Some(h) = admin {
        h.abort();
    }
    Ok(())
}
