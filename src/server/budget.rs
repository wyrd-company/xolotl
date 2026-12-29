// ---
// relationships:
//   implements: ../../docs/design/holds.md
// ---
//! What a budget service asks for with a key of the `budget` scope, besides
//! the closed usage intervals: the accounts' latest readings, whose key a
//! digest is, and the conversations to hold.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use super::admin::{Res, bad, internal, ok};
use super::{AppState, authorize, json_error};
use crate::holds::{Answer, Conflict, Hold, validate};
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

#[derive(Deserialize)]
pub(super) struct RefusalsQuery {
    /// The last refusal the caller has.
    #[serde(default)]
    refusals_after: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HoldSet {
    holds: Vec<Hold>,
}

/// The answer to a hold whose ID belongs to another conversation. Nothing changed.
fn conflict(e: Conflict) -> Response {
    json_error(StatusCode::CONFLICT, e.to_string())
}

/// What became of the holds sent, the requests refused since the last
/// refusal the caller has, and xolotl's holds clock when it built the answer.
async fn answer(s: &AppState, holds: Vec<Answer>, q: &RefusalsQuery) -> Res {
    let refusals = s.db.refusals_after(q.refusals_after).await.map_err(internal)?;
    ok(json!({"holds": holds, "refusals": refusals, "now_ms": s.holds.now_ms()}))
}

/// Replace the whole set of holds, and renew those already in it.
pub(super) async fn replace_holds(
    State(s): State<AppState>,
    h: HeaderMap,
    Query(q): Query<RefusalsQuery>,
    axum::Json(set): axum::Json<HoldSet>,
) -> Res {
    authorize(&s, &h, Scope::Budget).await?;
    validate(&set.holds).map_err(bad)?;
    answer(&s, s.holds.put(&set.holds, true).await.map_err(conflict)?, &q).await
}

/// Add or renew one hold and leave the others as they are.
pub(super) async fn put_hold(
    State(s): State<AppState>,
    h: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<RefusalsQuery>,
    axum::Json(mut hold): axum::Json<Hold>,
) -> Res {
    authorize(&s, &h, Scope::Budget).await?;
    if hold.id.is_empty() {
        hold.id = id.clone();
    }
    if hold.id != id {
        return Err(json_error(StatusCode::BAD_REQUEST, "the hold's id must match the URL"));
    }
    let holds = [hold];
    validate(&holds).map_err(bad)?;
    answer(&s, s.holds.put(&holds, false).await.map_err(conflict)?, &q).await
}

/// Let one conversation go on. A hold that is already gone is no error.
pub(super) async fn remove_hold(State(s): State<AppState>, h: HeaderMap, Path(id): Path<String>, Query(q): Query<RefusalsQuery>) -> Res {
    authorize(&s, &h, Scope::Budget).await?;
    s.holds.remove(&id);
    answer(&s, Vec::new(), &q).await
}
