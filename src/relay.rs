//! A link passed on through this PC (`via: sender`, PROTOCOL.md 4b), as luchd's cast.rs relays it: the TV fetches
//! from here, this PC fetches the link with the page's headers (its cookies, its Referer) and hands the bytes on as
//! they come, Range and all. An HLS playlist comes back with every link in it made one of ours, a DASH manifest with
//! its folders made ours, so the pieces come through here too. That is what lets a TV play a video only this PC can
//! reach: a private address, a VPN, a site's login.
//!
//! Every link has a random token in its path and is answered to the TV it was made for only; the server goes with the
//! cast. How this PC fetches is the caller's (`Fetch`): Windows' WinHTTP (win/http.rs), with its proxy settings and
//! certificate store, or plain HTTP (tests, and other systems).

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

/// A playlist or manifest bigger than this is not rewritten.
const MAX_PLAYLIST: usize = 4 * 1024 * 1024;
/// The answer's headers passed on from the origin.
const PASSED_BACK: [&str; 6] = [
    "content-type",
    "content-length",
    "content-range",
    "accept-ranges",
    "last-modified",
    "etag",
];

/// What the origin answered: its status, where it ended up after redirects, its headers (names in lower case) and
/// the body as it comes.
pub struct Response {
    pub status: u16,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// How this PC fetches a link: GET with these headers (the page's, and the TV's Range), redirects followed.
pub trait Fetch: Send + Sync {
    fn get(&self, url: &str, headers: &[(String, String)]) -> io::Result<Response>;
}

#[derive(Clone, Debug, PartialEq)]
enum Item {
    Link {
        url: String,
        headers: Vec<(String, String)>,
    },
    /// A folder at the origin: our link's path after the token is fetched from under `base` (a DASH manifest's
    /// pieces, whose names the player makes from templates).
    Folder {
        base: String,
        headers: Vec<(String, String)>,
    },
}

struct Shared {
    items: Mutex<HashMap<String, Item>>,
    fetch: Arc<dyn Fetch>,
    client: IpAddr,
    addr: SocketAddr,
    stop: AtomicBool,
}

/// The relay of one cast; dropped, it stops serving.
pub struct Relay {
    shared: Arc<Shared>,
    /// The thread that takes the TV's connections: it holds the port.
    accepting: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Relay {
    /// Its links go with it, and its port is closed once this returns (its thread looks every 50 ms): a TV's next
    /// request is refused, not taken by a thread on its way out.
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let Some(t) = self.accepting.take() {
            let _ = t.join();
        }
    }
}

impl Relay {
    /// Serves `client` (the TV) on a free port of `bind` (this PC's address the TV knows), either family; a global
    /// IPv6 client from any address of its /64 (PROTOCOL.md 2).
    pub fn start(
        bind: impl Into<IpAddr>,
        client: impl Into<IpAddr>,
        fetch: Arc<dyn Fetch>,
    ) -> io::Result<Relay> {
        let client = crate::addr::canonical(client.into());
        let l: TcpListener = crate::addr::listen_on(bind.into())?;
        l.set_nonblocking(true)?;
        let addr = l.local_addr()?;
        let shared = Arc::new(Shared {
            items: Mutex::new(HashMap::new()),
            fetch,
            client,
            addr,
            stop: AtomicBool::new(false),
        });
        let s = shared.clone();
        let accepting = std::thread::spawn(move || {
            while !s.stop.load(Ordering::Relaxed) {
                match l.accept() {
                    Ok((c, peer)) => {
                        let s = s.clone();
                        std::thread::spawn(move || {
                            let _ = connection(c, peer.ip(), &s);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        });
        Ok(Relay {
            shared,
            accepting: Some(accepting),
        })
    }

    /// Our link for `url`, fetched with `headers`.
    pub fn share(&self, url: &str, headers: &[(String, String)]) -> String {
        share(
            &self.shared,
            Item::Link {
                url: url.to_string(),
                headers: headers.to_vec(),
            },
            &last_segment(url),
        )
    }
}

fn share(s: &Shared, item: Item, name: &str) -> String {
    let mut items = s.items.lock().unwrap();
    // A folder keeps its token: a live manifest names the same ones every few seconds.
    let found = matches!(item, Item::Folder { .. })
        .then(|| {
            items
                .iter()
                .find(|(_, i)| **i == item)
                .map(|(t, _)| t.clone())
        })
        .flatten();
    let token = found.unwrap_or_else(|| {
        let t = crate::cast::token();
        items.insert(t.clone(), item.clone());
        t
    });
    match item {
        Item::Folder { .. } => format!("{}/{token}/", crate::addr::http_base(s.addr)),
        Item::Link { .. } => format!(
            "{}/{token}/{}",
            crate::addr::http_base(s.addr),
            encode(name)
        ),
    }
}

/// The message of a cast whose links this PC fetches (`via: sender`): every link of it (each quality, the poster,
/// the subtitles) made one of `relay`'s, the page's headers kept here, not sent to the TV.
pub fn relayed(msg: &Value, relay: &Relay) -> Value {
    let headers: Vec<(String, String)> = msg["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect();
    let mut m = msg.clone();
    if let Some(o) = m.as_object_mut() {
        o.remove("headers");
    }
    m["via"] = json!("sender");
    let ours = |v: &mut Value| {
        if let Some(u) = v.as_str().filter(|u| is_url(u)) {
            *v = json!(relay.share(u, &headers));
        }
    };
    for list in ["src", "subs"] {
        if let Some(a) = m[list].as_array_mut() {
            for e in a {
                ours(&mut e["url"]);
            }
        }
    }
    if m["poster"].is_string() {
        ours(&mut m["poster"]);
    }
    m
}

fn is_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

fn last_segment(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    match path.rsplit('/').next() {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => "x".into(),
    }
}

/// Percent-encodes what may not stand in a path segment.
fn encode(name: &str) -> String {
    name.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        502 => "Bad Gateway",
        _ => "",
    }
}

fn respond(
    w: &mut impl Write,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    w.write_all(head.as_bytes())?;
    w.write_all(body)
}

/// One request of the TV's (every answer closes the connection: players open another).
fn connection(c: TcpStream, peer: IpAddr, s: &Shared) -> io::Result<()> {
    c.set_nonblocking(false)?;
    c.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut rd = BufReader::new(c.try_clone()?);
    let mut wr = c;
    let mut first = String::new();
    rd.read_line(&mut first)?;
    let mut range = None;
    loop {
        let mut line = String::new();
        if rd.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("range") {
                range = Some(v.trim().to_string());
            }
        }
    }
    let mut parts = first.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    if !crate::addr::same_peer(peer, s.client) {
        return respond(&mut wr, 403, &[], b"");
    }
    let rest = path.trim_start_matches('/');
    let (token, under) = rest.split_once('/').unwrap_or((rest, ""));
    let item = s.items.lock().unwrap().get(token).cloned();
    let (url, headers) = match item {
        Some(_) if method != "GET" && method != "HEAD" => {
            return respond(&mut wr, 400, &[], b"");
        }
        Some(Item::Link { url, headers }) => (url, headers),
        Some(Item::Folder { base, headers }) => (format!("{base}{under}"), headers),
        None => return respond(&mut wr, 404, &[], b""),
    };
    let mut ask = headers.clone();
    if let Some(r) = range {
        ask.push(("Range".into(), r));
    }
    let mut res = match s.fetch.get(&url, &ask) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[luch-win] relay {}: {e}", host_of(&url));
            return respond(&mut wr, 502, &[], b"");
        }
    };
    let ctype = res.header("content-type").unwrap_or("").to_string();
    let head = method == "HEAD";
    if res.status < 300 && (is_playlist(&res.url, &ctype) || is_dash(&res.url, &ctype)) {
        let mut body = Vec::new();
        (&mut res.body)
            .take(MAX_PLAYLIST as u64 + 1)
            .read_to_end(&mut body)?;
        if body.len() > MAX_PLAYLIST || body.starts_with(&[0x1f, 0x8b]) {
            return respond(&mut wr, 502, &[], b"");
        }
        let text = String::from_utf8_lossy(&body);
        let (out, kind) = if is_dash(&res.url, &ctype) {
            let out = rewrite_mpd(&text, &res.url, |dir| {
                share(
                    s,
                    Item::Folder {
                        base: dir.to_string(),
                        headers: headers.clone(),
                    },
                    "",
                )
            });
            (out, "application/dash+xml")
        } else {
            let out = rewrite_playlist(&text, &res.url, |abs| {
                share(
                    s,
                    Item::Link {
                        url: abs.to_string(),
                        headers: headers.clone(),
                    },
                    &last_segment(abs),
                )
            });
            (out, "application/vnd.apple.mpegurl")
        };
        let body = if head { &b""[..] } else { out.as_bytes() };
        return respond(&mut wr, 200, &[("Content-Type", kind)], body);
    }
    let mut out = format!("HTTP/1.1 {} {}\r\n", res.status, reason(res.status));
    for h in PASSED_BACK {
        if let Some(v) = res.header(h).filter(|v| !v.contains(['\r', '\n'])) {
            out.push_str(&format!("{h}: {v}\r\n"));
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    wr.write_all(out.as_bytes())?;
    if !head {
        io::copy(&mut res.body, &mut wr)?;
    }
    Ok(())
}

fn host_of(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or("?")
}

// ---------- playlists (luchd's cast.rs, as it is) ----------

pub fn is_playlist(url: &str, ctype: &str) -> bool {
    ctype.to_ascii_lowercase().contains("mpegurl")
        || url
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .ends_with(".m3u8")
}

pub fn is_dash(url: &str, ctype: &str) -> bool {
    ctype.to_ascii_lowercase().contains("dash+xml")
        || url
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .ends_with(".mpd")
}

/// `url` cut where a folder ends: after the last "/" ahead of any template ("$Number$", filled in by the player, so
/// it must stay out of a shared folder's fixed part) or query. Returns (folder ending in "/", the rest).
fn split_folder(url: &str) -> (&str, &str) {
    let head = url.find(['$', '?']).unwrap_or(url.len());
    match url[..head].rfind('/') {
        Some(i) => url.split_at(i + 1),
        None => (url, ""),
    }
}

/// A DASH manifest at `base` with its links made ours (the Mac's Dash.swift does the same): absolute BaseURLs,
/// Locations and piece links (`media`, `initialization`, `sourceURL`, `index`) through `folder` (an origin folder →
/// our link for it, ending in "/"), a relative BaseURL at the top made absolute first, and a BaseURL of the
/// manifest's own folder added when there is none at the top. Nested relative bases follow the one above them.
pub fn rewrite_mpd(text: &str, base: &str, mut folder: impl FnMut(&str) -> String) -> String {
    let mut ours = |link: &str| {
        let abs = resolve(base, link);
        let (dir, rest) = split_folder(&abs);
        format!("{}{rest}", folder(dir))
    };
    let mut out = text.to_string();
    let period = out.find("<Period");
    let mut top_base = false;
    for tag in ["BaseURL", "Location"] {
        let mut from = 0;
        while let Some(i) = out[from..].find(&format!("<{tag}")) {
            let open = from + i;
            let Some(gt) = out[open..].find('>').map(|g| open + g) else {
                break;
            };
            let Some(close) = out[gt..].find(&format!("</{tag}>")).map(|c| gt + c) else {
                break;
            };
            let value = out[gt + 1..close].trim().to_string();
            let top = match period {
                Some(p) => open < p,
                None => true,
            };
            if tag == "BaseURL" && top {
                top_base = true;
            }
            let absolute = value.contains("://") || value.starts_with("//");
            let mut next = close;
            if !value.is_empty() && (absolute || top) {
                let new = ours(&value);
                out.replace_range(gt + 1..close, &new);
                next = gt + 1 + new.len();
            }
            from = next;
        }
    }
    for attr in ["media", "initialization", "sourceURL", "index"] {
        let pat = format!(" {attr}=\"");
        let mut from = 0;
        while let Some(i) = out[from..].find(&pat) {
            let s = from + i + pat.len();
            let Some(e) = out[s..].find('"').map(|e| s + e) else {
                break;
            };
            let value = out[s..e].to_string();
            let mut next = e + 1;
            if value.contains("://") || value.starts_with("//") {
                let new = ours(&value);
                out.replace_range(s..e, &new);
                next = s + new.len() + 1;
            }
            from = next;
        }
    }
    if !top_base {
        if let Some(gt) = out
            .find("<MPD")
            .and_then(|m| out[m..].find('>').map(|g| m + g))
        {
            let own = folder(split_folder(base).0);
            out.insert_str(gt + 1, &format!("<BaseURL>{own}</BaseURL>"));
        }
    }
    out
}

/// `rel` resolved against `base` (enough of RFC 3986 for playlists: absolute, scheme-relative, root-relative, relative).
pub fn resolve(base: &str, rel: &str) -> String {
    if rel.contains("://") {
        return rel.to_string();
    }
    let scheme = base.split("://").next().unwrap_or("https");
    if let Some(r) = rel.strip_prefix("//") {
        return format!("{scheme}://{r}");
    }
    let after = base.get(scheme.len() + 3..).unwrap_or("");
    let authority = after.split('/').next().unwrap_or("");
    if rel.starts_with('/') {
        return format!("{scheme}://{authority}{rel}");
    }
    let path = base.split(['?', '#']).next().unwrap_or(base);
    let dir = &path[..path.rfind('/').map(|i| i + 1).unwrap_or(path.len())];
    let mut out = format!("{dir}{rel}");
    // drop "./" and fold "../"
    while let Some(i) = out.find("/./") {
        out.replace_range(i..i + 3, "/");
    }
    while let Some(i) = out.find("/../") {
        let head = &out[..i];
        let cut = head
            .rfind('/')
            .filter(|&j| j > scheme.len() + 2 + authority.len())
            .unwrap_or(i);
        out.replace_range(cut..i + 3, "");
    }
    out
}

/// Every link in an HLS playlist (lines that are not tags, and `URI="..."` in tags) made absolute and passed to `map`.
pub fn rewrite_playlist(text: &str, base: &str, mut map: impl FnMut(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len() + 256);
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            out.push('\n');
            continue;
        }
        if t.starts_with('#') {
            let mut l = line.to_string();
            let mut from = 0;
            while let Some(i) = l[from..].find("URI=\"") {
                let s = from + i + 5;
                let Some(e) = l[s..].find('"').map(|e| s + e) else {
                    break;
                };
                let new = map(&resolve(base, &l[s..e]));
                l.replace_range(s..e, &new);
                from = s + new.len() + 1;
            }
            out.push_str(&l);
        } else {
            out.push_str(&map(&resolve(base, t)));
        }
        out.push('\n');
    }
    out
}

// ---------- plain HTTP ----------

/// The parts of an `http://` or `https://` link: whether it is HTTPS, the host, the port and the path with its query.
pub fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (https, rest) = match url.split_once("://")? {
        ("https", r) => (true, r),
        ("http", r) => (false, r),
        _ => return None,
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let default = if https { 443 } else { 80 };
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, p) = v6.split_once(']')?;
        (
            h.to_string(),
            p.strip_prefix(':')
                .map(|p| p.parse().ok())
                .unwrap_or(Some(default))?,
        )
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (authority.to_string(), default),
        }
    };
    if host.is_empty() {
        return None;
    }
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    Some((https, host, port, path))
}

/// Plain HTTP/1.1, redirects followed: for tests and systems without a fetcher of their own. HTTPS is refused.
pub struct PlainHttp;

impl Fetch for PlainHttp {
    fn get(&self, url: &str, headers: &[(String, String)]) -> io::Result<Response> {
        let mut url = url.to_string();
        for _ in 0..5 {
            let (https, host, port, path) = split_url(&url)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a link"))?;
            if https {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "https is fetched by Windows' WinHTTP only",
                ));
            }
            let s = TcpStream::connect((host.as_str(), port))?;
            s.set_read_timeout(Some(Duration::from_secs(15)))?;
            let mut req = format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept-Encoding: identity\r\n"
            );
            for (k, v) in headers {
                req.push_str(&format!("{k}: {v}\r\n"));
            }
            req.push_str("\r\n");
            (&s).write_all(req.as_bytes())?;
            let mut rd = BufReader::new(s);
            let mut line = String::new();
            rd.read_line(&mut line)?;
            let status: u16 = line
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse().ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no HTTP status"))?;
            let mut hs = Vec::new();
            loop {
                let mut l = String::new();
                if rd.read_line(&mut l)? == 0 || l.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = l.split_once(':') {
                    hs.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                }
            }
            let find = |n: &str| hs.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
            if (300..400).contains(&status) {
                if let Some(loc) = find("location") {
                    url = resolve(&url, &loc);
                    continue;
                }
            }
            let body: Box<dyn Read + Send> = if find("transfer-encoding")
                .is_some_and(|t| t.to_ascii_lowercase().contains("chunked"))
            {
                hs.retain(|(k, _)| k != "transfer-encoding");
                Box::new(Chunked {
                    rd,
                    left: 0,
                    done: false,
                })
            } else {
                match find("content-length").and_then(|n| n.parse::<u64>().ok()) {
                    Some(n) => Box::new(rd.take(n)),
                    None => Box::new(rd),
                }
            };
            return Ok(Response {
                status,
                url,
                headers: hs,
                body,
            });
        }
        Err(io::Error::other("too many redirects"))
    }
}

/// A chunked body, unchunked.
struct Chunked<R> {
    rd: R,
    left: u64,
    done: bool,
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.left == 0 {
            let mut line = String::new();
            self.rd.read_line(&mut line)?;
            if line.trim().is_empty() {
                line.clear();
                self.rd.read_line(&mut line)?;
            }
            let size = line.trim().split(';').next().unwrap_or("");
            self.left = u64::from_str_radix(size, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk"))?;
            if self.left == 0 {
                self.done = true;
                return Ok(0);
            }
        }
        let want = (buf.len() as u64).min(self.left) as usize;
        let n = self.rd.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests;
