// ---
// relationships:
//   implements: ../../docs/design/client-keys.md
// ---
//! What a budget service asks for with a key of the `budget` scope, besides
//! the closed usage intervals: the accounts' latest readings, and whose key a
//! digest is.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::json;

use super::admin::{Res, internal, ok};
use super::{AppState, authorize, json_error};
use crate::keys::Scope;

/// The latest reading of each account's windows, and the resets it holds.
pub(super) async fn account_readings(State(s): State<AppState>, h: HeaderMap) -> Res {
    authorize(&s, &h, Scope::Budget).await?;
    ok(s.db.account_readings().await.map_err(internal)?)
}

/// Which client key has a SHA-256. A digest that none has is a normal answer,
/// so that it can't be taken for a wrong address.
pub(super) async fn key_lookup(State(s): State<AppState>, h: HeaderMap, Path(sha256): Path<String>) -> Res {
    authorize(&s, &h, Scope::Budget).await?;
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(json_error(StatusCode::BAD_REQUEST, "the SHA-256 of a client key is 64 hexadecimal characters"));
    }
    let client_id = s.keys.client_of(&sha256.to_ascii_lowercase()).await;
    ok(json!({"status": if client_id.is_some() { "known" } else { "unknown" }, "client_id": client_id}))
}
