//! Built-in admin UI plus a replaceable public theme.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::answer;
use crate::auth::random_token;
use crate::{App, Shared};

// A release build takes `assets/` from the tables `build.rs` writes instead,
// compressed ahead of time; see [`packed`].
#[derive(RustEmbed)]
#[folder = "web-admin/dist"]
#[cfg_attr(packed_assets, exclude = "assets/*")]
struct AdminAssets;

#[derive(RustEmbed)]
#[folder = "target/theme/dist"]
#[cfg_attr(packed_assets, exclude = "assets/*")]
struct DefaultThemeAssets;

/// One file under a built frontend's `assets/`, as `build.rs` embeds it.
// A debug build's tables are empty, and a release build has a `Plain` entry
// only when some asset does not compress, so either variant may go unused.
#[allow(dead_code)]
enum Body {
    /// Stored as it is: gzip did not make it smaller.
    Plain(&'static [u8]),
    /// Brotli at quality 11 and gzip at level 9, each checked at build time to
    /// expand to the original.
    Packed { br: &'static [u8], gzip: &'static [u8] },
}

/// `ADMIN` and `THEME`: (path below the dist directory, body), sorted by path.
mod packed {
    use super::Body;
    include!(concat!(env!("OUT_DIR"), "/packed.rs"));
}

/// The built-in theme's thumbnail, which sits beside `theme.json` rather than
/// inside `dist/` and so is not among the assets above. The file is optional in
/// a theme package: a package without one embeds nothing here and the panel
/// shows the card without an image.
#[derive(RustEmbed)]
#[folder = "target/theme"]
#[include = "preview.png"]
struct DefaultPreview;

#[derive(Clone, Deserialize, Serialize)]
pub struct Theme {
    pub name: String,
    pub short: String,
    pub description: String,
    pub version: String,
    pub author: String,
    pub url: String,
    /// The settings form the panel draws for this theme. Passed through
    /// unparsed: a malformed field costs that one field in the panel rather than
    /// removing the whole theme from the list, and a hub predating the field
    /// ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
    #[serde(default)]
    pub selected: bool,
    /// Set only for the copy embedded in the binary. Never read from a manifest:
    /// a theme installed on disk cannot present itself as the one that cannot be
    /// deleted.
    #[serde(skip_deserializing)]
    pub builtin: bool,
    /// Whether [`preview`] has an image for it. Filled in for the panel's list
    /// only, so it lays each card out once rather than when the image arrives.
    #[serde(skip_deserializing)]
    pub preview: bool,
}

pub async fn serve(State(app): State<Shared>, headers: HeaderMap, uri: Uri) -> Response {
    let known = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok());
    let path = uri.path().trim_start_matches('/');
    respond(&app, path, uri.query(), known, &headers, &|html| stamp_icons(&app, html))
}

/// What `serve` answers for `path`. `shell` rewrites the HTML shell on its way
/// out; [`stamp_icons`] resolves each icon through here with the shell left
/// as it is, which also keeps an icon a theme lacks, answered with the shell,
/// from recursing.
fn respond(
    app: &App,
    path: &str,
    query: Option<&str>,
    known: Option<&str>,
    accept: &HeaderMap,
    shell: Shell,
) -> Response {
    if is_api_path(path) {
        return answer(StatusCode::NOT_FOUND, format!("没有这个接口：/{path}"));
    }
    // `?theme` asks past the site icon for the theme's own, which the panel
    // shows as what clearing the setting returns to.
    let setting = ICON_PATHS.iter().find(|(icon, _)| *icon == path).map(|&(_, key)| key);
    if let Some(key) = setting.filter(|_| query != Some("theme")) {
        if let Some(Ok((mime, data))) = app.db.get(key).filter(|v| !v.is_empty()).as_deref().map(site_icon) {
            return icon(path, mime, data, known);
        }
    }

    // The panel's entry is an alias for its first page, and said so here rather
    // than by the panel renaming its address once loaded: Chrome files a tab's
    // icon under the URL the page had when the icon arrived, and shows what it
    // filed the moment a navigation starts. Renamed first, the entry kept the
    // icon it last had and flashed it on every visit.
    if path == "admin" || path == "admin/" {
        let first = "/admin/nodes";
        return Redirect::to(&query.map_or(first.to_owned(), |q| format!("{first}?{q}"))).into_response();
    }
    if let Some(path) = path.strip_prefix("admin/") {
        return embedded::<AdminAssets>(
            path,
            "面板没有构建，在 web-admin/ 下运行 npm run build",
            known,
            (packed::ADMIN, accept),
            shell,
        );
    }

    let theme = app.db.get("theme").unwrap_or_default();
    if let Some(root) = external_theme(&app.themes, &theme) {
        if let Some(response) = disk(&root, path, known, shell) {
            return response;
        }
    }
    embedded::<DefaultThemeAssets>(
        path,
        "默认主题缺失，运行 scripts/theme.sh",
        known,
        (packed::THEME, accept),
        shell,
    )
}

/// Names each icon in an HTML shell after the bytes served for it -- the ETag,
/// which is their digest -- as the build already names everything under
/// `assets/`. The URL a theme writes is fixed while what it serves is not: a
/// site icon set or cleared, a theme switched or updated. Chrome keeps a tab's
/// icon by its URL and, on an ordinary navigation, shows the one it holds
/// without asking again, whatever the cache headers say; only a reload fetches
/// it anew.
fn stamp_icons(app: &App, html: Vec<u8>) -> Vec<u8> {
    let mut text = match String::from_utf8(html) {
        Ok(text) => text,
        Err(e) => return e.into_bytes(),
    };
    for path in ["favicon.svg", "admin/favicon.svg", "apple-touch-icon.png", "admin/apple-touch-icon.png"] {
        let quoted = format!("\"/{path}\"");
        if !text.contains(&quoted) {
            continue;
        }
        let served = respond(app, path, None, None, &HeaderMap::new(), &|html| html);
        let Some(etag) = served.headers().get(header::ETAG).and_then(|v| v.to_str().ok()) else { continue };
        text = text
            .replace(&quoted, &format!("\"/{path}?v={}\"", etag.trim_matches('"').get(..8).unwrap_or(etag)));
    }
    text.into_bytes()
}

/// Where the panel and the themes name their icons, plus the ones browsers ask
/// for unprompted, each with the setting that replaces it. With a site icon
/// set, all of them answer with it, so the icon follows the site across theme
/// switches. iOS takes neither SVG nor the tab icon for a bookmark or the home
/// screen, only `apple-touch-icon`, which the panel renders as a separate image.
const ICON_PATHS: &[(&str, &str)] = &[
    ("favicon.svg", "favicon"),
    ("favicon.ico", "favicon"),
    ("admin/favicon.svg", "favicon"),
    ("apple-touch-icon.png", "touch_icon"),
    ("apple-touch-icon-precomposed.png", "touch_icon"),
    ("admin/apple-touch-icon.png", "touch_icon"),
];

/// The largest of either icon. Both are stored as data URLs in the settings
/// rows and saved together through the settings route's 64 KiB body limit,
/// which their base64 forms (a third larger) fit beneath with room for the
/// rest of the form. The panel scales whatever it is given down to fit.
pub const MAX_ICON: usize = 20 * 1024;

/// Decodes the `favicon` or `touch_icon` setting, a `data:image/...;base64,` URL, into the
/// bytes and the type they actually are. The declared type is not trusted: the
/// browser takes it from the file name, and the response's type comes from the
/// bytes.
pub fn site_icon(value: &str) -> Result<(&'static str, Vec<u8>), &'static str> {
    use base64::Engine;
    const NOT_IMAGE: &str = "站点图标只支持 PNG、ICO、SVG、WebP、JPEG、GIF";
    let payload = value
        .strip_prefix("data:image/")
        .and_then(|rest| rest.split_once(";base64,"))
        .map(|(_, payload)| payload)
        .ok_or(NOT_IMAGE)?;
    let data = base64::engine::general_purpose::STANDARD.decode(payload).map_err(|_| NOT_IMAGE)?;
    if data.len() > MAX_ICON {
        return Err("站点图标不能超过 20 KiB");
    }
    let mime = match data.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0, 0, 1, 0, ..] => "image/x-icon",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ if std::str::from_utf8(&data).is_ok_and(|text| text.contains("<svg")) => "image/svg+xml",
        _ => return Err(NOT_IMAGE),
    };
    Ok((mime, data))
}

/// The site icon under the shell's caching policy: the URL stays while the
/// bytes change. An SVG opened directly is a document at the hub's origin, so
/// the sandbox keeps any script in it from running there; as an icon or `<img>`
/// it never runs scripts anyway.
fn icon(path: &str, mime: &'static str, data: Vec<u8>, known: Option<&str>) -> Response {
    let mut response = asset(path, data, known);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
    );
    response
}

fn is_api_path(path: &str) -> bool {
    path == "api" || path.starts_with("api/")
}

/// Everything a build writes under `assets/` carries a content hash, so a miss
/// there is a request for a file that no longer exists, never a route. Falling
/// back to index.html would answer a script tag with HTML, which the browser
/// rejects on MIME type. The same hashed names let `asset` mark these
/// immutable for a year; both decisions read the prefix from here.
fn is_asset(path: &str) -> bool {
    path.starts_with("assets/")
}

/// Rewrites the shell, `index.html`, on its way out; see [`stamp_icons`].
type Shell<'a> = &'a dyn Fn(Vec<u8>) -> Vec<u8>;

fn page(path: &str, data: Vec<u8>, known: Option<&str>, shell: Shell) -> Response {
    asset(path, if path == "index.html" { shell(data) } else { data }, known)
}

fn embedded<T: RustEmbed>(
    requested: &str,
    remedy: &str,
    known: Option<&str>,
    (table, accept): (&[(&str, Body)], &HeaderMap),
    shell: Shell,
) -> Response {
    let path = if requested.is_empty() { "index.html" } else { requested };
    if let Some(response) = packed(table, path, accept) {
        return response;
    }
    if let Some(file) = T::get(path) {
        return page(path, file.data.into_owned(), known, shell);
    }
    if is_asset(path) {
        return answer(StatusCode::NOT_FOUND, format!("没有这个文件：/{path}"));
    }
    match T::get("index.html") {
        Some(index) => page("index.html", index.data.into_owned(), known, shell),
        None => answer(StatusCode::NOT_FOUND, remedy),
    }
}

/// A file of `table` in the first encoding the request accepts of brotli and
/// gzip, or expanded from the gzip copy for a client accepting neither. No
/// compression happens per request, which would cost a first visit about 44 ms
/// of CPU for the five files a page loads; brotli is a further 15% smaller.
/// Browsers offer brotli over HTTPS only, so a hub reached by plain HTTP sends
/// the gzip copy. Every answer varies on `Accept-Encoding`, which a cache in
/// front must key on, the URL being the same for all three.
fn packed(table: &[(&str, Body)], path: &str, accept: &HeaderMap) -> Option<Response> {
    let index = table.binary_search_by_key(&path, |&(name, _)| name).ok()?;
    let (data, coding) = match table[index].1 {
        Body::Plain(data) => return Some(asset(path, Bytes::from_static(data), None)),
        Body::Packed { br, .. } if crate::api::accepts(accept, "br") => (Bytes::from_static(br), Some("br")),
        Body::Packed { gzip, .. } if crate::api::accepts(accept, "gzip") => {
            (Bytes::from_static(gzip), Some("gzip"))
        }
        Body::Packed { gzip, .. } => {
            let mut plain = Vec::new();
            flate2::read::GzDecoder::new(gzip).read_to_end(&mut plain).ok()?;
            (plain.into(), None)
        }
    };
    let mut response = asset(path, data, None);
    let headers = response.headers_mut();
    if let Some(coding) = coding {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
    }
    headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    Some(response)
}

fn disk(root: &Path, requested: &str, known: Option<&str>, shell: Shell) -> Option<Response> {
    let path = if requested.is_empty() { "index.html" } else { requested };
    if let Some(data) = read_inside(root, path) {
        return Some(page(path, data, known, shell));
    }
    // None rather than a 404 or the shell: an external theme lacking a hashed
    // asset or an icon defers to the built-in one, which issues the asset's
    // refusal and has an icon. The shell answering for an icon would leave the
    // tab without one.
    if is_asset(path) || ICON_PATHS.iter().any(|&(icon, _)| icon == path) {
        return None;
    }
    read_inside(root, "index.html").map(|data| page("index.html", data, known, shell))
}

/// Serves one file with the caching policy its path warrants.
///
/// Hashed names under `assets/` are immutable for a year: the browser never
/// revalidates, so an ETag there would serve no purpose.
///
/// Everything else is the SPA shell, served `no-cache` because its bytes change
/// under the same URL -- a new hub build, or the public page switched to
/// another theme. Without a validator every request would re-send the whole
/// shell, which invites a timed `s-maxage` at the CDN and makes a theme switch
/// take a minute to appear. With one, revalidation costs a 304 and the switch
/// lands on the next request.
fn asset(path: &str, data: impl Into<Bytes>, known: Option<&str>) -> Response {
    let data: Bytes = data.into();
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    if is_asset(path) {
        let cache = "public, max-age=31536000, immutable";
        return ([(header::CONTENT_TYPE, mime.as_ref()), (header::CACHE_CONTROL, cache)], data)
            .into_response();
    }
    // Half a SHA-256 of the body, and therefore a strong validator: equal
    // digests mean identical shells.
    let etag = format!("\"{}\"", &hex::encode(Sha256::digest(&data))[..32]);
    let headers = [
        (header::CONTENT_TYPE, mime.as_ref()),
        (header::CACHE_CONTROL, "no-cache"),
        (header::ETAG, etag.as_str()),
    ];
    if known == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    (headers, data).into_response()
}

/// Reads only regular files whose canonical path remains below `root`.
/// Canonicalizing both sides also rejects symlinks that point outside it.
fn read_inside(root: &Path, relative: &str) -> Option<Vec<u8>> {
    let root = root.canonicalize().ok()?;
    let file = root.join(relative).canonicalize().ok()?;
    if !file.starts_with(&root) || !file.is_file() {
        return None;
    }
    fs::read(file).ok()
}

/// Whether a short names a directory under `<themes>`, which rules out an empty
/// name and anything carrying a path separator. `default` is admitted: an
/// installed copy of the built-in theme takes that name and is served in its
/// place, leaving the embedded one as the fallback beneath it.
pub fn valid_short(short: &str) -> bool {
    !short.is_empty() && short.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn external_theme(themes: &Path, short: &str) -> Option<PathBuf> {
    // The setting is empty until a theme is chosen, and names the default one.
    let short = if short.is_empty() { "default" } else { short };
    if !valid_short(short) {
        return None;
    }
    let themes = themes.canonicalize().ok()?;
    let root = themes.join(short).canonicalize().ok()?;
    if !root.starts_with(&themes) || !root.is_dir() {
        return None;
    }
    let dist = root.join("dist").canonicalize().ok()?;
    // Checks only that the entry point exists, not its contents: this runs on
    // every request the theme serves. A symlinked entry point is still read
    // through `read_inside`, which is where directory escapes are refused.
    if !dist.starts_with(&root) || !dist.is_dir() || !dist.join("index.html").is_file() {
        return None;
    }
    Some(dist)
}

fn manifest(root: &Path, short: &str) -> Option<Theme> {
    let data = read_inside(root, "theme.json")?;
    if data.len() > 64 * 1024 {
        return None;
    }
    let theme: Theme = serde_json::from_slice(&data)
        .inspect_err(|e| {
            tracing::warn!("{short}/theme.json is not a valid manifest; the theme is left out: {e}")
        })
        .ok()?;
    (theme.short == short).then_some(theme)
}

pub fn themes(app: &App) -> std::io::Result<Vec<Theme>> {
    let built_in = Theme {
        builtin: true,
        ..serde_json::from_str(include_str!("../target/theme/theme.json"))
            .expect("the built-in theme manifest must be valid")
    };
    let mut list = vec![built_in];

    if let Ok(base) = app.themes.canonicalize() {
        for entry in fs::read_dir(&base)? {
            let Ok(entry) = entry else { continue };
            let Ok(kind) = entry.file_type() else { continue };
            let Some(short) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if !kind.is_dir() || !valid_short(&short) || external_theme(&base, &short).is_none() {
                continue;
            }
            let Ok(root) = entry.path().canonicalize() else { continue };
            if let Some(theme) = manifest(&root, &short) {
                // An installed copy of the built-in theme replaces it in the
                // list rather than appearing beside it, matching `serve`, which
                // reads the directory before the binary.
                if theme.short == "default" {
                    list[0] = theme;
                } else {
                    list.push(theme);
                }
            }
        }
    }

    let configured = app.db.get("theme").unwrap_or_default();
    let selected =
        if list.iter().any(|theme| theme.short == configured) { configured } else { "default".into() };
    for theme in &mut list {
        theme.selected = theme.short == selected;
    }
    list[1..].sort_by(|a, b| a.name.cmp(&b.name));
    Ok(list)
}

pub fn selectable(app: &App, short: &str) -> bool {
    short.is_empty()
        || short == "default"
        || themes(app).is_ok_and(|list| list.iter().any(|t| t.short == short))
}

// ---- installing a theme from an uploaded archive ----

/// Limits on what one archive may expand to. A gz stream conceals its ratio
/// behind the 32 MiB upload ceiling, so the expanded total is gated in its own
/// right rather than as a multiple of the input; the entry count and per-file
/// size bound the other two forms a decompression bomb takes.
const MAX_ENTRIES: usize = 2_000;
const MAX_FILE: u64 = 8 << 20;
const MAX_EXPANDED: u64 = 64 << 20;

/// What may follow tar's end marker, which is padding to a whole record: 10 KiB
/// by default, and a mebibyte covers any blocking factor in use. Unbounded,
/// zeros there would inflate at 1 GiB per MiB uploaded, 1.4 s of CPU each.
const MAX_PADDING: u64 = 1 << 20;

/// Every byte the gzip stream may expand to, headers included. tar reads a GNU
/// long name or pax header into memory whole, under the size the header itself
/// declares, before `unpack` sees an entry: a 397 KiB upload declaring 400 MiB
/// would have taken the hub from 10 to 414 MiB resident. 8 MiB covers the
/// headers and block padding of [`MAX_ENTRIES`] entries, one extension header
/// each, twice over.
const MAX_STREAM: u64 = MAX_EXPANDED + MAX_PADDING + (8 << 20);

/// Installs a theme from its published `theme.tar.gz`, under the name its own
/// manifest carries.
///
/// Nothing reaches `<themes>/<short>` until the archive has been fully unpacked
/// and validated. Work lands in a sibling directory whose name `valid_short`
/// rejects, so a partially written theme is invisible to both `themes()` and
/// `serve`, and publishing is a single rename: the public page is never served
/// from an incomplete directory. A theme being replaced is renamed aside rather
/// than deleted, and restored if the publish cannot complete.
///
/// `expect` names the short the caller is replacing, where one is specified: an
/// upload installs whatever it carries, an update may not.
pub fn install<R: Read>(themes: &Path, archive: R, expect: Option<&str>) -> Result<Theme> {
    let staging = themes.join(format!(".staging-{}", &random_token()[..16]));
    let installed = unpack(archive, &staging).and_then(|()| publish(themes, &staging, expect));
    if installed.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    installed
}

/// The answer to any archive that cannot be read to the end: a download cut
/// short, which is how a partial `theme.tar.gz` fails, or a gzip stream that is
/// corrupt or holds no tar.
const DAMAGED: &str = "主题包损坏或不完整（可能没下载完），重新下载 theme.tar.gz 再试";

/// The answer to an archive whose entries cannot all be written: a file and a
/// directory under one name, or a name the filesystem refuses.
const TANGLED: &str = "主题包里有同名的文件和目录，或者文件名过长，包本身有问题，请联系主题作者";

/// The answer to a file that is not gzip at all, most often the release's
/// Source code zip. Reported as [`DAMAGED`], it would direct the reader to
/// download the same wrong file again.
const NOT_GZIP: &str = "选的不是主题包：到主题仓库的 Releases 下载 theme.tar.gz，不要选 Source code";

/// The first two bytes of every gzip stream.
pub const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Tells a failure the archive caused from one of this machine's. Reading fails
/// with `UnexpectedEof` where the stream stops short and `InvalidInput` for a
/// corrupt one; a layout that cannot be written fails with the
/// second group. Anything else -- a full disk, a permission -- is this machine's
/// to fix.
fn archive_error(e: std::io::Error) -> anyhow::Error {
    use std::io::ErrorKind::*;
    let shown = match e.kind() {
        UnexpectedEof | InvalidInput | InvalidData => DAMAGED,
        NotADirectory | IsADirectory | AlreadyExists | InvalidFilename => TANGLED,
        _ => return e.into(),
    };
    anyhow::Error::from(e).context(crate::Shown(shown.into()))
}

fn unpack<R: Read>(archive: R, into: &Path) -> Result<()> {
    let mut archive = std::io::BufReader::new(archive);
    if !std::io::BufRead::fill_buf(&mut archive)?.starts_with(&GZIP_MAGIC) {
        refuse!("{NOT_GZIP}");
    }
    fs::create_dir(into)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive).take(MAX_STREAM));
    // Modes come from the packer's machine: a theme packed under umask 000
    // would otherwise leave scripts the panel runs writable by every local user.
    archive.set_mask(0o022);
    let entries = unpack_entries(&mut archive, into);
    let mut rest = archive.into_inner();
    // Read to the end, where gzip keeps its checksum. The entries stop at tar's
    // end marker, short of it, so otherwise an archive whose bytes changed in
    // transit would install as long as its headers survived.
    let mut tail = 0;
    if entries.is_ok() {
        std::io::copy(&mut (&mut rest).take(MAX_PADDING), &mut std::io::sink()).map_err(archive_error)?;
        tail = rest.read(&mut [0]).map_err(archive_error)?;
    }
    // Ahead of the entries' error: a stream cut off by the budget reads as
    // truncated, and that answer would send the reader to download it again.
    if rest.limit() == 0 {
        refuse!("主题包解压后超过 {} MiB", MAX_EXPANDED >> 20);
    }
    entries?;
    if tail != 0 {
        refuse!("主题包在 tar 结尾之后还有超过 1 MiB 的数据，包本身有问题，请联系主题作者");
    }
    Ok(())
}

fn unpack_entries<R: Read>(archive: &mut tar::Archive<R>, into: &Path) -> Result<()> {
    let mut expanded = 0u64;
    // Every directory the entries create, named or not: unpacking a file
    // creates each missing parent, so one entry 1000 levels deep writes 1000
    // directories.
    let (mut files, mut dirs) = (0, std::collections::HashSet::new());
    for (seen, entry) in archive.entries()?.enumerate() {
        // Only reading happens here, so every failure is the archive's.
        let mut entry = entry.context(crate::Shown(DAMAGED.into()))?;
        if seen >= MAX_ENTRIES {
            refuse!("主题包里的条目超过 {MAX_ENTRIES} 个");
        }
        // Only the entry types a theme consists of. A symlink, hard link or
        // device node belongs in none, and each is a route to writing where the
        // path check below cannot see.
        let kind = entry.header().entry_type();
        // Also a pax global header: metadata that writes nothing, which
        // `git archive` and GitHub's Source code archives open with. Refusing
        // it would hide the answer that names the right file to download.
        let metadata = kind.is_pax_global_extensions();
        if !kind.is_file() && !kind.is_dir() && !metadata {
            refuse!("主题包里有不支持的条目：{}", entry.path()?.display());
        }
        let size = entry.size();
        if size > MAX_FILE {
            refuse!("{} 超过单个文件 {} MiB 的上限", entry.path()?.display(), MAX_FILE >> 20);
        }
        // Subtraction, because summing two entry sizes can overflow; `size` is
        // already known to be the smaller of the two.
        if expanded > MAX_EXPANDED - size {
            refuse!("主题包解压后超过 {} MiB", MAX_EXPANDED >> 20);
        }
        expanded += size;
        if metadata {
            continue;
        }
        let path = entry.path()?.into_owned();
        // Beyond what Linux takes in one call, so unpacking would fail anyway.
        // Refused before counting, which copies the path of every parent: a
        // name tens of KiB of `a/` long would otherwise take gigabytes.
        if path.as_os_str().len() > 4096 {
            refuse!("主题包里的路径过长");
        }
        files += usize::from(kind.is_file());
        let mut dir = if kind.is_dir() { Some(path.as_path()) } else { path.parent() };
        // A directory already counted brings its parents with it.
        while let Some(d) = dir.filter(|d| d.file_name().is_some() && dirs.insert(d.to_path_buf())) {
            dir = d.parent();
        }
        if files + dirs.len() > MAX_ENTRIES {
            refuse!("主题包里的文件和目录超过 {MAX_ENTRIES} 个");
        }
        // Rejects an entry whose path escapes `into` -- absolute, `..`, or via
        // a symlinked parent -- reporting `false` rather than an error.
        if !entry.unpack_in(into).map_err(archive_error)? {
            refuse!("主题包里的路径越出了主题目录");
        }
    }
    Ok(())
}

/// Checks the unpacked directory is a theme this hub can actually serve, then
/// moves it into place under the name its manifest asks for.
fn publish(themes: &Path, staging: &Path, expect: Option<&str>) -> Result<Theme> {
    // Source code (tar.gz) is gzip'd too, and nests everything one directory
    // down, so it fails here rather than at the magic bytes.
    let Some(manifest) = read_inside(staging, "theme.json") else {
        refuse!("主题包里没有 theme.json，下载的若是 Source code，换成 Releases 里的 theme.tar.gz")
    };
    if manifest.len() > 64 * 1024 {
        refuse!("theme.json 过大");
    }
    let theme: Theme =
        serde_json::from_slice(&manifest).context(crate::Shown("theme.json 格式不对".into()))?;
    if !valid_short(&theme.short) {
        refuse!("theme.json 里的 short 不能作为目录名：{:?}", theme.short);
    }
    // An update replaces the theme it was invoked for. A package whose manifest
    // carries a different `short` would instead install a second theme, or
    // overwrite an unrelated one, while reporting success for the update.
    if let Some(expected) = expect.filter(|&expected| expected != theme.short) {
        refuse!("这个包里是主题 {:?}，不是 {expected:?}", theme.short);
    }
    // The one file `serve` requires. Without it every request falls through to
    // the built-in theme, indistinguishable from the upload having no effect.
    if !staging.join("dist").join("index.html").is_file() {
        refuse!("主题包里没有 dist/index.html");
    }

    let destination = themes.join(&theme.short);
    let replaced = themes.join(format!(".replaced-{}", &random_token()[..16]));
    let replacing = destination.exists();
    if replacing {
        fs::rename(&destination, &replaced)?;
    }
    match fs::rename(staging, &destination) {
        Ok(()) => {
            if replacing {
                let _ = fs::remove_dir_all(&replaced);
            }
            Ok(theme)
        }
        Err(e) => {
            // Restore whatever was being served.
            if replacing {
                let _ = fs::rename(&replaced, &destination);
            }
            Err(e.into())
        }
    }
}

/// The panel's thumbnail for one theme: an optional `preview.png` beside
/// `theme.json`, outside `dist/` because it is metadata rather than content the
/// theme serves.
///
/// The name is a constant rather than a manifest field, so the path never
/// originates from the archive and has nothing to escape through. The size
/// check is repeated here because a theme copied directly into the directory
/// never passed through `unpack`.
pub fn preview(themes: &Path, short: &str) -> Option<Vec<u8>> {
    if !valid_short(short) {
        return None;
    }
    let root = themes.join(short);
    if let Ok(meta) = fs::metadata(root.join(PREVIEW)) {
        return (meta.len() <= MAX_FILE).then(|| read_inside(&root, PREVIEW)).flatten();
    }
    // No directory, or one carrying no thumbnail of its own: the built-in theme
    // has its own embedded beside the assets it serves.
    (short == "default").then(|| DefaultPreview::get(PREVIEW).map(|file| file.data.into_owned())).flatten()
}

const PREVIEW: &str = "preview.png";

/// Deletes an installed theme, including an installed copy of the built-in one,
/// which leaves the embedded copy serving in its place. The embedded copy itself
/// has no directory and so cannot be targeted. Deleting the currently selected
/// theme is permitted: `serve` falls back to the built-in one from the next
/// request, the same path a broken theme already takes.
pub fn remove(themes: &Path, short: &str) -> Result<()> {
    if !valid_short(short) {
        refuse!("没有这个主题");
    }
    let base = themes.canonicalize()?;
    // Already gone, as when two panels delete the same theme.
    let Ok(root) = base.join(short).canonicalize() else { refuse!("没有这个主题") };
    // Canonical on both sides: a symlink leading out of the themes directory
    // must not be deleted through.
    if !root.starts_with(&base) || !root.is_dir() {
        refuse!("没有这个主题");
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build-time compressed asset goes out as brotli or gzip by what the
    /// request offers, and expanded for a client offering neither; each answer
    /// varies on `Accept-Encoding`.
    #[test]
    fn a_packed_asset_goes_out_in_an_encoding_the_request_accepts() {
        use std::io::Write;
        let raw = b"console.log('packed');".repeat(40);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(&raw).unwrap();
        let gzip: &'static [u8] = Box::leak(gz.finish().unwrap().into_boxed_slice());
        let table: &[(&str, Body)] = &[
            ("assets/a.js", Body::Packed { br: b"brotli bytes", gzip }),
            ("assets/b.png", Body::Plain(b"png bytes")),
        ];
        let ask = |offer: &str| {
            let mut headers = HeaderMap::new();
            if !offer.is_empty() {
                headers.insert(header::ACCEPT_ENCODING, offer.parse().unwrap());
            }
            let response = packed(table, "assets/a.js", &headers).unwrap();
            let coding =
                response.headers().get(header::CONTENT_ENCODING).map(|v| v.to_str().unwrap().to_owned());
            assert_eq!(response.headers()[header::VARY], "accept-encoding", "{offer}");
            assert_eq!(response.headers()[header::CONTENT_TYPE], "text/javascript", "{offer}");
            let body = block_on(axum::body::to_bytes(response.into_body(), usize::MAX)).unwrap();
            (coding, body.to_vec())
        };
        assert_eq!(ask("gzip, deflate, br, zstd"), (Some("br".into()), b"brotli bytes".to_vec()));
        assert_eq!(ask("gzip, deflate"), (Some("gzip".into()), gzip.to_vec()));
        assert_eq!(ask("br;q=0, x-gzip"), (Some("gzip".into()), gzip.to_vec()));
        for offer in ["", "identity", "br;q=0, gzip;q=0", "*"] {
            assert_eq!(ask(offer), (None, raw.clone()), "{offer}");
        }

        let plain = packed(table, "assets/b.png", &HeaderMap::new()).unwrap();
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        assert!(packed(table, "assets/missing.js", &HeaderMap::new()).is_none());
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(future)
    }

    #[test]
    fn theme_files_cannot_escape_their_dist_directory() {
        let tmp = crate::TempDir::new("theme-path-test");
        let base = tmp.0.clone();
        let dist = base.join("theme/dist");
        fs::create_dir_all(dist.join("assets")).unwrap();
        fs::write(dist.join("index.html"), "index").unwrap();
        fs::write(dist.join("assets/app.js"), "safe").unwrap();
        fs::write(base.join("secret"), "secret").unwrap();

        assert_eq!(read_inside(&dist, "assets/app.js").unwrap(), b"safe");
        assert!(read_inside(&dist, "../../secret").is_none());
        assert!(read_inside(&dist, "/etc/passwd").is_none());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("secret"), dist.join("assets/link")).unwrap();
            assert!(read_inside(&dist, "assets/link").is_none());
        }
    }

    /// The per-file and total ceilings hold at their exact boundary: a file of
    /// [`MAX_FILE`] and a total of [`MAX_EXPANDED`] install, one byte more does not.
    #[test]
    fn a_package_at_the_size_ceilings_installs_and_one_byte_past_does_not() {
        let tmp = crate::TempDir::new("ceilings");
        let base = tmp.0.clone();
        let manifest = r#"{"name":"x","short":"x","description":"","version":"1","author":"a","url":""}"#;
        let pack = |sizes: &[u64]| {
            let mut tar =
                tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
            // A directory entry, as `tar czf` writes one for every directory.
            let mut dir = tar::Header::new_gnu();
            dir.set_entry_type(tar::EntryType::Directory);
            dir.set_size(0);
            dir.set_mode(0o755);
            tar.append_data(&mut dir, "dist/", &[][..]).unwrap();
            let mut add = |name: &str, data: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                tar.append_data(&mut header, name, data).unwrap();
            };
            add("theme.json", manifest.as_bytes());
            add("dist/index.html", b"x");
            for (i, &size) in sizes.iter().enumerate() {
                add(&format!("dist/{i}.bin"), &vec![0; size as usize]);
            }
            tar.into_inner().unwrap().finish().unwrap()
        };
        let headroom = MAX_EXPANDED - (manifest.len() as u64 + 1);
        let refused = |sizes: &[u64]| install(&base, &pack(sizes)[..], None).is_err();
        assert!(!refused(&[MAX_FILE]));
        assert!(refused(&[MAX_FILE + 1]));
        let full = [MAX_FILE; 7].into_iter().chain([headroom - 7 * MAX_FILE]).collect::<Vec<_>>();
        assert!(!refused(&full));
        assert!(refused(&[full.as_slice(), &[1]].concat()));
    }

    /// Files count toward [`MAX_ENTRIES`] alongside the directories their
    /// paths imply, and a directory entry counts once, as a directory: a
    /// package of files each in a directory of its own, half of those
    /// directories also listed as entries the way `tar czf` writes them,
    /// installs at exactly the ceiling and is refused one past it, with the
    /// entries themselves well under it.
    #[test]
    fn files_and_the_directories_they_imply_share_one_ceiling() {
        let tmp = crate::TempDir::new("entry-ceiling");
        let base = tmp.0.clone();
        let manifest = r#"{"name":"x","short":"x","description":"","version":"1","author":"a","url":""}"#;
        // theme.json, dist/ and dist/index.html are three; `extra` adds a file
        // in dist/, and each `d{i}/f` one file and one directory.
        let counted = |extra: bool, spread: usize| 3 + usize::from(extra) + 2 * spread;
        let pack = |extra: bool, spread: usize| {
            let mut tar =
                tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
            let mut add = |name: &str, dir: bool, data: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(if dir { tar::EntryType::Directory } else { tar::EntryType::Regular });
                header.set_size(data.len() as u64);
                header.set_mode(if dir { 0o755 } else { 0o644 });
                tar.append_data(&mut header, name, data).unwrap();
            };
            add("theme.json", false, manifest.as_bytes());
            add("dist/", true, b"");
            add("dist/index.html", false, b"x");
            if extra {
                add("dist/extra", false, b"x");
            }
            for i in 0..spread {
                if i % 2 == 0 {
                    add(&format!("d{i}/"), true, b"");
                }
                add(&format!("d{i}/f"), false, b"x");
            }
            tar.into_inner().unwrap().finish().unwrap()
        };
        // Whichever parity the ceiling has, one package lands on it and one just past.
        let shape = |total: usize| {
            let extra = (total - 3) % 2 == 1;
            let spread = (total - 3 - usize::from(extra)) / 2;
            assert_eq!(counted(extra, spread), total);
            (extra, spread)
        };
        let (extra, spread) = shape(MAX_ENTRIES);
        if let Err(e) = install(&base, &pack(extra, spread)[..], None) {
            panic!("exactly the ceiling was refused: {e:#}");
        }
        let (extra, spread) = shape(MAX_ENTRIES + 1);
        let Err(e) = install(&base, &pack(extra, spread)[..], None) else {
            panic!("one past the ceiling installed");
        };
        assert_eq!(
            e.downcast_ref::<crate::Shown>().map(|s| s.0.as_str()),
            Some(format!("主题包里的文件和目录超过 {MAX_ENTRIES} 个").as_str()),
            "{e:#}"
        );
    }

    /// Everything an uploaded archive must satisfy before replacing a theme
    /// currently being served.
    #[test]
    fn an_uploaded_theme_is_checked_before_it_replaces_the_one_in_place() {
        let tmp = crate::TempDir::new("install-test");
        let base = tmp.0.clone();
        let archive = base.join("upload.tar.gz");

        let manifest: &[u8] =
            r#"{"name":"极光","short":"aurora","description":"","version":"1","author":"a","url":""}"#
                .as_bytes();
        let pack = |files: &[(&str, &[u8])], link: Option<(&str, &str)>| {
            let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
                fs::File::create(&archive).unwrap(),
                flate2::Compression::fast(),
            ));
            for (name, data) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                // As packed under umask 000; installed, the files are 0644.
                header.set_mode(0o666);
                builder.append_data(&mut header, name, *data).unwrap();
            }
            if let Some((name, target)) = link {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o777);
                builder.append_link(&mut header, name, target).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
            fs::File::open(&archive).unwrap()
        };

        // The directory is named by the manifest, never by the uploaded file.
        let theme = install(&base, pack(&[("theme.json", manifest), ("dist/index.html", b"v1")], None), None)
            .unwrap();
        assert_eq!(theme.short, "aurora");
        assert_eq!(fs::read(base.join("aurora/dist/index.html")).unwrap(), b"v1");
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(base.join("aurora/dist/index.html")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "the packer's mode is masked");

        // The same name again: replaced wholesale, not merged.
        install(
            &base,
            pack(&[("theme.json", manifest), ("dist/index.html", b"v2"), ("dist/old.js", b"x")], None),
            None,
        )
        .unwrap();
        install(&base, pack(&[("theme.json", manifest), ("dist/index.html", b"v3")], None), None).unwrap();
        assert_eq!(fs::read(base.join("aurora/dist/index.html")).unwrap(), b"v3");
        assert!(!base.join("aurora/dist/old.js").exists(), "the replaced theme must not leave files behind");

        let deep: Vec<(String, &[u8])> =
            (0..100).map(|i| (format!("d{i}/{}f", "a/".repeat(20)), &b"x"[..])).collect();
        let deep: Vec<(&str, &[u8])> = deep.iter().map(|(n, d)| (n.as_str(), *d)).collect();
        // A file where a directory must go, a theme the hub cannot serve, a name
        // that cannot be a directory, and a symlink -- the entry type that
        // writes where the path check cannot look.
        for bad in [
            pack(&[("theme.json", manifest), ("dist", b"x"), ("dist/index.html", b"x")], None),
            pack(&[("theme.json", manifest)], None),
            pack(&[("theme.json", r#"{"name":"x","short":"../evil","description":"","version":"1","author":"a","url":""}"#.as_bytes()), ("dist/index.html", b"x")], None),
            pack(&[("theme.json", manifest), ("dist/index.html", b"x")], Some(("dist/link", "/etc/passwd"))),
            pack(&[("dist/index.html", b"x")], None),
            // 100 files, but 2100 directories implied by their paths.
            pack(
                &[&[("theme.json", manifest), ("dist/index.html", &b"x"[..])][..], &deep].concat(),
                None,
            ),
        ] {
            // A reason for the panel, never the 500 of a failure on this machine.
            let Err(e) = install(&base, bad, None) else { panic!("a bad package installed") };
            assert!(e.downcast_ref::<crate::Shown>().is_some(), "{e:#}");
        }
        // Named as such, not left to the filesystem's refusal.
        let long = format!("dist/{}", "a".repeat(5000));
        let Err(e) = install(&base, pack(&[("theme.json", manifest), (&long, b"x")], None), None) else {
            panic!("a path too long installed")
        };
        assert_eq!(
            e.downcast_ref::<crate::Shown>().map(|s| s.0.as_str()),
            Some("主题包里的路径过长"),
            "{e:#}"
        );
        // A download cut short says so, rather than quoting the decoder.
        pack(&[("theme.json", manifest), ("dist/index.html", b"v9")], None);
        let whole = fs::read(&archive).unwrap();
        let Err(e) = install(&base, &whole[..whole.len() / 2], None) else {
            panic!("half an archive installed")
        };
        assert_eq!(e.downcast_ref::<crate::Shown>().map(|s| s.0.as_str()), Some(DAMAGED), "{e:#}");
        // Cut past tar's end marker, or with one byte changed on the way: every
        // header reads, so only the gzip checksum can refuse either.
        let mut altered = whole.clone();
        let crc = altered.len() - 8;
        altered[crc] ^= 1;
        for damaged in [&whole[..whole.len() - 4], &altered[..]] {
            let Err(e) = install(&base, damaged, None) else { panic!("a damaged archive installed") };
            assert_eq!(e.downcast_ref::<crate::Shown>().map(|s| s.0.as_str()), Some(DAMAGED), "{e:#}");
        }
        // The wrong file rather than a damaged one: a zip, or the same tar
        // already decompressed. Downloading it again cannot help, so the answer
        // names the right file instead.
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&whole[..]).read_to_end(&mut plain).unwrap();
        for wrong in [&b"PK\x03\x04"[..], &plain[..]] {
            let Err(e) = install(&base, wrong, None) else { panic!("a file that is not gzip installed") };
            assert_eq!(e.downcast_ref::<crate::Shown>().map(|s| s.0.as_str()), Some(NOT_GZIP), "{e:#}");
        }
        // Source code (tar.gz): a pax global header, then the repository one
        // directory down. It reaches the missing manifest, which names the file.
        let mut source =
            tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::XGlobalHeader);
        header.set_size(6);
        header.set_mode(0o644);
        source.append_data(&mut header, "pax_global_header", &b"6 a=b\n"[..]).unwrap();
        for (name, data) in [("aurora-1/theme.json", manifest), ("aurora-1/dist/index.html", b"v9")] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            source.append_data(&mut header, name, data).unwrap();
        }
        let source = source.into_inner().unwrap().finish().unwrap();
        let Err(e) = install(&base, &source[..], None) else { panic!("a source archive installed") };
        assert!(e.to_string().contains("Source code"), "{e:#}");
        // Past the end marker, padding and nothing more.
        let mut padded = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o644);
        padded.append_data(&mut header, "theme.json", &b"{}"[..]).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &padded.into_inner().unwrap()).unwrap();
        std::io::Write::write_all(&mut gz, &vec![0; (MAX_PADDING + 1) as usize]).unwrap();
        let Err(e) = install(&base, &gz.finish().unwrap()[..], None) else {
            panic!("an oversized tail installed")
        };
        assert!(e.to_string().contains("tar 结尾之后"), "{e:#}");
        // A GNU long-name header declaring 400 MiB, which tar reads into memory
        // before any entry is seen: stopped at the stream budget.
        let mut header = [0u8; 512];
        header[..13].copy_from_slice(b"././@LongLink");
        header[124..135].copy_from_slice(format!("{:011o}", 400u64 << 20).as_bytes());
        header[148..156].fill(b' ');
        header[156] = b'L';
        header[257..265].copy_from_slice(b"ustar  \0");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        std::io::Write::write_all(&mut gz, &header).unwrap();
        std::io::Write::write_all(&mut gz, &vec![b'a'; (MAX_STREAM + 1) as usize]).unwrap();
        let Err(e) = install(&base, &gz.finish().unwrap()[..], None) else {
            panic!("a long-name bomb installed")
        };
        assert!(e.to_string().contains("解压后超过"), "{e:#}");

        // None of that affected the theme being served or left a staging
        // directory behind.
        assert_eq!(fs::read(base.join("aurora/dist/index.html")).unwrap(), b"v3");
        let left: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| name != "upload.tar.gz")
            .collect();
        assert_eq!(left, ["aurora"]);

        // An optional preview.png is carried along; a theme without one returns
        // nothing rather than erroring.
        install(
            &base,
            pack(&[("theme.json", manifest), ("dist/index.html", b"v3"), ("preview.png", b"PNG")], None),
            None,
        )
        .unwrap();
        assert_eq!(preview(&base, "aurora").unwrap(), b"PNG");
        install(&base, pack(&[("theme.json", manifest), ("dist/index.html", b"v3")], None), None).unwrap();
        assert!(preview(&base, "aurora").is_none());

        // An installed copy of the built-in theme takes its place: it is read
        // from disk down to the thumbnail, and stands in the list where the
        // embedded copy was rather than beside it.
        let built_in: &[u8] =
            r#"{"name":"默认主题","short":"default","description":"","version":"9","author":"a","url":""}"#
                .as_bytes();
        install(
            &base,
            pack(&[("theme.json", built_in), ("dist/index.html", b"d1"), ("preview.png", b"DISK")], None),
            None,
        )
        .unwrap();
        let mut app = App::for_test(crate::db::Db::open(":memory:").unwrap());
        app.themes = base.clone();
        let list = themes(&app).unwrap();
        assert_eq!(list.iter().filter(|t| t.short == "default").count(), 1);
        assert!(!list[0].builtin && list[0].version == "9" && list[0].selected);
        assert_eq!(preview(&base, "default").unwrap(), b"DISK");

        // Deleting it leaves the embedded copy serving, which no directory can
        // be made to answer for.
        remove(&base, "default").unwrap();
        assert!(themes(&app).unwrap()[0].builtin);
        assert_ne!(preview(&base, "default"), Some(b"DISK".to_vec()));

        // An update replaces the theme it targets, so a package that renamed
        // itself is refused rather than installed alongside.
        assert!(install(
            &base,
            pack(&[("theme.json", manifest), ("dist/index.html", b"v4")], None),
            Some("nebula"),
        )
        .is_err());
        assert!(!base.join("nebula").exists());
        assert_eq!(fs::read(base.join("aurora/dist/index.html")).unwrap(), b"v3");
        install(&base, pack(&[("theme.json", manifest), ("dist/index.html", b"v4")], None), Some("aurora"))
            .unwrap();
        assert_eq!(fs::read(base.join("aurora/dist/index.html")).unwrap(), b"v4");

        // Deletion is the way back out.
        remove(&base, "aurora").unwrap();
        assert!(!base.join("aurora").exists());
        assert!(remove(&base, "aurora").is_err(), "already deleted");
        assert!(remove(&base, "../etc").is_err(), "not a name a theme directory can carry");
    }

    /// The shell changes under a fixed URL -- a new build, or the public page
    /// switched to another theme -- so it revalidates. The validator keeps that
    /// from costing the whole file and makes a switch land on the next request
    /// rather than when a proxy's timer expires.
    #[test]
    fn the_spa_shell_revalidates_by_etag_and_a_hashed_asset_carries_none() {
        let etag = |r: &Response| r.headers().get(header::ETAG).map(|v| v.to_str().unwrap().to_owned());

        let first = asset("index.html", b"<html>default</html>".to_vec(), None);
        assert_eq!(first.status(), StatusCode::OK);
        let tag = etag(&first).expect("the shell must carry a validator");

        // The same shell, and the browser states which it holds: nothing to send.
        let again = asset("index.html", b"<html>default</html>".to_vec(), Some(&tag));
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);

        // A switched theme: same URL, same request header, different bytes, so
        // the tag moved with them and the response is the new shell.
        let switched = asset("index.html", b"<html>demo</html>".to_vec(), Some(&tag));
        assert_eq!(switched.status(), StatusCode::OK);
        assert_ne!(etag(&switched), Some(tag));

        // A hashed name is immutable for a year: the browser never revalidates,
        // so computing a digest for it would serve no purpose.
        let hashed = asset("assets/index-CSjcYfL9.js", b"console.log(1)".to_vec(), None);
        assert_eq!(hashed.status(), StatusCode::OK);
        assert_eq!(etag(&hashed), None);
    }

    /// The bytes decide the type, whatever the data URL declares, and anything
    /// that is not one of the image formats is refused before it is stored.
    #[test]
    fn a_site_icon_is_typed_by_its_bytes() {
        use base64::Engine;
        let url = |declared: &str, data: &[u8]| {
            format!("data:image/{declared};base64,{}", base64::engine::general_purpose::STANDARD.encode(data))
        };
        let png = b"\x89PNG\r\n\x1a\n....";
        assert_eq!(site_icon(&url("png", png)).unwrap(), ("image/png", png.to_vec()));
        assert_eq!(site_icon(&url("x-icon", b"\0\0\x01\0rest")).unwrap().0, "image/x-icon");
        assert_eq!(
            site_icon(&url("png", b"<svg xmlns='http://www.w3.org/2000/svg'/>")).unwrap().0,
            "image/svg+xml"
        );
        assert_eq!(site_icon(&url("webp", b"RIFF\0\0\0\0WEBPVP8 ")).unwrap().0, "image/webp");
        assert_eq!(site_icon(&url("png", b"\xff\xd8\xff\xe0\0\x10JFIF")).unwrap().0, "image/jpeg");
        assert_eq!(site_icon(&url("png", b"GIF89a\x01\0\x01\0")).unwrap().0, "image/gif");

        assert!(site_icon(&url("png", b"<html><script>")).is_err());
        assert!(site_icon("data:text/html;base64,PHN2Zz4=").is_err());
        assert!(site_icon("data:image/png;base64,not base64!").is_err());
        assert!(site_icon(&url("png", &[png.as_slice(), &[0; MAX_ICON]].concat())).is_err());

        let served = icon("favicon.svg", "image/png", png.to_vec(), None);
        assert_eq!(served.headers()[header::CONTENT_TYPE], "image/png");
        assert!(served.headers().contains_key(header::ETAG));
        assert!(served.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("sandbox"));
    }

    /// The shell names each icon after the bytes served for it, so a changed
    /// icon is a new URL: Chrome does not refetch a tab icon it already holds on
    /// an ordinary navigation.
    #[test]
    fn the_shell_names_each_icon_after_what_it_serves() {
        let app = App::for_test(crate::db::Db::open(":memory:").unwrap());
        let html = br#"<link rel="icon" href="/favicon.svg" /><link rel="apple-touch-icon" href="/apple-touch-icon.png" />"#;
        let shell = || String::from_utf8(stamp_icons(&app, html.to_vec())).unwrap();
        let before = shell();
        assert!(
            before.contains(r#"href="/favicon.svg?v="#)
                && before.contains(r#"href="/apple-touch-icon.png?v="#)
        );
        assert_eq!(shell(), before, "the same bytes, the same URL");

        app.db.set("favicon", "data:image/png;base64,iVBORw0KGgo=").unwrap();
        let after = shell();
        assert_ne!(after, before);
        // Only the icon that changed moves.
        let touch = |html: &str| html.split("apple-touch-icon.png").nth(1).unwrap().to_owned();
        assert_eq!(touch(&after), touch(&before));
    }

    /// A theme on disk answers the shell, its client routes and its own files,
    /// with the shell's icons stamped as anywhere else; a hashed asset or an
    /// icon it lacks comes from the built-in theme. A directory that cannot serve -- no
    /// `dist/index.html`, or a theme or `dist` leading out of where it sits --
    /// is neither listed nor served, so selecting it shows the built-in theme.
    #[test]
    fn an_external_theme_is_served_from_disk_and_defers_what_it_lacks() {
        let tmp = crate::TempDir::new("external-theme");
        let base = tmp.0.join("themes");
        let put = |path: &str, data: &[u8]| {
            let path = tmp.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        };
        let manifest_json = |short: &str| {
            format!(
                r#"{{"name":"{short}","short":"{short}","description":"","version":"1","author":"a","url":""}}"#
            )
        };
        put("themes/aurora/theme.json", manifest_json("aurora").as_bytes());
        put(
            "themes/aurora/dist/index.html",
            br#"<html>aurora<link rel="icon" href="/favicon.svg" /><link rel="apple-touch-icon" href="/apple-touch-icon.png" /></html>"#,
        );
        put("themes/aurora/dist/assets/app-1.js", br#"icon("/favicon.svg")"#);
        put("themes/aurora/dist/apple-touch-icon.png", b"aurora's own icon");
        put("themes/broken/theme.json", manifest_json("broken").as_bytes());
        put("themes/broken/dist/assets/app-1.js", b"broken");
        put("outside/escape/theme.json", manifest_json("escape").as_bytes());
        put("outside/escape/dist/index.html", b"<html>escape</html>");
        put("outside/escape/dist/assets/app-1.js", b"escape");
        put("themes/inner/theme.json", manifest_json("inner").as_bytes());
        put("outside/dist/index.html", b"<html>inner</html>");
        put("outside/dist/assets/app-1.js", b"inner");
        std::os::unix::fs::symlink(tmp.0.join("outside/escape"), base.join("escape")).unwrap();
        std::os::unix::fs::symlink(tmp.0.join("outside/dist"), base.join("inner/dist")).unwrap();

        let mut app = App::for_test(crate::db::Db::open(":memory:").unwrap());
        app.themes = base;
        let app = std::sync::Arc::new(app);
        let get = |path: &str| {
            let response = block_on(serve(State(app.clone()), HeaderMap::new(), path.parse().unwrap()));
            let status = response.status();
            let etag = response
                .headers()
                .get(header::ETAG)
                .map(|v| v.to_str().unwrap().trim_matches('"').to_owned());
            let body = block_on(axum::body::to_bytes(response.into_body(), usize::MAX)).unwrap();
            (status, String::from_utf8_lossy(&body).into_owned(), body.to_vec(), etag)
        };
        let stamp = |path: &str| format!("/{path}?v={}", &get(&format!("/{path}")).3.unwrap()[..8]);
        let built_in = get("/").1;
        let built_in_icon = get("/favicon.svg");
        // A release build serves the built-in assets from the packed table.
        let fallback = packed::THEME
            .iter()
            .map(|(name, _)| name.to_string())
            .chain(DefaultThemeAssets::iter().map(String::from))
            .find(|name| is_asset(name))
            .map(|name| format!("/{name}"))
            .expect("the built-in theme ships assets");
        let file = get(&fallback).2;

        app.db.set("theme", "aurora").unwrap();
        assert_eq!(get("/apple-touch-icon.png").1, "aurora's own icon");
        assert_eq!(get("/favicon.svg").2, built_in_icon.2, "an icon the theme lacks is the built-in one");
        for route in ["/", "/node/7"] {
            let (status, shell, ..) = get(route);
            assert_eq!(status, StatusCode::OK);
            assert!(shell.starts_with("<html>aurora"), "{route}: {shell}");
            for icon in ["favicon.svg", "apple-touch-icon.png"] {
                assert!(shell.contains(&format!(r#"href="{}""#, stamp(icon))), "{route}: {shell}");
            }
        }
        // Only the shell is rewritten.
        assert_eq!(get("/assets/app-1.js").1, r#"icon("/favicon.svg")"#);
        assert!(get(&fallback).2 == file, "{fallback} is not the built-in theme's copy");
        assert_eq!(get("/assets/index-STALE.js").0, StatusCode::NOT_FOUND);

        let listed: Vec<_> = themes(&app).unwrap().into_iter().map(|t| t.short).collect();
        assert_eq!(listed, ["default", "aurora"]);
        for unusable in ["broken", "escape", "inner"] {
            app.db.set("theme", unusable).unwrap();
            assert_eq!(get("/").1, built_in, "{unusable}");
            assert_eq!(get("/assets/app-1.js").0, StatusCode::NOT_FOUND, "{unusable}");
            assert!(themes(&app).unwrap()[0].selected, "{unusable}");
        }
    }

    /// The two guards on a theme name, applied together by the settings page:
    /// which strings may name a directory on disk, and which names the panel may
    /// switch to.
    #[test]
    fn a_theme_name_is_checked_before_it_reaches_the_disk_or_the_settings_row() {
        assert!(valid_short("aurora") && valid_short("my-theme_2"));
        // Anything that could redirect the path join.
        for bad in ["", "..", "a/b", "a\\b", "./x", "~", "a b", "th\u{e9}me"] {
            assert!(!valid_short(bad), "{bad:?} must not name a theme directory");
        }
        // `default` names a directory like any other: an installed copy of the
        // built-in theme takes it and is served in place of the embedded one.
        assert!(valid_short("default"));

        // Still selectable from the panel, along with the empty string it is
        // stored as: switching back is the only recovery from a broken external
        // theme, so it can never be refused. `selectable` therefore lists it
        // both in its own right and at the head of the list.
        let app = App::for_test(crate::db::Db::open(":memory:").unwrap());
        assert!(selectable(&app, "") && selectable(&app, "default"));
        assert!(!selectable(&app, "aurora"), "a theme that is not installed is not selectable");
    }

    /// A symlink in the themes directory that leads out of it is refused, and
    /// what it leads to survives.
    #[test]
    fn removing_a_theme_stays_inside_the_themes_directory() {
        let tmp = crate::TempDir::new("remove");
        let base = tmp.0.clone();
        let (themes, outside) = (base.join("themes"), base.join("outside"));
        fs::create_dir_all(themes.join("aurora")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, themes.join("elsewhere")).unwrap();

        assert!(remove(&themes, "elsewhere").is_err());
        assert!(outside.exists(), "the symlink's target survives");
        remove(&themes, "aurora").unwrap();
        assert!(!themes.join("aurora").exists());
    }
}
