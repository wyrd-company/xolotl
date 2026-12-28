//! Every figure in these tests is made up.

use std::time::Duration;

use serde_json::Value;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::ScoresEndpoints;
use crate::scores::tests::{aa_entry, aa_page};
use crate::secrets::MemoryStore;

const AA: Source = Source::ArtificialAnalysis;
const LIST: &str = "/api/v2/language/models/free";

struct Bench {
    source: MockServer,
    db: Db,
    secrets: Secrets,
}

impl Bench {
    async fn new() -> Self {
        Self { source: MockServer::start().await, db: Db::in_memory().await.unwrap(), secrets: Arc::new(MemoryStore::default()) }
    }

    /// xolotl as it starts, on what this bench has stored.
    async fn start(&self) -> Scores {
        let endpoints = ScoresEndpoints { artificial_analysis: self.source.uri(), openrouter: self.source.uri() };
        let scores =
            Scores::new(ScoresConfig { endpoints, ..Default::default() }, self.db.clone(), self.secrets.clone(), reqwest::Client::new());
        scores.load().await.unwrap();
        scores
    }

    async fn page(&self, page: u32, body: Value, left: i64) {
        Mock::given(method("GET"))
            .and(path(LIST))
            .and(query_param("page", page.to_string()))
            .and(header("x-api-key", "key-1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ratelimit-remaining", left.to_string())
                    .insert_header("x-ratelimit-reset", (now() + 3600).to_string())
                    .set_body_json(body),
            )
            .mount(&self.source)
            .await;
    }

    async fn requests(&self) -> usize {
        self.source.received_requests().await.unwrap().len()
    }

    async fn stored_copies(&self) -> usize {
        self.db.score_sources().await.unwrap().iter().filter(|(_, body)| body.is_some()).count()
    }

    /// Make the last attempt an old one.
    async fn age(&self, days: i64) {
        sqlx::query("UPDATE score_sources SET attempted_at = attempted_at - ?1, fetched_at = fetched_at - ?1")
            .bind(days * DAY)
            .execute(&self.db.pool)
            .await
            .unwrap();
    }
}

fn high(id: &str, name: &str, slug: &str) -> Value {
    aa_entry(id, &format!("{name} (High)"), &format!("{slug}-high"), "Example AI", 60.0, 0.5)
}

fn row(attempted: Option<i64>, fetched: Option<i64>, error: Option<&str>) -> SourceRow {
    SourceRow {
        attempted_at: attempted,
        fetched_at: fetched,
        error: error.map(str::to_string),
        reason: Some("before".into()),
        ..Default::default()
    }
}

#[test]
fn xolotl_fetches_by_itself_at_most_once_a_day() {
    let now = 1_000 * DAY;
    let ago = |days: i64| now - days * DAY;
    let new = |days: i64| Some(("example-new".to_string(), ago(days)));
    let named = || Some(Some("example-new".to_string()));
    for (what, row, newest, expected) in [
        ("never tried", row(None, None, None), None, Some(None)),
        ("fresh", row(Some(ago(6)), Some(ago(6)), None), None, None),
        ("a week old", row(Some(ago(7)), Some(ago(7)), None), None, Some(None)),
        ("a week old, but tried today", row(Some(now - DAY + 1), Some(ago(7)), None), None, None),
        ("a new model since", row(Some(ago(2)), Some(ago(2)), None), new(1), named()),
        ("a new model within the day", row(Some(now - 60), Some(now - 60), None), Some(("example-new".to_string(), now - 30)), None),
        ("a new model from before", row(Some(ago(2)), Some(ago(2)), None), new(3), None),
        ("failed yesterday", row(Some(ago(1)), Some(ago(3)), Some("no")), None, Some(Some("before".to_string()))),
        ("failed today", row(Some(now - 60), Some(ago(30)), Some("no")), new(0), None),
    ] {
        assert_eq!(due(&row, newest.as_ref(), 7, now), expected, "{what}");
    }
    assert_eq!(due(&row(Some(ago(90)), Some(ago(90)), None), None, 0, now), None, "0 turns the weekly fetch off");
    assert_eq!(due(&row(Some(ago(90)), Some(ago(90)), None), new(1).as_ref(), 0, now), named(), "and nothing else");
}

#[tokio::test]
async fn a_list_of_several_pages_is_one_copy_that_outlives_a_restart() {
    let b = Bench::new().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, true, 7.2), 98).await;
    b.page(2, aa_page(vec![high("2", "Example Small", "example-small")], 2, false, 7.2), 97).await;
    let scores = b.start().await;
    assert_eq!(scores.fetch(AA, None).await, Err(NotFetched::NoKey));
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();

    let seen = |scores: &Scores| {
        let view = scores.view(AA);
        (scores.copy(AA).unwrap().models.len(), view.index_version, view.requests_left, view.error)
    };
    assert_eq!(seen(&scores), (2, Some(7.2), Some(97), None));
    drop(scores);
    let scores = b.start().await;
    assert_eq!(seen(&scores), (2, Some(7.2), Some(97), None));
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 2, "a restart fetches nothing");
}

#[tokio::test]
async fn an_attempt_counts_before_its_first_request_is_answered() {
    let b = Bench::new().await;
    Mock::given(path(LIST)).respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60))).mount(&b.source).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    // The process ends while the first request is on its way.
    assert!(tokio::time::timeout(Duration::from_millis(300), scores.fetch(AA, None)).await.is_err());
    assert!(!scores.view(AA).fetching);
    let scores = b.start().await;
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 1);
}

#[tokio::test]
async fn versions_never_mix_and_a_failed_fetch_keeps_the_copy() {
    let b = Bench::new().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2), 99).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    let before = scores.copy(AA).unwrap();

    b.source.reset().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, true, 7.2), 98).await;
    b.page(2, aa_page(vec![high("2", "Example Small", "example-small")], 2, false, 7.3), 97).await;
    scores.fetch(AA, None).await.unwrap();
    assert_eq!(scores.copy(AA).unwrap(), before);
    assert_eq!(scores.view(AA).error.as_deref(), Some("the index changed its version between two pages"));
    assert_eq!(b.start().await.copy(AA).unwrap(), before);
}

#[tokio::test]
async fn nothing_is_sent_when_no_requests_are_left() {
    let b = Bench::new().await;
    // The first page takes the last request, so the second is not asked for.
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, true, 7.2), 0).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    assert_eq!(b.requests().await, 1);
    assert!(scores.copy(AA).is_none());
    assert!(matches!(scores.fetch(AA, None).await, Err(NotFetched::Limited { .. })));
    assert!(matches!(b.start().await.fetch(AA, None).await, Err(NotFetched::Limited { .. })), "also after a restart");
    assert_eq!(b.requests().await, 1);
}

#[tokio::test]
async fn a_429_waits_for_the_reset() {
    let b = Bench::new().await;
    Mock::given(path(LIST)).respond_with(ResponseTemplate::new(429).insert_header("retry-after", "600")).mount(&b.source).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    let Err(NotFetched::Limited { until }) = scores.fetch(AA, None).await else { panic!("not limited") };
    assert!((590..=600).contains(&(until - now())));
    assert_eq!(b.requests().await, 1);
}

#[tokio::test]
async fn a_refused_key_waits_for_another_one() {
    let b = Bench::new().await;
    Mock::given(path(LIST)).respond_with(ResponseTemplate::new(401)).mount(&b.source).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-2").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    assert_eq!(scores.fetch(AA, None).await, Err(NotFetched::Refused));
    b.age(30).await;
    let scores = b.start().await;
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 1, "not tried again, also after a restart");

    b.source.reset().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2), 99).await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    assert_eq!((scores.copy(AA).unwrap().models.len(), scores.view(AA).error), (1, None));
}

#[tokio::test]
async fn removing_a_key_removes_its_figures_also_from_a_fetch_that_is_running() {
    let b = Bench::new().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2), 99).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    scores.rematch([("example".to_string(), "example-large".to_string())]).await;

    b.source.reset().await;
    let slow = ResponseTemplate::new(200)
        .set_body_json(aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2))
        .set_delay(Duration::from_millis(300));
    Mock::given(path(LIST)).respond_with(slow).mount(&b.source).await;
    let (fetched, ()) = tokio::join!(scores.fetch(AA, None), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        scores.remove_key(AA).await.unwrap();
    });
    fetched.unwrap();
    assert!(scores.copy(AA).is_none());
    assert_eq!(b.stored_copies().await, 0);
    assert_eq!(b.db.score_matches().await.unwrap(), vec![]);
    assert_eq!(b.secrets.get("scores/artificial-analysis").await.unwrap(), None);
    assert_eq!(scores.view(AA), SourceView { fetching: false, ..b.start().await.view(AA) });

    // The same key, entered again while a fetch from before is still running.
    scores.set_key(AA, "key-1").await.unwrap();
    let (fetched, ()) = tokio::join!(scores.fetch(AA, None), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        scores.remove_key(AA).await.unwrap();
        scores.set_key(AA, "key-1").await.unwrap();
    });
    fetched.unwrap();
    assert!(scores.copy(AA).is_none());
    assert_eq!((b.stored_copies().await, scores.view(AA).attempted_at), (0, None));
}

#[tokio::test]
async fn a_fetch_whose_key_is_gone_asks_for_no_further_page() {
    let b = Bench::new().await;
    let first = ResponseTemplate::new(200)
        .insert_header("x-ratelimit-remaining", "50")
        .set_body_json(aa_page(vec![high("1", "Example Large", "example-large")], 1, true, 7.2))
        .set_delay(Duration::from_millis(300));
    Mock::given(path(LIST)).and(query_param("page", "1")).respond_with(first).mount(&b.source).await;
    b.page(2, aa_page(vec![high("2", "Example Small", "example-small")], 2, false, 7.2), 49).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    let (fetched, ()) = tokio::join!(scores.fetch(AA, None), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        scores.remove_key(AA).await.unwrap();
    });
    fetched.unwrap();
    assert_eq!(b.requests().await, 1);
}

#[tokio::test]
async fn a_fetch_whose_key_is_gone_still_tells_the_limit() {
    let b = Bench::new().await;
    let slow = ResponseTemplate::new(200)
        .insert_header("x-ratelimit-remaining", "0")
        .insert_header("x-ratelimit-reset", (now() + 3600).to_string())
        .set_body_json(aa_page(vec![high("1", "Example Large", "example-large")], 1, true, 7.2))
        .set_delay(Duration::from_millis(300));
    Mock::given(path(LIST)).respond_with(slow).mount(&b.source).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    let (fetched, ()) = tokio::join!(scores.fetch(AA, None), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        scores.remove_key(AA).await.unwrap();
        scores.set_key(AA, "key-1").await.unwrap();
    });
    fetched.unwrap();
    assert_eq!(b.requests().await, 1);
    assert_eq!(scores.view(AA).error, None, "it says nothing about the key that is set now");
    assert!(matches!(scores.fetch(AA, None).await, Err(NotFetched::Limited { .. })));
    assert!(matches!(b.start().await.fetch(AA, None).await, Err(NotFetched::Limited { .. })));
}

#[tokio::test]
async fn a_key_that_is_entered_again_does_not_get_around_the_limit() {
    let b = Bench::new().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2), 0).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    scores.remove_key(AA).await.unwrap();
    assert_eq!(scores.view(AA).requests_left, None, "without a key, a source shows nothing");
    for scores in [scores, b.start().await] {
        scores.set_key(AA, "key-1").await.unwrap();
        assert!(matches!(scores.fetch(AA, None).await, Err(NotFetched::Limited { .. })));
        assert_eq!(scores.view(AA).requests_left, Some(0));
    }
    assert_eq!(b.requests().await, 1);

    // Once the limit has reset, the key that was not tried is, without anyone asking.
    sqlx::query("UPDATE score_sources SET resets_at = ?").bind(now() - 1).execute(&b.db.pool).await.unwrap();
    let endpoints = ScoresEndpoints { artificial_analysis: b.source.uri(), openrouter: b.source.uri() };
    let never_weekly = ScoresConfig { fetch_days: 0, endpoints, ..Default::default() };
    let scores = Scores::new(never_weekly, b.db.clone(), b.secrets.clone(), reqwest::Client::new());
    scores.load().await.unwrap();
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 2);
    assert!(scores.copy(AA).is_some());
}

#[tokio::test]
async fn a_copy_without_a_key_is_not_served_and_goes() {
    let b = Bench::new().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2), 99).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    scores.slots.write().get_mut(&AA).unwrap().key = None;
    assert!(scores.copy(AA).is_none(), "the copy is still there, and is not served");
    assert_eq!(scores.view(AA).index_version, None);
    // The process ended after the key was deleted and before the copy was.
    b.secrets.delete("scores/artificial-analysis").await.unwrap();
    let scores = b.start().await;
    assert!(scores.copy(AA).is_none());
    assert_eq!(b.stored_copies().await, 0);
}

#[tokio::test]
async fn a_match_outlives_the_name_it_was_found_by() {
    let b = Bench::new().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2), 99).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    let large = ("example".to_string(), "Example.Large".to_string());
    scores.rematch([large.clone(), ("example".to_string(), "other".to_string())]).await;
    assert_eq!(scores.snapshot().matched(AA, "example", "Example.Large").as_deref(), Some("1"));
    assert_eq!(scores.snapshot().matched(AA, "example", "other"), None);

    b.source.reset().await;
    b.page(
        1,
        aa_page(vec![high("1", "Example Large One", "example-large-one"), high("9", "Example Large", "example-large")], 1, false, 7.2),
        98,
    )
    .await;
    scores.fetch(AA, None).await.unwrap();
    scores.rematch([large.clone()]).await;
    assert_eq!(scores.snapshot().matched(AA, "example", "Example.Large").as_deref(), Some("1"), "renamed, and another took the name");
    assert_eq!(scores.copy(AA).unwrap().scored("1").unwrap().slug, "example-large-one");

    b.source.reset().await;
    b.page(1, aa_page(vec![high("9", "Example Large", "example-large")], 1, false, 7.2), 97).await;
    scores.fetch(AA, None).await.unwrap();
    scores.rematch([large]).await;
    assert_eq!(
        b.start().await.snapshot().matched(AA, "example", "Example.Large").as_deref(),
        Some("9"),
        "the source dropped it, so the name decides again"
    );
}

#[tokio::test]
async fn a_new_model_of_a_chosen_account_is_a_reason_to_fetch() {
    let b = Bench::new().await;
    b.page(1, aa_page(vec![high("1", "Example Large", "example-large")], 1, false, 7.2), 99).await;
    let scores = b.start().await;
    scores.set_key(AA, "key-1").await.unwrap();
    scores.fetch(AA, None).await.unwrap();
    b.age(2).await;
    let scores = b.start().await;
    let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();

    scores.note_models("claude-1", &list(&["example-large", "example-small"])).await;
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 1, "the first list of an account is not news");
    scores.note_models("claude-1", &list(&["example-large"])).await;
    scores.note_models("claude-1", &list(&["example-large", "example-small"])).await;
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 1, "nor is a model that comes back");
    scores.note_models("claude-1", &list(&["example-large", "example-new"])).await;
    scores.fetch_due().await;
    assert_eq!((b.requests().await, scores.view(AA).reason.as_deref()), (2, Some("example-new")));
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 2);

    scores.keep_accounts(&[]).await;
    b.age(2).await;
    let scores = b.start().await;
    scores.note_models("claude-1", &list(&["example-newer"])).await;
    scores.fetch_due().await;
    assert_eq!(b.requests().await, 2, "an account that is chosen again starts afresh");
}
