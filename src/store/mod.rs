//! Storage types and the queries the DAV layer needs.
//!
//! Deliberately not a generic "object store" abstraction: the shapes here are
//! the ones CalDAV asks for, and nothing else. A PROPFIND on a calendar home
//! wants every calendar with its ctag in one round trip; a multiget wants
//! specific hrefs with their bodies. Anything more general would just be
//! re-assembled into these at the call site.

pub mod pg;

use chrono::{DateTime, Utc};

#[derive(Debug, Clone)]
pub struct Principal {
    pub id: i64,
    pub username: String,
    pub display_name: String,
    pub password_hash: String,
}

#[derive(Debug, Clone)]
pub struct Calendar {
    pub id: i64,
    pub uri: String,
    pub display_name: String,
    pub description: String,
    pub color: Option<String>,
    pub order_hint: i32,
    pub timezone: Option<String>,
    /// Backs both `getctag` and `sync-token`. One counter, because they answer
    /// the same question and keeping two in step is a bug waiting to happen.
    pub sync_seq: i64,
}

#[derive(Debug, Clone)]
pub struct CalendarObject {
    pub uri: String,
    pub uid: String,
    pub ics: String,
    pub etag: String,
    pub size: i32,
    pub component: String,
    pub first_start: Option<DateTime<Utc>>,
    pub last_end: Option<DateTime<Utc>>,
    pub modified_at: DateTime<Utc>,
}

/// Metadata without the body. A PROPFIND on a calendar lists hundreds of
/// objects and almost never wants their contents; shipping the ics for all of
/// them turns a listing into a download.
#[derive(Debug, Clone)]
pub struct ObjectMeta {
    pub uri: String,
    pub etag: String,
    pub size: i32,
    pub modified_at: DateTime<Utc>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;
