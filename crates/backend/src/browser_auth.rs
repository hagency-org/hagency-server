//! Browser-only authentication bridge; no Hagency domain storage or enrollment.
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::Duration;

use salvo::http::header;
use salvo::prelude::*;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, Semaphore};
use url::Url;
use zeroize::Zeroizing;

use crate::config::Config;

#[path = "../../login_readiness.rs"]
mod login_readiness;

#[derive(Debug)]
struct AuthError {
    status: u16,
    code: &'static str,
    message: String,
}
type Result<T> = std::result::Result<T, AuthError>;
fn err(status: u16, code: &'static str, message: &'static str) -> AuthError {
    AuthError {
        status,
        code,
        message: message.into(),
    }
}
fn millis() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
fn secret() -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}
const FRESH_LOGIN_SLOTS: usize = 8;
/// The address that owns a sign-in budget: the direct socket peer, unless it
/// is a configured trusted proxy. Then X-Forwarded-For is read from the right,
/// skipping trusted proxies, and the first other hop is the client. Hops left
/// of it are client-controlled and never used; an unreadable hop stops the
/// walk at the last trusted address, so the request shares the proxy's budget.
pub(crate) fn client_ip<'a>(
    peer: Option<IpAddr>,
    forwarded_for: impl DoubleEndedIterator<Item = &'a header::HeaderValue>,
    trusted: &[ipnet::IpNet],
) -> Option<IpAddr> {
    let mut client = peer?.to_canonical();
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|net| net.contains(ip));
    if !is_trusted(&client) {
        return Some(client);
    }
    for value in forwarded_for.rev() {
        let Ok(value) = value.to_str() else {
            return Some(client);
        };
        for hop in value.rsplit(',') {
            let hop = hop.trim();
            let Some(ip) = hop
                .parse::<IpAddr>()
                .or_else(|_| hop.parse::<SocketAddr>().map(|addr| addr.ip()))
                .ok()
            else {
                return Some(client);
            };
            client = ip.to_canonical();
            if !is_trusted(&client) {
                return Some(client);
            }
        }
    }
    Some(client)
}
#[derive(Clone)]
struct Session {
    token: Zeroizing<String>,
    user_id: String,
    csrf: String,
    expires: i64,
}
#[derive(Clone)]
pub struct BrowserAuth {
    client: reqwest::Client,
    internal_origin: Url,
    public_origin: Url,
    server_name: String,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    rates: Arc<Mutex<HashMap<String, (u32, i64)>>>,
    handover: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    login_admission: Arc<Semaphore>,
    /// Fresh OAuth sign-ins may wait for Matrix provisioning; they leave the
    /// shared pool above for this smaller one so waits cannot starve it.
    fresh_login_admission: Arc<Semaphore>,
    trusted_proxies: Arc<[ipnet::IpNet]>,
    session_ttl: i64,
    read_timeout: Duration,
    oauth_revocation: Option<(Url, String)>,
}
impl BrowserAuth {
    pub async fn new(conf: &Config) -> anyhow::Result<Self> {
        anyhow::ensure!(
            conf.pasion.as_ref().is_some_and(|p| p.delegate_matrix_auth),
            "Pasion authorization is required"
        );
        let ttl = conf.browser_session_ttl_ms()?;
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(12))
                .build()?,
            internal_origin: conf.internal_origin(),
            public_origin: conf.public_origin.clone(),
            server_name: conf.matrix.server_name.to_string(),
            sessions: Default::default(),
            rates: Default::default(),
            handover: Default::default(),
            login_admission: Arc::new(Semaphore::new(16)),
            fresh_login_admission: Arc::new(Semaphore::new(FRESH_LOGIN_SLOTS)),
            trusted_proxies: conf.trusted_proxy_networks()?.into(),
            session_ttl: ttl as i64,
            read_timeout: Duration::from_millis(conf.read_timeout_ms.unwrap_or(8_000)),
            oauth_revocation: Some((
                conf.internal_origin().join("auth/oauth2/revoke")?,
                conf.matrix
                    .admin
                    .mas_secret
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("missing Pasion shared secret"))?,
            )),
        })
    }
    pub fn router(&self) -> Router {
        Router::new()
            .push(Router::with_path("hagency/api/login/token").post(self.clone()))
            .push(Router::with_path("hagency/api/session").get(self.clone()))
            .push(Router::with_path("hagency/api/logout").post(self.clone()))
            .push(Router::with_path("hagency/api/browser/v1/{**path}").goal(self.clone()))
    }
    async fn matrix(&self, path: &str, token: &str, post: bool) -> Result<Value> {
        let url = self
            .internal_origin
            .join(path)
            .map_err(|_| err(500, "invalid_upstream", "Invalid configured upstream."))?;
        let req = if post {
            self.client.post(url).json(&json!({}))
        } else {
            self.client.get(url)
        };
        let response = req
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| err(502, "upstream_unreachable", "Matrix did not respond."))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(err(
                status,
                "upstream_error",
                "Matrix authorization request failed.",
            ));
        }
        response.json().await.map_err(|_| {
            err(
                502,
                "upstream_invalid",
                "Matrix returned an invalid response.",
            )
        })
    }
    async fn identity(&self, token: &str) -> Result<(String, bool)> {
        let me = self
            .matrix("/_matrix/client/v3/account/whoami", token, false)
            .await?;
        self.verified_identity(token, me).await
    }
    async fn login_identity(&self, token: &str) -> Result<(String, bool)> {
        // Pasion can issue a valid token shortly before Matrix has provisioned
        // its identity. Recheck only this read with the same token; regular
        // session authorization remains one-shot and fail-closed.
        let me = tokio::time::timeout(
            Duration::from_millis(login_readiness::DEADLINE_MS.into()),
            login_readiness::wait(
                || self.matrix("/_matrix/client/v3/account/whoami", token, false),
                |result| matches!(result, Err(error) if error.status == 401),
                |ms| tokio::time::sleep(Duration::from_millis(ms.into())),
            ),
        )
        .await
        .map_err(|_| {
            err(
                504,
                "authorization_timeout",
                "Authorization verification timed out.",
            )
        })??;
        self.verified_identity(token, me).await
    }
    async fn verified_identity(&self, token: &str, me: Value) -> Result<(String, bool)> {
        let user = me["user_id"]
            .as_str()
            .ok_or_else(|| err(502, "identity_invalid", "Matrix returned no identity."))?;
        let (local, server) = user.split_once(':').unwrap_or(("", ""));
        if me["is_guest"] == true
            || !local.starts_with('@')
            || local.len() < 2
            || local.starts_with("@_hagency_")
            || server != self.server_name
            || user.len() > 255
            || user.chars().any(char::is_whitespace)
        {
            return Err(err(
                403,
                "identity_mismatch",
                "A personal local Matrix identity is required.",
            ));
        }
        let admin = match self
            .matrix("/_palpo/admin/v1/appservices", token, false)
            .await
        {
            Ok(_) => true,
            Err(e) if e.status == 403 => false,
            Err(e) => return Err(e),
        };
        Ok((user.into(), admin))
    }
    async fn rate(&self, key: String, max: u32, window: i64) -> Result<()> {
        let mut rates = self.rates.lock().await;
        rates.retain(|_, (_, until)| *until > millis());
        if rates.len() >= 10_000 && !rates.contains_key(&key) {
            return Err(err(429, "rate_limit", "Too many authorization requests."));
        }
        let rate = rates.entry(key).or_insert((0, millis() + window));
        rate.0 = rate.0.saturating_add(1);
        if rate.0 > max {
            Err(err(
                429,
                "rate_limit",
                "Too many attempts. Try again later.",
            ))
        } else {
            Ok(())
        }
    }
    fn cookie(&self, id: &str) -> String {
        format!(
            "palpo_admin={id}; Path=/; HttpOnly; SameSite=Strict{}; Max-Age={}",
            if self.public_origin.scheme() == "https" {
                "; Secure"
            } else {
                ""
            },
            self.session_ttl / 1000
        )
    }
    async fn lock_handover(
        &self,
        token: &str,
        previous: Option<&str>,
    ) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        use sha2::{Digest, Sha256};
        let key = |token: &str| hex::encode(Sha256::digest(token.as_bytes()));
        let mut keys = vec![key(token)];
        if let Some(previous) = previous
            && let Some(session) = self.sessions.lock().await.get(previous)
        {
            keys.push(key(&session.token));
        }
        keys.sort_unstable();
        keys.dedup();
        let locks = {
            let mut active = self.handover.lock().await;
            active.retain(|_, lock| lock.strong_count() > 0);
            keys.into_iter()
                .map(|key| {
                    if let Some(lock) = active.get(&key).and_then(Weak::upgrade) {
                        lock
                    } else {
                        let lock = Arc::new(Mutex::new(()));
                        active.insert(key, Arc::downgrade(&lock));
                        lock
                    }
                })
                .collect::<Vec<_>>()
        };
        // Serialize the current and replaced grants in stable order. Readiness
        // for one unverified token cannot stall unrelated login/logout calls.
        let mut guards = Vec::with_capacity(locks.len());
        for lock in locks {
            guards.push(lock.lock_owned().await);
        }
        guards
    }
    async fn browser_session(
        &self,
        req: &Request,
        res: &mut Response,
        token: Zeroizing<String>,
        user: String,
        is_admin: bool,
    ) -> Result<Value> {
        let id = secret();
        let csrf = secret();
        let previous = req
            .headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|cookies| {
                cookies
                    .split(';')
                    .find_map(|p| p.trim().strip_prefix("palpo_admin="))
            });
        let old = if let Some(previous) = previous {
            self.sessions.lock().await.get(previous).cloned()
        } else {
            None
        };
        if let (Some((endpoint, shared_secret)), Some(old)) = (&self.oauth_revocation, old)
            && old.token.as_str() != token.as_str()
        {
            // Revoke only after the replacement token is fully verified. Calling
            // Matrix logout here would delete a device shared by both grants.
            let revoked = self
                .client
                .post(endpoint.clone())
                .timeout(Duration::from_secs(10))
                .bearer_auth(shared_secret)
                .form(&[
                    ("token", old.token.as_str()),
                    ("token_type_hint", "access_token"),
                ])
                .send()
                .await
                .map_err(|_| {
                    err(
                        502,
                        "authorization_handover_failed",
                        "Could not replace your previous authorization. Retry sign-in.",
                    )
                })?;
            if !revoked.status().is_success() {
                return Err(err(
                    502,
                    "authorization_handover_failed",
                    "Could not replace your previous authorization. Retry sign-in.",
                ));
            }
        }
        let mut sessions = self.sessions.lock().await;
        sessions.retain(|_, s| s.expires > millis());
        // Replace the cookie session instead of leaving a previous identity active.
        if let Some(previous) = previous {
            sessions.remove(previous);
        }
        if sessions.len() >= 10_000 {
            return Err(err(
                503,
                "session_capacity",
                "Browser session capacity is exhausted.",
            ));
        }
        sessions.insert(
            id.clone(),
            Session {
                token,
                user_id: user.clone(),
                csrf: csrf.clone(),
                expires: millis() + self.session_ttl,
            },
        );
        drop(sessions);
        res.add_header(header::SET_COOKIE, self.cookie(&id), true)
            .unwrap();
        Ok(json!({"userId":user,"csrf":csrf,"isAdmin":is_admin,"serverName":self.server_name}))
    }
    async fn native(
        &self,
        path: &str,
        method: reqwest::Method,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = self
            .internal_origin
            .join(path)
            .map_err(|_| err(500, "invalid_upstream", "Invalid configured service route."))?;
        let host = &self.public_origin[url::Position::BeforeHost..url::Position::AfterPort];
        let mut request = self.client.request(method, url).header("Host", host);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|_| err(502, "service_unreachable", "Agent service did not respond."))?;
        let status = response.status().as_u16();
        let body: Value = response.json().await.map_err(|_| {
            err(
                502,
                "service_invalid",
                "Agent service returned an invalid response.",
            )
        })?;
        if !(200..300).contains(&status) {
            return Err(AuthError {
                status,
                code: "service_error",
                message: body["error"]
                    .as_str()
                    .or_else(|| body["code"].as_str())
                    .unwrap_or("Agent service rejected the operation.")
                    .chars()
                    .take(512)
                    .collect(),
            });
        }
        Ok(body)
    }
    async fn browser_domain(&self, req: &mut Request, session: &Session) -> Result<Value> {
        let relative = req
            .uri()
            .path()
            .strip_prefix("/hagency/api/browser/v1/")
            .ok_or_else(|| err(404, "not_found", "Unknown browser operation."))?;
        let path = browser_operation_path(req.method().as_str(), relative, req.uri().query())?;
        // The per-tab CSRF value also pins reads to their original session.
        // Another tab can replace the shared cookie with a different account.
        if !same(
            req.headers()
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            &session.csrf,
        ) {
            return Err(err(403, "csrf_forbidden", "Refresh your browser session."));
        }
        let method = reqwest::Method::from_bytes(req.method().as_str().as_bytes())
            .map_err(|_| err(400, "invalid_method", "Unsupported operation."))?;
        let body = if req.method() == salvo::http::Method::GET
            || req.method() == salvo::http::Method::DELETE
        {
            None
        } else if relative.ends_with("/pause-service") || relative.ends_with("/clear-service-pause")
        {
            req.set_secure_max_size(1024);
            if !req
                .payload()
                .await
                .map_err(|_| err(400, "invalid_arguments", "Empty body required."))?
                .is_empty()
            {
                return Err(err(400, "invalid_arguments", "Empty body required."));
            }
            None
        } else {
            if req
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .split(';')
                .next()
                != Some("application/json")
            {
                return Err(err(415, "json_required", "Use application/json."));
            }
            req.set_secure_max_size(16_384);
            let bytes = req
                .payload()
                .await
                .map_err(|_| err(413, "body_too_large", "Request body is too large."))?;
            let value: Value = serde_json::from_slice(bytes)
                .map_err(|_| err(400, "invalid_arguments", "A JSON object is required."))?;
            if !value.is_object() {
                return Err(err(400, "invalid_arguments", "A JSON object is required."));
            }
            Some(value)
        };
        // The verifier derives subject/MXID from this stored personal OAuth grant.
        // The browser cannot submit another user's identity or a service credential.
        let grant = self
            .native(
                "/hagency/api/v1/sessions/pasion",
                reqwest::Method::POST,
                None,
                Some(&json!({"accessToken":session.token.as_str()})),
            )
            .await?;
        let token = grant["token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                err(
                    502,
                    "service_invalid",
                    "Agent service returned no session credential.",
                )
            })?;
        if grant["mxid"] != session.user_id {
            let _ = self
                .native(
                    "/hagency/api/v1/sessions/current",
                    reqwest::Method::DELETE,
                    Some(token),
                    None,
                )
                .await;
            return Err(err(
                403,
                "identity_mismatch",
                "Authorization identity changed.",
            ));
        }
        if session.expires <= millis() {
            let _ = self
                .native(
                    "/hagency/api/v1/sessions/current",
                    reqwest::Method::DELETE,
                    Some(token),
                    None,
                )
                .await;
            return Err(err(
                401,
                "sign_in_required",
                "Your browser session expired.",
            ));
        }
        let this = self.clone();
        let token = token.to_owned();
        // Once issued, authorization cleanup survives a cancelled browser request.
        tokio::spawn(async move {
            let result = this
                .native(&path, method, Some(&token), body.as_ref())
                .await;
            if this
                .native(
                    "/hagency/api/v1/sessions/current",
                    reqwest::Method::DELETE,
                    Some(&token),
                    None,
                )
                .await
                .is_err()
            {
                tracing::warn!("browser authorization cleanup deferred to short session expiry");
            }
            result
        })
        .await
        .map_err(|_| {
            err(
                502,
                "service_unavailable",
                "Agent operation was interrupted.",
            )
        })?
    }
    async fn body(req: &mut Request) -> Result<()> {
        if req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            != Some("application/json")
        {
            return Err(err(415, "json_required", "Use application/json."));
        }
        req.set_secure_max_size(16_384);
        let bytes = req
            .payload()
            .await
            .map_err(|_| err(413, "body_too_large", "Request body is too large."))?;
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|_| err(400, "invalid_json", "An empty JSON object is required."))?;
        if value.as_object().is_none_or(|v| !v.is_empty()) {
            return Err(err(
                400,
                "invalid_arguments",
                "An empty JSON object is required.",
            ));
        }
        Ok(())
    }
    /// Login checks that need no body or upstream call.
    fn login_token(req: &Request) -> Result<Zeroizing<String>> {
        if req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            != Some("application/json")
        {
            return Err(err(415, "json_required", "Use application/json."));
        }
        req.headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 16_384
                    && !s.chars().any(|c| c.is_control() || c.is_whitespace())
            })
            .map(|token| Zeroizing::new(token.to_owned()))
            .ok_or_else(|| {
                err(
                    401,
                    "sign_in_required",
                    "A Matrix access token is required.",
                )
            })
    }
    async fn route(&self, req: &mut Request, res: &mut Response) -> Result<Value> {
        let path = req.uri().path().to_owned();
        if req.headers().get_all(header::HOST).iter().count() != 1
            || req.headers().get_all(header::AUTHORIZATION).iter().count() > 1
            || req.headers().get_all(header::ORIGIN).iter().count() > 1
        {
            return Err(err(
                403,
                "origin_forbidden",
                "Use the configured browser origin.",
            ));
        }
        // The listener may be reached through its internal origin, but browser requests
        // must name the configured public host. Never trust forwarded Host/Origin.
        let expected =
            self.public_origin[url::Position::BeforeHost..url::Position::AfterPort].to_owned();
        if req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            != Some(expected.as_str())
        {
            return Err(err(
                403,
                "host_forbidden",
                "Use the configured public host.",
            ));
        }
        if req.headers().get(header::ORIGIN).is_some_and(|v| {
            v.to_str().ok() != Some(self.public_origin.origin().ascii_serialization().as_str())
        }) {
            return Err(err(
                403,
                "origin_forbidden",
                "Cross-origin authorization is forbidden.",
            ));
        }
        if path == "/hagency/api/login/token" && req.method() == salvo::http::Method::POST {
            // Only the direct socket peer, or the client reported by a
            // configured trusted proxy, owns a budget. In particular, source
            // ports and unverified Forwarded/X-Forwarded-For cannot mint budgets.
            // Non-IP transports share one fail-closed bucket.
            let client = client_ip(
                req.remote_addr().ip(),
                req.headers().get_all("x-forwarded-for").iter(),
                &self.trusted_proxies,
            )
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "non-ip".into());
            // Header-only checks come first: a request that can never reach
            // Matrix must not spend the sign-in budget it shares with every
            // user behind the same address. It has its own, larger bucket.
            let token = match Self::login_token(req) {
                Ok(token) => token,
                Err(error) => {
                    self.rate(format!("login-malformed:{client}"), 600, 900_000)
                        .await?;
                    return Err(error);
                }
            };
            self.rate(format!("login:{client}"), 120, 900_000).await?;
            // Bound waiters before reading bodies or taking per-grant locks.
            // Keep each lock through validation/replacement/logout so a token
            // cannot be accepted after a competing logout has revoked it.
            let admission = self.login_admission.try_acquire().map_err(|_| {
                err(
                    429,
                    "authorization_busy",
                    "Too many concurrent sign-in requests.",
                )
            })?;
            Self::body(req).await?;
            // Only the callback that just exchanged an OAuth code requests
            // provisioning tolerance. Cookie recovery keeps one-shot checks.
            let fresh_oauth = req
                .headers()
                .get_all("x-hagency-fresh-oauth")
                .iter()
                .count()
                == 1
                && req
                    .headers()
                    .get("x-hagency-fresh-oauth")
                    .is_some_and(|value| value == "1");
            // Its provisioning wait can last the whole request deadline, so it
            // moves to its own smaller pool before waiting for handover locks
            // or Matrix; such waits cannot hold the shared sign-in pool.
            let _fresh_admission = if fresh_oauth {
                let permit = self.fresh_login_admission.try_acquire().map_err(|_| {
                    err(
                        429,
                        "authorization_busy",
                        "Too many concurrent sign-in requests.",
                    )
                })?;
                drop(admission);
                Some(permit)
            } else {
                None
            };
            let previous = req
                .headers()
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(|cookies| {
                    cookies
                        .split(';')
                        .find_map(|p| p.trim().strip_prefix("palpo_admin="))
                });
            let _guards = self.lock_handover(&token, previous).await;
            let (user, admin) = if fresh_oauth {
                self.login_identity(&token).await?
            } else {
                self.identity(&token).await?
            };
            return self.browser_session(req, res, token, user, admin).await;
        }
        let sid = req
            .headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .find_map(|v| v.trim().strip_prefix("palpo_admin="))
            .unwrap_or("")
            .to_owned();
        let session = {
            let mut sessions = self.sessions.lock().await;
            sessions.retain(|_, v| v.expires > millis());
            sessions
                .get(&sid)
                .cloned()
                .ok_or_else(|| err(401, "sign_in_required", "Sign in again."))?
        };
        if path == "/hagency/api/logout" && req.method() == salvo::http::Method::POST {
            if !same(
                req.headers()
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or(""),
                &session.csrf,
            ) {
                return Err(err(403, "csrf_forbidden", "Refresh your browser session."));
            }
            Self::body(req).await?;
            let _guards = self.lock_handover(&session.token, None).await;
            // A revoked Matrix token must not keep the browser cookie alive.
            let result = self
                .matrix("/_matrix/client/v3/logout", &session.token, true)
                .await;
            self.sessions.lock().await.remove(&sid);
            // Server-side removal invalidates this exact sid immediately. A
            // delayed Set-Cookie deletion could erase a later login from another
            // tab, so leave the dead cookie to expire or be replaced by login.
            match result {
                Ok(_) => {}
                Err(e) if e.status == 401 => {}
                Err(e) => return Err(e),
            }
            return Ok(json!({}));
        }
        if path.starts_with("/hagency/api/browser/v1/") {
            let (user, _) = self.identity(&session.token).await?;
            if user != session.user_id
                || self
                    .sessions
                    .lock()
                    .await
                    .get(&sid)
                    .is_none_or(|s| s.expires <= millis())
            {
                return Err(err(
                    401,
                    "sign_in_required",
                    "Your browser session expired.",
                ));
            }
            return self.browser_domain(req, &session).await;
        }
        if path != "/hagency/api/session" || req.method() != salvo::http::Method::GET {
            return Err(err(
                404,
                "not_found",
                "Unknown browser authentication endpoint.",
            ));
        }
        let (user, admin) = match self.identity(&session.token).await {
            Ok(value) => value,
            Err(e) => {
                if e.status == 401 || e.status == 403 {
                    self.sessions.lock().await.remove(&sid);
                }
                return Err(e);
            }
        };
        if user != session.user_id {
            self.sessions.lock().await.remove(&sid);
            return Err(err(
                403,
                "identity_mismatch",
                "The Matrix identity changed.",
            ));
        }
        if self
            .sessions
            .lock()
            .await
            .get(&sid)
            .is_none_or(|s| s.expires <= millis())
        {
            return Err(err(
                401,
                "sign_in_required",
                "Your browser session expired.",
            ));
        }
        Ok(json!({"userId":user,"csrf":session.csrf,"isAdmin":admin,"serverName":self.server_name}))
    }
}
#[async_trait]
impl Handler for BrowserAuth {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        res.add_header("cache-control", "no-store", true).unwrap();
        res.add_header("x-content-type-options", "nosniff", true)
            .unwrap();
        res.add_header("referrer-policy", "no-referrer", true)
            .unwrap();
        let result = tokio::time::timeout(self.read_timeout, self.route(req, res))
            .await
            .unwrap_or_else(|_| {
                Err(err(
                    504,
                    "authorization_timeout",
                    "Authorization verification timed out.",
                ))
            });
        match result {
            Ok(value) => {
                res.status_code(StatusCode::OK);
                res.render(Json(value));
            }
            Err(e) => {
                res.status_code(StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY));
                res.render(Json(json!({"code":e.code,"error":e.message})));
            }
        }
    }
}

/// A fixed capability list; never a generic authenticated HTTP proxy.
fn browser_operation_path(method: &str, relative: &str, query: Option<&str>) -> Result<String> {
    if !allowed_operation(method, relative) {
        return Err(err(404, "not_found", "Unknown browser operation."));
    }
    let mut path = format!("/hagency/api/v1/{relative}");
    if let Some(query) = query {
        if method != "GET" || relative != "agents/discover" {
            return Err(err(404, "not_found", "Unknown browser operation."));
        }
        let mut pairs = url::form_urlencoded::parse(query.as_bytes());
        let Some((key, after)) = pairs.next() else {
            return Err(err(
                400,
                "invalid_arguments",
                "An after cursor is required.",
            ));
        };
        // Match the domain identifier contract. Parse once and then encode the
        // value as query data; never forward arbitrary browser query strings.
        if key != "after"
            || pairs.next().is_some()
            || after.is_empty()
            || after.len() > 128
            || !after
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(err(400, "invalid_arguments", "Invalid discovery cursor."));
        }
        path.push('?');
        path.push_str(
            &url::form_urlencoded::Serializer::new(String::new())
                .append_pair("after", &after)
                .finish(),
        );
    }
    Ok(path)
}

fn allowed_operation(method: &str, path: &str) -> bool {
    let parts = path.split('/').collect::<Vec<_>>();
    for (index, part) in parts.iter().enumerate() {
        if parts.len() == 5 && parts[0] == "projects" && parts[2] == "rooms" && index == 3 {
            let Ok(room) = percent_encoding::percent_decode_str(part).decode_utf8() else {
                return false;
            };
            if hagency_agent_service::domain::validate_room_id(&room).is_err()
                || room
                    .chars()
                    .any(|c| matches!(c, '/' | '\\' | '?' | '#' | '%'))
            {
                return false;
            }
        } else if part.is_empty()
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return false;
        }
    }
    match parts.as_slice() {
        ["projects"] => method == "GET",
        ["projects", "adopt"] => method == "POST",
        ["projects", _, "creation-policy"] => method == "PUT",
        ["projects", _, "service-state"] => method == "GET",
        ["projects", _, "rooms"] => method == "GET",
        ["projects", _, "rooms", _, "agents"] => method == "GET",
        ["projects", _, "pause-service" | "clear-service-pause"] => method == "POST",
        ["projects", _, "rooms", _, "creation-policy"] => method == "PUT",
        ["projects", _, "rooms", _, "service-state"] => method == "GET",
        [
            "projects",
            _,
            "rooms",
            _,
            "pause-service" | "clear-service-pause",
        ] => method == "POST",
        ["projects", _, "rooms", "adopt"] => method == "POST",
        ["devices"] => method == "GET",
        ["agents", "discover"] => method == "GET",
        ["agents", _, "visibility"] => method == "PUT",
        ["agents", _, "owner-direct"] => method == "GET" || method == "POST",
        // The browser has a user session. Creating an Agent and assigning
        // its execution device require a native device session.
        ["agents"] => method == "GET",
        ["agents", _] => method == "GET" || method == "DELETE",
        ["agents", _, "bindings"] => method == "GET" || method == "POST",
        ["agents", _, "pause" | "resume"] => method == "POST",
        ["bindings", _] => method == "GET" || method == "DELETE",
        ["bindings", _, "pause" | "resume"] => method == "POST",
        _ => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Readiness {
        statuses: std::sync::Mutex<std::collections::VecDeque<u16>>,
        requests: std::sync::Mutex<Vec<(String, String)>>,
    }
    #[test]
    fn closed_browser_capabilities() {
        let v12_room = format!("%21{}", "A".repeat(43));
        assert!(allowed_operation(
            "GET",
            &format!("projects/p_1/rooms/{v12_room}/agents")
        ));
        assert!(allowed_operation(
            "PUT",
            &format!("projects/p_1/rooms/{v12_room}/creation-policy")
        ));
        for invalid in [
            "%21short",
            "%21AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA%2B",
        ] {
            assert!(!allowed_operation(
                "GET",
                &format!("projects/p_1/rooms/{invalid}/agents")
            ));
        }
        for (method, path) in [
            ("GET", "projects/p_1/rooms"),
            ("GET", "projects/p_1/rooms/%21r%3Aserver/agents"),
            ("GET", "projects/p_1/service-state"),
            ("POST", "projects/p_1/pause-service"),
            ("POST", "projects/p_1/clear-service-pause"),
            ("PUT", "projects/p_1/rooms/%21r%3Aserver/creation-policy"),
            ("GET", "projects/p_1/rooms/%21r%3Aserver/service-state"),
            ("POST", "projects/p_1/rooms/%21r%3Aserver/pause-service"),
            (
                "POST",
                "projects/p_1/rooms/%21r%3Aserver/clear-service-pause",
            ),
            ("GET", "devices"),
            ("PUT", "agents/a_1/visibility"),
            ("GET", "agents/discover"),
            ("GET", "agents/a_1/owner-direct"),
            ("POST", "agents/a_1/owner-direct"),
            ("GET", "agents"),
            ("PUT", "projects/p_1/creation-policy"),
            ("DELETE", "bindings/b_1"),
            ("POST", "projects/p_1/rooms/adopt"),
        ] {
            assert!(allowed_operation(method, path));
        }
        for (method, path) in [("POST", "agents"), ("PUT", "agents/a_1/execution-device")] {
            assert!(!allowed_operation(method, path));
            assert_eq!(
                browser_operation_path(method, path, None)
                    .unwrap_err()
                    .status,
                404
            );
        }
        for path in [
            "projects/p_1/rooms/%21r%2Fdevices%3As/pause-service",
            "projects/p_1/rooms/%2521r%253As/pause-service",
            "projects/p_1/rooms/%21r%3As/execution",
            "fleets",
            "operations/call",
            "execution/events",
            "devices",
            "sessions/pasion",
            "agents/../devices",
            "agents/a%2Fdevices",
            "agents//pause",
            "projects/p_1/creation-policy/extra",
        ] {
            assert!(!allowed_operation("POST", path));
        }
        assert!(!allowed_operation("POST", "agents/a_1"));
        assert!(!allowed_operation("POST", "agents/a_1/visibility"));
        assert!(!allowed_operation("DELETE", "agents/discover"));
        assert!(!allowed_operation("POST", "agents/a_1/execution-device"));
        assert!(!allowed_operation("PUT", "agents/a_1/owner-direct"));
        assert!(!allowed_operation("GET", "devices/d_1/token"));
        assert!(!allowed_operation(
            "POST",
            "agents/a_1/execution-device/extra"
        ));
    }
    #[test]
    fn discovery_query_is_a_single_validated_cursor() {
        assert_eq!(
            browser_operation_path("GET", "agents/discover", Some("after=%61_1")).unwrap(),
            "/hagency/api/v1/agents/discover?after=a_1"
        );
        for query in [
            "",
            "after=",
            "after=a&after=b",
            "after=a&extra=b",
            "limit=20",
            "after=a%2Fb",
            "after=%FF",
            "after=a%252Fb",
        ] {
            assert!(
                browser_operation_path("GET", "agents/discover", Some(query)).is_err(),
                "{query}"
            );
        }
        assert!(
            browser_operation_path(
                "GET",
                "agents/discover",
                Some(&format!("after={}", "a".repeat(129)))
            )
            .is_err()
        );
        assert!(browser_operation_path("GET", "agents", Some("after=a_1")).is_err());
        assert!(browser_operation_path("PUT", "agents/a_1/visibility", Some("after=a_1")).is_err());
    }

    #[tokio::test]
    async fn browser_forwards_visibility_and_discovery_cursor_with_session_authority() {
        use salvo::test::{ResponseExt, TestClient};
        let readiness = Arc::new(Readiness::default());
        let (auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        let service = Service::new(auth.router());
        let mut reply = login().send(&service).await;
        assert_eq!(reply.status_code, Some(StatusCode::OK));
        let cookie = reply.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let session: Value = reply.take_json().await.unwrap();
        let reply =
            TestClient::get("http://example.test/hagency/api/browser/v1/agents/discover?after=a_2")
                .add_header("host", "example.test", true)
                .add_header("cookie", &cookie, true)
                .add_header("x-csrf-token", session["csrf"].as_str().unwrap(), true)
                .send(&service)
                .await;
        assert_eq!(reply.status_code, Some(StatusCode::OK));
        let reply =
            TestClient::put("http://example.test/hagency/api/browser/v1/agents/a_1/visibility")
                .add_header("host", "example.test", true)
                .add_header("cookie", &cookie, true)
                .add_header("x-csrf-token", session["csrf"].as_str().unwrap(), true)
                .json(&json!({"visibility":"public"}))
                .send(&service)
                .await;
        assert_eq!(reply.status_code, Some(StatusCode::OK));
        {
            let requests = readiness.requests.lock().unwrap();
            assert!(requests.iter().any(|(route, token)| route
                == "GET /hagency/api/v1/agents/discover?after=a_2 HTTP/1.1"
                && token == &format!("Bearer {}", "a".repeat(64))));
            assert!(
                requests
                    .iter()
                    .any(|(route, _)| route == "PUT /hagency/api/v1/agents/a_1/visibility HTTP/1.1")
            );
        }
        let reply =
            TestClient::put("http://example.test/hagency/api/browser/v1/agents/a_1/visibility")
                .add_header("host", "example.test", true)
                .add_header("cookie", &cookie, true)
                .json(&json!({"visibility":"public"}))
                .send(&service)
                .await;
        assert_eq!(reply.status_code, Some(StatusCode::FORBIDDEN));
        worker.abort();
    }
    async fn fixture() -> (
        BrowserAuth,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        tokio::task::JoinHandle<()>,
    ) {
        fixture_with_readiness(Arc::new(Readiness::default())).await
    }
    async fn fixture_with_readiness(
        readiness: Arc<Readiness>,
    ) -> (
        BrowserAuth,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let admin = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let current = admin.clone();
        let worker = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let admin = current.clone();
                let readiness = readiness.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    loop {
                        let mut chunk = [0; 4096];
                        let n = stream.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        assert!(raw.len() <= 32_768);
                        if let Some(end) = raw.windows(4).position(|v| v == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&raw[..end]);
                            let length = headers
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if raw.len() >= end + 4 + length {
                                break;
                            }
                        }
                    }
                    let request = String::from_utf8_lossy(&raw);
                    let route = request.lines().next().unwrap().to_owned();
                    let token = request
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("authorization: ")
                                .or_else(|| line.strip_prefix("Authorization: "))
                        })
                        .unwrap_or_default()
                        .to_owned();
                    readiness
                        .requests
                        .lock()
                        .unwrap()
                        .push((route, token.clone()));
                    let mxid = if request.contains("other-personal-token") {
                        "@other:example.test"
                    } else {
                        "@owner:example.test"
                    };
                    let (status, body) = if request.contains("/_matrix/client/v3/account/whoami") {
                        let status = if token == "Bearer unready-token" {
                            401
                        } else {
                            readiness
                                .statuses
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or(200)
                        };
                        (status, json!({"user_id":mxid,"is_guest":false}))
                    } else if request.contains("/_palpo/admin/v1/appservices") {
                        if admin.load(std::sync::atomic::Ordering::SeqCst) {
                            (200, json!([]))
                        } else {
                            (403, json!({"errcode":"M_FORBIDDEN"}))
                        }
                    } else if request.contains("/sessions/pasion") {
                        assert!(!request.to_ascii_lowercase().contains("cookie:"));
                        assert!(!request.to_ascii_lowercase().contains("origin:"));
                        (200, json!({"token":"a".repeat(64),"mxid":mxid}))
                    } else if request.contains("/hagency/api/v1/agents") {
                        assert!(request.contains("Bearer "));
                        (200, json!({"agents":[]}))
                    } else {
                        (200, json!({}))
                    };
                    let body = body.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        let auth = BrowserAuth {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            internal_origin: origin,
            public_origin: Url::parse("http://example.test/").unwrap(),
            server_name: "example.test".into(),
            sessions: Default::default(),
            rates: Default::default(),
            handover: Default::default(),
            login_admission: Arc::new(Semaphore::new(16)),
            fresh_login_admission: Arc::new(Semaphore::new(FRESH_LOGIN_SLOTS)),
            trusted_proxies: Arc::new([]),
            session_ttl: 60_000,
            read_timeout: Duration::from_secs(3),
            oauth_revocation: None,
        };
        (auth, admin, worker)
    }
    fn login() -> salvo::test::RequestBuilder {
        salvo::test::TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .add_header("x-hagency-fresh-oauth", "1", true)
            .bearer_auth("fresh-issued-token")
            .json(&json!({}))
    }
    #[tokio::test]
    async fn fresh_login_waits_for_same_token_identity_and_creates_only_one_session() {
        let readiness = Arc::new(Readiness::default());
        *readiness.statuses.lock().unwrap() = [401, 401, 401, 401, 401, 200].into();
        let (mut auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        auth.read_timeout = Duration::from_secs(8);
        let service = Service::new(auth.router());
        let reply = login().send(&service).await;
        assert_eq!(reply.status_code, Some(StatusCode::OK));
        assert!(reply.headers().contains_key(header::SET_COOKIE));
        assert_eq!(auth.sessions.lock().await.len(), 1);
        let requests = readiness.requests.lock().unwrap();
        assert_eq!(requests.len(), 7); // Six identity reads, then one role read.
        assert!(requests.iter().all(
            |(route, token)| route.starts_with("GET ") && token == "Bearer fresh-issued-token"
        ));
        assert_eq!(
            requests
                .iter()
                .filter(|(route, _)| route.contains("/whoami "))
                .count(),
            6
        );
        worker.abort();
    }
    #[tokio::test]
    async fn permanent_login_unauthorized_is_bounded_and_never_creates_a_session() {
        let readiness = Arc::new(Readiness::default());
        *readiness.statuses.lock().unwrap() = [401; 9].into();
        let (mut auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        auth.read_timeout = Duration::from_secs(8);
        let service = Service::new(auth.router());
        let started = tokio::time::Instant::now();
        let reply = login().send(&service).await;
        assert_eq!(reply.status_code, Some(StatusCode::UNAUTHORIZED));
        assert!(started.elapsed() < Duration::from_secs(8));
        assert!(!reply.headers().contains_key(header::SET_COOKIE));
        assert!(auth.sessions.lock().await.is_empty());
        assert_eq!(readiness.requests.lock().unwrap().len(), 9);
        worker.abort();
    }
    #[tokio::test]
    async fn cancelled_login_stops_readiness_and_releases_handover_without_a_session() {
        let readiness = Arc::new(Readiness::default());
        *readiness.statuses.lock().unwrap() = [401; 9].into();
        let (auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        let service = Service::new(auth.router());
        let mut attempt = Box::pin(login().send(&service));
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! {
                _ = &mut attempt => panic!("login must still be awaiting identity"),
                _ = async {
                    while readiness.requests.lock().unwrap().is_empty() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                } => {}
            }
        })
        .await
        .unwrap();
        drop(attempt);
        let calls = readiness.requests.lock().unwrap().len();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(readiness.requests.lock().unwrap().len(), calls);
        assert!(auth.sessions.lock().await.is_empty());
        assert!(
            auth.handover
                .lock()
                .await
                .values()
                .all(|lock| lock.strong_count() == 0)
        );
        worker.abort();
    }
    #[tokio::test]
    async fn login_request_deadline_cancels_readiness_without_a_cookie_or_late_session() {
        let readiness = Arc::new(Readiness::default());
        *readiness.statuses.lock().unwrap() = [401; 9].into();
        let (mut auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        auth.read_timeout = Duration::from_millis(25);
        let service = Service::new(auth.router());
        let reply = login().send(&service).await;
        assert_eq!(reply.status_code, Some(StatusCode::GATEWAY_TIMEOUT));
        assert!(!reply.headers().contains_key(header::SET_COOKIE));
        let calls = readiness.requests.lock().unwrap().len();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(readiness.requests.lock().unwrap().len(), calls);
        assert!(auth.sessions.lock().await.is_empty());
        assert!(
            auth.handover
                .lock()
                .await
                .values()
                .all(|lock| lock.strong_count() == 0)
        );
        worker.abort();
    }
    #[tokio::test]
    async fn unverified_login_does_not_block_another_login_or_logout() {
        use salvo::test::{ResponseExt, TestClient};
        let readiness = Arc::new(Readiness::default());
        let (auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        let service = Service::new(auth.router());
        let mut initial = login().send(&service).await;
        let cookie = initial.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let session: Value = initial.take_json().await.unwrap();
        let mut pending = Box::pin(
            TestClient::post("http://example.test/hagency/api/login/token")
                .add_header("host", "example.test", true)
                .add_header("x-hagency-fresh-oauth", "1", true)
                .bearer_auth("unready-token")
                .json(&json!({}))
                .send(&service),
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! {
                _ = &mut pending => panic!("readiness must still be pending"),
                _ = async {
                    while !readiness.requests.lock().unwrap().iter().any(|(_, token)| token == "Bearer unready-token") {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                } => {}
            }
        }).await.unwrap();
        let (signed_in, logged_out) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(
                TestClient::post("http://example.test/hagency/api/login/token")
                    .add_header("host", "example.test", true)
                    .bearer_auth("other-personal-token")
                    .json(&json!({}))
                    .send(&service),
                TestClient::post("http://example.test/hagency/api/logout")
                    .add_header("host", "example.test", true)
                    .add_header("cookie", &cookie, true)
                    .add_header("x-csrf-token", session["csrf"].as_str().unwrap(), true)
                    .json(&json!({}))
                    .send(&service),
            )
        })
        .await
        .expect("an unrelated grant must not wait for unverified readiness");
        assert_eq!(signed_in.status_code, Some(StatusCode::OK));
        assert_eq!(logged_out.status_code, Some(StatusCode::OK));
        drop(pending);
        worker.abort();
    }
    #[tokio::test]
    async fn existing_session_rejection_is_immediate_and_fresh_login_forbidden_is_not_retried() {
        let readiness = Arc::new(Readiness::default());
        let (auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        let service = Service::new(auth.router());
        let reply = login().send(&service).await;
        let cookie = reply.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        *readiness.statuses.lock().unwrap() = [401, 200].into();
        readiness.requests.lock().unwrap().clear();
        let reply = salvo::test::TestClient::get("http://example.test/hagency/api/session")
            .add_header("host", "example.test", true)
            .add_header("cookie", cookie, true)
            .send(&service)
            .await;
        assert_eq!(reply.status_code, Some(StatusCode::UNAUTHORIZED));
        assert_eq!(readiness.requests.lock().unwrap().len(), 1);
        assert!(auth.sessions.lock().await.is_empty());
        *readiness.statuses.lock().unwrap() = [401, 200].into();
        readiness.requests.lock().unwrap().clear();
        let reply = salvo::test::TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("previously-issued-token")
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(reply.status_code, Some(StatusCode::UNAUTHORIZED));
        assert_eq!(readiness.requests.lock().unwrap().len(), 1);
        assert!(auth.sessions.lock().await.is_empty());
        *readiness.statuses.lock().unwrap() = [403, 200].into();
        readiness.requests.lock().unwrap().clear();
        assert_eq!(
            login().send(&service).await.status_code,
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(readiness.requests.lock().unwrap().len(), 1);
        assert!(auth.sessions.lock().await.is_empty());
        worker.abort();
    }
    #[tokio::test]
    async fn login_rate_uses_socket_ip_and_ignores_forwarded_addresses() {
        use salvo::test::TestClient;
        let (auth, _, worker) = fixture().await;
        let rates = auth.rates.clone();
        let service = Service::new(auth.router());
        for n in 0..121 {
            let mut request = TestClient::post("http://example.test/hagency/api/login/token")
                .add_header("host", "example.test", true)
                .add_header("x-forwarded-for", format!("203.0.113.{}", n), true)
                .add_header("forwarded", format!("for=203.0.113.{n}"), true)
                .bearer_auth("personal-token")
                .json(&json!({"unexpected": n}))
                .build();
            *request.remote_addr_mut() = format!("198.51.100.5:{}", 30000 + n)
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into();
            let response = service.handle(request).await;
            assert_eq!(
                response.status_code,
                Some(if n < 120 {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::TOO_MANY_REQUESTS
                }),
                "attempt {n}"
            );
        }
        assert_eq!(
            rates.lock().await.len(),
            1,
            "source ports must not allocate buckets"
        );
        let mut mapped = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("personal-token")
            .json(&json!({}))
            .build();
        *mapped.remote_addr_mut() = "[::ffff:198.51.100.5]:32000"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        assert_eq!(
            service.handle(mapped).await.status_code,
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        let mut other = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("personal-token")
            .json(&json!({"unexpected": true}))
            .build();
        *other.remote_addr_mut() = "198.51.100.6:30000"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        assert_eq!(
            service.handle(other).await.status_code,
            Some(StatusCode::BAD_REQUEST)
        );
        worker.abort();
    }

    #[tokio::test]
    async fn malformed_logins_do_not_spend_the_sign_in_budget() {
        use salvo::test::TestClient;
        let (auth, _, worker) = fixture().await;
        let service = Service::new(auth.router());
        let from_peer = |mut request: Request| {
            *request.remote_addr_mut() = "198.51.100.5:30000"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into();
            request
        };
        for n in 0..600 {
            let request = if n % 2 == 0 {
                // No JSON content type.
                TestClient::post("http://example.test/hagency/api/login/token")
                    .add_header("host", "example.test", true)
                    .bearer_auth("personal-token")
                    .build()
            } else {
                // No usable bearer token.
                TestClient::post("http://example.test/hagency/api/login/token")
                    .add_header("host", "example.test", true)
                    .add_header("authorization", "Bearer bad token", true)
                    .json(&json!({}))
                    .build()
            };
            let status = service.handle(from_peer(request)).await.status_code;
            assert!(
                matches!(
                    status,
                    Some(StatusCode::UNSUPPORTED_MEDIA_TYPE | StatusCode::UNAUTHORIZED)
                ),
                "attempt {n}: {status:?}"
            );
        }
        let excess = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .build();
        assert_eq!(
            service.handle(from_peer(excess)).await.status_code,
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        let valid = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("personal-token")
            .json(&json!({}))
            .build();
        assert_eq!(
            service.handle(from_peer(valid)).await.status_code,
            Some(StatusCode::OK),
            "a well-formed sign-in keeps its own budget"
        );
        worker.abort();
    }

    #[tokio::test]
    async fn trusted_proxy_login_budgets_follow_the_forwarded_client() {
        use salvo::test::TestClient;
        let (mut auth, _, worker) = fixture().await;
        auth.trusted_proxies = Arc::new(["10.0.0.0/8".parse().unwrap()]);
        let rates = auth.rates.clone();
        let service = Service::new(auth.router());
        let attempt = |peer: &str, forwarded: &str| {
            let mut request = TestClient::post("http://example.test/hagency/api/login/token")
                .add_header("host", "example.test", true)
                .add_header("x-forwarded-for", forwarded, true)
                .bearer_auth("personal-token")
                .json(&json!({"unexpected": true}))
                .build();
            *request.remote_addr_mut() = peer.parse::<std::net::SocketAddr>().unwrap().into();
            service.handle(request)
        };
        for n in 0..120 {
            // The spoofed left-most entry varies; the proxy-appended one does not.
            let forwarded = format!("192.0.2.{n}, 203.0.113.7");
            assert_eq!(
                attempt("10.0.0.2:40000", &forwarded).await.status_code,
                Some(StatusCode::BAD_REQUEST)
            );
        }
        assert_eq!(
            attempt("10.0.0.3:40000", "203.0.113.7").await.status_code,
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        assert_eq!(
            attempt("10.0.0.2:40000", "203.0.113.8, 10.0.0.9")
                .await
                .status_code,
            Some(StatusCode::BAD_REQUEST),
            "another client behind the same proxies keeps its own budget"
        );
        let mut keys: Vec<_> = rates.lock().await.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["login:203.0.113.7", "login:203.0.113.8"]);
        worker.abort();
    }

    #[test]
    fn client_ip_trusts_forwarded_for_only_from_configured_proxies() {
        use header::HeaderValue;
        let ip = |value: &str| value.parse::<IpAddr>().unwrap();
        let resolve = |peer: &str, headers: &[&str], trusted: &[&str]| {
            let headers: Vec<HeaderValue> = headers
                .iter()
                .map(|value| HeaderValue::from_str(value).unwrap())
                .collect();
            let trusted: Vec<ipnet::IpNet> = trusted.iter().map(|n| n.parse().unwrap()).collect();
            client_ip(Some(ip(peer)), headers.iter(), &trusted).unwrap()
        };
        // No trusted proxies: forwarding headers are never read.
        assert_eq!(
            resolve("198.51.100.5", &["203.0.113.1"], &[]),
            ip("198.51.100.5")
        );
        // A spoofed chain from an untrusted peer is ignored.
        assert_eq!(
            resolve("198.51.100.5", &["203.0.113.1, 10.0.0.1"], &["10.0.0.0/8"]),
            ip("198.51.100.5")
        );
        // The right-most untrusted hop wins over client-supplied entries.
        assert_eq!(
            resolve(
                "10.0.0.2",
                &["192.0.2.66, 203.0.113.1, 10.0.0.9"],
                &["10.0.0.0/8"]
            ),
            ip("203.0.113.1")
        );
        // Repeated headers are one list in order; IPv4-mapped peers canonicalize.
        assert_eq!(
            resolve(
                "::ffff:10.0.0.2",
                &["192.0.2.66", "[2001:db8::1]:443, 10.0.0.9"],
                &["10.0.0.0/8"]
            ),
            ip("2001:db8::1")
        );
        // Missing or unreadable entries leave the request on the proxy's budget.
        assert_eq!(resolve("10.0.0.2", &[], &["10.0.0.0/8"]), ip("10.0.0.2"));
        assert_eq!(
            resolve("10.0.0.2", &["203.0.113.1, unknown"], &["10.0.0.0/8"]),
            ip("10.0.0.2")
        );
        assert_eq!(
            resolve(
                "10.0.0.2",
                &["203.0.113.1, junk, 10.0.0.9"],
                &["10.0.0.0/8"]
            ),
            ip("10.0.0.9")
        );
        // Only trusted hops: the left-most one is the client.
        assert_eq!(
            resolve("10.0.0.2", &["10.0.0.8, 10.0.0.9"], &["10.0.0.0/8"]),
            ip("10.0.0.8")
        );
        assert_eq!(client_ip(None, std::iter::empty(), &[]), None);
    }

    #[tokio::test]
    async fn fresh_login_wait_releases_the_shared_sign_in_pool() {
        use salvo::test::TestClient;
        let readiness = Arc::new(Readiness::default());
        let (auth, _, worker) = fixture_with_readiness(readiness.clone()).await;
        let held = auth
            .login_admission
            .clone()
            .acquire_many_owned(15)
            .await
            .unwrap();
        let service = Service::new(auth.router());
        let mut pending = Box::pin(
            TestClient::post("http://example.test/hagency/api/login/token")
                .add_header("host", "example.test", true)
                .add_header("x-hagency-fresh-oauth", "1", true)
                .bearer_auth("unready-token")
                .json(&json!({}))
                .send(&service),
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! {
                _ = &mut pending => panic!("readiness must still be pending"),
                _ = async {
                    while !readiness.requests.lock().unwrap().iter().any(|(_, token)| token == "Bearer unready-token") {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                } => {}
            }
        })
        .await
        .unwrap();
        assert_eq!(auth.login_admission.available_permits(), 1);
        assert_eq!(
            auth.fresh_login_admission.available_permits(),
            FRESH_LOGIN_SLOTS - 1
        );
        let signed_in = tokio::time::timeout(
            Duration::from_secs(1),
            TestClient::post("http://example.test/hagency/api/login/token")
                .add_header("host", "example.test", true)
                .bearer_auth("other-personal-token")
                .json(&json!({}))
                .send(&service),
        )
        .await
        .expect("a waiting fresh sign-in must not hold the shared pool");
        assert_eq!(signed_in.status_code, Some(StatusCode::OK));
        drop(held);
        let fresh = auth
            .fresh_login_admission
            .clone()
            .acquire_many_owned((FRESH_LOGIN_SLOTS - 1) as u32)
            .await
            .unwrap();
        assert_eq!(
            login().send(&service).await.status_code,
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        assert_eq!(auth.login_admission.available_permits(), 16);
        drop(fresh);
        drop(pending);
        worker.abort();
    }

    #[tokio::test]
    async fn login_concurrency_rejects_before_waiting_and_recovers_when_permits_release() {
        use salvo::test::TestClient;
        let (auth, _, worker) = fixture().await;
        let permits = auth
            .login_admission
            .clone()
            .acquire_many_owned(16)
            .await
            .unwrap();
        let service = Service::new(auth.router());
        let reply = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("personal-token")
            .json(&json!({"unexpected": true}))
            .send(&service)
            .await;
        assert_eq!(reply.status_code, Some(StatusCode::TOO_MANY_REQUESTS));
        drop(permits);
        let reply = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("personal-token")
            .json(&json!({"unexpected": true}))
            .send(&service)
            .await;
        assert_eq!(reply.status_code, Some(StatusCode::BAD_REQUEST));
        worker.abort();
    }

    #[tokio::test]
    async fn forwarded_headers_do_not_replace_browser_host_or_origin() {
        use salvo::test::TestClient;
        let (auth, _, worker) = fixture().await;
        let service = Service::new(auth.router());
        for forwarded_host in ["example.test", "foreign.test"] {
            let reply = TestClient::post("http://example.test/hagency/api/login/token")
                .add_header("host", "example.test", true)
                .add_header("origin", "http://example.test", true)
                .add_header("x-forwarded-host", forwarded_host, true)
                .bearer_auth("personal-token")
                .json(&json!({}))
                .send(&service)
                .await;
            assert_eq!(reply.status_code, Some(StatusCode::OK));
        }
        for (host, origin) in [
            ("foreign.test", "http://example.test"),
            ("example.test", "http://foreign.test"),
        ] {
            let reply = TestClient::post("http://example.test/hagency/api/login/token")
                .add_header("host", host, true)
                .add_header("origin", origin, true)
                .add_header("x-forwarded-host", "example.test", true)
                .bearer_auth("personal-token")
                .json(&json!({}))
                .send(&service)
                .await;
            assert_eq!(reply.status_code, Some(StatusCode::FORBIDDEN));
        }
        worker.abort();
    }
    #[tokio::test]
    async fn bff_get_pins_the_tab_session_when_shared_cookie_switches_accounts() {
        use salvo::test::{ResponseExt, TestClient};
        let (auth, _, worker) = fixture().await;
        let service = Service::new(auth.router());
        let mut login_a = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("personal-token")
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(login_a.status_code, Some(StatusCode::OK));
        let cookie_a = login_a.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let session_a: Value = login_a.take_json().await.unwrap();
        assert_eq!(session_a["userId"], "@owner:example.test");
        let response = TestClient::get("http://example.test/hagency/api/browser/v1/agents")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_a, true)
            .add_header("x-csrf-token", session_a["csrf"].as_str().unwrap(), true)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));

        // A second tab replaces the browser-wide HttpOnly cookie. The first
        // tab still holds only A's in-memory session/CSRF value.
        let mut login_b = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_a, true)
            .bearer_auth("other-personal-token")
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(login_b.status_code, Some(StatusCode::OK));
        let cookie_b = login_b.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let session_b: Value = login_b.take_json().await.unwrap();
        assert_eq!(session_b["userId"], "@other:example.test");
        assert_ne!(session_a["csrf"], session_b["csrf"]);
        let mut stale_tab = TestClient::get("http://example.test/hagency/api/browser/v1/agents")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_b, true)
            .add_header("x-csrf-token", session_a["csrf"].as_str().unwrap(), true)
            .send(&service)
            .await;
        assert_eq!(stale_tab.status_code, Some(StatusCode::FORBIDDEN));
        assert_eq!(
            stale_tab.take_json::<Value>().await.unwrap()["code"],
            "csrf_forbidden"
        );
        let missing_pin = TestClient::get("http://example.test/hagency/api/browser/v1/agents")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_b, true)
            .send(&service)
            .await;
        assert_eq!(missing_pin.status_code, Some(StatusCode::FORBIDDEN));
        let own_tab = TestClient::get("http://example.test/hagency/api/browser/v1/agents")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_b, true)
            .add_header("x-csrf-token", session_b["csrf"].as_str().unwrap(), true)
            .send(&service)
            .await;
        assert_eq!(own_tab.status_code, Some(StatusCode::OK));
        // Cookie restoration is deliberately separate from BFF actor authority.
        let mut restored = TestClient::get("http://example.test/hagency/api/session")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_b, true)
            .send(&service)
            .await;
        assert_eq!(restored.status_code, Some(StatusCode::OK));
        assert_eq!(
            restored.take_json::<Value>().await.unwrap()["userId"],
            "@other:example.test"
        );
        worker.abort();
    }

    #[tokio::test]
    async fn a_delayed_logout_response_cannot_overwrite_a_newer_login_cookie() {
        use salvo::test::{ResponseExt, TestClient};
        let (auth, _, worker) = fixture().await;
        let service = Service::new(auth.router());
        let cookie = |reply: &Response| {
            reply.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned()
        };
        let mut login_a = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .bearer_auth("personal-token")
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(login_a.status_code, Some(StatusCode::OK));
        let cookie_a = cookie(&login_a);
        let session_a: Value = login_a.take_json().await.unwrap();
        // Hold this prepared HTTP response until after the next login response
        // would have installed B's browser-wide cookie.
        let delayed_logout = TestClient::post("http://example.test/hagency/api/logout")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_a, true)
            .add_header("x-csrf-token", session_a["csrf"].as_str().unwrap(), true)
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(delayed_logout.status_code, Some(StatusCode::OK));
        let login_b = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_a, true)
            .bearer_auth("other-personal-token")
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(login_b.status_code, Some(StatusCode::OK));
        let cookie_b = cookie(&login_b);
        assert!(
            !delayed_logout.headers().contains_key(header::SET_COOKIE),
            "late logout must not clear a newer login's cookie"
        );
        let stale = TestClient::get("http://example.test/hagency/api/session")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_a, true)
            .send(&service)
            .await;
        assert_eq!(stale.status_code, Some(StatusCode::UNAUTHORIZED));
        let mut current = TestClient::get("http://example.test/hagency/api/session")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie_b, true)
            .send(&service)
            .await;
        assert_eq!(current.status_code, Some(StatusCode::OK));
        assert_eq!(
            current.take_json::<Value>().await.unwrap()["userId"],
            "@other:example.test"
        );
        worker.abort();
    }

    #[tokio::test]
    async fn cookie_identity_live_role_and_closed_routes() {
        use salvo::test::{ResponseExt, TestClient};
        let (auth, admin, worker) = fixture().await;
        let service = Service::new(auth.router());
        for path in [
            "api/fleets",
            "api/hafleets",
            "api/operations/call",
            "api/login",
            "api/login/token",
            "api/session",
            "api/logout",
            "api/browser/hagency/v1/agents",
            "_hagency/client/v1/fleets",
            "_palpo/miniapp/v1/call",
        ] {
            let response = TestClient::post(format!("http://example.test/{path}"))
                .json(&json!({}))
                .send(&service)
                .await;
            assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND), "{path}");
        }
        let mut login = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .add_header("authorization", "Bearer personal-token", true)
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(login.status_code, Some(StatusCode::OK));
        let cookie = login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert!(
            login
                .headers()
                .get(header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("HttpOnly; SameSite=Strict")
        );
        let session: Value = login.take_json().await.unwrap();
        assert_eq!(session["isAdmin"], true);
        assert!(session.get("outboundAvailable").is_none());
        admin.store(false, std::sync::atomic::Ordering::SeqCst);
        let mut check = TestClient::get("http://example.test/hagency/api/session")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie, true)
            .send(&service)
            .await;
        assert_eq!(check.status_code, Some(StatusCode::OK));
        assert_eq!(check.take_json::<Value>().await.unwrap()["isAdmin"], false);
        let mut listing = TestClient::get("http://example.test/hagency/api/browser/v1/agents")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie, true)
            .add_header("x-csrf-token", session["csrf"].as_str().unwrap(), true)
            .send(&service)
            .await;
        let listing_body = listing.take_json::<Value>().await.unwrap();
        assert_eq!(listing.status_code, Some(StatusCode::OK), "{listing_body}");
        let csrf = TestClient::post("http://example.test/hagency/api/browser/v1/agents/a_1/pause")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie, true)
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(csrf.status_code, Some(StatusCode::FORBIDDEN));
        for request in [
            TestClient::post("http://example.test/hagency/api/browser/v1/devices"),
            TestClient::post("http://example.test/hagency/api/browser/v1/agents"),
            TestClient::put(
                "http://example.test/hagency/api/browser/v1/agents/a_1/execution-device",
            ),
        ] {
            let hidden = request
                .add_header("host", "example.test", true)
                .add_header("cookie", &cookie, true)
                .add_header("x-csrf-token", session["csrf"].as_str().unwrap(), true)
                .json(&json!({}))
                .send(&service)
                .await;
            assert_eq!(hidden.status_code, Some(StatusCode::NOT_FOUND));
        }
        let cross = TestClient::post("http://example.test/hagency/api/login/token")
            .add_header("host", "example.test", true)
            .add_header("origin", "https://evil.test", true)
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(cross.status_code, Some(StatusCode::FORBIDDEN));
        let logout = TestClient::post("http://example.test/hagency/api/logout")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie, true)
            .add_header("x-csrf-token", session["csrf"].as_str().unwrap(), true)
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(logout.status_code, Some(StatusCode::OK));
        assert!(!logout.headers().contains_key(header::SET_COOKIE));
        let stale = TestClient::get("http://example.test/hagency/api/session")
            .add_header("host", "example.test", true)
            .add_header("cookie", &cookie, true)
            .send(&service)
            .await;
        assert_eq!(stale.status_code, Some(StatusCode::UNAUTHORIZED));
        worker.abort();
    }
}
