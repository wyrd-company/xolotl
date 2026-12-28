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
    /// The hook had stopped waiting before the hold could be taken up. The
    /// turn goes ahead, and the hold is forgotten.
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

/// What a conversation's own requests have done.
#[derive(Default)]
struct Activity {
    in_flight: u32,
    /// When the last one finished, in Unix milliseconds. 0: not remembered.
    finished_ms: i64,
}

#[derive(Default)]
struct State {
    held: HashMap<Conversation, Held>,
    activity: HashMap<Conversation, Activity>,
}

#[derive(Default)]
pub struct Holds {
    state: Mutex<State>,
    /// Notified whenever a conversation's own request ends.
    ended: Notify,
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
    /// Take a hold up, renew it, or say why not. `None`: a request is in
    /// flight, and the hook that asked is still waiting for it to end.
    fn decide(&mut self, hold: &Hold, now_ms: i64) -> Option<Status> {
        let conversation = hold.conversation();
        let now = Instant::now();
        let renews = self.held.get(&conversation).is_some_and(|h| h.id == hold.id && h.expires > now);
        if !renews {
            if hold.wait_until_ms.is_some_and(|until| until <= now_ms) {
                return Some(Status::Late);
            }
            if let Some(activity) = self.activity.get(&conversation) {
                if activity.in_flight > 0 {
                    let waits = hold.quiet_since_ms.is_none() && hold.wait_until_ms.is_some();
                    return if waits { None } else { Some(Status::Busy) };
                }
                if hold.quiet_since_ms.is_some_and(|quiet| activity.finished_ms > quiet) {
                    return Some(Status::Busy);
                }
            }
            tracing::info!(hold = %hold.id, client = %hold.client_id, session = %hold.session_key, "conversation on hold");
        }
        let held = Held { id: hold.id.clone(), reason: hold.reason.clone(), reopens_at: hold.reopens_at, expires: now + LEASE };
        self.held.insert(conversation, held);
        Some(Status::Held)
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
        self.ended.notify_waiters();
        at
    }

    /// Put `sent` on hold: as the whole set, or beside the holds there are.
    /// The answers come once each hold is settled. One from a hook waits for
    /// a request in flight to end, for as long as the hook waits.
    pub async fn put(&self, sent: &[Hold], whole_set: bool) -> Vec<Answer> {
        let mut statuses = vec![None; sent.len()];
        self.settle(sent, &mut statuses, whole_set);
        while let Some(until_ms) = waiting(sent, &statuses).filter_map(|h| h.wait_until_ms).min() {
            // Listen before looking again, so that an end in between is not missed.
            let ended = self.ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            self.settle(sent, &mut statuses, false);
            if waiting(sent, &statuses).next().is_some() {
                let left = Duration::from_millis(until_ms.saturating_sub(now_ms()).max(0) as u64);
                let _ = tokio::time::timeout(left, ended).await;
            }
        }
        let answer = |(hold, status): (&Hold, Option<Status>)| Answer { id: hold.id.clone(), status: status.expect("settled above") };
        sent.iter().zip(statuses).map(answer).collect()
    }

    /// Decide the holds that are not settled yet. As a whole set, they also
    /// end every hold that is not among them.
    fn settle(&self, sent: &[Hold], statuses: &mut [Option<Status>], whole_set: bool) {
        let mut st = self.state.lock();
        let now_ms = now_ms();
        for (hold, status) in sent.iter().zip(statuses).filter(|(_, status)| status.is_none()) {
            *status = st.decide(hold, now_ms);
        }
        if whole_set {
            let kept: HashSet<(&str, &str, &str)> =
                sent.iter().map(|h| (h.client_id.as_str(), h.session_key.as_str(), h.id.as_str())).collect();
            st.held.retain(|c, h| kept.contains(&(c.client.as_str(), c.session.as_str(), h.id.as_str())));
        }
    }

    /// Let a conversation go on. A hold that is not there is already gone.
    pub fn remove(&self, id: &str) {
        self.state.lock().held.retain(|_, h| h.id != id);
    }

    /// Forget holds that ended and conversations that have been quiet for long.
    pub fn prune(&self) {
        let (now, oldest) = (Instant::now(), now_ms() - REMEMBERED_MS);
        let mut st = self.state.lock();
        st.held.retain(|_, h| h.expires > now);
        st.activity.retain(|_, a| a.in_flight > 0 || a.finished_ms > oldest);
    }
}

fn waiting<'a>(sent: &'a [Hold], statuses: &'a [Option<Status>]) -> impl Iterator<Item = &'a Hold> {
    sent.iter().zip(statuses).filter(|(_, status)| status.is_none()).map(|(hold, _)| hold)
}

/// Whether the holds can be sent together: each has an ID, names a session
/// digest, and is the only one with its ID and for its conversation.
pub fn validate(holds: &[Hold]) -> Result<()> {
    let (mut ids, mut conversations) = (HashSet::new(), HashSet::new());
    for hold in holds {
        ensure!(!hold.id.is_empty(), "a hold needs an id");
        let digest = hold.session_key.len() == 32 && hold.session_key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ensure!(digest, "hold {:?}: session_key must be a session digest, 32 lowercase hexadecimal characters", hold.id);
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
            quiet_since_ms: None,
            wait_until_ms: None,
        }
    }

    fn on(session: &str, id: &str) -> Hold {
        Hold { session_key: session.into(), ..hold(id) }
    }

    async fn status(holds: &Holds, hold: Hold) -> Status {
        holds.put(&[hold], false).await[0].status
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
        for quiet in [None, Some(now_ms() + 60_000)] {
            let holds = Arc::new(Holds::default());
            let (first, second) = (holds.admit("dev/laptop", SESSION).unwrap(), holds.admit("dev/laptop", SESSION).unwrap());
            let sent = || Hold { quiet_since_ms: quiet, ..hold("a") };
            assert_eq!(status(&holds, sent()).await, Status::Busy);
            drop(first);
            assert_eq!(status(&holds, sent()).await, Status::Busy, "one of two has ended");
            assert!(passes(&holds, SESSION), "a busy hold refuses nothing");
            drop(second);
            assert_eq!(status(&holds, sent()).await, Status::Held, "nothing is in flight now");
        }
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
        let from_hook = Hold { wait_until_ms: Some(now_ms() + 5_000), ..hold("a") };
        let answer = tokio::spawn({
            let holds = holds.clone();
            async move { status(&holds, from_hook).await }
        });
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
        assert_eq!(status(&holds, Hold { wait_until_ms: Some(now_ms() - 1), ..hold("a") }).await, Status::Late);
        assert!(passes(&holds, SESSION), "the turn went ahead");

        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let until = now_ms() + 100;
        assert_eq!(status(&holds, Hold { wait_until_ms: Some(until), ..hold("a") }).await, Status::Late);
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
        assert_eq!(status(&holds, Hold { id: "b".into(), ..sent.clone() }).await, Status::Late, "another ID is another hold");
        assert_eq!(status(&holds, Hold { session_key: OTHER.into(), ..sent }).await, Status::Late, "as is one for another conversation");
    }

    #[tokio::test]
    async fn the_set_is_replaced_whole_or_changed_one_at_a_time() {
        let holds = Arc::new(Holds::default());
        holds.put(&[hold("a"), on(OTHER, "b")], true).await;
        assert!(!passes(&holds, SESSION) && !passes(&holds, OTHER));
        holds.put(&[hold("a")], true).await;
        assert!(!passes(&holds, SESSION) && passes(&holds, OTHER), "a set without the hold lets its conversation go");
        assert_eq!(status(&holds, on(OTHER, "c")).await, Status::Held);
        assert!(!passes(&holds, SESSION) && !passes(&holds, OTHER), "one more leaves the others");
        holds.remove("a");
        holds.remove("never");
        assert!(passes(&holds, SESSION) && !passes(&holds, OTHER), "one less as well");
        holds.put(&[], true).await;
        assert!(passes(&holds, OTHER));

        // A set in which the conversation's hold has a new ID that is too late lets the conversation go.
        holds.put(&[hold("a")], true).await;
        let late = Hold { wait_until_ms: Some(now_ms() - 1), ..hold("d") };
        assert_eq!(holds.put(&[late], true).await, [Answer { id: "d".into(), status: Status::Late }]);
        assert!(passes(&holds, SESSION));
    }

    #[tokio::test]
    async fn a_whole_set_waits_for_one_hold_without_delaying_the_others() {
        let holds = Arc::new(Holds::default());
        let running = holds.admit("dev/laptop", SESSION).unwrap();
        let set = [Hold { wait_until_ms: Some(now_ms() + 10_000), ..hold("a") }, on(OTHER, "b")];
        let answer = tokio::spawn({
            let holds = holds.clone();
            async move { holds.put(&set, true).await }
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
        holds.put(&[hold("a"), on(OTHER, "b")], true).await;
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
        assert_eq!(status(&holds, Hold { wait_until_ms: Some(now_ms() - 1), ..hold("a") }).await, Status::Late);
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

    #[test]
    fn a_set_has_one_hold_for_each_id_and_conversation() {
        assert!(validate(&[hold("a"), on(OTHER, "b")]).is_ok());
        assert!(validate(&[]).is_ok());
        for (holds, message) in [
            (vec![hold("")], "needs an id"),
            (vec![hold("a"), on(OTHER, "a")], "two holds have the id"),
            (vec![hold("a"), hold("b")], "for the same conversation"),
            (vec![on("5d5ad6ee-0b2f-4a3b-8f5e-3f1f1b1f1b1f", "a")], "must be a session digest"),
            (vec![on(&SESSION.to_uppercase(), "a")], "must be a session digest"),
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
