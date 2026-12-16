//! The editing gate. Two modes:
//!
//! * `TRUST_PROXY_AUTH=true` — a reverse proxy (Authelia via Caddy, say) has
//!   already authenticated the request and set `Remote-User`; its presence
//!   is the whole check. The proxy MUST strip client-supplied `Remote-User`
//!   on any path it lets through unauthenticated (the public players).
//!   `SLIDES_ADMINS` (comma-separated names) splits those users in two: the
//!   admins edit everything; anyone else is a *member* who sees and edits
//!   only the decks whose `.members` file names them (`members.rs`) — the
//!   ones they created, or were shared — and may create decks. Unset, every
//!   proxy user is an admin.
//! * otherwise one shared password (`SLIDES_PASSWORD`): the login form sets a
//!   session cookie, tools send it as a bearer token. Sessions live in memory
//!   and end with the process. Without a password the server is read-only —
//!   players are public anyway; editing routes refuse.
//!
//! TLS is the reverse proxy's job.

use crate::Shared;
use axum::Form;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use std::time::Duration;
use subtle::ConstantTimeEq;

/// An authenticated caller. Behind the proxy the name is `Remote-User` and
/// `admin` follows `SLIDES_ADMINS`; with the shared password everyone is one
/// anonymous admin.
#[derive(Clone, Debug)]
pub struct Who {
    pub user: String,
    pub admin: bool,
}

pub fn who(app: &Shared, headers: &HeaderMap) -> Option<Who> {
    if app.trust_proxy {
        let user = headers
            .get("remote-user")
            .and_then(|v| v.to_str().ok())
            .filter(|u| !u.is_empty())?
            .to_string();
        let admin = app.admins.is_empty() || app.admins.iter().any(|a| *a == user);
        return Some(Who { user, admin });
    }
    by_password(app, headers).then(|| Who { user: "editor".into(), admin: true })
}

/// May this caller edit `deck`? Admins may edit every deck; a member only
/// the decks that list them.
pub fn may(app: &Shared, w: &Who, deck: &str) -> bool {
    w.admin || crate::members::list(&app.root, deck).iter().any(|m| *m == w.user)
}

/// The deck an editing path is about: `/edit/{d}`, `/voice/{d}`, `/api/decks/{d}…`,
/// `/deck/{d}/{live,ws,thumb}` — or the last without its nest prefix, as the
/// nested router sees it.
pub fn deck_in_path(path: &str) -> Option<&str> {
    let p = path.trim_start_matches('/');
    if let Some(rest) = p
        .strip_prefix("edit/")
        .or_else(|| p.strip_prefix("voice/"))
        .or_else(|| p.strip_prefix("api/decks/"))
        .or_else(|| p.strip_prefix("deck/"))
    {
        let name = rest.split('/').next()?;
        return (!name.is_empty()).then_some(name);
    }
    let mut segs = p.split('/');
    match (segs.next(), segs.next(), segs.next()) {
        (Some(name), Some("live" | "ws" | "thumb"), None) if !name.is_empty() => Some(name),
        _ => None,
    }
}

fn by_password(app: &Shared, headers: &HeaderMap) -> bool {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let Some(password) = &app.password else {
        return false;
    };
    if let Some(token) = header(header::AUTHORIZATION).and_then(|v| v.strip_prefix("Bearer ")) {
        return eq(token, password);
    }
    header(header::COOKIE)
        .and_then(|c| {
            c.split(';')
                .map(str::trim)
                .find_map(|c| c.strip_prefix("session="))
        })
        .is_some_and(|id| app.sessions.lock().unwrap().contains(id))
}

fn eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Middleware for editing routes: browsers are sent to the login page, tools
/// get 401. A member asking about a deck that is not theirs gets 403; a deck
/// that does not exist yet passes (creating it makes it theirs). Themes and
/// schemas are shared by every deck, so only admins write them.
pub async fn gate(State(app): State<Shared>, req: Request, next: Next) -> Response {
    if let Some(w) = who(&app, req.headers()) {
        if !w.admin {
            let path = req
                .extensions()
                .get::<axum::extract::OriginalUri>()
                .map(|u| u.0.path().to_string())
                .unwrap_or_else(|| req.uri().path().to_string());
            if let Some(d) = deck_in_path(&path) {
                if app.doc(d).is_some() && !may(&app, &w, d) {
                    return (StatusCode::FORBIDDEN, "not your deck").into_response();
                }
            } else if path.trim_start_matches('/').starts_with("api/themes")
                && req.method() != axum::http::Method::GET
            {
                return (StatusCode::FORBIDDEN, "themes and schemas are edited by admins")
                    .into_response();
            }
        }
        return next.run(req).await;
    }
    if app.trust_proxy {
        // The proxy should have authenticated this route; nothing to log in to here.
        return (
            StatusCode::UNAUTHORIZED,
            "authentication is handled by the proxy",
        )
            .into_response();
    }
    if app.password.is_none() {
        return (
            StatusCode::FORBIDDEN,
            "read-only: SLIDES_PASSWORD is not set",
        )
            .into_response();
    }
    let wants_html = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));
    if wants_html {
        Redirect::to(&format!("/login?next={}", req.uri().path())).into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

#[derive(Deserialize)]
pub struct Login {
    password: String,
    #[serde(default)]
    next: String,
}

#[derive(Deserialize)]
pub struct NextParam {
    #[serde(default)]
    next: String,
}

fn page(next: &str, error: &str) -> Html<String> {
    Html(format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>slides · login</title>
<link rel="icon" href="/static/favicon.svg" type="image/svg+xml">
<link rel="stylesheet" href="/static/editor.css"></head>
<body class="page"><form method="post" action="/login" class="login">
<label>password <input type="password" name="password" autofocus></label>
<input type="hidden" name="next" value="{}"><button>log in</button><p class="error">{}</p></form></body></html>"#,
        crate::deck::escape(next),
        error
    ))
}

pub async fn login_form(Query(q): Query<NextParam>) -> Html<String> {
    page(&q.next, "")
}

pub async fn login(State(app): State<Shared>, Form(form): Form<Login>) -> Response {
    if app
        .password
        .as_deref()
        .is_some_and(|p| eq(&form.password, p))
    {
        let id: String = rand::random::<[u8; 32]>()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        app.sessions.lock().unwrap().insert(id.clone());
        let next = if form.next.starts_with('/') && !form.next.starts_with("//") {
            form.next.as_str()
        } else {
            "/"
        };
        return (
            [(
                header::SET_COOKIE,
                format!("session={id}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000"),
            )],
            Redirect::to(next),
        )
            .into_response();
    }
    tokio::time::sleep(Duration::from_secs(1)).await; // blunt but effective against guessing
    (StatusCode::UNAUTHORIZED, page(&form.next, "wrong password")).into_response()
}

pub async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(id) = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| {
            c.split(';')
                .map(str::trim)
                .find_map(|c| c.strip_prefix("session="))
        })
    {
        app.sessions.lock().unwrap().remove(id);
    }
    (
        [(header::SET_COOKIE, "session=; Path=/; Max-Age=0")],
        Redirect::to("/"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::deck_in_path;

    #[test]
    fn paths_name_their_deck() {
        assert_eq!(deck_in_path("/edit/talk"), Some("talk"));
        assert_eq!(deck_in_path("/api/decks/talk"), Some("talk"));
        assert_eq!(deck_in_path("/api/decks/talk/agent"), Some("talk"));
        assert_eq!(deck_in_path("/deck/talk/live"), Some("talk"));
        assert_eq!(deck_in_path("/talk/ws"), Some("talk"));
        assert_eq!(deck_in_path("/talk/thumb"), Some("talk"));
        assert_eq!(deck_in_path("/api/decks"), None);
        assert_eq!(deck_in_path("/api/themes/x/schemas/y"), None);
        assert_eq!(deck_in_path("/new"), None);
        assert_eq!(deck_in_path("/"), None);
    }
}
