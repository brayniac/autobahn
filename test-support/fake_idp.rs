//! A fake OpenID Connect provider for tests: a discovery document, a JWKS
//! and a token endpoint, with RS256 keys generated when first used. Ported
//! from brayniac/bark `src/test_idp.rs` (AB-3948).
//!
//! A test plays the browser and the provider's sign-in page itself: it
//! reads `state`, `nonce` and `code_challenge` from the server's redirect,
//! makes an ID token, and registers it under a code with [`Idp::grant`].
//! The token endpoint then answers that code with that token, after
//! checking the client id, the client secret, the redirect URI and the
//! PKCE verifier. Codes are not used up, so that a test of the server's
//! own single-use `state` cannot pass because of the provider.
//!
//! Include it per test binary:
//!
//! ```ignore
//! #[path = "../../../test-support/fake_idp.rs"]
//! mod fake_idp;
//! ```

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};

use aws_lc_rs::rsa::{KeyPair, KeySize, PublicKeyComponents};
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256};
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

pub const CLIENT_ID: &str = "autobahn-test.apps.example.test";
pub const CLIENT_SECRET: &str = "test-client-secret-0123456789";

pub struct TestKey {
    pub kid: &'static str,
    pair: KeyPair,
}

/// Two RSA keys, `k1` and `k2`, made once per test binary.
pub fn keys() -> &'static [TestKey; 2] {
    static KEYS: OnceLock<[TestKey; 2]> = OnceLock::new();
    KEYS.get_or_init(|| {
        let make = |kid| TestKey {
            kid,
            pair: KeyPair::generate(KeySize::Rsa2048).unwrap(),
        };
        [make("k1"), make("k2")]
    })
}

impl TestKey {
    pub fn jwk(&self) -> Value {
        let c = PublicKeyComponents::<Vec<u8>>::from(self.pair.public_key());
        json!({"kty":"RSA","use":"sig","alg":"RS256","kid":self.kid,
               "n":URL_SAFE_NO_PAD.encode(&c.n),"e":URL_SAFE_NO_PAD.encode(&c.e)})
    }

    /// An RS256 JWT of `claims` signed by this key, with `kid` in its
    /// header (normally this key's own id).
    pub fn sign(&self, kid: &str, claims: &Value) -> String {
        let signing_input = signing_input(&json!({"alg":"RS256","kid":kid,"typ":"JWT"}), claims);
        let mut sig = vec![0; self.pair.public_modulus_len()];
        self.pair
            .sign(
                &RSA_PKCS1_SHA256,
                &aws_lc_rs::rand::SystemRandom::new(),
                signing_input.as_bytes(),
                &mut sig,
            )
            .unwrap();
        format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig))
    }
}

fn signing_input(header: &Value, claims: &Value) -> String {
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

/// A JWT with `alg: none` and an empty signature.
pub fn unsigned(claims: &Value) -> String {
    format!(
        "{}.",
        signing_input(&json!({"alg":"none","kid":"k1","typ":"JWT"}), claims)
    )
}

/// An HS256 JWT keyed with `secret`: what a provider-confusion attack
/// would send, using the client secret as the HMAC key.
pub fn hs256(secret: &str, claims: &Value) -> String {
    let input = signing_input(&json!({"alg":"HS256","kid":"k1","typ":"JWT"}), claims);
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, secret.as_bytes());
    let tag = aws_lc_rs::hmac::sign(&key, input.as_bytes());
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[derive(Default)]
struct IdpState {
    issuer: String,
    published: Mutex<Vec<&'static TestKey>>,
    /// Code to (ID token, PKCE challenge).
    codes: Mutex<HashMap<String, (String, String)>>,
}

#[derive(Clone)]
pub struct Idp {
    pub issuer: String,
    state: Arc<IdpState>,
}

impl Idp {
    /// Starts the provider with `k1` published.
    pub async fn start() -> Idp {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");
        let state = Arc::new(IdpState {
            issuer: issuer.clone(),
            published: Mutex::new(vec![&keys()[0]]),
            ..Default::default()
        });
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/jwks", get(jwks))
            .route("/token", post(token))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Idp { issuer, state }
    }

    /// Replaces the published keys.
    pub fn publish(&self, keys: &[&'static TestKey]) {
        *self.state.published.lock().unwrap() = keys.to_vec();
    }

    /// Makes the token endpoint answer `code` with `id_token`, if the PKCE
    /// verifier hashes to `challenge`.
    pub fn grant(&self, code: &str, id_token: String, challenge: &str) {
        self.state
            .codes
            .lock()
            .unwrap()
            .insert(code.to_string(), (id_token, challenge.to_string()));
    }

    /// Claims of a good ID token for `email`.
    pub fn claims(&self, nonce: &str, email: &str) -> Value {
        json!({"iss":self.issuer,"aud":CLIENT_ID,"azp":CLIENT_ID,
               "sub":"10769150350006150715113082367",
               "iat":now(),"exp":now() + 3600,"nonce":nonce,"email":email,
               "email_verified":true})
    }
}

async fn discovery(State(s): State<Arc<IdpState>>) -> Json<Value> {
    let i = &s.issuer;
    Json(json!({"issuer":i,
                "authorization_endpoint":format!("{i}/authorize"),
                "token_endpoint":format!("{i}/token"),"jwks_uri":format!("{i}/jwks"),
                "id_token_signing_alg_values_supported":["RS256"]}))
}

async fn jwks(State(s): State<Arc<IdpState>>) -> Json<Value> {
    let keys: Vec<Value> = s
        .published
        .lock()
        .unwrap()
        .iter()
        .map(|k| k.jwk())
        .collect();
    Json(json!({ "keys": keys }))
}

async fn token(State(s): State<Arc<IdpState>>, Form(f): Form<HashMap<String, String>>) -> Response {
    let refuse = |why: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_grant","error_description":why})),
        )
            .into_response()
    };
    let field = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
    if field("grant_type") != "authorization_code" {
        return refuse("grant_type");
    }
    if field("client_id") != CLIENT_ID || field("client_secret") != CLIENT_SECRET {
        return refuse("client");
    }
    if !field("redirect_uri").ends_with("/api/oidc/callback") {
        return refuse("redirect_uri");
    }
    let Some((id_token, challenge)) = s.codes.lock().unwrap().get(field("code")).cloned() else {
        return refuse("code");
    };
    use sha2::Digest;
    let digest = sha2::Sha256::digest(field("code_verifier").as_bytes());
    if URL_SAFE_NO_PAD.encode(digest) != challenge {
        return refuse("code_verifier");
    }
    Json(
        json!({"access_token":"at","token_type":"Bearer","expires_in":3599,
                "scope":"openid email","id_token":id_token}),
    )
    .into_response()
}
