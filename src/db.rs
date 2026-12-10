//! SQLite storage. A single writer connection behind a mutex: at a handful of
//! nodes reporting every few seconds, every statement on it is sub-millisecond.
//! The history charts, whose scans are not, read through a second connection.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use tokio::runtime::RuntimeFlavor;
use tracing::{info, warn};

use crate::recurring::Recurring;
use crate::zone::Zone;

/// The SQLite error code anywhere in `e`'s chain, to tell kinds of failure
/// apart by.
pub fn error_code(e: &anyhow::Error) -> Option<rusqlite::ErrorCode> {
    e.chain().find_map(|cause| cause.downcast_ref::<rusqlite::Error>()?.sqlite_error_code())
}

/// A string an agent reported, cut down to what may be shown. Control
/// characters break the panel's rows, and the characters markup is made of are
/// dropped because the value reaches a theme from a machine nobody has vouched
/// for: a theme that sets it as HTML would otherwise run a node's script in the
/// hub's origin, beside the administrator's session. No real OS name, kernel,
/// CPU model or host name contains any of them. `chars()` rather than bytes, so
/// the cut falls on a character boundary.
pub fn reported_text(raw: &str, max: usize) -> String {
    raw.chars().filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '"' | '\'')).take(max).collect()
}

pub struct Db {
    /// A read-only connection to the same file, for the history charts. A week
    /// of one node's probe results is a scan of 98 ms at four 60-second probes
    /// and 486 ms at eight 10-second ones. With four of the latter in flight on
    /// `conn`, every agent report and panel request behind them would wait 1.1 s
    /// at the median; with the scans here they wait 1.8 ms, as WAL lets this
    /// connection read while `conn` commits. `None` for `:memory:`, which a second
    /// connection cannot open.
    ///
    /// Declared before `conn` so that it closes first. The last connection to
    /// close folds the WAL into the database file and deletes it, which a
    /// read-only one cannot do, and a stopped hub would otherwise leave rows in
    /// a -wal that a copy of the database file alone misses.
    // ponytail: one reader, so chart requests queue behind one another, at most
    // `api::HISTORY_SLOTS` deep; a pool if that wait becomes visible.
    reader: Option<Mutex<Connection>>,
    conn: Mutex<Connection>,
    /// Set when the reports' batch was rolled back; see [`Db::batch_lost`].
    lost: AtomicBool,
    /// Commits of the reports' batch failing one after another; see
    /// [`Db::settle`].
    failing: Recurring,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
-- 8 MiB of page cache. The whole working set of a few hundred nodes fits, so
-- the read paths stop going back to the filesystem.
PRAGMA cache_size = -8192;
-- Without these the WAL grows to whatever the busiest minute needed and never
-- gives the space back: a hub is a long-running process on a small VPS.
PRAGMA wal_autocheckpoint = 256;
PRAGMA journal_size_limit = 1048576;

CREATE TABLE IF NOT EXISTS setting (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS node (
  id            INTEGER PRIMARY KEY,
  name          TEXT    NOT NULL,
  -- The agent's credential, in the clear: the panel shows a node's install
  -- command whenever it is asked, so it has to be able to read it back.
  token         TEXT    NOT NULL UNIQUE,
  sort          INTEGER NOT NULL DEFAULT 0,
  public        INTEGER NOT NULL DEFAULT 1,
  price         REAL    NOT NULL DEFAULT 0,
  currency      TEXT    NOT NULL DEFAULT 'USD',
  billing_cycle TEXT    NOT NULL DEFAULT 'monthly',
  expires_at    TEXT,
  remark        TEXT    NOT NULL DEFAULT '',
  traffic_limit INTEGER NOT NULL DEFAULT 0,
  -- How the provider counts a GB: 1024 (GiB) or 1000. Bytes are stored as
  -- bytes either way; this decides only how the allowance is entered and how
  -- this node's traffic is written out.
  traffic_base  INTEGER NOT NULL DEFAULT 1024,
  traffic_mode  TEXT    NOT NULL DEFAULT 'sum',
  traffic_reset_day INTEGER NOT NULL DEFAULT 1,
  -- When on the reset day the allowance resets, in seconds from midnight, and
  -- the provider's IANA zone that day and the expiry date are counted in. Empty
  -- follows the hub's zone.
  traffic_reset_time INTEGER NOT NULL DEFAULT 0,
  billing_timezone TEXT NOT NULL DEFAULT '',
  hostname TEXT NOT NULL DEFAULT '',
  report_domain TEXT NOT NULL DEFAULT '',
  domain_public INTEGER NOT NULL DEFAULT 0,
  report_interval INTEGER NOT NULL DEFAULT 0,
  os TEXT NOT NULL DEFAULT '',
  kernel   TEXT NOT NULL DEFAULT '', arch TEXT NOT NULL DEFAULT '',
  virt     TEXT NOT NULL DEFAULT '', cpu_name TEXT NOT NULL DEFAULT '',
  cpu_cores INTEGER NOT NULL DEFAULT 0, mem_total INTEGER NOT NULL DEFAULT 0,
  swap_total INTEGER NOT NULL DEFAULT 0, disk_total INTEGER NOT NULL DEFAULT 0,
  agent_version TEXT NOT NULL DEFAULT '', ip TEXT NOT NULL DEFAULT '',
  ipv4 TEXT NOT NULL DEFAULT '', ipv6 TEXT NOT NULL DEFAULT '',
  -- Where the hub saw the node in the address family `ip` is not in, from the
  -- short connection an agent makes over it (`agent_ws::echo`).
  -- Empty until one has arrived, and left as it was when none does: the family
  -- it belongs to must still be held on an interface for it to be shown.
  ip_other TEXT NOT NULL DEFAULT '',
  -- ISO 3166-1 alpha-2, looked up from `country_ip` once per address. Empty
  -- until the lookup answers, and empty is what a node whose country nobody
  -- could tell stays: the public page just leaves the badge off.
  country TEXT NOT NULL DEFAULT '',
  -- The address `country` belongs to: a public interface address the agent
  -- reported, else `ip`. Empty when neither is public.
  country_ip TEXT NOT NULL DEFAULT '',
  -- The last answered pair `country_ip` / `country` before the current one;
  -- an address never answered does not displace it. A hello taken before
  -- every interface is up picks the other family, and the next one returns;
  -- the address returned to takes its answer back from here instead of
  -- waiting out the hourly lookup limit the detour spent.
  -- One pair suffices: a machine's sources are its v4, or the exit in front of
  -- it, and its v6.
  country_prev_ip TEXT NOT NULL DEFAULT '',
  country_prev TEXT NOT NULL DEFAULT '',
  -- Set in the panel. When not empty it is the country shown, in place of the
  -- looked-up one, which goes on updating underneath.
  country_pin TEXT NOT NULL DEFAULT '',
  -- Set in the panel and shown on the status page, where a theme may divide the
  -- node list by it. Empty is ungrouped. Not `group`, a reserved word.
  group_name TEXT NOT NULL DEFAULT '',
  -- Set in the panel and shown on the status page, unlike `remark`. Empty is
  -- none.
  public_remark TEXT NOT NULL DEFAULT '',
  -- Set in the panel, each replacing the address shown for its family. Empty
  -- means automatic. Panel only, like the reported addresses.
  ipv4_pin TEXT NOT NULL DEFAULT '', ipv6_pin TEXT NOT NULL DEFAULT '',
  -- Survives the disconnection it describes, unlike the in-memory live entry:
  -- an offline node's page is exactly where "since when" is worth reading.
  last_seen INTEGER NOT NULL DEFAULT 0,
  -- Opt-in, as the operator decides which machines are worth an alert.
  notify INTEGER NOT NULL DEFAULT 0,
  -- `last_seen` as of the offline alert, zero while none is outstanding. Stored
  -- rather than held in memory so that a hub restart neither repeats the alert
  -- nor loses the recovery that pairs with it.
  down_since INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
);

-- Monotonic byte counters that survive both agent reboots and hub restarts.
CREATE TABLE IF NOT EXISTS traffic (
  node_id  INTEGER PRIMARY KEY REFERENCES node(id) ON DELETE CASCADE,
  boot_id  TEXT    NOT NULL DEFAULT '',
  last_rx  INTEGER NOT NULL DEFAULT 0,
  last_tx  INTEGER NOT NULL DEFAULT 0,
  total_rx INTEGER NOT NULL DEFAULT 0,
  total_tx INTEGER NOT NULL DEFAULT 0,
  month_rx INTEGER NOT NULL DEFAULT 0,
  month_tx INTEGER NOT NULL DEFAULT 0,
  month_start TEXT NOT NULL DEFAULT '',
  day_rx INTEGER NOT NULL DEFAULT 0,
  day_tx INTEGER NOT NULL DEFAULT 0,
  day_start TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS metric (
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  ts      INTEGER NOT NULL,
  cpu REAL NOT NULL,
  mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
  net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
  tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
  net_rx_max INTEGER NOT NULL DEFAULT 0, net_tx_max INTEGER NOT NULL DEFAULT 0,
  cpu_max REAL NOT NULL DEFAULT 0,
  PRIMARY KEY (node_id, ts)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS ping_task (
  id       INTEGER PRIMARY KEY,
  name     TEXT    NOT NULL,
  target   TEXT    NOT NULL,
  interval INTEGER NOT NULL DEFAULT 60,
  auto_join INTEGER NOT NULL DEFAULT 0,
  sort     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS ping_node (
  task_id INTEGER NOT NULL REFERENCES ping_task(id) ON DELETE CASCADE,
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  PRIMARY KEY (task_id, node_id)
);

-- Key order follows the only query there is: one node, one time window,
-- every probe. With task_id ahead of ts SQLite can seek to the node and no
-- further, then scans every record it ever kept -- see migrate_to_1.
CREATE TABLE IF NOT EXISTS ping_record (
  node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
  ts INTEGER NOT NULL, latency INTEGER NOT NULL,
  PRIMARY KEY (node_id, ts, task_id)
) WITHOUT ROWID;

-- The hourly tier: charts wider than DETAIL_DAYS read these, and they outlive
-- the minute rows they are folded from. `ts` is the start of the hour, and a
-- row covers the minute rows stamped within it. Keyed like the tables above.
--
-- `minutes` counts the rows folded in and weights each average when buckets
-- spanning several hours merge them. Every column of `metric` is kept, whether
-- or not the chart returns it yet: a minute row is gone after DETAIL_DAYS, and
-- a column added here later would start empty.
CREATE TABLE IF NOT EXISTS metric_hour (
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  ts      INTEGER NOT NULL,
  minutes INTEGER NOT NULL,
  cpu REAL NOT NULL, cpu_max REAL NOT NULL,
  mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
  net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
  net_rx_max INTEGER NOT NULL, net_tx_max INTEGER NOT NULL,
  tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
  PRIMARY KEY (node_id, ts)
) WITHOUT ROWID;

-- `latency` is the median of the hour's answers and NULL when none arrived;
-- `lo` and `hi` bound them. `answered` weights the median when buckets merge.
--
-- Foreign keys, unlike `ping_record`: an earlier build run against this file
-- deletes nodes and probes knowing nothing of this table, and SQLite gives a
-- deleted id to the next one created, which would draw the deleted one's
-- hourly latency. The cascade clears the rows whichever build deletes.
CREATE TABLE IF NOT EXISTS ping_hour (
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  task_id INTEGER NOT NULL REFERENCES ping_task(id) ON DELETE CASCADE,
  ts INTEGER NOT NULL,
  answered INTEGER NOT NULL, lost INTEGER NOT NULL,
  latency INTEGER, lo INTEGER, hi INTEGER,
  PRIMARY KEY (node_id, ts, task_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS session (
  token_hash TEXT    PRIMARY KEY,
  expires_at INTEGER NOT NULL
);
"#;

/// Schema revision this build expects, stamped into `PRAGMA user_version`.
/// Increment it and add a `migrate_to_N` when the schema changes under a
/// database already in service. Every migration must be:
///
/// - Additive: a new column carries a default, and no column an earlier build
///   reads is renamed or dropped. install-hub.sh rolls a hub that fails to start
///   back to the previous binary, which then runs on the migrated file.
/// - Safe to run twice: an earlier build stamps its own, lower version into a
///   newer file, and the next upgrade runs the migration again.
///
/// A new column goes into `SCHEMA` as well, for fresh files, but an index on it
/// cannot: `open` runs `SCHEMA` before migrating, and on an older file the
/// column is not there yet. `an_upgraded_release_matches_a_fresh_database`
/// holds every migration to these rules, starting from v1.0.0's schema.
const SCHEMA_VERSION: i64 = 16;

/// Adds a column older databases lack. A duplicate column indicates the
/// migration has already run; every other error must propagate.
fn add_column(conn: &Connection, table: &str, column: &str) -> Result<()> {
    match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column}"), []) {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("duplicate column name") => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// True when `table`'s stored DDL contains `needle`, which is how a migration
/// determines the shape of the database it inherited.
fn schema_mentions(conn: &Connection, table: &str, needle: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name=?1 AND sql LIKE ?2",
        params![table, format!("%{needle}%")],
        |r| r.get::<_, i64>(0),
    )? > 0)
}

/// One table's column names. `table` is always a [`TABLES`] entry rather than
/// caller-supplied, which is why it can be formatted into the pragma.
fn columns_of(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
    Ok(names.collect::<Result<_, _>>()?)
}

/// Everything accumulated before a version was recorded. Runs once, on a
/// database predating the stamp.
fn migrate_to_1(conn: &Connection) -> Result<()> {
    for column in [
        "day_rx INTEGER NOT NULL DEFAULT 0",
        "day_tx INTEGER NOT NULL DEFAULT 0",
        "day_start TEXT NOT NULL DEFAULT ''",
    ] {
        add_column(conn, "traffic", column)?;
    }
    for column in [
        "ipv4 TEXT NOT NULL DEFAULT ''",
        "ipv6 TEXT NOT NULL DEFAULT ''",
        "last_seen INTEGER NOT NULL DEFAULT 0",
    ] {
        add_column(conn, "node", column)?;
    }
    // The column held a sha256 of the token and now holds the token itself.
    // Databases predating the change retain digests no agent can present, so
    // those nodes require a new token issued from the panel.
    if schema_mentions(conn, "node", "token_hash")? {
        conn.execute("ALTER TABLE node RENAME COLUMN token_hash TO token", [])?;
        info!("renamed node.token_hash to node.token; existing nodes need a fresh token");
    }
    // Reordering a key requires rebuilding the table; CREATE TABLE IF NOT EXISTS
    // leaves an existing one untouched. The old order placed task_id between the
    // node and the timestamp, so the chart query scanned a node's entire history
    // to answer for one hour of it: 42 ms against 0.8 ms at a month of
    // retention.
    if schema_mentions(conn, "ping_record", "(node_id, task_id, ts)")? {
        conn.execute_batch(
            "CREATE TABLE ping_record_rekeyed (
               node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
               ts INTEGER NOT NULL, latency INTEGER NOT NULL,
               PRIMARY KEY (node_id, ts, task_id)
             ) WITHOUT ROWID;
             INSERT INTO ping_record_rekeyed SELECT * FROM ping_record;
             DROP TABLE ping_record;
             ALTER TABLE ping_record_rekeyed RENAME TO ping_record;",
        )?;
        info!("rebuilt ping_record on a key the latency chart can seek");
    }
    Ok(())
}

/// `metric.load1` was written on every history row and read by nothing: the card
/// draws the live `load` array from the report, and no chart draws load from
/// history. Dropping it recovers 21% of what the five unread columns cost, and
/// it is the only one the hub can lose without also losing a figure the UI
/// displays.
///
/// The column is `NOT NULL` with no default, so this migration is mandatory:
/// without it every metric insert this build makes violates the constraint.
fn migrate_to_2(conn: &Connection) -> Result<()> {
    if schema_mentions(conn, "metric", "load1")? {
        conn.execute("ALTER TABLE metric DROP COLUMN load1", [])?;
        info!("dropped metric.load1; nothing read it");
    }
    Ok(())
}

fn migrate_to_3(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "country TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_4(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "notify INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "node", "down_since INTEGER NOT NULL DEFAULT 0")
}

/// Every country stored until now was looked up from `ip`. Recording that
/// keeps the badge of a node whose lookup address is still `ip`, and has a node
/// whose public interface address now takes precedence looked up again at its
/// next hello. The columns set by hand start empty: automatic.
fn migrate_to_5(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "country_ip TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "node", "country_pin TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "node", "ipv4_pin TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "node", "ipv6_pin TEXT NOT NULL DEFAULT ''")?;
    conn.execute("UPDATE node SET country_ip = ip WHERE country != ''", [])?;
    Ok(())
}

fn migrate_to_6(conn: &Connection) -> Result<()> {
    add_column(conn, "ping_task", "auto_join INTEGER NOT NULL DEFAULT 0")
}

fn migrate_to_7(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "group_name TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_8(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "country_prev_ip TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "node", "country_prev TEXT NOT NULL DEFAULT ''")
}

/// Every existing probe ties at 0, so `ORDER BY sort, id` keeps the id order an
/// upgraded database listed them in.
fn migrate_to_9(conn: &Connection) -> Result<()> {
    add_column(conn, "ping_task", "sort INTEGER NOT NULL DEFAULT 0")
}

/// Rows written before the peak existed hold 0, which `Db::metrics` reads as
/// the row's mean rather than rewriting every row of history here.
fn migrate_to_10(conn: &Connection) -> Result<()> {
    add_column(conn, "metric", "net_rx_max INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "metric", "net_tx_max INTEGER NOT NULL DEFAULT 0")
}

/// The hourly tier, and the peak CPU the minute rows begin to carry. A file in
/// service already has both tables, since `open` runs `SCHEMA` first; a backup
/// from an earlier release does not, and restoring one would leave every rollup
/// failing until the next restart.
fn migrate_to_11(conn: &Connection) -> Result<()> {
    add_column(conn, "metric", "cpu_max REAL NOT NULL DEFAULT 0")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS metric_hour (
           node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
           ts      INTEGER NOT NULL,
           minutes INTEGER NOT NULL,
           cpu REAL NOT NULL, cpu_max REAL NOT NULL,
           mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
           net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
           net_rx_max INTEGER NOT NULL, net_tx_max INTEGER NOT NULL,
           tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
           PRIMARY KEY (node_id, ts)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS ping_hour (
           node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
           task_id INTEGER NOT NULL REFERENCES ping_task(id) ON DELETE CASCADE,
           ts INTEGER NOT NULL,
           answered INTEGER NOT NULL, lost INTEGER NOT NULL,
           latency INTEGER, lo INTEGER, hi INTEGER,
           PRIMARY KEY (node_id, ts, task_id)
         ) WITHOUT ROWID;",
    )?;
    Ok(())
}

fn migrate_to_12(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "public_remark TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_13(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "ip_other TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_14(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "traffic_reset_time INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "node", "billing_timezone TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_15(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "traffic_base INTEGER NOT NULL DEFAULT 1024")
}

fn migrate_to_16(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "report_domain TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "node", "domain_public INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "node", "report_interval INTEGER NOT NULL DEFAULT 0")
}

/// Brings a database already in service up to `SCHEMA_VERSION` and stamps it.
/// `from` is its current version, so a fresh file passes `SCHEMA_VERSION` and
/// receives only the stamp.
///
/// One transaction covers every step and the stamp. SQLite rolls back schema
/// changes and `user_version` alike, so a failure part-way -- a full disk, a
/// killed process -- leaves the file at the version it started from rather than
/// between two.
///
/// Restoring a backup also arrives here: the copy carries its own version and
/// requires the same migrations a restart would have run.
fn migrate(conn: &Connection, from: i64) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    if from < 1 {
        migrate_to_1(&tx)?;
    }
    if from < 2 {
        migrate_to_2(&tx)?;
    }
    if from < 3 {
        migrate_to_3(&tx)?;
    }
    if from < 4 {
        migrate_to_4(&tx)?;
    }
    if from < 5 {
        migrate_to_5(&tx)?;
    }
    if from < 6 {
        migrate_to_6(&tx)?;
    }
    if from < 7 {
        migrate_to_7(&tx)?;
    }
    if from < 8 {
        migrate_to_8(&tx)?;
    }
    if from < 9 {
        migrate_to_9(&tx)?;
    }
    if from < 10 {
        migrate_to_10(&tx)?;
    }
    if from < 11 {
        migrate_to_11(&tx)?;
    }
    if from < 12 {
        migrate_to_12(&tx)?;
    }
    if from < 13 {
        migrate_to_13(&tx)?;
    }
    if from < 14 {
        migrate_to_14(&tx)?;
    }
    if from < 15 {
        migrate_to_15(&tx)?;
    }
    if from < 16 {
        migrate_to_16(&tx)?;
    }
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    tx.commit()?;
    Ok(())
}

/// Every table this build keeps.
const TABLES: [&str; 10] = [
    "setting",
    "node",
    "traffic",
    "metric",
    "ping_task",
    "ping_node",
    "ping_record",
    "session",
    "metric_hour",
    "ping_hour",
];

/// The tables `migrate_to_11` adds. A backup taken before it lacks them and is
/// still a backup this build restores.
const HOURLY_TABLES: [&str; 2] = ["metric_hour", "ping_hour"];

/// One node's stored configuration and last known facts.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Node {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    #[serde(default = "yes")]
    pub public: bool,
    #[serde(default)]
    pub sort: i64,
    #[serde(default)]
    pub price: f64,
    #[serde(default = "usd")]
    pub currency: String,
    #[serde(default = "monthly")]
    pub billing_cycle: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub remark: String,
    /// Set in the panel for visitors to read, beside `remark`, which they never
    /// see. Empty is none.
    #[serde(default)]
    pub public_remark: String,
    /// Monthly allowance in bytes; 0 means unmetered.
    #[serde(default)]
    pub traffic_limit: i64,
    /// Bytes in the provider's KB: 1000 or 1024. Read back as 1024 unless 1000.
    #[serde(default = "binary")]
    pub traffic_base: u32,
    /// How the allowance is counted: sum, max, up or down.
    #[serde(default = "sum")]
    pub traffic_mode: String,
    #[serde(default = "one")]
    pub traffic_reset_day: u32,
    /// Seconds from midnight on the reset day, in `billing_timezone`.
    #[serde(default)]
    pub traffic_reset_time: u32,
    /// The provider's IANA zone, which the reset and the expiry date follow.
    /// Empty follows the hub's.
    #[serde(default)]
    pub billing_timezone: String,
    #[serde(default)]
    pub hostname: String,
    /// The domain in the Host header of the agent's latest WebSocket session.
    /// It is kept after the node goes offline and is never edited in the panel.
    #[serde(default)]
    pub report_domain: String,
    /// Whether the status page may show `report_domain`. The panel always sees it.
    #[serde(default)]
    pub domain_public: bool,
    /// The latest average report interval in seconds. Zero until two reports
    /// have arrived; kept after the node goes offline.
    #[serde(default)]
    pub report_interval: u64,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub kernel: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub virt: String,
    #[serde(default)]
    pub cpu_name: String,
    #[serde(default)]
    pub cpu_cores: i64,
    #[serde(default)]
    pub mem_total: i64,
    #[serde(default)]
    pub swap_total: i64,
    #[serde(default)]
    pub disk_total: i64,
    #[serde(default)]
    pub agent_version: String,
    #[serde(default)]
    pub ip: String,
    /// Likewise the address the hub saw, in the family `ip` is not; see the
    /// column.
    #[serde(default)]
    pub ip_other: String,
    /// Reported by the agent from its own interfaces, unlike `ip`, which is
    /// merely the address the agent's connection originated from.
    #[serde(default)]
    pub ipv4: String,
    #[serde(default)]
    pub ipv6: String,
    /// ISO 3166-1 alpha-2, uppercase, or empty when unknown; see
    /// `agent_ws::country_source` for the address it is looked up from. Public:
    /// it appears on the status page beside the node's name.
    #[serde(default)]
    pub country: String,
    /// Set in the panel: two uppercase letters, or empty for the looked-up
    /// `country`. What the status page shows is this when present.
    #[serde(default)]
    pub country_pin: String,
    /// Set in the panel; empty is ungrouped. Public, like the name.
    #[serde(default)]
    pub group: String,
    /// Set in the panel, in canonical form, for what neither agent nor hub can
    /// know: the home line behind a transparent proxy, or which of several public
    /// addresses to show. Each replaces the address shown for its family; empty
    /// is automatic. Panel only, like `ip`.
    #[serde(default)]
    pub ipv4_pin: String,
    #[serde(default)]
    pub ipv6_pin: String,
    /// Unix seconds of the node's last report, written once a minute alongside
    /// the metric row. Zero for a node that has never reported.
    #[serde(default)]
    pub last_seen: i64,
    /// Whether going offline and coming back are announced. See `notify`.
    #[serde(default)]
    pub notify: bool,
    #[serde(default)]
    pub down_since: i64,
    /// What the agent authenticates with. Readable so the panel can display an
    /// install command on demand; it never leaves the admin view.
    #[serde(default)]
    pub token: String,
}

fn yes() -> bool {
    true
}

/// Omitted settings stay unchanged. An explicit null clears the expiry date.
/// The position in the list is not among them: it changes only through
/// `reorder_nodes`, which takes the whole order at once.
#[derive(Deserialize, Default)]
pub struct NodePatch {
    pub name: Option<String>,
    pub public: Option<bool>,
    pub price: Option<f64>,
    pub currency: Option<String>,
    pub billing_cycle: Option<String>,
    #[serde(default, deserialize_with = "expiry_patch")]
    pub expires_at: Option<Option<String>>,
    pub remark: Option<String>,
    pub public_remark: Option<String>,
    pub domain_public: Option<bool>,
    pub traffic_limit: Option<i64>,
    pub traffic_base: Option<u32>,
    pub traffic_mode: Option<String>,
    pub traffic_reset_day: Option<u32>,
    pub traffic_reset_time: Option<u32>,
    pub billing_timezone: Option<String>,
    pub notify: Option<bool>,
    pub country_pin: Option<String>,
    pub ipv4_pin: Option<String>,
    pub ipv6_pin: Option<String>,
    pub group: Option<String>,
}

fn expiry_patch<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Deserialize, Default)]
pub struct TrafficPatch {
    pub total_rx: Option<i64>,
    pub total_tx: Option<i64>,
    pub month_rx: Option<i64>,
    pub month_tx: Option<i64>,
}
fn usd() -> String {
    "USD".into()
}
fn monthly() -> String {
    "monthly".into()
}
fn sum() -> String {
    "sum".into()
}
fn one() -> u32 {
    1
}
fn binary() -> u32 {
    1024
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Traffic {
    pub total_rx: i64,
    pub total_tx: i64,
    pub month_rx: i64,
    pub month_tx: i64,
    pub month_start: String,
    pub day_rx: i64,
    pub day_tx: i64,
    /// Unix seconds at which the next billing period starts, as of the reading
    /// just booked; zero where nothing computed it. See `agent_ws::file`.
    #[serde(skip)]
    pub next_reset: i64,
}

impl Traffic {
    /// This period's usage as the node's plan meters it. Summing both directions
    /// regardless would hold a plan billed on upload alone against the wrong
    /// figure. The traffic alert and `node_view` both read this, so the
    /// percentage an alert quotes matches the usage the pages show.
    pub fn month_used(&self, traffic_mode: &str) -> i64 {
        match traffic_mode {
            "up" => self.month_tx,
            "down" => self.month_rx,
            "max" => self.month_rx.max(self.month_tx),
            _ => self.month_rx.saturating_add(self.month_tx),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PingTask {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    pub target: String,
    #[serde(default)]
    pub interval: i64,
    #[serde(default)]
    pub nodes: Vec<i64>,
    /// Nodes created later are assigned this probe as they are added. Existing
    /// nodes follow `nodes` alone.
    #[serde(default)]
    pub auto_join: bool,
    /// The assignments the editor started from. When given on an update, only
    /// the difference between it and `nodes` is applied, so an assignment made
    /// while the editor was open -- a node joining through `auto_join` -- is
    /// not removed by a list that predates it.
    #[serde(default, skip_serializing)]
    pub base: Option<Vec<i64>>,
}

/// Points SQLite's temporary files -- the copy `VACUUM` rebuilds the database
/// into, and any sort too large for memory -- at the directory holding the
/// database. Every deployment keeps that directory writable and sized for the
/// database (the unit's `ReadWritePaths`, the image's /data), and the backup and
/// restore scratch files already go there.
///
/// SQLite otherwise tries $SQLITE_TMPDIR, $TMPDIR, /var/tmp, /usr/tmp, /tmp and
/// the working directory. The Docker image is built from scratch and has none of
/// them writable. The rebuilt copy stays in a page cache sized like the main
/// database's 8 MiB and needs a file only beyond it, so `VACUUM` would succeed
/// on a database compacting to 6.3 MB and fail on one compacting to 9 MB, with
/// "unable to determine a suitable directory for temporary files". SQLite
/// unlinks each file as it opens it, so none remain there.
///
/// Process-wide and not thread-safe, so it is called once, before any
/// connection is opened. A bare file name keeps SQLite's own search, which ends
/// at the working directory holding it.
pub fn temp_files_beside(database: &str) -> Result<()> {
    let Some(dir) = std::path::Path::new(database).parent().filter(|d| !d.as_os_str().is_empty()) else {
        return Ok(());
    };
    let dir = dir.to_string_lossy().replace('\'', "''");
    Connection::open_in_memory()?.execute_batch(&format!("PRAGMA temp_store_directory = '{dir}'"))?;
    Ok(())
}

/// Restricts the database to its owner.
///
/// It is the credential store: node tokens in the clear, the GitHub client
/// secret, the password hash. SQLite creates it under the umask, which at a
/// default 022 is world-readable, and the WAL and shm files hold the same rows.
///
/// Best effort: a filesystem without Unix modes still works.
fn restrict(path: &str) {
    for file in [path.to_owned(), format!("{path}-wal"), format!("{path}-shm")] {
        own_only(&file);
    }
}

/// One file, owner-only.
fn own_only(file: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
    }
}

/// Opens a read-only connection to the database: [`Db`]'s reader, and the one
/// [`Db::backup_into`] exports through. Read-only from the open, so no statement
/// reaching it can write. It inherits none of the PRAGMAs in `SCHEMA`, so the
/// busy timeout is set again; without it, a checkpoint racing a read would
/// return SQLITE_BUSY immediately.
fn read_only(file: &str) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

/// The `main` database's path as SQLite reports it, empty for `:memory:`.
/// Queried rather than cached so there is a single answer to which file is
/// open.
fn main_file(conn: &Connection) -> String {
    conn.query_row("PRAGMA database_list", [], |r| r.get(2)).unwrap_or_default()
}

fn bytes_of(file: &str) -> i64 {
    std::fs::metadata(file).map(|m| m.len() as i64).unwrap_or(0)
}

/// Bytes the database occupies. The WAL is included: committed rows remain there
/// until a checkpoint folds them into the main file, so the two together are what
/// an operator sees on disk.
fn on_disk(file: &str) -> i64 {
    bytes_of(file) + bytes_of(&format!("{file}-wal"))
}

/// The rows behind the latency chart: one node's probe results over a window,
/// bucketed and in time order. Everything the chart draws is folded out of them
/// in [`close_bucket`].
///
/// The key is `(node_id, ts, task_id)`, so this is a seek and the rows emerge
/// sorted without a sorter, which is what allows the fold to hold one bucket at
/// a time. Asking SQLite for the summary instead cost three sorts of the whole
/// window -- two window passes and a GROUP BY -- against this single scan: on a
/// week of four probes, 284 ms against 54 ms, all of it holding the connection
/// the agents write through.
///
/// A constant because the query plan is asserted against it in
/// `rekeying_ping_record_keeps_the_rows_and_lets_the_chart_query_seek`.
const PING_ROWS: &str = "SELECT ts/?3, task_id, latency FROM ping_record
     WHERE node_id=?1 AND ts>=?2
           AND task_id IN (SELECT task_id FROM ping_node WHERE node_id=?1)
     ORDER BY ts";

/// [`PING_ROWS`] for the hourly tier: the folded hours before the watermark
/// `?4`, in time order off the key.
const PING_HOURS: &str = "SELECT ts/?3, task_id, answered, lost, latency, lo, hi FROM ping_hour
     WHERE node_id=?1 AND ts>=?2 AND ts<?4
           AND task_id IN (SELECT task_id FROM ping_node WHERE node_id=?1)
     ORDER BY ts";

/// Minute rows are kept this many days at most, and windows up to this wide are
/// drawn from them. It is the widest window where they change what is drawn: at
/// the 1,440-point budget a week is 7-minute points, where hourly rows would
/// give 168. A month is half-hour points from minute rows and hourly from the
/// tier, which a chart the width of a screen cannot tell apart.
pub const DETAIL_DAYS: i64 = 7;

/// The longest history a hub keeps. A year spans the longest billing cycle the
/// panel records, so a machine paid annually can be judged over a whole term.
/// At 100 nodes with four probes the hourly tier holds about 145 MiB for it,
/// where minute rows would hold 6.6 GiB.
pub const MAX_RETENTION_DAYS: i64 = 365;

/// History kept where the panel has never saved a value: a month. Its hourly
/// tier adds about 0.12 MiB per node with four probes to the week of minute rows
/// every setting keeps.
const DEFAULT_RETENTION_DAYS: i64 = 30;

/// How long after an hour ends its rows may still arrive. Metric rows are
/// written as they are stamped, but probe results wait in the session until a
/// frame from a later minute arrives, and an agent may send one as seldom as
/// once an hour: its `--interval` and a probe's interval are both capped at
/// 3600 seconds.
const LATE: i64 = 3_600 + 60;

/// Setting holding the start of the first hour not yet folded into the hourly
/// tier. Internal: the settings routes neither return nor accept it.
pub(crate) const ROLLED: &str = "history_rolled";

/// One chart window as the database answers it.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    /// Start of the window, in unix seconds.
    pub since: i64,
    /// Seconds each returned point covers: whole minutes, or whole hours when
    /// `hourly`, so that no hourly row straddles two points.
    pub step: i64,
    /// Whether the window reaches past [`DETAIL_DAYS`] and is read from the
    /// hourly tier.
    pub hourly: bool,
}

#[cfg(test)]
impl Span {
    /// A window read from minute rows alone.
    pub fn minutes(since: i64, step: i64) -> Self {
        Span { since, step, hourly: false }
    }
}

/// Lets a caller waiting on the connection take it between the steps of a long
/// maintenance run. Dropping the guard alone does not: `std::sync::Mutex` is
/// not fair, and the thread releasing it takes it back before a woken waiter
/// runs. Without the pause, on the upgrade of 90 days of 100 nodes, a request
/// would wait up to 12 s behind a prune releasing the lock between nodes.
fn let_waiters_in() {
    std::thread::sleep(std::time::Duration::from_millis(1));
}

/// Set once the hub begins to stop, and checked between the steps of
/// `roll_up` and `prune`. The runtime waits on blocking work before the process
/// exits, so the catch-up after an upgrade, minutes long, would otherwise hold
/// the exit past systemd's 90-second stop timeout and end in SIGKILL. Each step
/// commits on its own, and the next pass resumes where this one stopped.
static HALTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn halt() {
    HALTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn halted() -> bool {
    HALTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The first hour not yet folded into the hourly tier, `None` before the first
/// rollup, while every row is still a minute row.
fn rolled(conn: &Connection) -> Result<Option<i64>> {
    let value: Option<String> =
        conn.query_row("SELECT value FROM setting WHERE key=?1", [ROLLED], |r| r.get(0)).optional()?;
    Ok(value.and_then(|v| v.parse().ok()))
}

/// The earliest `ts` across `tables`; see [`edge`].
fn oldest(conn: &Connection, tables: &[&str]) -> Result<Option<i64>> {
    edge(conn, tables, false, i64::MIN)
}

/// The latest `ts` across `tables`; see [`edge`].
fn newest(conn: &Connection, tables: &[&str]) -> Result<Option<i64>> {
    edge(conn, tables, true, i64::MIN)
}

/// The earliest, or with `latest` the latest, `ts` at or after `from` across
/// `tables`, sought node by node: every key here begins with `node_id`, and
/// `MIN(ts)` over a whole table scans it, 15.9 s at 90 days of 100 nodes
/// against 1.8 ms this way. `tables` are names from [`TABLES`].
fn edge(conn: &Connection, tables: &[&str], latest: bool, from: i64) -> Result<Option<i64>> {
    let aggregate = if latest { "MAX" } else { "MIN" };
    let per_node: Vec<String> = tables
        .iter()
        .map(|t| {
            format!(
                "SELECT (SELECT {aggregate}(ts) FROM {t} WHERE node_id=n.id AND ts>=?1) AS ts FROM node n"
            )
        })
        .collect();
    let sql = format!("SELECT {aggregate}(ts) FROM ({})", per_node.join(" UNION ALL "));
    Ok(conn.query_row(&sql, [from], |r| r.get(0))?)
}

/// Probe results as the latency fold receives them. A stored result is a
/// single answer or a single loss; an hourly row is that hour's answers,
/// represented by their median, and its losses.
struct Sample {
    answered: i64,
    lost: i64,
    median: Option<i64>,
    lo: Option<i64>,
    hi: Option<i64>,
}

impl Sample {
    /// One stored result. A timeout is stored as -1: counted as lost, and kept
    /// out of the median.
    fn result(latency: i64) -> Self {
        let answer = (latency >= 0).then_some(latency);
        Sample {
            answered: i64::from(answer.is_some()),
            lost: i64::from(answer.is_none()),
            median: answer,
            lo: answer,
            hi: answer,
        }
    }
}

/// One probe's samples within one bucket.
#[derive(Default)]
struct Tally {
    /// Each sample's median and the answers it stands for.
    medians: Vec<(i64, i64)>,
    lost: i64,
    lo: Option<i64>,
    hi: Option<i64>,
}

impl Tally {
    fn add(&mut self, s: Sample) {
        if let Some(median) = s.median {
            self.medians.push((median, s.answered));
        }
        self.lost += s.lost;
        self.lo = self.lo.into_iter().chain(s.lo).min();
        self.hi = self.hi.into_iter().chain(s.hi).max();
    }

    fn answered(&self) -> i64 {
        self.medians.iter().map(|m| m.1).sum()
    }

    /// The median of the answers, each sample's median counted once per answer
    /// it stands for. Over single results that is the ordinary median, the
    /// middle two averaged. Over hourly rows it is exact while a bucket is one
    /// hour and an approximation once it spans several, since the hours'
    /// medians stand in for the answers themselves.
    fn median(&mut self) -> Option<i64> {
        self.medians.sort_unstable();
        let total = self.answered();
        let at = |rank: i64| {
            let mut seen = 0;
            self.medians.iter().find(|m| {
                seen += m.1;
                seen >= rank
            })
        };
        // The 1-based ranks of the middle answer, or of the middle two.
        Some((at((total + 1) / 2)?.0 + at(total / 2 + 1)?.0) / 2)
    }
}

/// The longest the reports' writes wait for their commit; see `Db::batched`.
pub const BATCH: std::time::Duration = std::time::Duration::from_secs(1);

/// The writer, holding the reports' open batch; see [`Db::batched`].
struct Batch<'a> {
    conn: MutexGuard<'a, Connection>,
    lost: &'a AtomicBool,
}

impl std::ops::Deref for Batch<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.conn
    }
}

/// A statement that fails on a full disk or an I/O error can take the whole
/// batch with it, including bookings that already returned. Nothing else ends
/// the batch while this is held, so a connection back in autocommit means it
/// was rolled back.
impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if self.conn.is_autocommit() {
            self.lost.store(true, Ordering::SeqCst);
        }
    }
}

/// Locks `mutex`, and when it is taken, waits with this thread's share of the
/// runtime handed to another.
///
/// A vacuum or a restore holds the writer for as long as the disk takes to
/// rewrite the file: minutes, on a slow one. Requests, browser streams, agent
/// handshakes and the hourly housekeeping reach it from async tasks, and each
/// waiting in place would take a worker thread with it: on one core with a
/// browser stream open, a 13 s vacuum would hold every other request for 12.5 s.
///
/// ponytail: each waiter holds a blocking thread -- during a vacuum or a
/// restore, every open browser stream and connected agent, plus each request
/// arriving meanwhile. Past tokio's default of 512 the next waiter stalls a
/// worker again; refuse waiters past a limit, as the history charts do, if
/// hubs reach that.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let wait = || mutex.lock().unwrap_or_else(|e| e.into_inner());
            // `block_in_place` panics on a current-thread runtime, which is
            // what `#[tokio::test]` runs. Off the runtime's workers -- in
            // `spawn_blocking`, or already in `block_in_place` -- it calls the
            // closure as it is.
            match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
                Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(wait),
                _ => wait(),
            }
        }
    }
}

/// Closing a connection rolls back its open transaction: the batch is committed
/// first.
impl Drop for Db {
    fn drop(&mut self) {
        self.commit_batch();
    }
}

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        // Queried before CREATE TABLE runs: a file with no tables receives the
        // current schema directly rather than the history of how it was reached.
        let fresh = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table'", [], |r| r.get::<_, i64>(0))?
            == 0;
        conn.execute_batch(SCHEMA)?;
        restrict(path);

        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        migrate(&conn, if fresh { SCHEMA_VERSION } else { version })?;
        // A file from a release that kept no high marks gets them now, from its
        // rows. Otherwise deleting the newest node or probe before the next one
        // is created would lose its id, and `next_id` would issue it again.
        for table in ID_TABLES {
            put_setting(&conn, &format!("{table}_id_issued"), &issued(&conn, table)?.to_string())?;
        }
        let reader = match main_file(&conn) {
            file if file.is_empty() => None,
            file => Some(Mutex::new(read_only(&file)?)),
        };
        Ok(Self {
            reader,
            conn: Mutex::new(conn),
            lost: AtomicBool::new(false),
            failing: Recurring::new("committing the reports' writes"),
        })
    }

    /// The writer, with the reports' batch committed first: a transaction of
    /// its own cannot begin inside the batch, and what it reads or replaces -- a
    /// restore, a vacuum, an export -- must include it.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        let conn = lock(&self.conn);
        self.settle(&conn);
        conn
    }

    /// The writer for what agents' reports write: the traffic booking, the
    /// minute's history row, `last_seen` and probe results. These join one open
    /// transaction, committed by [`Db::commit_batch`] every [`BATCH`] or by the
    /// next use of [`Db::conn`], rather than each committing on its own.
    ///
    /// Every node writes three rows a minute, each a commit that appends whole
    /// pages to the WAL: at 300 nodes reporting each second, 15 commits a second
    /// writing 76.6 KiB/s to disk, against 5.2 KiB/s batched. A hub stopped
    /// without warning loses the open batch, up to one [`BATCH`] of writes, on
    /// top of the minute a held reading already risks (`agent_ws::file`); the
    /// traffic totals stay as they were, since an uncommitted booking leaves the
    /// baseline the next one subtracts from. A batch rolled back while the hub
    /// runs is reported by [`Db::batch_lost`], so the held readings it booked
    /// are booked again.
    ///
    /// Begun IMMEDIATE, taking the write lock at once. A deferred batch whose
    /// first statement reads holds only that snapshot, and a write from another
    /// process meanwhile -- `--reset-password` against a running hub -- would
    /// fail every write in the batch until its commit.
    fn batched(&self) -> Result<Batch<'_>> {
        let conn = lock(&self.conn);
        // Also true after a batch was rolled back: the next write opens a new one.
        if conn.is_autocommit() {
            conn.execute_batch("BEGIN IMMEDIATE")?;
        }
        Ok(Batch { conn, lost: &self.lost })
    }

    /// The writer with the reports' batch left open, for reads on the reports'
    /// own path: through [`Db::conn`] they would commit it at their own rate.
    fn current(&self) -> MutexGuard<'_, Connection> {
        lock(&self.conn)
    }

    /// Commits the reports' open batch, if any; see [`Db::batched`].
    pub fn commit_batch(&self) {
        self.settle(&lock(&self.conn));
    }

    /// Commits the open batch, if any. One that fails to commit is rolled back
    /// rather than left open, where every later write would join a transaction
    /// that cannot commit.
    ///
    /// A full disk fails every batch until it is cleared, and is logged as a
    /// [`Recurring`] failure rather than once each [`BATCH`].
    fn settle(&self, conn: &Connection) {
        if conn.is_autocommit() {
            return;
        }
        match conn.execute_batch("COMMIT") {
            Ok(()) => {
                self.failing.succeeded();
            }
            Err(e) => {
                self.failing.failed(e.sqlite_error_code(), &e);
                let _ = conn.execute_batch("ROLLBACK");
                self.lost.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Whether a batch was rolled back since the last call: the bookings in it
    /// returned, but none of them is stored.
    pub fn batch_lost(&self) -> bool {
        self.lost.swap(false, Ordering::SeqCst)
    }

    /// The connection the history charts read through: the read-only one, or
    /// the writer for `:memory:`.
    ///
    /// A scan holds its snapshot throughout, and with chart requests queued the
    /// next begins as the last ends, so no commit's checkpoint would find the
    /// reader idle and the WAL would keep every commit for as long as anyone
    /// sent them: 20 MB in 20 s at 100 commits a second, from four requests kept
    /// in flight. Before the scan the reader is idle, and a checkpoint taken
    /// here resets the WAL itself. Past 4 MiB only, as without readers the WAL
    /// stays within the 1 MiB `journal_size_limit` plus one transaction.
    ///
    /// Without waiting: an export is the one other reader, and waiting on it
    /// would hold the writer, and every agent report behind it, for the busy
    /// timeout.
    ///
    /// The writer is taken after the reader here and must never be held while
    /// taking the reader.
    fn reader(&self) -> MutexGuard<'_, Connection> {
        let Some(reader) = &self.reader else { return self.conn() };
        let reader = reader.lock().unwrap_or_else(|e| e.into_inner());
        // The open batch is invisible to this connection until committed. Not
        // waited for: behind a vacuum or a restore the chart would wait out the
        // writer, for rows at most one `BATCH` newer.
        if let Ok(conn) = self.conn.try_lock() {
            self.settle(&conn);
        }
        if bytes_of(&format!("{}-wal", reader.path().unwrap_or_default())) > 4 << 20 {
            let conn = self.conn();
            let _ = conn.busy_timeout(std::time::Duration::ZERO);
            let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        }
        reader
    }

    // ---- settings ----

    pub fn get(&self, key: &str) -> Option<String> {
        self.lookup(key).ok().flatten()
    }

    /// The zone the hub dates "today", the digest and its alerts in.
    pub fn hub_zone(&self) -> Zone {
        Zone::hub(self.get("timezone").as_deref())
    }

    /// As [`Db::get`], with a failed read kept apart from an absent key, for a
    /// caller that would otherwise act on "nothing saved".
    pub fn lookup(&self, key: &str) -> Result<Option<String>> {
        setting(&self.conn(), key)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        put_setting(&self.conn(), key, value)
    }

    /// Stores the GitHub allow list and drops the bindings of the logins it no
    /// longer names, both or neither: a removal stored without its prune would
    /// leave the old account bound when the name is added back.
    pub fn set_github_allowed(&self, list: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ids = setting(&tx, crate::auth::GITHUB_IDS)?.unwrap_or_default();
        put_setting(&tx, "github_allowed_users", list)?;
        put_setting(&tx, crate::auth::GITHUB_IDS, &crate::auth::keep_listed(&ids, list))?;
        tx.commit()?;
        Ok(())
    }

    /// The GitHub account id `login` is bound to, binding it to `id` when it has
    /// none; `None` when the allow list no longer names it. The list is read
    /// again under the writer lock: a save that removed the name during the
    /// OAuth exchange would otherwise be followed by a binding the removal was
    /// meant to clear.
    pub fn bind_github(&self, login: &str, id: &str) -> Result<Option<String>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let list = setting(&tx, "github_allowed_users")?.unwrap_or_default();
        if !crate::auth::allowed_logins(&list).iter().any(|l| l == login) {
            return Ok(None);
        }
        let ids = setting(&tx, crate::auth::GITHUB_IDS)?.unwrap_or_default();
        if let Some(bound) = crate::auth::bound_id(&ids, login) {
            return Ok(Some(bound.to_owned()));
        }
        let pair = format!("{login}:{id}");
        put_setting(
            &tx,
            crate::auth::GITHUB_IDS,
            &if ids.is_empty() { pair } else { format!("{ids},{pair}") },
        )?;
        tx.commit()?;
        Ok(Some(id.to_owned()))
    }

    // ---- nodes ----

    pub fn nodes(&self) -> Result<Vec<Node>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!("SELECT {NODE_COLUMNS} FROM node ORDER BY sort, id"))?;
        let rows = stmt.query_map([], |r| Ok(row_to_node(r)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn node(&self, id: i64) -> Result<Option<Node>> {
        Ok(self
            .conn()
            .prepare_cached(&format!("SELECT {NODE_COLUMNS} FROM node WHERE id = ?1"))?
            .query_row([id], |r| Ok(row_to_node(r)))
            .optional()?)
    }

    /// Creates a node and returns its id.
    ///
    /// One transaction: `accumulate` reads the `traffic` row on every report, so
    /// a node lacking one cannot report. The node also takes every `auto_join`
    /// probe here, at most [`Self::MAX_PROBES_PER_NODE`] rows, a limit
    /// `save_ping_task` enforces.
    pub fn create_node(&self, n: &Node, token: &str) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let id = next_id(&tx, "node")?;
        tx.execute(
            // A new node goes first, where the one who just added it looks. The
            // caller sends sort 0, which would tie with whatever the last reorder
            // placed first.
            "INSERT INTO node (id, name, token, sort, public, price, currency, billing_cycle,
                               expires_at, remark, traffic_limit, traffic_mode, traffic_reset_day, created_at,
                               group_name, traffic_reset_time, billing_timezone, traffic_base)
             VALUES (?14,?1,?2,(SELECT COALESCE(MIN(sort),1)-1 FROM node),?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,
                     ?15,?16,?17)",
            params![
                n.name,
                token,
                n.public,
                n.price,
                n.currency,
                n.billing_cycle,
                n.expires_at,
                n.remark,
                n.traffic_limit,
                n.traffic_mode,
                n.traffic_reset_day,
                Utc::now().timestamp(),
                "",
                id,
                n.traffic_reset_time,
                n.billing_timezone,
                n.traffic_base
            ],
        )?;
        // Created in a group, it joins that group's rows as a node moved into it
        // later would, rather than drag the group's tab to the front.
        if !n.group.is_empty() {
            Self::gather_into_group(&tx, &[id], &n.group)?;
            tx.execute("UPDATE node SET group_name=?1 WHERE id=?2", params![n.group, id])?;
        }
        // Only a registration without `--name` arrives unnamed; the panel
        // requires a name.
        if n.name.is_empty() {
            tx.execute("UPDATE node SET name = ?1 WHERE id = ?2", params![format!("节点 {id}"), id])?;
        }
        tx.execute("INSERT INTO traffic (node_id) VALUES (?1)", [id])?;
        tx.execute(
            "INSERT INTO ping_node (task_id, node_id) SELECT id, ?1 FROM ping_task WHERE auto_join",
            [id],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// How many nodes were created at or after `ts`. Bounds what one registration
    /// window can add; see `api::REGISTER_LIMIT`.
    pub fn nodes_created_since(&self, ts: i64) -> Result<i64> {
        Ok(self.conn().query_row("SELECT COUNT(*) FROM node WHERE created_at >= ?1", [ts], |r| r.get(0))?)
    }

    /// Records when the node last reported, with the capacities that report
    /// carried. Written with each metric row and once more as the session ends,
    /// so an offline node shows the disk it last had rather than the one it
    /// connected with. A capacity absent from `metrics` keeps its stored value.
    pub fn touch_seen(&self, id: i64, ts: i64, metrics: &serde_json::Value) -> Result<()> {
        let n = |k: &str| metrics.get(k).and_then(serde_json::Value::as_i64);
        self.batched()?
            .prepare_cached(
                "UPDATE node SET last_seen=?2, mem_total=COALESCE(?3,mem_total),
                                 swap_total=COALESCE(?4,swap_total), disk_total=COALESCE(?5,disk_total)
                 WHERE id=?1",
            )?
            .execute(params![id, ts, n("mem_total"), n("swap_total"), n("disk_total")])?;
        Ok(())
    }

    /// False when no node has this id.
    pub fn update_node(&self, id: i64, n: &NodePatch) -> Result<bool> {
        self.update_nodes(&[id], n)
    }

    /// Applies one patch to every node in `ids` in a single transaction. False,
    /// with nothing written, when any of them no longer exists: a batch applied
    /// to part of what was selected would leave the panel to work out which part.
    pub fn update_nodes(&self, ids: &[i64], n: &NodePatch) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some(group) = n.group.as_deref().filter(|g| !g.is_empty()) {
            Self::gather_into_group(&tx, ids, group)?;
        }
        {
            let mut update = tx.prepare(
                "UPDATE node SET name=COALESCE(?2,name), public=COALESCE(?3,public),
                                 price=COALESCE(?4,price), currency=COALESCE(?5,currency),
                                 billing_cycle=COALESCE(?6,billing_cycle),
                                 expires_at=CASE WHEN ?7 THEN ?8 ELSE expires_at END,
                                 remark=COALESCE(?9,remark), traffic_limit=COALESCE(?10,traffic_limit),
                                 traffic_mode=COALESCE(?11,traffic_mode),
                                 traffic_reset_day=COALESCE(?12,traffic_reset_day),
                                 notify=COALESCE(?13,notify), country_pin=COALESCE(?14,country_pin),
                                 ipv4_pin=COALESCE(?15,ipv4_pin), ipv6_pin=COALESCE(?16,ipv6_pin),
                                 group_name=COALESCE(?17,group_name),
                                 public_remark=COALESCE(?18,public_remark),
                                 traffic_reset_time=COALESCE(?19,traffic_reset_time),
                                 billing_timezone=COALESCE(?20,billing_timezone),
                                 traffic_base=COALESCE(?21,traffic_base),
                                 domain_public=COALESCE(?22,domain_public)
                 WHERE id=?1",
            )?;
            for id in ids {
                let found = update.execute(params![
                    id,
                    n.name,
                    n.public,
                    n.price,
                    n.currency,
                    n.billing_cycle,
                    n.expires_at.is_some(),
                    n.expires_at.as_ref().and_then(|v| v.as_deref()),
                    n.remark,
                    n.traffic_limit,
                    n.traffic_mode,
                    n.traffic_reset_day,
                    n.notify,
                    n.country_pin,
                    n.ipv4_pin,
                    n.ipv6_pin,
                    n.group,
                    n.public_remark,
                    n.traffic_reset_time,
                    n.billing_timezone,
                    n.traffic_base,
                    n.domain_public
                ])?;
                // Dropping the transaction uncommitted rolls back the nodes
                // already updated.
                if found == 0 {
                    return Ok(false);
                }
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Moves nodes about to enter `group` behind its last member, or to the end of
    /// the list when it has none. Themes order groups by first appearance, so a
    /// node entering from elsewhere in the list would otherwise drag its group's
    /// tab along. A whole group taking a new name stays where it is.
    fn gather_into_group(tx: &rusqlite::Transaction, ids: &[i64], group: &str) -> Result<()> {
        let list = tx
            .prepare("SELECT id, group_name FROM node ORDER BY sort, id")?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let (entering, mut rest): (Vec<_>, Vec<_>) =
            list.into_iter().partition(|(id, from)| ids.contains(id) && from != group);
        let Some((_, first)) = entering.first() else { return Ok(()) };
        let renamed = !first.is_empty()
            && entering.iter().all(|(_, from)| from == first)
            && !rest.iter().any(|(_, g)| g == first || g == group);
        if renamed {
            return Ok(());
        }
        let at = rest.iter().rposition(|(_, g)| g == group).map_or(rest.len(), |last| last + 1);
        rest.splice(at..at, entering);
        let mut update = tx.prepare("UPDATE node SET sort=?2 WHERE id=?1")?;
        for (sort, (id, _)) in rest.iter().enumerate() {
            update.execute(params![id, sort as i64])?;
        }
        Ok(())
    }

    pub fn set_expiry(&self, id: i64, date: &str) -> Result<()> {
        self.conn().execute("UPDATE node SET expires_at=?2 WHERE id=?1", params![id, date])?;
        Ok(())
    }

    pub fn set_down_since(&self, id: i64, ts: i64) -> Result<()> {
        self.conn().execute("UPDATE node SET down_since=?2 WHERE id=?1", params![id, ts])?;
        Ok(())
    }

    pub fn reorder_nodes(&self, ids: &[i64]) -> Result<()> {
        self.reorder("node", ids)
    }

    pub fn reorder_ping_tasks(&self, ids: &[i64]) -> Result<()> {
        self.reorder("ping_task", ids)
    }

    /// Renumbers `sort` from a list that must name every row exactly once, so a
    /// tab that missed an insert or a delete cannot renumber around it.
    fn reorder(&self, table: &str, ids: &[i64]) -> Result<()> {
        let unique: HashSet<_> = ids.iter().collect();
        if unique.len() != ids.len() {
            refuse!("排序里有重复的条目");
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let count: i64 = tx.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
        if count as usize != ids.len() {
            refuse!("列表已在别处改动，刷新后再排序");
        }
        let sql = format!("UPDATE {table} SET sort=?2 WHERE id=?1");
        for (sort, id) in ids.iter().enumerate() {
            if tx.execute(&sql, params![id, sort as i64])? != 1 {
                refuse!("列表已在别处改动，刷新后再排序");
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// False when no node has this id.
    pub fn delete_node(&self, id: i64) -> Result<bool> {
        let conn = self.conn();
        // `ping_record` carries no foreign key -- it is WITHOUT ROWID and keyed
        // for the chart query -- so it is cleared explicitly; the other history
        // tables cascade.
        conn.execute("DELETE FROM ping_record WHERE node_id = ?1", [id])?;
        Ok(conn.execute("DELETE FROM node WHERE id = ?1", [id])? > 0)
    }

    /// Replaces a node's token, which immediately locks out the old one. False
    /// when no node has this id.
    pub fn reset_token(&self, id: i64, token: &str) -> Result<bool> {
        Ok(self.conn().execute("UPDATE node SET token=?2 WHERE id=?1", params![id, token])? > 0)
    }

    pub fn node_by_token(&self, token: &str) -> Result<Option<i64>> {
        Ok(self.conn().query_row("SELECT id FROM node WHERE token = ?1", [token], |r| r.get(0)).optional()?)
    }

    /// Stores the facts an agent sends on connect and again whenever they change,
    /// and reports whether the node still requires a country lookup for `source`,
    /// the address `agent_ws::country_source` chose. An empty `source` has no
    /// country and is never owed one. Capacities are not among them, even where an agent still
    /// sends them: they change with every mount, and [`Db::touch_seen`] keeps
    /// them from the reports.
    ///
    /// A new source invalidates the previous country, so the two move together in
    /// one statement: `SET` reads the row as it was, so the comparison is against
    /// the stored address rather than the one being written. The pair replaced
    /// moves to `country_prev_ip` / `country_prev` if it had an answer, and a
    /// source equal to that address takes its answer back without a lookup.
    pub fn save_facts(&self, id: i64, f: &serde_json::Value, ip: &str, source: &str) -> Result<bool> {
        // Six of these -- os, kernel, arch, virt, cpu_name, agent_version -- go
        // straight into the anonymous public frame, which is rebuilt and pushed to
        // every viewer every two seconds, so without a ceiling one node would
        // determine that frame's size. 128 rather than 64: a real PRETTY_NAME runs
        // to about 60 characters and a CPU model to about 50.
        let s = |k: &str| reported_text(f.get(k).and_then(|v| v.as_str()).unwrap_or(""), 128);
        let n = |k: &str| f.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        let conn = self.conn();
        conn.execute(
            "UPDATE node SET hostname=?2, os=?3, kernel=?4, arch=?5, virt=?6, cpu_name=?7,
                             cpu_cores=?8, agent_version=?9, ip=?10, ipv4=?11, ipv6=?12, country_ip=?13,
                             country=CASE WHEN country_ip=?13 THEN country
                                          WHEN country_prev_ip=?13 THEN country_prev ELSE '' END,
                             country_prev_ip=CASE WHEN country_ip=?13 OR country='' THEN country_prev_ip
                                                  ELSE country_ip END,
                             country_prev=CASE WHEN country_ip=?13 OR country='' THEN country_prev
                                               ELSE country END
             WHERE id=?1",
            params![
                id,
                s("hostname"),
                s("os"),
                s("kernel"),
                s("arch"),
                s("virt"),
                s("cpu_name"),
                n("cpu_cores"),
                s("agent_version"),
                ip,
                s("ipv4"),
                s("ipv6"),
                source
            ],
        )?;
        let blank: bool = conn.query_row("SELECT country = '' FROM node WHERE id=?1", [id], |r| r.get(0))?;
        Ok(blank && !source.is_empty())
    }

    /// Records where the hub saw a node over the address family its session is
    /// not in. Kept apart from `save_facts`, which an agent's hello rewrites: the
    /// two arrive on different connections, in no fixed order.
    pub fn set_ip_other(&self, id: i64, ip: &str) -> Result<()> {
        // Unchanged is not written: a reconnecting agent, or a token holder
        // repeating the request, would otherwise cost a write transaction each.
        self.conn().execute("UPDATE node SET ip_other=?2 WHERE id=?1 AND ip_other<>?2", params![id, ip])?;
        Ok(())
    }

    /// Records the domain the agent used to open its latest WebSocket session.
    /// A valid domain replaces the old one; an absent or malformed Host leaves
    /// the last one intact.
    pub fn set_report_domain(&self, id: i64, domain: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE node SET report_domain=?2 WHERE id=?1 AND report_domain<>?2",
            params![id, domain],
        )?;
        Ok(())
    }

    /// Stores the latest average report interval, if it has changed.
    pub fn set_report_interval(&self, id: i64, seconds: u64) -> Result<()> {
        self.conn().execute(
            "UPDATE node SET report_interval=?2 WHERE id=?1 AND report_interval<>?2",
            params![id, seconds as i64],
        )?;
        Ok(())
    }

    /// Whether the node still lacks a country for `source`: false once a lookup
    /// has landed, or once the node has moved to another address.
    pub fn country_owed(&self, id: i64, source: &str) -> Result<bool> {
        // Asked with every heartbeat of a node whose country no lookup has
        // answered, so cached, and on the batch rather than committing it.
        let owed = self
            .current()
            .prepare_cached("SELECT country = '' FROM node WHERE id=?1 AND country_ip=?2")?
            .query_row(params![id, source], |r| r.get(0))
            .optional()?;
        Ok(owed.unwrap_or(false))
    }

    /// Records the country a lookup returned, unless the node moved to another
    /// address while the lookup was outstanding. This is the same rule
    /// `save_facts` encodes in its `CASE`: the country belongs to the address it
    /// was asked about, so a late answer for an address the node has left is not
    /// an answer about the node. Kept apart from the panel's own writes:
    /// `update_node` never touches this column.
    pub fn set_country(&self, id: i64, cc: &str, source: &str) -> Result<()> {
        self.conn()
            .execute("UPDATE node SET country=?2 WHERE id=?1 AND country_ip=?3", params![id, cc, source])?;
        Ok(())
    }

    // ---- traffic ----

    /// Every node's counters in one query, because the node list renders a row per
    /// node and a query per node would queue the agents' writes behind it.
    ///
    /// The period counters are gated on the period they were written for. They
    /// restart lazily in `accumulate`, on the node's next report, so a node
    /// offline since before a boundary still holds the previous period's bytes on
    /// disk. This is the only reader, so the rule lives in one place.
    pub fn all_traffic(&self) -> HashMap<i64, Traffic> {
        let hub = self.hub_zone();
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT t.node_id, t.total_rx, t.total_tx, t.month_rx, t.month_tx, t.month_start,
                    t.day_rx, t.day_tx, t.day_start, n.traffic_reset_day, n.traffic_reset_time,
                    n.billing_timezone
                 FROM traffic t JOIN node n ON n.id = t.node_id",
        ) else {
            return HashMap::new();
        };
        let now = Utc::now();
        let day = hub.date(now).to_string();
        let rows = stmt.query_map([], |r| {
            // Zero rather than absent: a theme drawing a meter requires a
            // number.
            let current = |stored: String, now: &str, rx: i64, tx: i64| {
                if stored == now {
                    (rx, tx)
                } else {
                    (0, 0)
                }
            };
            let billing = Zone::billing(&r.get::<_, String>(11)?, &hub);
            let period = period_start(billing_date(now, r.get(10)?, &billing), r.get(9)?).to_string();
            let (month_rx, month_tx) = current(r.get(5)?, &period, r.get(3)?, r.get(4)?);
            let (day_rx, day_tx) = current(r.get(8)?, &day, r.get(6)?, r.get(7)?);
            Ok((
                r.get::<_, i64>(0)?,
                Traffic {
                    total_rx: r.get(1)?,
                    total_tx: r.get(2)?,
                    month_rx,
                    month_tx,
                    month_start: period,
                    day_rx,
                    day_tx,
                    next_reset: 0,
                },
            ))
        });
        rows.map(|r| r.flatten().collect()).unwrap_or_default()
    }

    /// Runs a statement on the writer, for tests that need the database to fail.
    #[cfg(test)]
    pub fn execute_for_test(&self, sql: &str) {
        self.conn().execute_batch(sql).unwrap();
    }

    /// The traffic row as stored, without the period gate `all_traffic` applies,
    /// for tests that compare what two ways of booking left behind.
    #[cfg(test)]
    pub fn stored_traffic(&self, node_id: i64) -> Traffic {
        self.conn()
            .query_row(
                "SELECT total_rx, total_tx, month_rx, month_tx, month_start, day_rx, day_tx
                 FROM traffic WHERE node_id=?1",
                [node_id],
                |r| {
                    Ok(Traffic {
                        total_rx: r.get(0)?,
                        total_tx: r.get(1)?,
                        month_rx: r.get(2)?,
                        month_tx: r.get(3)?,
                        month_start: r.get(4)?,
                        day_rx: r.get(5)?,
                        day_tx: r.get(6)?,
                        next_reset: 0,
                    })
                },
            )
            .expect("a traffic row")
    }

    /// Books one reading of a node's raw kernel counters into its running totals.
    ///
    /// A changed boot_id, or a counter that moved backwards, means the reading no
    /// longer continues the previous one; the total must not follow it downward.
    /// Readings arrive here about once a minute rather than with every report,
    /// which gives the same totals: see `agent_ws::file`.
    ///
    /// `at` is when the hub received the reading, and dates it for the day and
    /// billing period. A reading held back over midnight is booked after it, and
    /// still belongs to the day it arrived in.
    ///
    /// The node's reset and billing zone, and the hub's zone, are read here
    /// rather than passed in: they are one join from a row this already reads,
    /// and fetching them separately would cost every booking a second
    /// acquisition of the single write connection.
    ///
    /// `booted` is when the machine started, by the hub's clock: the arrival
    /// less the reported uptime.
    pub fn accumulate(
        &self,
        node_id: i64,
        boot_id: &str,
        (rx, tx): (i64, i64),
        at: DateTime<impl TimeZone>,
        booted: Option<i64>,
    ) -> Result<Traffic> {
        let at = at.with_timezone(&Utc);
        let conn = self.batched()?;
        let (
            prev_boot,
            last_rx,
            last_tx,
            mut total_rx,
            mut total_tx,
            mut month_rx,
            mut month_tx,
            month_start,
            mut day_rx,
            mut day_tx,
            day_start,
            reset_day,
            last_seen,
            reset_time,
            billing,
            hub,
        ) = conn
            .prepare_cached(
                "SELECT t.boot_id, t.last_rx, t.last_tx, t.total_rx, t.total_tx, t.month_rx, t.month_tx,
                    t.month_start, t.day_rx, t.day_tx, t.day_start, n.traffic_reset_day, n.last_seen,
                    n.traffic_reset_time, n.billing_timezone,
                    (SELECT value FROM setting WHERE key='timezone')
                 FROM traffic t JOIN node n ON n.id = t.node_id WHERE t.node_id=?1",
            )?
            .query_row([node_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, u32>(11)?,
                    r.get::<_, i64>(12)?,
                    r.get::<_, u32>(13)?,
                    r.get::<_, String>(14)?,
                    r.get::<_, Option<String>>(15)?,
                ))
            })?;
        let hub = Zone::hub(hub.as_deref());
        let billing = Zone::billing(&billing, &hub);

        // Only bytes this hub observed a counter climb through are booked.
        // Without a baseline under this exact boot there is nothing to subtract
        // from, and a bare reading represents the machine's entire history.
        //
        // The baseline can be missing in three ways, all handled identically. A
        // first reading has none. A reading that shrank under the same boot lost
        // one -- an interface included in the sum has disappeared -- so the
        // reading is the remainder of that history and booking it would count it
        // twice. A changed boot_id means the counters restarted, that the agent
        // now sums a different set of interfaces (it appends a digest of them,
        // so a device joining the sum is caught as well as one leaving it), or,
        // indistinguishably from the epoch alone, that a second machine shares
        // the token. Booking the reading would cost hundreds of gigabytes
        // against a total that only increases.
        //
        // Except for a machine that booted after the hub last heard from this
        // token: its counters started from zero while unobserved, so the reading
        // is exactly the bytes since boot -- a reboot during a hub outage would
        // otherwise lose the whole outage. A second machine sharing the token
        // booted before the other's last report, and an epoch whose kernel part
        // is unchanged is a different set of interfaces, not a restart. The
        // bytes between the last booking and the reboot remain lost.
        // `last_seen` trails the last report by up to a minute, so a machine
        // booted within it books its own bytes since boot, once; the next
        // report from the other moves `last_seen` past both boots.
        let unseen_boot = !prev_boot.is_empty()
            && prev_boot.split('/').next() != boot_id.split('/').next()
            && booted.is_some_and(|b| last_seen > 0 && b > last_seen);
        let (d_rx, d_tx) = if unseen_boot {
            info!("node {node_id} restarted after it was last seen; booking its counters since boot");
            (rx, tx)
        } else if prev_boot.is_empty() || prev_boot != boot_id {
            // Logged in either case: on a healthy node this is a reboot or the
            // agent summing a different set of interfaces, while one every few
            // seconds indicates two machines sharing a token or counted
            // interfaces coming and going. The value stays out of the log: it is
            // the agent's text.
            if !prev_boot.is_empty() {
                info!("node {node_id} reports a new boot_id; re-aligning");
            }
            (0, 0)
        } else {
            ((rx.saturating_sub(last_rx)).max(0), (tx.saturating_sub(last_tx)).max(0))
        };
        // Saturating rather than a plain `+`: the release profile disables
        // overflow checks, so a total near i64::MAX would wrap to a large
        // negative -- a lifetime figure that has decreased. Two paths reach this
        // column: a node's own counters, which arrive from another repository's
        // binary, and `set_traffic`, through which the panel writes corrections.
        // Clamping here covers both rather than each caller separately.
        total_rx = total_rx.saturating_add(d_rx);
        total_tx = total_tx.saturating_add(d_tx);
        month_rx = month_rx.saturating_add(d_rx);
        month_tx = month_tx.saturating_add(d_tx);
        day_rx = day_rx.saturating_add(d_rx);
        day_tx = day_tx.saturating_add(d_tx);

        // Both boundaries are calendar dates, each on its own calendar: the
        // month on the provider's (`billing_date`), "today" on the hub's.
        //
        // Never dated before a period the row already carries. The panel stamps
        // the current period with a correction, which a reading held back from
        // before the boundary would otherwise read as a new period and discard.
        // A date later than the stamp is used as it is, so a changed reset day
        // still takes effect. A stamp later than today came from a clock since
        // stepped back and is not honoured: it would hold both counters in that
        // period, which the read side answers as zero, until the date caught up.
        let now = Utc::now();
        let dated = |stored: &str, date: NaiveDate, today: NaiveDate| {
            stored
                .parse::<NaiveDate>()
                .ok()
                .filter(|stamp| *stamp <= today)
                .map_or(date, |stamp| stamp.max(date))
        };
        let billed = dated(
            &month_start,
            billing_date(at, reset_time, &billing),
            billing_date(now, reset_time, &billing),
        );
        let period = period_start(billed, reset_day).to_string();
        if month_start != period {
            // A new billing period restarts the month counter but not the total.
            month_rx = d_rx;
            month_tx = d_tx;
        }
        let day = dated(&day_start, hub.date(at), hub.date(now)).to_string();
        if day_start != day {
            day_rx = d_rx;
            day_tx = d_tx;
        }

        conn.prepare_cached(
            "UPDATE traffic SET boot_id=?2, last_rx=?3, last_tx=?4, total_rx=?5, total_tx=?6,
                            month_rx=?7, month_tx=?8, month_start=?9, day_rx=?10, day_tx=?11,
                            day_start=?12 WHERE node_id=?1",
        )?
        .execute(params![
            node_id, boot_id, rx, tx, total_rx, total_tx, month_rx, month_tx, period, day_rx, day_tx, day
        ])?;
        Ok(Traffic {
            total_rx,
            total_tx,
            month_rx,
            month_tx,
            month_start: period,
            day_rx,
            day_tx,
            next_reset: next_reset(at, reset_day, reset_time, &billing).timestamp(),
        })
    }

    /// Allows the panel to correct a total, for example after moving a node to
    /// new hardware.
    ///
    /// The corrected month figures are stamped with the current period; otherwise
    /// they would belong to whichever period the row still held, `all_traffic`
    /// would read them back as zero, and the node's next report would restart the
    /// counter and discard the correction.
    ///
    /// False when no node has this id.
    pub fn set_traffic(&self, node_id: i64, p: &TrafficPatch) -> Result<bool> {
        let hub = self.hub_zone();
        let conn = self.conn();
        let Some((reset_day, reset_time, billing)): Option<(u32, u32, String)> = conn
            .query_row(
                "SELECT traffic_reset_day, traffic_reset_time, billing_timezone FROM node WHERE id=?1",
                [node_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let billing = Zone::billing(&billing, &hub);
        let period = period_start(billing_date(Utc::now(), reset_time, &billing), reset_day).to_string();
        conn.execute(
            "UPDATE traffic SET total_rx=COALESCE(?2,total_rx), total_tx=COALESCE(?3,total_tx),
                 month_rx=COALESCE(?4,CASE WHEN month_start=?6 THEN month_rx ELSE 0 END),
                 month_tx=COALESCE(?5,CASE WHEN month_start=?6 THEN month_tx ELSE 0 END), month_start=?6
             WHERE node_id=?1",
            params![node_id, p.total_rx, p.total_tx, p.month_rx, p.month_tx, period],
        )?;
        Ok(true)
    }

    // ---- metrics ----

    pub fn insert_metric(&self, node_id: i64, ts: i64, m: &serde_json::Value) -> Result<()> {
        let f = |k: &str| m.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let n = |k: &str| m.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        self.batched()?
            .prepare_cached(
                "INSERT OR REPLACE INTO metric
               (node_id, ts, cpu, mem_used, swap_used, disk_used, net_rx, net_tx, tcp, udp, procs,
                net_rx_max, net_tx_max, cpu_max)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            )?
            .execute(params![
                node_id,
                ts,
                f("cpu"),
                n("mem_used"),
                n("swap_used"),
                n("disk_used"),
                n("net_rx"),
                n("net_tx"),
                n("tcp"),
                n("udp"),
                n("procs"),
                n("net_rx_max"),
                n("net_tx_max"),
                f("cpu_max")
            ])?;
        Ok(())
    }

    /// History for one node, one sample every `span.step` seconds.
    ///
    /// Bucketed rather than filtered on a multiple of `step`: rows normally land
    /// on the minute, but nothing enforces it, and a filter would return nothing
    /// for a stamp falling between grid lines.
    ///
    /// Averaged over the bucket rather than sampled from it. Keeping one row per
    /// bucket would reintroduce the 1/60 sampling the write side already rejects:
    /// the seven-day window integrated to 53.69 GB against the 27.52 GB the
    /// minutes hold, while averaging gives 28.02 GB, matching the accumulator.
    ///
    /// `swap_used`, `tcp`, `udp` and `procs` are returned although the official
    /// themes draw none of them from history: a theme the hub does not ship may.
    /// The counts are rounded, as in `fold_next`; a truncated mean would show
    /// a socket held half the bucket as none.
    ///
    /// The stamp is the bucket's start rather than a row inside it, so every
    /// series lands on one grid and the probe rows below can be shared.
    ///
    /// `net_rx_max`, `net_tx_max` and `cpu_max` are the bucket's highest rather
    /// than its mean, since a maximum of maxima loses nothing: a week's window
    /// peaks at the same rate as the minute that reached it. Each row counts as
    /// at least its own mean: rows predating the columns hold 0, and the mean,
    /// timed by the hub's arrivals rather than the agent's clock, can edge past
    /// the agent's own rates by the network's jitter.
    ///
    /// `minutes` is how many minute rows the bucket holds, against the
    /// `step / 60` it spans: a node offline for part of a bucket has its means
    /// taken over the minutes it reported, and a caller integrating the rates
    /// or showing availability needs the difference. That holds while the
    /// agent reports at least once a minute. A row is written only in a minute
    /// a report arrives, so past a 60-second `--interval` each row covers one
    /// interval and `minutes` falls in proportion: a fifth of the full count at
    /// 300 seconds.
    ///
    /// An hourly window reads the folded hours before the watermark and the
    /// minute rows after it, each hour weighted by the minutes it holds, so a
    /// bucket averages the same minutes it would have were they all still kept.
    /// The integer columns lose under one unit to the truncated hourly means.
    ///
    /// The minute rows read are the newest `DETAIL_DAYS` at most. Normally the
    /// watermark sits a few hours back, but it lags while a catch-up runs or a
    /// rollup keeps failing, and every minute row the node holds would then
    /// enter one request: 0.7–1.0 s per series at 90 days of 100 nodes during
    /// the catch-up after an upgrade, against 13–87 ms once it completes. The
    /// hours between the watermark and that week are missing from the chart
    /// until they are folded.
    pub fn metrics(&self, node_id: i64, span: Span) -> Result<Vec<serde_json::Value>> {
        let mut reader = self.reader();
        // One snapshot for every statement below. On the reader, a rollup can
        // otherwise commit between reading the watermark and reading the rows
        // on either side of it.
        let conn = reader.transaction()?;
        let row = |r: &rusqlite::Row<'_>| {
            Ok(serde_json::json!({
                "ts": r.get::<_, i64>(0)?, "cpu": r.get::<_, f64>(1)?,
                "mem_used": r.get::<_, i64>(2)?, "disk_used": r.get::<_, i64>(3)?,
                "net_rx": r.get::<_, i64>(4)?, "net_tx": r.get::<_, i64>(5)?,
                "net_rx_max": r.get::<_, i64>(6)?, "net_tx_max": r.get::<_, i64>(7)?,
                "cpu_max": r.get::<_, f64>(8)?, "minutes": r.get::<_, i64>(9)?,
                "swap_used": r.get::<_, i64>(10)?, "tcp": r.get::<_, i64>(11)?,
                "udp": r.get::<_, i64>(12)?, "procs": r.get::<_, i64>(13)?,
            }))
        };
        if !span.hourly {
            let mut stmt = conn.prepare_cached(
                "SELECT (MIN(ts)/?3)*?3, AVG(cpu), CAST(AVG(mem_used) AS INTEGER),
                        CAST(AVG(disk_used) AS INTEGER),
                        CAST(AVG(net_rx) AS INTEGER), CAST(AVG(net_tx) AS INTEGER),
                        MAX(MAX(net_rx, net_rx_max)), MAX(MAX(net_tx, net_tx_max)),
                        MAX(MAX(cpu, cpu_max)), COUNT(*), CAST(AVG(swap_used) AS INTEGER),
                        CAST(ROUND(AVG(tcp)) AS INTEGER), CAST(ROUND(AVG(udp)) AS INTEGER),
                        CAST(ROUND(AVG(procs)) AS INTEGER)
                 FROM metric WHERE node_id=?1 AND ts>=?2 GROUP BY ts/?3 ORDER BY ts/?3",
            )?;
            let rows = stmt.query_map(params![node_id, span.since, span.step], row)?;
            return Ok(rows.collect::<Result<_, _>>()?);
        }
        let rolled = rolled(&conn)?.unwrap_or(i64::MIN);
        let mut stmt = conn.prepare_cached(
            "SELECT (MIN(ts)/?3)*?3, SUM(cpu*w)/SUM(w), SUM(mem_used*w)/SUM(w), SUM(disk_used*w)/SUM(w),
                    SUM(net_rx*w)/SUM(w), SUM(net_tx*w)/SUM(w), MAX(rx_max), MAX(tx_max), MAX(cpu_top), SUM(w),
                    SUM(swap_used*w)/SUM(w), CAST(ROUND(SUM(tcp*w)*1.0/SUM(w)) AS INTEGER),
                    CAST(ROUND(SUM(udp*w)*1.0/SUM(w)) AS INTEGER),
                    CAST(ROUND(SUM(procs*w)*1.0/SUM(w)) AS INTEGER)
             FROM (SELECT ts, minutes AS w, cpu, mem_used, disk_used, net_rx, net_tx,
                          net_rx_max AS rx_max, net_tx_max AS tx_max, cpu_max AS cpu_top,
                          swap_used, tcp, udp, procs
                   FROM metric_hour WHERE node_id=?1 AND ts>=?2 AND ts<?4
                   UNION ALL
                   SELECT ts, 1, cpu, mem_used, disk_used, net_rx, net_tx,
                          MAX(net_rx, net_rx_max), MAX(net_tx, net_tx_max), MAX(cpu, cpu_max),
                          swap_used, tcp, udp, procs
                   FROM metric WHERE node_id=?1
                        AND ts>=MAX(?2, ?4, (SELECT MAX(ts) FROM metric WHERE node_id=?1) - ?5))
             GROUP BY ts/?3 ORDER BY ts/?3",
        )?;
        let rows =
            stmt.query_map(params![node_id, span.since, span.step, rolled, DETAIL_DAYS * 86_400], row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---- the hourly tier ----

    /// Folds every hour whose rows are complete into the hourly tier and
    /// returns how many were folded.
    ///
    /// One hour per transaction, so a long catch-up -- the first run after an
    /// upgrade folds every hour still held in minute rows -- lets the agents'
    /// writes through between hours. At 100 nodes and four probes an hour takes
    /// about 15 ms.
    ///
    /// An hour is complete once `now` is `LATE` past its end and a row stamped
    /// after it is stored. The rows bound a clock running fast, as when the hub
    /// starts before NTP corrects an RTC kept in local time: on that clock alone
    /// the watermark would pass hours whose rows had not yet arrived, which then
    /// stay out of the tier. A fleet with nothing reporting folds nothing, and
    /// its last rows wait as minute rows until reports resume.
    ///
    /// Without a watermark it records one at the hour of the oldest minute row,
    /// so that `prune` has a watermark to respect; with no rows there is none
    /// to record, and `prune` keeps every minute row. Hours before `keep_days`
    /// are skipped rather than folded, as `prune` would drop them next.
    pub fn roll_up(&self, now: i64, keep_days: i64) -> Result<usize> {
        let newest = {
            let conn = self.conn();
            if rolled(&conn)?.is_none() {
                if let Some(from) = oldest(&conn, &["metric", "ping_record"])? {
                    conn.execute(
                        "INSERT OR REPLACE INTO setting (key, value) VALUES (?1, ?2)",
                        params![ROLLED, (from.div_euclid(3_600) * 3_600).to_string()],
                    )?;
                }
            }
            newest(&conn, &["metric", "ping_record"])?
        };
        let Some(newest) = newest else { return Ok(0) };
        let floor = (now - keep_days * 86_400).div_euclid(3_600) * 3_600;
        let last = (now - 3_600 - LATE).min(newest - 3_600);
        let mut folded = 0;
        while !halted() && self.fold_next(floor, last)? {
            let_waiters_in();
            folded += 1;
        }
        Ok(folded)
    }

    /// Folds the hour at the watermark, or at `floor` when the watermark is
    /// older, into `metric_hour` and `ping_hour` and moves the watermark past
    /// it, in one transaction: a failure leaves the hour to be folded again
    /// rather than half folded. `INSERT OR REPLACE` makes a second fold of the
    /// same hour a rewrite. False, folding nothing, once the hour is past `last`
    /// or when there is no watermark.
    ///
    /// The watermark is read here rather than carried between hours: a restore
    /// replaces it along with the rows it describes, and a stale one would skip
    /// the restored hours.
    ///
    /// By node, as the keys begin with it; `ts` alone would scan each table.
    /// The probe results are held one node's hour at a time, and only for
    /// probes that still exist: `ping_hour` refers to `ping_task`, and one row
    /// left behind by a deleted probe would otherwise fail the hour on every
    /// pass, keeping its minute rows from ever being pruned.
    ///
    /// The byte columns truncate their means, a loss under one byte; the counts
    /// round theirs, as truncating would drop a UDP socket held for half the
    /// hour.
    fn fold_next(&self, floor: i64, last: i64) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let Some(hour) = rolled(&tx)?.map(|h| h.max(floor)).filter(|&h| h <= last) else {
            return Ok(false);
        };
        let mut wrote = tx
            .prepare_cached(
                "INSERT OR REPLACE INTO metric_hour
               (node_id, ts, minutes, cpu, cpu_max, mem_used, swap_used, disk_used, net_rx, net_tx,
                net_rx_max, net_tx_max, tcp, udp, procs)
             SELECT node_id, ?1, COUNT(*), AVG(cpu), MAX(MAX(cpu, cpu_max)), CAST(AVG(mem_used) AS INTEGER),
                    CAST(AVG(swap_used) AS INTEGER), CAST(AVG(disk_used) AS INTEGER),
                    CAST(AVG(net_rx) AS INTEGER), CAST(AVG(net_tx) AS INTEGER),
                    MAX(MAX(net_rx, net_rx_max)), MAX(MAX(net_tx, net_tx_max)),
                    CAST(ROUND(AVG(tcp)) AS INTEGER), CAST(ROUND(AVG(udp)) AS INTEGER),
                    CAST(ROUND(AVG(procs)) AS INTEGER)
             FROM metric WHERE node_id IN (SELECT id FROM node) AND ts>=?1 AND ts<?1+3600
             GROUP BY node_id",
            )?
            .execute([hour])?;
        let nodes: Vec<i64> = tx
            .prepare_cached("SELECT id FROM node")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for node in nodes {
            let mut probes: std::collections::BTreeMap<i64, Tally> = Default::default();
            let mut read = tx.prepare_cached(
                "SELECT task_id, latency FROM ping_record
                 WHERE node_id=?1 AND ts>=?2 AND ts<?2+3600 AND task_id IN (SELECT id FROM ping_task)",
            )?;
            let mut rows = read.query(params![node, hour])?;
            while let Some(r) = rows.next()? {
                probes.entry(r.get(0)?).or_default().add(Sample::result(r.get(1)?));
            }
            let mut write = tx.prepare_cached(
                "INSERT OR REPLACE INTO ping_hour (node_id, task_id, ts, answered, lost, latency, lo, hi)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (task, mut t) in probes {
                let median = t.median();
                wrote +=
                    write.execute(params![node, task, hour, t.answered(), t.lost, median, t.lo, t.hi])?;
            }
        }
        // An empty hour moves the watermark to the next hour holding a row, so a
        // fleet silent for months, or a hub stopped as long, resumes in one
        // step rather than a transaction per hour it missed.
        let next = if wrote == 0 {
            edge(&tx, &["metric", "ping_record"], false, hour + 3_600)?
                .map_or(hour + 3_600, |ts| (ts.div_euclid(3_600) * 3_600).max(hour + 3_600))
        } else {
            hour + 3_600
        };
        tx.execute(
            "INSERT OR REPLACE INTO setting (key, value) VALUES (?1, ?2)",
            params![ROLLED, next.to_string()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Drops history beyond the retention window: minute rows past
    /// `DETAIL_DAYS`, or the window itself when shorter, and hourly rows past
    /// `keep_days`. Traffic totals live in their own table precisely so history
    /// can be pruned freely.
    ///
    /// A minute row outlives its window until its hour is folded, so a rollup
    /// that has fallen behind costs disk rather than history.
    ///
    /// Per node, as the keys begin with `node_id`: `ts < ?` alone scans the whole
    /// table, 25 s at 90 days of 100 nodes against 86 ms by seek. The node table
    /// lists every node with rows: `metric` and the hourly tables cascade from
    /// it, `delete_node` clears `ping_record`, and `insert_pings` writes only for
    /// probes assigned to an existing node.
    ///
    /// Minute rows are deleted at most one node's day per statement, with the
    /// lock the agents write through released in between. An hourly pass
    /// deletes an hour and is one statement per table; the first pass after an
    /// upgrade deletes everything past the week, which in one statement would
    /// hold the lock for 37.8 s at 90 days of 100 nodes, and a node at a time
    /// 0.9 s each.
    ///
    /// Hourly rows are deleted a node at a time, one statement per table:
    /// lowering the window from a year to a month deletes 8,040 and 32,160 rows
    /// of a node with four probes, 24 ms each. A day per statement would spend
    /// 0.96 s per node on the lookups and pauses in between, 4.8 minutes at 300
    /// nodes ahead of the `VACUUM` that usually follows.
    ///
    /// The watermark is read with each statement: a restore can replace it,
    /// and the minute rows it guards, between two of them.
    pub fn prune(&self, keep_days: i64) -> Result<usize> {
        let now = Utc::now().timestamp();
        let nodes: Vec<i64> = self
            .conn()
            .prepare_cached("SELECT id FROM node")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let minutes = now - keep_days.min(DETAIL_DAYS) * 86_400;
        let hours = now - keep_days * 86_400;
        let mut pruned = 0;
        for id in nodes {
            for (table, cutoff, guarded) in [
                ("metric", minutes, true),
                ("ping_record", minutes, true),
                ("metric_hour", hours, false),
                ("ping_hour", hours, false),
            ] {
                loop {
                    if halted() {
                        return Ok(pruned);
                    }
                    let conn = self.conn();
                    let before =
                        if guarded { cutoff.min(rolled(&conn)?.unwrap_or(i64::MIN)) } else { cutoff };
                    let first: Option<i64> = conn
                        .prepare_cached(&format!("SELECT MIN(ts) FROM {table} WHERE node_id=?1"))?
                        .query_row([id], |r| r.get(0))?;
                    let Some(first) = first.filter(|&ts| ts < before) else { break };
                    pruned += conn
                        .prepare_cached(&format!("DELETE FROM {table} WHERE node_id=?1 AND ts<?2"))?
                        .execute(params![id, if guarded { before.min(first + 86_400) } else { before }])?;
                    drop(conn);
                    let_waiters_in();
                }
            }
        }
        Ok(pruned)
    }

    // ---- ping ----

    pub fn ping_tasks(&self) -> Result<Vec<PingTask>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT id, name, target, interval, auto_join FROM ping_task ORDER BY sort, id")?;
        let tasks: Vec<PingTask> = stmt
            .query_map([], |r| {
                Ok(PingTask {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    target: r.get(2)?,
                    interval: r.get(3)?,
                    nodes: Vec::new(),
                    auto_join: r.get(4)?,
                    base: None,
                })
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        let mut stmt = conn.prepare("SELECT node_id FROM ping_node WHERE task_id=?1")?;
        tasks
            .into_iter()
            .map(|mut t| {
                t.nodes = stmt.query_map([t.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
                Ok(t)
            })
            .collect()
    }

    /// The maximum number of probes one node may be assigned.
    ///
    /// The agent enforces the same limit: `MAX_PING_TASKS` in that repository
    /// caps the list it will run, since a compromised or buggy hub could
    /// otherwise ask a node for hundreds of outbound connects per second. That
    /// cap is a defence and remains, but on its own it truncates silently,
    /// leaving one line in the node's journal while the hub continues pushing
    /// probes that never run and drawing charts that stay empty.
    ///
    /// The hub knows the total, so the hub issues the refusal. The two must stay
    /// in step; the agent's copy is the backstop rather than the message.
    pub const MAX_PROBES_PER_NODE: i64 = 64;

    /// The shortest probe interval in seconds. The agent clamps to the same
    /// floor, so together with [`Self::MAX_PROBES_PER_NODE`] it bounds how many
    /// results an honest node can send.
    pub const MIN_PROBE_INTERVAL: i64 = 5;

    /// A ticked node deleted before the save reached the hub. The panel's list
    /// drops it within one push, so saving again succeeds.
    const DELETED_TICKED: &str = "勾选的节点里有已被删除的，等列表刷新后再保存";

    /// Replaces the assignments wholesale, or with `base` applies only what
    /// changed from it. Either way in one transaction: failing between the
    /// deletes and the inserts would unassign nodes from a probe the panel still
    /// lists them under.
    pub fn save_ping_task(&self, t: &PingTask) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let id = if t.id > 0 {
            let updated = tx.execute(
                "UPDATE ping_task SET name=?2, target=?3, interval=?4, auto_join=?5 WHERE id=?1",
                params![t.id, t.name, t.target, t.interval, t.auto_join],
            )?;
            // Deleted from another session. Without this the first assignment
            // would fail on the task's foreign key and be reported against a
            // node, or, with none, the save would report success.
            if updated == 0 {
                refuse!("监控不存在，可能已被删除");
            }
            t.id
        } else {
            // At the end.
            let id = next_id(&tx, "ping_task")?;
            tx.execute(
                "INSERT INTO ping_task (id, name, target, interval, auto_join, sort)
                 VALUES (?5,?1,?2,?3,?4,(SELECT COALESCE(MAX(sort),-1)+1 FROM ping_task))",
                params![t.name, t.target, t.interval, t.auto_join, id],
            )?;
            id
        };
        let added: Vec<i64> = match &t.base {
            Some(base) if t.id > 0 => {
                for node in base.iter().filter(|n| !t.nodes.contains(n)) {
                    tx.execute("DELETE FROM ping_node WHERE task_id=?1 AND node_id=?2", params![id, node])?;
                }
                t.nodes.iter().filter(|n| !base.contains(n)).copied().collect()
            }
            _ => {
                tx.execute("DELETE FROM ping_node WHERE task_id=?1", [id])?;
                t.nodes.clone()
            }
        };
        for node in &added {
            // OR IGNORE covers a node that joined while the editor was open and
            // was then ticked. It does not cover the foreign key, which remains
            // the check, turned from SQLite's "FOREIGN KEY constraint failed"
            // into something the panel can show. Not by id, which the panel never
            // shows, nor by name, which went with the row; the panel drops a
            // deleted node from what it sends once its list catches up.
            tx.execute(
                "INSERT OR IGNORE INTO ping_node (task_id, node_id) VALUES (?1,?2)",
                params![id, node],
            )
            .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::ConstraintViolation) => {
                    anyhow::Error::from(e).context(crate::Shown(Self::DELETED_TICKED.to_owned()))
                }
                _ => e.into(),
            })?;
        }
        Self::refuse_crowded(&tx, None)?;
        // The next node created receives every auto-joining probe at once.
        let joining: i64 =
            tx.query_row("SELECT COUNT(*) FROM ping_task WHERE auto_join", [], |r| r.get(0))?;
        if joining > Self::MAX_PROBES_PER_NODE {
            refuse!("新节点会自动加入 {joining} 个探测任务，agent 最多只跑 {} 个", Self::MAX_PROBES_PER_NODE);
        }
        tx.commit()?;
        Ok(id)
    }

    /// Refuses a write that leaves some node over [`Self::MAX_PROBES_PER_NODE`],
    /// or `node` alone when the write touched only that node's rows: another
    /// node already over the limit is not this edit's to fix.
    ///
    /// Queried from the table after the rows are in rather than counted from the
    /// request: an update changes the caller's own assignments, so arithmetic on
    /// the way in would have to subtract them again. Run inside the write's
    /// transaction, so refusing rolls it back. By name: the panel identifies
    /// nodes by name and never shows an id.
    fn refuse_crowded(tx: &rusqlite::Transaction, node: Option<i64>) -> Result<()> {
        let crowded: Option<String> = tx
            .query_row(
                "SELECT n.name FROM ping_node p JOIN node n ON n.id = p.node_id
                 WHERE ?2 IS NULL OR p.node_id = ?2
                 GROUP BY p.node_id HAVING COUNT(*) > ?1 LIMIT 1",
                params![Self::MAX_PROBES_PER_NODE, node],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(node) = crowded {
            refuse!(
                "节点「{node}」会被分配超过 {} 个探测任务，agent 最多只跑这么多，多出来的会被静默丢掉",
                Self::MAX_PROBES_PER_NODE
            );
        }
        Ok(())
    }

    /// One node's probes, edited from the node's side: `save_ping_task` with
    /// the roles swapped. Only the change from `base` is applied, as there, so a
    /// probe assigned to this node elsewhere while the editor was open keeps the
    /// assignment. `false` when the node does not exist.
    pub fn set_node_ping_tasks(&self, node: i64, tasks: &[i64], base: &[i64]) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if tx.query_row("SELECT 1 FROM node WHERE id=?1", [node], |_| Ok(())).optional()?.is_none() {
            return Ok(false);
        }
        for task in base.iter().filter(|t| !tasks.contains(t)) {
            tx.execute("DELETE FROM ping_node WHERE task_id=?1 AND node_id=?2", params![task, node])?;
        }
        for task in tasks.iter().filter(|t| !base.contains(t)) {
            // The node was checked above, so a key failing here is the probe.
            tx.execute(
                "INSERT OR IGNORE INTO ping_node (task_id, node_id) VALUES (?1,?2)",
                params![task, node],
            )
            .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::ConstraintViolation) => {
                    anyhow::Error::from(e).context(crate::Shown("有监控已被删除，刷新后重试".into()))
                }
                _ => e.into(),
            })?;
        }
        Self::refuse_crowded(&tx, Some(node))?;
        tx.commit()?;
        Ok(true)
    }

    /// Deletes a probe and the results filed under it.
    ///
    /// `ping_record` carries no foreign key, so it is cleared explicitly, as in
    /// `delete_node`; `ping_hour` cascades.
    ///
    /// Each delete is a scan -- the keys begin at `node_id` -- bounded by the
    /// week of minute rows and the hourly tier, for an action taken manually a
    /// few times a year.
    pub fn delete_ping_task(&self, id: i64) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM ping_record WHERE task_id = ?1", [id])?;
        conn.execute("DELETE FROM ping_task WHERE id=?1", [id])?;
        Ok(())
    }

    /// The task list pushed to one agent.
    ///
    /// Ordered, because the agent keeps the first [`Self::MAX_PROBES_PER_NODE`]
    /// as its backstop against a hub requesting hundreds. Unordered, a list at
    /// that boundary could yield a different subset on each push, restarting half
    /// the timers each time; `refuse_crowded` prevents reaching that boundary,
    /// and this makes the backstop deterministic should a database arrive there
    /// by another route.
    ///
    /// By id rather than the panel's `sort`, so reordering in the panel changes
    /// nothing an agent holds and needs no push.
    pub fn ping_tasks_for(&self, node_id: i64) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT t.id, t.target, t.interval FROM ping_task t
             JOIN ping_node n ON n.task_id = t.id WHERE n.node_id = ?1 ORDER BY t.id",
        )?;
        let rows = stmt.query_map([node_id], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?, "target": r.get::<_, String>(1)?,
                "interval": r.get::<_, i64>(2)?
            }))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Probe names keyed by id, for labelling one node's latency chart. Names
    /// only: targets and node assignments remain behind `Admin`.
    ///
    /// Restricted to the probes assigned to that node, the only ones its chart
    /// has samples to label. A probe name is operator-supplied text that
    /// routinely carries a hostname or a customer, and the rest of the table
    /// belongs to nodes this caller may not be able to see.
    pub fn ping_task_names(&self, node_id: i64) -> Result<serde_json::Value> {
        let conn = self.reader();
        let mut stmt = conn.prepare(
            "SELECT id, name FROM ping_task WHERE id IN (SELECT task_id FROM ping_node WHERE node_id=?1)",
        )?;
        let rows = stmt.query_map([node_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut names = serde_json::Map::new();
        for row in rows {
            let (id, name) = row?;
            names.insert(id.to_string(), serde_json::json!(name));
        }
        Ok(serde_json::Value::Object(names))
    }

    /// Files a node's probe results as `(task_id, ts, latency)`, each only under a
    /// probe this node is assigned. A result for anything else is dropped rather
    /// than treated as an error, since the agent can do nothing useful with the
    /// distinction.
    ///
    /// One transaction for the batch: the session gathers a minute of results and
    /// files them together, since each commit writes at least one page.
    ///
    /// The assignment is tested inside the statement because that is the only
    /// place it is atomic with the write: `ping_record` carries no foreign key,
    /// being WITHOUT ROWID and keyed for the chart query. Two cases arrive
    /// without an assignment. A result already in flight when the panel deleted
    /// its probe, which would otherwise land after `delete_ping_task` swept the
    /// history and stay behind under an id no probe holds.
    /// And a node token in the wrong hands: `task_id` is chosen by the reporter,
    /// so without the test the rows it could create would be unbounded.
    ///
    /// The chart's `task_id IN (assignments)` filter hides both afterwards, but
    /// does not prevent the write or its storage.
    pub fn insert_pings(&self, node_id: i64, results: &[(i64, i64, i64)]) -> Result<()> {
        let conn = self.batched()?;
        let mut insert = conn.prepare_cached(
            "INSERT OR REPLACE INTO ping_record (node_id, task_id, ts, latency)
             SELECT ?1, ?2, ?3, ?4
             WHERE EXISTS (SELECT 1 FROM ping_node WHERE task_id = ?2 AND node_id = ?1)",
        )?;
        for (task_id, ts, latency) in results {
            insert.execute(params![node_id, task_id, ts, latency])?;
        }
        Ok(())
    }

    /// Probe results for one node, one sample per probe per `step` seconds: the
    /// bucket's median round trip, its range, and the proportion lost.
    ///
    /// These stamps fall wherever the probe finished rather than on a minute, so
    /// the thinning buckets them instead of matching a multiple, as in `metrics`
    /// above. This is the larger half of that response, since a probe reports far
    /// more often than once a minute.
    ///
    /// [`PING_ROWS`] returns rows in time order, so a bucket is complete the
    /// moment the next opens and only one is held at a time -- at most the probes
    /// assigned to the node times the results one bucket spans.
    ///
    /// Returns the buckets and, alongside them, the proportion of the whole
    /// window each probe lost. The latter cannot be recovered from the former:
    /// [`close_bucket`] divides within each bucket and keeps only the quotient,
    /// so averaging those percentages would weight a bucket holding one sample
    /// equally with one holding twelve. The buckets are necessarily unequal --
    /// the window's first and last are partial by construction, and a probe that
    /// starts, stops, loses its node or skips a round produces more. The
    /// denominators are available only here, in the pass that already reads every
    /// row. Probes that lost nothing are omitted, as `loss` is per bucket.
    ///
    /// An hourly window reads [`PING_HOURS`] up to the watermark and
    /// [`PING_ROWS`] after it. Each hourly row enters the fold as its hour's
    /// answers and losses, so the loss figures and the range stay exact and the
    /// median is weighted as [`Tally::median`] describes. The minute rows are
    /// bounded as in [`Db::metrics`].
    pub fn ping_records(
        &self,
        node_id: i64,
        span: Span,
    ) -> Result<(Vec<serde_json::Value>, serde_json::Value)> {
        let mut reader = self.reader();
        // One snapshot for every statement below, as in `metrics`.
        let conn = reader.transaction()?;
        let step = span.step;
        let mut out = Vec::new();
        // Per probe in the bucket being filled.
        let mut open: Vec<(i64, Tally)> = Vec::new();
        // Per probe across the whole window: how many were lost, out of how many.
        // Folded in the same pass rather than queried from SQLite a second time,
        // for the same reason the bucket fold itself is in Rust.
        let mut totals: HashMap<i64, (i64, i64)> = HashMap::new();
        let mut bucket = 0;
        let mut feed = |b: i64, task: i64, sample: Sample| {
            if b != bucket {
                close_bucket(&mut out, &mut open, bucket * step);
                bucket = b;
            }
            let seen = totals.entry(task).or_insert((0, 0));
            seen.0 += sample.lost;
            seen.1 += sample.answered + sample.lost;
            match open.iter_mut().find(|(id, _)| *id == task) {
                Some((_, tally)) => tally.add(sample),
                None => {
                    let mut tally = Tally::default();
                    tally.add(sample);
                    open.push((task, tally));
                }
            }
        };
        // The folded hours first, then the minute rows after them: both come off
        // their keys in time order, and a bucket spanning the watermark takes
        // rows from each.
        let mut minutes_from = span.since;
        if span.hourly {
            let rolled = rolled(&conn)?.unwrap_or(i64::MIN);
            let newest: Option<i64> = conn
                .prepare_cached("SELECT MAX(ts) FROM ping_record WHERE node_id=?1")?
                .query_row([node_id], |r| r.get(0))?;
            minutes_from = minutes_from.max(rolled).max(newest.unwrap_or(0) - DETAIL_DAYS * 86_400);
            let mut stmt = conn.prepare_cached(PING_HOURS)?;
            let mut rows = stmt.query(params![node_id, span.since, step, rolled])?;
            while let Some(r) = rows.next()? {
                let sample = Sample {
                    answered: r.get(2)?,
                    lost: r.get(3)?,
                    median: r.get(4)?,
                    lo: r.get(5)?,
                    hi: r.get(6)?,
                };
                feed(r.get(0)?, r.get(1)?, sample);
            }
        }
        let mut stmt = conn.prepare_cached(PING_ROWS)?;
        let mut rows = stmt.query(params![node_id, minutes_from, step])?;
        while let Some(r) = rows.next()? {
            feed(r.get(0)?, r.get(1)?, Sample::result(r.get(2)?));
        }
        close_bucket(&mut out, &mut open, bucket * step);
        // Probe by probe in the panel's order, each probe's rows still in time
        // order. Themes take their series, colours and legend from the order in
        // which probes first appear; bucket by bucket, that would be whichever
        // probe happened to answer inside the window's partial first bucket.
        let rank: HashMap<i64, usize> = conn
            .prepare_cached("SELECT id FROM ping_task ORDER BY sort, id")?
            .query_map([], |r| r.get(0))?
            .enumerate()
            .map(|(i, id)| id.map(|id| (id, i)))
            .collect::<Result<_, _>>()?;
        // Sorted after releasing the reader, which the next chart request waits
        // on. A probe missing from the rank, which the assignment filter in
        // `PING_ROWS` rules out today, goes last rather than taking the first
        // colour.
        drop(rows);
        drop(stmt);
        drop(conn);
        drop(reader);
        out.sort_by_cached_key(|row| {
            row["task_id"].as_i64().and_then(|id| rank.get(&id).copied()).unwrap_or(usize::MAX)
        });
        // Unrounded: the caller decides how to render it, and rounding here would
        // turn 0.14% into the 0% that denotes no loss at all.
        let loss: serde_json::Map<String, serde_json::Value> = totals
            .into_iter()
            .filter(|(_, (lost, _))| *lost > 0)
            .map(|(task, (lost, samples))| {
                (task.to_string(), serde_json::json!(100.0 * lost as f64 / samples as f64))
            })
            .collect();
        Ok((out, serde_json::Value::Object(loss)))
    }

    // ---- the database file itself ----

    /// The file this connection is open on, empty for `:memory:`.
    pub fn file(&self) -> String {
        main_file(&self.conn())
    }

    /// The retention window used by both `prune` and the data page. Stored as
    /// text by the settings form, so a missing or unparsable value falls back to
    /// the default rather than erroring.
    pub fn retention_days(&self) -> i64 {
        self.get("retention_days")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(DEFAULT_RETENTION_DAYS)
            .clamp(1, MAX_RETENTION_DAYS)
    }

    /// What the panel's data page reads: how much space the file occupies, how
    /// much of that is free pages awaiting a `VACUUM`, and how far back the
    /// history actually reaches.
    ///
    /// `oldest` against `retention` is the one pair here that can indicate a
    /// fault: history older than the window means `prune` has not been running.
    pub fn stats(&self) -> Result<serde_json::Value> {
        // Before acquiring the connection, which for `:memory:` is the writer
        // that `retention_days` acquires as well.
        let retention = self.retention_days();
        // A read-only connection of its own: the counts scan every row of both
        // tiers of history, which on a cold cache means reading most of the
        // file -- 13 s for 52 MB at 4 MB/s. Through the writer, agent reports
        // would wait out that read; through the charts' reader, so would the
        // public page's history charts.
        let (own, writer);
        let conn: &Connection = if self.reader.is_some() {
            own = read_only(&self.file())?;
            &own
        } else {
            writer = self.conn();
            &writer
        };
        let file = main_file(conn);
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let free_pages: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        // Across both tiers: history begins at whichever row is earliest, and
        // a minute row can predate the hourly tier while a rollup catches up.
        let oldest = oldest(conn, &["metric_hour", "ping_hour", "metric", "ping_record"])?;
        let mut rows = serde_json::Map::new();
        for table in TABLES {
            let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
            rows.insert(table.to_owned(), serde_json::json!(n));
        }
        Ok(serde_json::json!({
            "path": file,
            "size": bytes_of(&file),
            "wal": bytes_of(&format!("{file}-wal")),
            "free": free_pages * page_size,
            "oldest": oldest,
            // What the panel shows, counted on the hub's clock: from the browser's,
            // a clock eight hours off would shift the span by up to a day.
            "oldest_ago": oldest.map(|t| (Utc::now().timestamp() - t).max(0)),
            "retention": retention,
            "rows": rows,
        }))
    }

    /// Writes a consistent copy of the live database to `dest`, which must not
    /// already exist.
    ///
    /// `VACUUM INTO` is SQLite's own mechanism for this: one statement, a single
    /// read transaction, and a compacted copy with free pages already dropped. It
    /// reads the whole file, so the caller runs it off the runtime -- every other
    /// statement here is sub-millisecond, this one is not.
    pub fn backup_into(&self, dest: &str) -> Result<()> {
        // The copy is the credential store in one portable file: node tokens in
        // the clear, the GitHub secret, the password hash. SQLite would create
        // it under the umask, world-readable at the usual 022 for as long as the
        // copy takes; it writes into an empty file that already exists instead.
        let mut empty = std::fs::OpenOptions::new();
        empty.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut empty, 0o600);
        empty.open(dest)?;
        // A connection of its own. `VACUUM INTO` only reads, and WAL allows it to
        // read a consistent snapshot while the agents continue writing through
        // the first -- exporting is the one heavy operation here that need not
        // block them. Not the charts' reader, which it would hold throughout.
        read_only(&self.file())?.execute("VACUUM INTO ?1", [dest])?;
        Ok(())
    }

    /// Rebuilds the file, reclaiming the pages deleted history left behind.
    /// Returns the bytes recovered.
    ///
    /// SQLite's constraints on `VACUUM`, and why they hold here: it cannot run
    /// inside a transaction or with a live statement on the connection (there is
    /// one connection, and this call owns it); it requires free disk of about
    /// twice the compacted database -- the temporary copy, then the same pages
    /// again in the WAL -- and a failure rolls back leaving the original
    /// untouched; and it can renumber rowids, which nothing here keys on, since
    /// `metric` and `ping_record` are WITHOUT ROWID and every other table
    /// declares its own primary key.
    ///
    /// In WAL mode the rewrite lands in the WAL first, so without the checkpoint
    /// the file on disk grows rather than shrinking.
    pub fn vacuum(&self) -> Result<i64> {
        let conn = self.conn();
        let file = main_file(&conn);
        let before = on_disk(&file);
        conn.execute_batch("VACUUM")?;
        // Best effort: the space is already reclaimed within the database, and a
        // checkpoint that cannot run now does not constitute a failed vacuum.
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok((before - on_disk(&file)).max(0))
    }

    /// What a file must satisfy before a single page of it is copied over the
    /// live database. Restore is the one operation here that destroys data, and
    /// the file behind it originates from a disk this hub knows nothing about.
    ///
    /// **Writes to `src`.** The migrations an older backup requires run here, on
    /// the upload, rather than after copying: everything that can fail does so
    /// while the live database is still untouched. The caller owns that file and
    /// deletes it in either case.
    pub fn check_backup(&self, src: &str) -> Result<()> {
        const NOT_A_BACKUP: &str = "这不是 hub 导出的备份文件";
        // Read-write rather than read-only: a plain copy of a running hub's
        // database is in WAL mode, and SQLite cannot open such a file read-only
        // without its -shm companion.
        let candidate = Connection::open(src)?;
        let health: String = candidate
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .context(crate::Shown(NOT_A_BACKUP.into()))?;
        if health != "ok" {
            info!("uploaded backup fails integrity_check: {health}");
            refuse!("备份文件已损坏，数据库完整性检查没有通过");
        }
        // Pages are copied verbatim, so whatever schema the file carries becomes
        // the schema this hub runs its statements against. A view or trigger
        // where a table belongs would route every subsequent write through
        // externally supplied code.
        let plotted: i64 = candidate.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('view', 'trigger')",
            [],
            |r| r.get(0),
        )?;
        if plotted > 0 {
            refuse!("文件里有视图或触发器，不是 hub 导出的备份");
        }
        // The hourly tables are created by the migration below; their columns are
        // compared with the rest once it has run.
        for table in TABLES.iter().filter(|t| !HOURLY_TABLES.contains(t)) {
            let found: i64 = candidate.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            )?;
            if found == 0 {
                refuse!("{NOT_A_BACKUP}：缺少 {table} 表");
            }
        }
        let version: i64 = candidate.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            refuse!("备份来自更新版本的 hub（数据库版本 {version}，这台只认到 {SCHEMA_VERSION}），先升级 hub 再恢复");
        }
        // The online backup API refuses a page size change while the destination
        // is in WAL mode; an explicit message is clearer than SQLITE_READONLY.
        let theirs: i64 = candidate.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let ours: i64 = self.conn().query_row("PRAGMA page_size", [], |r| r.get(0))?;
        if theirs != ours {
            refuse!("备份的页大小是 {theirs} 字节，这台 hub 是 {ours} 字节，无法恢复");
        }
        // Brought up to this build's schema here, on the upload. Run after the
        // copy instead, a failed migration would leave the hub on a database it
        // could not use while reporting a failure to the panel -- the one
        // arrangement in which the restore has failed and the original data is
        // also gone.
        migrate(&candidate, version)?;
        // The migration lands in a -wal beside a backup taken from a running hub.
        // Checkpointed here so the copy below reads a single file.
        let _ = candidate.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));

        // Table names are not a schema. Pages are copied verbatim, so the columns
        // the file carries become the ones this hub's statements run against, and
        // eight correctly named tables holding the wrong columns pass every gate
        // above while leaving the database unusable.
        //
        // Compared against a database this build creates for itself, so there is
        // no second column list to keep in step with `SCHEMA`. Names are compared
        // as sets rather than as stored DDL: a migrated old backup reaches the
        // same columns through `ALTER TABLE`, whose text never matches a fresh
        // `CREATE TABLE`. Extra columns are ignored.
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(SCHEMA)?;
        migrate(&reference, SCHEMA_VERSION)?;
        for table in TABLES {
            let want = columns_of(&reference, table)?;
            let got = columns_of(&candidate, table)?;
            let mut missing: Vec<&str> = want.difference(&got).map(String::as_str).collect();
            if !missing.is_empty() {
                missing.sort_unstable();
                refuse!("{NOT_A_BACKUP}：{table} 表缺少字段 {}", missing.join("、"));
            }
        }
        Ok(())
    }

    /// Copies a checked backup over the live database page by page through
    /// SQLite's online backup API: the destination retains its file, permissions
    /// and journal mode, and a partial failure rolls back rather than leaving
    /// half a database behind.
    ///
    /// Call [`Db::check_backup`] first, as it is what brings `src` to this
    /// build's schema; the copy is then the last step that can fail. Like the
    /// other two, this reads and writes the whole file and belongs off the
    /// runtime.
    ///
    /// The live file's id high marks outlast the copy: an id issued after the
    /// backup was taken may still key the hub's memory -- the offline sweep, the
    /// country lookup -- and an older mark would issue it again.
    pub fn restore_from(&self, src: &str) -> Result<()> {
        let mut conn = self.conn();
        let live = ID_TABLES.map(|table| issued(&conn, table));
        conn.restore(rusqlite::MAIN_DB, src, None::<fn(rusqlite::backup::Progress)>)?;
        for (table, live) in ID_TABLES.into_iter().zip(live) {
            let kept = live.and_then(|live| {
                let id = issued(&conn, table)?.max(live);
                put_setting(&conn, &format!("{table}_id_issued"), &id.to_string())
            });
            if let Err(e) = kept {
                warn!("keeping the {table} id high mark across the restore failed: {e:#}");
            }
        }
        Ok(())
    }

    // ---- sessions ----

    pub fn create_session(&self, token_hash: &str, expires_at: i64) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO session (token_hash, expires_at) VALUES (?1, ?2)",
            params![token_hash, expires_at],
        )?;
        Ok(())
    }

    pub fn session_valid(&self, token_hash: &str) -> bool {
        self.conn()
            .query_row(
                "SELECT 1 FROM session WHERE token_hash=?1 AND expires_at > ?2",
                params![token_hash, Utc::now().timestamp()],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Live sessions, newest first. Expired rows are filtered here rather than
    /// left to `expire_sessions`, which sweeps only once an hour.
    pub fn sessions(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT token_hash, expires_at FROM session WHERE expires_at > ?1 ORDER BY expires_at DESC",
        )?;
        let rows = stmt
            .query_map([Utc::now().timestamp()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn drop_session(&self, token_hash: &str) -> Result<()> {
        self.conn().execute("DELETE FROM session WHERE token_hash=?1", [token_hash])?;
        Ok(())
    }

    /// Replaces the admin password hash and signs every session out, both or
    /// neither: a reset that stored the hash and then failed would report failure
    /// while the old password no longer works.
    pub fn replace_password(&self, hash: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO setting (key, value) VALUES ('admin_password_hash', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [hash],
        )?;
        tx.execute("DELETE FROM session", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Invalidates every login. Used after a restore, which would otherwise
    /// revive every session the backup holds.
    pub fn drop_all_sessions(&self) -> Result<()> {
        self.conn().execute("DELETE FROM session", [])?;
        Ok(())
    }

    pub fn expire_sessions(&self) -> Result<()> {
        self.conn().execute("DELETE FROM session WHERE expires_at <= ?1", [Utc::now().timestamp()])?;
        Ok(())
    }
}

/// Turns one finished bucket into a row per probe, stamped with the bucket's
/// start so every series lands on the same grid.
///
/// Median rather than mean: one SYN retransmit is tens of milliseconds and would
/// drag a mean, and it is the reading that is wrong rather than the link.
///
/// `latency` is null when an entire bucket timed out. `loss` is the percentage
/// that did, included only when non-zero -- a healthy day is 2,880 rows, and
/// `"loss":0` on each would add 29 kB of nothing. Rounded up, so that the absence
/// of a `loss` key means no timeouts occurred: truncating would report a bucket
/// that lost 1 of 180 as clean.
fn close_bucket(out: &mut Vec<serde_json::Value>, open: &mut Vec<(i64, Tally)>, ts: i64) {
    for (task, mut tally) in open.drain(..) {
        let answered = tally.answered();
        let mut row = serde_json::json!({"task_id": task, "ts": ts, "latency": tally.median()});
        // Only when the bucket actually varied. At the hour and six-hour windows a
        // bucket holds one sample, and a band would be a zero-height ribbon under
        // every line.
        if let (Some(lo), Some(hi)) = (tally.lo, tally.hi) {
            if hi > lo {
                row["band"] = serde_json::json!([lo, hi]);
            }
        }
        if tally.lost > 0 {
            let total = answered + tally.lost;
            row["loss"] = ((100 * tally.lost + total - 1) / total).into();
        }
        out.push(row);
    }
}

/// The id for a new row of `table`: one past every id it has issued, deleted
/// rows included. SQLite's default reissues the highest id once its row is
/// deleted, and state the hub keeps by id -- the offline sweep's absence and
/// return times, an editor opened before the delete -- would pass to the new
/// row. The high mark lives in `setting`, so a backup carries it; without one,
/// as after an upgrade, the table's own highest id stands in.
fn next_id(tx: &rusqlite::Transaction<'_>, table: &str) -> Result<i64> {
    let id = issued(tx, table)? + 1;
    put_setting(tx, &format!("{table}_id_issued"), &id.to_string())?;
    Ok(id)
}

/// The highest id `table` has issued, by its high mark or its rows.
fn issued(conn: &Connection, table: &str) -> Result<i64> {
    Ok(conn.query_row(
        &format!(
            "SELECT MAX(COALESCE((SELECT CAST(value AS INTEGER) FROM setting WHERE key = ?1), 0),
                        COALESCE((SELECT MAX(id) FROM {table}), 0))"
        ),
        [format!("{table}_id_issued")],
        |r| r.get(0),
    )?)
}

/// The tables whose ids [`next_id`] issues.
pub(crate) const ID_TABLES: [&str; 2] = ["node", "ping_task"];

fn setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn.query_row("SELECT value FROM setting WHERE key = ?1", [key], |r| r.get(0)).optional()?)
}

fn put_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO setting (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// The columns [`row_to_node`] reads, in the order it reads them. Selected by
/// name and read by position: a lookup by name compares against every column of
/// the row in turn, case-insensitively, which measured 42,000 instructions per
/// node row and 6% of all the hub executed with 30 nodes reporting each second.
/// Every read of the node list -- the public page, the live push, each sweep --
/// maps all rows.
const NODE_COLUMNS: &str = "id, name, public, sort, price, currency, billing_cycle, expires_at, remark, \
     public_remark, traffic_limit, traffic_base, traffic_mode, traffic_reset_day, traffic_reset_time, billing_timezone, hostname, report_domain, domain_public, report_interval, os, kernel, arch, virt, cpu_name, \
     cpu_cores, mem_total, swap_total, disk_total, agent_version, ip, ip_other, ipv4, ipv6, country, country_pin, \
     group_name, ipv4_pin, ipv6_pin, last_seen, notify, down_since, token";

fn row_to_node(r: &rusqlite::Row<'_>) -> Node {
    // A struct expression evaluates its fields in the order written, which is
    // the order of NODE_COLUMNS.
    let next = std::cell::Cell::new(0);
    let col = || next.replace(next.get() + 1);
    let s = || r.get::<_, String>(col()).unwrap_or_default();
    let n = || r.get::<_, i64>(col()).unwrap_or(0);
    let node = Node {
        id: n(),
        name: s(),
        public: r.get::<_, bool>(col()).unwrap_or(true),
        sort: n(),
        price: r.get::<_, f64>(col()).unwrap_or(0.0),
        currency: s(),
        billing_cycle: s(),
        expires_at: r.get::<_, Option<String>>(col()).unwrap_or(None),
        remark: s(),
        public_remark: s(),
        traffic_limit: n(),
        // 1024 for anything but 1000, so no stored value divides by another.
        traffic_base: if n() == 1000 { 1000 } else { 1024 },
        traffic_mode: s(),
        traffic_reset_day: n() as u32,
        traffic_reset_time: n() as u32,
        billing_timezone: s(),
        hostname: s(),
        report_domain: s(),
        domain_public: n() != 0,
        report_interval: n() as u64,
        os: s(),
        kernel: s(),
        arch: s(),
        virt: s(),
        cpu_name: s(),
        cpu_cores: n(),
        mem_total: n(),
        swap_total: n(),
        disk_total: n(),
        agent_version: s(),
        ip: s(),
        ip_other: s(),
        ipv4: s(),
        ipv6: s(),
        country: s(),
        country_pin: s(),
        group: s(),
        ipv4_pin: s(),
        ipv6_pin: s(),
        last_seen: n(),
        notify: n() != 0,
        down_since: n(),
        token: s(),
    };
    debug_assert_eq!(next.get(), r.as_ref().column_count(), "row_to_node reads every column of NODE_COLUMNS");
    node
}

/// The date `at` counts under for billing: its date in `zone`, less a day
/// before that day's reset time. `period_start` of it is the period `at` falls
/// in, which turns over at the reset time on the reset day and at no other
/// time. Compared as instants, so a reset time inside an hour daylight saving
/// skips takes effect as the hour ends.
pub fn billing_date(at: DateTime<Utc>, reset_time: u32, zone: &Zone) -> NaiveDate {
    let date = zone.date(at);
    let time = NaiveTime::from_num_seconds_from_midnight_opt(reset_time, 0).unwrap_or(NaiveTime::MIN);
    if at < zone.instant(date.and_time(time)) {
        date.pred_opt().unwrap_or(date)
    } else {
        date
    }
}

/// The instant the billing period after the one `at` falls in begins.
pub fn next_reset(at: DateTime<Utc>, reset_day: u32, reset_time: u32, zone: &Zone) -> DateTime<Utc> {
    let period = period_start(billing_date(at, reset_time, zone), reset_day);
    let (y, m) =
        if period.month() == 12 { (period.year() + 1, 1) } else { (period.year(), period.month() + 1) };
    let time = NaiveTime::from_num_seconds_from_midnight_opt(reset_time, 0).unwrap_or(NaiveTime::MIN);
    zone.instant(reset_in(y, m, reset_day).and_time(time))
}

/// The reset day in month `m` of year `y`, held to the month's last day.
fn reset_in(y: i32, m: u32, reset_day: u32) -> NaiveDate {
    let last = NaiveDate::from_ymd_opt(if m == 12 { y + 1 } else { y }, if m == 12 { 1 } else { m + 1 }, 1)
        .and_then(|first| first.pred_opt())
        .expect("the first of the next month follows a valid date")
        .day();
    NaiveDate::from_ymd_opt(y, m, reset_day.clamp(1, 31).min(last))
        .expect("a day clamped to the month's last")
}

/// Start of the billing period containing `today`, given a reset day of month.
/// A reset day past the end of a short month lands on that month's last day.
pub fn period_start(today: NaiveDate, reset_day: u32) -> NaiveDate {
    let this = reset_in(today.year(), today.month(), reset_day);
    if today >= this {
        this
    } else if today.month() == 1 {
        reset_in(today.year() - 1, 12, reset_day)
    } else {
        reset_in(today.year(), today.month() - 1, reset_day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;

    fn db() -> Db {
        Db::open(":memory:").unwrap()
    }

    #[test]
    fn a_node_row_maps_each_column_to_its_own_field() {
        let db = db();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "t").unwrap();
        let cols: Vec<&str> = NODE_COLUMNS.split(',').map(str::trim).collect();
        let at = |c: &str| 100 + cols.iter().position(|x| *x == c).unwrap() as i64;
        {
            let conn = db.conn();
            let numeric: Vec<String> = conn
                .prepare("SELECT name FROM pragma_table_info('node') WHERE type IN ('INTEGER', 'REAL')")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for &c in cols.iter().filter(|c| !["id", "public", "notify", "traffic_base"].contains(*c)) {
                let sql = format!("UPDATE node SET {c} = ?1 WHERE id = ?2");
                if numeric.iter().any(|x| x == c) {
                    conn.execute(&sql, rusqlite::params![at(c), id]).unwrap();
                } else {
                    conn.execute(&sql, rusqlite::params![c, id]).unwrap();
                }
            }
            // The one value other than the default that it reads back as itself.
            conn.execute(
                "UPDATE node SET public = 0, notify = 1, traffic_base = 1000, domain_public = 1 WHERE id = ?1",
                [id],
            )
            .unwrap();
        }
        let n = db.node(id).unwrap().unwrap();
        let text = [
            (&n.name, "name"),
            (&n.currency, "currency"),
            (&n.billing_cycle, "billing_cycle"),
            (&n.remark, "remark"),
            (&n.public_remark, "public_remark"),
            (&n.traffic_mode, "traffic_mode"),
            (&n.billing_timezone, "billing_timezone"),
            (&n.hostname, "hostname"),
            (&n.report_domain, "report_domain"),
            (&n.os, "os"),
            (&n.kernel, "kernel"),
            (&n.arch, "arch"),
            (&n.virt, "virt"),
            (&n.cpu_name, "cpu_name"),
            (&n.agent_version, "agent_version"),
            (&n.ip, "ip"),
            (&n.ip_other, "ip_other"),
            (&n.ipv4, "ipv4"),
            (&n.ipv6, "ipv6"),
            (&n.country, "country"),
            (&n.country_pin, "country_pin"),
            (&n.group, "group_name"),
            (&n.ipv4_pin, "ipv4_pin"),
            (&n.ipv6_pin, "ipv6_pin"),
            (&n.token, "token"),
        ];
        let mut checked: Vec<&str> = text.iter().map(|t| t.1).collect();
        for (got, want) in text {
            assert_eq!(got, want);
        }
        let numbers = [
            (n.sort, "sort"),
            (n.price as i64, "price"),
            (n.traffic_limit, "traffic_limit"),
            (i64::from(n.traffic_reset_day), "traffic_reset_day"),
            (i64::from(n.traffic_reset_time), "traffic_reset_time"),
            (n.cpu_cores, "cpu_cores"),
            (n.mem_total, "mem_total"),
            (n.swap_total, "swap_total"),
            (n.disk_total, "disk_total"),
            (n.last_seen, "last_seen"),
            (n.down_since, "down_since"),
            (n.report_interval as i64, "report_interval"),
        ];
        checked.extend(numbers.iter().map(|t| t.1));
        for (got, want) in numbers {
            assert_eq!(got, at(want), "{want}");
        }
        checked.extend(["id", "public", "notify", "expires_at", "traffic_base", "domain_public"]);
        checked.sort_unstable();
        let mut all = cols.clone();
        all.sort_unstable();
        assert_eq!(checked, all, "every column of NODE_COLUMNS is checked");
        assert_eq!(
            (
                n.id,
                n.public,
                n.notify,
                n.expires_at.as_deref(),
                n.traffic_base,
                n.domain_public,
            ),
            (id, false, true, Some("expires_at"), 1000, true)
        );
    }

    #[test]
    fn an_allowed_login_stays_bound_to_the_account_it_first_signed_in_as() {
        let db = db();
        db.set_github_allowed(" Alice, ,bob,").unwrap();
        assert_eq!(db.bind_github("alice", "1").unwrap().as_deref(), Some("1"), "first sign-in binds");
        assert_eq!(
            db.bind_github("alice", "2").unwrap().as_deref(),
            Some("1"),
            "another account under the name"
        );
        assert_eq!(db.bind_github("bob", "3").unwrap().as_deref(), Some("3"));
        assert_eq!(db.bind_github("carol", "4").unwrap(), None, "a login the list does not name");
        db.set_github_allowed("ALICE ").unwrap();
        assert_eq!(db.get(crate::auth::GITHUB_IDS).as_deref(), Some("alice:1"), "case and spaces keep it");
        db.set_github_allowed("bob").unwrap();
        db.set_github_allowed("alice,bob").unwrap();
        assert_eq!(
            db.bind_github("alice", "2").unwrap().as_deref(),
            Some("2"),
            "removed and re-added binds afresh"
        );
    }

    /// One worker, as on a one-core hub: a task waiting for the writer must not
    /// keep it, or the timer below would never fire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn waiting_for_the_writer_leaves_the_runtime_running() {
        let db = std::sync::Arc::new(db());
        let (locked, taken) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            let holder = &db;
            s.spawn(move || {
                let _conn = holder.conn();
                locked.send(()).unwrap();
                let _ = held.recv();
            });
            taken.recv().unwrap();
            let db = db.clone();
            tokio::spawn(async move { db.get("site_name") });
            let (fired, ticks) = std::sync::mpsc::channel();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                fired.send(()).unwrap();
            });
            let outcome = ticks.recv_timeout(std::time::Duration::from_secs(5));
            drop(release);
            assert!(outcome.is_ok(), "a timer must fire while a task waits for the writer");
        });
    }

    /// The data page's counts must not queue behind a history chart holding
    /// the reader, nor hold it while the public page's charts wait.
    #[test]
    fn stats_do_not_take_the_charts_reader() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let chart = db.reader.as_ref().unwrap().lock().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let outcome = std::thread::scope(|s| {
            s.spawn(|| done.send(db.stats().is_ok()).unwrap());
            let outcome = finished.recv_timeout(std::time::Duration::from_secs(5));
            drop(chart);
            outcome
        });
        assert_eq!(outcome, Ok(true), "stats must not wait for the reader");
    }

    /// PRAGMA settings are per connection, so a value read through any other
    /// handle proves nothing about the one the hub writes through.
    #[test]
    fn the_tuning_pragmas_reach_the_connection_the_hub_uses() {
        let db = db();
        let conn = db.conn();
        let read = |p: &str| conn.query_row(&format!("PRAGMA {p}"), [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(read("cache_size"), -8192, "8 MiB of page cache");
        assert_eq!(read("wal_autocheckpoint"), 256);
        assert_eq!(read("journal_size_limit"), 1_048_576);
        assert_eq!(read("busy_timeout"), 5_000);
    }

    /// A real file, for the tests that exercise what happens to one. It sits alone
    /// in a [`crate::TempDir`], so its journal and every file a test puts beside it
    /// go with it.
    struct Scratch(String, #[expect(dead_code, reason = "held for its Drop")] crate::TempDir);

    impl Scratch {
        fn new() -> Self {
            let dir = crate::TempDir::new("test");
            Self(dir.0.join("monitor.db").to_string_lossy().into_owned(), dir)
        }
    }

    /// The history charts read through their own connection, so a scan never
    /// holds up the writer: a week of eight 10-second probes is 486 ms, which
    /// every agent report would otherwise wait out.
    #[test]
    fn history_is_read_while_the_writer_is_held() {
        let scratch = Scratch::new();
        let db = std::sync::Arc::new(Db::open(&scratch.0).unwrap());
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "token").unwrap();
        let task = db
            .save_ping_task(&PingTask {
                name: "probe".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![id],
                ..Default::default()
            })
            .unwrap();
        db.insert_metric(id, 60, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.insert_pings(id, &[(task, 60, 42)]).unwrap();

        let writer = db.conn();
        let (send, receive) = std::sync::mpsc::channel();
        let reading = std::thread::spawn({
            let db = db.clone();
            move || {
                let span = Span::minutes(0, 60);
                let (metrics, pings) = (db.metrics(id, span).unwrap(), db.ping_records(id, span).unwrap().0);
                send.send((metrics, pings, db.ping_task_names(id).unwrap())).unwrap();
            }
        });
        // Bounded, so a read that does wait fails here rather than hanging the
        // test; released below, it then finishes.
        let read = receive.recv_timeout(std::time::Duration::from_secs(5));
        drop(writer);
        reading.join().unwrap();
        let (metrics, pings, names) = read.expect("history is read while the writer is held");
        assert_eq!((metrics.len(), pings.len()), (1, 1), "and it sees what the writer committed");
        assert_eq!(names[&task.to_string()], "probe");
    }

    /// A write committed from another process -- `--reset-password` against a
    /// running hub -- is waited for, and the batch's writes go on.
    #[test]
    fn a_write_from_another_process_does_not_fail_the_batch() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "token").unwrap();
        db.accumulate(id, "boot", (100, 0), Local::now(), None).unwrap();
        db.commit_batch();
        let other = Connection::open(&scratch.0).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        put_setting(&other, "x", "1").unwrap();
        let commit = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            other.execute_batch("COMMIT").unwrap();
        });
        db.accumulate(id, "boot", (200, 0), Local::now(), None).unwrap();
        commit.join().unwrap();
        db.touch_seen(id, 1, &serde_json::json!({})).unwrap();
        db.insert_metric(id, 60, &serde_json::json!({"cpu": 1.0})).unwrap();
    }

    /// The reports' writes share one commit: until it, only the writer sees
    /// them, and a hub closing commits what is open rather than rolling it back.
    #[test]
    fn reports_writes_are_committed_together() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "token").unwrap();
        let rows =
            |c: &Connection| c.query_row("SELECT count(*) FROM metric", [], |r| r.get::<_, i64>(0)).unwrap();
        db.insert_metric(id, 60, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.accumulate(id, "boot", (100, 0), Local::now(), None).unwrap();
        let other = read_only(&scratch.0).unwrap();
        assert_eq!(rows(&other), 0, "not yet committed");
        assert_eq!(rows(&db.current()), 1, "the writer reads its own batch");
        db.commit_batch();
        assert_eq!(rows(&other), 1);
        db.insert_metric(id, 120, &serde_json::json!({"cpu": 1.0})).unwrap();
        drop(db);
        assert_eq!(rows(&read_only(&scratch.0).unwrap()), 2, "closing commits the open batch");
    }

    /// A batch that fails to commit is rolled back, every time the failure
    /// repeats, and the first batch after it clears commits as usual.
    #[test]
    fn a_batch_that_fails_to_commit_is_rolled_back_and_the_next_one_commits() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "token").unwrap();
        let rows =
            |c: &Connection| c.query_row("SELECT count(*) FROM metric", [], |r| r.get::<_, i64>(0)).unwrap();
        for (n, ts) in (1..).zip([60, 120]) {
            db.insert_metric(id, ts, &serde_json::json!({"cpu": 1.0})).unwrap();
            // A deferred foreign key is checked at COMMIT, so the commit itself
            // fails, as it does on a full disk, rather than the statement.
            db.current()
                .execute_batch(&format!(
                    "PRAGMA defer_foreign_keys = ON; UPDATE metric SET node_id = {} WHERE ts = {ts}",
                    id + 1
                ))
                .unwrap();
            db.commit_batch();
            assert_eq!(db.failing.failures(), n, "the failure is recorded");
            assert!(db.batch_lost(), "the batch is rolled back");
            assert!(db.current().is_autocommit(), "and not left open");
        }
        assert_eq!(rows(&read_only(&scratch.0).unwrap()), 0);

        db.insert_metric(id, 180, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.commit_batch();
        assert!(!db.batch_lost());
        assert_eq!(rows(&read_only(&scratch.0).unwrap()), 1);
    }

    /// Chart reads kept back to back leave no commit an idle reader to
    /// checkpoint past, so the reader checkpoints for them and the WAL stays
    /// bounded however long they continue. Without that, these writes would
    /// grow it to 85 MB.
    #[test]
    fn chart_reads_back_to_back_do_not_grow_the_wal() {
        let scratch = Scratch::new();
        let db = std::sync::Arc::new(Db::open(&scratch.0).unwrap());
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "token").unwrap();
        let task = db
            .save_ping_task(&PingTask {
                name: "probe".into(),
                target: "1.1.1.1:443".into(),
                interval: 10,
                nodes: vec![id],
                ..Default::default()
            })
            .unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (db, stop) = (db.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        db.ping_records(id, Span::minutes(0, 60)).unwrap();
                    }
                })
            })
            .collect();
        let wal = format!("{}-wal", scratch.0);
        let mut largest = 0;
        for ts in 0..20_000 {
            db.insert_pings(id, &[(task, ts * 10, 40)]).unwrap();
            largest = largest.max(bytes_of(&wal));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        readers.into_iter().for_each(|r| r.join().unwrap());
        assert!(largest < 16 << 20, "the WAL reached {largest} bytes");
    }

    /// A closed database is one file again, as before the reader existed, so a
    /// copy of the file taken with the hub stopped holds every row.
    #[test]
    fn a_closed_database_leaves_no_wal_behind() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "token").unwrap();
        db.insert_metric(id, 60, &serde_json::json!({"cpu": 1.0})).unwrap();
        // The reader joins the WAL on its first read, not when it opens.
        db.metrics(id, Span::minutes(0, 60)).unwrap();
        drop(db);
        assert!(!std::path::Path::new(&format!("{}-wal", scratch.0)).exists());
    }

    /// Backup and restore are the two operations that can lose every row in the
    /// database, so this exercises the whole path: take a copy, modify the live
    /// database, restore the copy, and confirm the change is gone.
    #[test]
    fn a_backup_restores_the_database_it_was_taken_from() {
        let scratch = Scratch::new();
        let copy = format!("{}.copy", scratch.0);
        let db = Db::open(&scratch.0).unwrap();
        let kept =
            db.create_node(&Node { name: "backed-up".into(), ..Default::default() }, "token-kept").unwrap();
        db.backup_into(&copy).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for file in
            [scratch.0.clone(), format!("{}-wal", scratch.0), format!("{}-shm", scratch.0), copy.clone()]
        {
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{file} holds the node tokens");
        }

        // Everything after the copy must disappear on restore.
        db.delete_node(kept).unwrap();
        let after =
            db.create_node(&Node { name: "after".into(), ..Default::default() }, "token-after").unwrap();

        db.check_backup(&copy).unwrap();
        db.restore_from(&copy).unwrap();
        let back = db.nodes().unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!((back[0].name.as_str(), back[0].token.as_str()), ("backed-up", "token-kept"));
        assert!(db.node_by_token("token-after").unwrap().is_none(), "the row made after the copy is gone");

        // The connection remains the hub's: it can write, it is on the schema this
        // build expects, and it retains the journal mode the hub opened with --
        // the copy `VACUUM INTO` wrote is not in WAL mode. Nor does it issue
        // again an id the live file had issued.
        assert!(node(&db, 1) > after, "an id issued before the restore is not issued again");
        let conn = db.conn();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0)).unwrap(), "wal");
    }

    /// An unknown pragma is a silent no-op in SQLite, so only reading it back
    /// shows the setting took.
    #[test]
    fn temporary_files_go_beside_the_database() {
        let database = std::env::temp_dir().join("monitor.db");
        temp_files_beside(&database.to_string_lossy()).unwrap();
        let set: String = Connection::open_in_memory()
            .unwrap()
            .query_row("PRAGMA temp_store_directory", [], |r| r.get(0))
            .unwrap();
        // The parent, not `temp_dir()` itself, which keeps a trailing slash from TMPDIR.
        assert_eq!(set, database.parent().unwrap().to_string_lossy());
    }

    /// The upload behind restore is an externally supplied file. Each case here
    /// is a way for it not to be a hub backup, and every one must be caught
    /// before a single page is copied over live data.
    #[test]
    fn restore_refuses_anything_that_is_not_a_backup_of_this_hub() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let bad = format!("{}.copy", scratch.0);
        // Each refusal carries a message the panel shows, never a bare 500.
        let refused = |why: &str| {
            let e = db.check_backup(&bad).unwrap_err();
            assert!(e.downcast_ref::<crate::Shown>().is_some(), "{why}: {e:#}");
            e.to_string()
        };

        std::fs::write(&bad, b"this is not a database at all").unwrap();
        refused("not SQLite");

        let _ = std::fs::remove_file(&bad);
        let empty = Connection::open(&bad).unwrap();
        empty.execute_batch("CREATE TABLE unrelated (a)").unwrap();
        refused("SQLite, but not this schema");

        // A file carrying its own code where a table belongs: the restore copies
        // pages, so that schema would become the one the hub runs every statement
        // against.
        empty.execute_batch(&SCHEMA.replace("PRAGMA journal_mode = WAL;", "")).unwrap();
        empty
            .execute_batch(
                "DROP TABLE session; CREATE VIEW session AS SELECT 1 AS token_hash, 2 AS expires_at",
            )
            .unwrap();
        refused("a view where a table belongs");

        // Eight tables with the right names and none of the right columns. Every
        // gate above passes: it is a healthy SQLite file, it carries no view or
        // trigger, all eight names are present, it stamps itself with this build's
        // version and uses the same page size. Restoring copies pages, so those
        // columns would become the ones the hub runs every statement against,
        // leaving the panel reporting a failed restore over a database already
        // replaced.
        let _ = std::fs::remove_file(&bad);
        let shaped = Connection::open(&bad).unwrap();
        for table in TABLES {
            shaped.execute_batch(&format!("CREATE TABLE {table} (x TEXT)")).unwrap();
        }
        shaped.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).unwrap();
        // Which table fails first follows the order of TABLES and is incidental;
        // naming the table and the columns is what matters.
        let missing = refused("tables without their columns");
        assert!(missing.contains("表缺少字段"), "{missing}");

        // From a hub carrying a schema this build has never seen.
        let _ = std::fs::remove_file(&bad);
        let newer = Connection::open(&bad).unwrap();
        newer.execute_batch(SCHEMA).unwrap();
        newer.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1)).unwrap();
        refused("from a newer hub");

        newer.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).unwrap();
        // Every table right, and SQL of the file's own that every later write
        // would run.
        newer
            .execute_batch("CREATE TRIGGER t AFTER INSERT ON session BEGIN UPDATE node SET remark = 'x'; END")
            .unwrap();
        refused("a trigger beside the right tables");
        newer.execute_batch("DROP TRIGGER t").unwrap();
        db.check_backup(&bad).unwrap();
    }

    /// `oldest` is what the data page compares against the retention window, so it
    /// must span both pruned tables rather than whichever happens to have rows.
    #[test]
    fn stats_report_the_earliest_history_row_and_the_window_it_is_kept_for() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();

        assert_eq!(db.stats().unwrap()["oldest"], serde_json::Value::Null, "no history, no start");
        assert_eq!(db.stats().unwrap()["oldest_ago"], serde_json::Value::Null, "the panel shows a dash");
        assert_eq!(
            db.stats().unwrap()["retention"],
            DEFAULT_RETENTION_DAYS,
            "an unset window is the default"
        );

        db.insert_metric(id, now - 3 * 86_400, &serde_json::json!({"cpu": 1.0})).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 3 * 86_400);
        let ago = db.stats().unwrap()["oldest_ago"].as_i64().unwrap();
        assert!((ago - 3 * 86_400).abs() <= 1, "counted on the hub's clock");

        // Older, and in the other table: the earlier of the two prevails. The probe
        // must be assigned, or the result is not this node's to file.
        let task = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![id],
                ..Default::default()
            })
            .unwrap();
        db.insert_pings(id, &[(task, now - 9 * 86_400, 12)]).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 9 * 86_400);

        // And the hourly tier, which outlives both.
        db.insert_pings(id, &[(task, now - 40 * 86_400, 12)]).unwrap();
        db.roll_up(now, 90).unwrap();
        db.prune(90).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], (now - 40 * 86_400).div_euclid(3_600) * 3_600);

        db.set("retention_days", "9999").unwrap();
        assert_eq!(db.stats().unwrap()["retention"], MAX_RETENTION_DAYS, "a stored window is still clamped");
    }

    /// Deleted rows leave free pages behind; only a rebuild returns them to the
    /// filesystem, and in WAL mode only after the checkpoint.
    #[test]
    fn vacuum_gives_the_deleted_pages_back_to_the_filesystem() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();
        let sample = serde_json::json!({"cpu": 1.0, "mem_used": 1, "swap_used": 1, "disk_used": 1,
            "net_rx": 1, "net_tx": 1, "tcp": 1, "udp": 1, "procs": 1});
        // Every row strictly before `now`: `prune(0)` cuts at its own `Utc::now()`,
        // and `ts < cutoff` would spare a row stamped in the same second the prune
        // runs.
        for i in 1..=20_000 {
            db.insert_metric(id, now - i, &sample).unwrap();
        }
        let _ = db.conn().query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let fat = on_disk(&scratch.0);
        // Folded first, as the hourly pass does: minute rows outlive the window
        // until their hour is folded. Dated past the lateness allowance, and
        // with a later row from a node removed afterwards, so the last hour
        // counts as complete.
        let later = node(&db, 2);
        db.insert_metric(later, now + 2 * 3_600, &sample).unwrap();
        db.roll_up(now + 3 * 3_600, 1).unwrap();
        db.delete_node(later).unwrap();
        db.prune(0).unwrap();

        let freed = db.vacuum().unwrap();
        assert!(freed > 0, "a vacuum after deleting 20 000 rows has to return space");
        assert!(on_disk(&scratch.0) < fat);
        assert_eq!(db.stats().unwrap()["rows"]["metric"], 0);
        assert_eq!(db.nodes().unwrap().len(), 1, "vacuum keeps the rows that are left");
    }

    fn node(db: &Db, reset_day: u32) -> i64 {
        let token = format!("token-{}", rand::random::<u32>());
        db.create_node(&Node { name: "n".into(), traffic_reset_day: reset_day, ..Default::default() }, &token)
            .unwrap()
    }

    /// The country is derived from the address, so it must be dropped the moment
    /// the address no longer matches -- and only then, or every reconnect would
    /// spend an outbound request repeating a settled lookup.
    #[test]
    fn a_country_outlives_a_reconnect_and_dies_with_the_address_it_came_from() {
        let db = db();
        let id = node(&db, 1);
        let facts = serde_json::json!({"hostname": "h"});
        let save = |ip: &str| db.save_facts(id, &facts, ip, ip).unwrap();
        let stored = || db.node(id).unwrap().unwrap().country;

        assert!(save("198.51.100.4"), "a node with no country is owed a lookup");
        db.set_country(id, "US", "198.51.100.4").unwrap();
        assert!(!save("198.51.100.4"), "the same address asks nothing a second time");
        assert_eq!(stored(), "US");
        assert!(save("203.0.113.9"), "a new address is a new question");
        assert_eq!(stored(), "", "and the old answer no longer shows");
        assert!(db.country_owed(id, "203.0.113.9").unwrap(), "owed until an answer lands");
        assert!(!db.country_owed(id, "198.51.100.4").unwrap(), "nothing is owed for an address left behind");

        // A lookup issued for the old address, arriving after the move.
        db.set_country(id, "US", "198.51.100.4").unwrap();
        assert_eq!(stored(), "", "an answer about an address the node has left is dropped");
        db.set_country(id, "JP", "203.0.113.9").unwrap();
        assert_eq!(stored(), "JP", "the answer about the address it is at now lands");
        assert!(!db.country_owed(id, "203.0.113.9").unwrap());

        // The source, not the connection address, is what the country belongs to:
        // a proxy exit changing under a node with a public interface address
        // leaves the badge alone.
        assert!(!db.save_facts(id, &facts, "198.51.100.77", "203.0.113.9").unwrap());
        assert_eq!(stored(), "JP");
        // Nothing public to look up: no country, and none owed.
        assert!(!db.save_facts(id, &facts, "192.168.1.2", "").unwrap());
        assert_eq!(stored(), "");
    }

    /// A reboot: the first hello carries only the v6, the next one the v4 again.
    /// The detour spends the node's hourly lookup, so the address returned to
    /// must be answered from the row.
    #[test]
    fn a_country_returns_with_the_address_it_came_from() {
        let db = db();
        let id = node(&db, 1);
        let facts = serde_json::json!({});
        let save = |source: &str| db.save_facts(id, &facts, "198.51.100.4", source).unwrap();
        let stored = || db.node(id).unwrap().unwrap().country;
        let (v4, v6) = ("198.51.100.4", "2001:db8::5");

        save(v4);
        db.set_country(id, "RU", v4).unwrap();
        assert!(save(v6), "an address never answered is asked about");
        db.set_country(id, "US", v6).unwrap();
        assert!(!save(v4), "the address before it is not asked about again");
        assert_eq!(stored(), "RU");
        assert!(!save(v6), "nor, after that, the one in between");
        assert_eq!(stored(), "US");

        // Addresses never answered pass through without displacing the last answer.
        assert!(save("203.0.113.9"));
        assert!(save("203.0.113.10"));
        assert!(!save(v6));
        assert_eq!(stored(), "US");
    }

    /// A hub before schema 5 looked every country up from `ip`. After the
    /// upgrade a node whose source is still `ip` keeps its badge, and one whose
    /// public interface address now takes precedence is asked about again.
    #[test]
    fn countries_stored_before_the_source_column_belong_to_the_connection_address() {
        let db = db();
        let (kept, moved) = (node(&db, 1), node(&db, 1));
        let facts = serde_json::json!({});
        for id in [kept, moved] {
            db.save_facts(id, &facts, "198.51.100.4", "198.51.100.4").unwrap();
            db.set_country(id, "SG", "198.51.100.4").unwrap();
        }
        {
            let conn = db.conn();
            conn.execute_batch("ALTER TABLE node DROP COLUMN country_ip").unwrap();
            migrate(&conn, 4).unwrap();
        }
        assert!(!db.save_facts(kept, &facts, "198.51.100.4", "198.51.100.4").unwrap());
        assert_eq!(db.node(kept).unwrap().unwrap().country, "SG");
        assert!(db.save_facts(moved, &facts, "198.51.100.4", "2001:db8::5").unwrap());
        assert_eq!(db.node(moved).unwrap().unwrap().country, "");
    }

    #[test]
    fn traffic_survives_a_reboot_instead_of_resetting() {
        let db = db();
        let id = node(&db, 1);

        // The first report only establishes the baseline.
        let t = db.accumulate(id, "boot-a", (5_000, 3_000), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (0, 0));

        let t = db.accumulate(id, "boot-a", (9_000, 6_000), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (4_000, 3_000));

        // Reboot: a new boot_id with counters restarting near zero. The total must
        // not fall back to the fresh value, and the 700 bytes moved before the
        // first report are not booked, nothing having measured them.
        let t = db.accumulate(id, "boot-b", (700, 400), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (4_000, 3_000), "a reboot must not reset the total");

        // Counting resumes from the new baseline.
        let t = db.accumulate(id, "boot-b", (1_700, 900), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (5_000, 3_500));
        assert_eq!((t.month_rx, t.month_tx), (5_000, 3_500));
    }

    /// One install command pasted onto a second machine: both agents answer for
    /// the same node and evict each other, so the hub sees two boot_ids
    /// alternating, each with its own lifetime counter. Booking those would add
    /// roughly 180 GB per swap to a total that only increases.
    #[test]
    fn two_machines_sharing_one_token_cannot_inflate_the_total() {
        let db = db();
        let id = node(&db, 1);
        let (a, b) = (100_000_000_000, 80_000_000_000); // two lifetime counters

        db.accumulate(id, "boot-a", (a, a), Local::now(), None).unwrap();
        let t = db.accumulate(id, "boot-a", (a + 1_000, a + 1_000), Local::now(), None).unwrap();
        assert_eq!(t.total_rx, 1_000, "the real machine's own traffic still counts");

        // Every swap presents a boot_id with no baseline, so every swap books
        // nothing.
        for round in 0..3 {
            db.accumulate(id, "boot-b", (b + round, b + round), Local::now(), None).unwrap();
            db.accumulate(id, "boot-a", (a + 1_000 + round, a + 1_000 + round), Local::now(), None).unwrap();
        }
        let t = db.all_traffic()[&id].clone();
        assert!(t.total_rx < 10_000, "six swaps booked {} bytes, not a lifetime counter", t.total_rx);
    }

    /// A machine that rebooted while the hub was not hearing from it books its
    /// counters since boot; a second machine on the token, booted before the
    /// last report, and a change of interfaces alone do not.
    #[test]
    fn a_reboot_after_the_node_was_last_seen_books_the_counters_since_boot() {
        let db = db();
        let id = node(&db, 1);
        let now = Local::now();
        let total = |epoch: &str, counters: i64, booted: i64| {
            db.accumulate(id, epoch, (counters, counters), now, Some(booted)).unwrap().total_rx
        };
        assert_eq!(total("k1/a", 500_000_000_000, 0), 0, "a first reading is a baseline");
        db.touch_seen(id, 1_000, &serde_json::Value::Null).unwrap();
        assert_eq!(total("k1/b", 600_000_000_000, 2_000), 0, "the interfaces changed, the kernel did not");
        assert_eq!(total("k2/b", 80_000_000_000, 900), 0, "booted before the node was last seen");
        assert_eq!(total("k3/b", 7_000, 2_000), 7_000, "booted after it, from zero");
        assert_eq!(total("k3/b", 7_500, 2_000), 7_500);
    }

    #[test]
    fn a_shrinking_reading_re_aligns_instead_of_re_counting_history() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", (10_000, 10_000), Local::now(), None).unwrap();
        let t = db.accumulate(id, "boot-a", (12_000, 12_000), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_000, 2_000));

        // The same boot with a reduced reading: an interface included in the sum
        // has gone, so this is the remainder of the machine's history rather than
        // new bytes.
        let t = db.accumulate(id, "boot-a", (500, 500), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_000, 2_000));

        // Aligned to the smaller baseline, counting resumes from there.
        let t = db.accumulate(id, "boot-a", (900, 900), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 2_400));

        // A new boot realigns identically, for the same reason: it has no baseline
        // either.
        let t = db.accumulate(id, "boot-b", (300, 300), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 2_400));

        // One direction shrinking does not deprive the other of its increment.
        let t = db.accumulate(id, "boot-b", (100, 900), Local::now(), None).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 3_000));
    }

    /// The two counters that restart on their own schedules, against a total that
    /// never does. Each derives from its own stored date, so a rollover must leave
    /// the other untouched.
    #[test]
    fn day_and_month_restart_independently_while_the_total_keeps_climbing() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", (0, 0), Local::now(), None).unwrap();
        let t = db.accumulate(id, "boot-a", (8_000, 4_000), Local::now(), None).unwrap();
        assert_eq!((t.day_rx, t.day_tx), (8_000, 4_000));
        assert_eq!((t.month_rx, t.month_tx), (8_000, 4_000));

        // Midnight passes, forced through the stored date the rollover reads.
        db.conn().execute("UPDATE traffic SET day_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();
        let t = db.accumulate(id, "boot-a", (9_500, 4_600), Local::now(), None).unwrap();
        assert_eq!((t.day_rx, t.day_tx), (1_500, 600), "a new day counts only this report's delta");
        assert_eq!(t.month_rx, 9_500, "the month is not a day");
        assert_eq!(t.total_rx, 9_500, "and the total is neither");

        // The billing period then rolls over, partway through that same day.
        db.conn().execute("UPDATE traffic SET month_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();
        let t = db.accumulate(id, "boot-a", (10_000, 4_700), Local::now(), None).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (500, 100), "a new period counts only this report's delta");
        assert_eq!((t.day_rx, t.day_tx), (2_000, 700), "the day carries on across a billing rollover");
        assert_eq!(t.total_rx, 10_000, "lifetime total is untouched by either rollover");
    }

    /// A reading is dated by its arrival, which for one held back over a boundary
    /// is earlier than its booking. It must never take the row back into a period
    /// already stamped on it, as the panel stamps the current one with a
    /// correction. A later date still moves the period, as a changed reset day
    /// requires, and a stamp later than today is not held to.
    #[test]
    fn a_reading_is_never_booked_into_a_period_already_left() {
        use chrono::TimeZone;
        let db = db();
        let id = node(&db, 20);
        let on = |d: u32| Local.with_ymd_and_hms(2026, 9, d, 12, 0, 0).unwrap();
        db.accumulate(id, "boot-a", (1_000, 0), on(24), None).unwrap();
        db.accumulate(id, "boot-a", (3_000, 0), on(24), None).unwrap();
        let t = db.accumulate(id, "boot-a", (3_500, 0), on(23), None).unwrap();
        assert_eq!(t.day_rx, 2_500, "a reading dated the day before does not restart today");
        assert_eq!(t.month_start, "2026-09-20");

        // The reset day moves to the 1st: the period now starts earlier, and a
        // reading dated after the stamp still switches to it.
        db.update_node(id, &NodePatch { traffic_reset_day: Some(1), ..Default::default() }).unwrap();
        let t = db.accumulate(id, "boot-a", (4_000, 0), on(24), None).unwrap();
        assert_eq!((t.month_start.as_str(), t.month_rx), ("2026-09-01", 500));

        // A correction stamps the current period; a reading from the one before,
        // held over the boundary, lands on top of it rather than discarding it.
        db.set_traffic(id, &TrafficPatch { month_rx: Some(10_000), ..Default::default() }).unwrap();
        let t =
            db.accumulate(id, "boot-a", (4_500, 0), Local::now() - chrono::Duration::days(40), None).unwrap();
        assert_eq!(t.month_rx, 10_500, "the correction survives a reading dated before it");

        // A clock a year ahead stamps its own day and period. Once it is stepped
        // back, the next reading returns the row to today.
        db.accumulate(id, "boot-a", (5_000, 0), Local::now() + chrono::Duration::days(365), None).unwrap();
        db.accumulate(id, "boot-a", (5_200, 0), Local::now(), None).unwrap();
        let t = db.all_traffic().remove(&id).unwrap();
        assert_eq!((t.day_rx, t.month_rx), (200, 200), "today reads what moved today, not zero");
    }

    /// The other half of the rollover: the counters restart on the node's next
    /// report, so a node silent since before a boundary still holds the previous
    /// period's bytes on disk. The read side must not return those.
    #[test]
    fn a_node_that_went_quiet_before_a_boundary_reads_as_zero_this_period() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", (0, 0), Local::now(), None).unwrap();
        db.accumulate(id, "boot-a", (8_000, 4_000), Local::now(), None).unwrap();
        assert_eq!(db.all_traffic()[&id].day_rx, 8_000, "still today, so it still counts");

        // Offline across both boundaries, with no report to restart either.
        db.conn()
            .execute(
                "UPDATE traffic SET day_start='1999-01-01', month_start='1999-01-01' WHERE node_id=?1",
                [id],
            )
            .unwrap();
        let t = db.all_traffic()[&id].clone();
        assert_eq!((t.day_rx, t.day_tx), (0, 0), "yesterday's bytes are not today's");
        assert_eq!((t.month_rx, t.month_tx), (0, 0), "last period's bytes are not this period's");
        assert_eq!(t.month_start, period_start(Local::now().date_naive(), 1).to_string());
        assert_eq!((t.total_rx, t.total_tx), (8_000, 4_000), "the lifetime total never resets");
    }

    /// Received 3, sent 5. "up" is the node's upload, which it sends.
    #[test]
    fn usage_is_counted_the_way_the_plan_meters_it() {
        let t = Traffic { month_rx: 3, month_tx: 5, ..Default::default() };
        assert_eq!(["sum", "up", "down", "max"].map(|mode| t.month_used(mode)), [8, 5, 3, 5]);
    }

    #[test]
    fn period_start_handles_short_months_and_wraparound() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        // Reset on the 15th, today the 20th: the current month.
        assert_eq!(period_start(d(2026, 3, 20), 15), d(2026, 3, 15));
        // The reset day itself counts as the start of the new period.
        assert_eq!(period_start(d(2026, 3, 15), 15), d(2026, 3, 15));
        // Before the reset day the period began in the previous month.
        assert_eq!(period_start(d(2026, 3, 10), 15), d(2026, 2, 15));
        // January rolls back into the previous year.
        assert_eq!(period_start(d(2026, 1, 10), 15), d(2025, 12, 15));
        // Day 31 in February clamps to the 28th; 2028 is a leap year.
        assert_eq!(period_start(d(2026, 2, 28), 31), d(2026, 2, 28));
        assert_eq!(period_start(d(2028, 2, 29), 31), d(2028, 2, 29));
    }

    fn utc(s: &str) -> DateTime<Utc> {
        chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap().and_utc()
    }

    /// A provider in Los Angeles resetting on the 15th at 08:30:17: the period
    /// turns at that instant and no other, through daylight saving and a short
    /// month.
    #[test]
    fn a_billing_period_turns_at_the_reset_time_in_the_providers_zone() {
        let la = Zone::parse("America/Los_Angeles").unwrap();
        let period = |at: &str, day, time| period_start(billing_date(utc(at), time, &la), day).to_string();
        let time = 8 * 3_600 + 30 * 60 + 17;
        // 08:30:17 PST is 16:30:17 UTC; under PDT in July, 15:30:17.
        assert_eq!(period("2026-01-15 16:30:16", 15, time), "2025-12-15");
        assert_eq!(period("2026-01-15 16:30:17", 15, time), "2026-01-15");
        assert_eq!(period("2026-07-15 15:30:16", 15, time), "2026-06-15");
        assert_eq!(period("2026-07-15 15:30:17", 15, time), "2026-07-15");
        // 02:30 on the day 02:00-03:00 is skipped: 03:00 PDT, 10:00 UTC.
        assert_eq!(period("2026-03-08 09:59:59", 8, 9_000), "2026-02-08");
        assert_eq!(period("2026-03-08 10:00:00", 8, 9_000), "2026-03-08");
        // Day 31 in February: the 28th, at the reset time.
        assert_eq!(period("2026-02-28 16:30:16", 31, time), "2026-01-31");
        assert_eq!(period("2026-02-28 16:30:17", 31, time), "2026-02-28");
        assert_eq!(next_reset(utc("2026-01-20 00:00:00"), 15, time, &la), utc("2026-02-15 16:30:17"));
        assert_eq!(next_reset(utc("2026-12-20 00:00:00"), 15, time, &la), utc("2027-01-15 16:30:17"));
        // Unset, the reset is midnight in the hub's zone.
        let hub = Zone::parse("Asia/Shanghai").unwrap();
        assert_eq!(
            period_start(billing_date(utc("2026-03-31 15:59:59"), 0, &hub), 1).to_string(),
            "2026-03-01"
        );
        assert_eq!(
            period_start(billing_date(utc("2026-03-31 16:00:00"), 0, &hub), 1).to_string(),
            "2026-04-01"
        );
    }

    /// The month follows the node's billing zone and the day the hub's zone,
    /// both read at booking.
    #[test]
    fn a_reading_is_dated_on_the_providers_calendar_and_the_hubs() {
        let db = db();
        db.set("timezone", "Asia/Shanghai").unwrap();
        let id = node(&db, 1);
        let book = |rx, at| db.accumulate(id, "b", (rx, 0), utc(at), None).unwrap();
        book(0, "2026-03-31 15:59:00");
        let t = book(100, "2026-03-31 15:59:59");
        assert_eq!((t.month_start.as_str(), t.month_rx, t.day_rx), ("2026-03-01", 100, 100));
        let t = book(150, "2026-03-31 16:00:00");
        assert_eq!(
            (t.month_start.as_str(), t.month_rx, t.day_rx),
            ("2026-04-01", 50, 50),
            "Shanghai's midnight"
        );

        let patch = NodePatch {
            traffic_reset_day: Some(15),
            traffic_reset_time: Some(8 * 3_600),
            billing_timezone: Some("America/Los_Angeles".into()),
            ..Default::default()
        };
        assert!(db.update_nodes(&[id], &patch).unwrap());
        // 08:00 PDT on 15 April is 15:00 UTC, 23:00 in Shanghai.
        let t = book(200, "2026-04-15 14:59:59");
        assert_eq!(
            (t.month_start.as_str(), t.month_rx),
            ("2026-03-15", 50),
            "the changed reset day restarts the month"
        );
        let t = book(260, "2026-04-15 15:00:00");
        assert_eq!((t.month_start.as_str(), t.month_rx), ("2026-04-15", 60), "the provider's reset");
        assert_eq!(t.day_rx, 110, "still the same day in Shanghai");
        assert_eq!(t.next_reset, utc("2026-05-15 15:00:00").timestamp());
    }

    #[test]
    fn deleting_a_node_takes_its_data_with_it() {
        let db = db();
        let id = node(&db, 1);
        let probe = |nodes| PingTask {
            id: 0,
            name: "cm".into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes,
            ..Default::default()
        };
        let task = db.save_ping_task(&probe(vec![id])).unwrap();
        db.accumulate(id, "b", (10, 10), Local::now(), None).unwrap();
        db.insert_metric(id, 1, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.insert_pings(id, &[(task, 1, 42)]).unwrap();
        db.delete_node(id).unwrap();
        assert!(db.node(id).unwrap().is_none());
        let pings = db
            .conn()
            .query_row("SELECT COUNT(*) FROM ping_record WHERE node_id = ?1", [id], |r| r.get::<_, i64>(0))
            .unwrap();
        assert_eq!(pings, 0, "ping_record has no foreign key to cascade through");
        assert_eq!(db.metrics(id, Span::minutes(0, 60)).unwrap().len(), 0);
        assert!(!db.all_traffic().contains_key(&id));
        // Ticked in an editor opened before the delete: a sentence, not a 500.
        let gone = db.save_ping_task(&probe(vec![id])).unwrap_err();
        assert_eq!(
            gone.downcast_ref::<crate::Shown>().map(|s| s.0.as_str()),
            Some(Db::DELETED_TICKED),
            "{gone:#}"
        );

        assert_ne!(node(&db, 1), id, "a deleted node's id is not issued again");
    }

    /// The mirror of the sweep above, on the other key of the same table.
    #[test]
    fn deleting_a_probe_takes_its_history_with_it() {
        let db = db();
        let id = node(&db, 1);
        let probe = |name: &str| PingTask {
            id: 0,
            name: name.into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes: vec![id],
            ..Default::default()
        };
        let old = db.save_ping_task(&probe("tokyo")).unwrap();
        db.insert_pings(id, &[(old, 1, 999)]).unwrap();
        db.delete_ping_task(old).unwrap();
        let pings = db
            .conn()
            .query_row("SELECT COUNT(*) FROM ping_record WHERE task_id = ?1", [old], |r| r.get::<_, i64>(0))
            .unwrap();
        assert_eq!(pings, 0, "ping_record has no foreign key to cascade through");

        let fresh = db.save_ping_task(&probe("singapore")).unwrap();
        assert_ne!(fresh, old, "a deleted probe's id is not issued again");
    }

    /// A database from a release without high marks: the newest node and probe
    /// deleted before anything is created keep their ids out of circulation.
    #[test]
    fn an_upgraded_database_does_not_reissue_the_newest_ids() {
        let scratch = Scratch::new();
        let path = &scratch.0;
        let db = Db::open(path).unwrap();
        let (_, newest) = (node(&db, 1), node(&db, 1));
        let probe = |name: &str| PingTask {
            name: name.into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes: vec![newest],
            ..Default::default()
        };
        let task = db.save_ping_task(&probe("tokyo")).unwrap();
        // As the release before the marks left it.
        db.conn().execute("DELETE FROM setting WHERE key LIKE '%_id_issued'", []).unwrap();
        drop(db);

        let db = Db::open(path).unwrap();
        db.delete_ping_task(task).unwrap();
        db.delete_node(newest).unwrap();
        assert!(node(&db, 1) > newest, "the newest node's id is issued again");
        assert!(db.save_ping_task(&probe("osaka")).is_err(), "the probe names a deleted node");
        let other = node(&db, 1);
        let fresh = db.save_ping_task(&PingTask { nodes: vec![other], ..probe("osaka") }).unwrap();
        assert!(fresh > task, "the newest probe's id is issued again");
    }

    /// An earlier build deleting a node or a probe runs only its own statements,
    /// those of v1.3.1 below, and knows nothing of `ping_hour`. Rows it leaves
    /// would stay behind under an id no node or probe holds, once the newer
    /// build is back.
    #[test]
    fn an_earlier_builds_deletes_clear_the_hourly_probe_rows() {
        let db = db();
        let (kept_node, gone_node) = (node(&db, 1), node(&db, 1));
        let probe = || PingTask {
            id: 0,
            name: "p".into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes: vec![kept_node, gone_node],
            ..Default::default()
        };
        let (kept_task, gone_task) =
            (db.save_ping_task(&probe()).unwrap(), db.save_ping_task(&probe()).unwrap());
        let conn = db.conn();
        for n in [kept_node, gone_node] {
            for t in [kept_task, gone_task] {
                conn.execute("INSERT INTO ping_hour VALUES (?1, ?2, 3600, 60, 0, 42, 40, 44)", params![n, t])
                    .unwrap();
            }
        }
        conn.execute_batch(&format!(
            "DELETE FROM ping_record WHERE node_id = {gone_node}; DELETE FROM node WHERE id = {gone_node};
             DELETE FROM ping_record WHERE task_id = {gone_task}; DELETE FROM ping_task WHERE id = {gone_task};"
        ))
        .unwrap();
        let left: Vec<(i64, i64)> = conn
            .prepare("SELECT node_id, task_id FROM ping_hour")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, [(kept_node, kept_task)]);
    }

    /// `ping_hour` refers to `ping_task`, so a result filed under a probe that
    /// no longer exists would fail the fold of its hour on every pass.
    #[test]
    fn a_result_left_by_a_deleted_probe_does_not_stop_the_rollup() {
        let db = db();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();
        let hour = (now - 3 * 3_600).div_euclid(3_600) * 3_600;
        db.conn().execute("INSERT INTO ping_record VALUES (?1, 999, ?2, 42)", params![id, hour]).unwrap();
        db.insert_metric(id, hour, &serde_json::json!({"cpu": 1.0})).unwrap();
        // Still reporting: an hour folds once a later row is stored.
        db.insert_metric(id, now - 60, &serde_json::json!({"cpu": 1.0})).unwrap();
        assert!(db.roll_up(now, 1).unwrap() > 0);
        let folded: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM metric_hour WHERE node_id=?1 AND ts=?2",
                params![id, hour],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(folded, 1, "the hour is folded");
    }

    /// Counted directly from the table rather than read back through
    /// `ping_records`: that query filters on the node's assignments, so a row
    /// written under a probe it does not have is invisible to it. An assertion
    /// made through it therefore could not fail for the write this test exists to
    /// prevent.
    #[test]
    fn a_result_for_a_probe_this_node_does_not_have_is_not_stored() {
        let db = db();
        let mine = node(&db, 1);
        let other = node(&db, 1);
        let rows = || db.conn().query_row("SELECT COUNT(*) FROM ping_record", [], |r| r.get::<_, i64>(0));
        let task = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![mine],
                ..Default::default()
            })
            .unwrap();

        db.insert_pings(mine, &[(task, 1, 42)]).unwrap();
        assert_eq!(rows().unwrap(), 1, "the node the probe is assigned to files its own result");

        // A probe that exists but belongs to another node, and ids naming no probe
        // at all: what a node token can place on the wire.
        db.insert_pings(other, &[(task, 1, 42)]).unwrap();
        for invented in [7, 999_999, i64::from(i32::MAX) + 1] {
            db.insert_pings(mine, &[(invented, 1, 42)]).unwrap();
        }
        assert_eq!(rows().unwrap(), 1, "nothing else reaches the table");

        // Deleting the probe also ends its node's results, so one already in flight
        // cannot land after the sweep and stay behind under an id no probe holds.
        db.delete_ping_task(task).unwrap();
        db.insert_pings(mine, &[(task, 2, 42)]).unwrap();
        assert_eq!(rows().unwrap(), 0, "a late result for a deleted probe is dropped");
    }

    /// The strings in a `hello` come from an unvouched machine, and six of them go
    /// straight into the frame pushed to the public page every two seconds, so
    /// their length cannot be the node's to choose. `api` enforces the same bound
    /// on the one string `agent_register` accepts.
    #[test]
    fn facts_from_an_unvouched_machine_cannot_choose_their_own_length() {
        let db = db();
        let id = node(&db, 1);
        db.save_facts(id, &serde_json::json!({"os": "A".repeat(10_000), "hostname": "x\u{7}y"}), "ip", "")
            .unwrap();
        let stored = db.node(id).unwrap().unwrap();
        assert_eq!(stored.os.chars().count(), 128);
        assert_eq!(stored.hostname, "xy", "control characters break the panel's rows");

        db.save_facts(id, &serde_json::json!({"os": "<img src=x onerror=\"a()\">'Debian'"}), "ip", "")
            .unwrap();
        assert_eq!(
            db.node(id).unwrap().unwrap().os,
            "img src=x onerror=a()Debian",
            "no markup reaches a theme"
        );
    }

    /// The address seen in the other family arrives on its own connection, in no
    /// fixed order against the hello, and must not be wiped by it.
    #[test]
    fn the_address_seen_in_the_other_family_survives_a_hello() {
        let db = db();
        let id = node(&db, 1);
        db.set_ip_other(id, "2001:db8:1::9").unwrap();
        db.save_facts(
            id,
            &serde_json::json!({"ipv4": "10.0.0.5", "ipv6": "fd00::5"}),
            "203.0.113.9",
            "203.0.113.9",
        )
        .unwrap();
        let stored = db.node(id).unwrap().unwrap();
        assert_eq!((stored.ip.as_str(), stored.ip_other.as_str()), ("203.0.113.9", "2001:db8:1::9"));
    }

    /// A correction must survive the node's return. `all_traffic` gates the month
    /// figures on the period they were written for, and `accumulate` restarts the
    /// counter when the stored period is stale, so a correction left under the
    /// previous period would read as zero and then be discarded.
    #[test]
    fn a_month_correction_is_stamped_with_the_period_it_was_made_in() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", (0, 0), Local::now(), None).unwrap();
        // A node silent since before its reset day still holds the old period.
        db.conn().execute("UPDATE traffic SET month_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();

        db.set_traffic(
            id,
            &TrafficPatch {
                total_rx: Some(4_000),
                total_tx: Some(2_000),
                month_rx: Some(300),
                month_tx: Some(100),
            },
        )
        .unwrap();
        let t = db.all_traffic().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (300, 100), "the correction reads back as this period's");

        let t = db.accumulate(id, "boot-a", (500, 50), Local::now(), None).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (800, 150), "and the next report adds to it");
        assert_eq!((t.total_rx, t.total_tx), (4_500, 2_050));
    }

    #[test]
    fn partial_edits_keep_other_settings_and_live_counters() {
        let db = db();
        let id = node(&db, 1);
        let patch = |v| serde_json::from_value::<NodePatch>(v).unwrap();
        db.update_node(
            id,
            &patch(serde_json::json!({"public":false,"remark":"private","public_remark":"CN2 GIA","expires_at":"2030-01-01"})),
        )
        .unwrap();
        db.update_node(id, &patch(serde_json::json!({"price":20}))).unwrap();
        let n = db.node(id).unwrap().unwrap();
        assert!(!n.public);
        assert_eq!(n.remark, "private");
        assert_eq!(n.public_remark, "CN2 GIA");
        assert_eq!(n.expires_at.as_deref(), Some("2030-01-01"));
        db.update_node(id, &patch(serde_json::json!({"price":0,"expires_at":null}))).unwrap();
        let n = db.node(id).unwrap().unwrap();
        assert_eq!(n.price, 0.0);
        assert_eq!(n.expires_at, None);

        db.accumulate(id, "boot", (0, 0), Local::now(), None).unwrap();
        db.accumulate(id, "boot", (120_000, 10_000), Local::now(), None).unwrap();
        db.set_traffic(id, &TrafficPatch { month_tx: Some(3_000), ..Default::default() }).unwrap();
        let t = db.all_traffic().remove(&id).unwrap();
        assert_eq!((t.total_rx, t.total_tx, t.month_rx, t.month_tx), (120_000, 10_000, 120_000, 3_000));

        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day":2}))).unwrap();
        db.set_traffic(id, &TrafficPatch { month_rx: Some(7_000), ..Default::default() }).unwrap();
        let t = db.all_traffic().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (7_000, 0));
        // Correcting only a lifetime total cannot revive the previous month's
        // bytes.
        db.conn()
            .execute("UPDATE traffic SET month_start='1999-01-01',month_tx=999 WHERE node_id=?1", [id])
            .unwrap();
        db.set_traffic(id, &TrafficPatch { total_rx: Some(130_000), ..Default::default() }).unwrap();
        assert_eq!(db.all_traffic()[&id].month_tx, 0);
    }

    #[test]
    fn a_token_is_readable_and_rotation_retires_the_old_one() {
        let db = db();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "first-token").unwrap();

        // Readable, so the panel can display the install command without issuing a
        // new token.
        assert_eq!(db.node(id).unwrap().unwrap().token, "first-token");
        assert_eq!(db.node_by_token("first-token").unwrap(), Some(id));

        db.reset_token(id, "second-token").unwrap();
        assert_eq!(db.node(id).unwrap().unwrap().token, "second-token");
        assert_eq!(db.node_by_token("second-token").unwrap(), Some(id));
        assert_eq!(db.node_by_token("first-token").unwrap(), None, "the old token stops working");
    }

    #[test]
    fn nodes_can_be_reordered_atomically() {
        let db = db();
        let (a, b, c) = (node(&db, 1), node(&db, 1), node(&db, 1));
        let order = || db.nodes().unwrap().iter().map(|n| n.id).collect::<Vec<_>>();
        db.reorder_nodes(&[c, a, b]).unwrap();
        assert_eq!(order(), vec![c, a, b]);

        // Every rejected input leaves the existing order intact. The partial list
        // matters most: a stale tab would otherwise renumber around a node it never
        // saw.
        assert!(db.reorder_nodes(&[a, a, c]).is_err(), "duplicates");
        assert!(db.reorder_nodes(&[a, b]).is_err(), "a node left out");
        assert!(db.reorder_nodes(&[a, b, 9999]).is_err(), "an id that is not a node");
        assert_eq!(order(), vec![c, a, b]);
        // A node added afterwards goes first rather than wherever sort 0
        // places it.
        let d = node(&db, 1);
        assert_eq!(order(), vec![d, c, a, b]);
    }

    #[test]
    fn a_node_entering_a_group_joins_its_block_and_leaves_the_group_order_alone() {
        let db = db();
        let ids: Vec<i64> = (0..6).map(|_| node(&db, 1)).collect();
        let [hk1, hk2, jp, us, x, y] = ids[..] else { unreachable!() };
        db.reorder_nodes(&ids).unwrap();
        let group = |ids: &[i64], name: &str| {
            let patch = NodePatch { group: Some(name.into()), ..Default::default() };
            assert!(db.update_nodes(ids, &patch).unwrap());
        };
        let order = || db.nodes().unwrap().iter().map(|n| n.id).collect::<Vec<_>>();
        group(&[hk1, hk2], "港");
        group(&[jp], "日");
        group(&[us], "美");
        assert_eq!(
            order(),
            vec![x, y, hk1, hk2, jp, us],
            "a new group starts at the end, so its tab comes last"
        );
        db.reorder_nodes(&ids).unwrap();

        // A new node from the top of the list, and two at once in list order.
        let n = node(&db, 1);
        assert_eq!(order()[0], n);
        group(&[n], "港");
        assert_eq!(order(), vec![hk1, hk2, n, jp, us, x, y]);
        group(&[y, x], "日");
        assert_eq!(order(), vec![hk1, hk2, n, jp, x, y, us]);

        // Already in it, or a patch not touching the group: nothing moves.
        db.reorder_nodes(&[n, hk1, hk2, jp, x, y, us]).unwrap();
        group(&[n], "港");
        let name = NodePatch { name: Some("m".into()), ..Default::default() };
        assert!(db.update_node(n, &name).unwrap());
        assert_eq!(order()[0], n);

        // A whole group renamed keeps its place; part of one starts a new group
        // at the end, so its tab comes last.
        group(&[jp, x, y], "东京");
        assert_eq!(order(), vec![n, hk1, hk2, jp, x, y, us]);
        group(&[hk1], "澳");
        assert_eq!(order(), vec![n, hk2, jp, x, y, us, hk1]);

        // Leaving every group moves nothing.
        group(&[jp], "");
        assert_eq!(order(), vec![n, hk2, jp, x, y, us, hk1]);

        // An unknown id still rolls the whole patch back, the move included.
        let patch = NodePatch { group: Some("港".into()), ..Default::default() };
        assert!(!db.update_nodes(&[us, 9999], &patch).unwrap());
        assert_eq!(order(), vec![n, hk2, jp, x, y, us, hk1]);

        // Created in a group, as the API allows: into its rows, not first.
        let made = Node { name: "z".into(), group: "港".into(), ..Default::default() };
        let z = db.create_node(&made, "token-z").unwrap();
        assert_eq!(order(), vec![n, hk2, z, jp, x, y, us, hk1]);
        assert_eq!(db.node(z).unwrap().unwrap().group, "港");
    }

    /// Themes draw probes in the order they first appear in the rows, so the rows
    /// follow the panel's order even when a later probe alone answered in the
    /// window's first bucket.
    #[test]
    fn a_probe_chart_follows_the_panel_order() {
        let db = db();
        let id = node(&db, 1);
        let probe = |name: &str| {
            db.save_ping_task(&PingTask {
                name: name.into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![id],
                ..Default::default()
            })
            .unwrap()
        };
        let (a, b) = (probe("a"), probe("b"));
        db.reorder_ping_tasks(&[b, a]).unwrap();
        let c = probe("c");
        let listed: Vec<_> = db.ping_tasks().unwrap().iter().map(|t| t.id).collect();
        assert_eq!(listed, vec![b, a, c], "a new probe starts at the end");

        db.insert_pings(id, &[(a, 0, 10), (a, 60, 10), (b, 60, 20), (c, 60, 30)]).unwrap();
        let rows = db.ping_records(id, Span::minutes(0, 60)).unwrap().0;
        let drawn: Vec<_> =
            rows.iter().map(|r| (r["task_id"].as_i64().unwrap(), r["ts"].as_i64().unwrap())).collect();
        assert_eq!(drawn, vec![(b, 60), (a, 0), (a, 60), (c, 60)]);
    }

    /// The hourly tier draws what the minute rows would. At an hour per point
    /// every figure matches; at several hours per point the integer means differ
    /// by the truncation of each hour's, the peaks, ranges and losses still
    /// match, and the probe median is the weighted one, inside its range.
    /// Checked while the last hour is still minute rows and again once folded.
    #[test]
    fn the_hourly_tier_draws_what_the_minute_rows_would() {
        let db = db();
        let id = node(&db, 1);
        let probe = |name: &str| {
            db.save_ping_task(&PingTask {
                id: 0,
                name: name.into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![id],
                ..Default::default()
            })
            .unwrap()
        };
        let (a, b) = (probe("a"), probe("b"));
        // Six hours whose values vary within each hour, with minutes missing so
        // the hours carry different weights, and a probe that loses rounds.
        let start = 472_224 * 3_600;
        // Per hour, the columns the official themes do not draw, to check the
        // tier keeps them.
        let mut kept: [Vec<[i64; 4]>; 6] = Default::default();
        for m in (0..6 * 60).filter(|m| m % 17 != 3 && !(100..130).contains(m)) {
            let ts = start + m * 60;
            let unreturned = [2_000_000 + m * 331, 10 + m % 4, m % 3, 120 + m % 9];
            kept[(m / 60) as usize].push(unreturned);
            let [swap_used, tcp, udp, procs] = unreturned;
            let sample = serde_json::json!({"cpu": (m % 7) as f64 * 1.5, "mem_used": 1_000_000 + m * 997,
                "disk_used": 5_000_000 + m, "net_rx": 1_000 + m * 13, "net_tx": 500 + m * 7,
                "net_rx_max": 3_000 + m % 50 * 40, "cpu_max": (m % 7) as f64 * 1.5 + (m % 11) as f64,
                "swap_used": swap_used, "tcp": tcp, "udp": udp, "procs": procs});
            db.insert_metric(id, ts, &sample).unwrap();
            db.insert_pings(
                id,
                &[(a, ts + 5, 20 + m % 11), (b, ts + 9, if m % 5 == 0 { -1 } else { 80 + m % 3 })],
            )
            .unwrap();
        }
        let end = start + 6 * 3_600;
        // Another node still reporting after the six hours: an hour folds once
        // a later row is stored.
        let other = node(&db, 2);
        db.insert_metric(other, end, &serde_json::json!({"cpu": 1.0})).unwrap();

        let compare = |step: i64| {
            let hourly = Span { since: start, step, hourly: true };
            let minutes = Span::minutes(start, step);
            let (got, want) = (db.metrics(id, hourly).unwrap(), db.metrics(id, minutes).unwrap());
            assert_eq!(got.len(), want.len());
            for (g, w) in got.iter().zip(&want) {
                assert_eq!(
                    (&g["ts"], &g["net_rx_max"], &g["net_tx_max"], &g["cpu_max"], &g["minutes"]),
                    (&w["ts"], &w["net_rx_max"], &w["net_tx_max"], &w["cpu_max"], &w["minutes"])
                );
                assert!((g["cpu"].as_f64().unwrap() - w["cpu"].as_f64().unwrap()).abs() < 1e-9, "{g} {w}");
                let slack = if step == 3_600 { 0 } else { 1 };
                for key in ["mem_used", "disk_used", "net_rx", "net_tx", "swap_used", "tcp", "udp", "procs"] {
                    let d = g[key].as_i64().unwrap() - w[key].as_i64().unwrap();
                    assert!(d.abs() <= slack, "{key} at {step}s: {g} {w}");
                }
            }
            let ((got, got_loss), (want, want_loss)) =
                (db.ping_records(id, hourly).unwrap(), db.ping_records(id, minutes).unwrap());
            assert_eq!(got_loss, want_loss, "the window's loss is exact");
            assert_eq!(got.len(), want.len());
            for (g, w) in got.iter().zip(&want) {
                if step == 3_600 {
                    assert_eq!(g, w);
                } else {
                    assert_eq!((&g["ts"], &g["band"], &g["loss"]), (&w["ts"], &w["band"], &w["loss"]));
                    let median = g["latency"].as_i64().unwrap();
                    let band = g["band"].as_array().map(|b| (b[0].as_i64().unwrap(), b[1].as_i64().unwrap()));
                    assert!(band.is_none_or(|(lo, hi)| (lo..=hi).contains(&median)), "{g}");
                }
            }
        };

        // An hour's median stands for each of its answers: one hour of a single
        // 10 ms answer and one of three at 20 ms are four answers, median 20.
        let mut t = Tally::default();
        t.add(Sample { answered: 1, lost: 0, median: Some(10), lo: Some(10), hi: Some(10) });
        t.add(Sample { answered: 3, lost: 2, median: Some(20), lo: Some(15), hi: Some(40) });
        assert_eq!((t.median(), t.answered(), t.lo, t.hi), (Some(20), 4, Some(10), Some(40)));

        // The last hour waits out the lateness allowance and is read from its
        // minute rows meanwhile.
        assert_eq!(db.roll_up(end + LATE - 1, 365).unwrap(), 5);
        compare(3_600);
        compare(7_200);
        assert_eq!(db.roll_up(end + LATE, 365).unwrap(), 1);
        compare(3_600);
        compare(7_200);

        // Against the fixture itself, as the comparison above would pass two
        // tiers wrong in the same way: every minute counted once, the peak the
        // busiest minute reached.
        let points = db.metrics(id, Span { since: start, step: 7_200, hourly: true }).unwrap();
        let held: usize = kept.iter().map(Vec::len).sum();
        assert_eq!(points.iter().map(|p| p["minutes"].as_i64().unwrap()).sum::<i64>(), held as i64);
        assert_eq!(points.iter().map(|p| p["cpu_max"].as_f64().unwrap()).fold(0.0, f64::max), 9.0 + 10.0);
        // The columns the official themes do not draw are kept as each hour's mean,
        // swap truncated like the other bytes and the counts rounded.
        let stored: Vec<[i64; 4]> = db
            .conn()
            .prepare("SELECT swap_used, tcp, udp, procs FROM metric_hour WHERE node_id=?1 ORDER BY ts")
            .unwrap()
            .query_map([id], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let means: Vec<[i64; 4]> = kept
            .iter()
            .map(|hour| {
                let mean = |i: usize| hour.iter().map(|v| v[i]).sum::<i64>() as f64 / hour.len() as f64;
                [mean(0) as i64, mean(1).round() as i64, mean(2).round() as i64, mean(3).round() as i64]
            })
            .collect();
        assert_eq!(stored, means);
    }

    /// A backup from before the hourly tier lacks its tables. It must still pass
    /// every gate, and come out of the restore with the tables a fresh file has.
    #[test]
    fn a_backup_from_before_the_hourly_tier_restores() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let old = format!("{}.copy", scratch.0);
        release_file(&old);
        db.check_backup(&old).unwrap();
        db.restore_from(&old).unwrap();
        let now = Utc::now().timestamp();
        let hour = (now - 3 * 3_600).div_euclid(3_600) * 3_600;
        db.insert_metric(1, hour, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.roll_up(now, 1).unwrap();
        let span = Span { since: hour, step: 3_600, hourly: true };
        assert_eq!(db.metrics(1, span).unwrap().len(), 1, "the restored file folds and answers");
    }

    #[test]
    fn a_clock_running_fast_leaves_no_gap_in_the_hourly_tier() {
        // The hub restarts at `t` on a clock 8 hours fast, then NTP corrects
        // it and the agents report for 12 hours, folded on the hour: once with
        // ten hours of history before the restart, once on a fresh install.
        let t = 472_224 * 3_600;
        for history in [10, 0] {
            let db = db();
            let id = node(&db, 1);
            let row = |ts: i64| db.insert_metric(id, ts, &serde_json::json!({"cpu": 5.0})).unwrap();
            let watermark = || rolled(&db.conn()).unwrap();
            (0..history * 60).for_each(|m| row(t - history * 3_600 + m * 60));
            if history > 0 {
                db.roll_up(t, 30).unwrap();
            }
            // On a fresh install this is the first pass, with no rows yet.
            db.roll_up(t + 8 * 3_600, 30).unwrap();
            assert!(watermark().is_none_or(|w| w <= t), "{history}: folded no hour ahead of the rows");
            for m in 0..12 * 60 {
                row(t + m * 60);
                if m % 60 == 59 {
                    db.roll_up(t + m * 60 + 60, 30).unwrap();
                }
            }
            let since = t - history.min(3) * 3_600;
            let wide = db.metrics(id, Span { since, step: 3_600, hourly: true }).unwrap();
            let drawn: Vec<(i64, i64)> =
                wide.iter().map(|p| (p["ts"].as_i64().unwrap(), p["minutes"].as_i64().unwrap())).collect();
            let want: Vec<(i64, i64)> = (-history.min(3)..12).map(|h| (t + h * 3_600, 60)).collect();
            assert_eq!(drawn, want, "{history}: every hour drawn whole");
            let folded: i64 = db
                .conn()
                .query_row("SELECT count(*) FROM metric_hour WHERE ts >= ?1", [t], |r| r.get(0))
                .unwrap();
            assert_eq!(folded, 10, "{history}: the hours after the restart are in the tier");

            // A clock far behind moves nothing back.
            let held = watermark();
            assert_eq!(db.roll_up(0, 30).unwrap(), 0);
            assert_eq!(watermark(), held);
        }
    }

    /// A fleet silent for months resumes in a step per stretch of empty hours,
    /// not a transaction per hour it missed.
    #[test]
    fn a_long_silence_is_crossed_in_one_step() {
        let db = db();
        let id = node(&db, 1);
        let t = 472_224 * 3_600;
        (0..60).for_each(|m| {
            db.insert_metric(id, t - 3_600 + m * 60, &serde_json::json!({"cpu": 1.0})).unwrap()
        });
        let back = t + 100 * 86_400;
        (0..120).for_each(|m| db.insert_metric(id, back + m * 60, &serde_json::json!({"cpu": 2.0})).unwrap());
        // The hour before the silence, the silence itself, the first hour back.
        assert_eq!(db.roll_up(back + 2 * 3_600 + LATE, 365).unwrap(), 3);
        let hours: Vec<i64> = db
            .conn()
            .prepare("SELECT ts FROM metric_hour ORDER BY ts")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(hours, [t - 3_600, back]);
        assert_eq!(rolled(&db.conn()).unwrap(), Some(back + 3_600));
    }

    #[test]
    fn prune_drops_history_but_never_traffic_totals() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "b", (100, 100), Local::now(), None).unwrap();
        db.accumulate(id, "b", (900, 900), Local::now(), None).unwrap();
        let old = Utc::now().timestamp() - 40 * 86_400;
        db.insert_metric(id, old, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.insert_metric(id, Utc::now().timestamp(), &serde_json::json!({"cpu": 2.0})).unwrap();
        let detailed = Utc::now().timestamp() / 60 * 60 - 6 * 86_400;
        db.insert_metric(id, detailed, &serde_json::json!({"cpu": 3.0})).unwrap();

        db.prune(30).unwrap();
        assert_eq!(db.metrics(id, Span::minutes(0, 60)).unwrap().len(), 3, "unfolded minutes are kept");
        db.roll_up(Utc::now().timestamp(), 30).unwrap();
        db.prune(30).unwrap();
        assert_eq!(db.metrics(id, Span::minutes(0, 60)).unwrap().len(), 2);
        let kept: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM metric WHERE ts = ?1", [detailed], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 1, "a folded minute within the week of detail stays");
        assert_eq!(db.all_traffic()[&id].total_rx, 800);
    }

    /// The rekeying in `migrate_to_1`: rows must survive it, and the chart's
    /// query must emerge able to seek. A migration that leaves every row on the
    /// old key fails silently, and stays silent while the query it exists for
    /// scans a node's entire history.
    #[test]
    fn rekeying_ping_record_keeps_the_rows_and_lets_the_chart_query_seek() {
        let scratch = Scratch::new();
        let path = &scratch.0;

        // A database as an older hub left it.
        let old = Connection::open(path).unwrap();
        old.execute_batch(
            "CREATE TABLE ping_record (
               node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
               ts INTEGER NOT NULL, latency INTEGER NOT NULL,
               PRIMARY KEY (node_id, task_id, ts)
             ) WITHOUT ROWID;
             INSERT INTO ping_record VALUES (1,7,100,12),(1,8,100,34),(1,7,200,56),(2,7,100,78);",
        )
        .unwrap();
        drop(old);

        let db = Db::open(path).unwrap();
        let conn = db.conn();
        let rows: Vec<(i64, i64, i64, i64)> = conn
            .prepare("SELECT node_id, task_id, ts, latency FROM ping_record ORDER BY node_id, ts, task_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, 7, 100, 12), (1, 8, 100, 34), (1, 7, 200, 56), (2, 7, 100, 78)]);

        // Without the timestamp second in the key the plan stops at `node_id=?`
        // and scans everything beneath it, and the fold in `ping_records` requires
        // rows in time order, which only the seek provides without a sorter.
        let plan: String = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {PING_ROWS}"))
            .unwrap()
            .query_map(params![1, 0, 60], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(plan.contains("node_id=? AND ts>?"), "the window has to be a seek, not a scan: {plan}");
        assert!(!plan.contains("ORDER BY"), "the time order has to come off the key, not a sorter: {plan}");

        // Opening again must not rebuild a table that is already correct.
        drop(conn);
        drop(db);
        assert!(Db::open(path).is_ok());
    }

    /// Every row of every table, comparable across two opens of one file. A
    /// table the file does not have yet holds no rows: the hourly tables are
    /// created by `SCHEMA` before the migrations run, so a failed upgrade leaves
    /// them behind, empty.
    fn dump(conn: &Connection) -> Vec<String> {
        let mut rows = Vec::new();
        for table in TABLES {
            let Ok(mut stmt) = conn.prepare(&format!("SELECT * FROM {table}")) else { continue };
            let width = stmt.column_count();
            let read =
                |r: &rusqlite::Row| (0..width).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect();
            let mut found: Vec<String> = stmt
                .query_map([], |r| read(r))
                .unwrap()
                .map(|row: rusqlite::Result<Vec<_>>| format!("{table} {:?}", row.unwrap()))
                .collect();
            found.sort();
            rows.extend(found);
        }
        rows
    }

    /// A file as the oldest release left it, one row in every table.
    fn release_file(path: &str) {
        let old = Connection::open(path).unwrap();
        old.execute_batch(include_str!("testdata/schema-v1.0.0.sql")).unwrap();
        old.execute_batch(
            "INSERT INTO setting VALUES ('site', 'https://hub.example.com');
             INSERT INTO node (id, name, token, ip, country, created_at)
               VALUES (1, 'n', 't', '198.51.100.4', 'US', 1);
             INSERT INTO traffic (node_id, total_rx) VALUES (1, 5000);
             INSERT INTO metric VALUES (1, 60, 12.5, 100, 0, 0, 0, 0, 0, 0, 0);
             INSERT INTO ping_task (id, name, target) VALUES (1, 'cm', '1.1.1.1:443');
             INSERT INTO ping_node VALUES (1, 1);
             INSERT INTO ping_record VALUES (1, 1, 60, 42);
             INSERT INTO session VALUES ('h', 9999999999);
             PRAGMA user_version = 3;",
        )
        .unwrap();
    }

    /// v1.0.0's schema, opened by this build through the startup path. Fails on
    /// a column `SCHEMA` gained without a migration or the reverse, on an index
    /// in `SCHEMA` over a column only a migration adds, and on a migration that
    /// changes the data when it runs a second time.
    #[test]
    fn an_upgraded_release_matches_a_fresh_database() {
        let scratch = Scratch::new();
        release_file(&scratch.0);
        let db = Db::open(&scratch.0).unwrap();
        let fresh = Db::open(":memory:").unwrap();
        for table in TABLES {
            assert_eq!(
                columns_of(&db.conn(), table).unwrap(),
                columns_of(&fresh.conn(), table).unwrap(),
                "{table}"
            );
        }
        let upgraded = dump(&db.conn());
        // One row per table, plus the id high marks `open` records.
        assert_eq!(
            upgraded.len(),
            TABLES.len() - HOURLY_TABLES.len() + ID_TABLES.len(),
            "every row survives: {upgraded:#?}"
        );

        // An earlier build opening the file stamps its own version, so the next
        // upgrade runs every migration again.
        db.conn().execute_batch("PRAGMA user_version = 3").unwrap();
        drop(db);
        let db = Db::open(&scratch.0).unwrap();
        assert_eq!(dump(&db.conn()), upgraded, "a second run changes nothing");
        let version: i64 = db.conn().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    /// The trigger fails the UPDATE in `migrate_to_5` after `migrate_to_4` has
    /// added its columns: a failure part-way through an upgrade.
    #[test]
    fn a_failed_upgrade_leaves_the_file_as_it_was() {
        let scratch = Scratch::new();
        release_file(&scratch.0);
        let state = |c: &Connection| {
            let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            (version, columns_of(c, "node").unwrap(), dump(c))
        };
        let before = {
            let c = Connection::open(&scratch.0).unwrap();
            c.execute_batch(
                "CREATE TRIGGER fail BEFORE UPDATE ON node BEGIN SELECT RAISE(ABORT, 'disk full'); END",
            )
            .unwrap();
            state(&c)
        };
        assert!(Db::open(&scratch.0).is_err());
        assert_eq!(state(&Connection::open(&scratch.0).unwrap()), before, "no step of the upgrade remains");
    }

    /// Dropping `metric.load1` under a database in service. The column is
    /// `NOT NULL` with no default, so a migration that silently failed to run
    /// would not merely leave a stale column: it would prevent every history row
    /// from being written.
    #[test]
    fn dropping_load1_keeps_the_history_and_lets_new_rows_in() {
        let scratch = Scratch::new();
        let path = &scratch.0;

        // A database as a hub predating this build left it: one metric row
        // carrying a load average, stamped with the schema version of the time.
        let old = Connection::open(path).unwrap();
        old.execute_batch(
            "CREATE TABLE metric (
               node_id INTEGER NOT NULL, ts INTEGER NOT NULL,
               cpu REAL NOT NULL, load1 REAL NOT NULL,
               mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
               net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
               tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
               PRIMARY KEY (node_id, ts)
             ) WITHOUT ROWID;
             INSERT INTO metric VALUES (1,60,12.5,0.75,100,0,0,0,0,0,0,0);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(old);

        let db = Db::open(path).unwrap();
        assert!(!schema_mentions(&db.conn(), "metric", "load1").unwrap(), "the column has to be gone");
        // The row remains, along with everything else it carried.
        let kept = &db.metrics(1, Span::minutes(0, 60)).unwrap()[0];
        assert_eq!((kept["ts"].as_i64(), kept["cpu"].as_f64()), (Some(60), Some(12.5)));
        // The shape this build inserts now fits the table.
        db.insert_metric(1, 120, &serde_json::json!({"cpu": 2.0, "load": [0.5, 0.4, 0.3]})).unwrap();
        assert_eq!(db.metrics(1, Span::minutes(0, 60)).unwrap().len(), 2);

        // Opening again must not attempt to drop a column already removed.
        drop(db);
        assert!(Db::open(path).is_ok());
    }

    /// Removing a node from a probe must remove the probe from that node's chart.
    /// `ping_record` carries no foreign key to the assignment that produced it, so
    /// the rows outlive it until retention; the window query is what must stop
    /// drawing them, and immediately rather than at the next hourly sweep.
    #[test]
    fn a_probe_taken_off_a_node_stops_appearing_in_its_history() {
        let db = db();
        let id = node(&db, 1);
        let probe = |nodes: Vec<i64>, task| {
            db.save_ping_task(&PingTask {
                id: task,
                name: "cm".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
                ..Default::default()
            })
            .unwrap()
        };
        let task = probe(vec![id], 0);
        db.insert_pings(id, &[(task, 100, 42)]).unwrap();
        assert_eq!(db.ping_records(id, Span::minutes(0, 60)).unwrap().0.len(), 1, "an assigned probe draws");

        probe(vec![], task);
        assert!(
            db.ping_records(id, Span::minutes(0, 60)).unwrap().0.is_empty(),
            "an unassigned one does not"
        );

        // The rows remain: reassigning restores the history rather than starting
        // over.
        probe(vec![id], task);
        assert_eq!(
            db.ping_records(id, Span::minutes(0, 60)).unwrap().0.len(),
            1,
            "and it comes back with its history"
        );

        // The names accompany those samples and follow the same filter: a probe
        // name is operator-supplied text that routinely carries a hostname or a
        // customer.
        assert_eq!(db.ping_task_names(id).unwrap()[&task.to_string()], "cm");
        let other = node(&db, 1);
        assert!(
            db.ping_task_names(other).unwrap().as_object().is_some_and(|m| m.is_empty()),
            "a node the probe was never assigned to must not learn its name"
        );
    }

    #[test]
    fn ping_tasks_round_trip_with_their_node_assignments() {
        let db = db();
        let (a, b) = (node(&db, 1), node(&db, 1));
        let id = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "cf".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![a, b],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(db.ping_tasks_for(a).unwrap().len(), 1);

        // Reassigning to one node must drop the other's copy.
        db.save_ping_task(&PingTask {
            id,
            name: "cf".into(),
            target: "1.1.1.1:443".into(),
            interval: 30,
            nodes: vec![a],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(db.ping_tasks_for(b).unwrap().len(), 0);
        assert_eq!(db.ping_tasks().unwrap()[0].interval, 30);
    }

    #[test]
    fn an_auto_joining_probe_is_assigned_to_nodes_created_after_it() {
        let db = db();
        let existing = node(&db, 1);
        let probe = |auto_join| PingTask {
            id: 0,
            name: "p".into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes: vec![],
            auto_join,
            ..Default::default()
        };
        let joining = db.save_ping_task(&probe(true)).unwrap();
        db.save_ping_task(&probe(false)).unwrap();
        assert!(db.ping_tasks_for(existing).unwrap().is_empty(), "existing nodes follow the list alone");

        let added = node(&db, 1);
        let assigned: Vec<i64> =
            db.ping_tasks_for(added).unwrap().iter().map(|t| t["id"].as_i64().unwrap()).collect();
        assert_eq!(assigned, [joining]);
        assert!(db.ping_tasks().unwrap()[0].auto_join);

        // A new node takes every auto-joining probe at once, so their count is
        // held to what one agent runs.
        for _ in 1..Db::MAX_PROBES_PER_NODE {
            db.save_ping_task(&probe(true)).unwrap();
        }
        assert!(db.save_ping_task(&probe(true)).is_err());
        assert_eq!(db.ping_tasks().unwrap().len() as i64, Db::MAX_PROBES_PER_NODE + 1);
    }

    /// The editor's list is a snapshot, while `create_node` assigns auto-joining
    /// probes whenever a node registers.
    #[test]
    fn an_edit_applies_only_the_assignments_it_changed() {
        let db = db();
        let (a, b) = (node(&db, 1), node(&db, 1));
        let save = |id, nodes: Vec<i64>, base: Vec<i64>| {
            db.save_ping_task(&PingTask {
                id,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
                auto_join: true,
                base: Some(base),
            })
        };
        let assigned = |id| {
            let mut nodes = db.ping_tasks().unwrap().into_iter().find(|t| t.id == id).unwrap().nodes;
            nodes.sort_unstable();
            nodes
        };
        let id = save(0, vec![a], vec![]).unwrap();
        let joined = node(&db, 1);

        // Opened before `joined` existed, so it is in neither list and stays.
        save(id, vec![a, b], vec![a]).unwrap();
        assert_eq!(assigned(id), [a, b, joined]);
        save(id, vec![b], vec![a, b]).unwrap();
        assert_eq!(assigned(id), [b, joined]);

        // Ticked after joining on its own: already assigned, not an error.
        save(id, vec![b, joined], vec![b]).unwrap();
        assert_eq!(assigned(id), [b, joined]);
        // OR IGNORE leaves the foreign key in force.
        assert!(save(id, vec![b, joined, 9999], vec![b, joined]).is_err(), "an id that is not a node");
        assert_eq!(assigned(id), [b, joined]);

        // A node deleted since the editor opened is in both lists and untouched.
        db.delete_node(b).unwrap();
        save(id, vec![b, joined], vec![b, joined]).unwrap();

        db.delete_ping_task(id).unwrap();
        assert!(save(id, vec![], vec![]).is_err(), "a deleted probe is not reported as saved");
        assert!(db.ping_tasks().unwrap().is_empty());
    }

    /// The node-side editor sends its ticks and what it opened with; only the
    /// difference is written.
    #[test]
    fn a_node_edit_applies_only_the_probes_it_changed() {
        let db = db();
        let (a, other) = (node(&db, 1), node(&db, 1));
        let probe = |db: &Db, nodes| {
            db.save_ping_task(&PingTask {
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
                ..Default::default()
            })
            .unwrap()
        };
        let (kept, dropped, added, elsewhere) =
            (probe(&db, vec![a]), probe(&db, vec![a, other]), probe(&db, vec![]), probe(&db, vec![]));
        // Assigned from the probe's side while this node's editor was open.
        db.save_ping_task(&PingTask {
            id: elsewhere,
            name: "p".into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes: vec![a],
            base: Some(vec![]),
            ..Default::default()
        })
        .unwrap();

        assert!(db.set_node_ping_tasks(a, &[kept, added], &[kept, dropped]).unwrap());
        let ids =
            |n| db.ping_tasks_for(n).unwrap().iter().map(|t| t["id"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(ids(a), [kept, added, elsewhere]);
        assert_eq!(ids(other), [dropped], "an assignment on another node is unchanged");

        assert!(!db.set_node_ping_tasks(a + 100, &[kept], &[]).unwrap());
        db.delete_ping_task(added).unwrap();
        assert!(db.set_node_ping_tasks(other, &[added], &[]).is_err(), "a deleted probe is refused");
        let many: Vec<i64> = (0..Db::MAX_PROBES_PER_NODE).map(|_| probe(&db, vec![])).collect();
        assert!(db.set_node_ping_tasks(other, &many, &[]).is_err(), "65 probes on one node");
        assert_eq!(ids(other), [dropped], "a refusal writes nothing");

        // Over the limit by another route: editing a different node still saves.
        for task in &many {
            db.conn()
                .execute("INSERT INTO ping_node (task_id, node_id) VALUES (?1,?2)", params![task, other])
                .unwrap();
        }
        assert!(db.set_node_ping_tasks(a, &[kept], &[kept, added]).unwrap());
    }

    /// The agent caps the probe list it will run and drops the remainder with
    /// nothing but a line in its own journal. The hub knows the total, so the hub
    /// issues the refusal; otherwise the panel lists probes that never ran and
    /// charts that stay empty, with the only record on the node.
    #[test]
    fn a_node_cannot_be_given_more_probes_than_the_agent_will_run() {
        let db = db();
        let id = node(&db, 1);
        let save = |task: i64, nodes: Vec<i64>| {
            db.save_ping_task(&PingTask {
                id: task,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
                ..Default::default()
            })
        };
        for _ in 0..Db::MAX_PROBES_PER_NODE {
            save(0, vec![id]).unwrap();
        }
        assert_eq!(db.ping_tasks_for(id).unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);

        let refused = save(0, vec![id]).expect_err("one past the cap must be refused");
        assert!(refused.to_string().contains("探测任务"), "{refused}");
        // Rolled back entirely: the probe must not survive its assignment being
        // rejected, or the panel accumulates one that never runs.
        assert_eq!(db.ping_tasks().unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);
        assert_eq!(db.ping_tasks_for(id).unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);

        // Editing an existing probe does not count as adding one.
        let first = db.ping_tasks().unwrap()[0].id;
        save(first, vec![id]).expect("an existing probe can still be edited at the cap");
    }
}
