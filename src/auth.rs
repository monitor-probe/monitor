//! Sessions, the local emergency password, and GitHub single sign-on.
//!
//! GitHub is the primary sign-in path. The local password exists so that a
//! broken OAuth app or an unreachable github.com cannot lock the owner out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::api::{answer, fail};
use crate::{App, Shown};

pub const COOKIE: &str = "monitor_session";
const STATE_COOKIE: &str = "monitor_oauth_state";
/// Read by name in the panel's `Login.tsx`.
const FAILURE_COOKIE: &str = "monitor_login_error";
const SESSION_DAYS: i64 = 14;
/// Failed password attempts allowed per address before it is shut out.
const MAX_ATTEMPTS: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(900);

/// How many password checks may run concurrently.
///
/// argon2 is deliberately expensive: one attempt costs 19 MiB and a tenth of a
/// core-second. Unbounded, that cost becomes a lever rather than a defence --
/// the lockout below bounds attempts per address, but nothing bounds the number
/// of addresses, which on IPv6 is a /64 the caller already controls.
///
/// Fixed at one: any limit at or above what the machine can run concurrently is
/// no limit at all. argon2 saturates a core, so a gate of four on a three-core
/// hub never reached four in flight and admitted a flood untouched -- 570 MB
/// against a unit file allowing 256. At one, 633 of 640 attempts are refused.
/// Deriving it from the core count would reopen the hole on smaller machines.
///
/// Refused rather than queued: a queue admits the same flood, merely later. The
/// cost is that two simultaneous sign-ins require one to retry.
const PASSWORD_CHECKS: usize = 1;
static PASSWORD_GATE: Semaphore = Semaphore::const_new(PASSWORD_CHECKS);

pub fn sha256(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

pub fn random_token() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

pub fn hash_password(password: &str) -> Result<String> {
    let salt =
        SaltString::encode_b64(&rand::random::<[u8; 16]>()).map_err(|e| anyhow::anyhow!("salt: {e}"))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("hash password: {e}"))?
        .to_string())
}

fn verify_password(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored)
        .map(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
        .unwrap_or(false)
}

/// Per-address failure counter. The hub keeps two: one for the sign-in page,
/// one for agent registration (`App::registrations`).
pub struct Throttle {
    seen: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    /// How long a failure is remembered. A field rather than the constant so
    /// tests can observe a lockout expire without sleeping for 15 minutes.
    window: Duration,
}

impl Default for Throttle {
    fn default() -> Self {
        Self { seen: Mutex::default(), window: LOCKOUT }
    }
}

impl Throttle {
    /// An IPv6 visitor holds a whole /64, so the full address as key would be a
    /// fresh bucket per attempt.
    fn key(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & (!0u128 << 64)).into()),
            v4 => v4,
        }
    }

    pub(crate) fn locked(&self, ip: IpAddr) -> bool {
        let ip = Self::key(ip);
        let mut map = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&ip) {
            Some((n, since)) if since.elapsed() < self.window => *n >= MAX_ATTEMPTS,
            Some(_) => {
                map.remove(&ip);
                false
            }
            None => false,
        }
    }

    pub(crate) fn record_failure(&self, ip: IpAddr) {
        let ip = Self::key(ip);
        let mut map = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        // Addresses past their window are dropped here rather than allowed to
        // accumulate, which also restarts the count for a returning address.
        map.retain(|_, (_, since)| since.elapsed() < self.window);
        map.entry(ip).or_insert((0, Instant::now())).0 += 1;
    }

    pub(crate) fn clear(&self, ip: IpAddr) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).remove(&Self::key(ip));
    }
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
}

/// True when the request carries a live session cookie.
pub fn authed(app: &App, headers: &HeaderMap) -> bool {
    cookie_value(headers, COOKIE).is_some_and(|token| app.db.session_valid(&sha256(&token)))
}

fn set_cookie(name: &str, value: &str, max_age: i64, secure: bool) -> String {
    let mut cookie = format!("{name}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Digest of the caller's own session, so a session list can mark it.
pub fn current_session(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, COOKIE).map(|token| sha256(&token))
}

/// When a session with this expiry was issued. `issue_session` sets the expiry
/// to the issue time plus `SESSION_DAYS`, so this is exact rather than an
/// estimate; the two move together.
pub fn issued_at(expires_at: i64) -> i64 {
    expires_at - SESSION_DAYS * 86_400
}

/// The request's headers decide the Secure flag when the hub has no `--site`;
/// see `App::secure_cookies`.
pub fn issue_session(app: &App, headers: &HeaderMap) -> Result<String> {
    let token = random_token();
    app.db.create_session(&sha256(&token), Utc::now().timestamp() + SESSION_DAYS * 86_400)?;
    Ok(set_cookie(COOKIE, &token, SESSION_DAYS * 86_400, app.secure_cookies(headers)))
}

#[derive(Deserialize)]
pub struct LoginBody {
    password: String,
}

pub async fn login(
    State(app): State<crate::Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let ip = client_ip(&app, &headers, peer.ip());
    if app.throttle.locked(ip) {
        return answer(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，稍后再试");
    }
    // Held across the check below, which is its purpose.
    let Ok(_permit) = PASSWORD_GATE.try_acquire() else {
        return answer(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，稍后再试");
    };
    let Some(stored) = app.db.get("admin_password_hash") else {
        return answer(StatusCode::FORBIDDEN, "没有设置应急密码，无法用密码登录");
    };
    if !verify_password(&body.password, &stored) {
        app.throttle.record_failure(ip);
        return answer(StatusCode::UNAUTHORIZED, "密码错误");
    }
    app.throttle.clear(ip);
    match issue_session(&app, &headers) {
        Ok(cookie) => {
            crate::notify::signed_in(&app, "应急密码", ip);
            with_cookies(Json(serde_json::json!({"ok": true})), [cookie])
        }
        Err(e) => fail(e),
    }
}

pub async fn logout(State(app): State<crate::Shared>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_value(&headers, COOKIE) {
        let _ = app.db.drop_session(&sha256(&token));
    }
    with_cookies(
        Json(serde_json::json!({"ok": true})),
        [set_cookie(COOKIE, "", 0, app.secure_cookies(&headers))],
    )
}

/// Step one of the OAuth exchange: issue a state nonce and redirect the browser
/// to GitHub. The nonce returns in step two and must match.
pub async fn github_start(State(app): State<crate::Shared>, headers: HeaderMap) -> Response {
    let Some(client_id) = app.db.get("github_client_id").filter(|v| !v.is_empty()) else {
        return answer(StatusCode::PRECONDITION_FAILED, "没有配置 GitHub 登录");
    };
    let state = random_token();
    let url = format!(
        "https://github.com/login/oauth/authorize?client_id={client_id}&scope=read:user&state={state}"
    );
    with_cookies(Redirect::to(&url), [set_cookie(STATE_COOKIE, &state, 600, app.secure_cookies(&headers))])
}

/// Every field is optional. With required fields axum would reject a malformed
/// callback before the handler runs, returning a bare 400 and logging nothing;
/// GitHub also reports a refusal with `error` and no `code`.
#[derive(Deserialize, Default)]
pub struct Callback {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

pub async fn github_callback(
    State(app): State<crate::Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Response {
    // GitHub reports a refusal in the query string rather than the body.
    if let Some(error) = &query.error {
        let reason = query.error_description.as_deref().unwrap_or(error);
        let shown = if error == "access_denied" {
            "在 GitHub 上取消了授权"
        } else {
            "GitHub 拒绝了这次登录，原因见 hub 日志"
        };
        return unverified(
            &app,
            &headers,
            // Quoted: anyone can send this query string, and a newline in it
            // would print a line of their own into the hub's log.
            anyhow!("GitHub returned {error:?}: {reason:?}").context(Shown(shown.into())),
        );
    }
    // Reject a callback the browser did not initiate.
    let state = query.state.as_deref().unwrap_or_default();
    if state.is_empty() || cookie_value(&headers, STATE_COOKIE).as_deref() != Some(state) {
        let e = anyhow!("no state this browser was given");
        return unverified(&app, &headers, e.context(Shown("登录已过期，请从登录页重新开始".into())));
    }
    let Some(code) = query.code.as_deref().filter(|c| !c.is_empty()) else {
        let e = anyhow!("no authorization code");
        return unverified(&app, &headers, e.context(Shown("GitHub 没有返回授权码，请重新登录".into())));
    };
    let access = match exchange(&app, code).await {
        Ok(access) => access,
        Err(e) => return unverified(&app, &headers, e),
    };
    let user = match identify(&app, &access).await {
        Ok(user) => user,
        Err(e) => return sign_in_failed(&app, &headers, e),
    };
    let session = match issue_session(&app, &headers) {
        Ok(cookie) => cookie,
        Err(e) => return sign_in_failed(&app, &headers, e),
    };
    app.github_callbacks.succeeded();
    crate::notify::signed_in(&app, &format!("GitHub {user}"), client_ip(&app, &headers, peer.ip()));
    with_cookies(Redirect::to("/admin/nodes"), [clear_state(&app, &headers), session])
}

/// Redirects the browser back to the sign-in page with the reason, rather than
/// leaving a bare 401 at a callback URL offering no way forward. The reason is
/// the error's [`Shown`] message, the same rule `api::fail` applies.
fn sign_in_failed(app: &App, headers: &HeaderMap, e: anyhow::Error) -> Response {
    // A rejected sign-in must leave a server-side record; the browser sees only
    // the redirect.
    warn!("GitHub sign-in rejected: {e:#}");
    back_to_sign_in(app, headers, &e)
}

/// [`sign_in_failed`] for a callback refused before GitHub named an account:
/// anyone can send one, as often as they like, so it is logged through
/// [`App::github_callbacks`].
fn unverified(app: &App, headers: &HeaderMap, e: anyhow::Error) -> Response {
    app.github_callbacks.failed((), &e);
    back_to_sign_in(app, headers, &e)
}

fn back_to_sign_in(app: &App, headers: &HeaderMap, e: &anyhow::Error) -> Response {
    let reason = e.downcast_ref::<Shown>().map_or(crate::api::INTERNAL, |shown| shown.0.as_str());
    let cookie = failure_cookie(reason, app.secure_cookies(headers));
    with_cookies(Redirect::to("/admin/nodes"), [clear_state(app, headers), cookie])
}

/// Carries a failed sign-in's reason to the sign-in page, which reads it once
/// and deletes it. A query string would let any link print text of its choosing
/// in red on the panel's own sign-in page; a site on another domain cannot set a
/// cookie for this one. Readable by script, scoped to the panel, and
/// short-lived so a later visit does not show a stale reason. The panel deletes
/// it by writing the same name and Path.
fn failure_cookie(reason: &str, secure: bool) -> String {
    let mut cookie = format!("{FAILURE_COOKIE}={}; SameSite=Lax; Path=/admin; Max-Age=60", urlencode(reason));
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

fn clear_state(app: &App, headers: &HeaderMap) -> String {
    set_cookie(STATE_COOKIE, "", 0, app.secure_cookies(headers))
}

/// Attaches several `Set-Cookie` headers to one response. An array of header
/// tuples is unsuitable: axum applies those with `HeaderMap::insert`, so a
/// second `Set-Cookie` replaces the first. Empty entries are skipped.
pub fn with_cookies<const N: usize>(response: impl IntoResponse, cookies: [String; N]) -> Response {
    let mut response = response.into_response();
    for cookie in cookies {
        if cookie.is_empty() {
            continue;
        }
        match cookie.parse() {
            Ok(value) => {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            Err(e) => return fail(e),
        }
    }
    response
}

/// Percent-encodes everything outside the unreserved set, sufficient for
/// placing an arbitrary message in a cookie value or a query string.
fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// What a sign-in says when a request to GitHub fails: unanswered is the hub's
/// network, an answer that does not decode is GitHub's.
fn github_failed(e: reqwest::Error) -> anyhow::Error {
    let shown = if e.is_decode() {
        "GitHub 的回复无法识别，稍后重新登录"
    } else {
        "hub 连不上 GitHub，检查它的网络后重新登录"
    };
    anyhow::Error::from(e).context(Shown(shown.into()))
}

/// Exchanges the code for an access token. A failure here names no GitHub
/// account: a made-up code fails the same way.
async fn exchange(app: &App, code: &str) -> Result<String> {
    let (Some(id), Some(secret)) = (app.db.get("github_client_id"), app.db.get("github_client_secret"))
    else {
        refuse!("没有配置 GitHub 登录");
    };
    let allowed = allowed_logins(&app.db.get("github_allowed_users").unwrap_or_default());
    if allowed.is_empty() {
        // Without an allow list, any GitHub account could sign in.
        refuse!("没有设置允许登录的 GitHub 用户");
    }

    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: Option<String>,
        error_description: Option<String>,
    }
    let token: TokenResponse = app
        .http
        .post("https://github.com/login/oauth/access_token")
        .header(header::ACCEPT, "application/json")
        .json(&serde_json::json!({"client_id": id, "client_secret": secret, "code": code}))
        .send()
        .await
        .map_err(github_failed)?
        .json()
        .await
        .map_err(github_failed)?;
    let Some(access) = token.access_token else {
        // Typically an expired code, or a client secret that no longer matches.
        let reason = token.error_description.unwrap_or_else(|| "no access token".into());
        return Err(anyhow!(reason)
            .context(Shown("GitHub 没有发放令牌，检查 Client Secret 是否正确后重新登录".into())));
    };
    Ok(access)
}

/// Checks the account `access` belongs to against the allow list, returning the
/// accepted login.
async fn identify(app: &App, access: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct GithubUser {
        login: String,
        id: i64,
    }
    let response = app
        .http
        .get("https://api.github.com/user")
        .header(header::AUTHORIZATION, format!("Bearer {access}"))
        .header(header::USER_AGENT, "monitor-hub")
        .send()
        .await
        .map_err(github_failed)?;
    let status = response.status();
    let body = response.text().await.map_err(github_failed)?;
    // Decoding an error page into GithubUser would report "missing field login"
    // instead of GitHub's actual message.
    let user: GithubUser = serde_json::from_str(&body)
        .with_context(|| format!("user response ({status}): {}", body.chars().take(200).collect::<String>()))
        .context(Shown(format!("GitHub 没有返回用户信息（HTTP {}），重新登录再试", status.as_u16())))?;

    admit(app, &user.login, &user.id.to_string())?;
    info!("GitHub sign-in accepted for {}", user.login);
    Ok(user.login)
}

/// Admits a GitHub account whose login the allow list names, provided it is the
/// account that login first signed in as. `Db::bind_github` decides both under
/// the writer lock; this turns its answer into the reason the sign-in page shows.
fn admit(app: &App, login: &str, account: &str) -> Result<()> {
    match app.db.bind_github(&login.to_lowercase(), account)? {
        None => {
            // The list stays in the log and out of the reason, which the sign-in
            // page shows: any GitHub account can reach that page, and a reason
            // carrying the allow list would disclose the accounts worth phishing.
            let list = app.db.get("github_allowed_users").unwrap_or_default();
            warn!("GitHub user {login} is not on the allowed list {list:?}");
            refuse!("GitHub 用户 {login} 不在允许登录的名单里");
        }
        Some(bound) if bound != account => {
            warn!(
                "GitHub user {login} is account {account}, but the name first signed in as account {bound}"
            );
            refuse!(
                "GitHub 用户 {login} 已经不是第一次登录时的那个账号。如果账号确实重建过，先把它从允许名单里删掉并保存，再加回来"
            );
        }
        Some(_) => Ok(()),
    }
}

/// The GitHub account each listed login belonged to when it first signed in,
/// as `login:id` pairs. The list names logins, and a renamed or deleted
/// account leaves its login free for anyone to register.
pub const GITHUB_IDS: &str = "github_user_ids";

/// The logins of the allow list, in the case GitHub ignores.
pub fn allowed_logins(list: &str) -> Vec<String> {
    list.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect()
}

pub fn bound_id<'a>(ids: &'a str, login: &str) -> Option<&'a str> {
    ids.split(',').filter_map(|pair| pair.split_once(':')).find(|(l, _)| *l == login).map(|(_, id)| id)
}

/// `ids` without the logins `list` no longer allows, so a login removed and
/// added back binds afresh on its next sign-in.
pub fn keep_listed(ids: &str, list: &str) -> String {
    let allowed = allowed_logins(list);
    ids.split(',')
        .filter(|pair| pair.split_once(':').is_some_and(|(l, _)| allowed.iter().any(|a| a == l)))
        .collect::<Vec<_>>()
        .join(",")
}

/// Peer address, or the last hop in X-Forwarded-For when the request arrived
/// through a local reverse proxy. Used for throttling and the sign-in
/// notification, never for authorization.
///
/// The header is honoured only when the peer is itself local. Otherwise a
/// caller could mint a fresh identity per request, bypassing the lockout and
/// growing the throttle map without bound.
///
/// The last value is taken, not the first. Each documented proxy puts the
/// address it observed last: nginx's `$proxy_add_x_forwarded_for` appends it to
/// whatever the caller sent, and caddy's `reverse_proxy` replaces the header
/// from a peer outside `trusted_proxies`. A value the caller supplies thus
/// never reaches the tail. Reading the head would return control of the
/// lockout to the caller: rotating the header makes every attempt a fresh
/// address, and writing the operator's address locks them out of the sign-in
/// page.
///
/// A second trusted proxy in front of the local one places its own address at
/// the tail instead. No single value in this header identifies the client, so
/// such a deployment must have its edge write the client address.
///
/// With `origin_cdn_only` on, the operator states that nothing but a CDN or
/// tunnel can reach the hub, and the peer no longer matters: the visitor is
/// `CF-Connecting-IP`, which Cloudflare overwrites, else the rightmost public
/// address in `X-Forwarded-For`, past any private hops a local proxy appended.
/// Rightmost, because a CDN appends what it saw and everything before that is
/// the caller's. Behind a public proxy of the operator's own the tail is still
/// that proxy's address, which its realip setting turns into the visitor. The
/// operator's statement is theirs to have made true -- a tunnel with no public
/// port, a secret header the CDN adds and the proxy requires -- and with it
/// untrue the caller writes its own address and the lockout means nothing.
///
/// Both addresses are canonicalized: the default dual-stack `[::]` listener
/// reports IPv4 peers, 127.0.0.1 included, as `::ffff:a.b.c.d`, which no IPv6
/// range below recognizes as local.
pub fn client_ip(app: &crate::App, headers: &HeaderMap, peer: IpAddr) -> IpAddr {
    if app.db.get("origin_cdn_only").as_deref() == Some("on") {
        let visitor = written(headers, "cf-connecting-ip").next();
        if let Some(ip) = visitor.or_else(|| written(headers, "x-forwarded-for").last()) {
            return ip;
        }
    }
    let peer = peer.to_canonical();
    if !behind_local_proxy(peer) {
        return peer;
    }
    // The last line: a proxy that adds a line of its own, HAProxy's
    // `option forwardfor` for one, leaves the caller's lines ahead of it.
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(entry)
        .map_or(peer, |ip| ip.to_canonical())
}

/// One entry of a forwarding header. Some proxies, Azure's gateways among
/// them, add the port: `1.2.3.4:5678`, `[2001:db8::1]:443`. Unparsed, such an
/// entry would fall back to the proxy's address, one throttle key for every
/// visitor.
fn entry(v: &str) -> Option<IpAddr> {
    let v = v.trim();
    v.parse()
        .ok()
        .or_else(|| v.parse::<std::net::SocketAddr>().ok().map(|s| s.ip()))
        .or_else(|| v.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
}

/// The public addresses written in a header, in order, however many lines and
/// commas it spans. Private and unparseable entries are passed over.
fn written<'a>(headers: &'a HeaderMap, name: &str) -> impl Iterator<Item = IpAddr> + 'a {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(entry)
        .map(|ip| ip.to_canonical())
        .filter(|ip| crate::agent_ws::public(*ip))
}

/// Where a node's connection came from: its exit on the panel, and the address
/// its country falls back to. Called only once the node's token has checked out.
///
/// What a proxy in front of the hub says, believed: `CF-Connecting-IP` if there
/// is one, else the first public address in `X-Forwarded-For`, which is where a
/// CDN puts the address it received the connection from. Behind a CDN,
/// `client, edge` is thus the client with nothing configured, where
/// [`client_ip`] sees the edge.
///
/// That would be no way to read a throttle's key, which anyone can write to
/// lock others out or to slip past a lockout. Here a forged value costs the
/// forger only a wrong address beside their own node: a token holder reports
/// any public address of its own in the hello already, and the country lookup
/// follows what was believed, as it did for `CF-Connecting-IP`.
pub fn node_ip(app: &crate::App, headers: &HeaderMap, peer: IpAddr) -> IpAddr {
    let written_by_proxy = written(headers, "cf-connecting-ip").next();
    written_by_proxy
        .or_else(|| written(headers, "x-forwarded-for").next())
        .unwrap_or_else(|| client_ip(app, headers, peer))
}

/// Loopback or a private network, where a reverse proxy resides.
fn behind_local_proxy(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        // Unique-local (fc00::/7) and link-local (fe80::/10); the stable
        // standard library provides no predicate for either.
        IpAddr::V6(v6) => {
            let head = v6.segments()[0];
            v6.is_loopback() || head & 0xfe00 == 0xfc00 || head & 0xffc0 == 0xfe80
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forwarded_entry_may_carry_a_port_or_brackets() {
        for (written, ip) in [
            ("1.2.3.4", Some("1.2.3.4")),
            ("1.2.3.4:5678", Some("1.2.3.4")),
            ("[2001:db8::1]:443", Some("2001:db8::1")),
            ("[2001:db8::1]", Some("2001:db8::1")),
            (" 2001:db8::1 ", Some("2001:db8::1")),
            ("unknown", None),
        ] {
            assert_eq!(entry(written), ip.map(|ip| ip.parse().unwrap()), "{written}");
        }
    }

    #[test]
    fn a_password_round_trips_fails_closed_and_never_repeats_a_salt() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("Correct horse battery staple", &hash));
        assert!(!verify_password("", &hash));
        // A corrupt or empty stored hash must fail closed.
        assert!(!verify_password("anything", "not-a-hash"));
        assert!(!verify_password("anything", ""));
        // The salt is per hash, so cracking one row does not reveal every other
        // row sharing that password.
        assert_ne!(hash_password("same").unwrap(), hash_password("same").unwrap());
    }

    /// One address through the full lockout lifecycle: attempts up to the limit
    /// are allowed, the next locks the address out, the window expires on its
    /// own, and a success clears it early. The window is shortened so expiry is
    /// reachable within the test.
    #[test]
    fn a_lockout_lands_expires_on_its_own_and_clears_on_success() {
        let window = Duration::from_millis(60);
        let t = Throttle { window, ..Default::default() };
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let other: IpAddr = "203.0.113.8".parse().unwrap();
        let stale: IpAddr = "203.0.113.9".parse().unwrap();
        let held = || t.seen.lock().unwrap().len();

        t.record_failure(stale);
        for _ in 0..MAX_ATTEMPTS {
            assert!(!t.locked(ip), "attempts up to the limit are still allowed");
            t.record_failure(ip);
        }
        assert!(t.locked(ip), "the attempt past the limit is shut out");
        assert!(!t.locked(other), "the lockout must not spread to other addresses");

        // A lockout is a delay rather than a ban: the address is readmitted
        // automatically.
        std::thread::sleep(window * 2);
        assert!(!t.locked(ip), "an expired lockout must lift on its own");

        // `stale` is never queried, so only the sweep on entry can remove it.
        // Without it the map grows by one entry per address presented, for the
        // life of the process.
        assert_eq!(held(), 1, "the expired lockout is gone, stale is still held");
        t.record_failure(other);
        assert_eq!(held(), 1, "the stale address is swept, not carried");

        // A correct password clears the count, so two typos do not make the next
        // mistake a lockout.
        t.clear(other);
        assert_eq!(held(), 0);
    }

    /// The binding rules are `Db::bind_github`'s and tested there. What `admit`
    /// adds is the case GitHub ignores, and refusals whose reason, which any
    /// GitHub account can be shown, names neither the list nor the bound account.
    #[test]
    fn github_admits_only_a_listed_name_and_only_the_account_it_first_bound() {
        let app = shared();
        app.db.set_github_allowed("Alice,bob").unwrap();
        let refused = |login: &str, account| {
            let e = admit(&app, login, account).expect_err(login);
            e.downcast_ref::<Shown>().expect("a reason for the sign-in page").0.to_lowercase()
        };

        assert!(admit(&app, "ALICE", "1001").is_ok(), "a listed name signs in whatever its case");
        assert!(admit(&app, "alice", "1001").is_ok(), "and its account returns");
        let reason = refused("alice", "2002");
        assert!(reason.contains("不是第一次登录时的那个账号") && !reason.contains("1001"), "{reason}");
        let reason = refused("mallory", "3003");
        assert!(reason.contains("mallory 不在允许登录的名单里"), "{reason}");
        assert!(!reason.contains("alice") && !reason.contains("bob"), "{reason}");
    }

    /// Taken by every test that passes through `PASSWORD_GATE`, which is
    /// process-wide: one holding every permit would refuse a parallel login.
    static GATE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn shared() -> crate::Shared {
        std::sync::Arc::new(crate::App::for_test(crate::db::Db::open(":memory:").unwrap()))
    }

    fn peer() -> ConnectInfo<std::net::SocketAddr> {
        ConnectInfo("198.51.100.7:40000".parse().unwrap())
    }

    #[tokio::test]
    async fn a_password_signs_in_only_when_it_matches_and_signing_out_ends_the_session() {
        let _gate = GATE_TESTS.lock().await;
        let app = shared();
        app.db.replace_password(&hash_password("the-right-password").unwrap()).unwrap();
        let attempt = |password: &str| {
            let body = Json(LoginBody { password: password.into() });
            login(State(app.clone()), peer(), HeaderMap::new(), body)
        };

        let wrong = attempt("a-wrong-password").await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        assert!(wrong.headers().get(header::SET_COOKIE).is_none(), "a wrong password earns no session");

        let right = attempt("the-right-password").await;
        assert_eq!(right.status(), StatusCode::OK);
        let cookie = right.headers()[header::SET_COOKIE].to_str().unwrap().to_owned();
        assert!(cookie.contains(&format!("Max-Age={}", SESSION_DAYS * 86_400)), "{cookie}");
        let token = cookie.split(';').next().unwrap().split_once('=').unwrap().1;
        assert!(app.db.session_valid(&sha256(token)));
        let issued = issued_at(app.db.sessions().unwrap()[0].1);
        assert!((Utc::now().timestamp() - issued).abs() < 60, "valid for {SESSION_DAYS} days from now");

        let mut signed_in = HeaderMap::new();
        signed_in.insert(header::COOKIE, format!("{COOKIE}={token}").parse().unwrap());
        logout(State(app.clone()), signed_in).await;
        assert!(!app.db.session_valid(&sha256(token)), "signing out ends the session server-side");
    }

    /// The state check precedes any request to GitHub, so a callback the
    /// browser did not start is turned back with that reason and nothing else.
    #[tokio::test]
    async fn a_callback_the_browser_did_not_start_signs_nobody_in() {
        let app = shared();
        for (state, cookie) in
            [(Some("abc"), None), (Some("abc"), Some("xyz")), (None, Some("abc")), (Some(""), Some(""))]
        {
            let mut headers = HeaderMap::new();
            if let Some(cookie) = cookie {
                headers.insert(header::COOKIE, format!("{STATE_COOKIE}={cookie}").parse().unwrap());
            }
            let query =
                Callback { code: Some("code".into()), state: state.map(Into::into), ..Default::default() };
            let res = github_callback(State(app.clone()), peer(), headers, Query(query)).await;
            assert_eq!(res.headers()[header::LOCATION], "/admin/nodes", "{state:?} {cookie:?}");
            let set: Vec<_> =
                res.headers().get_all(header::SET_COOKIE).iter().map(|c| c.to_str().unwrap()).collect();
            assert!(!set.iter().any(|c| c.starts_with(&format!("{COOKIE}="))));
            let reason = format!("{FAILURE_COOKIE}={}", urlencode("登录已过期，请从登录页重新开始"));
            let failure = set
                .iter()
                .find(|c| c.starts_with(&format!("{reason};")))
                .expect("the reason rides in a cookie");
            // The sign-in page reads it from script, on the panel's path only.
            assert!(!failure.contains("HttpOnly") && failure.contains("; Path=/admin;"), "{failure}");
        }
    }

    /// A callback refused before GitHub names an account carries its own reason
    /// back, ends the sign-in it belonged to and joins the one recurring
    /// failure. The `error` cases are refused before the state is checked; the
    /// others pass that check. An unconfigured hub refuses before any request to
    /// GitHub, so a real code reaches `exchange` without touching the network.
    #[tokio::test]
    async fn a_callback_refused_before_github_names_an_account_carries_its_own_reason() {
        let app = shared();
        let cases = [
            (
                Callback { error: Some("access_denied".into()), ..Default::default() },
                "在 GitHub 上取消了授权",
            ),
            (
                Callback { error: Some("redirect_uri_mismatch".into()), ..Default::default() },
                "GitHub 拒绝了这次登录，原因见 hub 日志",
            ),
            (Callback { code: None, ..Default::default() }, "GitHub 没有返回授权码，请重新登录"),
            (
                Callback { code: Some(String::new()), ..Default::default() },
                "GitHub 没有返回授权码，请重新登录",
            ),
            (Callback { code: Some("code".into()), ..Default::default() }, "没有配置 GitHub 登录"),
        ];
        for (n, (query, reason)) in cases.into_iter().enumerate() {
            let query = Callback { state: Some("abc".into()), ..query };
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, format!("{STATE_COOKIE}=abc").parse().unwrap());
            let res = github_callback(State(app.clone()), peer(), headers, Query(query)).await;
            assert_eq!(res.headers()[header::LOCATION], "/admin/nodes", "{reason}");
            let set: Vec<_> =
                res.headers().get_all(header::SET_COOKIE).iter().map(|c| c.to_str().unwrap()).collect();
            assert!(!set.iter().any(|c| c.starts_with(&format!("{COOKIE}="))), "{reason}");
            let expected = format!("{FAILURE_COOKIE}={};", urlencode(reason));
            assert!(set.iter().any(|c| c.starts_with(&expected)), "{reason}: {set:?}");
            let cleared = format!("{STATE_COOKIE}=;");
            assert!(
                set.iter().any(|c| c.starts_with(&cleared) && c.contains("Max-Age=0")),
                "{reason}: {set:?}"
            );
            assert_eq!(app.github_callbacks.failures(), n as u64 + 1, "{reason}");
        }
    }

    /// The gate must refuse rather than queue: a queue admits the same flood,
    /// and each attempt that lands costs 19 MiB which remains in a thread's
    /// arena for the life of the process.
    #[tokio::test]
    async fn the_password_gate_refuses_a_flood_rather_than_queueing_it() {
        let _gate = GATE_TESTS.lock().await;
        let held: Vec<_> =
            (0..PASSWORD_CHECKS).map(|_| PASSWORD_GATE.try_acquire().expect("up to the limit")).collect();
        assert!(PASSWORD_GATE.try_acquire().is_err(), "the attempt past the limit must be refused");
        drop(held);
        assert!(PASSWORD_GATE.try_acquire().is_ok(), "permits come back when the checks finish");
    }

    /// Both ends of the same redirect: every form GitHub can send must parse,
    /// or it never reaches the handler and can be neither logged nor explained,
    /// and the reason sent back must survive encoding.
    #[test]
    fn every_callback_shape_parses_and_a_failure_reason_survives_the_round_trip() {
        let parse = |q: &str| serde_urlencoded::from_str::<Callback>(q);

        let ok = parse("code=abc&state=xyz").expect("the happy path");
        assert_eq!(ok.code.as_deref(), Some("abc"));
        assert_eq!(ok.state.as_deref(), Some("xyz"));

        // GitHub reports a refusal with no code.
        let denied = parse("error=access_denied&error_description=the+user+said+no&state=xyz")
            .expect("a refusal must parse, not 400");
        assert_eq!(denied.error.as_deref(), Some("access_denied"));
        assert_eq!(denied.error_description.as_deref(), Some("the user said no"));
        assert!(denied.code.is_none());

        // Truncated or empty callbacks must still reach the handler.
        assert!(parse("state=xyz").is_ok());
        assert!(parse("").is_ok());

        // Anything that would escape a cookie value or query string must be
        // encoded, or the reason arrives truncated at the first stray separator.
        assert_eq!(urlencode("a&b=c#d"), "a%26b%3Dc%23d");
        assert_eq!(urlencode("用户"), "%E7%94%A8%E6%88%B7");
        let reason = "no allowed GitHub users configured (a&b=c)";
        let back = parse(&format!("error={}", urlencode(reason))).expect("a reason must parse");
        assert_eq!(back.error.as_deref(), Some(reason), "the whole reason comes back");
    }

    /// A session cookie's round trip: the flags it is issued with, sharing a
    /// response with a second cookie, and being extracted from the single header
    /// the browser returns them in.
    #[test]
    fn a_session_cookie_goes_out_locked_down_alongside_others_and_parses_back() {
        let session = set_cookie(COOKIE, "abc123", 3_600, true);
        assert!(session.contains("HttpOnly") && session.contains("SameSite=Lax"));
        assert!(session.contains("Secure"));
        assert!(!set_cookie(COOKIE, "abc123", 3_600, false).contains("Secure"));

        // axum applies an array of header tuples with insert(), keeping only the
        // last Set-Cookie; this helper appends instead.
        let response = with_cookies(StatusCode::OK, [session, set_cookie(STATE_COOKIE, "s", 0, true)]);
        let set: Vec<_> = response.headers().get_all(header::SET_COOKIE).iter().collect();
        assert_eq!(set.len(), 2, "both cookies must reach the browser");
        // Empty entries are skipped rather than emitting a blank header.
        let response = with_cookies(StatusCode::OK, ["a=1".to_owned(), String::new()]);
        assert_eq!(response.headers().get_all(header::SET_COOKIE).iter().count(), 1);

        // And back: the browser returns them all in a single header.
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "other=1; monitor_session=abc123; x=2".parse().unwrap());
        assert_eq!(cookie_value(&h, COOKIE).as_deref(), Some("abc123"));
        assert_eq!(cookie_value(&h, "missing"), None);
        assert_eq!(cookie_value(&HeaderMap::new(), COOKIE), None);
    }

    #[test]
    fn forwarded_header_is_trusted_only_behind_a_local_proxy() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let app = crate::App::for_test(crate::db::Db::open(":memory:").unwrap());
        let xff = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-for", v.parse().unwrap());
            h
        };

        // Nothing arrived with the request: the proxy appended the single
        // address it observed, which is the entire header.
        assert_eq!(client_ip(&app, &xff("198.51.100.9"), ip("127.0.0.1")).to_string(), "198.51.100.9");

        // The caller supplied a header of its own. Both documented proxies
        // append, so the fabricated value sits at the head and the proxy's
        // observation at the tail; reading the head would let a caller choose its
        // own throttle bucket each request, or claim the operator's address.
        let forged = xff("10.0.0.2, 198.51.100.9");
        for peer in ["127.0.0.1", "10.0.0.1", "::1", "fd00::1", "fe80::1"] {
            assert_eq!(client_ip(&app, &forged, ip(peer)).to_string(), "198.51.100.9", "{peer}");
        }

        // A dual-stack `[::]` listener reports an IPv4 proxy as `::ffff:a.b.c.d`,
        // which is the same local peer.
        assert_eq!(client_ip(&app, &forged, ip("::ffff:172.18.0.4")).to_string(), "198.51.100.9");
        assert_eq!(client_ip(&app, &HeaderMap::new(), ip("::ffff:203.0.113.5")), ip("203.0.113.5"));

        // A proxy that adds a line of its own puts it after the caller's.
        let mut lines = HeaderMap::new();
        lines.append("x-forwarded-for", "10.0.0.2".parse().unwrap());
        lines.append("x-forwarded-for", "198.51.100.9".parse().unwrap());
        assert_eq!(client_ip(&app, &lines, ip("127.0.0.1")).to_string(), "198.51.100.9");

        // Directly from the internet the entire header is caller-supplied, and
        // honouring any part of it bypasses the lockout.
        assert_eq!(client_ip(&app, &forged, ip("203.0.113.5")), ip("203.0.113.5"));
        assert_eq!(client_ip(&app, &forged, ip("2001:db8::5")), ip("2001:db8::5"));
        // No header at all: the peer address is used.
        assert_eq!(client_ip(&app, &HeaderMap::new(), ip("10.0.0.1")), ip("10.0.0.1"));

        // Cloudflare in front of the local proxy: the tail is its edge. The
        // throttle stays on it, as anyone on Cloudflare's network can write
        // CF-Connecting-IP; a node's address follows the header.
        let mut edge = xff("10.0.0.2, 203.0.113.7, 162.158.88.126");
        edge.insert("cf-connecting-ip", "::ffff:203.0.113.7".parse().unwrap());
        assert_eq!(client_ip(&app, &edge, ip("127.0.0.1")), ip("162.158.88.126"));
        assert_eq!(node_ip(&app, &edge, ip("127.0.0.1")), ip("203.0.113.7"));
        // Without the header a node's address is the first public one in the
        // list, private hops ahead of it passed over.
        assert_eq!(node_ip(&app, &forged, ip("127.0.0.1")), ip("198.51.100.9"));
        // And with no proxy to speak of, there is nothing else to go by.
        assert_eq!(node_ip(&app, &HeaderMap::new(), ip("203.0.113.5")), ip("203.0.113.5"));
        assert_eq!(node_ip(&app, &xff("10.0.0.2"), ip("203.0.113.5")), ip("203.0.113.5"));
    }

    /// Behind a CDN a node's address is the first public one of the list, where
    /// the throttle's key stays the edge. Whatever else is written ahead of it is
    /// the node's to choose.
    #[test]
    fn a_nodes_address_sees_through_a_cdn_edge_and_the_throttle_does_not() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let app = crate::App::for_test(crate::db::Db::open(":memory:").unwrap());
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "198.51.100.77, 162.158.88.126".parse().unwrap());
        for peer in ["127.0.0.1", "10.0.0.1", "162.158.88.126"] {
            assert_eq!(node_ip(&app, &h, ip(peer)), ip("198.51.100.77"), "{peer}");
        }
        assert_eq!(client_ip(&app, &h, ip("127.0.0.1")), ip("162.158.88.126"));
        assert_eq!(client_ip(&app, &h, ip("162.158.88.126")), ip("162.158.88.126"));
        // A list with nothing public in it falls back to the throttle's rule.
        let mut junk = HeaderMap::new();
        junk.insert("x-forwarded-for", "nonsense, 10.0.0.9".parse().unwrap());
        assert_eq!(node_ip(&app, &junk, ip("127.0.0.1")), ip("10.0.0.9"));
    }

    /// With the origin declared reachable by a CDN only, the visitor is what the
    /// CDN wrote, and what the caller put ahead of it never chooses the key.
    #[test]
    fn with_the_origin_declared_cdn_only_the_visitor_is_the_address() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let app = crate::App::for_test(crate::db::Db::open(":memory:").unwrap());
        let xff = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-for", v.parse().unwrap());
            h
        };
        // A tunnel, then the local proxy that appended the tunnel's address,
        // behind a caller-written prefix: the CDN's entry is the one to take.
        let tunnel = xff("192.0.2.1, 198.51.100.77, 127.0.0.1");
        // Off, and not set at all, is the strict rule.
        assert_eq!(client_ip(&app, &tunnel, ip("127.0.0.1")), ip("127.0.0.1"));
        app.db.set("origin_cdn_only", "off").unwrap();
        assert_eq!(client_ip(&app, &tunnel, ip("127.0.0.1")), ip("127.0.0.1"));

        app.db.set("origin_cdn_only", "on").unwrap();
        for peer in ["127.0.0.1", "10.0.0.1", "162.158.88.126"] {
            assert_eq!(client_ip(&app, &tunnel, ip(peer)), ip("198.51.100.77"), "{peer}");
        }
        // The tunnel straight into the hub.
        assert_eq!(client_ip(&app, &xff("192.0.2.1, 198.51.100.77"), ip("127.0.0.1")), ip("198.51.100.77"));
        // Cloudflare writes the header itself, whatever the list says.
        let mut cf = xff("192.0.2.1, 198.51.100.77, 162.158.88.126");
        cf.insert("cf-connecting-ip", "198.51.100.88".parse().unwrap());
        assert_eq!(client_ip(&app, &cf, ip("127.0.0.1")), ip("198.51.100.88"));
        // A private value there is not a visitor.
        cf.insert("cf-connecting-ip", "127.0.0.1".parse().unwrap());
        assert_eq!(client_ip(&app, &cf, ip("127.0.0.1")), ip("162.158.88.126"));
        // A CDN edge that is the proxy's peer is the tail, and stays one bucket.
        let edge = xff("192.0.2.1, 198.51.100.77, 162.158.88.126");
        assert_eq!(client_ip(&app, &edge, ip("127.0.0.1")), ip("162.158.88.126"));
        // Nothing written: the peer, as ever.
        assert_eq!(client_ip(&app, &HeaderMap::new(), ip("203.0.113.5")), ip("203.0.113.5"));
        // The cost of saying it falsely.
        assert_eq!(client_ip(&app, &xff("192.0.2.1"), ip("203.0.113.5")), ip("192.0.2.1"));
    }

    #[test]
    fn an_ipv6_visitor_is_one_bucket_per_64() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let throttle = Throttle::default();
        for n in 0..MAX_ATTEMPTS {
            throttle.record_failure(ip(&format!("2001:db8:1:2::{n:x}")));
        }
        assert!(throttle.locked(ip("2001:db8:1:2:ffff::1")));
        assert!(!throttle.locked(ip("2001:db8:1:3::1")));
    }
}
