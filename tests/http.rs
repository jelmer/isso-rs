//! End-to-end HTTP tests against the axum router.
//!
//! We stand up the full stack (in-memory SQLite + handler chain) and drive
//! it with raw Request/Response objects. These tests exist to catch
//! integration-level regressions the unit tests can't — cookie signing,
//! CSRF rejection, JSON shape, status codes.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tower::ServiceExt;

use isso_rs::config::Config;
use isso_rs::hash::Hasher;
use isso_rs::markdown::Renderer;
use isso_rs::notify::Notifier;
use isso_rs::server::{router, AppState};
use isso_rs::signer::Signer;

async fn test_state() -> AppState {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    // Mirror the DB schema from src/db.rs — we can't call db::open against
    // ":memory:" because sqlite's URL handling differs there. Run the
    // CREATE statements directly.
    sqlx::query("CREATE TABLE threads (id INTEGER PRIMARY KEY, uri VARCHAR UNIQUE, title VARCHAR)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE preferences (key VARCHAR PRIMARY KEY, value VARCHAR)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE comments (\
            tid REFERENCES threads(id), id INTEGER PRIMARY KEY, parent INTEGER, \
            created FLOAT NOT NULL, modified FLOAT, mode INTEGER, remote_addr VARCHAR, \
            text VARCHAR NOT NULL, author VARCHAR, email VARCHAR, website VARCHAR, \
            likes INTEGER DEFAULT 0, dislikes INTEGER DEFAULT 0, \
            voters BLOB NOT NULL, notification INTEGER DEFAULT 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER remove_stale_threads AFTER DELETE ON comments BEGIN \
         DELETE FROM threads WHERE id NOT IN (SELECT tid FROM comments); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO preferences (key, value) VALUES ('session-key', 'test-session-key')")
        .execute(&pool)
        .await
        .unwrap();

    let mut config = Config::default();
    config.general.dbpath = ":memory:".into();
    let config = Arc::new(config);
    let signer = Arc::new(Signer::new(b"test-session-key"));
    let notifier = Arc::new(Notifier::new(Arc::clone(&config), Arc::clone(&signer)));
    AppState {
        config,
        db: pool,
        hasher: Arc::new(Hasher::from_config("pbkdf2", "Eech7co8Ohloopo9Ol6baimi").unwrap()),
        signer,
        renderer: Arc::new(Renderer::new()),
        notifier,
    }
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn body_bytes(resp: axum::response::Response) -> Vec<u8> {
    resp.into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

#[tokio::test]
async fn cors_echoes_matching_origin() {
    // Two configured hosts; the caller's Origin matches the second, so we
    // expect it back verbatim in Access-Control-Allow-Origin.
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.general.hosts = vec!["https://example.tld/".into(), "http://example.tld/".into()];
        c
    });
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/config")
                .header(header::ORIGIN, "http://example.tld")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.headers().get("access-control-allow-origin").unwrap(),
        "http://example.tld"
    );
    assert_eq!(
        resp.headers()
            .get("access-control-allow-credentials")
            .unwrap(),
        "true"
    );
    assert_eq!(
        resp.headers().get("access-control-allow-methods").unwrap(),
        "HEAD, GET, POST, PUT, DELETE"
    );
}

#[tokio::test]
async fn cors_preflight_short_circuits() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/new?uri=/x")
                .header(header::ORIGIN, "http://localhost:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // Every CORS header is present even though no handler matched OPTIONS.
    for hdr in [
        "access-control-allow-origin",
        "access-control-allow-credentials",
        "access-control-allow-methods",
    ] {
        assert!(resp.headers().contains_key(hdr), "missing header: {hdr}");
    }
}

#[tokio::test]
async fn get_config_returns_public_knobs() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    // With gravatar off (the default), upstream isso omits the `avatar` key
    // entirely so the client keeps its own default (avatar: true).
    assert_eq!(
        j,
        json!({
            "config": {
                "reply-to-self": false,
                "require-email": false,
                "require-author": false,
                "website-field": true,
                "reply-notifications": false,
                "gravatar": false,
                "feed": false,
            }
        })
    );
}

#[tokio::test]
async fn get_config_emits_avatar_false_only_when_gravatar_on() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.general.gravatar = true;
        c
    });
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(
        j,
        json!({
            "config": {
                "reply-to-self": false,
                "require-email": false,
                "require-author": false,
                "website-field": true,
                "reply-notifications": false,
                "gravatar": true,
                "avatar": false,
                "feed": false,
            }
        })
    );
}

#[tokio::test]
async fn post_new_requires_json_content_type() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/new?uri=/post-1")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("text=hello"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn post_new_rejects_short_text() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/new?uri=/post-1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"text": "hi", "title": "P"})).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let msg = String::from_utf8(body_bytes(resp).await).unwrap();
    assert_eq!(msg, "text is too short (minimum length: 3)");
}

#[tokio::test]
async fn post_new_creates_thread_and_returns_cookie() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/new?uri=/post-2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "text": "hello world",
                        "author": "jane",
                        "email": "jane@example.com",
                        "title": "Post 2",
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let cookies: Vec<_> = resp.headers().get_all(header::SET_COOKIE).iter().collect();
    assert_eq!(cookies.len(), 1, "expected one Set-Cookie header");
    let x_set: Vec<_> = resp.headers().get_all("x-set-cookie").iter().collect();
    assert_eq!(x_set.len(), 1, "expected one X-Set-Cookie header");
    // The per-comment author cookie must stay readable by isso.js (it drives
    // the edit/delete/reply UI), so it must NOT be HttpOnly.
    assert!(
        !cookies[0].to_str().unwrap().contains("HttpOnly"),
        "comment author cookie must not be HttpOnly: {:?}",
        cookies[0]
    );

    let j = body_json(resp).await;
    assert_eq!(j["id"], json!(1));
    assert_eq!(j["parent"], Value::Null);
    assert_eq!(j["author"], json!("jane"));
    assert_eq!(j["mode"], json!(1));
    assert_eq!(j["text"], json!("<p>hello world</p>"));
    assert!(j["hash"].is_string());
}

#[tokio::test]
async fn get_empty_thread_returns_empty_replies() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/?uri=/never-posted")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    let j = body_json(resp).await;
    assert_eq!(j["id"], Value::Null);
    assert_eq!(j["total_replies"], json!(0));
    assert_eq!(j["replies"], json!([]));
}

#[tokio::test]
async fn post_then_get_roundtrip() {
    // Two comments on the same thread — second should be a top-level reply
    // (no explicit parent). Fetch the thread and assert on the shape.
    let app = router(test_state().await);

    for (n, text) in [(1, "first"), (2, "second")] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/new?uri=/roundtrip")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "text": format!("{text} body"),
                            "title": "Roundtrip",
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED, "insert {n} failed");
    }

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/?uri=/roundtrip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["total_replies"], json!(2));
    let replies = j["replies"].as_array().unwrap();
    let texts: Vec<&str> = replies
        .iter()
        .map(|r| r["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, vec!["<p>first body</p>", "<p>second body</p>"]);
}

#[tokio::test]
async fn vote_updates_like_count_and_rejects_duplicate() {
    // Mark the default "peer" the test framework reports (an empty
    // ConnectInfo collapses to 0.0.0.0 inside extract_remote_addr) as a
    // trusted proxy so X-Forwarded-For headers sent by the test are
    // honoured. Without this the fixed peer becomes the effective IP for
    // every request and the two votes collapse to the same voter.
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.server.trusted_proxies = vec!["0.0.0.0".into()];
        c
    });
    let app = router(state);

    let created = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/new?uri=/voted")
                .header(header::CONTENT_TYPE, "application/json")
                // The author needs an XFF too, otherwise the comment itself
                // is stored with remote_addr=0.0.0.0 and self-votes from any
                // other XFF-provided IP would collide via the bloomfilter.
                // We also pick IPs from distinct /24s so the /24-anonymisation
                // step doesn't make the commenter and the voter indistinguishable.
                .header("x-forwarded-for", "192.0.2.1")
                .body(Body::from(
                    serde_json::to_vec(&json!({"text": "vote me", "title": "V"})).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    // First like from a fresh IP.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/id/1/like")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-forwarded-for", "10.0.0.2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j, json!({"likes": 1, "dislikes": 0}));

    // Same IP — bloomfilter rejects, count stays at 1.
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/id/1/like")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-forwarded-for", "10.0.0.2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let j = body_json(resp).await;
    assert_eq!(j, json!({"likes": 1, "dislikes": 0}));
}

#[tokio::test]
async fn view_rejects_cookie_signed_for_another_comment() {
    // A signed cookie only proves isso issued it, not that it was issued
    // for the comment being fetched. Replaying comment 1's token under
    // cookie name "2" must not expose the pending comment 2.
    let state = test_state().await;
    // SHA-1 of the comment text "mine", as POST /new would have signed it.
    let token = state
        .signer
        .sign(&json!([1, "8034c43d15bb7ef42e2cc24255217acfc5f4b2f4"]))
        .unwrap();
    let app = router(state.clone());

    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/t', 'T')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, voters, notification) \
         VALUES (1, NULL, 1.0, 1, '127.0.0.0', 'mine', zeroblob(256), 0), \
                (1, NULL, 2.0, 2, '127.0.0.0', 'secret', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/id/2")
                .header(header::COOKIE, format!("2={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn view_accepts_cookie_signed_for_that_comment() {
    let state = test_state().await;
    // SHA-1 of the comment text "mine", as POST /new would have signed it.
    let token = state
        .signer
        .sign(&json!([1, "8034c43d15bb7ef42e2cc24255217acfc5f4b2f4"]))
        .unwrap();
    let app = router(state.clone());

    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/t', 'T')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, voters, notification) \
         VALUES (1, NULL, 1.0, 1, '127.0.0.0', 'mine', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/id/1")
                .header(header::COOKIE, format!("1={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    let j = body_json(resp).await;
    assert_eq!(j["id"], json!(1));
}

#[tokio::test]
async fn preview_renders_markdown() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/preview")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"text": "hi **world**"})).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j, json!({"text": "<p>hi <strong>world</strong></p>"}));
}

#[tokio::test]
async fn moderate_activate_flips_mode_to_accepted() {
    // Emulate the moderation email click flow: insert a pending comment
    // then hit /id/:id/activate/:key with a key signed for that id.
    let state = test_state().await;
    let key = state.signer.sign(&1_i64).unwrap();

    // Moderation is only enabled when [moderation] enabled=true — without it
    // POST /new returns mode=1. For the test, insert a pending comment directly.
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/m', 'M')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, \
         author, email, website, voters, notification) \
         VALUES (1, NULL, 1000.0, 2, '127.0.0.0', 'pending', NULL, NULL, NULL, zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();

    let resp = moderate(&state, "activate", &key).await;
    assert_eq!(resp.status(), StatusCode::OK);
    // JSON object keys are strings; one comment is now in mode 1.
    assert_eq!(body_json(resp).await, json!({"counts": {"1": 1}}));

    // Mode must have moved 2 -> 1.
    let mode: i64 = sqlx::query_scalar("SELECT mode FROM comments WHERE id = 1")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(mode, 1);

    // Activating again is idempotent.
    let resp = moderate(&state, "activate", &key).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await, json!({"counts": {"1": 1}}));
}

async fn moderate(state: &AppState, action: &str, key: &str) -> axum::response::Response {
    router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/id/1/{action}/{key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn moderate_delete_returns_remaining_counts() {
    let state = test_state().await;
    let key = state.signer.sign(&1_i64).unwrap();
    insert_comment(&state, "doomed").await;

    let resp = moderate(&state, "delete", &key).await;
    assert_eq!(resp.status(), StatusCode::OK);
    // No references remain, so the comment is gone and every mode is empty.
    assert_eq!(body_json(resp).await, json!({"counts": {}}));
}

#[tokio::test]
async fn moderate_get_does_not_break_out_of_script_with_evil_uri() {
    // A thread URI containing `</script>` must not be able to close the
    // inline <script> block in the moderation confirmation page.
    let state = test_state().await;
    let key = state.signer.sign(&1_i64).unwrap();
    let app = router(state.clone());

    let evil_uri = "/blog/</script><script>alert(document.cookie)</script>";
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, ?, 'M')")
        .bind(evil_uri)
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, voters, notification) \
         VALUES (1, NULL, 1.0, 2, '127.0.0.0', 'x', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/id/1/delete/{key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    // Only the page's own closing tag may appear as a literal `</script>`.
    // The payload's `</script>` must have been neutralised to `<\/script>`,
    // so the injected `<script>` never gets a matching close and is inert.
    assert_eq!(
        body.matches("</script>").count(),
        1,
        "attacker URI broke out of the script context: {body}"
    );
    assert!(
        body.contains("<\\/script><script>alert(document.cookie)<\\/script>"),
        "expected the payload to be escaped in place: {body}"
    );
}

#[tokio::test]
async fn moderate_get_does_not_break_out_of_script_with_evil_action() {
    // The capitalized action is interpolated into the inline <script> too;
    // a path segment containing `</script>` must not break out either.
    let state = test_state().await;
    let key = state.signer.sign(&1_i64).unwrap();
    let app = router(state.clone());

    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/m', 'M')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, voters, notification) \
         VALUES (1, NULL, 1.0, 2, '127.0.0.0', 'x', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();

    // Axum percent-decodes the path segment, so `%3C` etc. arrive as
    // `</script>`. The `/` are encoded as `%2F` so they stay in one segment.
    let evil_action = "%3C%2Fscript%3E%3Cscript%3Ealert(1)%3C%2Fscript%3E";
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/id/1/{evil_action}/{key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    // No stray literal `</script>` from the action breaking out of the block,
    // and the title got HTML-escaped rather than injecting a raw tag.
    assert_eq!(
        body.matches("</script>").count(),
        1,
        "attacker action broke out of the script context: {body}"
    );
    assert!(
        !body.contains("<title></script>"),
        "action injected a raw tag into the title: {body}"
    );
}

#[tokio::test]
async fn moderate_rejects_wrong_key() {
    let state = test_state().await;
    let app = router(state.clone());
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/m', 'M')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, voters, notification) \
         VALUES (1, NULL, 1.0, 2, '127.0.0.0', 'x', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();
    // Key is signed for id=999, not the comment we're trying to activate.
    let bad_key = state.signer.sign(&999_i64).unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/id/1/activate/{bad_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unsubscribe_turns_off_notifications() {
    let state = test_state().await;
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/t', 'T')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, email, voters, notification) \
         VALUES (1, NULL, 1.0, 1, '127.0.0.0', 'hi', 'jane@example.com', zeroblob(256), 1)",
    )
    .execute(&state.db)
    .await
    .unwrap();
    let email = "jane@example.com";
    let key = state.signer.sign(&("unsubscribe", email)).unwrap();
    let app = router(state.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/id/1/unsubscribe/{email}/{key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // notification flag now 0.
    let n: i64 = sqlx::query_scalar("SELECT notification FROM comments WHERE id = 1")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn latest_requires_feature_flag_and_limit() {
    // Without latest-enabled = true we 404.
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/latest?limit=5")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // With the flag on but missing/invalid limit → 400.
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.general.latest_enabled = true;
        c
    });
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/latest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn feed_disabled_unless_rss_base_set() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/feed?uri=/any")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn feed_returns_atom_xml_when_enabled() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.rss.base = "https://comments.example.com".into();
        c
    });
    let state_db = state.db.clone();
    let app = router(state.clone());
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/p', 'P')")
        .execute(&state_db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, author, voters, notification) \
         VALUES (1, NULL, 1000.0, 1, '127.0.0.0', 'hello', 'jane', zeroblob(256), 0)",
    )
    .execute(&state_db)
    .await
    .unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/feed?uri=/p")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/atom+xml; charset=utf-8"
    );
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains("<feed"), "got: {body}");
    assert!(body.contains("<title>Comments for comments.example.com/p</title>"));
    assert!(body.contains("jane"));
}

#[tokio::test]
async fn admin_disabled_renders_disabled_html() {
    let app = router(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(
        body.contains("Administration is disabled on this instance"),
        "got: {body}"
    );
}

#[tokio::test]
async fn admin_login_required_without_cookie() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.admin.enabled = true;
        c.admin.password = "hunter2".into();
        c
    });
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(
        body.contains("<form method=\"POST\"") && body.contains("/login/"),
        "expected login.html, got: {body}"
    );
}

#[tokio::test]
async fn admin_login_wrong_password_reshows_form() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.admin.enabled = true;
        c.admin.password = "hunter2".into();
        c
    });
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login/")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("password=wrong"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains("<form method=\"POST\""), "got: {body}");
}

#[tokio::test]
async fn admin_login_right_password_sets_session_cookie_and_redirects() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.admin.enabled = true;
        c.admin.password = "hunter2".into();
        c
    });
    let signer = state.signer.clone();
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login/")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("password=hunter2"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        resolve(
            "http://localhost/login/",
            resp.headers()[header::LOCATION].to_str().unwrap()
        ),
        "http://localhost/admin/"
    );
    // Set-Cookie was stamped and verifies.
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("admin-session cookie present");
    // The admin-session cookie is only read server-side, so it must be
    // HttpOnly to keep any future XSS from exfiltrating it via document.cookie.
    assert!(
        set_cookie.to_str().unwrap().contains("; HttpOnly"),
        "admin-session cookie must be HttpOnly: {set_cookie:?}"
    );
    let value = set_cookie
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .to_string();
    let payload: serde_json::Value = signer.unsign(&value, Some(86400), 0).unwrap();
    assert_eq!(payload, serde_json::json!({"logged": true}));
}

#[tokio::test]
async fn logout_expires_session_cookie_and_redirects_to_login() {
    // The session cookie is HttpOnly, so logout has to clear it server-side.
    let state = test_state().await;
    let app = router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/logout/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        resolve(
            "http://localhost/logout/",
            resp.headers()[header::LOCATION].to_str().unwrap()
        ),
        "http://localhost/login/"
    );
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("clearing Set-Cookie present")
        .to_str()
        .unwrap();
    // Expire the cookie with the same attributes login sets it with, so the
    // browser overwrites and drops it.
    assert!(
        set_cookie.starts_with("admin-session=;"),
        "expected empty admin-session value: {set_cookie:?}"
    );
    assert!(
        set_cookie.contains("Max-Age=0"),
        "expected Max-Age=0 to expire the cookie: {set_cookie:?}"
    );
    assert!(
        set_cookie.contains("; HttpOnly"),
        "clearing cookie must match the HttpOnly attribute: {set_cookie:?}"
    );
}

#[tokio::test]
async fn admin_lists_comments_with_valid_session() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.admin.enabled = true;
        c.admin.password = "hunter2".into();
        c
    });
    // Seed some comments so the admin listing has something to show.
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/adminp', 'AdminPost')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, author, voters, notification) \
         VALUES (1, NULL, 1000.0, 2, '127.0.0.0', 'pending one', 'alice', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();

    // Forge the session cookie by signing {logged:true}.
    let session = state
        .signer
        .sign(&serde_json::json!({"logged": true}))
        .unwrap();
    let app = router(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/?mode=2")
                .header(header::COOKIE, format!("admin-session={session}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("pending one"), "missing comment text: {body}");
    assert!(body.contains("alice"), "missing author: {body}");
    assert!(
        body.contains("class=\"label label-pending active\""),
        "pending tab not active: {body}"
    );
}

#[tokio::test]
async fn post_count_returns_parallel_list() {
    let app = router(test_state().await);
    // Post one comment on /a, zero on /b.
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/new?uri=/a")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"text": "one comment", "title": "A"})).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/count")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!(["/a", "/b"])).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j, json!([1, 0]));
}

async fn insert_comment(state: &AppState, text: &str) {
    sqlx::query("INSERT OR IGNORE INTO threads (id, uri, title) VALUES (1, '/t', 'T')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, voters, notification) \
         VALUES (1, NULL, 1.0, 1, '127.0.0.0', ?, zeroblob(256), 0)",
    )
    .bind(text)
    .execute(&state.db)
    .await
    .unwrap();
}

async fn send_with_cookie(state: &AppState, method: &str, id: i64, cookie: &str) -> StatusCode {
    let mut req = Request::builder()
        .method(method)
        .uri(format!("/id/{id}?plain=1"))
        .header(header::COOKIE, format!("{id}={cookie}"));
    let body = if method == "PUT" {
        req = req.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&json!({"text": "Hijacked"})).unwrap())
    } else {
        Body::empty()
    };
    router(state.clone())
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn edit_cookie_of_foreign_shape_is_rejected() {
    // The signer is shared with the admin session, moderation and
    // unsubscribe tokens, so payloads of another shape must be refused.
    let state = test_state().await;
    insert_comment(&state, "Lorem ipsum ...").await;
    for payload in [
        json!({"logged": true}),
        json!(1),
        json!(["unsubscribe", "bob@example.org"]),
        json!("nope"),
        json!([]),
    ] {
        let token = state.signer.sign(&payload).unwrap();
        for method in ["GET", "PUT", "DELETE"] {
            assert_eq!(
                send_with_cookie(&state, method, 1, &token).await,
                StatusCode::FORBIDDEN,
                "{method} with payload {payload}"
            );
        }
    }
}

#[tokio::test]
async fn edit_cookie_for_missing_comment_is_rejected() {
    let state = test_state().await;
    let token = state.signer.sign(&json!([99, "deadbeef"])).unwrap();
    for method in ["GET", "PUT", "DELETE"] {
        assert_eq!(
            send_with_cookie(&state, method, 99, &token).await,
            StatusCode::NOT_FOUND,
            "{method}"
        );
    }
}

async fn post_new(state: &AppState, body: Value) -> axum::response::Response {
    router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/new?uri=/guarded")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn guard_rejection_reports_reason() {
    let state = test_state().await;
    let comment = json!({"text": "Lorem ipsum", "title": "Guarded"});
    // The default ratelimit allows two comments per minute.
    for _ in 0..2 {
        assert_eq!(
            post_new(&state, comment.clone()).await.status(),
            StatusCode::CREATED
        );
    }
    let resp = post_new(&state, comment).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(resp).await, json!({"reason": "ratelimit"}));
}

#[tokio::test]
async fn guard_rejection_reports_missing_email() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.guard.require_email = true;
        c
    });
    let resp = post_new(&state, json!({"text": "Lorem ipsum", "title": "Guarded"})).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(resp).await, json!({"reason": "require-email"}));
}

#[tokio::test]
async fn previously_approved_email_skips_moderation() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.moderation.enabled = true;
        c.moderation.approve_if_email_previously_approved = true;
        c
    });
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, '/guarded', 'Guarded')")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, email, voters, notification) \
         VALUES (1, NULL, strftime('%s', 'now'), 1, '10.0.0.0', 'old', 'known@example.com', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();

    let resp = post_new(
        &state,
        json!({"text": "Lorem ipsum", "email": "known@example.com"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(body_json(resp).await["mode"], json!(1));

    let resp = post_new(
        &state,
        json!({"text": "Lorem ipsum", "email": "new@example.com"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(body_json(resp).await["mode"], json!(2));
}

#[tokio::test]
async fn email_is_html_escaped_before_storing() {
    let state = test_state().await;
    let resp = post_new(
        &state,
        json!({"text": "Lorem ipsum", "title": "T", "email": "a&b<c>@example.com"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let email: String = sqlx::query_scalar("SELECT email FROM comments WHERE id = 1")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(email, "a&amp;b&lt;c&gt;@example.com");
}

/// Where a browser that is at `page` (the external URL, under a reverse
/// proxy that strips `/isso`) ends up when following `link`.
fn resolve(page: &str, link: &str) -> String {
    url::Url::parse(page)
        .unwrap()
        .join(link)
        .unwrap()
        .to_string()
}

fn admin_state(state: &mut AppState, public_endpoint: &str) {
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.admin.enabled = true;
        c.admin.password = "hunter2".into();
        c.server.public_endpoint = public_endpoint.into();
        c
    });
}

#[tokio::test]
async fn login_redirects_under_proxy_prefix() {
    let mut state = test_state().await;
    admin_state(&mut state, "https://example.com/isso");
    let resp = router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login/")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("password=hunter2"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(
        resolve("https://example.com/isso/login/", location),
        "https://example.com/isso/admin/"
    );
}

#[tokio::test]
async fn logout_redirects_under_proxy_prefix() {
    let resp = router(test_state().await)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/logout/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let location = resp.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(
        resolve("https://example.com/isso/logout/", location),
        "https://example.com/isso/login/"
    );
}

#[tokio::test]
async fn login_form_posts_under_proxy_prefix() {
    // No public-endpoint and no forwarding headers: all isso sees is the
    // Host header.
    let mut state = test_state().await;
    admin_state(&mut state, "");
    let resp = router(state)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/")
                .header(header::HOST, "example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    let action = body
        .split("<form method=\"POST\" action=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("login form present")
        .replace("&#x2f;", "/");
    assert_eq!(
        resolve("https://example.com/isso/admin/", &action),
        "https://example.com/isso/login/"
    );
}

async fn insert_thread_with_comment(state: &AppState, uri: &str) {
    sqlx::query("INSERT INTO threads (id, uri, title) VALUES (1, ?, 'T')")
        .bind(uri)
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO comments (tid, parent, created, mode, remote_addr, text, voters, notification) \
         VALUES (1, NULL, 1.0, 1, '127.0.0.0', 'x', zeroblob(256), 0)",
    )
    .execute(&state.db)
    .await
    .unwrap();
}

async fn get_page(state: &AppState, uri: &str, cookie: &str) -> String {
    let resp = router(state.clone())
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::HOST, "comments.example.com")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    String::from_utf8(body_bytes(resp).await).unwrap()
}

/// The thread link's `href` in the admin listing, with entities decoded.
fn admin_thread_href(page: &str) -> String {
    scraper::Html::parse_document(page)
        .select(&scraper::Selector::parse(".thread-title a, .isso-comment-header div a").unwrap())
        .next()
        .expect("thread link")
        .value()
        .attr("href")
        .expect("href")
        .to_string()
}

#[tokio::test]
async fn admin_thread_links_stay_on_the_site() {
    for (uri, expected) in [
        ("/post", "https://blog.example/post"),
        ("my-id", "https://blog.example/my-id"),
        (
            "javascript:alert(1)",
            "https://blog.example/javascript:alert(1)",
        ),
        (".evil.example/x", "https://blog.example/.evil.example/x"),
    ] {
        let mut state = test_state().await;
        state.config = Arc::new({
            let mut c = (*state.config).clone();
            c.admin.enabled = true;
            c.general.hosts = vec!["https://blog.example/".into()];
            c
        });
        insert_thread_with_comment(&state, uri).await;
        let session = state
            .signer
            .sign(&serde_json::json!({"logged": true}))
            .unwrap();
        let cookie = format!("admin-session={session}");
        for page in ["/admin/?mode=1", "/admin/?mode=1&order_by=tid"] {
            let body = get_page(&state, page, &cookie).await;
            assert_eq!(admin_thread_href(&body), expected, "{page}");
        }
    }
}

#[tokio::test]
async fn moderate_redirect_cannot_change_host() {
    let state = test_state().await;
    insert_thread_with_comment(&state, ".evil.example/x").await;
    let key = state.signer.sign(&1_i64).unwrap();
    let body = get_page(&state, &format!("/id/1/activate/{key}"), "").await;
    let link = body
        .split_once("window.location.href = \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(link, _)| link);
    assert_eq!(
        link,
        Some("http://comments.example.com/.evil.example/x#isso-1")
    );
}

#[tokio::test]
async fn feed_links_cannot_change_host() {
    let mut state = test_state().await;
    state.config = Arc::new({
        let mut c = (*state.config).clone();
        c.rss.base = "https://blog.example".into();
        c
    });
    insert_thread_with_comment(&state, ".evil.example/x").await;
    let body = get_page(&state, "/feed?uri=.evil.example/x", "").await;
    let link = body
        .split_once("<link href=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(link, _)| link);
    assert_eq!(link, Some("https://blog.example/.evil.example/x#isso-1"));
}

#[tokio::test]
async fn post_new_rejects_script_uris() {
    for (uri, expected) in [
        ("javascript:alert(1)", StatusCode::BAD_REQUEST),
        ("%20JaVa%09Script:alert(1)", StatusCode::BAD_REQUEST),
        ("data:text/html,x", StatusCode::BAD_REQUEST),
        ("vbscript:x", StatusCode::BAD_REQUEST),
        ("/javascript:x", StatusCode::CREATED),
        ("my-id", StatusCode::CREATED),
        ("post:12", StatusCode::CREATED),
    ] {
        let state = test_state().await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/new?uri={uri}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text": "hello", "title": "T"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected, "{uri}");
    }
}
