//! Password authentication, session tokens, and login rate limiting.
//!
//! Ported from Go's `internal/serve/auth.go`. The module is deliberately
//! independent of the HTTP layer so it can be unit-tested directly:
//!
//! * [`AuthManager`] owns the password and the in-memory session token set.
//! * [`generate_password`] produces a human-readable 80-bit password.
//! * [`lan_addresses`] reports the machine's primary non-loopback IPv4
//!   address for the `tern serve` startup banner.
//!
//! Security properties:
//!
//! * Password verification compares fixed-size buffers with
//!   [`subtle::ConstantTimeEq`], so the comparison does not depend on the
//!   input length or on the position of the first differing byte.
//! * Session tokens are 32 random bytes, hex encoded (256 bits).
//! * Failed logins are rate limited per client with an exponentially growing
//!   lockout, capped at 15 minutes.
//! * Cookies are `HttpOnly`, `SameSite=Strict`, and `Secure` when the request
//!   arrived over TLS.

use std::collections::HashMap;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use http::header::{AUTHORIZATION, COOKIE, RETRY_AFTER, SET_COOKIE};
use http::{HeaderMap, HeaderValue};
use rand::RngCore;
use subtle::ConstantTimeEq;

/// Name of the browser cookie holding the session token.
pub const SESSION_COOKIE_NAME: &str = "tern_session";

/// Lifetime of a browser session token (24 hours).
pub const SESSION_TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Characters used by [`generate_password`]. Ambiguous glyphs are omitted so a
/// password can be read from a terminal and typed on a phone.
pub const PASSWORD_ALPHABET: &str = "abcdefghijkmnpqrstuvwxyz23456789";

/// Number of failed logins within [`LOGIN_WINDOW`] before lockout starts.
pub const LOGIN_MAX_FAILURES: u32 = 5;
/// Window in which failures are counted.
pub const LOGIN_WINDOW: Duration = Duration::from_secs(10 * 60);
/// First lockout duration after [`LOGIN_MAX_FAILURES`] failures.
pub const LOGIN_BASE_LOCKOUT: Duration = Duration::from_secs(30);
/// Upper bound for an exponential lockout.
pub const LOGIN_MAX_LOCKOUT: Duration = Duration::from_secs(15 * 60);

/// Padding length used for constant-time password comparisons.
///
/// Passwords longer than this are rejected. The limit is far above any sensible
/// password and keeps the comparison allocation-free.
const MAX_PASSWORD_BYTES: usize = 512;

/// Errors returned while issuing a token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    /// The random number source could not produce bytes.
    #[error("could not generate a session token")]
    TokenGeneration,
}

#[derive(Debug)]
struct LoginAttempt {
    failures: u32,
    window_start: Instant,
    blocked_until: Instant,
}

struct AuthState {
    password: String,
    enabled: bool,
    tokens: HashMap<String, Instant>,
    attempts: HashMap<String, LoginAttempt>,
}

impl std::fmt::Debug for AuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthState")
            .field("enabled", &self.enabled)
            .field("tokens", &self.tokens.len())
            .field("attempts", &self.attempts.len())
            .finish_non_exhaustive()
    }
}

/// Holds the optional password and the live browser session tokens.
///
/// The manager is safe for concurrent use; it is shared by the HTTP handlers
/// and the SSE writer.
#[derive(Debug)]
pub struct AuthManager {
    state: std::sync::Mutex<AuthState>,
}

impl AuthManager {
    /// Builds the auth state.
    ///
    /// An empty password with `enabled = true` behaves as "no valid password":
    /// every login fails until a password is configured.
    pub fn new(password: impl Into<String>, enabled: bool) -> Self {
        let password = password.into().trim().to_string();
        let enabled = enabled || !password.is_empty();
        Self {
            state: std::sync::Mutex::new(AuthState {
                password,
                enabled,
                tokens: HashMap::new(),
                attempts: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AuthState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reports whether authentication is required.
    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }

    /// Compares `given` with the configured password in constant time.
    ///
    /// Both inputs are copied into fixed-size, zero-padded buffers before the
    /// comparison, so neither the input length nor the first differing byte is
    /// observable through timing.
    pub fn verify(&self, given: &str) -> bool {
        let (enabled, want) = {
            let state = self.lock();
            (state.enabled, state.password.clone())
        };
        if !enabled {
            return true;
        }
        if want.is_empty() {
            return false;
        }

        let given = given.as_bytes();
        let want = want.as_bytes();
        let mut left = [0u8; MAX_PASSWORD_BYTES];
        let mut right = [0u8; MAX_PASSWORD_BYTES];
        let left_len = given.len().min(MAX_PASSWORD_BYTES);
        let right_len = want.len().min(MAX_PASSWORD_BYTES);
        left[..left_len].copy_from_slice(&given[..left_len]);
        right[..right_len].copy_from_slice(&want[..right_len]);

        let same_len = u8::from(given.len() == want.len());
        let within_bounds =
            u8::from(given.len() <= MAX_PASSWORD_BYTES && want.len() <= MAX_PASSWORD_BYTES);
        same_len & within_bounds & left.ct_eq(&right).unwrap_u8() == 1
    }

    /// Creates and stores a fresh session token.
    pub fn issue(&self) -> Result<String, AuthError> {
        let token = generate_token()?;
        let now = Instant::now();
        let mut state = self.lock();
        prune_locked(&mut state, now);
        state.tokens.insert(token.clone(), now);
        Ok(token)
    }

    /// Reports whether `token` is a live session.
    pub fn valid(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut state = self.lock();
        let Some(created) = state.tokens.get(token).copied() else {
            return false;
        };
        if now.duration_since(created) > SESSION_TOKEN_TTL {
            state.tokens.remove(token);
            return false;
        }
        true
    }

    /// Revokes a session token. Empty tokens are ignored.
    pub fn revoke(&self, token: &str) {
        if token.is_empty() {
            return;
        }
        self.lock().tokens.remove(token);
    }

    /// Number of live browser sessions.
    pub fn session_count(&self) -> usize {
        let now = Instant::now();
        let mut state = self.lock();
        prune_locked(&mut state, now);
        state.tokens.len()
    }

    /// Returns how long `ip` remains locked out. [`Duration::ZERO`] means the
    /// attempt may proceed.
    pub fn login_blocked(&self, ip: &str) -> Duration {
        let state = self.lock();
        let Some(attempt) = state.attempts.get(ip) else {
            return Duration::ZERO;
        };
        attempt
            .blocked_until
            .saturating_duration_since(Instant::now())
    }

    /// Records one failed login and starts or extends a lockout.
    pub fn record_login_failure(&self, ip: &str) {
        let now = Instant::now();
        let mut state = self.lock();
        let attempt = state
            .attempts
            .entry(ip.to_string())
            .or_insert_with(|| LoginAttempt {
                failures: 0,
                window_start: now,
                blocked_until: now,
            });
        if now.duration_since(attempt.window_start) > LOGIN_WINDOW {
            attempt.failures = 0;
            attempt.window_start = now;
        }
        attempt.failures = attempt.failures.saturating_add(1);
        if attempt.failures >= LOGIN_MAX_FAILURES {
            let over = attempt.failures - LOGIN_MAX_FAILURES;
            let mut lockout = LOGIN_BASE_LOCKOUT;
            for _ in 0..over {
                if lockout >= LOGIN_MAX_LOCKOUT {
                    break;
                }
                lockout *= 2;
            }
            if lockout > LOGIN_MAX_LOCKOUT {
                lockout = LOGIN_MAX_LOCKOUT;
            }
            attempt.blocked_until = now + lockout;
        }
    }

    /// Clears failure state for `ip` after a successful login.
    pub fn record_login_success(&self, ip: &str) {
        self.lock().attempts.remove(ip);
    }
}

fn prune_locked(state: &mut AuthState, now: Instant) {
    state
        .tokens
        .retain(|_, created| now.duration_since(*created) <= SESSION_TOKEN_TTL);
    state.attempts.retain(|_, attempt| {
        now <= attempt.blocked_until || now.duration_since(attempt.window_start) <= LOGIN_WINDOW
    });
}

/// Generates a strong, human-readable password in the form
/// `abcd-efgh-ijkl-mnop` (16 symbols from a 32-character alphabet, ~80 bits).
pub fn generate_password() -> String {
    let mut random = [0u8; 16];
    rand::rng().fill_bytes(&mut random);
    let alphabet = PASSWORD_ALPHABET.as_bytes();
    let mut out = String::with_capacity(19);
    for (index, byte) in random.iter().enumerate() {
        if index > 0 && index % 4 == 0 {
            out.push('-');
        }
        out.push(alphabet[usize::from(*byte) % alphabet.len()] as char);
    }
    out
}

/// Generates a hex-encoded 32-byte session token.
pub fn generate_token() -> Result<String, AuthError> {
    let mut random = [0u8; 32];
    rand::rng().fill_bytes(&mut random);
    Ok(hex::encode(random))
}

/// Generates a short random identifier used for approvals and questions.
pub fn new_request_id() -> String {
    let mut random = [0u8; 8];
    rand::rng().fill_bytes(&mut random);
    hex::encode(random)
}

/// Returns the machine's primary non-loopback IPv4 address, if one exists.
///
/// The lookup uses a UDP socket "connect" against a public address; no packets
/// are sent. Link-local addresses are skipped because they are rarely reachable
/// from another device.
pub fn lan_addresses() -> Vec<String> {
    let mut addresses = Vec::new();
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0")
        && socket.connect("8.8.8.8:80").is_ok()
        && let Ok(local) = socket.local_addr()
    {
        let ip = local.ip();
        if let std::net::IpAddr::V4(ip4) = ip
            && !ip4.is_loopback()
            && !ip4.is_link_local()
            && !ip4.is_unspecified()
        {
            addresses.push(ip4.to_string());
        }
    }
    addresses.sort();
    addresses.dedup();
    addresses
}

/// Extracts the session token from a `Cookie` header, falling back to the
/// `Authorization: Bearer <token>` form.
pub fn session_token(headers: &HeaderMap) -> String {
    if let Some(value) = headers.get(COOKIE).and_then(|value| value.to_str().ok()) {
        for part in value.split(';') {
            let part = part.trim();
            let Some((name, value)) = part.split_once('=') else {
                continue;
            };
            if name.trim() == SESSION_COOKIE_NAME {
                return value.trim().to_string();
            }
        }
    }
    if let Some(value) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        if let Some(token) = value.trim().strip_prefix("Bearer ") {
            return token.trim().to_string();
        }
        if let Some(token) = value.trim().strip_prefix("bearer ") {
            return token.trim().to_string();
        }
    }
    String::new()
}

/// Adds the session cookie to a response.
pub fn set_session_cookie(headers: &mut HeaderMap, token: &str, secure: bool) {
    let mut cookie = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        SESSION_TOKEN_TTL.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        headers.append(SET_COOKIE, value);
    }
}

/// Expires the session cookie.
pub fn clear_session_cookie(headers: &mut HeaderMap, secure: bool) {
    let mut cookie =
        format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        headers.append(SET_COOKIE, value);
    }
}

/// Reports whether a request reached the server over TLS (directly or through a
/// reverse proxy that set `X-Forwarded-Proto`).
pub fn request_is_secure(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("https")
        })
        .unwrap_or(false)
}

/// Extracts the client IP from the connection metadata or proxy headers.
///
/// `ConnectInfo` is preferred. `X-Forwarded-For` is only consulted when it is
/// present and non-empty; the left-most address is used.
pub fn client_ip(headers: &HeaderMap, peer: Option<std::net::SocketAddr>) -> String {
    if let Some(peer) = peer {
        return peer.ip().to_string();
    }
    if let Some(value) = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        && let Some(first) = value.split(',').next()
    {
        let first = first.trim();
        if !first.is_empty() {
            return first.to_string();
        }
    }
    "local".to_string()
}

/// Adds a `Retry-After` header for a rate-limited response.
pub fn set_retry_after(headers: &mut HeaderMap, wait: Duration) {
    let seconds = wait.as_secs().max(1);
    if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
        headers.insert(RETRY_AFTER, value);
    }
}
