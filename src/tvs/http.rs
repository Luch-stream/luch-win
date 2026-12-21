//! Just enough HTTP/1.1 for the TVs on the LAN (DLNA's descriptions and SOAP): one request on a connection of its own
//! (`Connection: close`), from this PC's address on the TV's network (`super::bind_near`), the answer read whole up
//! to a limit. luchd uses reqwest for the same; plain HTTP is all a renderer speaks, and the socket's binding is the
//! one every other socket to a TV has here.

use std::{net::IpAddr, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpSocket,
};

/// What came back: the status, the headers (names in lower case), the body (unchunked).
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// One request; `local` is the address to send it from (None: the routes choose). Fails on HTTPS, a body over `max`
/// bytes, or no answer within `wait`.
pub async fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    local: Option<IpAddr>,
    wait: Duration,
    max: usize,
) -> Result<Response, String> {
    tokio::time::timeout(wait, exchange(method, url, headers, body, local, max))
        .await
        .map_err(|_| format!("{url}: no answer in {} s", wait.as_secs()))?
}

pub async fn get(
    url: &str,
    local: Option<IpAddr>,
    wait: Duration,
    max: usize,
) -> Result<Response, String> {
    request("GET", url, &[], &[], local, wait, max).await
}

async fn exchange(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    local: Option<IpAddr>,
    max: usize,
) -> Result<Response, String> {
    let (https, host, port, path) =
        crate::relay::split_url(url).ok_or_else(|| format!("{url}: not a link"))?;
    if https {
        return Err(format!(
            "{url}: a TV on the LAN is asked over plain HTTP only"
        ));
    }
    let e = |e: std::io::Error| format!("{url}: {e}");
    let to = tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
        .await
        .map_err(e)?
        .next()
        .ok_or_else(|| format!("{url}: no address"))?;
    let sock = if to.is_ipv4() {
        TcpSocket::new_v4()
    } else {
        TcpSocket::new_v6()
    }
    .map_err(e)?;
    if let Some(l) = local.filter(|l| l.is_ipv4() == to.is_ipv4()) {
        sock.bind((l, 0).into()).map_err(e)?;
    }
    let mut s = sock.connect(to).await.map_err(e)?;
    let host_header = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.map_err(e)?;
    s.write_all(body).await.map_err(e)?;
    // Read until the answer is whole: by its length or its last chunk (a TV may keep the connection open whatever
    // we asked), or to the end of the connection when it says neither.
    let mut all = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    let r = loop {
        let n = s.read(&mut buf).await.map_err(e)?;
        if n == 0 {
            break parse(&all).ok_or_else(|| format!("{url}: not an HTTP answer"))?;
        }
        all.extend_from_slice(&buf[..n]);
        if all.len() > max + 64 * 1024 {
            return Err(format!("{url}: the answer is too long"));
        }
        if let Some(r) = whole(&all) {
            break r;
        }
    };
    if r.body.len() > max {
        return Err(format!("{url}: the answer is too long"));
    }
    Ok(r)
}

/// The answer when it is whole without the end of the connection: it has a length or chunks, and all of them.
fn whole(all: &[u8]) -> Option<Response> {
    let at = all.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&all[..at]).to_ascii_lowercase();
    let sized = head.contains("\r\ncontent-length:") || head.contains("chunked");
    if !sized && !head.starts_with("http/1.1 204") && !head.starts_with("http/1.1 304") {
        return None;
    }
    parse(all)
}

/// An answer read whole: its head, and the body by Content-Length, chunks, or the end of the connection.
pub fn parse(all: &[u8]) -> Option<Response> {
    let at = all.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&all[..at]);
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let rest = &all[at + 4..];
    let find = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    };
    let body =
        if find("transfer-encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked")) {
            // Every slice is checked: an answer read so far may stop anywhere, inside a size line, a chunk or the
            // CRLF after it (LUCH-BL: a read that ended right after a chunk's bytes panicked).
            let mut out = Vec::new();
            let mut at = 0usize;
            loop {
                let line = rest.get(at..)?;
                let end = line.windows(2).position(|w| w == b"\r\n")?;
                let size = std::str::from_utf8(&line[..end]).ok()?;
                let n = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
                at = at.checked_add(end + 2)?;
                if n == 0 {
                    break;
                }
                let data_end = at.checked_add(n)?;
                out.extend_from_slice(rest.get(at..data_end)?);
                if rest.get(data_end..data_end.checked_add(2)?)? != b"\r\n" {
                    return None;
                }
                at = data_end + 2;
            }
            out
        } else {
            match find("content-length").and_then(|n| n.parse::<usize>().ok()) {
                Some(n) => rest.get(..n)?.to_vec(),
                None => rest.to_vec(),
            }
        };
    Some(Response {
        status,
        headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_by_length_by_chunks_and_to_the_end() {
        let r =
            parse(b"HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: 3\r\n\r\nabcdef")
                .unwrap();
        assert_eq!(
            (r.status, r.header("content-type"), r.body.as_slice()),
            (200, Some("text/xml"), &b"abc"[..])
        );
        let r = parse(b"HTTP/1.1 500 X\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=1\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!((r.status, r.body.as_slice()), (500, &b"abcde"[..]));
        let r = parse(b"HTTP/1.0 200 OK\r\n\r\nall of it").unwrap();
        assert_eq!(r.text(), "all of it");
        assert!(parse(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort").is_none());
        assert!(parse(b"garbage").is_none());
    }

    /// LUCH-BL: an SSDP description read so far ended right after a chunk's bytes, before its CRLF (2781 bytes
    /// after the head, the next size line looked for at 2783): not whole yet, and no panic.
    #[test]
    fn a_chunked_answer_cut_anywhere_is_not_whole_yet() {
        let mut all =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec();
        let head = all.len();
        all.extend_from_slice(b"ad8\r\n");
        all.extend_from_slice(&[b'x'; 0xad8]);
        assert_eq!(all.len() - head, 2781);
        assert!(parse(&all).is_none());
        assert!(whole(&all).is_none());
        all.extend_from_slice(b"\r\n0\r\n\r\n");
        assert_eq!(parse(&all).unwrap().body.len(), 0xad8);
        // Cut at every byte: never a panic, and nothing parses before the last chunk's size line.
        for cut in 0..all.len() {
            let _ = whole(&all[..cut]);
            if cut > head && cut < all.len() - 2 {
                assert!(parse(&all[..cut]).is_none(), "cut at {cut}");
            }
        }
        // A chunk not followed by CRLF, and a size that would overflow.
        assert!(
            parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXY0\r\n\r\n")
                .is_none()
        );
        assert!(parse(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc\r\n0\r\n\r\n"
        )
        .is_none());
    }

    #[tokio::test]
    async fn a_post_goes_from_the_address_asked_and_comes_back() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut s, from) = l.accept().await.unwrap();
            let mut got = vec![0u8; 4096];
            let mut n = 0;
            while !String::from_utf8_lossy(&got[..n]).contains("hello") {
                n += s.read(&mut got[n..]).await.unwrap();
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            (from.ip(), String::from_utf8_lossy(&got[..n]).into_owned())
        });
        let r = request(
            "POST",
            &format!("http://127.0.0.1:{port}/ctl"),
            &[("SOAPAction", "\"x#y\"")],
            b"hello",
            Some("127.0.0.1".parse().unwrap()),
            Duration::from_secs(5),
            1024,
        )
        .await
        .unwrap();
        assert_eq!(r.text(), "ok");
        let (from, req) = srv.await.unwrap();
        assert_eq!(from.to_string(), "127.0.0.1");
        assert!(req.starts_with("POST /ctl HTTP/1.1\r\n"), "{req}");
        assert!(
            req.contains(&format!("Host: 127.0.0.1:{port}\r\n"))
                && req.contains("Content-Length: 5\r\n")
        );
        assert!(req.contains("SOAPAction: \"x#y\"\r\n"));
        assert!(
            get("https://example.com/", None, Duration::from_secs(1), 10)
                .await
                .is_err()
        );
    }
}
