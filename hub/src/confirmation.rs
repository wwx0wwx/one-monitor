//! UTF-8 confirmation for operations whose request body is binary or empty.
use crate::{api::Admin, auth, App, Shared};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Tickets(Mutex<HashMap<String, Ticket>>);
struct Ticket {
    session: String,
    scope: String,
    deadline: Instant,
}

#[derive(Deserialize)]
pub struct Request {
    scope: String,
    current_password: String,
}

pub async fn issue(
    _: Admin,
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(req): Json<Request>,
) -> Response {
    if !matches!(req.scope.as_str(), "backup" | "theme" | "disable-totp") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(session) = auth::current_session(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Some(resp) = auth::confirm_password(&app, &headers, Some(&req.current_password)).await {
        return resp;
    }
    let mut tickets = app.confirmations.0.lock().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|_, t| t.deadline > Instant::now());
    if tickets.len() >= 128 {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let ticket = auth::random_token();
    tickets.insert(
        auth::sha256(&ticket),
        Ticket { session, scope: req.scope, deadline: Instant::now() + Duration::from_secs(300) },
    );
    Json(serde_json::json!({"ticket":ticket})).into_response()
}

/// The admin extractor has already checked the active session. A multi-part
/// theme POST checks the first chunk and consumes the ticket at installation.
pub async fn require(app: &App, headers: &HeaderMap, scope: &str, consume: bool) -> Option<Response> {
    let Some(value) = headers.get("x-confirmation") else {
        // Older command-line clients still send an ASCII password.
        return auth::confirm_password(app, headers, None).await;
    };
    let hash = auth::sha256(value.to_str().unwrap_or_default());
    let session = auth::current_session(headers);
    let mut tickets = app.confirmations.0.lock().unwrap_or_else(|e| e.into_inner());
    if !tickets.get(&hash).is_some_and(|t| {
        t.deadline > Instant::now() && t.scope == scope && Some(&t.session) == session.as_ref()
    }) {
        return Some((StatusCode::FORBIDDEN, "确认已失效，请重新输入当前密码").into_response());
    }
    if consume {
        tickets.remove(&hash);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn unicode_credential_yields_one_session_and_action_bound_approval() {
        let app = std::sync::Arc::new(App::for_test(crate::db::Db::open(":memory:").unwrap()));
        let password = format!(" 中文 {} ", auth::random_token());
        app.db.set("admin_password_hash", &auth::hash_password(&password).unwrap()).unwrap();
        let mut h = HeaderMap::new();
        h.insert("cookie", format!("{}=test", auth::COOKIE).parse().unwrap());
        let resp = issue(
            Admin,
            State(app.clone()),
            h.clone(),
            Json(Request { scope: "theme".into(), current_password: password }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        h.insert("x-confirmation", v["ticket"].as_str().unwrap().parse().unwrap());
        assert!(require(&app, &h, "backup", true).await.is_some());
        let mut other = h.clone();
        other.remove("cookie");
        assert!(require(&app, &other, "theme", true).await.is_some());
        assert!(require(&app, &h, "theme", false).await.is_none());
        assert!(require(&app, &h, "theme", true).await.is_none());
        assert!(require(&app, &h, "theme", true).await.is_some());
    }
}
