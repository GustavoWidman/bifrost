//! The door of the bridges that have a password. The proxy asks here about every request to one,
//! and shows what this answers to whoever may not cross.
//!
//! The browser keeps the password in a cookie that belongs to the bridge's host alone. Scripts
//! may send it as basic auth instead.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, REFERER, SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde::Deserialize;

use crate::keeper::Keeper;
use crate::name::Name;

/// Where the door is on every bridge with a password. `PATH/<password>` lets its reader in and
/// leads on to `/`, and `PATH/<password>/a/page` to `/a/page`.
pub const PATH: &str = "/.bifrost";
/// Where the proxy asks about a request.
pub const CHECK: &str = "/check";
/// The field in which the proxy says which bridge it asks about.
pub const NAME: &str = "X-Bifrost-Name";

/// The prefix has browsers refuse it from any other host, such as the bridge next door.
const PASS: &str = "__Host-bifrost";
/// In seconds. A bridge that is opened again and again keeps its password.
const PASS_AGE: u32 = 30 * 24 * 3600;

const PAGE: &str = include_str!("pages/login.html");
const ASKED: &str = "this bridge has a password.";
const WRONG: &str = "that's not it. try again.";
const TEXT: &str = "this bridge has a password: curl -u bifrost:PASSWORD\n";

pub fn router(keeper: Arc<Keeper>) -> Router {
    Router::new()
        .route(CHECK, get(check))
        .route(PATH, post(enter))
        .fallback(get(follow))
        .layer(DefaultBodyLimit::max(1 << 10))
        .with_state(keeper)
}

/// Whether a request may cross. An `Authorization` that is not for the door goes on to the service.
async fn check(State(keeper): State<Arc<Keeper>>, headers: HeaderMap) -> Response {
    let opens = |password: &str| opens(&keeper, &headers, password);
    let authorization = headers.get(AUTHORIZATION);
    if authorization
        .and_then(basic)
        .is_some_and(|word| opens(&word))
    {
        return StatusCode::OK.into_response();
    }
    if !passes(&headers).any(opens) {
        return ask(&headers, StatusCode::UNAUTHORIZED, ASKED);
    }
    match authorization {
        Some(value) => [(AUTHORIZATION, value.clone())].into_response(),
        None => StatusCode::OK.into_response(),
    }
}

#[derive(Deserialize)]
struct Entry {
    password: String,
}

/// Takes the password that was typed in, and leads back to the page that asked for it.
async fn enter(
    State(keeper): State<Arc<Keeper>>,
    headers: HeaderMap,
    Form(entry): Form<Entry>,
) -> Response {
    let password = entry.password.trim();
    if !opens(&keeper, &headers, password) {
        return ask(&headers, StatusCode::FORBIDDEN, WRONG);
    }
    let from = headers.get(REFERER).and_then(|from| from.to_str().ok());
    let from = from.and_then(|from| from.parse::<Uri>().ok());
    let page = from.as_ref().and_then(Uri::path_and_query);
    let page = page.map_or("/", |page| page.as_str());
    let_in(password, if page.starts_with(PATH) { "/" } else { page })
}

/// Follows a link that has the password in it.
async fn follow(State(keeper): State<Arc<Keeper>>, headers: HeaderMap, uri: Uri) -> Response {
    let target = uri.path_and_query().map_or("", |target| target.as_str());
    let link = target
        .strip_prefix(PATH)
        .and_then(|link| link.strip_prefix('/'))
        .filter(|link| !link.is_empty());
    let Some(link) = link else {
        return ask(&headers, StatusCode::UNAUTHORIZED, ASKED);
    };
    let (password, page) = link.split_at(link.find(['/', '?']).unwrap_or(link.len()));
    match opens(&keeper, &headers, password) {
        true => let_in(password, page),
        false => ask(&headers, StatusCode::FORBIDDEN, WRONG),
    }
}

fn opens(keeper: &Keeper, headers: &HeaderMap, password: &str) -> bool {
    let name = headers.get(NAME).and_then(|name| name.to_str().ok());
    let name = name.and_then(|name| name.parse::<Name>().ok());
    name.is_some_and(|name| keeper.opens(&name, password))
}

/// The password in a basic `Authorization`, whatever the user is called.
fn basic(value: &HeaderValue) -> Option<String> {
    let (scheme, login) = value.to_str().ok()?.split_once(' ')?;
    let login = scheme.eq_ignore_ascii_case("basic").then_some(login)?;
    let login = String::from_utf8(BASE64_STANDARD.decode(login.trim()).ok()?).ok()?;
    login
        .split_once(':')
        .map(|(_, password)| password.to_owned())
}

/// What the browser has as the bridge's cookie.
fn passes(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    let cookies = headers.get_all(COOKIE).into_iter();
    let cookies = cookies.filter_map(|cookies| cookies.to_str().ok());
    cookies
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|cookie| cookie.trim().strip_prefix(PASS)?.strip_prefix('='))
}

/// Gives the browser its cookie and leads on to `page` of the bridge.
fn let_in(password: &str, page: &str) -> Response {
    // two slashes would lead to another host
    let inside = page.starts_with('/') && !page[1..].starts_with(['/', '\\']);
    let pass =
        format!("{PASS}={password}; Path=/; Max-Age={PASS_AGE}; Secure; HttpOnly; SameSite=Lax");
    let headers = [
        (LOCATION, if inside { page } else { "/" }.to_owned()),
        (SET_COOKIE, pass),
        (CACHE_CONTROL, "no-store".to_owned()),
    ];
    (StatusCode::SEE_OTHER, headers).into_response()
}

/// Asks for the password, on a page if the client takes one.
fn ask(headers: &HeaderMap, status: StatusCode, note: &str) -> Response {
    let accept = headers.get(ACCEPT).and_then(|accept| accept.to_str().ok());
    let (kind, body) = match accept.is_some_and(|accept| accept.contains("text/html")) {
        true => ("text/html; charset=utf-8", PAGE.replace(ASKED, note)),
        false => ("text/plain; charset=utf-8", TEXT.to_owned()),
    };
    let headers = [(CONTENT_TYPE, kind), (CACHE_CONTROL, "no-store")];
    (status, headers, body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_has_its_note_once_and_posts_to_the_door() {
        assert_eq!(PAGE.matches(ASKED).count(), 1);
        assert_eq!(PAGE.matches(WRONG).count(), 1, "the script's");
        assert!(PAGE.contains(&format!(r#"<form method="post" action="{PATH}">"#)));
    }

    #[test]
    fn a_page_elsewhere_is_never_led_to() {
        let to = |page: &str| let_in("word", page).headers()[LOCATION].to_owned();
        assert_eq!(to("/a/page?x=1"), "/a/page?x=1");
        assert_eq!(to("/"), "/");
        for page in [
            "",
            "?x=1",
            "//evil.example",
            "/\\evil.example",
            "https://evil.example",
        ] {
            assert_eq!(to(page), "/", "{page}");
        }
    }

    #[test]
    fn the_password_is_found_in_a_cookie_and_in_basic_auth() {
        let mut headers = HeaderMap::new();
        let cookies = "theme=dark; __Host-bifrost=k7Hq; __Host-bifrost2=other;__Host-bifrost=wP2m";
        headers.insert(COOKIE, HeaderValue::from_static(cookies));
        assert_eq!(passes(&headers).collect::<Vec<_>>(), ["k7Hq", "wP2m"]);

        let basic = |text| basic(&HeaderValue::from_static(text));
        assert_eq!(basic("Basic Ymlmcm9zdDprN0hx").as_deref(), Some("k7Hq"));
        assert_eq!(basic("basic OmE6Yg==").as_deref(), Some("a:b"));
        for other in [
            "Bearer Ymlmcm9zdDprN0hx",
            "Basic",
            "Basic ???",
            "Basic bm8=",
        ] {
            assert_eq!(basic(other), None, "{other}");
        }
    }
}
