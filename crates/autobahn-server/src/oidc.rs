//! Sign-in with an OpenID Connect provider (Google): the authorization
//! code flow with PKCE. Ported from brayniac/bark `src/oidc.rs` (AB-3948).
//!
//! `start` makes a random `state`, `nonce` and PKCE verifier, keeps them in
//! memory keyed by `state`, and returns the provider's authorization URL.
//! `finish` takes the `state` back (once; it expires after ten minutes),
//! exchanges the code for tokens with the client secret, and checks the ID
//! token: an RS256 signature by a key from the provider's JWKS, `iss`,
//! `aud` (with `azp` when there are several audiences), `exp`, `nbf`, the
//! `nonce`, and `email_verified`. It returns the email; the caller decides
//! whether that email may sign in.
//!
//! The discovery document is fetched on first use and kept. The JWKS is
//! kept too, and fetched again when an ID token names a key id it does not
//! hold, which is how a provider's key rotation reaches the server.
//!
//! The HTTP client for the provider follows no redirects (a redirect from
//! the token endpoint would send the client secret on to wherever it
//! points), and reads at most 1 MiB of any answer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[cfg(test)]
#[path = "../../../test-support/fake_idp.rs"]
mod fake_idp;

/// How long a sign-in may take between `start` and `finish`.
const STATE_TTL: Duration = Duration::from_secs(600);
/// Sign-ins in progress kept at once. Anyone who can reach the server can
/// start one, so the map is bounded; when it is full the one closest to
/// expiry is dropped, which cancels that sign-in.
const MAX_PENDING: usize = 16_384;
/// Code exchanges with the provider at once. Each callback with a known
/// `state` makes one; more wait for a permit.
const MAX_EXCHANGES: usize = 4;
/// The most the server reads of the provider's discovery document, JWKS or
/// token endpoint answer.
const MAX_BODY: usize = 1 << 20;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Provider {
    client: reqwest::Client,
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    state_ttl: Duration,
    max_pending: usize,
    exchanges: tokio::sync::Semaphore,
    discovery: tokio::sync::OnceCell<Discovery>,
    jwks: Mutex<Option<Arc<JwkSet>>>,
    pending: Mutex<HashMap<String, Pending>>,
}

#[derive(Debug, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

struct Pending {
    nonce: String,
    verifier: String,
    expires: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: String,
}

/// The ID token claims read beyond the ones `Validation` checks.
#[derive(Deserialize)]
struct Claims {
    #[serde(default)]
    aud: Option<serde_json::Value>,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    email: Option<String>,
    /// JSON `true` or the string `"true"` passes; anything else, including
    /// a missing claim, does not. Kept as a `Value` so that another type
    /// refuses the sign-in as unverified rather than failing to parse.
    #[serde(default)]
    email_verified: Option<serde_json::Value>,
}

impl Claims {
    fn email_verified(&self) -> bool {
        match &self.email_verified {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::String(s)) => s == "true",
            _ => false,
        }
    }
}

/// Why a sign-in failed.
#[derive(Debug)]
pub enum Error {
    /// The `state` is unknown, expired or already used.
    State,
    /// The provider could not be reached or answered with an error.
    Provider(String),
    /// The ID token failed a check.
    Token(String),
    /// The provider has not verified the account's email.
    Unverified,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::State => write!(f, "unknown, expired or used state"),
            Error::Provider(m) => write!(f, "provider: {m}"),
            Error::Token(m) => write!(f, "ID token refused: {m}"),
            Error::Unverified => write!(f, "email not verified"),
        }
    }
}

impl Provider {
    /// A provider for `issuer`, sending the browser back to `redirect_uri`
    /// (`<public_origin>/api/oidc/callback`).
    pub fn new(
        issuer: &str,
        client_id: &str,
        client_secret: String,
        redirect_uri: String,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("autobahn-server/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            issuer: issuer.to_string(),
            client_id: client_id.to_string(),
            client_secret,
            redirect_uri,
            state_ttl: STATE_TTL,
            max_pending: MAX_PENDING,
            exchanges: tokio::sync::Semaphore::new(MAX_EXCHANGES),
            discovery: tokio::sync::OnceCell::new(),
            jwks: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
        })
    }

    /// Begins a sign-in. Returns the `state` and the URL to send the
    /// browser to.
    pub async fn start(&self) -> Result<(String, String), Error> {
        let discovery = self.discovery().await?;
        let state = random_b64();
        let nonce = random_b64();
        let verifier = random_b64();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

        let mut url = reqwest::Url::parse(&discovery.authorization_endpoint)
            .map_err(|e| Error::Provider(format!("authorization_endpoint: {e}")))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", "openid email")
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");

        let now = Instant::now();
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, p| p.expires > now);
        if pending.len() >= self.max_pending
            && let Some(oldest) = pending
                .iter()
                .min_by_key(|(_, p)| p.expires)
                .map(|(k, _)| k.clone())
        {
            pending.remove(&oldest);
        }
        pending.insert(
            state.clone(),
            Pending {
                nonce,
                verifier,
                expires: now + self.state_ttl,
            },
        );
        Ok((state, url.into()))
    }

    /// Ends a sign-in the provider sent back with `code` and `state`.
    /// Returns the account's verified email.
    pub async fn finish(&self, state: &str, code: &str) -> Result<String, Error> {
        let pending = self.take(state).ok_or(Error::State)?;
        let discovery = self.discovery().await?;

        let tokens = self.exchange(discovery, code, &pending.verifier).await?;
        let claims = self.validate(&tokens.id_token, &pending.nonce).await?;
        if !claims.email_verified() {
            return Err(Error::Unverified);
        }
        claims
            .email
            .filter(|e| !e.is_empty())
            .ok_or_else(|| Error::Token("no email claim".into()))
    }

    /// Exchanges `code` for tokens at the token endpoint, at most
    /// `MAX_EXCHANGES` at once.
    async fn exchange(
        &self,
        discovery: &Discovery,
        code: &str,
        verifier: &str,
    ) -> Result<TokenResponse, Error> {
        let _permit = self
            .exchanges
            .acquire()
            .await
            .expect("the semaphore is never closed");
        let resp = self
            .client
            .post(&discovery.token_endpoint)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &self.redirect_uri),
                ("client_id", &self.client_id),
                ("client_secret", &self.client_secret),
                ("code_verifier", verifier),
            ])
            .timeout(FETCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| Error::Provider(format!("token endpoint: {e}")))?;
        let status = resp.status();
        let body = read_capped(resp, "token endpoint").await?;
        if !status.is_success() {
            let body: String = String::from_utf8_lossy(&body).chars().take(300).collect();
            return Err(Error::Provider(format!(
                "token endpoint answered {status}: {body}"
            )));
        }
        serde_json::from_slice(&body)
            .map_err(|e| Error::Provider(format!("token endpoint's answer: {e}")))
    }

    /// Removes and returns the sign-in for `state` if it has not expired.
    /// An expired one is removed too, so a `state` is usable at most once.
    fn take(&self, state: &str) -> Option<Pending> {
        let p = self.pending.lock().unwrap().remove(state)?;
        (p.expires > Instant::now()).then_some(p)
    }

    async fn validate(&self, id_token: &str, nonce: &str) -> Result<Claims, Error> {
        let header = jsonwebtoken::decode_header(id_token)
            .map_err(|e| Error::Token(format!("header: {e}")))?;
        // `Validation` below allows only RS256 too; checking here first
        // means a token with another algorithm never causes a JWKS fetch.
        if header.alg != Algorithm::RS256 {
            return Err(Error::Token(format!("algorithm {:?}", header.alg)));
        }
        let kid = header.kid.ok_or_else(|| Error::Token("no key id".into()))?;
        let jwk = self.key(&kid).await?;
        let key =
            DecodingKey::from_jwk(&jwk).map_err(|e| Error::Token(format!("key {kid}: {e}")))?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&self.accepted_issuers());
        // Passes when any `aud` value is the client id; `check_audience`
        // below decides what more a token with several values needs.
        validation.set_audience(&[&self.client_id]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        // jsonwebtoken 12 leaves `nbf` unchecked by default. The leeway for
        // clock skew stays at its default, 60 s.
        validation.validate_nbf = true;
        let data = jsonwebtoken::decode::<Claims>(id_token, &key, &validation)
            .map_err(|e| Error::Token(e.to_string()))?;
        self.check_audience(&data.claims)?;
        if data.claims.nonce.as_deref() != Some(nonce) {
            return Err(Error::Token("nonce does not match".into()));
        }
        Ok(data.claims)
    }

    /// `aud` is the client id alone, or holds several values and `azp` is
    /// the client id (OpenID Connect Core 1.0, section 3.1.3.7, items 3-5).
    /// `Validation` has already checked that one `aud` value is the client
    /// id.
    fn check_audience(&self, claims: &Claims) -> Result<(), Error> {
        let several = match &claims.aud {
            Some(serde_json::Value::Array(a)) => a.len() > 1,
            _ => false,
        };
        if several && claims.azp.as_deref() != Some(self.client_id.as_str()) {
            return Err(Error::Token(format!(
                "several audiences and azp {:?} is not the client id",
                claims.azp
            )));
        }
        Ok(())
    }

    /// The `iss` values accepted. Google's ID tokens may carry its issuer
    /// without the scheme (Google's OpenID Connect documentation, "Validating
    /// an ID token").
    fn accepted_issuers(&self) -> Vec<String> {
        let mut out = vec![self.issuer.clone()];
        if self.issuer == "https://accounts.google.com" {
            out.push("accounts.google.com".into());
        }
        out
    }

    /// The JWKS key with id `kid`, fetching the JWKS again if the cached
    /// one does not hold it.
    async fn key(&self, kid: &str) -> Result<Jwk, Error> {
        let cached = self.jwks.lock().unwrap().clone();
        if let Some(jwk) = cached.as_ref().and_then(|set| set.find(kid)) {
            return Ok(jwk.clone());
        }
        let discovery = self.discovery().await?;
        let set: JwkSet = self.get_json(&discovery.jwks_uri, "JWKS").await?;
        let set = Arc::new(set);
        *self.jwks.lock().unwrap() = Some(set.clone());
        set.find(kid)
            .cloned()
            .ok_or_else(|| Error::Token(format!("key id {kid} is not in the provider's JWKS")))
    }

    async fn discovery(&self) -> Result<&Discovery, Error> {
        self.discovery
            .get_or_try_init(|| async {
                let url = format!("{}/.well-known/openid-configuration", self.issuer);
                let d: Discovery = self.get_json(&url, "discovery").await?;
                check_discovery(&self.issuer, &d)?;
                Ok(d)
            })
            .await
    }

    /// GETs `url` and parses its JSON answer. `what` names it in errors.
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        what: &str,
    ) -> Result<T, Error> {
        let resp = self
            .client
            .get(url)
            .timeout(FETCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| Error::Provider(format!("{what}: {e}")))?;
        if !resp.status().is_success() {
            return Err(Error::Provider(format!(
                "{what} answered {}",
                resp.status()
            )));
        }
        let body = read_capped(resp, what).await?;
        serde_json::from_slice(&body).map_err(|e| Error::Provider(format!("{what}: {e}")))
    }
}

/// Refuses a discovery document that names another issuer, or an endpoint
/// that is neither https nor, for an http issuer, http on a loopback host.
/// Schemes are compared parsed, so `HTTPS://` counts as https. The loopback
/// rule is the config check's (`signin::is_loopback`).
fn check_discovery(issuer: &str, d: &Discovery) -> Result<(), Error> {
    if d.issuer != issuer {
        return Err(Error::Provider(format!(
            "discovery names issuer {:?}, configured {:?}",
            d.issuer, issuer
        )));
    }
    let http_issuer = scheme(issuer) == Some("http".into());
    for (key, url) in [
        ("authorization_endpoint", &d.authorization_endpoint),
        ("token_endpoint", &d.token_endpoint),
        ("jwks_uri", &d.jwks_uri),
    ] {
        let parsed = reqwest::Url::parse(url).ok();
        let ok = match parsed.as_ref().map(|u| u.scheme()) {
            Some("https") => true,
            Some("http") => http_issuer && parsed.as_ref().is_some_and(crate::signin::is_loopback),
            _ => false,
        };
        if !ok {
            let why = if http_issuer {
                "neither https nor http on a loopback host"
            } else {
                "not https"
            };
            return Err(Error::Provider(format!(
                "discovery's {key} {url:?} is {why}"
            )));
        }
    }
    Ok(())
}

/// `url`'s scheme as the URL parser reads it (lowercase), if it parses.
fn scheme(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .map(|u| u.scheme().to_string())
}

/// Reads `resp`'s body, refusing one over `MAX_BODY` bytes.
async fn read_capped(mut resp: reqwest::Response, what: &str) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| Error::Provider(format!("{what}: {e}")))?
    {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(Error::Provider(format!(
                "{what}: answer longer than {MAX_BODY} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// 32 random bytes, base64url without padding (43 characters).
fn random_b64() -> String {
    let bytes: [u8; 32] = rand::random();
    URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::fake_idp;
    use super::*;
    use serde_json::json;

    /// A provider for `issuer` that holds k1 and needs no network: the
    /// discovery document and the JWKS are filled in.
    fn offline(issuer: &str) -> Provider {
        let p = Provider::new(
            issuer,
            fake_idp::CLIENT_ID,
            "secret".into(),
            "https://autobahn.example.test/api/oidc/callback".into(),
        )
        .unwrap();
        p.discovery
            .set(Discovery {
                issuer: issuer.into(),
                authorization_endpoint: format!("{issuer}/auth"),
                token_endpoint: "https://unused.invalid/token".into(),
                jwks_uri: "https://unused.invalid/jwks".into(),
            })
            .unwrap();
        let set: JwkSet =
            serde_json::from_value(json!({"keys":[fake_idp::keys()[0].jwk()]})).unwrap();
        *p.jwks.lock().unwrap() = Some(Arc::new(set));
        p
    }

    fn token(iss: &str) -> String {
        let now = fake_idp::now();
        fake_idp::keys()[0].sign(
            "k1",
            &json!({"iss":iss,"aud":fake_idp::CLIENT_ID,"sub":"1","iat":now,"exp":now + 600,
                    "nonce":"n","email":"a@example.test","email_verified":true}),
        )
    }

    #[tokio::test]
    async fn google_issuer_is_accepted_without_its_scheme() {
        let p = offline("https://accounts.google.com");
        for iss in ["https://accounts.google.com", "accounts.google.com"] {
            assert!(p.validate(&token(iss), "n").await.is_ok(), "{iss}");
        }
        assert!(
            p.validate(&token("https://evil.example"), "n")
                .await
                .is_err()
        );
        // Only Google's issuer gets the bare form.
        let p = offline("https://idp.example.test");
        assert!(
            p.validate(&token("https://idp.example.test"), "n")
                .await
                .is_ok()
        );
        assert!(p.validate(&token("idp.example.test"), "n").await.is_err());
    }

    #[tokio::test]
    async fn an_unsigned_or_hmac_token_is_refused() {
        let p = offline("https://idp.example.test");
        let now = fake_idp::now();
        let claims = json!({"iss":"https://idp.example.test","aud":fake_idp::CLIENT_ID,
                "sub":"1","iat":now,"exp":now + 600,"nonce":"n",
                "email":"a@example.test","email_verified":true});
        assert!(p.validate(&fake_idp::unsigned(&claims), "n").await.is_err());
        // A provider-confusion attack: HS256 keyed with the client secret.
        assert!(
            p.validate(&fake_idp::hs256("secret", &claims), "n")
                .await
                .is_err()
        );
        // A wrong nonce is refused.
        assert!(
            p.validate(&token("https://idp.example.test"), "other")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn reused_state_is_refused() {
        let p = offline("https://idp.example.test");
        let (state, _) = p.start().await.unwrap();
        assert!(p.take(&state).is_some());
        assert!(p.take(&state).is_none(), "a state is usable once");
        assert!(matches!(p.finish(&state, "code").await, Err(Error::State)));
    }

    #[tokio::test]
    async fn expired_state_is_refused() {
        let mut p = offline("https://idp.example.test");
        p.state_ttl = Duration::ZERO;
        let (state, _) = p.start().await.unwrap();
        // Refused before any exchange with the provider: the token
        // endpoint is unreachable, which would be a Provider error.
        assert!(matches!(p.finish(&state, "code").await, Err(Error::State)));
        // A live state is taken.
        p.state_ttl = STATE_TTL;
        let (state, _) = p.start().await.unwrap();
        assert!(p.take(&state).is_some());
    }

    #[tokio::test]
    async fn pending_sign_ins_are_bounded() {
        let mut p = offline("https://idp.example.test");
        p.max_pending = 2;
        let (first, _) = p.start().await.unwrap();
        let (second, _) = p.start().await.unwrap();
        let (third, _) = p.start().await.unwrap();
        assert_eq!(p.pending.lock().unwrap().len(), 2);
        // The one closest to expiry, the first, was dropped.
        assert!(p.take(&first).is_none());
        assert!(p.take(&second).is_some());
        assert!(p.take(&third).is_some());
    }

    /// A redirect from the token endpoint would carry the client secret on
    /// to wherever it points, so the client does not follow it.
    #[tokio::test]
    async fn token_endpoint_redirect_is_not_followed() {
        use axum::routing::post;
        use std::sync::atomic::{AtomicBool, Ordering};

        let followed = Arc::new(AtomicBool::new(false));
        let hit = followed.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route(
                "/token",
                post(|| async {
                    (
                        axum::http::StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, "/elsewhere")],
                    )
                }),
            )
            .route(
                "/elsewhere",
                post(move || async move {
                    hit.store(true, Ordering::SeqCst);
                    axum::Json(json!({"id_token": "x"}))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let issuer = format!("http://{addr}");
        let p = offline(&issuer);
        let d = discovery(
            &issuer,
            &format!("{issuer}/token"),
            &format!("{issuer}/jwks"),
        );
        let e = p.exchange(&d, "code", "verifier").await.err().unwrap();
        assert!(matches!(&e, Error::Provider(m) if m.contains("307")), "{e}");
        assert!(
            !followed.load(Ordering::SeqCst),
            "the redirect was followed"
        );
    }

    fn discovery(issuer: &str, token: &str, jwks: &str) -> Discovery {
        Discovery {
            issuer: issuer.into(),
            authorization_endpoint: format!("{issuer}/auth"),
            token_endpoint: token.into(),
            jwks_uri: jwks.into(),
        }
    }

    #[test]
    fn https_issuer_needs_https_endpoints() {
        let i = "https://accounts.google.com";
        let ok = discovery(
            i,
            "https://oauth2.example/token",
            "https://www.example/certs",
        );
        assert!(check_discovery(i, &ok).is_ok());
        let d = discovery(
            i,
            "http://oauth2.example/token",
            "https://www.example/certs",
        );
        assert!(check_discovery(i, &d).is_err(), "http token_endpoint");
        let d = discovery(
            i,
            "https://oauth2.example/token",
            "http://www.example/certs",
        );
        assert!(check_discovery(i, &d).is_err(), "http jwks_uri");
        // An http issuer, as in the tests' fake provider, may use http on a
        // loopback host.
        let i = "http://127.0.0.1:9";
        let d = discovery(i, "http://127.0.0.1:9/token", "http://127.0.0.1:9/jwks");
        assert!(check_discovery(i, &d).is_ok());
        // And the issuer must be the configured one.
        let d = discovery("http://127.0.0.1:8", "https://x/token", "https://x/jwks");
        assert!(check_discovery(i, &d).is_err());
    }

    #[test]
    fn uppercase_https_issuer_needs_https_endpoints() {
        // The config check parses the issuer, so this spelling passes it;
        // a provider that names itself the same way must still use https.
        let i = "HTTPS://idp.example.test";
        let d = discovery(
            i,
            "http://idp.example.test/token",
            "https://idp.example.test/jwks",
        );
        assert!(check_discovery(i, &d).is_err(), "http token_endpoint");
        let d = discovery(
            i,
            "https://idp.example.test/token",
            "http://idp.example.test/jwks",
        );
        assert!(check_discovery(i, &d).is_err(), "http jwks_uri");
        let d = discovery(
            i,
            "HTTPS://idp.example.test/token",
            "https://idp.example.test/jwks",
        );
        assert!(check_discovery(i, &d).is_ok());
    }

    /// A discovery document for `issuer` naming the three endpoints.
    fn endpoints(issuer: &str, auth: &str, token: &str, jwks: &str) -> Discovery {
        Discovery {
            issuer: issuer.into(),
            authorization_endpoint: auth.into(),
            token_endpoint: token.into(),
            jwks_uri: jwks.into(),
        }
    }

    #[test]
    fn https_issuer_needs_https_authorization_endpoint() {
        // The browser would carry state, nonce and the PKCE challenge there.
        let i = "https://idp.example.test";
        let d = endpoints(
            i,
            "http://idp.example.test/auth",
            "https://idp.example.test/token",
            "https://idp.example.test/jwks",
        );
        let e = check_discovery(i, &d).unwrap_err();
        assert!(
            matches!(&e, Error::Provider(m) if m.contains("authorization_endpoint")),
            "{e}"
        );
        // Not even on loopback: only an http issuer may use http.
        let d = endpoints(
            i,
            "http://127.0.0.1/auth",
            "https://idp.example.test/token",
            "https://idp.example.test/jwks",
        );
        assert!(check_discovery(i, &d).is_err());
        let d = endpoints(
            i,
            "https://idp.example.test/auth",
            "https://idp.example.test/token",
            "https://idp.example.test/jwks",
        );
        assert!(check_discovery(i, &d).is_ok());
    }

    #[test]
    fn loopback_issuer_endpoints_are_https_or_loopback_http() {
        let i = "http://127.0.0.1:9";
        let lo = [
            "http://127.0.0.1:9/a",
            "http://localhost:8/b",
            "http://[::1]/c",
        ];
        let d = endpoints(i, lo[0], lo[1], lo[2]);
        assert!(check_discovery(i, &d).is_ok(), "http on loopback");
        let d = endpoints(
            i,
            "https://idp.example.test/auth",
            "https://idp.example.test/token",
            "https://idp.example.test/jwks",
        );
        assert!(check_discovery(i, &d).is_ok(), "https anywhere");
        for (n, key) in ["authorization_endpoint", "token_endpoint", "jwks_uri"]
            .into_iter()
            .enumerate()
        {
            let mut urls = lo;
            urls[n] = "http://idp.example.test/x";
            let d = endpoints(i, urls[0], urls[1], urls[2]);
            let e = check_discovery(i, &d).unwrap_err();
            assert!(
                matches!(&e, Error::Provider(m) if m.contains(key)),
                "{key}: {e}"
            );
            // A name that only starts like a loopback one is not loopback.
            urls[n] = "http://localhost.example.test/x";
            let d = endpoints(i, urls[0], urls[1], urls[2]);
            assert!(check_discovery(i, &d).is_err(), "{key}");
        }
    }
}
