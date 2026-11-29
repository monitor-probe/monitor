//! Outbound alerts through a Telegram bot, a webhook with a JSON body template,
//! or both. Channels are read from the settings at send time, so a panel edit
//! applies to the next alert.
//!
//! Events: a node going offline and returning, a billing period's traffic
//! crossing the threshold and the full allowance, expiry dates approaching or
//! rolled forward, and a sign-in to the panel.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, NaiveDate, TimeZone, Timelike, Utc};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::api::{answer, Admin};
use crate::recurring::Recurring;
use crate::zone::Zone;
use crate::{App, Shared};

/// One alert. `node` lists the node names it concerns, comma-separated, and is
/// empty for a sign-in.
#[derive(Debug, Clone, Default)]
pub struct Note {
    pub event: &'static str,
    pub node: String,
    pub title: String,
    pub message: String,
    /// Unix seconds, stamped when queued: delivery can trail the event by minutes
    /// while a channel is retried.
    pub time: i64,
}

/// Alerts awaiting delivery. A channel that stays down holds each alert for
/// about a minute per channel (`ATTEMPTS` × the 15 s client timeout plus the
/// pauses), so the queue can fill; beyond it alerts are dropped with a warning
/// rather than held in memory without bound.
pub const QUEUE: usize = 64;
const ATTEMPTS: u32 = 3;
const RETRY: Duration = Duration::from_secs(10);

/// Nodes listed in one alert before the rest are only counted. Discord rejects a
/// message over 2000 characters and WeCom one over 2048 bytes, and an outage on
/// the hub's side names every node at once; twenty lines of typical names stay
/// within both.
const LISTED: usize = 20;

/// How often connectivity and traffic are examined. An offline alert therefore
/// trails the grace period by at most this interval.
const SWEEP: Duration = Duration::from_secs(30);

/// A node that returned from an absence longer than the grace period within
/// `FLAP_WINDOW` of going away again is flapping, and that absence is reported
/// only once it lasts `FLAP_GRACE`. Simulated over an hour at the default grace,
/// a node up for one minute and down for four otherwise sends 23 alerts.
const FLAP_WINDOW: i64 = 3_600;
const FLAP_GRACE: i64 = 1_800;

pub const DEFAULT_BODY: &str =
    r#"{"event":"{{event}}","node":"{{node}}","title":"{{title}}","message":"{{message}}"}"#;
pub const DEFAULT_TEXT: &str = "{{title}}\n{{message}}";

/// Numeric settings as `(key, min, max, default, the panel's name for it)`.
const NUMBERS: [(&str, i64, i64, i64, &str); 3] = [
    // Minutes a node may stay away before it is reported. Agents reconnect within
    // seconds of a network or hub interruption, which one minute already covers.
    // Capped at FLAP_GRACE: a longer grace would outwait a flapping node too, and
    // the absence clock, kept in memory, restarts with the hub, so every restart
    // during an outage would delay its alert by up to one more grace period.
    // Nodes expected to stay down for hours have their alerts switched off.
    ("notify_grace", 1, FLAP_GRACE / 60, 3, "离线宽限期"),
    // Percent of the allowance that raises the first traffic alert; 0 disables
    // traffic alerts.
    ("notify_traffic", 0, 100, 80, "流量提醒"),
    // Days ahead an expiry is listed; 0 disables both expiry reminders and
    // renewal notices.
    ("notify_expiry", 0, 365, 7, "到期提醒"),
];

/// Credentials, reported to the panel only as set or unset. A webhook URL is
/// commonly the credential itself (Discord, Slack, DingTalk, WeCom, Bark).
const SECRETS: [&str; 3] = ["notify_telegram_token", "notify_webhook_url", "notify_webhook_headers"];

fn number(app: &App, key: &str) -> i64 {
    let (_, min, max, default, _) =
        NUMBERS.iter().copied().find(|(k, ..)| *k == key).expect("a numeric setting");
    app.db.get(key).and_then(|v| v.parse().ok()).filter(|n| (min..=max).contains(n)).unwrap_or(default)
}

fn setting(app: &App, key: &str) -> Option<String> {
    app.db.get(key).filter(|v| !v.is_empty())
}

/// A template setting, where empty means `default`.
fn template(app: &App, key: &str, default: &str) -> String {
    setting(app, key).unwrap_or_else(|| default.into())
}

/// The notification half of `GET /api/settings`, defaults filled in so that the
/// panel can echo every value back unchanged.
pub fn settings(app: &App, out: &mut serde_json::Map<String, Value>) {
    for (key, ..) in NUMBERS {
        out.insert(key.into(), json!(number(app, key).to_string()));
    }
    out.insert("notify_login".into(), json!(if login_alerts(app) { "on" } else { "off" }));
    out.insert("notify_telegram_chat".into(), json!(app.db.get("notify_telegram_chat").unwrap_or_default()));
    out.insert("notify_telegram_text".into(), json!(template(app, "notify_telegram_text", DEFAULT_TEXT)));
    out.insert("notify_webhook_body".into(), json!(template(app, "notify_webhook_body", DEFAULT_BODY)));
    for key in SECRETS {
        out.insert(format!("{key}_set"), json!(setting(app, key).is_some()));
    }
}

/// What a notification setting is stored as. The Telegram text equal to its
/// default is stored empty, which follows the default: the panel shows the
/// default text and saves it back unchanged, and stored as given it would keep
/// a hub on that text after a release changes the default. The webhook body is
/// stored as given even then: it is the format the receiving end parses, which
/// a release must not change under a configured receiver.
pub fn stored<'a>(key: &str, value: &'a str) -> &'a str {
    if key == "notify_telegram_text" && value == DEFAULT_TEXT {
        ""
    } else {
        value
    }
}

/// Clears a Telegram text that an earlier release stored equal to the default,
/// so it follows the default as one saved now would.
pub fn unpin_default_text(app: &App) -> anyhow::Result<()> {
    if app.db.get("notify_telegram_text").as_deref() == Some(DEFAULT_TEXT) {
        app.db.set("notify_telegram_text", "")?;
    }
    Ok(())
}

/// Why a notification setting cannot be stored, or `None` when it can.
pub fn setting_error(key: &str, value: &str) -> Option<String> {
    if let Some((_, min, max, _, label)) = NUMBERS.iter().find(|(k, ..)| *k == key) {
        let fits = value.parse::<i64>().is_ok_and(|n| (*min..=*max).contains(&n));
        return (!fits).then(|| format!("{label}要填 {min} 到 {max} 之间的整数"));
    }
    let only = |s: &str, extra: &[u8]| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let problem = match key {
        "notify_login" => (!matches!(value, "on" | "off")).then_some("登录提醒只能是 on 或 off"),
        "notify_webhook_headers" => return parse_headers(value).err(),
        // Empty clears a channel's field, or restores a template's default.
        "notify_telegram_token"
        | "notify_telegram_chat"
        | "notify_webhook_url"
        | "notify_telegram_text"
        | "notify_webhook_body"
            if value.is_empty() =>
        {
            None
        }
        "notify_telegram_text" => None,
        // Interpolated into the request path, so only the shape BotFather issues
        // is accepted.
        "notify_telegram_token" => {
            (!value.split_once(':').is_some_and(|(id, secret)| digits(id) && only(secret, b"_-")))
                .then_some("Telegram Bot Token 的格式应为 123456:ABC-DEF")
        }
        "notify_telegram_chat" => {
            let valid = match value.strip_prefix('@') {
                Some(name) => only(name, b"_"),
                None => digits(value.strip_prefix('-').unwrap_or(value)),
            };
            (!valid).then_some("Telegram Chat ID 要填数字 ID 或 @用户名")
        }
        // Plain http is accepted: a relay on the hub's own host or network is a
        // common target, and only an admin can set this.
        "notify_webhook_url" => (!reqwest::Url::parse(value)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https")))
        .then_some("Webhook URL 必须以 http:// 或 https:// 开头"),
        "notify_webhook_body" => {
            serde_json::from_str::<Value>(&render(value, &sample(), r#"s"i\te"#, Zone::System, true))
                .is_err()
                .then_some("Webhook 请求体填入内容后必须是合法的 JSON，占位符要放在引号里")
        }
        _ => return Some(format!("没有这个设置项：{key}")),
    };
    problem.map(Into::into)
}

/// Values that exercise every escape the body template must survive.
fn sample() -> Note {
    Note {
        event: "test",
        node: r#"a"b\c"#.into(),
        title: "{{message}}".into(),
        message: "line\nline".into(),
        ..Default::default()
    }
}

/// `Name: value`, one per line. Values are never echoed in an error: they are
/// typically the credential.
fn parse_headers(text: &str) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) = line.split_once(':').ok_or("Webhook 请求头每行要写成「名称: 值」")?;
            let name = HeaderName::try_from(name.trim())
                .map_err(|_| format!("Webhook 请求头名称 {:?} 不合法", name.trim()))?;
            let value = HeaderValue::try_from(value.trim())
                .map_err(|_| format!("Webhook 请求头 {name} 的值不合法"))?;
            Ok((name, value))
        })
        .collect()
}

/// Substitutes the placeholders in a single pass, JSON-escaping each value when
/// `json` is set so it is valid inside a string literal. A second pass would also
/// substitute placeholders contained in the inserted values, such as a node name.
fn render(template: &str, note: &Note, site: &str, zone: Zone, json: bool) -> String {
    let time = clock(note.time, zone);
    let fields = [
        ("{{event}}", note.event),
        ("{{node}}", note.node.as_str()),
        ("{{title}}", note.title.as_str()),
        ("{{message}}", note.message.as_str()),
        ("{{site}}", site),
        ("{{time}}", time.as_str()),
    ];
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match fields.iter().find(|(key, _)| rest.starts_with(key)) {
            Some((key, value)) => {
                if json {
                    let quoted = Value::from(*value).to_string();
                    out.push_str(&quoted[1..quoted.len() - 1]);
                } else {
                    out.push_str(value);
                }
                rest = &rest[key.len()..];
            }
            None => {
                out.push_str("{{");
                rest = &rest[2..];
            }
        }
    }
    out.push_str(rest);
    out
}

enum Channel {
    Telegram { token: String, chat: String, text: String },
    Webhook { url: String, headers: String, body: String },
}

impl Channel {
    fn name(&self) -> &'static str {
        match self {
            Channel::Telegram { .. } => "Telegram",
            Channel::Webhook { .. } => "Webhook",
        }
    }
}

fn channels(app: &App) -> Vec<Channel> {
    let mut out = Vec::new();
    if let (Some(token), Some(chat)) =
        (setting(app, "notify_telegram_token"), setting(app, "notify_telegram_chat"))
    {
        out.push(Channel::Telegram {
            token,
            chat,
            text: template(app, "notify_telegram_text", DEFAULT_TEXT),
        });
    }
    if let Some(url) = setting(app, "notify_webhook_url") {
        let headers = app.db.get("notify_webhook_headers").unwrap_or_default();
        out.push(Channel::Webhook { url, headers, body: template(app, "notify_webhook_body", DEFAULT_BODY) });
    }
    out
}

/// Why a delivery failed, and whether another attempt could change that. A
/// refused credential or a malformed request fails identically every time, and
/// retrying it would hold the queue for 20 s per alert.
///
/// `reason` is the far end's own answer, for the log; `shown` is what the panel
/// says, composed here from the status rather than quoted from the answer.
struct Failure {
    retry: bool,
    reason: String,
    shown: String,
}

/// The client alerts are sent with, separate from `App::http` because it must not
/// follow redirects. reqwest resends a POST answered with 301 or 302 as a GET
/// without its body, which the far end typically accepts: the panel would report
/// success while nothing arrives. A redirect to another host also withholds only
/// `Authorization` and cookies, so a credential header such as `X-Gotify-Key`
/// would follow it. Built on first use, so a hub without channels never
/// allocates it.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client")
    })
}

async fn post(app: &App, channel: &Channel, note: &Note) -> Result<(), Failure> {
    let site = site_name(app);
    let request = match channel {
        // Plain text: under a parse mode Telegram rejects a message whose node
        // name happens to contain markup.
        Channel::Telegram { token, chat, text } => client()
            .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
            .json(&json!({"chat_id": chat, "text": render(text, note, &site, app.db.hub_zone(), false)})),
        Channel::Webhook { url, headers, body } => {
            // `insert` into one map: `RequestBuilder::header` and `HeaderMap::extend`
            // both append, which would send a configured Content-Type alongside the
            // default instead of in its place.
            let mut map = HeaderMap::new();
            map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            let headers = parse_headers(headers).map_err(|reason| Failure {
                retry: false,
                shown: reason.clone(),
                reason,
            })?;
            for (name, value) in headers {
                map.insert(name, value);
            }
            client().post(url).headers(map).body(render(body, note, &site, app.db.hub_zone(), true))
        }
    };
    // The URL is stripped from the error: Telegram's carries the bot token and a
    // webhook's is often the credential, and the error reaches both the journal
    // and the panel.
    let mut response = request.send().await.map_err(|e| Failure {
        retry: true,
        shown: if e.is_timeout() { "请求超时" } else { "连不上对方服务器" }.into(),
        reason: format!("{:#}", anyhow::Error::from(e.without_url())),
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    // The first chunk carries the reason (Telegram's `description`, Discord's
    // `message`) without reading an error page of arbitrary length.
    let head = response.chunk().await.ok().flatten().unwrap_or_default();
    let code = status.as_u16();
    let why = match (channel, code) {
        (_, 300..=399) => "地址发生了跳转，请填写跳转后的地址",
        (Channel::Telegram { .. }, 401 | 404) => "Bot Token 不对",
        (Channel::Telegram { .. }, 400) => "Chat ID 不对，或者 bot 还没有加入这个会话",
        (Channel::Telegram { .. }, 403) => "bot 被这个会话移除或屏蔽了",
        (_, 401 | 403) => "对方拒绝了鉴权，检查 URL 或请求头里的凭据",
        (_, 404) => "地址不存在，检查 URL",
        (_, 429) => "发送太频繁，被对方限流",
        (_, 500..) => "对方服务器出错",
        _ => "对方拒收了这条消息，检查请求体格式",
    };
    Err(Failure {
        retry: status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
        shown: format!("{why}（HTTP {code}）"),
        reason: format!(
            "{status}: {}",
            String::from_utf8_lossy(&head).chars().take(300).collect::<String>().trim()
        ),
    })
}

/// Queues an alert without waiting, so that sign-in and housekeeping never
/// stall behind a slow channel.
pub fn send(app: &App, mut note: Note) {
    note.time = Utc::now().timestamp();
    if let Err(mpsc::error::TrySendError::Full(note)) = app.notes.try_send(note) {
        warn!("notification queue is full; dropped {:?}", note.title);
    }
}

/// Delivers queued alerts one at a time, each channel retried independently.
///
/// At most once: an alert that exhausts its attempts is dropped, and the state
/// that produced it (`down_since`, the traffic step, the digest date) already
/// records it as sent, so it is not raised again.
pub async fn deliver(app: Shared, mut inbox: mpsc::Receiver<Note>) {
    while let Some(note) = inbox.recv().await {
        for channel in channels(&app) {
            for attempt in 1..=ATTEMPTS {
                match post(&app, &channel, &note).await {
                    Ok(()) => break,
                    Err(f) if !f.retry || attempt == ATTEMPTS => {
                        warn!("{} alert {:?} not delivered: {}", channel.name(), note.title, f.reason);
                        break;
                    }
                    Err(f) => {
                        debug!("{} alert {:?}, attempt {attempt}: {}", channel.name(), note.title, f.reason);
                        tokio::time::sleep(RETRY).await;
                    }
                }
            }
        }
    }
}

/// `POST /api/notify/test`: one alert through every configured channel, past the
/// queue and its retries, so each channel's own error reaches the panel.
pub async fn test(_: Admin, State(app): State<Shared>) -> Response {
    let channels = channels(&app);
    if channels.is_empty() {
        return answer(StatusCode::BAD_REQUEST, "还没有配置通知渠道");
    }
    let note = Note {
        event: "test",
        title: "✅ 测试通知".into(),
        message: "收到这条说明通知渠道可用".into(),
        time: Utc::now().timestamp(),
        ..Default::default()
    };
    let mut failed = Vec::new();
    for channel in &channels {
        if let Err(f) = post(&app, channel, &note).await {
            warn!("{} test alert not delivered: {}", channel.name(), f.reason);
            failed.push(format!("{}：{}", channel.name(), f.shown));
        }
    }
    if failed.is_empty() {
        Json(json!({"sent": channels.iter().map(Channel::name).collect::<Vec<_>>()})).into_response()
    } else {
        answer(StatusCode::BAD_GATEWAY, failed.join("；"))
    }
}

/// Whether sign-ins are announced: unless switched off, so a hub that never
/// saved the switch announces them. One rule for the panel's readback and for
/// sending.
fn login_alerts(app: &App) -> bool {
    app.db.get("notify_login").as_deref() != Some("off")
}

pub fn signed_in(app: &App, how: &str, ip: IpAddr) {
    if login_alerts(app) {
        let message = format!("{how} · 来自 {ip}");
        send(app, Note { event: "login", title: "🔑 面板登录".into(), message, ..Default::default() });
    }
}

/// Expiry dates that housekeeping rolled forward, as `(name, "old → new")`.
pub fn renewed(app: &App, items: Vec<(&str, String)>) {
    if number(app, "notify_expiry") > 0 {
        if let Some(note) = batch("renew", "🔁", "已自动续期", items) {
            send(app, note);
        }
    }
}

/// Once a day from 09:00 in the hub's zone, the nodes expiring within the
/// configured window, each counted on its own billing calendar as `expires_in`
/// is. The date is stored once sent, so a restart does not repeat it, and not
/// while no channel is configured, so one configured later that day still
/// receives the digest.
pub fn expiry_digest(app: &App, now: DateTime<impl TimeZone>) -> Result<Option<Note>> {
    let now = now.with_timezone(&Utc);
    let days = number(app, "notify_expiry");
    let hub = app.db.hub_zone();
    let local = hub.local(now);
    let today = local.date_naive();
    if days == 0
        || local.hour() < 9
        || app.db.get("notify_expiry_sent") == Some(today.to_string())
        || channels(app).is_empty()
    {
        return Ok(None);
    }
    let mut soon: Vec<(NaiveDate, i64, String)> = app
        .db
        .nodes()?
        .into_iter()
        .filter_map(|n| {
            let date = n.expires_at.as_deref()?.parse::<NaiveDate>().ok()?;
            let left = (date - Zone::billing(&n.billing_timezone, &hub).date(now)).num_days();
            (0..=days).contains(&left).then_some((date, left, n.name))
        })
        .collect();
    soon.sort();
    app.db.set("notify_expiry_sent", &today.to_string())?;
    let items = soon
        .iter()
        .map(|(date, left, name)| {
            let left = match *left {
                0 => "今天到期".into(),
                d => format!("还剩 {d} 天"),
            };
            (name.as_str(), format!("{date} {left}"))
        })
        .collect();
    Ok(batch("expiry", "⏳", "即将到期", items))
}

/// One alert for any number of nodes: a list in the message, the names in
/// `node`. `None` when there is nothing to say.
fn batch(event: &'static str, mark: &str, what: &str, items: Vec<(&str, String)>) -> Option<Note> {
    let (title, message) = match items.as_slice() {
        [] => return None,
        [(name, detail)] => (format!("{mark} {name} {what}"), detail.clone()),
        _ => {
            let mut lines: Vec<String> =
                items.iter().take(LISTED).map(|(name, detail)| format!("{name} · {detail}")).collect();
            if items.len() > LISTED {
                lines.push(format!("……另外 {} 台", items.len() - LISTED));
            }
            (format!("{mark} {} 台节点{what}", items.len()), lines.join("\n"))
        }
    };
    let node = items.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
    Some(Note { event, node, title, message, ..Default::default() })
}

/// Per node, the billing period and the traffic step last announced in it, as
/// JSON, so that a step crossed while the hub was stopped is announced on its
/// return and one announced before is not repeated. Read every sweep rather
/// than held in memory, so a restored database brings its own. Outside
/// `notify_`, whose keys the panel reads and writes.
pub(crate) const TRAFFIC_ALERTED: &str = "traffic_alerted";

/// Sweep state that need not outlive the process, in the monotonic seconds
/// `sweep` is given as `steady`.
pub struct Watch {
    /// Per absent node, when a sweep first found it absent. Absence is measured
    /// from here rather than from `last_seen`, which an agent reporting every few
    /// minutes leaves minutes old: measured from that, a restart of such an agent
    /// caught by a single sweep would already be past the grace period. After a
    /// hub restart the first sweep finds every node absent, which also gives each
    /// agent the whole grace period to reconnect.
    absent: HashMap<i64, i64>,
    /// Per node, when it last returned from an absence longer than the grace
    /// period. Absences shorter than that, such as an agent restart, do not count.
    returned: HashMap<i64, i64>,
    /// The traffic section of a sweep, which fails apart from the rest of it.
    steps: Recurring,
}

impl Default for Watch {
    fn default() -> Self {
        Self {
            absent: HashMap::new(),
            returned: HashMap::new(),
            steps: Recurring::new("recording the traffic steps announced"),
        }
    }
}

pub async fn watch(app: Shared) {
    let mut watch = Watch::default();
    // A sweep that cannot read the database fails every 30 s until it can.
    let failures = Recurring::new("the notification sweep");
    let mut pace = Pace::new();
    loop {
        let steady = pace.next().await;
        let now = Utc::now().timestamp();
        // Synchronous database work, kept off the runtime threads like a report.
        match tokio::task::block_in_place(|| sweep(&app, &mut watch, now, steady)) {
            Ok(notes) => {
                failures.succeeded();
                notes.into_iter().for_each(|note| send(&app, note));
            }
            Err(e) => {
                failures.failed(crate::db::error_code(&e), &e);
            }
        }
    }
}

/// The sweep schedule and the clock absences are timed on, which counts
/// `SWEEP` per sweep run rather than reading the time. A hub started before
/// NTP corrects a clock running hours fast, as an RTC kept in local time reads,
/// would otherwise date absences hours ahead and hold its offline alerts back
/// by the correction as well as the grace period. A stall, as a vacuum holding
/// the database for minutes, also keeps agents from reconnecting: timed by any
/// clock, a node away when the stall began would pass the grace period the
/// moment it ends and be announced offline seconds before it is back. Counted
/// in sweeps, a stall adds one sweep, so it delays a real offline alert by its
/// length, as a hub restart does.
///
/// Each sweep runs a whole `SWEEP` after the last one ended, not on a fixed
/// grid. A held-up sweep takes its online list on release, so a node lost
/// during the stall is first seen absent then; a sweep run sooner after it
/// would count `SWEEP` toward the grace period for less time than that.
struct Pace {
    sweeps: i64,
}

impl Pace {
    fn new() -> Self {
        Self { sweeps: 0 }
    }

    /// Waits for the next sweep and returns its time in seconds on the sweep
    /// clock. Sweeps lie exactly `SWEEP` apart on it, so a grace period of
    /// whole sweeps is never cut short by a rounded second.
    async fn next(&mut self) -> i64 {
        if self.sweeps > 0 {
            tokio::time::sleep(SWEEP).await;
        }
        let at = self.sweeps * SWEEP.as_secs() as i64;
        self.sweeps += 1;
        at
    }
}

/// One pass over every node. Nodes going offline, nodes returning and traffic
/// crossings are each gathered into one alert per pass. An outage on the hub's
/// side, which drops every agent within about 30 s, therefore produces one or
/// two alerts rather than one per node (two for 40 nodes in simulation), and the
/// rate stays below the 20 messages a minute that Telegram groups, DingTalk and
/// WeCom accept.
///
/// A return is announced only after an offline alert, whether or not the node
/// still has alerts enabled: brief disconnections within the grace period stay
/// silent in both directions. Nothing is recorded as announced while no channel
/// is configured, so configuring one afterwards still reports nodes already down
/// and traffic already past a step.
///
/// `now` is the wall clock, against which `last_seen` and `down_since` are
/// stamped; `steady` is monotonic seconds, on which [`Watch`] times absences.
fn sweep(app: &App, watch: &mut Watch, now: i64, steady: i64) -> Result<Vec<Note>> {
    let nodes = app.db.nodes()?;
    // A deleted node's id is never issued again (`db::next_id`); this only
    // keeps the maps from growing with deleted nodes.
    let ids: HashSet<i64> = nodes.iter().map(|n| n.id).collect();
    watch.absent.retain(|id, _| ids.contains(id));
    watch.returned.retain(|id, _| ids.contains(id));
    let grace = number(app, "notify_grace") * 60;
    let armed = !channels(app).is_empty();
    // Taken after the reads above, which a vacuum can hold for minutes: a list
    // taken before them would announce as back a node that dropped meanwhile.
    let online: HashSet<i64> = app.agents.read().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let (mut down, mut up) = (Vec::new(), Vec::new());
    for node in &nodes {
        if online.contains(&node.id) {
            if watch.absent.remove(&node.id).is_some_and(|since| steady - since >= grace) {
                watch.returned.insert(node.id, steady);
            }
            if node.down_since > 0 {
                app.db.set_down_since(node.id, 0)?;
                up.push((node.name.as_str(), format!("离线 {}", span(now - node.down_since))));
            }
            continue;
        }
        // A node that has never reported cannot be announced, and tracking its
        // absence would count its first connection as a return from an outage.
        if node.last_seen == 0 {
            continue;
        }
        let since = *watch.absent.entry(node.id).or_insert(steady);
        let flapping = watch.returned.get(&node.id).is_some_and(|back| since - back < FLAP_WINDOW);
        let wait = if flapping { FLAP_GRACE } else { grace };
        if armed && node.notify && node.down_since == 0 && steady - since >= wait {
            // A report stamped by a clock since corrected backwards would show
            // a time yet to come and make the outage read as none.
            let last = node.last_seen.min(now);
            app.db.set_down_since(node.id, last)?;
            down.push((node.name.as_str(), format!("最后上报 {}", clock(last, app.db.hub_zone()))));
        }
    }
    let mut notes: Vec<Note> = [batch("offline", "🔴", "离线", down), batch("online", "🟢", "恢复在线", up)]
        .into_iter()
        .flatten()
        .collect();

    let percent = number(app, "notify_traffic");
    let mut metered = Vec::new();
    let traffic = if percent > 0 && armed { app.db.all_traffic() } else { HashMap::new() };
    // A failed read skips the section: taken for "nothing stored", it would
    // record this sweep's crossings without announcing them.
    let stored = match app.db.lookup(TRAFFIC_ALERTED) {
        Ok(stored) => stored,
        Err(e) => {
            watch.steps.failed(("read", crate::db::error_code(&e)), e.context("reading them"));
            return Ok(notes);
        }
    };
    // None when nothing was stored: a hub upgraded from a release that kept the
    // steps in memory, or a database restored from one, records the steps
    // already reached rather than announcing every one again. Ordered, so that
    // unchanged state serializes to unchanged text.
    let alerted: Option<BTreeMap<i64, (String, i64)>> =
        stored.as_deref().and_then(|s| serde_json::from_str(s).ok());
    let primed = alerted.is_some();
    let mut alerted = alerted.unwrap_or_default();
    alerted.retain(|id, _| ids.contains(id));
    for node in nodes.iter().filter(|n| n.traffic_limit > 0) {
        let Some(t) = traffic.get(&node.id) else { continue };
        let used = t.month_used(&node.traffic_mode);
        // i128: 100 × a limit near i64::MAX would overflow.
        let reached = |p: i64| used as i128 * 100 >= node.traffic_limit as i128 * p as i128;
        let step = if reached(100) {
            100
        } else if reached(percent) {
            percent
        } else {
            0
        };
        // A step below the one recorded is a manual correction; storing it lets the
        // same crossing be announced again.
        let last = alerted.insert(node.id, (t.month_start.clone(), step));
        let told = last.is_some_and(|(period, last)| period == t.month_start && last >= step);
        if step == 0 || told || !primed {
            continue;
        }
        let mode = match node.traffic_mode.as_str() {
            "up" => "仅上行",
            "down" => "仅下行",
            "max" => "取较大值",
            _ => "上下行相加",
        };
        let share = used as i128 * 100 / node.traffic_limit as i128;
        let detail = format!(
            "已用 {share}%，{} / {}（{mode}），本期自 {} 起",
            gb(used, node.traffic_base),
            gb(node.traffic_limit, node.traffic_base),
            t.month_start
        );
        metered.push((node.name.as_str(), detail));
    }
    // Announced only once recorded: unrecorded, the next sweep would announce
    // the same step again, every 30 seconds while writes fail.
    let state = serde_json::to_string(&alerted)?;
    if stored.as_ref() != Some(&state) {
        if let Err(e) = app.db.set(TRAFFIC_ALERTED, &state) {
            watch.steps.failed(("save", crate::db::error_code(&e)), e.context("saving them"));
            return Ok(notes);
        }
    }
    watch.steps.succeeded();
    notes.extend(batch("traffic", "⚠️", "流量提醒", metered));
    Ok(notes)
}

fn span(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match (minutes / 1_440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m} 分钟"),
        (0, h, m) => format!("{h} 小时 {m} 分钟"),
        (d, h, _) => format!("{d} 天 {h} 小时"),
    }
}

fn site_name(app: &App) -> String {
    setting(app, "site_name").unwrap_or_else(|| "Monitor".into())
}

/// Time in the hub's zone, with its offset: a hub whose zone was never set
/// commonly runs on UTC while its operator reads local time.
fn clock(ts: i64, zone: Zone) -> String {
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|t| zone.local(t).format("%m-%d %H:%M %:z").to_string())
        .unwrap_or_default()
}

/// GB in the node's provider's count, 1024³ or 10⁹ bytes, as the panel shows it.
fn gb(bytes: i64, base: u32) -> String {
    format!("{:.2} GB", bytes as f64 / f64::from(base).powi(3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_ws::Agent;
    use crate::db::{Db, Node, NodePatch, TrafficPatch};
    use chrono::Local;

    fn app() -> App {
        App::for_test(Db::open(":memory:").unwrap())
    }

    fn node(app: &App, name: &str, notify: bool, last_seen: i64) -> i64 {
        let id = app
            .db
            .create_node(&Node { name: name.into(), traffic_reset_day: 1, ..Default::default() }, name)
            .unwrap();
        app.db.update_node(id, &NodePatch { notify: Some(notify), ..Default::default() }).unwrap();
        app.db.touch_seen(id, last_seen, &serde_json::Value::Null).unwrap();
        id
    }

    fn connect(app: &App, id: i64) {
        let (tx, _) = mpsc::channel(1);
        app.agents.write().unwrap().insert(id, Agent::new(1, tx));
    }

    /// Offline alerts are only marked while a channel exists to carry them.
    fn with_channel(app: &App) {
        app.db.set("notify_webhook_url", "http://127.0.0.1:9/").unwrap();
    }

    #[test]
    fn a_rendered_body_stays_json_whatever_the_values_contain() {
        let body = render(
            r#"{"t":"{{title}}","m":"{{message}}","n":"{{node}}","s":"{{site}}","x":"{{other}}"}"#,
            &sample(),
            r#"my "hub""#,
            Zone::System,
            true,
        );
        let parsed: Value = serde_json::from_str(&body).unwrap();
        // Single pass: the title's own "{{message}}" is text, not a placeholder.
        assert_eq!(parsed["t"], "{{message}}");
        assert_eq!(parsed["m"], "line\nline");
        assert_eq!(parsed["n"], r#"a"b\c"#);
        assert_eq!(parsed["s"], r#"my "hub""#);
        assert_eq!(parsed["x"], "{{other}}", "an unknown placeholder is left as written");
        // Telegram's text is not JSON: the same values arrive unescaped.
        assert_eq!(
            render("[{{site}}] {{node}}\n{{message}}", &sample(), "hub", Zone::System, false),
            "[hub] a\"b\\c\nline\nline"
        );

        assert_eq!(setting_error("notify_webhook_body", DEFAULT_BODY), None);
        assert!(setting_error("notify_webhook_body", r#"{"content": {{title}}}"#).is_some(), "unquoted");
        assert!(setting_error("notify_webhook_headers", "Authorization Bearer x").is_some());
        assert_eq!(setting_error("notify_webhook_headers", "Authorization: Bearer x\n\nX-Id: 1"), None);
        assert!(setting_error("notify_telegram_token", "123:abc/../x").is_some(), "goes into the path");
        assert_eq!(setting_error("notify_telegram_token", "123456:AA-b_c"), None);
        for chat in ["-1001234", "42", "@my_channel", ""] {
            assert_eq!(setting_error("notify_telegram_chat", chat), None, "{chat}");
        }
        assert!(setting_error("notify_telegram_chat", "-").is_some());
        assert!(
            setting_error("notify_expiry_sent", "2026-01-01").is_some(),
            "internal state is not a setting"
        );
        assert!(setting_error("notify_unknown", "").is_some(), "an empty value does not make a key known");
        assert_eq!(setting_error("notify_grace", "30"), None);
        assert!(setting_error("notify_grace", "31").is_some(), "the grace period stops at FLAP_GRACE");

        // A long list is cut to what Discord and WeCom accept; `node` stays whole.
        let names: Vec<String> = (0..60).map(|i| format!("n{i}")).collect();
        let note =
            batch("offline", "🔴", "离线", names.iter().map(|n| (n.as_str(), "d".into())).collect()).unwrap();
        assert_eq!(note.title, "🔴 60 台节点离线");
        assert_eq!(note.message.lines().count(), LISTED + 1);
        assert!(note.message.ends_with("……另外 40 台"));
        assert_eq!(note.node.split(", ").count(), 60);
    }

    #[test]
    fn offline_is_announced_once_after_the_grace_period_and_paired_with_the_return() {
        let app = app();
        let now = 1_000_000;
        let a = node(&app, "a", true, now - 600);
        node(&app, "b", true, now - 600);
        let quiet = node(&app, "quiet", false, now - 600);
        let brief = node(&app, "brief", true, now - 600);
        let mut watch = Watch::default();

        // Nothing is marked while no channel could carry the alert, so the nodes
        // are still reported once one is configured.
        assert!(
            sweep(&app, &mut watch, now, now).unwrap().is_empty(),
            "the grace period starts when seen absent"
        );
        assert!(sweep(&app, &mut watch, now + 180, now + 180).unwrap().is_empty(), "no channel");
        with_channel(&app);
        connect(&app, brief);
        let notes = sweep(&app, &mut watch, now + 210, now + 210).unwrap();
        assert_eq!(notes.len(), 1, "two nodes down in one sweep are one alert");
        assert_eq!(notes[0].title, "🔴 2 台节点离线");
        assert_eq!(notes[0].node, "b, a", "not the opted-out node, nor one back within the grace period");
        assert!(sweep(&app, &mut watch, now + 240, now + 240).unwrap().is_empty(), "announced once");

        // A restart forgets nothing that was announced: the state is in the row.
        let mut restarted = Watch::default();
        assert!(sweep(&app, &mut restarted, now + 300, now + 300).unwrap().is_empty());
        assert!(sweep(&app, &mut restarted, now + 900, now + 900).unwrap().is_empty());

        connect(&app, a);
        connect(&app, quiet);
        let notes = sweep(&app, &mut restarted, now + 900, now + 900).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event, "online");
        assert_eq!(notes[0].title, "🟢 a 恢复在线", "only the node whose absence was announced");
        assert_eq!(notes[0].message, "离线 25 分钟");
        assert!(sweep(&app, &mut restarted, now + 930, now + 930).unwrap().is_empty());
    }

    /// Absences are timed on the monotonic clock: a hub started on a clock hours
    /// fast, which NTP then corrects, still reports within the grace period.
    #[test]
    fn a_clock_corrected_after_startup_does_not_hold_an_offline_alert_back() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        node(&app, "a", true, now - 600);
        let mut watch = Watch::default();
        assert!(sweep(&app, &mut watch, now + 8 * 3_600, 0).unwrap().is_empty());
        assert!(sweep(&app, &mut watch, now + 150, 150).unwrap().is_empty(), "inside the grace period");
        let notes = sweep(&app, &mut watch, now + 180, 180).unwrap();
        assert_eq!(notes.len(), 1, "announced once the grace period has passed");
        assert_eq!(notes[0].event, "offline");
    }

    /// A stall, during which agents cannot reconnect, counts as one sweep toward
    /// an absence, and the sweep after it runs a whole `SWEEP` after release,
    /// however short the hold-up.
    #[tokio::test(start_paused = true)]
    async fn a_stall_counts_as_one_sweep() {
        let mut pace = Pace::new();
        assert_eq!(pace.next().await, 0);
        assert_eq!(pace.next().await, 30);
        // The sweep at 30 is held up for 250 s, as by a vacuum holding the
        // database; 250 s ends off the 30 s grid.
        tokio::time::advance(Duration::from_secs(250)).await;
        let released = tokio::time::Instant::now();
        assert_eq!(pace.next().await, 60, "the stall is one sweep, not the time it took");
        assert_eq!(released.elapsed(), SWEEP, "a whole sweep after release, not at once");
        assert_eq!(pace.next().await, 90);
        assert_eq!(released.elapsed(), 2 * SWEEP, "and SWEEP apart from then on");
        // A hold-up shorter than a sweep still leaves a whole sweep after it.
        tokio::time::advance(Duration::from_secs(20)).await;
        let released = tokio::time::Instant::now();
        assert_eq!(pace.next().await, 120);
        assert_eq!(released.elapsed(), SWEEP, "a whole sweep after a short hold-up too");
    }

    /// A node already away when a stall begins is not announced the moment it
    /// ends: its agent could not reconnect while the database was held.
    #[test]
    fn a_stall_does_not_count_toward_the_grace_period() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        node(&app, "a", true, now - 60);
        let mut watch = Watch::default();
        assert!(sweep(&app, &mut watch, now, 0).unwrap().is_empty());
        // The sweep at 30 is held up for 250 s and the next runs SWEEP after
        // release: the stall is one sweep on the sweep clock.
        assert!(sweep(&app, &mut watch, now + 30, 30).unwrap().is_empty(), "the stall is not counted");
        assert!(sweep(&app, &mut watch, now + 310, 60).unwrap().is_empty(), "the sweep after release");
        assert!(sweep(&app, &mut watch, now + 400, 150).unwrap().is_empty(), "inside the grace period");
        assert_eq!(
            sweep(&app, &mut watch, now + 430, 180).unwrap().len(),
            1,
            "announced after the grace period"
        );
    }

    /// A node lost during a stall, first seen absent by the sweep it held up,
    /// is announced no sooner than a whole grace period after release.
    #[tokio::test(start_paused = true)]
    async fn a_node_lost_during_a_stall_has_the_whole_grace_period_after_it() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let a = node(&app, "a", true, now - 10);
        connect(&app, a);
        let mut watch = Watch::default();
        let mut pace = Pace::new();
        assert!(sweep(&app, &mut watch, now, pace.next().await).unwrap().is_empty());
        let held = pace.next().await;
        // Held up for 250 s; the agent gives up on the silent hub meanwhile.
        tokio::time::advance(Duration::from_secs(250)).await;
        app.agents.write().unwrap().clear();
        let released = tokio::time::Instant::now();
        assert!(sweep(&app, &mut watch, now, held).unwrap().is_empty(), "first seen absent");
        let grace = Duration::from_secs(180);
        while released.elapsed() <= grace {
            let steady = pace.next().await;
            let notes = sweep(&app, &mut watch, now, steady).unwrap();
            if !notes.is_empty() {
                assert_eq!(released.elapsed(), grace, "announced {:?} after release", released.elapsed());
                return;
            }
        }
        panic!("not announced once the grace period had passed");
    }

    /// The wall clock jumping forward neither shortens the grace period nor the
    /// longer one a flapping node is held to.
    #[test]
    fn a_clock_moved_forward_shortens_no_grace_period() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let a = node(&app, "a", true, now - 60);
        let mut watch = Watch::default();
        let hour = 3_600;
        assert!(sweep(&app, &mut watch, now, 0).unwrap().is_empty());
        assert!(sweep(&app, &mut watch, now + 24 * hour, 150).unwrap().is_empty(), "inside the grace period");
        assert_eq!(sweep(&app, &mut watch, now + 24 * hour, 180).unwrap().len(), 1);

        // Back after an announced absence, then gone again within the hour:
        // flapping, so the absence must last FLAP_GRACE whatever the wall says.
        connect(&app, a);
        assert_eq!(sweep(&app, &mut watch, now + 24 * hour, 300).unwrap()[0].event, "online");
        app.agents.write().unwrap().clear();
        assert!(sweep(&app, &mut watch, now + 25 * hour, 400).unwrap().is_empty());
        assert!(sweep(&app, &mut watch, now + 48 * hour, 400 + FLAP_GRACE - 30).unwrap().is_empty());
        assert_eq!(sweep(&app, &mut watch, now + 48 * hour, 400 + FLAP_GRACE).unwrap().len(), 1);
    }

    /// A report stamped before the clock was corrected backwards is announced
    /// as no later than now, and the outage that follows reads as its length.
    #[test]
    fn a_report_stamped_ahead_of_the_clock_is_announced_as_now() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let a = node(&app, "a", true, now + 8 * 3_600);
        let mut watch = Watch::default();
        assert!(sweep(&app, &mut watch, now, 0).unwrap().is_empty());
        let notes = sweep(&app, &mut watch, now + 180, 180).unwrap();
        assert_eq!(notes[0].message, format!("最后上报 {}", clock(now + 180, Zone::System)));
        connect(&app, a);
        let notes = sweep(&app, &mut watch, now + 2 * 3_600, 7_200).unwrap();
        assert!(notes[0].message.starts_with("离线 1 小时"), "{}", notes[0].message);
    }

    #[test]
    fn a_telegram_text_stored_as_the_default_follows_it() {
        let app = app();
        app.db.set("notify_telegram_text", DEFAULT_TEXT).unwrap();
        unpin_default_text(&app).unwrap();
        assert_eq!(app.db.get("notify_telegram_text").as_deref(), Some(""));
        app.db.set("notify_telegram_text", "{{title}}").unwrap();
        unpin_default_text(&app).unwrap();
        assert_eq!(
            app.db.get("notify_telegram_text").as_deref(),
            Some("{{title}}"),
            "an edited text is kept"
        );
    }

    #[test]
    fn a_webhook_url_is_http_or_https() {
        assert_eq!(setting_error("notify_webhook_url", "https://example.com/hook"), None);
        assert_eq!(setting_error("notify_webhook_url", "http://10.0.0.2:8080/"), None, "a relay nearby");
        assert!(setting_error("notify_webhook_url", "ftp://example.com/").is_some());
        assert!(setting_error("notify_webhook_url", "example.com/hook").is_some());
    }

    #[test]
    fn an_absence_within_the_grace_period_is_not_an_outage() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        node(&app, "n", true, now - 600);
        let mut watch = Watch::default();
        assert!(
            sweep(&app, &mut watch, now, now).unwrap().is_empty(),
            "the grace period starts when seen absent"
        );
        assert!(
            sweep(&app, &mut watch, now + 150, now + 150).unwrap().is_empty(),
            "inside the default three minutes"
        );
        assert_eq!(sweep(&app, &mut watch, now + 210, now + 210).unwrap().len(), 1);
    }

    /// `last_seen` is written once a minute at best, and once per report for an
    /// agent reporting less often. Measured from it, a restart of an agent on a
    /// five-minute interval would be past the grace period the moment a sweep
    /// caught it.
    #[test]
    fn a_restart_is_not_an_outage_however_old_the_last_report_is() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let id = node(&app, "slow", true, now - 240);
        connect(&app, id);
        let mut watch = Watch::default();
        assert!(sweep(&app, &mut watch, now, now).unwrap().is_empty());
        app.agents.write().unwrap().remove(&id);
        assert!(sweep(&app, &mut watch, now + 30, now + 30).unwrap().is_empty(), "absent for one sweep");
        connect(&app, id);
        assert!(sweep(&app, &mut watch, now + 60, now + 60).unwrap().is_empty());
    }

    #[test]
    fn a_flapping_node_is_reported_only_once_an_absence_outlasts_half_an_hour() {
        let app = app();
        let t = 1_000_000;
        with_channel(&app);
        let id = node(&app, "flappy", true, t);
        let mut watch = Watch::default();
        let mut at = |now: i64| -> Vec<&'static str> {
            sweep(&app, &mut watch, now, now).unwrap().into_iter().map(|n| n.event).collect()
        };
        let back = |now| {
            connect(&app, id);
            app.db.touch_seen(id, now, &serde_json::Value::Null).unwrap();
        };
        let gone = |last_seen| {
            app.agents.write().unwrap().remove(&id);
            app.db.touch_seen(id, last_seen, &serde_json::Value::Null).unwrap();
        };

        // A five-minute absence is an ordinary outage.
        assert!(at(t).is_empty());
        assert_eq!(at(t + 300), ["offline"]);
        back(t + 330);
        assert_eq!(at(t + 330), ["online"]);
        // Gone again ten minutes later: flapping, so ten minutes pass in silence,
        // but an absence that reaches half an hour is still reported.
        gone(t + 900);
        assert!(at(t + 900).is_empty());
        assert!(at(t + 1_500).is_empty());
        assert_eq!(at(t + 2_700), ["offline"]);
        back(t + 2_730);
        assert_eq!(at(t + 2_730), ["online"]);

        // An hour online restores the ordinary grace period.
        gone(t + 2_730 + 3_600);
        assert!(at(t + 2_730 + 3_600).is_empty());
        assert_eq!(at(t + 2_730 + 3_600 + 180), ["offline"]);
        back(t + 6_600);
        at(t + 6_600);

        // A 30-second absence, an agent restart, is not a flap.
        gone(t + 10_800);
        at(t + 10_830);
        back(t + 10_860);
        at(t + 10_860);
        gone(t + 11_000);
        assert!(at(t + 11_000).is_empty());
        assert_eq!(at(t + 11_180), ["offline"], "the next absence keeps the ordinary grace period");
    }

    /// A node created after a delete gets a fresh id, and a node's first
    /// connection is not a return from an outage: either would put a new node on
    /// the flapping grace period or suppress its first traffic alert.
    #[test]
    fn a_new_node_starts_with_no_absence_return_or_traffic_step() {
        let app = app();
        with_channel(&app);
        let (t, gb) = (1_000_000, 1i64 << 30);
        let metered = |id: i64| {
            app.db
                .update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() })
                .unwrap();
            let patch = TrafficPatch { month_rx: Some(90 * gb), month_tx: Some(0), ..Default::default() };
            app.db.set_traffic(id, &patch).unwrap();
        };
        // Primed, as on a hub that has stored steps before.
        app.db.set(TRAFFIC_ALERTED, "{}").unwrap();
        let mut watch = Watch::default();
        let mut at = |now: i64| -> Vec<&'static str> {
            sweep(&app, &mut watch, now, now).unwrap().into_iter().map(|n| n.event).collect()
        };

        let old = node(&app, "old", false, t);
        metered(old);
        assert_eq!(at(t), ["traffic"]);
        app.db.delete_node(old).unwrap();
        assert!(at(t + 30).is_empty());

        let new = node(&app, "new", true, 0);
        assert_ne!(new, old, "a deleted node's id is not issued again");
        metered(new);
        assert_eq!(at(t + 60), ["traffic"]);
        connect(&app, new);
        app.db.touch_seen(new, t + 600, &serde_json::Value::Null).unwrap();
        assert!(at(t + 600).is_empty());
        app.agents.write().unwrap().remove(&new);
        assert!(at(t + 630).is_empty());
        assert_eq!(at(t + 810), ["offline"], "the ordinary grace period");
    }

    #[test]
    fn traffic_is_written_in_the_providers_gb() {
        assert_eq!(gb(3 << 30, 1024), "3.00 GB");
        assert_eq!(gb(1_500_000_000, 1000), "1.50 GB");
    }

    #[test]
    fn traffic_is_announced_at_the_threshold_and_at_the_allowance_once_each() {
        let app = app();
        let id = node(&app, "t", false, 0);
        let gb = 1i64 << 30;
        app.db.update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() }).unwrap();
        let mut watch = Watch::default();
        let used = |month_rx: i64| {
            app.db.set_traffic(
                id,
                &TrafficPatch { month_rx: Some(month_rx), month_tx: Some(0), ..Default::default() },
            )
        };
        let titles = |watch: &mut Watch| -> Vec<String> {
            let notes = sweep(&app, watch, 0, 0).unwrap().into_iter().filter(|n| n.event == "traffic");
            notes.map(|n| format!("{} {}", n.title, n.message.split('，').next().unwrap())).collect()
        };

        used(85 * gb).unwrap();
        assert!(titles(&mut watch).is_empty());
        assert!(titles(&mut watch).is_empty(), "no channel");
        with_channel(&app);
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 85%"],
            "a crossing made before the channel existed"
        );
        let mut watch = Watch::default();
        assert!(titles(&mut watch).is_empty(), "a restart does not repeat a step announced before it");
        used(10 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "below the threshold");
        used(81 * gb).unwrap();
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 81%"],
            "a correction downward re-arms the crossing"
        );
        used(95 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "no alert per percent between the two steps");
        used(100 * gb).unwrap();
        assert_eq!(titles(&mut watch), ["⚠️ t 流量提醒 已用 100%"]);
        assert!(titles(&mut watch).is_empty());

        app.db.set("notify_traffic", "0").unwrap();
        used(10 * gb).unwrap();
        titles(&mut watch);
        used(100 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "0 turns the reminder off");
    }

    #[test]
    fn steps_crossed_while_the_hub_was_stopped_are_announced_on_its_return() {
        let app = app();
        with_channel(&app);
        let id = node(&app, "t", false, 0);
        let gb = 1i64 << 30;
        app.db.update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() }).unwrap();
        let used = |month_rx: i64| {
            let patch = TrafficPatch { month_rx: Some(month_rx), month_tx: Some(0), ..Default::default() };
            app.db.set_traffic(id, &patch).unwrap();
        };
        let shares = |watch: &mut Watch| -> Vec<String> {
            let notes = sweep(&app, watch, 0, 0).unwrap().into_iter().filter(|n| n.event == "traffic");
            notes.map(|n| n.message.split('，').next().unwrap().to_owned()).collect()
        };

        // Upgraded from a release that stored nothing: recorded, not announced.
        used(85 * gb);
        assert!(shares(&mut Watch::default()).is_empty());
        // 80 % recorded before the restart, 100 % reached after it.
        used(100 * gb);
        assert_eq!(shares(&mut Watch::default()), ["已用 100%"]);
        assert!(shares(&mut Watch::default()).is_empty(), "announced once");
        // 70 % when stopped, 100 % on return.
        used(70 * gb);
        shares(&mut Watch::default());
        used(100 * gb);
        assert_eq!(shares(&mut Watch::default()), ["已用 100%"]);
        // A restored database brings its own steps to the running sweep.
        let mut watch = Watch::default();
        app.db.set(TRAFFIC_ALERTED, "{}").unwrap();
        assert_eq!(shares(&mut watch), ["已用 100%"]);
    }

    #[test]
    fn the_expiry_digest_is_sent_once_a_day_from_nine() {
        let app = app();
        let at = |h| Local.with_ymd_and_hms(2026, 9, 15, h, 0, 0).unwrap();
        for (name, date) in
            [("later", "2026-09-30"), ("soon", "2026-09-20"), ("today", "2026-09-15"), ("gone", "2026-09-14")]
        {
            let id = node(&app, name, false, 0);
            app.db.set_expiry(id, date).unwrap();
        }
        assert!(expiry_digest(&app, at(9)).unwrap().is_none(), "no channel, and the day is not spent");
        with_channel(&app);
        assert!(expiry_digest(&app, at(8)).unwrap().is_none(), "not before nine");
        let note = expiry_digest(&app, at(9)).unwrap().unwrap();
        assert_eq!(note.title, "⏳ 2 台节点即将到期");
        assert_eq!(note.message, "today · 2026-09-15 今天到期\nsoon · 2026-09-20 还剩 5 天");
        assert!(expiry_digest(&app, at(10)).unwrap().is_none(), "once per day");
    }
}
