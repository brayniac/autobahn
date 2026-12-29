//! The web sign-in routes (AB-3948): `GET /api/oidc/login`,
//! `GET /api/oidc/callback` and `POST /api/logout`, mounted by
//! [`super::router`] only when `serve --config` turned web sign-in on.
//! They sit in the UI router, outside the bearer layer, behind the same
//! Host check and security headers as every page; without the config the
//! paths stay unrouted and answer 401 from the bearer fallback, as before.
//! The handlers follow brayniac/bark `src/web.rs`.

use std::sync::Arc;

use axum::Extension;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::oidc;
use crate::service::Service;
use crate::signin::{self, WebAuth};

/// Ties a sign-in's `state` to the browser that started it, so a callback
/// URL from someone else's sign-in cannot sign this browser in as them.
/// `SameSite=Lax`, because the callback arrives by a navigation from the
/// provider's site, which does not carry a `Strict` cookie. Its
/// `Path=/api/oidc` keeps it off every other request, which rules out the
/// `__Host-` prefix (that needs `Path=/`); `__Secure-` still makes the
/// browser refuse it from a plain-HTTP page.
const STATE_COOKIE: &str = "__Secure-autobahn_oidc_state";
/// The state cookie's name with `cookie_secure` off (loopback only).
const STATE_COOKIE_INSECURE: &str = "autobahn_oidc_state";

fn state_cookie_name(auth: &WebAuth) -> &'static str {
    if auth.cookie_secure {
        STATE_COOKIE
    } else {
        STATE_COOKIE_INSECURE
    }
}

/// The signed-in actor handle, if the request carries a live session.
pub(super) fn signed_in(auth: &WebAuth, headers: &HeaderMap) -> Option<String> {
    auth.session_id(headers)
        .and_then(|id| auth.sessions.actor_for(id))
}

fn session_cookie(auth: &WebAuth, value: &str, max_age: u64) -> HeaderValue {
    let secure = if auth.cookie_secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}",
        auth.session_cookie_name()
    ))
    .expect("cookie is ASCII")
}

fn state_cookie(auth: &WebAuth, value: &str, max_age: u64) -> HeaderValue {
    let secure = if auth.cookie_secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{}={value}; Path=/api/oidc; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}",
        state_cookie_name(auth)
    ))
    .expect("cookie is ASCII")
}

/// Escapes text for HTML.
fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A small HTML page for the callback, in the UI's theme. `head` is extra
/// markup for `<head>`; `body` is markup, already escaped. The page stays
/// within the UI's CSP: the stylesheet is the server's own, and there is
/// no script and no form.
fn html_page(status: StatusCode, head: &str, body: &str) -> Response {
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n{head}\
         <title>autobahn</title>\n<link rel=\"stylesheet\" href=\"{}\">\n</head>\n<body>\n\
         <main>\n<h1>autobahn</h1>\n{body}\n</main>\n</body>\n</html>\n",
        super::app::THEME_CSS_PATH
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response()
}

/// A sign-in that went wrong: the message, and a way back.
fn signin_failed(status: StatusCode, message: &str) -> Response {
    html_page(
        status,
        "",
        &format!(
            "<p role=\"alert\">{}</p>\n<p><a href=\"/inbox\">Back to the inbox</a></p>",
            html_escape(message)
        ),
    )
}

/// `GET /api/oidc/login`: 302 to the provider's sign-in page.
pub(super) async fn oidc_login(Extension(auth): Extension<Arc<WebAuth>>) -> Response {
    match auth.provider.start().await {
        Ok((st, url)) => (
            StatusCode::FOUND,
            [
                (
                    header::LOCATION,
                    HeaderValue::from_str(&url).expect("URL is ASCII"),
                ),
                (header::SET_COOKIE, state_cookie(&auth, &st, 600)),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
        )
            .into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "sign-in could not start");
            signin_failed(
                StatusCode::BAD_GATEWAY,
                "Could not reach the sign-in provider. Try again in a minute.",
            )
        }
    }
}

#[derive(Deserialize)]
pub(super) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Whether `s` matches `^[a-z_]{1,64}$`, the shape of the OAuth 2.0
/// error codes (RFC 6749, section 4.1.2.1), e.g. `access_denied`.
fn is_error_code(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// `GET /api/oidc/callback`: where the provider returns.
pub(super) async fn oidc_callback(
    State(svc): State<Service>,
    Extension(auth): Extension<Arc<WebAuth>>,
    headers: HeaderMap,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Response {
    let mut resp = callback_inner(&svc, &auth, &headers, query).await;
    // The state cookie is single use whatever happened.
    resp.headers_mut()
        .append(header::SET_COOKIE, state_cookie(&auth, "", 0));
    resp
}

async fn callback_inner(
    svc: &Service,
    auth: &Arc<WebAuth>,
    headers: &HeaderMap,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(q)) = query else {
        return signin_failed(
            StatusCode::BAD_REQUEST,
            "Sign-in failed: a malformed answer.",
        );
    };
    if let Some(error) = &q.error {
        tracing::info!(error = %error.escape_debug(), "provider refused the sign-in");
        // Anyone can link to this URL with any `error`, so only a value
        // shaped like an OAuth error code is shown on the page.
        let message = if is_error_code(error) {
            format!("Sign-in was cancelled or refused ({error}).")
        } else {
            "Sign-in was cancelled or refused.".to_string()
        };
        return signin_failed(StatusCode::FORBIDDEN, &message);
    }
    let (Some(code), Some(st)) = (&q.code, &q.state) else {
        return signin_failed(StatusCode::BAD_REQUEST, "Sign-in failed: no code or state.");
    };
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|h| signin::cookie_from_header(h, state_cookie_name(auth)));
    if cookie != Some(st.as_str()) {
        tracing::info!("sign-in refused: state does not match this browser's");
        return signin_failed(
            StatusCode::BAD_REQUEST,
            "This sign-in was not started in this browser, or took too long. Sign in again.",
        );
    }

    let email = match auth.provider.finish(st, code).await {
        Ok(email) => email,
        Err(e) => {
            tracing::warn!(error = %e, "sign-in refused");
            let (status, message) = match e {
                oidc::Error::State => (
                    StatusCode::BAD_REQUEST,
                    "This sign-in expired or was already used. Sign in again.",
                ),
                oidc::Error::Provider(_) => (
                    StatusCode::BAD_GATEWAY,
                    "The sign-in provider could not be reached or gave an error. Try again.",
                ),
                oidc::Error::Token(_) => (
                    StatusCode::BAD_REQUEST,
                    "The sign-in provider's answer did not check out. Sign in again.",
                ),
                oidc::Error::Unverified => (
                    StatusCode::FORBIDDEN,
                    "This account's email address is not verified, so it cannot sign in.",
                ),
            };
            return signin_failed(status, message);
        }
    };
    let Some(handle) = auth.sessions.actor_for_email(&email) else {
        tracing::warn!(%email, "sign-in refused: email not in [[web.users]]");
        return signin_failed(
            StatusCode::FORBIDDEN,
            &format!("The account {email} is not allowed to sign in here."),
        );
    };
    // The mapping must name an existing user's human actor; a config typo
    // gets a clear refusal instead of a session that cannot answer.
    if let Err(e) = svc.human_actor(handle).await {
        tracing::warn!(%email, actor = %handle, error = %e, "sign-in refused: the mapped actor does not resolve");
        return signin_failed(
            StatusCode::FORBIDDEN,
            &format!("The account {email} is mapped to {handle:?}, which names no user here."),
        );
    }
    let id = {
        let (auth, handle, email) = (auth.clone(), handle.to_string(), email.clone());
        tokio::task::spawn_blocking(move || auth.sessions.create_session(&handle, &email))
            .await
            .expect("create_session panicked")
    };
    tracing::info!(actor = %handle, %email, "web sign-in");
    // A 302 to `/inbox` here would not work: this response belongs to a
    // navigation that started on the provider's site, and a browser may
    // leave a `SameSite=Strict` cookie off a redirect in that chain, so
    // the page would load signed out. The meta refresh is a new navigation
    // started by this page, on the server's own site, which carries the
    // cookie. The CSP allows no inline script; it does not govern meta
    // refresh.
    let mut resp = html_page(
        StatusCode::OK,
        "<meta http-equiv=\"refresh\" content=\"0; url=/inbox\">\n",
        "<p>Signed in. <a href=\"/inbox\">Continue</a></p>",
    );
    resp.headers_mut().append(
        header::SET_COOKIE,
        session_cookie(auth, &id, auth.sessions.ttl().as_secs()),
    );
    resp
}

/// `POST /api/logout`: ends the session and clears the cookie. A request
/// that carries a session cookie must carry the page's own `Origin`, as
/// every cookie-authenticated write must; one that does not is refused
/// with 403 and the session stays. Without a cookie there is nothing to
/// end, and the answer is 204.
pub(super) async fn logout(
    Extension(auth): Extension<Arc<WebAuth>>,
    headers: HeaderMap,
) -> Response {
    if let Some(id) = auth.session_id(&headers) {
        if !auth.same_origin(&headers) {
            return (StatusCode::FORBIDDEN, "cross-origin request refused").into_response();
        }
        let (auth, id) = (auth.clone(), id.to_string());
        tokio::task::spawn_blocking(move || auth.sessions.logout(&id))
            .await
            .expect("logout panicked");
    }
    (
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, session_cookie(&auth, "", 0))],
    )
        .into_response()
}
