use crate::{
    auth::jwt::{create_token, validate_token},
    config::Config,
    state::AppState,
};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    SqlitePool,
};
use tower::ServiceExt;

struct Fixture {
    db: SqlitePool,
    app: Router,
    admin: String,
    member: String,
    outsider: String,
}

#[tokio::test]
async fn dashboard_server_health_requires_admin_and_checks_one_saved_snapshot() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call("GET", "/api/admin/server-status", "", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.call("GET", "/api/admin/server-status", &f.member, Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, initial) = f
        .call("GET", "/api/admin/server-status", &f.admin, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    for field in ["id_server", "relay_server", "api_url", "presence_server"] {
        assert_eq!(initial["checks"][field], "not_configured");
    }
    assert_eq!(initial["report"]["agent"]["connected"], false);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable = closed.local_addr().unwrap().to_string();
    drop(closed);
    let mut settings = initial["report"]["settings"].clone();
    settings["id_server"] = json!(endpoint);
    settings["relay_server"] = json!(unreachable);
    settings["api_url"] = json!(format!("http://{endpoint}"));
    settings["public_key"] = json!("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    let (status, saved) = f
        .call("PUT", "/api/admin/server-settings", &f.admin, settings)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, health) = f
        .call("GET", "/api/admin/server-status", &f.admin, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["checks"]["id_server"], "tcp_reachable");
    assert_eq!(health["checks"]["api_url"], "tcp_reachable");
    assert_eq!(health["checks"]["relay_server"], "unreachable");
    assert_eq!(health["checks"]["revision"], saved["settings"]["revision"]);
    assert_eq!(
        health["checks"]["revision"],
        health["report"]["settings"]["revision"]
    );
    assert!(health["checks"]["notice"]
        .as_str()
        .unwrap()
        .contains("does not validate"));
}
impl Fixture {
    async fn new() -> Self {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        crate::db::run_migrations(&db).await;
        static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let hash = HASH.get_or_init(|| {
            crate::auth::password::hash_password("a-secure-test-password").unwrap()
        });
        for (id, name, admin) in [
            (1, "admin", true),
            (2, "member", false),
            (3, "outsider", false),
        ] {
            sqlx::query(
                "INSERT INTO users(id, username, password_hash, is_admin) VALUES (?, ?, ?, ?)",
            )
            .bind(id)
            .bind(name)
            .bind(hash)
            .bind(admin)
            .execute(&db)
            .await
            .unwrap();
        }
        sqlx::raw_sql("INSERT INTO address_books(guid, name, owner_id, is_personal) VALUES ('shared', 'Shared', 1, FALSE), ('personal', 'Personal', 1, TRUE);
            INSERT INTO ab_shares(ab_guid, user_id, rule) VALUES ('shared', 2, 1);
            INSERT INTO tags(ab_guid, name) VALUES ('shared', 'work');
            INSERT INTO peers(ab_guid, rustdesk_id, alias) VALUES ('shared', '100', 'Original');
            INSERT INTO peer_tags(peer_id, tag_id) VALUES (1, 1);")
            .execute(&db).await.unwrap();
        let mut config: Config = toml::from_str("").unwrap();
        config.jwt_secret = "test-secret-longer-than-thirty-two-characters".into();
        let mut tokens = Vec::new();
        for (id, name, admin) in [
            (1, "admin", true),
            (2, "member", false),
            (3, "outsider", false),
        ] {
            let token = create_token(name, id, admin, &config.jwt_secret, 1).unwrap();
            let claims = validate_token(&token, &config.jwt_secret).unwrap();
            sqlx::query("INSERT INTO sessions(id, user_id, expires_at) VALUES (?, ?, ?)")
                .bind(claims.jti)
                .bind(id)
                .bind(claims.exp as i64)
                .execute(&db)
                .await
                .unwrap();
            tokens.push(token);
        }
        let app = Router::new()
            .merge(crate::routes::api_router())
            .fallback(crate::routes::frontend::serve_frontend)
            .with_state(AppState {
                db: db.clone(),
                config,
            });
        Self {
            db,
            app,
            admin: tokens[0].clone(),
            member: tokens[1].clone(),
            outsider: tokens[2].clone(),
        }
    }
    async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("Content-Type", "application/json");
        if !token.is_empty() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(
                request
                    .body(if body.is_null() {
                        Body::empty()
                    } else {
                        Body::from(body.to_string())
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 3 * 1024 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[tokio::test]
async fn readonly_share_rejects_all_peer_and_tag_mutations() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call("GET", "/api/ab/peers?ab=shared", &f.member, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    for (method, path, body) in [
        ("POST", "/api/ab/peer/add/shared", json!({"id":"200"})),
        (
            "PUT",
            "/api/ab/peer/update/shared",
            json!({"id":"100", "alias":"Changed"}),
        ),
        ("DELETE", "/api/ab/peer/shared", json!(["100"])),
        ("POST", "/api/ab/tag/add/shared", json!({"name":"new"})),
        (
            "PUT",
            "/api/ab/tag/rename/shared",
            json!({"old":"work", "new":"renamed"}),
        ),
        (
            "PUT",
            "/api/ab/tag/update/shared",
            json!({"name":"work", "color":1}),
        ),
        ("DELETE", "/api/ab/tag/shared", json!(["work"])),
    ] {
        assert_eq!(
            f.call(method, path, &f.member, body).await.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(
        f.call("GET", "/api/ab/peers?ab=shared", &f.outsider, Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn strongest_group_share_grants_write_and_profiles_are_deduplicated() {
    let f = Fixture::new().await;
    sqlx::raw_sql(
        "INSERT INTO groups(id, name) VALUES (1, 'Support'); INSERT INTO user_groups VALUES (2, 1);
        INSERT INTO ab_shares(ab_guid, group_id, rule) VALUES ('shared', 1, 2);",
    )
    .execute(&f.db)
    .await
    .unwrap();
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peer/add/shared",
            &f.member,
            json!({"id":"200"})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, body) = f
        .call("GET", "/api/ab/shared/profiles", &f.member, Value::Null)
        .await;
    assert_eq!(body["total"], 1);
    assert_eq!(body["data"][0]["rule"], 2);
}

#[tokio::test]
async fn logout_revokes_only_that_session() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call("POST", "/api/logout", &f.member, json!({})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        f.call("GET", "/api/currentUser", &f.member, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.call("GET", "/api/currentUser", &f.admin, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn privileges_are_loaded_from_database_not_stale_token() {
    let f = Fixture::new().await;
    sqlx::query("UPDATE users SET is_admin = FALSE WHERE id = 1")
        .execute(&f.db)
        .await
        .unwrap();
    assert_eq!(
        f.call("GET", "/api/users", &f.admin, Value::Null).await.0,
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE users SET status = 0 WHERE id = 2")
        .execute(&f.db)
        .await
        .unwrap();
    assert_eq!(
        f.call("GET", "/api/currentUser", &f.member, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn disabled_and_reenabled_user_does_not_regain_old_session() {
    let f = Fixture::new().await;
    for status in [0, 1] {
        assert_eq!(
            f.call("PUT", "/api/users/2", &f.admin, json!({"status":status}))
                .await
                .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        f.call("GET", "/api/currentUser", &f.member, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.call("PUT", "/api/users/1", &f.admin, json!({"is_admin":false}))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn password_change_revokes_sessions() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call(
            "PUT",
            "/api/users/2",
            &f.admin,
            json!({"password":"a-new-secure-password"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call("GET", "/api/currentUser", &f.member, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn partial_update_preserves_other_fields_and_clears_tags() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/shared",
            &f.admin,
            json!({"id":"100", "alias":"New", "tags":[]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, body) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.admin, Value::Null)
        .await;
    assert_eq!(body["data"][0]["alias"], "New");
    assert_eq!(body["data"][0]["tags"], json!([]));
    assert_eq!(body["data"][0]["id"], "100");
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/shared",
            &f.admin,
            json!({"id":"missing", "alias":"New"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn invalid_tag_rolls_back_peer_update() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/shared",
            &f.admin,
            json!({"id":"100", "alias":"Lost", "tags":["missing"]})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (_, body) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.admin, Value::Null)
        .await;
    assert_eq!(body["data"][0]["alias"], "Original");
    assert_eq!(body["data"][0]["tags"], json!(["work"]));
}

#[tokio::test]
async fn pagination_and_filters_cover_records_beyond_first_page() {
    let f = Fixture::new().await;
    for id in 200..305 {
        sqlx::query("INSERT INTO peers(ab_guid, rustdesk_id, alias) VALUES ('shared', ?, ?)")
            .bind(id.to_string())
            .bind(format!("Device {id}"))
            .execute(&f.db)
            .await
            .unwrap();
    }
    let (_, body) = f
        .call(
            "GET",
            "/api/ab/peers?ab=shared&current=2&pageSize=100",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(body["total"], 106);
    assert_eq!(body["data"].as_array().unwrap().len(), 6);
    let (_, body) = f
        .call(
            "GET",
            "/api/ab/peers?ab=shared&q=DEVICE%20304",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(body["total"], 1);
    assert_eq!(body["data"][0]["id"], "304");
    let (_, body) = f
        .call(
            "GET",
            "/api/ab/peers?ab=shared&tag=work",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(body["total"], 1);
    for query in [
        "pageSize=-1",
        "pageSize=101",
        "current=0",
        "current=9223372036854775807&pageSize=100",
    ] {
        assert_eq!(
            f.call(
                "GET",
                &format!("/api/ab/peers?ab=shared&{query}"),
                &f.admin,
                Value::Null
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn legacy_replacement_rolls_back_on_duplicate_ids() {
    let f = Fixture::new().await;
    sqlx::query("INSERT INTO peers(ab_guid, rustdesk_id) VALUES ('personal', 'original')")
        .execute(&f.db)
        .await
        .unwrap();
    let data =
        json!({"peers":[{"id":"duplicate"},{"id":"duplicate"}],"tags":["new"],"tag_colors":"{}"});
    assert_eq!(
        f.call(
            "POST",
            "/api/ab",
            &f.admin,
            json!({"data":data.to_string()})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM peers WHERE rustdesk_id = 'original'")
            .fetch_one(&f.db)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn deletes_accept_client_lists_and_web_objects_and_cascade() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call("DELETE", "/api/ab/tag/shared", &f.admin, json!(["work"]))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call(
            "DELETE",
            "/api/ab/peer/shared",
            &f.admin,
            json!({"ids":["100"]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM peer_tags")
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn audit_requires_admin_and_events_require_identity_by_default() {
    let f = Fixture::new().await;
    assert_eq!(
        f.call("GET", "/api/audit-log", &f.member, Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.call("POST", "/api/audit", "", json!({"action":"connect"}))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.call("POST", "/api/audit", &f.member, json!({"action":"connect"}))
            .await
            .0,
        StatusCode::OK
    );
    let (_, body) = f
        .call("GET", "/api/audit-log?pageSize=1", &f.admin, Value::Null)
        .await;
    assert_eq!(body["total"], 1);
    assert_eq!(body["data"][0]["user_id"], 2);
    assert_eq!(
        f.call("GET", "/api/unknown", "", Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn migrations_are_atomic_idempotent_and_detect_edits() {
    let f = Fixture::new().await;
    crate::db::run_migrations(&f.db).await;
    let bad = [(
        "009_bad.sql",
        "CREATE TABLE rollback_test(id INTEGER); INSERT INTO missing_table VALUES(1);",
    )];
    assert!(crate::db::apply_migrations(&f.db, &bad).await.is_err());
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'rollback_test')",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert!(!exists);
    let good = [(
        "009_good.sql",
        "CREATE TABLE literal_test(value TEXT); INSERT INTO literal_test VALUES ('a;b');",
    )];
    crate::db::apply_migrations(&f.db, &good).await.unwrap();
    let value: String = sqlx::query_scalar("SELECT value FROM literal_test")
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(value, "a;b");
    assert!(
        crate::db::apply_migrations(&f.db, &[("009_good.sql", "SELECT 1;")])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn personal_book_is_unique_and_repeated_reads_are_idempotent() {
    let f = Fixture::new().await;
    for _ in 0..3 {
        assert_eq!(
            f.call("GET", "/api/ab/personal", &f.member, Value::Null)
                .await
                .0,
            StatusCode::OK
        );
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM address_books WHERE owner_id = 2 AND is_personal = TRUE",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn login_issues_distinct_persistent_sessions_and_rejects_bad_password() {
    let f = Fixture::new().await;
    let (status, first) = f
        .call(
            "POST",
            "/api/login",
            "",
            json!({"username":"member", "password":"a-secure-test-password"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["type"], "access_token");
    let token = first["access_token"].as_str().unwrap();
    assert_ne!(token, f.member);
    assert_eq!(
        f.call("GET", "/api/currentUser", token, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call(
            "POST",
            "/api/login",
            "",
            json!({"username":"member", "password":"wrong"})
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn config_rejects_unsafe_secrets_origins_and_expiry() {
    let mut config: Config = toml::from_str("").unwrap();
    assert!(config.validate().is_err());
    config.jwt_secret = "a-valid-test-secret-with-at-least-32-characters".into();
    assert!(config.validate().is_ok());
    for endpoint in ["hbbs:21115", "192.0.2.1:21115", "[2001:db8::1]:21115"] {
        config.rendezvous_server = endpoint.into();
        assert!(config.validate().is_ok(), "{endpoint}");
    }
    for endpoint in [
        "https://hbbs:21115",
        "hbbs",
        "hbbs:0",
        "user@hbbs:21115",
        "hbbs:21115/path",
        "hbbs:99999",
    ] {
        config.rendezvous_server = endpoint.into();
        assert!(config.validate().is_err(), "{endpoint}");
    }
    config.rendezvous_server.clear();
    config.cors_origins = vec!["*".into()];
    assert!(config.validate().is_err());
    config.cors_origins = vec!["https://example.com".into()];
    assert!(config.validate().is_ok());
    config.token_expiry_hours = u64::MAX;
    assert!(config.validate().is_err());
    config.token_expiry_hours = 1;
    config.jwt_secret = "weak".into();
    assert!(config.validate().is_err());
}

#[tokio::test]
async fn admin_routes_validate_groups_and_reject_non_admins() {
    let f = Fixture::new().await;
    for path in ["/api/users", "/api/groups"] {
        assert_eq!(
            f.call("GET", path, &f.member, Value::Null).await.0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        f.call("POST", "/api/groups", &f.admin, json!({"name":"   "}))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        f.call("POST", "/api/groups", &f.admin, json!({"name":"Support"}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call("POST", "/api/groups", &f.admin, json!({"name":"Support"}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.call(
            "PUT",
            "/api/groups/99999",
            &f.admin,
            json!({"name":"Missing"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.call("PUT", "/api/users/1", &f.admin, json!({"is_admin":false}))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn expired_or_unregistered_sessions_are_rejected_even_with_valid_signature() {
    let f = Fixture::new().await;
    sqlx::query("UPDATE sessions SET expires_at = unixepoch() - 1 WHERE user_id = 2")
        .execute(&f.db)
        .await
        .unwrap();
    assert_eq!(
        f.call("GET", "/api/currentUser", &f.member, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let token = create_token(
        "admin",
        1,
        true,
        "test-secret-longer-than-thirty-two-characters",
        1,
    )
    .unwrap();
    assert_eq!(
        f.call("GET", "/api/currentUser", &token, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn login_rate_limit_also_covers_unknown_users() {
    let f = Fixture::new().await;
    let username = format!("missing-{}", uuid::Uuid::new_v4());
    for _ in 0..10 {
        assert_eq!(
            f.call(
                "POST",
                "/api/login",
                "",
                json!({"username":username,"password":"wrong"})
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        f.call(
            "POST",
            "/api/login",
            "",
            json!({"username":username,"password":"wrong"})
        )
        .await
        .0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn client_bodyless_posts_preserve_get_contracts_and_enforce_authentication() {
    let f = Fixture::new().await;
    for path in [
        "/api/ab/personal",
        "/api/ab/settings",
        "/api/ab/shared/profiles",
        "/api/ab/peers?ab=shared",
        "/api/ab/tags/shared",
    ] {
        assert_eq!(
            f.call("POST", path, "", Value::Null).await.0,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        assert_eq!(
            f.call("POST", path, &f.member, Value::Null).await.0,
            StatusCode::OK,
            "{path}"
        );
    }
    let (_, post) = f
        .call("POST", "/api/ab/personal", &f.admin, Value::Null)
        .await;
    let (_, get) = f
        .call("GET", "/api/ab/personal", &f.admin, Value::Null)
        .await;
    assert_eq!(post["guid"], "personal");
    assert!(post.get("data").is_none());
    assert_eq!(get["data"], post);
    let (_, post) = f
        .call("POST", "/api/ab/tags/shared", &f.member, Value::Null)
        .await;
    let (_, get) = f
        .call("GET", "/api/ab/tags/shared", &f.member, Value::Null)
        .await;
    assert!(post.is_array());
    assert_eq!(post[0]["name"], "work");
    assert_eq!(get["data"], post);
    let (_, get) = f
        .call("GET", "/api/ab/settings", &f.member, Value::Null)
        .await;
    let (_, post) = f
        .call("POST", "/api/ab/settings", &f.member, Value::Null)
        .await;
    assert_eq!(get, post);
    assert_eq!(post["max_peer_one_ab"], 0);
    for path in [
        "/api/ab/shared/profiles",
        "/api/ab/peers?ab=shared&current=1&pageSize=1",
    ] {
        let (_, get) = f.call("GET", path, &f.member, Value::Null).await;
        let (_, post) = f.call("POST", path, &f.member, Value::Null).await;
        assert_eq!(get, post);
        assert!(post["data"].is_array());
    }
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peers?ab=shared&pageSize=-1",
            &f.member,
            Value::Null
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    for path in ["/api/ab/tags/shared", "/api/ab/peers?ab=shared"] {
        assert_eq!(
            f.call("POST", path, &f.outsider, Value::Null).await.0,
            StatusCode::FORBIDDEN
        );
    }
    let request = Request::builder()
        .method("POST")
        .uri("/api/ab/personal")
        .header("Authorization", format!("Bearer {}", f.admin))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        f.app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn device_inventory_is_paginated_and_never_exposed_to_ordinary_accounts() {
    let f = Fixture::new().await;
    sqlx::raw_sql("INSERT INTO devices(rustdesk_id, hostname, platform, version) VALUES ('001234', 'Office', 'Windows', '1.test');
        INSERT INTO devices(rustdesk_id, hostname, platform, os, last_online) VALUES
          ('002345', 'Offline', 'Linux', 'Linux / Debian', datetime('now', '-1 day')),
          ('003456', 'Future', 'Linux', '', datetime('now', '+1 day'));")
        .execute(&f.db).await.unwrap();
    let path = "/api/peers?accessible=&status=1&current=1&pageSize=1";
    let (status, first) = f.call("GET", path, &f.admin, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["total"], 3);
    assert_eq!(first["data"].as_array().unwrap().len(), 1);
    let peer = &first["data"][0];
    assert_eq!(peer["id"], "001234");
    assert!(peer["id"].is_string());
    assert_eq!(
        peer["info"],
        json!({"device_name":"Office", "os":"Windows", "version":"1.test", "username":""})
    );
    assert_eq!(peer["status"], 1);
    for key in ["user", "user_name", "device_group_name", "note"] {
        assert_eq!(peer[key], "");
    }
    let (_, second) = f
        .call(
            "GET",
            "/api/peers?accessible=&status=1&current=2&pageSize=1",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(second["data"][0]["id"], "002345");
    assert_eq!(second["data"][0]["status"], 0);
    assert_eq!(second["data"][0]["info"]["os"], "Linux / Debian");
    let (_, third) = f
        .call(
            "GET",
            "/api/peers?current=3&pageSize=1",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(third["data"][0]["status"], 0);
    for token in [&f.member, &f.outsider] {
        let (status, response) = f.call("GET", path, token, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response, json!({"data":[],"total":0}));
    }
    assert_eq!(
        f.call("GET", path, "", Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );
    for query in [
        "pageSize=-1",
        "pageSize=101",
        "current=0",
        "current=9223372036854775807&pageSize=100",
    ] {
        assert_eq!(
            f.call("GET", &format!("/api/peers?{query}"), &f.admin, Value::Null)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn accessible_device_groups_do_not_reuse_user_groups() {
    let f = Fixture::new().await;
    sqlx::query("INSERT INTO groups(name) VALUES ('User group, not a device group')")
        .execute(&f.db)
        .await
        .unwrap();
    for token in [&f.admin, &f.member] {
        let (status, body) = f
            .call(
                "GET",
                "/api/device-group/accessible?current=1&pageSize=100",
                token,
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"data":[],"total":0}));
    }
    assert_eq!(
        f.call("GET", "/api/device-group/accessible", "", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.call(
            "GET",
            "/api/device-group/accessible?pageSize=101",
            &f.admin,
            Value::Null
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn accessible_users_use_login_names_and_hide_inactive_or_other_users() {
    let f = Fixture::new().await;
    sqlx::raw_sql(
        "UPDATE users SET name = 'Member Display' WHERE id = 2;
        UPDATE users SET status = 0 WHERE id = 3;",
    )
    .execute(&f.db)
    .await
    .unwrap();
    let path = "/api/users?accessible=&status=1&current=1&pageSize=100";
    let (status, members) = f.call("GET", path, &f.member, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(members["total"], 1);
    assert_eq!(
        members["data"][0],
        json!({"name":"member", "display_name":"Member Display", "status":1})
    );
    let (_, admins) = f.call("GET", path, &f.admin, Value::Null).await;
    assert_eq!(admins["total"], 2);
    assert_eq!(admins["data"].as_array().unwrap().len(), 2);
    let (_, page) = f
        .call(
            "GET",
            "/api/users?accessible=&status=1&current=2&pageSize=1",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(page["total"], 2);
    assert_eq!(page["data"], members["data"]);
    let (_, empty) = f
        .call(
            "GET",
            "/api/users?accessible=&status=0",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(empty, json!({"data":[],"total":0}));
    assert_eq!(
        f.call("GET", path, "", Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.call(
            "GET",
            "/api/users?accessible=&pageSize=101",
            &f.admin,
            Value::Null
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        f.call(
            "GET",
            "/api/users?accessible=&status=2",
            &f.admin,
            Value::Null
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        f.call("GET", "/api/users", &f.member, Value::Null).await.0,
        StatusCode::FORBIDDEN
    );
    let (_, web) = f.call("GET", "/api/users", &f.admin, Value::Null).await;
    assert_eq!(web["total"], 3);
    assert_eq!(web["data"][1]["username"], "member");
    assert_eq!(web["data"][1]["name"], "Member Display");
    assert!(web["data"][1].get("password_hash").is_none());
}

#[tokio::test]
async fn running_server_version_is_public_and_not_cacheable() {
    let f = Fixture::new().await;
    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body,
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "commit": option_env!("RUSTBOOK_BUILD_COMMIT").unwrap_or("unknown"),
        })
    );
}

async fn device_group(f: &Fixture, guid: &str, name: &str) -> i64 {
    let (status, body) = f
        .call(
            "POST",
            &format!("/api/ab/peer-groups/{guid}"),
            &f.admin,
            json!({"name":name,"note":"Site devices"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_i64().unwrap()
}

#[tokio::test]
async fn device_groups_connect_peers_tags_filters_and_safe_deletion() {
    let f = Fixture::new().await;
    let group = device_group(&f, "shared", "Branch South").await;
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peer/add/shared",
            &f.admin,
            json!({"id":"200","alias":"Office","group_id":group,"tags":["work"]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, overview) = f
        .call("GET", "/api/ab/peer-groups/shared", &f.admin, Value::Null)
        .await;
    assert_eq!(overview["total"], 2);
    assert_eq!(overview["ungrouped_count"], 1);
    assert_eq!(overview["data"][0]["peer_count"], 1);
    let (_, page) = f
        .call(
            "GET",
            &format!("/api/ab/peers?ab=shared&group={group}&tag=work&q=office"),
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(page["total"], 1);
    assert_eq!(page["data"][0]["id"], "200");
    assert_eq!(page["data"][0]["group_id"], group);
    let (_, filtered) = f
        .call(
            "GET",
            "/api/ab/peer-groups/shared?q=office&tag=work",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["ungrouped_count"], 0);
    assert_eq!(
        f.call(
            "PUT",
            &format!("/api/ab/peer-groups/shared/{group}"),
            &f.admin,
            json!({"name":"Branch renamed","note":"Updated"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call(
            "DELETE",
            &format!("/api/ab/peer-groups/shared/{group}"),
            &f.admin,
            Value::Null
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, page) = f
        .call(
            "GET",
            "/api/ab/peers?ab=shared&group=ungrouped",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(page["total"], 2);
    let peer = page["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["id"] == "200")
        .unwrap();
    assert_eq!(peer["tags"], json!(["work"]));
    assert!(peer.get("group_id").is_none());
}

#[tokio::test]
async fn device_groups_obey_book_permissions_and_scope() {
    let f = Fixture::new().await;
    let group = device_group(&f, "shared", "Readers can see").await;
    let foreign = device_group(&f, "personal", "Private").await;
    assert_eq!(
        f.call("GET", "/api/ab/peer-groups/shared", &f.member, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call(
            "GET",
            "/api/ab/peer-groups/shared",
            &f.outsider,
            Value::Null
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    for (method, path, body) in [
        (
            "POST",
            "/api/ab/peer-groups/shared".to_string(),
            json!({"name":"Denied"}),
        ),
        (
            "PUT",
            format!("/api/ab/peer-groups/shared/{group}"),
            json!({"name":"Denied"}),
        ),
        (
            "DELETE",
            format!("/api/ab/peer-groups/shared/{group}"),
            Value::Null,
        ),
        (
            "PUT",
            "/api/ab/peer/update/shared".to_string(),
            json!({"id":"100","group_id":group}),
        ),
    ] {
        assert_eq!(
            f.call(method, &path, &f.member, body).await.0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/shared",
            &f.admin,
            json!({"id":"100","group_id":foreign,"alias":"Must roll back"})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let alias: String = sqlx::query_scalar("SELECT alias FROM peers WHERE rustdesk_id = '100'")
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(alias, "Original");
    assert!(
        sqlx::query("UPDATE peers SET group_id = ? WHERE ab_guid = 'shared'")
            .bind(foreign)
            .execute(&f.db)
            .await
            .is_err()
    );
    assert_eq!(
        f.call(
            "DELETE",
            &format!("/api/ab/peer-groups/shared/{foreign}"),
            &f.admin,
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.call(
            "GET",
            "/api/ab/peers?ab=shared&group=invalid",
            &f.admin,
            Value::Null
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn native_and_legacy_updates_preserve_groups_and_null_explicitly_ungroups() {
    let f = Fixture::new().await;
    let group = device_group(&f, "personal", "Keep this folder").await;
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peer/add/personal",
            &f.admin,
            json!({"id":"901","group_id":group})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peer/add/personal",
            &f.admin,
            json!({"id":"901","alias":"Native upsert","note":"Keep note across legacy sync"})
        )
        .await
        .0,
        StatusCode::OK
    );
    let data = json!({"tags":[],"peers":[{"id":"901","alias":"Legacy retained"},{"id":"902"}],"tag_colors":"{}"});
    assert_eq!(
        f.call(
            "POST",
            "/api/ab",
            &f.admin,
            json!({"data":data.to_string()})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, peers) = f
        .call(
            "GET",
            &format!("/api/ab/peers?ab=personal&group={group}"),
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(peers["total"], 1);
    assert_eq!(peers["data"][0]["id"], "901");
    assert_eq!(peers["data"][0]["note"], "Keep note across legacy sync");
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/personal",
            &f.admin,
            json!({"id":"901","alias":"Edited"})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, peers) = f
        .call(
            "GET",
            &format!("/api/ab/peers?ab=personal&group={group}"),
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(peers["total"], 1);
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/personal",
            &f.admin,
            json!({"id":"901","group_id":null,"tags":[]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, peers) = f
        .call(
            "GET",
            "/api/ab/peers?ab=personal&group=ungrouped",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(peers["total"], 2);
}

#[tokio::test]
async fn web_duplicate_creation_does_not_overwrite_and_invalid_tags_roll_back_group_move() {
    let f = Fixture::new().await;
    let group = device_group(&f, "shared", "Target").await;
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peer/add/shared",
            &f.admin,
            json!({"id":"100","alias":"Overwrite","tags":[],"group_id":group,"fail_if_exists":true})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/shared",
            &f.admin,
            json!({"id":"100","alias":"Overwrite","group_id":group,"tags":["missing"]})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (_, peers) = f
        .call(
            "GET",
            "/api/ab/peers?ab=shared&group=ungrouped",
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(peers["data"][0]["alias"], "Original");
    assert_eq!(peers["data"][0]["tags"], json!(["work"]));
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peer-groups/shared",
            &f.admin,
            json!({"name":" Target "})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn saved_peer_ids_do_not_grant_inventory_status_to_non_admins() {
    let f = Fixture::new().await;
    sqlx::query("INSERT INTO devices(rustdesk_id, hostname, last_online) VALUES ('100', 'Not exposed', CURRENT_TIMESTAMP)")
        .execute(&f.db).await.unwrap();
    let (_, admin) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.admin, Value::Null)
        .await;
    assert_eq!(admin["data"][0]["online"], true);
    let (_, member) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.member, Value::Null)
        .await;
    assert!(member["data"][0].get("online").is_none());
}

#[tokio::test]
async fn device_group_pagination_is_independent_and_write_shares_can_organize() {
    let f = Fixture::new().await;
    let first = device_group(&f, "shared", "First").await;
    let second = device_group(&f, "shared", "Second").await;
    for number in 0..70 {
        sqlx::query("INSERT INTO peers(ab_guid,rustdesk_id,group_id) VALUES ('shared',?,?)")
            .bind(format!("p{number:03}"))
            .bind(first)
            .execute(&f.db)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO peers(ab_guid,rustdesk_id,group_id) VALUES ('shared','other',?)")
        .bind(second)
        .execute(&f.db)
        .await
        .unwrap();
    let (_, page) = f
        .call(
            "GET",
            &format!("/api/ab/peers?ab=shared&group={first}&current=3&pageSize=24"),
            &f.admin,
            Value::Null,
        )
        .await;
    assert_eq!(page["total"], 70);
    assert_eq!(page["data"].as_array().unwrap().len(), 22);
    assert!(page["data"]
        .as_array()
        .unwrap()
        .iter()
        .all(|peer| peer["group_id"] == first));
    let (_, overview) = f
        .call("GET", "/api/ab/peer-groups/shared", &f.member, Value::Null)
        .await;
    assert_eq!(overview["total"], 72);
    assert_eq!(overview["ungrouped_count"], 1);
    assert_eq!(overview["data"][0]["peer_count"], 70);
    sqlx::query("UPDATE ab_shares SET rule = 2 WHERE ab_guid = 'shared' AND user_id = 2")
        .execute(&f.db)
        .await
        .unwrap();
    assert_eq!(
        f.call(
            "POST",
            "/api/ab/peer-groups/shared",
            &f.member,
            json!({"name":"Created by editor"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call(
            "PUT",
            "/api/ab/peer/update/shared",
            &f.member,
            json!({"id":"100","group_id":second})
        )
        .await
        .0,
        StatusCode::OK
    );
}

fn with_presence_server(f: &mut Fixture, endpoint: String) {
    let mut config: Config = toml::from_str("").unwrap();
    config.jwt_secret = "test-secret-longer-than-thirty-two-characters".into();
    config.rendezvous_server = endpoint;
    f.app = Router::new()
        .merge(crate::routes::api_router())
        .with_state(AppState {
            db: f.db.clone(),
            config,
        });
}

#[tokio::test]
async fn stale_invalid_or_future_reports_do_not_prove_offline() {
    let f = Fixture::new().await;
    for timestamp in ["2000-01-01 00:00:00", "not-a-date", "2999-01-01 00:00:00"] {
        sqlx::query("INSERT INTO devices(rustdesk_id,last_online) VALUES ('100',?) ON CONFLICT(rustdesk_id) DO UPDATE SET last_online=excluded.last_online")
            .bind(timestamp).execute(&f.db).await.unwrap();
        let (status, body) = f
            .call("GET", "/api/ab/peers?ab=shared", &f.admin, Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["data"][0].get("online").is_none());
        assert_eq!(body["data"][0]["presence_source"], "stale");
    }
}

#[tokio::test]
async fn live_hbbs_presence_overrides_reports_and_never_leaks_to_non_admins() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut f = Fixture::new().await;
    sqlx::raw_sql(
        "INSERT INTO peers(ab_guid,rustdesk_id) VALUES ('shared','200');
        INSERT INTO devices(rustdesk_id,last_online) VALUES ('100',CURRENT_TIMESTAMP)",
    )
    .execute(&f.db)
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    with_presence_server(&mut f, listener.local_addr().unwrap().to_string());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        // Native OnlineResponse bitmap: first peer offline, second peer online.
        socket
            .write_all(&[0x18, 0xc2, 0x01, 0x03, 0x0a, 0x01, 0x40])
            .await
            .unwrap();
    });
    let (_, body) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.admin, Value::Null)
        .await;
    assert_eq!(body["data"][0]["online"], false);
    assert_eq!(body["data"][1]["online"], true);
    assert_eq!(body["data"][0]["presence_source"], "hbbs");
    server.await.unwrap();
    let (_, body) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.member, Value::Null)
        .await;
    assert!(body["data"][0].get("online").is_none());
    assert!(body["data"][0].get("last_seen").is_none());
    assert_eq!(body["data"][0]["presence_source"], "unavailable");
}

#[tokio::test]
async fn hbbs_failure_keeps_the_book_available_without_false_offline() {
    let mut f = Fixture::new().await;
    sqlx::query(
        "INSERT INTO devices(rustdesk_id,last_online) VALUES ('100','2000-01-01 00:00:00')",
    )
    .execute(&f.db)
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    with_presence_server(&mut f, listener.local_addr().unwrap().to_string());
    drop(listener);
    let (status, body) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.admin, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"][0]["alias"], "Original");
    assert!(body["data"][0].get("online").is_none());
    assert_eq!(body["data"][0]["presence_source"], "probe_failed");
}

#[tokio::test]
async fn native_login_discovery_and_post_profile_support_password_auth() {
    let f = Fixture::new().await;
    let (status, options) = f.call("GET", "/api/login-options", "", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(options, json!([]));
    sqlx::query("UPDATE users SET name = 'Display Name' WHERE id = 2")
        .execute(&f.db)
        .await
        .unwrap();
    let (status, login) = f.call("POST", "/api/login", "", json!({"username":"member", "password":"a-secure-test-password", "id":"native", "uuid":"test", "type":"account"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(login["type"], "access_token");
    assert_eq!(login["user"]["name"], "member");
    assert_eq!(login["user"]["display_name"], "Display Name");
    let token = login["access_token"].as_str().unwrap();
    let (status, post_profile) = f
        .call(
            "POST",
            "/api/currentUser",
            token,
            json!({"id":"native", "uuid":"test"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(post_profile, login["user"]);
    assert_eq!(
        f.call("GET", "/api/currentUser", token, Value::Null)
            .await
            .1,
        post_profile
    );
    assert_eq!(
        f.call("POST", "/api/currentUser", "", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
    f.call("POST", "/api/logout", token, json!({})).await;
    assert_eq!(
        f.call("POST", "/api/currentUser", token, json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn presence_settings_are_admin_only_tested_persistent_and_used_by_peers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = Fixture::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 256];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(&[0x18, 0xc2, 0x01, 0x03, 0x0a, 0x01, 0x80])
                .await
                .unwrap();
        }
    });
    for method in ["GET", "PUT", "DELETE"] {
        assert_eq!(
            f.call(
                method,
                "/api/admin/presence",
                &f.member,
                json!({"server": endpoint})
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
    let (_, initial) = f
        .call("GET", "/api/admin/presence", &f.admin, Value::Null)
        .await;
    assert_eq!(initial["status"], "not_configured");
    let (status, saved) = f
        .call(
            "PUT",
            "/api/admin/presence",
            &f.admin,
            json!({"server": endpoint}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["status"], "connected");
    assert_eq!(saved["source"], "saved");
    let (_, read) = f
        .call("GET", "/api/admin/presence", &f.admin, Value::Null)
        .await;
    assert_eq!(read, saved);
    let stored: String =
        sqlx::query_scalar("SELECT value FROM server_settings WHERE key = 'rendezvous_server'")
            .fetch_one(&f.db)
            .await
            .unwrap();
    assert_eq!(stored, endpoint);
    let (_, peers) = f
        .call("GET", "/api/ab/peers?ab=shared", &f.admin, Value::Null)
        .await;
    assert_eq!(peers["data"][0]["online"], true);
    assert_eq!(peers["data"][0]["presence_source"], "hbbs");
    for invalid in ["https://hbbs:21115", "hbbs", "hbbs:0"] {
        assert_eq!(
            f.call(
                "PUT",
                "/api/admin/presence",
                &f.admin,
                json!({"server": invalid})
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    let unavailable = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let missing = unavailable.local_addr().unwrap().to_string();
    drop(unavailable);
    assert_eq!(
        f.call(
            "PUT",
            "/api/admin/presence",
            &f.admin,
            json!({"server": missing})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        f.call("GET", "/api/admin/presence", &f.admin, Value::Null)
            .await
            .1["server"],
        endpoint
    );
    assert_eq!(
        f.call(
            "PUT",
            "/api/admin/presence",
            &f.admin,
            json!({"server": ""})
        )
        .await
        .1["status"],
        "not_configured"
    );
    let (_, reset) = f
        .call("DELETE", "/api/admin/presence", &f.admin, Value::Null)
        .await;
    assert_eq!(reset["source"], "deployment");
    assert_eq!(reset["server"], "");
    server.abort();
}

#[tokio::test]
async fn native_connection_settings_require_admin_and_preserve_public_key() {
    let f = Fixture::new().await;
    let path = "/api/admin/connection-settings";
    let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    assert_eq!(
        f.call("GET", "/api/connection-settings", "", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.call(
            "PUT",
            path,
            &f.member,
            json!({"server":"hbbs:21116","public_key":key})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.call("GET", "/api/connection-settings", &f.admin, Value::Null)
            .await
            .1["server"],
        ""
    );
    let (status, saved) = f
        .call(
            "PUT",
            path,
            &f.admin,
            json!({"server":"hbbs:21116","public_key":key}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["public_key"], key);
    let (_, read) = f
        .call("GET", "/api/connection-settings", &f.member, Value::Null)
        .await;
    assert_eq!(read["server"], "hbbs:21116");
    assert_eq!(read["public_key"], key);
    assert_eq!(read["can_edit"], false);
    for body in [
        json!({"server":"https://hbbs:21116","public_key":key}),
        json!({"server":"hbbs:21116","public_key":"invalid"}),
        json!({"server":"","public_key":key}),
        json!({"server":"hbbs:0","public_key":key}),
    ] {
        assert_eq!(
            f.call("PUT", path, &f.admin, body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        f.call("GET", "/api/connection-settings", &f.admin, Value::Null)
            .await
            .1["server"],
        "hbbs:21116"
    );
    assert_eq!(
        f.call("PUT", path, &f.admin, json!({"server":"","public_key":""}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call("GET", "/api/connection-settings", &f.admin, Value::Null)
            .await
            .1["public_key"],
        ""
    );
}

#[tokio::test]
async fn unified_server_settings_validate_atomically_and_export_only_client_fields() {
    let f = Fixture::new().await;
    for (method, path) in [
        ("GET", "/api/admin/server-settings"),
        ("PUT", "/api/admin/server-settings"),
        ("POST", "/api/admin/server-settings/check"),
        ("POST", "/api/admin/server-settings/apply-relay"),
    ] {
        assert_eq!(
            f.call(method, path, &f.member, json!({"revision":""}))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        f.call("GET", "/api/client-configuration", "", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, initial) = f
        .call("GET", "/api/admin/server-settings", &f.admin, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut settings = initial["settings"].clone();
    settings["id_server"] = json!("id.example.com:21116");
    settings["relay_server"] = json!("relay.example.com:21117");
    settings["api_url"] = json!("https://api.example.com");
    settings["public_key"] = json!("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    let (status, saved) = f
        .call(
            "PUT",
            "/api/admin/server-settings",
            &f.admin,
            settings.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!saved["settings"]["revision"].as_str().unwrap().is_empty());
    assert_eq!(
        f.call("PUT", "/api/admin/server-settings", &f.admin, settings)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (_, exported) = f
        .call("GET", "/api/client-configuration", &f.member, Value::Null)
        .await;
    assert_eq!(exported["relay_server"], "relay.example.com:21117");
    assert_eq!(exported["api_url"], "https://api.example.com");
    assert_eq!(exported.as_object().unwrap().len(), 5);
    assert!(exported.get("presence_server").is_none());
    assert!(exported.get("runtime").is_none());
    let (_, legacy) = f
        .call("GET", "/api/connection-settings", &f.member, Value::Null)
        .await;
    assert_eq!(legacy["server"], "id.example.com:21116");
    for (field, value) in [
        ("relay_server", "user@host:21117"),
        ("relay_server", "host:0"),
        ("api_url", "https://host/path"),
        ("api_url", "https://user:pass@host"),
        ("public_key", "private-or-invalid"),
    ] {
        let mut invalid = saved["settings"].clone();
        invalid[field] = json!(value);
        assert_eq!(
            f.call("PUT", "/api/admin/server-settings", &f.admin, invalid)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        f.call("GET", "/api/admin/server-settings", &f.admin, Value::Null)
            .await
            .1["settings"],
        saved["settings"]
    );
    assert_eq!(
        f.call(
            "POST",
            "/api/admin/server-settings/apply-relay",
            &f.admin,
            json!({"revision":saved["settings"]["revision"]})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    f.call("PUT","/api/admin/connection-settings",&f.admin,json!({"server":"id.example.com:21116","public_key":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="})).await;
    assert_eq!(
        f.call(
            "POST",
            "/api/admin/server-settings/apply-relay",
            &f.admin,
            json!({"revision":saved["settings"]["revision"]})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn private_relay_requires_acknowledgement_and_diagnostics_are_not_authentication_claims() {
    let f = Fixture::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let mut settings = f
        .call("GET", "/api/admin/server-settings", &f.admin, Value::Null)
        .await
        .1["settings"]
        .clone();
    settings["relay_server"] = json!(endpoint);
    let (_, saved) = f
        .call("PUT", "/api/admin/server-settings", &f.admin, settings)
        .await;
    assert!(!saved["warnings"].as_array().unwrap().is_empty());
    let (status, error) = f
        .call(
            "POST",
            "/api/admin/server-settings/apply-relay",
            &f.admin,
            json!({"revision":saved["settings"]["revision"]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["error"].as_str().unwrap().contains("Private relay"));
    let (status, checked) = f
        .call(
            "POST",
            "/api/admin/server-settings/check",
            &f.admin,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(checked["relay_server"], "tcp_reachable");
    assert_eq!(checked["presence_server"], "not_configured");
    assert!(checked["notice"]
        .as_str()
        .unwrap()
        .contains("does not validate relay authentication"));
}

#[cfg(unix)]
#[tokio::test]
async fn server_panel_applies_only_saved_relay_through_restricted_agent_protocol() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut f = Fixture::new().await;
    let directory = std::env::temp_dir().join(format!("rbipc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join(".rustbook-server-agent.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let received = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            BufReader::new(read).read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            received.lock().unwrap().push(request.clone());
            let response = if request["action"] == "status" {
                json!({"connected":true,"relay":"old.example.com:21117","can_apply":true,"public_key":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="})
            } else {
                json!({"ok":true,"changed":true,"relay":request["relay"],"keys_preserved":true})
            };
            write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let mut config: Config = toml::from_str("").unwrap();
    config.jwt_secret = "test-secret-longer-than-thirty-two-characters".into();
    config.db_path = directory.join("db.sqlite3").to_string_lossy().into();
    f.app = crate::routes::api_router().with_state(AppState {
        db: f.db.clone(),
        config,
    });
    let (_, initial) = f
        .call("GET", "/api/admin/server-settings", &f.admin, Value::Null)
        .await;
    assert_eq!(initial["agent"]["connected"], true);
    let mut settings = initial["settings"].clone();
    settings["relay_server"] = json!("relay.example.com:21117");
    let (_, saved) = f
        .call("PUT", "/api/admin/server-settings", &f.admin, settings)
        .await;
    let mut wrong_key = saved["settings"].clone();
    wrong_key["id_server"] = json!("id.example.com:21116");
    wrong_key["public_key"] = json!("//////////////////////////////////////////8=");
    assert_eq!(
        f.call("PUT", "/api/admin/server-settings", &f.admin, wrong_key)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (status,result)=f.call("POST","/api/admin/server-settings/apply-relay",&f.admin,json!({"revision":saved["settings"]["revision"],"relay":"ignored.example.com:21117","command":"must-not-forward"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["keys_preserved"], true);
    let applied: Vec<_> = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["action"] == "apply_relay")
        .cloned()
        .collect();
    assert_eq!(
        applied,
        vec![json!({"action":"apply_relay","relay":"relay.example.com:21117"})]
    );
    server.abort();
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(directory).unwrap();
}

#[tokio::test]
async fn user_memberships_require_admin_and_replace_atomically() {
    let f = Fixture::new().await;
    sqlx::query("INSERT INTO groups(id,name) VALUES (1,'Support'),(2,'Operations')")
        .execute(&f.db)
        .await
        .unwrap();
    for method in ["GET", "PUT"] {
        let body = if method == "PUT" {
            json!({"group_ids":[1]})
        } else {
            Value::Null
        };
        assert_eq!(
            f.call(method, "/api/users/2/groups", "", body.clone())
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            f.call(method, "/api/users/2/groups", &f.member, body.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            f.call(method, "/api/users/999/groups", &f.admin, body)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        f.call(
            "PUT",
            "/api/users/2/groups",
            &f.admin,
            json!({"group_ids":[1,1]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, initial) = f
        .call("GET", "/api/users/2/groups", &f.admin, Value::Null)
        .await;
    assert_eq!(initial["data"], json!([{"id":1,"name":"Support"}]));
    assert_eq!(
        f.call(
            "PUT",
            "/api/users/2/groups",
            &f.admin,
            json!({"group_ids":[2,999]})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (_, preserved) = f
        .call("GET", "/api/users/2/groups", &f.admin, Value::Null)
        .await;
    assert_eq!(initial, preserved);
    assert_eq!(
        f.call(
            "PUT",
            "/api/users/2/groups",
            &f.admin,
            json!({"group_ids":[2]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, replaced) = f
        .call("GET", "/api/users/2/groups", &f.admin, Value::Null)
        .await;
    assert_eq!(replaced["data"], json!([{"id":2,"name":"Operations"}]));
    assert_eq!(
        f.call(
            "PUT",
            "/api/users/2/groups",
            &f.admin,
            json!({"group_ids":[]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, empty) = f
        .call("GET", "/api/users/2/groups", &f.admin, Value::Null)
        .await;
    assert_eq!(empty["data"], json!([]));
}
