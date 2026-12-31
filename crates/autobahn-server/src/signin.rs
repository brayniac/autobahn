//! Web sign-in (AB-3948): the `serve --config` file, the email allowlist
//! and the server-side sessions. Ported from brayniac/bark `src/auth.rs`
//! and `src/config.rs`.
//!
//! A person signs in with the OpenID Connect provider ([`crate::oidc`]);
//! the server then looks up the verified email in `[[web.users]]` and, if
//! it is listed and its `actor` names an existing user's human actor, sets
//! an `HttpOnly`, `SameSite=Strict`, `Secure` cookie holding a random
//! 256-bit session id. When `[session] state_file` is set, active sessions
//! are persisted on disk (keyed by SHA-256 hash of the session id, with
//! wall-clock Unix-second expiry) so a restart keeps people signed in.
//! Without `state_file`, sessions live only in memory and a restart logs
//! everyone out.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{ErrorKind, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The session cookie's name with `cookie_secure` on. The `__Host-`
/// prefix makes a browser refuse it unless it is `Secure`, has `Path=/`
/// and no `Domain`, so a sibling subdomain or a plain-HTTP page cannot set
/// or shadow it.
pub const COOKIE: &str = "__Host-autobahn_session";
/// The session cookie's name with `cookie_secure` off (loopback only),
/// where a prefixed name would be refused by the browser.
pub const COOKIE_INSECURE: &str = "autobahn_session";

const MAX_SESSIONS: usize = 1024;
const STATE_VERSION: u32 = 1;
/// Largest state file the server reads; 1,024 sessions take well under
/// 1 MiB with typical handles and emails.
const MAX_STATE_FILE_BYTES: u64 = 1024 * 1024;

// ---- The `serve --config` file ---------------------------------------------

/// The TOML file `serve --config` reads. Present, it turns web sign-in on;
/// absent, the server behaves as before (the sign-in routes stay unrouted
/// and the inbox answers with a pasted answer token).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The origin the browser loads the UI from, e.g.
    /// `https://autobahn.example.test`. The OAuth redirect URI is built
    /// from it (`<public_origin>/api/oidc/callback`), and a
    /// cookie-authenticated write whose `Origin` header differs is refused.
    /// `Secure` cookies need HTTPS here; the front end terminates TLS, not
    /// this server.
    pub public_origin: String,
    /// Whether the session cookie carries `Secure`. Leave it on behind
    /// HTTPS; turn it off only to try the flow over plain HTTP on
    /// localhost.
    #[serde(default = "default_true")]
    pub cookie_secure: bool,
    pub oidc: OidcConfig,
    #[serde(default)]
    pub session: SessionConfig,
    pub web: WebConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    /// The provider's issuer, e.g. `https://accounts.google.com`. Its
    /// discovery document is `<issuer>/.well-known/openid-configuration`.
    pub issuer: String,
    /// The OAuth client id registered with the provider.
    pub client_id: String,
    /// A file holding the client secret and nothing else (surrounding
    /// whitespace is ignored). Owned by the user `serve` runs as
    /// (`autobahn` in the package), mode 0600, outside any repository;
    /// refused if group or others have any permission on it.
    pub client_secret_file: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionConfig {
    /// How long a sign-in lasts. Lowering it shortens saved sessions at
    /// the next start.
    #[serde(default = "default_ttl_hours")]
    pub ttl_hours: u64,
    /// The file that keeps sessions across restarts (mode 0600): for each
    /// session, the SHA-256 hash of its id, the actor handle, the email
    /// and the expiry. When omitted, sessions live only in memory.
    #[serde(default)]
    pub state_file: Option<PathBuf>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            ttl_hours: default_ttl_hours(),
            state_file: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    pub users: Vec<WebUser>,
}

/// One allowlist entry: who may sign in, and as whom.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebUser {
    /// The email address the provider reports for this person. Matched
    /// without regard to ASCII case; unique across entries.
    pub email: String,
    /// The handle of the user whose human actor answers for this person,
    /// e.g. `alice`. Two emails may name the same actor. The user must
    /// exist on the server; sign-in checks that at the callback.
    pub actor: String,
}

fn default_true() -> bool {
    true
}

/// A week, like bark's.
fn default_ttl_hours() -> u64 {
    24 * 7
}

impl Config {
    /// The session lifetime. `validate` has checked that it fits.
    pub fn ttl(&self) -> Duration {
        Duration::from_secs(self.session.ttl_hours.saturating_mul(3600))
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.web.users.is_empty() {
            bail!("no [[web.users]]: nobody could sign in");
        }
        let mut emails: Vec<String> = self
            .web
            .users
            .iter()
            .map(|u| u.email.to_ascii_lowercase())
            .collect();
        emails.sort_unstable();
        if emails.windows(2).any(|w| w[0] == w[1]) {
            bail!("two [[web.users]] share an email");
        }
        for user in &self.web.users {
            if user.actor.is_empty() {
                bail!("a [[web.users]] entry has an empty actor");
            }
            if user.email.matches('@').count() != 1
                || user.email.starts_with('@')
                || user.email.ends_with('@')
                || user
                    .email
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                bail!(
                    "web.users actor {:?}: email {:?} is not an email address",
                    user.actor,
                    user.email
                );
            }
        }
        let origin = reqwest::Url::parse(&self.public_origin)
            .with_context(|| format!("public_origin {:?} is not a URL", self.public_origin))?;
        if !matches!(origin.scheme(), "https" | "http") {
            bail!("public_origin must be an http(s) origin");
        }
        // An Origin header is the serialized origin: scheme, lower-case
        // host and a port only when not the default, with no path and no
        // trailing '/'. Anything else would never match one.
        let serialized = origin.origin().ascii_serialization();
        if serialized != self.public_origin {
            bail!(
                "public_origin must be an origin as a browser sends it, {serialized:?}: \
                 no path or trailing '/', a lower-case host, no default port"
            );
        }
        let loopback = is_loopback(&origin);
        if origin.scheme() != "https" && !loopback {
            bail!("public_origin must be https unless its host is loopback");
        }
        if !self.cookie_secure && !loopback {
            bail!("cookie_secure = false is allowed only for a loopback public_origin");
        }
        let issuer = reqwest::Url::parse(&self.oidc.issuer)
            .map_err(|_| anyhow::anyhow!("oidc.issuer must be an http(s) URL"))?;
        if !matches!(issuer.scheme(), "https" | "http") {
            bail!("oidc.issuer must be an http(s) URL");
        }
        if issuer.scheme() != "https" && !is_loopback(&issuer) {
            bail!("oidc.issuer must be https unless its host is loopback");
        }
        if self.oidc.issuer.ends_with('/') {
            bail!("oidc.issuer must not end in '/' (the ID token's iss never does)");
        }
        if self.oidc.client_id.is_empty() {
            bail!("oidc.client_id is empty");
        }
        if self.session.ttl_hours == 0 {
            bail!("session.ttl_hours must be at least 1");
        }
        // Seconds since the epoch plus the lifetime must fit too.
        if self
            .session
            .ttl_hours
            .checked_mul(3600)
            .and_then(|secs| secs.checked_add(now_unix_secs()))
            .is_none()
        {
            bail!("session.ttl_hours is too large");
        }
        if let Some(path) = &self.session.state_file {
            if path.file_name().is_none() {
                bail!("session.state_file must name a file");
            }
            let state = std::path::absolute(path)?;
            let secret = std::path::absolute(&self.oidc.client_secret_file)?;
            if state == secret {
                bail!("session.state_file and oidc.client_secret_file are the same file");
            }
        }
        Ok(())
    }

    /// Where the provider sends the browser back after sign-in. It must be
    /// registered with the provider exactly as written here.
    pub fn redirect_uri(&self) -> String {
        format!("{}/api/oidc/callback", self.public_origin)
    }
}

/// Whether `url`'s host is `localhost` or a loopback address.
pub(crate) fn is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|a| a.is_loopback())
}

/// Reads the OIDC client secret file. Surrounding whitespace is trimmed;
/// an empty file, whitespace inside the value, or a file that group or
/// others may access is refused. The value itself never appears in an
/// error.
pub fn read_client_secret(path: &Path) -> anyhow::Result<String> {
    // One open: the mode is checked on the handle the value is read from,
    // so the file cannot be swapped between the check and the read.
    let mut file =
        std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file
            .metadata()
            .with_context(|| format!("reading {}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} is open to group or others (mode {:o}); make it 0600",
                path.display(),
                mode & 0o777
            );
        }
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .with_context(|| format!("reading {}", path.display()))?;
    let value = text.trim();
    if value.is_empty() {
        bail!("{} is empty", path.display());
    }
    if value.chars().any(char::is_whitespace) {
        bail!("{} must hold one value", path.display());
    }
    Ok(value.to_string())
}

// ---- Sessions ---------------------------------------------------------------

/// The allowlist and session store, with the OIDC provider and the cookie
/// settings: everything web sign-in adds to the router.
pub struct WebAuth {
    pub provider: crate::oidc::Provider,
    /// An `Arc` of its own so `serve` can run the periodic sweep on it.
    pub sessions: Arc<Sessions>,
    pub public_origin: String,
    pub cookie_secure: bool,
}

impl WebAuth {
    /// Builds the provider and loads the saved sessions. `client_secret`
    /// comes from [`read_client_secret`].
    pub fn new(config: &Config, client_secret: String) -> anyhow::Result<Self> {
        Ok(WebAuth {
            provider: crate::oidc::Provider::new(
                &config.oidc.issuer,
                &config.oidc.client_id,
                client_secret,
                config.redirect_uri(),
            )?,
            sessions: Arc::new(Sessions::new(
                &config.web.users,
                config.ttl(),
                config.session.state_file.clone(),
            )),
            public_origin: config.public_origin.clone(),
            cookie_secure: config.cookie_secure,
        })
    }

    /// The session cookie's name: [`COOKIE`], or [`COOKIE_INSECURE`] with
    /// `cookie_secure` off.
    pub fn session_cookie_name(&self) -> &'static str {
        if self.cookie_secure {
            COOKIE
        } else {
            COOKIE_INSECURE
        }
    }

    /// The session id in the request's `Cookie` headers, if any.
    pub fn session_id<'a>(&self, headers: &'a axum::http::HeaderMap) -> Option<&'a str> {
        headers
            .get_all(axum::http::header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|h| cookie_from_header(h, self.session_cookie_name()))
    }

    /// Whether the request's `Origin` header is `public_origin`. A write
    /// that carries the session cookie must pass: the `SameSite=Strict`
    /// cookie already keeps a cross-site page from sending the session, so
    /// this is a second fence, as in bark.
    pub fn same_origin(&self, headers: &axum::http::HeaderMap) -> bool {
        headers
            .get(axum::http::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            == Some(self.public_origin.as_str())
    }
}

pub struct Sessions {
    /// Lowercased email to actor handle.
    actors_by_email: HashMap<String, String>,
    ttl: Duration,
    state_file: Option<PathBuf>,
    /// Keyed by lowercase hex SHA-256 of the raw session cookie value.
    sessions: Mutex<HashMap<String, Session>>,
    /// Serializes disk writes with the map mutations that produce them so
    /// concurrent sign-ins/logouts cannot overwrite a newer snapshot with
    /// an older one. Always acquired before `sessions` when both are taken.
    write_lock: Mutex<()>,
    /// `sessions` has changes the file lacks: the last write failed, or
    /// loading changed something. Changed only while `write_lock` is held.
    unsaved: AtomicBool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Session {
    /// The actor handle the email is mapped to.
    actor: String,
    /// The lowercased email that signed in. On load the session is kept
    /// only if `[[web.users]]` still maps this email to `actor`.
    email: String,
    /// Wall-clock expiry in seconds since the Unix epoch.
    expires: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredState {
    version: u32,
    sessions: BTreeMap<String, Session>,
}

impl Sessions {
    pub fn new(users: &[WebUser], ttl: Duration, state_file: Option<PathBuf>) -> Self {
        let actors_by_email: HashMap<String, String> = users
            .iter()
            .map(|u| (u.email.to_ascii_lowercase(), u.actor.clone()))
            .collect();
        let (sessions, changed) = match &state_file {
            Some(path) => {
                // Left behind if the server was killed during a write.
                let _ = std::fs::remove_file(temp_path(path));
                load_state_file(path, &actors_by_email, ttl)
            }
            None => (HashMap::new(), false),
        };
        let store = Self {
            actors_by_email,
            ttl,
            state_file,
            sessions: Mutex::new(sessions),
            write_lock: Mutex::new(()),
            unsaved: AtomicBool::new(changed),
        };
        store.sweep();
        store
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// The actor handle listed for a verified email, matched without
    /// regard to ASCII case.
    pub fn actor_for_email(&self, email: &str) -> Option<&str> {
        self.actors_by_email
            .get(&email.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// The actor handle a session id belongs to, if the session exists and
    /// has not expired. An expired session stays in the map until `sweep`
    /// or the next sign-in.
    pub fn actor_for(&self, id: &str) -> Option<String> {
        let hash = hash_session_id(id);
        let sessions = self.sessions.lock().unwrap();
        sessions
            .get(&hash)
            .filter(|s| s.expires > now_unix_secs())
            .map(|s| s.actor.clone())
    }

    /// Removes expired sessions, and writes the state file if that removed
    /// any or if the last write failed. Blocks on disk I/O.
    pub fn sweep(&self) {
        let now = now_unix_secs();
        let _write = self.write_lock.lock().unwrap();
        let snapshot = {
            let mut sessions = self.sessions.lock().unwrap();
            let before = sessions.len();
            sessions.retain(|_, s| s.expires > now);
            let changed = sessions.len() < before || self.unsaved.load(Ordering::Relaxed);
            (changed && self.state_file.is_some()).then(|| sessions.clone())
        };
        if let Some(snapshot) = snapshot {
            self.persist_snapshot(&snapshot);
        }
    }

    /// Runs `sweep` every `every`, forever.
    pub async fn sweep_periodically(self: Arc<Self>, every: Duration) {
        let mut interval = tokio::time::interval(every);
        loop {
            interval.tick().await;
            let sessions = self.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || sessions.sweep()).await {
                tracing::error!(error = %e, "session sweep failed");
            }
        }
    }

    /// Ends a session. Blocks on disk I/O.
    pub fn logout(&self, id: &str) {
        let hash = hash_session_id(id);
        let _write = self.write_lock.lock().unwrap();
        let snapshot = {
            let mut sessions = self.sessions.lock().unwrap();
            if sessions.remove(&hash).is_some() {
                self.state_file.is_some().then(|| sessions.clone())
            } else {
                None
            }
        };
        if let Some(snapshot) = snapshot {
            self.persist_snapshot(&snapshot);
        }
    }

    /// Starts a session for the actor handle `actor`, signed in with
    /// `email`, and returns its id. Blocks on disk I/O.
    pub fn create_session(&self, actor: &str, email: &str) -> String {
        let id = random_hex();
        let hash = hash_session_id(&id);
        let now = now_unix_secs();
        let _write = self.write_lock.lock().unwrap();
        let snapshot = {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.retain(|_, s| s.expires > now);
            if sessions.len() >= MAX_SESSIONS
                && let Some(oldest) = sessions
                    .iter()
                    .min_by_key(|(_, s)| s.expires)
                    .map(|(k, _)| k.clone())
            {
                sessions.remove(&oldest);
            }
            sessions.insert(
                hash,
                Session {
                    actor: actor.to_string(),
                    email: email.to_ascii_lowercase(),
                    expires: now.saturating_add(self.ttl.as_secs()),
                },
            );
            self.state_file.is_some().then(|| sessions.clone())
        };
        if let Some(snapshot) = snapshot {
            self.persist_snapshot(&snapshot);
        }
        id
    }

    /// The caller holds `write_lock`.
    fn persist_snapshot(&self, snapshot: &HashMap<String, Session>) {
        let Some(path) = &self.state_file else {
            return;
        };
        let result = write_state_file(path, snapshot);
        self.unsaved.store(result.is_err(), Ordering::Relaxed);
        if let Err(e) = result {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "could not write session state file"
            );
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hash_session_id(id: &str) -> String {
    hex::encode(Sha256::digest(id.as_bytes()))
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reads the state file as it is; `None` when there is no file. The error
/// says what is wrong without any of the file's contents.
fn read_state_file(path: &Path) -> Result<Option<StoredState>, String> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot be opened ({:?})", e.kind())),
    };
    let mut buf = Vec::new();
    file.take(MAX_STATE_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot be read ({:?})", e.kind()))?;
    if buf.len() as u64 > MAX_STATE_FILE_BYTES {
        return Err("is too large".into());
    }
    // The serde_json error is left out, because it can quote offending keys
    // or values from the file.
    let state: StoredState = serde_json::from_slice(&buf).map_err(|_| "is corrupt")?;
    if state.version != STATE_VERSION {
        return Err("has an unsupported version".into());
    }
    Ok(Some(state))
}

/// Loads sessions from `path`. Drops expired entries, malformed hashes,
/// entries whose email `actors_by_email` does not map to their actor, and
/// the entries closest to expiry above `MAX_SESSIONS`. Shortens an expiry
/// later than `ttl` from now to that. Returns `(sessions, changed)`, where
/// `changed` says the result differs from a valid file. A missing file
/// returns empty silently; an unreadable or corrupt one logs a warning
/// without any file contents and returns empty.
fn load_state_file(
    path: &Path,
    actors_by_email: &HashMap<String, String>,
    ttl: Duration,
) -> (HashMap<String, Session>, bool) {
    let state = match read_state_file(path) {
        Ok(Some(state)) => state,
        Ok(None) => return (HashMap::new(), false),
        Err(problem) => {
            tracing::warn!(
                path = %path.display(),
                problem,
                "could not load the session state file; starting with no sessions"
            );
            return (HashMap::new(), false);
        }
    };

    let now = now_unix_secs();
    let latest = now.saturating_add(ttl.as_secs());
    let total = state.sessions.len();
    let mut shortened = false;
    let mut sessions: HashMap<String, Session> = state
        .sessions
        .into_iter()
        .filter(|(hash, s)| {
            is_sha256_hex(hash)
                && s.expires > now
                && actors_by_email.get(&s.email) == Some(&s.actor)
        })
        .map(|(hash, mut s)| {
            if s.expires > latest {
                s.expires = latest;
                shortened = true;
            }
            (hash, s)
        })
        .collect();
    if sessions.len() > MAX_SESSIONS {
        let mut by_expiry: Vec<(String, u64)> = sessions
            .iter()
            .map(|(k, s)| (k.clone(), s.expires))
            .collect();
        by_expiry.sort_unstable_by_key(|(_, exp)| *exp);
        let to_drop = sessions.len() - MAX_SESSIONS;
        for (k, _) in by_expiry.into_iter().take(to_drop) {
            sessions.remove(&k);
        }
    }
    let changed = shortened || sessions.len() < total;
    (sessions, changed)
}

/// The temp file for an atomic write of `path`: `.<file name>.tmp` beside
/// it.
fn temp_path(path: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or("sessions".as_ref()));
    name.push(".tmp");
    path.with_file_name(name)
}

/// Atomically writes `sessions` to `path` with mode 0600. Callers must not
/// run concurrently for one `path`: they share the temp file.
fn write_state_file(path: &Path, sessions: &HashMap<String, Session>) -> std::io::Result<()> {
    let state = StoredState {
        version: STATE_VERSION,
        sessions: sessions
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    let mut bytes = serde_json::to_vec(&state).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    let tmp = temp_path(path);
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        // Whatever the umask made it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    // The rename is durable only after the directory is synced; a lost
    // session file after a crash costs sign-ins, not data, so a failure
    // here is ignored like one in the rename's own durability.
    if result.is_ok()
        && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    result
}

/// 32 random bytes, hex-encoded.
pub fn random_hex() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

/// Finds a cookie's value in a `Cookie` header.
pub fn cookie_from_header<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        (k == name && !v.is_empty()).then_some(v)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(actor: &str, email: &str) -> WebUser {
        WebUser {
            actor: actor.into(),
            email: email.into(),
        }
    }

    fn sessions() -> Sessions {
        Sessions::new(
            &[user("alice", "Alice@Example.test")],
            Duration::from_secs(3600),
            None,
        )
    }

    #[test]
    fn email_lookup_ignores_case() {
        let s = sessions();
        assert_eq!(s.actor_for_email("alice@example.test"), Some("alice"));
        assert_eq!(s.actor_for_email("ALICE@EXAMPLE.TEST"), Some("alice"));
        assert_eq!(s.actor_for_email("bob@example.test"), None);
    }

    #[test]
    fn session_round_trip() {
        let s = sessions();
        let id = s.create_session("alice", "alice@example.test");
        assert_eq!(id.len(), 64);
        assert_eq!(s.actor_for(&id).as_deref(), Some("alice"));
        s.logout(&id);
        assert_eq!(s.actor_for(&id), None);
    }

    #[test]
    fn expired_session_is_gone() {
        let s = Sessions::new(&[], Duration::from_secs(0), None);
        let id = s.create_session("alice", "alice@example.test");
        assert_eq!(s.actor_for(&id), None);
    }

    #[test]
    fn cookie_parsing() {
        assert_eq!(
            cookie_from_header("a=b; autobahn_session=abc; c=d", COOKIE_INSECURE),
            Some("abc")
        );
        assert_eq!(
            cookie_from_header("autobahn_session=", COOKIE_INSECURE),
            None
        );
        assert_eq!(
            cookie_from_header("xautobahn_session=abc", COOKIE_INSECURE),
            None
        );
        // The prefixed name is a different cookie.
        assert_eq!(cookie_from_header("autobahn_session=abc", COOKIE), None);
        assert_eq!(
            cookie_from_header("__Host-autobahn_session=abc", COOKIE),
            Some("abc")
        );
    }

    #[test]
    fn session_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let users = [user("alice", "alice@example.test")];

        let id = {
            let s = Sessions::new(&users, Duration::from_secs(3600), Some(path.clone()));
            s.create_session("alice", "alice@example.test")
        };

        let reloaded = Sessions::new(&users, Duration::from_secs(3600), Some(path));
        assert_eq!(reloaded.actor_for(&id).as_deref(), Some("alice"));
    }

    #[test]
    fn logout_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let users = [
            user("alice", "alice@example.test"),
            user("bob", "bob@example.test"),
        ];

        let (alice_id, bob_id) = {
            let s = Sessions::new(&users, Duration::from_secs(3600), Some(path.clone()));
            let alice_id = s.create_session("alice", "alice@example.test");
            let bob_id = s.create_session("bob", "bob@example.test");
            s.logout(&alice_id);
            (alice_id, bob_id)
        };

        let reloaded = Sessions::new(&users, Duration::from_secs(3600), Some(path));
        assert_eq!(reloaded.actor_for(&alice_id), None);
        assert_eq!(reloaded.actor_for(&bob_id).as_deref(), Some("bob"));
    }

    #[test]
    fn expired_and_removed_user_sessions_are_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let now = now_unix_secs();

        let alice_valid = random_hex();
        let alice_expired = random_hex();
        let bob_removed = random_hex();

        let mut sessions = HashMap::new();
        let entry = |actor: &str, email: &str, expires| Session {
            actor: actor.into(),
            email: email.into(),
            expires,
        };
        sessions.insert(
            hash_session_id(&alice_valid),
            entry("alice", "alice@example.test", now + 3600),
        );
        sessions.insert(
            hash_session_id(&alice_expired),
            entry("alice", "alice@example.test", now.saturating_sub(60)),
        );
        sessions.insert(
            hash_session_id(&bob_removed),
            entry("bob", "bob@example.test", now + 3600),
        );
        write_state_file(&path, &sessions).unwrap();

        let only_alice = [user("alice", "alice@example.test")];
        let reloaded = Sessions::new(&only_alice, Duration::from_secs(3600), Some(path.clone()));

        // Dropped eagerly on load, not merely hidden lazily.
        assert_eq!(reloaded.sessions.lock().unwrap().len(), 1);
        assert_eq!(reloaded.actor_for(&alice_valid).as_deref(), Some("alice"));
        assert_eq!(reloaded.actor_for(&alice_expired), None);
        assert_eq!(reloaded.actor_for(&bob_removed), None);

        // Even if bob is re-added later, the pruned file no longer holds
        // bob's old session.
        let both = [
            user("alice", "alice@example.test"),
            user("bob", "bob@example.test"),
        ];
        let reloaded_again = Sessions::new(&both, Duration::from_secs(3600), Some(path));
        assert_eq!(reloaded_again.actor_for(&bob_removed), None);
        assert_eq!(
            reloaded_again.actor_for(&alice_valid).as_deref(),
            Some("alice")
        );
    }

    #[test]
    fn changed_email_or_actor_drops_the_session_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let ttl = Duration::from_secs(3600);
        let load = |u: WebUser| Sessions::new(&[u], ttl, Some(path.clone()));

        let id =
            load(user("alice", "alice@example.test")).create_session("alice", "Alice@Example.test");
        // The same email under another actor is checked on a copy of the
        // file.
        let copy = dir.path().join("copy");
        std::fs::copy(&path, &copy).unwrap();
        let renamed = Sessions::new(&[user("alicia", "alice@example.test")], ttl, Some(copy));
        assert_eq!(renamed.actor_for(&id), None);

        // A change of case only is the same address.
        let s = load(user("alice", "ALICE@example.test"));
        assert_eq!(s.actor_for(&id).as_deref(), Some("alice"));

        let s = load(user("alice", "new@example.test"));
        assert_eq!(s.actor_for(&id), None);
        // The entry is gone from the file too.
        let s = load(user("alice", "alice@example.test"));
        assert_eq!(s.actor_for(&id), None);
    }

    #[test]
    fn state_file_holds_no_raw_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let users = [user("alice", "alice@example.test")];

        let s = Sessions::new(&users, Duration::from_secs(3600), Some(path.clone()));
        let id = s.create_session("alice", "alice@example.test");
        let hash = hash_session_id(&id);

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            !contents
                .to_ascii_lowercase()
                .contains(&id.to_ascii_lowercase()),
            "raw session id appeared in state file"
        );
        assert!(
            contents.contains(&hash),
            "hashed session id missing from state file"
        );
        // The stored hash cannot be replayed as a session cookie.
        assert_eq!(s.actor_for(&hash), None);
    }

    #[cfg(unix)]
    #[test]
    fn state_file_has_mode_0600_and_no_temp_file_stays() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let users = [user("alice", "alice@example.test")];

        let s = Sessions::new(&users, Duration::from_secs(3600), Some(path.clone()));
        let id = s.create_session("alice", "alice@example.test");

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected mode 0600, got {mode:o}");

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "temp files left behind: {entries:?}");

        s.logout(&id);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected mode 0600 after logout, got {mode:o}");
    }

    #[test]
    fn corrupt_state_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let users = [user("alice", "alice@example.test")];

        // A missing file starts empty.
        let missing = dir.path().join("does-not-exist");
        let s = Sessions::new(&users, Duration::from_secs(3600), Some(missing));
        assert!(s.sessions.lock().unwrap().is_empty());

        for (name, bytes) in [
            ("raw-garbage", b"not json at all".as_slice()),
            (
                "unknown-field",
                br#"{"version":1,"extra":123,"sessions":{}}"#,
            ),
            (
                "wrong-version",
                br#"{"version":99,"sessions":{}}"#.as_slice(),
            ),
            ("invalid-utf8", b"\xff\xfe"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let s = Sessions::new(&users, Duration::from_secs(3600), Some(path));
            assert!(s.sessions.lock().unwrap().is_empty(), "{name}");
        }

        // An unreadable path (a directory) also starts empty.
        let subdir = dir.path().join("is-a-dir");
        std::fs::create_dir(&subdir).unwrap();
        let s = Sessions::new(&users, Duration::from_secs(3600), Some(subdir));
        assert!(s.sessions.lock().unwrap().is_empty());
    }

    /// The state file's directory does not exist, so every write fails.
    /// Once it exists, `sweep` writes what the failed writes did not.
    #[test]
    fn failed_write_does_not_fail_login_or_logout_and_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("missing");
        let path = parent.join("sessions");
        let users = [user("alice", "alice@example.test")];
        let ttl = Duration::from_secs(3600);

        let s = Sessions::new(&users, ttl, Some(path.clone()));
        let kept = s.create_session("alice", "alice@example.test");
        let ended = s.create_session("alice", "alice@example.test");
        assert_eq!(s.actor_for(&kept).as_deref(), Some("alice"));
        s.logout(&ended);
        assert_eq!(s.actor_for(&ended), None);

        std::fs::create_dir(&parent).unwrap();
        s.sweep();
        let reloaded = Sessions::new(&users, ttl, Some(path.clone()));
        assert_eq!(reloaded.actor_for(&kept).as_deref(), Some("alice"));
        assert_eq!(reloaded.actor_for(&ended), None);
    }

    #[test]
    fn lowered_ttl_shortens_saved_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let users = [user("alice", "alice@example.test")];
        let week = Duration::from_secs(7 * 24 * 3600);
        let hour = Duration::from_secs(3600);

        let id = Sessions::new(&users, week, Some(path.clone()))
            .create_session("alice", "alice@example.test");
        Sessions::new(&users, hour, Some(path.clone()));
        // Loaded with the long lifetime again: the file holds the short
        // expiry.
        let s = Sessions::new(&users, week, Some(path));
        assert_eq!(s.actor_for(&id).as_deref(), Some("alice"));
        let expires = s.sessions.lock().unwrap()[&hash_session_id(&id)].expires;
        assert!(expires <= now_unix_secs() + hour.as_secs());
    }

    #[test]
    fn eviction_respects_cap_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let users = [user("alice", "alice@example.test")];
        let now = now_unix_secs();

        // Seed MAX_SESSIONS entries with distinct expiry times; oldest_id
        // is closest to expiry.
        let oldest_id = random_hex();
        let kept_id = random_hex();
        let mut seeded = HashMap::new();
        let entry = |expires| Session {
            actor: "alice".into(),
            email: "alice@example.test".into(),
            expires,
        };
        seeded.insert(hash_session_id(&oldest_id), entry(now + 100));
        seeded.insert(hash_session_id(&kept_id), entry(now + 5000));
        for i in 2..MAX_SESSIONS {
            seeded.insert(
                hash_session_id(&format!("seed-{i}")),
                entry(now + 200 + i as u64),
            );
        }
        write_state_file(&path, &seeded).unwrap();

        let s = Sessions::new(&users, Duration::from_secs(3600), Some(path.clone()));
        assert_eq!(s.sessions.lock().unwrap().len(), MAX_SESSIONS);

        let newest_id = s.create_session("alice", "alice@example.test");
        assert_eq!(s.sessions.lock().unwrap().len(), MAX_SESSIONS);
        assert_eq!(s.actor_for(&oldest_id), None);
        assert_eq!(s.actor_for(&kept_id).as_deref(), Some("alice"));
        assert_eq!(s.actor_for(&newest_id).as_deref(), Some("alice"));

        // Eviction was persisted to disk.
        let reloaded = Sessions::new(&users, Duration::from_secs(3600), Some(path));
        assert_eq!(reloaded.actor_for(&oldest_id), None);
        assert_eq!(reloaded.actor_for(&kept_id).as_deref(), Some("alice"));
        assert_eq!(reloaded.actor_for(&newest_id).as_deref(), Some("alice"));
    }

    #[test]
    fn sweep_removes_an_expired_session_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions");
        let users = [user("alice", "alice@example.test")];
        let s = Sessions::new(&users, Duration::ZERO, Some(path.clone()));
        let id = s.create_session("alice", "alice@example.test");
        let hash = hash_session_id(&id);
        assert!(std::fs::read_to_string(&path).unwrap().contains(&hash));
        assert_eq!(s.actor_for(&id), None);
        s.sweep();
        assert!(
            !std::fs::read_to_string(&path).unwrap().contains(&hash),
            "expired session was not removed from state file by sweep"
        );
    }

    fn config(extra: &str) -> anyhow::Result<Config> {
        let text = format!(
            r#"
public_origin = "https://autobahn.example.test"
[oidc]
issuer = "https://accounts.google.com"
client_id = "client"
client_secret_file = "/etc/autobahn/oidc-client-secret"
{extra}
[[web.users]]
email = "owner@example.test"
actor = "alice"
"#
        );
        let config: Config = toml::from_str(&text)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn config_defaults_and_validation() {
        let c = config("").unwrap();
        assert!(c.cookie_secure);
        assert_eq!(c.session.ttl_hours, 24 * 7);
        assert_eq!(c.session.state_file, None);
        assert_eq!(
            c.redirect_uri(),
            "https://autobahn.example.test/api/oidc/callback"
        );

        let c = config("[session]\nttl_hours = 1\nstate_file = \"/var/lib/autobahn/sessions\"\n")
            .unwrap();
        assert_eq!(c.session.ttl_hours, 1);
        assert!(c.session.state_file.is_some());

        for (extra, want) in [
            ("[session]\nttl_hours = 0\n", "ttl_hours"),
            (
                "[[web.users]]\nemail = \"owner@example.test\"\nactor = \"bob\"\n",
                "share an email",
            ),
            (
                "[[web.users]]\nemail = \"not-an-email\"\nactor = \"bob\"\n",
                "not an email",
            ),
        ] {
            let e = config(extra).unwrap_err().to_string();
            assert!(e.contains(want), "{extra}: {e}");
        }

        // Emails match without case, so two entries differing in case clash.
        let e = config("[[web.users]]\nemail = \"OWNER@example.test\"\nactor = \"bob\"\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("share an email"), "{e}");

        // Two emails may share an actor.
        config("[[web.users]]\nemail = \"owner2@example.test\"\nactor = \"alice\"\n").unwrap();

        for (toml, want) in [
            (
                r#"
public_origin = "https://autobahn.example.test/"
[oidc]
issuer = "https://accounts.google.com"
client_id = "client"
client_secret_file = "/x"
[[web.users]]
email = "a@example.test"
actor = "alice"
"#,
                "as a browser sends it",
            ),
            (
                r#"
public_origin = "https://autobahn.example.test"
[oidc]
issuer = "accounts.google.com"
client_id = "client"
client_secret_file = "/x"
[[web.users]]
email = "a@example.test"
actor = "alice"
"#,
                "oidc.issuer must be an http(s) URL",
            ),
            (
                r#"
public_origin = "https://autobahn.example.test"
web = { users = [] }
[oidc]
issuer = "https://accounts.google.com"
client_id = "client"
client_secret_file = "/x"
"#,
                "no [[web.users]]",
            ),
        ] {
            let config: Config = toml::from_str(toml).unwrap();
            let e = config.validate().unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
        }
    }

    /// A config with `public_origin`, `issuer` and extra top-level keys.
    fn origin_config(origin: &str, issuer: &str, top: &str) -> anyhow::Result<Config> {
        let text = format!(
            r#"
public_origin = "{origin}"
{top}
[oidc]
issuer = "{issuer}"
client_id = "client"
client_secret_file = "/x"
[[web.users]]
email = "a@example.test"
actor = "alice"
"#
        );
        let config: Config = toml::from_str(&text)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn public_origin_must_be_a_serialized_origin() {
        let issuer = "https://accounts.google.com";
        for ok in [
            "https://autobahn.example.test",
            "https://autobahn.example.test:8443",
            "http://127.0.0.1:7400",
            "http://localhost:7400",
            "http://[::1]:7400",
        ] {
            origin_config(ok, issuer, "").unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, want) in [
            ("https://autobahn.example.test/", "as a browser sends it"),
            (
                "https://autobahn.example.test/inbox",
                "as a browser sends it",
            ),
            ("https://Autobahn.example.test", "as a browser sends it"),
            ("https://autobahn.example.test:443", "as a browser sends it"),
            ("http://127.0.0.1:80", "as a browser sends it"),
            ("ftp://autobahn.example.test", "http(s) origin"),
            ("autobahn.example.test", "not a URL"),
            ("http://autobahn.example.test", "must be https"),
            ("http://10.0.0.1:7400", "must be https"),
            ("http://localhost.evil.example.test", "must be https"),
            ("http://127.0.0.1.evil.example.test", "must be https"),
        ] {
            let e = origin_config(bad, issuer, "").unwrap_err().to_string();
            assert!(e.contains(want), "{bad}: {e}");
        }
    }

    #[test]
    fn issuer_must_be_https_off_loopback() {
        let origin = "https://autobahn.example.test";
        for ok in ["https://idp.example.test", "http://127.0.0.1:9"] {
            origin_config(origin, ok, "").unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, want) in [
            ("http://idp.example.test", "must be https"),
            ("http://localhost.evil.example.test", "must be https"),
            ("http://127.0.0.1.evil.example.test", "must be https"),
            ("ftp://idp.example.test", "http(s) URL"),
            ("idp.example.test", "http(s) URL"),
        ] {
            let e = origin_config(origin, bad, "").unwrap_err().to_string();
            assert!(e.contains(want), "{bad}: {e}");
        }
    }

    #[test]
    fn insecure_cookies_only_on_loopback() {
        let issuer = "https://accounts.google.com";
        let top = "cookie_secure = false";
        origin_config("http://127.0.0.1:7400", issuer, top).unwrap();
        origin_config("http://localhost:7400", issuer, top).unwrap();
        let e = origin_config("https://autobahn.example.test", issuer, top)
            .unwrap_err()
            .to_string();
        assert!(e.contains("cookie_secure = false"), "{e}");
    }

    #[test]
    fn an_overflowing_ttl_is_refused() {
        for hours in [i64::MAX as u64, u64::MAX / 3600 + 1, u64::MAX / 3600] {
            let e = config(&format!("[session]\nttl_hours = {hours}\n"))
                .unwrap_err()
                .to_string();
            assert!(e.contains("too large"), "{hours}: {e}");
        }
        // A century is fine.
        let c = config("[session]\nttl_hours = 876000\n").unwrap();
        assert_eq!(c.ttl(), Duration::from_secs(876_000 * 3600));
    }

    #[test]
    fn client_secret_file_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");

        // Missing.
        assert!(read_client_secret(&path).is_err());

        // Group/other access is refused, and the error never quotes the
        // value.
        std::fs::write(&path, "s3cr3t-SENTINEL\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            let e = read_client_secret(&path).unwrap_err().to_string();
            assert!(e.contains("group or others"), "{e}");
            assert!(!e.contains("SENTINEL"), "{e}");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(read_client_secret(&path).unwrap(), "s3cr3t-SENTINEL");

        // Empty, or more than one value.
        for bytes in ["", "  \n", "two values\n"] {
            std::fs::write(&path, bytes).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            assert!(read_client_secret(&path).is_err(), "{bytes:?}");
        }
    }
}
