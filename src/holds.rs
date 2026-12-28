//! Conversations on hold: a budget service names them, and xolotl refuses
//! their next request until it lets them go.
//!
//! A hold never stops a turn halfway. Only xolotl sees every request, so it
//! keeps which conversations have one in flight and when the last one
//! finished, and takes a hold up only between turns. A subagent's requests
//! neither count nor get refused, and conversations of other clients are not held.
//!
//! Everything here is in memory and per instance. Holds are a lease: without
//! a renewal they end after [`LEASE`], so nothing stays refused when the
//! budget service stops, or when xolotl restarts.
// ---
// relationships:
//   implements: ../docs/design/holds.md
// ---
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, ensure};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::FromRow;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::db::Db;
use crate::proxy;

/// How long a hold lasts after it was last sent.
pub const LEASE: Duration = Duration::from_secs(15);
/// How long the end of a conversation's last request is remembered. A turn
/// that is still going has sent a request since.
const REMEMBERED_MS: i64 = 86_400_000;
/// The shortest `retry-after` that stops Claude Code. When it has to wait for a
/// minute or less, it waits and sends the request again by itself.
const STOPS_CLAUDE_CODE_SECS: i64 = 120;
/// Refusals in one answer. The caller names the last one to get the next.
const MAX_REFUSALS: i64 = 500;

/// A conversation of a client key, by its session digest ([`crate::context::SessionId`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Conversation {
    client: String,
    session: String,
}

/// A hold, as the budget service sends it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hold {
    #[serde(default)]
    pub id: String,
    pub client_id: String,
    pub session_key: String,
    /// Why the conversation has to wait, for the person who reads the refusal.
    pub reason: String,
    /// When it may go on, in Unix seconds.
    pub reopens_at: i64,
    /// Since when the caller believes the conversation is quiet, in Unix
    /// milliseconds. A request that finished later has begun a turn, so the
    /// hold is not taken up.
    #[serde(default)]
    pub quiet_since_ms: Option<i64>,
    /// When the hook that asks for the hold stops waiting, in Unix
    /// milliseconds. The turn goes ahead then, so the hold can't be taken up
    /// any more.
    #[serde(default)]
    pub wait_until_ms: Option<i64>,
}

impl Hold {
    fn conversation(&self) -> Conversation {
        Conversation { client: self.client_id.clone(), session: self.session_key.clone() }
    }
}

/// What became of a hold that was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The conversation's requests are refused until the hold is let go.
    Held,
    /// A request of the conversation is in flight or finished after
    /// `quiet_since_ms`. The turn goes on, and the hold is forgotten.
    Busy,
    /// Before the hold could be taken up, the hook stopped waiting, the lease
    /// ran out or a later change cleared the hold. The turn goes ahead, and the
    /// hold is forgotten.
    Late,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Answer {
    pub id: String,
    pub status: Status,
}

/// A hold that was taken up.
struct Held {
    id: String,
    reason: String,
    reopens_at: i64,
    expires: Instant,
}

impl Held {
    fn new(hold: &Hold, expires: Instant) -> Self {
        Self { id: hold.id.clone(), reason: hold.reason.clone(), reopens_at: hold.reopens_at, expires }
    }
}

/// What a conversation's own requests have done.
#[derive(Default)]
struct Activity {
    in_flight: u32,
    /// When the last one finished, in Unix milliseconds. 0: not remembered.
    finished_ms: i64,
}

/// A hold whose hook waits for a request in flight to end.
struct Waiting {
    /// The request that sent it ([`Sent`]).
    request: u64,
    conversation: Conversation,
    id: String,
    /// When it has waited long enough: its hook stops waiting, or the lease
    /// runs out. From then on it is late, whatever happened meanwhile and
    /// whenever its request notices, and its ID is free.
    until: Instant,
}

#[derive(Default)]
struct State {
    held: HashMap<Conversation, Held>,
    waiting: Vec<Waiting>,
    activity: HashMap<Conversation, Activity>,
    /// How many requests have sent holds.
    requests: u64,
}

#[derive(Default)]
pub struct Holds {
    state: Mutex<State>,
    /// Notified whenever a conversation's own request ends, and whenever holds
    /// that may be waiting are cleared.
    changed: Notify,
}

/// A hold was sent for one conversation while its ID holds another, or waits to.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("hold {0:?} is for another conversation until it ends; give this one an id of its own")]
pub struct Conflict(String);

/// A request that sent holds. Those that still wait go with it.
struct Sent<'a> {
    holds: &'a Holds,
    request: u64,
}

impl Drop for Sent<'_> {
    fn drop(&mut self) {
        self.holds.state.lock().waiting.retain(|w| w.request != self.request);
    }
}

impl std::fmt::Debug for Holds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Holds").finish_non_exhaustive()
    }
}

/// The refusal of a request whose conversation is on hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub hold_id: String,
    reason: String,
    reopens_at: i64,
}

impl Refusal {
    /// The 429 that stops the client at once and tells it the reopening time.
    /// Claude Code stops for a long `retry-after` and prints the message, which
    /// has the time. Codex reads `resets_at` of its own usage limit; with a
    /// `retry-after` it waits without saying so.
    pub fn response(&self, anthropic: bool, now: i64) -> Response {
        let wait = (self.reopens_at - now).max(1);
        if !anthropic {
            let body = json!({"error": {
                "type": "usage_limit_reached", "message": self.reason, "resets_at": now + wait, "resets_in_seconds": wait,
            }});
            return (StatusCode::TOO_MANY_REQUESTS, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response();
        }
        let message = format!("{} (reset after {}h {}m {}s)", self.reason, wait / 3600, wait % 3600 / 60, wait % 60);
        let mut resp = proxy::anthropic_error(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", message);
        resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait.max(STOPS_CLAUDE_CODE_SECS)));
        resp
    }
}

/// A conversation's own request that was let through. It ends once: with
/// [`Self::end`], or when it is dropped.
#[derive(Debug)]
pub struct InFlight {
    holds: Arc<Holds>,
    conversation: Conversation,
    ended: OnceLock<i64>,
}

impl InFlight {
    /// The request is over. Returns when, in Unix milliseconds.
    pub fn end(&self) -> i64 {
        *self.ended.get_or_init(|| self.holds.end(&self.conversation))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.end();
    }
}

/// Unix milliseconds.
pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

impl State {
    /// Take a hold up until `expires`, renew it, or say why not. `None`: a
    /// request is in flight, and the hook that asked is still waiting for it
    /// to end.
    fn decide(&mut self, hold: &Hold, now_ms: i64, expires: Instant) -> Option<Status> {
        let conversation = hold.conversation();
        let now = Instant::now();
        if let Some(held) = self.held.get_mut(&conversation).filter(|h| h.id == hold.id && h.expires > now) {
            // A request that waited leaves what a later one has renewed.
            if expires >= held.expires {
                *held = Held::new(hold, expires);
            }
            return Some(Status::Held);
        }
        if hold.wait_until_ms.is_some_and(|until| until <= now_ms) {
            return Some(Status::Late);
        }
        if let Some(activity) = self.activity.get(&conversation) {
            if activity.in_flight > 0 {
                return if hold.quiet_since_ms.is_none() { None } else { Some(Status::Busy) };
            }
            if hold.quiet_since_ms.is_some_and(|quiet| activity.finished_ms > quiet) {
                return Some(Status::Busy);
            }
        }
        tracing::info!(hold = %hold.id, client = %hold.client_id, session = %hold.session_key, "conversation on hold");
        self.held.insert(conversation, Held::new(hold, expires));
        Some(Status::Held)
    }

    /// The first hold whose ID holds another conversation, or waits to.
    fn conflict(&self, sent: &[Hold]) -> Option<Conflict> {
        let now = Instant::now();
        let held = self.held.iter().filter(|(_, h)| h.expires > now).map(|(c, h)| (h.id.as_str(), c));
        let waiting = self.waiting.iter().filter(|w| w.until > now).map(|w| (w.id.as_str(), &w.conversation));
        let taken: HashMap<&str, &Conversation> = held.chain(waiting).collect();
        let elsewhere = |hold: &&Hold| taken.get(hold.id.as_str()).is_some_and(|c| **c != hold.conversation());
        sent.iter().find(elsewhere).map(|hold| Conflict(hold.id.clone()))
    }
}

impl Holds {
    /// Take the end of each conversation's last request from the request log,
    /// so that a restart doesn't make a turn in progress look quiet. Returns
    /// the number of conversations.
    pub async fn seed(&self, db: &Db) -> Result<usize> {
        let rows = db.last_own_requests(now_ms() - REMEMBERED_MS).await?;
        let n = rows.len();
        let mut st = self.state.lock();
        for (client, session, finished_ms) in rows {
            st.activity.insert(Conversation { client, session }, Activity { in_flight: 0, finished_ms });
        }
        Ok(n)
    }

    /// Let one of a conversation's own requests through and count it as in
    /// flight, or refuse it while the conversation is on hold.
    pub fn admit(self: &Arc<Self>, client: &str, session: &str) -> Result<InFlight, Refusal> {
        let conversation = Conversation { client: client.to_string(), session: session.to_string() };
        let mut st = self.state.lock();
        if let Some(h) = st.held.get(&conversation).filter(|h| h.expires > Instant::now()) {
            return Err(Refusal { hold_id: h.id.clone(), reason: h.reason.clone(), reopens_at: h.reopens_at });
        }
        st.activity.entry(conversation.clone()).or_default().in_flight += 1;
        drop(st);
        Ok(InFlight { holds: self.clone(), conversation, ended: OnceLock::new() })
    }

    fn end(&self, conversation: &Conversation) -> i64 {
        let at = now_ms();
        if let Some(activity) = self.state.lock().activity.get_mut(conversation) {
            activity.in_flight -= 1;
            activity.finished_ms = activity.finished_ms.max(at);
        }
        self.changed.notify_waiters();
        at
    }

    /// Put `sent` on hold: as the whole set, or beside the holds there are.
    /// The answers come once each hold is settled. One from a hook waits for
    /// a request in flight to end, for as long as the hook waits.
    pub async fn put(&self, sent: &[Hold], whole_set: bool) -> Result<Vec<Answer>, Conflict> {
        // From here on, however long a hold waits to be taken up.
        let expires = Instant::now() + LEASE;
        let mut statuses = vec![None; sent.len()];
        let request = self.start(sent, &mut statuses, whole_set, expires)?;
        while statuses.contains(&None) {
            // Listen before looking again, so that a change in between is not missed.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(until) = self.settle(&request, sent, &mut statuses, expires) {
                let _ = tokio::time::timeout_at(until, changed).await;
            }
        }
        let answer = |(hold, status): (&Hold, Option<Status>)| Answer { id: hold.id.clone(), status: status.expect("settled above") };
        Ok(sent.iter().zip(statuses).map(answer).collect())
    }

    /// Clear what the holds replace, and decide those that need not wait.
    fn start(&self, sent: &[Hold], statuses: &mut [Option<Status>], whole_set: bool, expires: Instant) -> Result<Sent<'_>, Conflict> {
        let mut st = self.state.lock();
        if let Some(conflict) = st.conflict(sent) {
            return Err(conflict);
        }
        let ids: HashMap<Conversation, &str> = sent.iter().map(|h| (h.conversation(), h.id.as_str())).collect();
        // A hold that still waits is cleared like one that was taken up, and
        // also by a later one for its conversation.
        st.waiting.retain(|w| ids.get(&w.conversation).map_or(!whole_set, |id| *id == w.id));
        if whole_set {
            st.held.retain(|c, h| ids.get(c).is_some_and(|id| *id == h.id));
        }
        st.requests += 1;
        let request = st.requests;
        let now_ms = now_ms();
        for (hold, status) in sent.iter().zip(statuses) {
            *status = st.decide(hold, now_ms, expires);
            if status.is_none() {
                let hook = hold.wait_until_ms.map(|until| Duration::from_millis(until.saturating_sub(now_ms).max(0) as u64));
                let until = hook.map_or(expires, |left| expires.min(Instant::now() + left.min(LEASE)));
                st.waiting.push(Waiting { request, conversation: hold.conversation(), id: hold.id.clone(), until });
            }
        }
        drop(st);
        self.changed.notify_waiters();
        Ok(Sent { holds: self, request })
    }

    /// Decide the holds of a request that still wait. One that has waited long
    /// enough or that a later change has cleared is late. Returns when the next
    /// of the others will have waited long enough.
    fn settle(&self, request: &Sent, sent: &[Hold], statuses: &mut [Option<Status>], expires: Instant) -> Option<Instant> {
        let mut st = self.state.lock();
        let (now, now_ms) = (Instant::now(), now_ms());
        let mut next: Option<Instant> = None;
        for (hold, status) in sent.iter().zip(statuses).filter(|(_, status)| status.is_none()) {
            let waits = |w: &&Waiting| w.request == request.request && w.id == hold.id && w.until > now;
            let Some(until) = st.waiting.iter().find(waits).map(|w| w.until) else {
                *status = Some(Status::Late);
                continue;
            };
            *status = st.decide(hold, now_ms, expires);
            if status.is_none() {
                next = Some(next.map_or(until, |next| next.min(until)));
            } else {
                st.waiting.retain(|w| w.request != request.request || w.id != hold.id);
            }
        }
        next
    }

    /// Let a conversation go on, also from a hold that still waits. A hold that
    /// is not there is already gone.
    pub fn remove(&self, id: &str) {
        let mut st = self.state.lock();
        st.held.retain(|_, h| h.id != id);
        st.waiting.retain(|w| w.id != id);
        drop(st);
        self.changed.notify_waiters();
    }

    /// Forget holds that ended and conversations that have been quiet for long.
    pub fn prune(&self) {
        let (now, oldest) = (Instant::now(), now_ms() - REMEMBERED_MS);
        let mut st = self.state.lock();
        st.held.retain(|_, h| h.expires > now);
        st.activity.retain(|_, a| a.in_flight > 0 || a.finished_ms > oldest);
        // Give the memory of a busy day back, and not at every small drop.
        if st.activity.len() < st.activity.capacity() / 4 {
            st.activity.shrink_to_fit();
        }
    }
}

/// Whether the holds can be sent together: each has an ID, names a session
/// digest, says when a turn has not begun, and is the only one with its ID and
/// for its conversation.
pub fn validate(holds: &[Hold]) -> Result<()> {
    let (mut ids, mut conversations) = (HashSet::new(), HashSet::new());
    for hold in holds {
        ensure!(!hold.id.is_empty(), "a hold needs an id");
        let digest = hold.session_key.len() == 32 && hold.session_key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ensure!(digest, "hold {:?}: session_key must be a session digest, 32 lowercase hexadecimal characters", hold.id);
        ensure!(
            hold.quiet_since_ms.is_some() || hold.wait_until_ms.is_some(),
            "hold {:?} needs quiet_since_ms, or wait_until_ms from a hook: without either it could stop a turn between two of its requests",
            hold.id
        );
        ensure!(ids.insert(&hold.id), "two holds have the id {:?}", hold.id);
        ensure!(
            conversations.insert((&hold.client_id, &hold.session_key)),
            "hold {:?}: another hold is for the same conversation",
            hold.id
        );
    }
    Ok(())
}

/// A request that was refused for a hold.
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct LoggedRefusal {
    /// Grows with each refusal. The caller names the last one it has.
    pub id: i64,
    pub hold_id: String,
    pub client_id: String,
    pub session_key: String,
    pub provider: String,
    pub model: Option<String>,
    pub refused_at_ms: i64,
}

impl Db {
    /// The refusals logged after the one with the ID `after`, oldest first.
    pub async fn refusals_after(&self, after: i64) -> Result<Vec<LoggedRefusal>> {
        Ok(sqlx::query_as(
            "SELECT id, hold_id, client_id, session_key, provider, model, own_finished_ms AS refused_at_ms
             FROM request_log WHERE hold_id IS NOT NULL AND id > ? ORDER BY id LIMIT ?",
        )
        .bind(after)
        .bind(MAX_REFUSALS)
        .fetch_all(&self.pool)
        .await?)
    }

    /// When each conversation's last own request finished, since `since_ms`.
    async fn last_own_requests(&self, since_ms: i64) -> Result<Vec<(String, String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT client_id, session_key, MAX(own_finished_ms) FROM request_log
             WHERE ts >= ? AND own_finished_ms IS NOT NULL AND hold_id IS NULL AND client_id IS NOT NULL AND session_key IS NOT NULL
             GROUP BY client_id, session_key",
        )
        .bind(since_ms.div_euclid(1000))
        .fetch_all(&self.pool)
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use futures::poll;

    use super::*;

    const SESSION: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    fn hold(id: &str) -> Hold {
        Hold {
            id: id.into(),
            client_id: "dev/laptop".into(),
            session_key: SESSION.into(),
            reason: "This epic has used its share".into(),
            reopens_at: 2_000_000_000,
            quiet_since_ms: Some(now_ms()),
            wait_until_ms: None,
        }
    }

    fn from_hook(id: &str, waits_ms: i64) -> Hold {
        Hold { quiet_since_ms: None, wait_until_ms: Some(now_ms() + waits_ms), ..hold(id) }
    }

    /// Send a hook's hold while a request of its conversation is in flight.
    async fn waits(holds: &Arc<Holds>, hold: Hold) -> tokio::task::JoinHandle<Status> {
        let holds = holds.clone();
        let answer = tokio::spawn(async move { status(&holds, hold).await });
        tokio::task::yield_now().await;
        assert!(!answer.is_finished(), "it waits");
        answer
    }

    /// What became of it, which has to be known at once.
    async fn at_once(answer: tokio::task::JoinHandle<Status>) -> Status {
        tokio::time::timeout(Duration::from_secs(2), answer).await.expect("answered at once").unwrap()
    }

    fn on(session: &str, id: &str) -> Hold {
        Hold { session_key: session.into(), ..hold(id) }
    }

    async fn status(holds: &Holds, hold: Hold) -> Status {
        holds.put(&[hold], false).await.unwrap()[0].status
    }

    fn passes(holds: &Arc<Holds>, session: &str) -> bool {
        holds.admit("dev/laptop", session).is_ok()
    }

    #[tokio::test]
    async fn a_hold_covers_one_session_of_one_client_key() {
        let holds = Arc::new(Holds::default());
        assert_eq!(status(&holds, hold("a")).await, Status::Held);
        assert_eq!(holds.admit("dev/laptop", SESSION).unwrap_err().hold_id, "a");
        assert!(passes(&holds, OTHER), "another conversation of the key");
        assert!(holds.admit("dev/desktop", SESSION).is_ok(), "the same session of another key");
    }

    #[tokio::test]
    async fn a_hold_is_not_taken_up_while_a_request_is_in_flight() {
        let holds = Arc::new(Holds::default());
        let (first, second) = (holds.admit("dev/laptop", SESSION).unwrap(), holds.admit("dev/laptop", SESSION).unwrap());
        // A quiet time to come, so that only the requests in flight decide.
        let sent = || Hold { quiet_since_ms: Some(now_ms() + 60_000), ..hold("a") };
        assert_eq!(status(&holds, sent()).await, Status::Busy);
        drop(first);
        assert_eq!(status(&holds, sent()).await, Status::Busy, "one of two has ended");
        assert!(passes(&holds, SESSION), "a busy hold refuses nothing");
        drop(second);
        assert_eq!(status(&holds, sent()).await, Status::Held, "nothing is in flight now");
    }

    #[tokio::test]
    async fn a_hold_is_not_taken_up_after_a_request_that_finished_since_the_quiet_time() {
        let holds = Arc::new(Holds::default());
        let finished = holds.admit("dev/laptop", SESSION).unwrap().end();
        let since = |ms| Hold { quiet_since_ms: Some(ms), ..hold("a") };
        assert_eq!(status(&holds, since(finished - 1)).await, Status::Busy);
        assert!(passes(&holds, SESSION));
        let finished = holds.admit("dev/laptop", SESSION).unwrap().end();
        assert_eq!(status(&holds, since(finished)).await, Status::Held, "nothing finished after it");
    }

    #[tokio::test]
    async fn a_refused_request_does_not_make_its_conversation_busy() {
        let holds = Arc::new(Holds::default());
        let quiet = now_ms();
        status(&holds, hold("a")).await;
        assert!(!passes(&holds, SESSION));
        holds.remove("a");
        assert_eq!(status(&holds, Hold { quiet_since_ms: Some(quiet), ..hold("b") }).await, Status::Held);
    }

    #[tokio::test]
    async fn a_hold_from_a_hook_waits_for_the_request_in_flight() {
        let holds = Arc::new(Holds::default());
        let suggestion = holds.admit("dev/laptop", SESSION).unwrap();
        let asked = Instant::now();
        let answer = waits(&holds, from_hook("a", 5_000)).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!answer.is_finished(), "it waits while the request is in flight");
        drop(suggestion);
        assert_eq!(answer.await.unwrap(), Status::Held);
        assert!(asked.elapsed() < Duration::from_secs(4), "it was taken up at once, not at the end of the wait");
        assert!(!passes(&holds, SESSION));
    }

    #[tokio::test]
    async fn a_hold_from_a_hook_is_rejected_once_the_hook_stops_waiting() {
        let holds = Arc::new(Holds::default());
        assert_eq!(status(&holds, from_hook("a", -1)).await, Status::Late);
        assert!(passes(&holds, SESSION), "the turn went ahead");

        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let until = now_ms() + 100;
        assert_eq!(status(&holds, from_hook("a", 100)).await, Status::Late);
        assert!(now_ms() >= until, "it waited as long as the hook did");
        drop(running);
        assert!(passes(&holds, SESSION), "a rejected hold is not taken up later");
    }

    #[tokio::test]
    async fn a_hold_with_a_quiet_time_never_waits() {
        let holds = Arc::new(Holds::default());
        let _running = holds.admit("dev/laptop", SESSION).unwrap();
        let sent = Hold { quiet_since_ms: Some(now_ms()), wait_until_ms: Some(now_ms() + 60_000), ..hold("a") };
        let answer = tokio::time::timeout(Duration::from_secs(5), status(&holds, sent)).await;
        assert_eq!(answer.expect("answered at once"), Status::Busy);
    }

    #[tokio::test]
    async fn a_hold_that_was_taken_up_is_renewed_by_its_id_alone() {
        let holds = Arc::new(Holds::default());
        let until = now_ms() + 50;
        let sent = Hold { quiet_since_ms: Some(now_ms()), wait_until_ms: Some(until), ..hold("a") };
        assert_eq!(status(&holds, sent.clone()).await, Status::Held);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let later = Hold { reason: "The reserve is used".into(), reopens_at: 2_100_000_000, ..sent.clone() };
        assert_eq!(status(&holds, later).await, Status::Held, "the hook has stopped waiting, but the hold stands");
        let refusal = holds.admit("dev/laptop", SESSION).unwrap_err();
        assert_eq!((refusal.reason.as_str(), refusal.reopens_at), ("The reserve is used", 2_100_000_000));
        assert_eq!(status(&holds, Hold { id: "b".into(), ..sent }).await, Status::Late, "another ID is another hold");
    }

    #[tokio::test]
    async fn the_set_is_replaced_whole_or_changed_one_at_a_time() {
        let holds = Arc::new(Holds::default());
        holds.put(&[hold("a"), on(OTHER, "b")], true).await.unwrap();
        assert!(!passes(&holds, SESSION) && !passes(&holds, OTHER));
        holds.put(&[hold("a")], true).await.unwrap();
        assert!(!passes(&holds, SESSION) && passes(&holds, OTHER), "a set without the hold lets its conversation go");
        assert_eq!(status(&holds, on(OTHER, "c")).await, Status::Held);
        assert!(!passes(&holds, SESSION) && !passes(&holds, OTHER), "one more leaves the others");
        holds.remove("a");
        holds.remove("never");
        assert!(passes(&holds, SESSION) && !passes(&holds, OTHER), "one less as well");
        holds.put(&[], true).await.unwrap();
        assert!(passes(&holds, OTHER));

        // A set in which the conversation's hold has a new ID that is too late lets the conversation go.
        holds.put(&[hold("a")], true).await.unwrap();
        assert_eq!(holds.put(&[from_hook("d", -1)], true).await.unwrap(), [Answer { id: "d".into(), status: Status::Late }]);
        assert!(passes(&holds, SESSION));
    }

    #[tokio::test]
    async fn a_whole_set_waits_for_one_hold_without_delaying_the_others() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let set = [from_hook("a", 10_000), on(OTHER, "b")];
        let answer = tokio::spawn({
            let holds = holds.clone();
            async move { holds.put(&set, true).await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!passes(&holds, OTHER), "in force while the first one waits");
        drop(running);
        assert!(answer.await.unwrap().iter().all(|a| a.status == Status::Held));
        assert!(!passes(&holds, SESSION));
    }

    #[tokio::test(start_paused = true)]
    async fn a_hold_ends_fifteen_seconds_after_it_was_last_sent() {
        let holds = Arc::new(Holds::default());
        holds.put(&[hold("a"), on(OTHER, "b")], true).await.unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        status(&holds, hold("a")).await;
        tokio::time::advance(Duration::from_millis(4_999)).await;
        assert!(!passes(&holds, OTHER), "14.999 s after it was sent");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(passes(&holds, OTHER), "15 s after it was sent");
        assert!(!passes(&holds, SESSION), "this one was renewed after 10 s");
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(passes(&holds, SESSION));
        // Once it has ended, its ID renews nothing.
        assert_eq!(status(&holds, from_hook("a", -1)).await, Status::Late);
    }

    #[tokio::test(start_paused = true)]
    async fn the_time_a_hook_waits_is_part_of_the_fifteen_seconds() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let answer = waits(&holds, from_hook("a", 60_000)).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        drop(running);
        assert_eq!(answer.await.unwrap(), Status::Held);
        tokio::time::advance(Duration::from_millis(13_999)).await;
        assert!(!passes(&holds, SESSION), "14.999 s after it was sent");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(passes(&holds, SESSION), "15 s after it was sent, and 14 s after it was taken up");

        // A hold still waiting then is over as well, although its hook goes on.
        let _running = holds.admit("dev/laptop", SESSION).unwrap();
        let sent = Instant::now();
        assert_eq!(waits(&holds, from_hook("b", 60_000)).await.await.unwrap(), Status::Late);
        assert_eq!(sent.elapsed().as_secs(), LEASE.as_secs());
    }

    /// Polled by hand, so that a request can notice its end after others do.
    #[tokio::test(start_paused = true)]
    async fn a_request_that_waited_long_enough_is_late_whatever_a_later_one_took_up() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let sent = [from_hook("a", 60_000)];
        let mut requests = vec![Box::pin(holds.put(&sent, false))];
        assert!(poll!(requests[0].as_mut()).is_pending());
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(5)).await;
            requests.push(Box::pin(holds.put(&sent, true)));
            assert!(poll!(requests.last_mut().unwrap().as_mut()).is_pending());
        }
        drop(running);
        let mut answers = Vec::new();
        for request in requests.iter_mut().rev() {
            answers.push(request.await.unwrap()[0].status);
        }
        assert_eq!(answers, [Status::Held, Status::Held, Status::Held, Status::Late], "newest first: sent 0, 5, 10 and 15 s ago");
        tokio::time::advance(Duration::from_millis(14_999)).await;
        assert!(!passes(&holds, SESSION), "the newest set's 15 s count");
    }

    #[tokio::test(start_paused = true)]
    async fn the_id_of_a_request_that_waited_long_enough_is_free() {
        for (hook_waits_ms, whole_set) in [(2_000, false), (2_000, true), (60_000, false), (60_000, true)] {
            let holds = Arc::new(Holds::default());
            let _running = holds.admit("dev/laptop", SESSION).unwrap();
            let (sent, elsewhere) = ([from_hook("a", hook_waits_ms)], [on(OTHER, "a")]);
            let mut waiting = Box::pin(holds.put(&sent, false));
            assert!(poll!(waiting.as_mut()).is_pending());
            // The hook's deadline is on the wall clock, which goes on while this one is paused, so the
            // boundary is the end that was recorded.
            let left = holds.state.lock().waiting[0].until - Instant::now();
            assert!(left <= Duration::from_millis(hook_waits_ms as u64).min(LEASE), "{left:?}");
            tokio::time::advance(left - Duration::from_millis(1)).await;
            assert_eq!(holds.put(&elsewhere, whole_set).await, Err(Conflict("a".into())), "it still waits");
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(holds.put(&elsewhere, whole_set).await.unwrap()[0].status, Status::Held, "before the request has noticed its end");
            assert_eq!(waiting.await.unwrap()[0].status, Status::Late);
            assert!(!passes(&holds, OTHER), "and it takes nothing with it");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_waited_leaves_a_later_renewal_as_it_is() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let first = waits(&holds, from_hook("a", 60_000)).await;
        tokio::time::advance(Duration::from_secs(5)).await;
        let set = [Hold { reason: "The reserve is used".into(), ..from_hook("a", 60_000) }];
        let second = tokio::spawn({
            let holds = holds.clone();
            async move { holds.put(&set, true).await.unwrap()[0].status }
        });
        tokio::task::yield_now().await;
        drop(running);
        assert_eq!((first.await.unwrap(), second.await.unwrap()), (Status::Held, Status::Held), "a set that lists the hold clears nothing");
        assert_eq!(holds.admit("dev/laptop", SESSION).unwrap_err().reason, "The reserve is used");
        tokio::time::advance(Duration::from_millis(14_999)).await;
        assert!(!passes(&holds, SESSION), "14.999 s after it was last sent");
    }

    #[tokio::test]
    async fn a_later_change_ends_an_earlier_request_that_still_waits() {
        let empty = async |holds: &Holds| holds.put(&[], true).await.unwrap().len();
        let other = async |holds: &Holds| holds.put(&[on(OTHER, "b")], true).await.unwrap().len();
        let delete = async |holds: &Holds| {
            holds.remove("a");
            0
        };
        for change in 0..3 {
            let holds = Arc::new(Holds::default());
            let running = holds.admit("dev/laptop", SESSION).unwrap();
            let earlier = waits(&holds, from_hook("a", 60_000)).await;
            match change {
                0 => empty(&holds).await,
                1 => other(&holds).await,
                _ => delete(&holds).await,
            };
            assert_eq!(at_once(earlier).await, Status::Late, "change {change}");
            drop(running);
            assert!(passes(&holds, SESSION), "the conversation stays free after change {change}");
        }
    }

    #[tokio::test]
    async fn a_later_hold_takes_the_place_of_one_that_waits_for_the_same_conversation() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let earlier = waits(&holds, from_hook("a", 60_000)).await;
        assert_eq!(status(&holds, on(OTHER, "b")).await, Status::Held);
        holds.remove("b");
        tokio::task::yield_now().await;
        assert!(!earlier.is_finished(), "changes for other conversations leave it");
        let later = waits(&holds, from_hook("c", 60_000)).await;
        assert_eq!(at_once(earlier).await, Status::Late);
        drop(running);
        assert_eq!(at_once(later).await, Status::Held);
        assert_eq!(holds.admit("dev/laptop", SESSION).unwrap_err().hold_id, "c");
    }

    #[tokio::test]
    async fn an_id_belongs_to_one_conversation_while_its_hold_lives() {
        let holds = Arc::new(Holds::default());
        let elsewhere = || on(OTHER, "a");
        let refused = Err(Conflict("a".into()));
        status(&holds, hold("a")).await;
        status(&holds, on(OTHER, "b")).await;
        for (sent, whole_set) in [
            (vec![elsewhere()], false),
            (vec![elsewhere()], true),
            (vec![on(OTHER, "c"), Hold { client_id: "dev/desktop".into(), ..hold("a") }], true),
        ] {
            assert_eq!(holds.put(&sent, whole_set).await, refused);
            assert_eq!(holds.admit("dev/laptop", SESSION).unwrap_err().hold_id, "a");
            assert_eq!(holds.admit("dev/laptop", OTHER).unwrap_err().hold_id, "b", "nothing changed");
        }
        holds.remove("a");
        assert_eq!(status(&holds, elsewhere()).await, Status::Held, "its hold has ended");

        // Nor can it be given away while its hold waits.
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let waiting = waits(&holds, from_hook("a", 60_000)).await;
        assert_eq!(holds.put(&[elsewhere()], false).await, refused);
        assert_eq!(holds.put(&[elsewhere()], true).await, refused);
        drop(running);
        assert_eq!(at_once(waiting).await, Status::Held);
    }

    #[tokio::test]
    async fn a_hold_goes_with_the_request_that_waits_for_it() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let waiting = waits(&holds, from_hook("a", 60_000)).await;
        waiting.abort();
        let _ = waiting.await;
        assert!(holds.state.lock().waiting.is_empty());
        drop(running);
        assert!(passes(&holds, SESSION));
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_conversations_and_ended_holds_are_forgotten() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        holds.admit("dev/laptop", OTHER).unwrap().end();
        status(&holds, hold("a")).await;
        status(&holds, on(OTHER, "b")).await;
        let counts = || {
            let st = holds.state.lock();
            (st.activity.len(), st.held.len())
        };
        holds.prune();
        assert_eq!(counts(), (2, 1));
        for a in holds.state.lock().activity.values_mut() {
            a.finished_ms = now_ms() - REMEMBERED_MS - 1;
        }
        tokio::time::advance(LEASE).await;
        holds.prune();
        assert_eq!(counts(), (1, 0), "the one in flight stays");
        drop(running);
    }

    #[tokio::test]
    async fn the_memory_of_forgotten_conversations_is_given_back() {
        let holds = Arc::new(Holds::default());
        for i in 0..10_000 {
            holds.admit("dev/laptop", &format!("{i:032x}")).unwrap().end();
        }
        let room = || holds.state.lock().activity.capacity();
        let full = room();
        holds.prune();
        assert_eq!(room(), full, "nothing to forget yet");
        for (i, a) in holds.state.lock().activity.values_mut().enumerate() {
            if i >= 100 {
                a.finished_ms = now_ms() - REMEMBERED_MS - 1;
            }
        }
        holds.prune();
        assert!((100..400).contains(&room()), "room for {} after {full}, for the 100 that are left", room());
    }

    #[test]
    fn a_set_has_one_hold_for_each_id_and_conversation() {
        assert!(validate(&[hold("a"), Hold { session_key: OTHER.into(), ..from_hook("b", 0) }]).is_ok());
        assert!(validate(&[]).is_ok());
        for (holds, message) in [
            (vec![hold("")], "needs an id"),
            (vec![hold("a"), on(OTHER, "a")], "two holds have the id"),
            (vec![hold("a"), hold("b")], "for the same conversation"),
            (vec![on("5d5ad6ee-0b2f-4a3b-8f5e-3f1f1b1f1b1f", "a")], "must be a session digest"),
            (vec![on(&SESSION.to_uppercase(), "a")], "must be a session digest"),
            (vec![Hold { quiet_since_ms: None, ..hold("a") }], "needs quiet_since_ms, or wait_until_ms from a hook"),
        ] {
            let e = validate(&holds).unwrap_err().to_string();
            assert!(e.contains(message), "{e}");
        }
    }

    #[tokio::test]
    async fn the_refusal_is_worded_for_the_client() {
        let refusal = Refusal { hold_id: "a".into(), reason: "Held by budget".into(), reopens_at: 1_003_723 };
        let read = async |resp: Response| {
            let (parts, body) = resp.into_parts();
            let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(body, usize::MAX).await.unwrap()).unwrap();
            (parts.status.as_u16(), parts.headers.get(header::RETRY_AFTER).map(|v| v.to_str().unwrap().to_string()), body)
        };
        let claude = read(refusal.response(true, 1_000_000)).await;
        let error = json!({"type": "rate_limit_error", "message": "Held by budget (reset after 1h 2m 3s)"});
        assert_eq!(claude, (429, Some("3723".into()), json!({"type": "error", "error": error})));
        let codex = read(refusal.response(false, 1_000_000)).await;
        let error = json!({"type": "usage_limit_reached", "message": "Held by budget", "resets_at": 1_003_723, "resets_in_seconds": 3723});
        assert_eq!(codex, (429, None, json!({"error": error})), "a retry-after would make Codex wait in silence");

        // For a minute or less, Claude Code would wait and send the request again. The message still has the true time.
        let (_, retry, body) = read(refusal.response(true, 1_003_703)).await;
        assert_eq!((retry.as_deref(), body["error"]["message"].as_str()), (Some("120"), Some("Held by budget (reset after 0h 0m 20s)")));

        // A reopening time that has passed still reads as one to come.
        assert_eq!(read(refusal.response(true, 2_000_000)).await.2["error"]["message"], "Held by budget (reset after 0h 0m 1s)");
        assert_eq!(read(refusal.response(false, 2_000_000)).await.2["error"]["resets_at"], 2_000_001);
    }
}
