use super::*;

/// An origin that only this PC reaches: it answers a few paths and keeps the headers of every request.
fn origin() -> (String, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let log = log.clone();
            std::thread::spawn(move || {
                let mut rd = BufReader::new(c.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if rd.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                log.lock().unwrap().push(head.clone());
                let target = head.split_whitespace().nth(1).unwrap_or("");
                let path = target.split('?').next().unwrap_or("").to_string();
                let mut w = c;
                let reply = |w: &mut TcpStream, status: &str, headers: &str, body: &[u8]| {
                    let _ = write!(
                        w,
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = w.write_all(body);
                };
                match path.as_str() {
                    "/v/master.m3u8" => reply(
                        &mut w,
                        "200 OK",
                        "Content-Type: application/vnd.apple.mpegurl\r\n",
                        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\n720/index.m3u8\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"/a/en.m3u8\"\n",
                    ),
                    "/v/720/index.m3u8" => {
                        // chunked, as a live origin answers
                        let body = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\nseg1.ts?sig=1\n";
                        let _ = write!(
                            w,
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                            10,
                            &body[..10],
                            body.len() - 10,
                            &body[10..]
                        );
                    }
                    "/v/seg.ts" if head.contains("Range: bytes=2-5") => reply(
                        &mut w,
                        "206 Partial Content",
                        "Content-Type: video/mp2t\r\nContent-Range: bytes 2-5/10\r\nAccept-Ranges: bytes\r\n",
                        b"2345",
                    ),
                    "/v/seg.ts" => reply(&mut w, "200 OK", "Content-Type: video/mp2t\r\n", b"0123456789"),
                    "/moved" => reply(&mut w, "302 Found", "Location: /v/seg.ts\r\n", b""),
                    "/d/m.mpd" => reply(
                        &mut w,
                        "200 OK",
                        "Content-Type: application/dash+xml\r\n",
                        b"<MPD><Period><SegmentTemplate media=\"seg-$Number$.m4s\"/></Period></MPD>",
                    ),
                    "/d/seg-3.m4s" => reply(&mut w, "200 OK", "", b"piece 3"),
                    _ => reply(&mut w, "404 Not Found", "", b""),
                }
            });
        }
    });
    (base, seen)
}

fn get(url: &str, range: Option<&str>) -> (u16, String, Vec<u8>) {
    let (_, host, port, path) = split_url(url).unwrap();
    let mut s = TcpStream::connect((host.as_str(), port)).unwrap();
    let range = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{range}\r\n").unwrap();
    let mut all = Vec::new();
    s.read_to_end(&mut all).unwrap();
    let at = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&all[..at]).into_owned();
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, head, all[at + 4..].to_vec())
}

fn relay() -> Relay {
    Relay::start(
        std::net::Ipv4Addr::LOCALHOST,
        std::net::Ipv4Addr::LOCALHOST,
        Arc::new(PlainHttp),
    )
    .unwrap()
}

#[test]
fn playlists_come_back_pointing_here_and_carry_the_pages_headers() {
    let (base, seen) = origin();
    let r = relay();
    let ours = format!("http://{}/", r.shared.addr);
    let cookie = vec![("Cookie".to_string(), "session=42".to_string())];
    let link = r.share(&format!("{base}/v/master.m3u8?tok=1"), &cookie);
    assert!(
        link.starts_with(&ours) && link.ends_with("/master.m3u8"),
        "{link}"
    );
    let (code, head, body) = get(&link, None);
    assert_eq!(code, 200);
    assert!(head.contains("application/vnd.apple.mpegurl"), "{head}");
    let text = String::from_utf8(body).unwrap();
    let links: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(links.len(), 1, "{text}");
    assert!(
        links[0].starts_with(&ours) && links[0].ends_with("/index.m3u8"),
        "{text}"
    );
    assert!(text.contains(&format!("URI=\"{ours}")), "{text}");
    // The variant (chunked at the origin), and its key and segment made ours too.
    let (code, _, body) = get(links[0], None);
    assert_eq!(code, 200, "{links:?} {:?}", seen.lock().unwrap());
    let text = String::from_utf8(body).unwrap();
    assert!(
        text.starts_with("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\""),
        "{text}"
    );
    assert!(text.lines().nth(2).unwrap().starts_with(&ours), "{text}");
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .all(|h| h.contains("Cookie: session=42")));
}

#[test]
fn ranges_redirects_and_whose_links_they_are() {
    let (base, seen) = origin();
    let r = relay();
    let link = r.share(&format!("{base}/moved"), &[]);
    let (code, head, body) = get(&link, Some("bytes=2-5"));
    assert_eq!(code, 206, "{head}");
    assert!(head.contains("content-range: bytes 2-5/10"), "{head}");
    assert_eq!(body, b"2345");
    assert!(seen
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .contains("Range: bytes=2-5"));
    let (code, _, body) = get(&link, None);
    assert_eq!((code, body), (200, b"0123456789".to_vec()));
    assert_eq!(
        get(&format!("http://{}/nope/x", r.shared.addr), None).0,
        404
    );
    // Another TV's: refused here.
    let other = Relay::start(
        std::net::Ipv4Addr::LOCALHOST,
        std::net::Ipv4Addr::new(192, 168, 1, 9),
        Arc::new(PlainHttp),
    )
    .unwrap();
    let theirs = other.share(&format!("{base}/v/seg.ts"), &[]);
    assert_eq!(get(&theirs, None).0, 403);
    // Gone with its cast: its port closed once it is dropped.
    let addr = r.shared.addr;
    drop(r);
    // Another test's relay may take the freed port at once, or the closing one reset the asking: either way
    // the link is no longer served there.
    let served = || -> std::io::Result<bool> {
        let mut s = TcpStream::connect(addr)?;
        let path = link.splitn(4, '/').nth(3).unwrap_or_default();
        write!(s, "GET /{path} HTTP/1.1\r\nHost: x\r\n\r\n")?;
        let mut all = Vec::new();
        s.read_to_end(&mut all)?;
        Ok(all.starts_with(b"HTTP/1.1 200"))
    };
    assert!(!served().unwrap_or(false), "{link} still taken");
}

#[test]
fn a_dash_manifest_gets_its_folder_and_the_pieces_come_through() {
    let (base, _) = origin();
    let r = relay();
    let link = r.share(&format!("{base}/d/m.mpd"), &[]);
    let (code, _, body) = get(&link, None);
    assert_eq!(code, 200);
    let text = String::from_utf8(body).unwrap();
    let folder = text
        .split("<BaseURL>")
        .nth(1)
        .and_then(|s| s.split("</BaseURL>").next())
        .unwrap()
        .to_string();
    assert!(
        folder.starts_with(&format!("http://{}/", r.shared.addr)),
        "{text}"
    );
    let (code, _, body) = get(&format!("{folder}seg-3.m4s"), None);
    assert_eq!((code, body), (200, b"piece 3".to_vec()));
    // Asked again (a live manifest): the same folder.
    let (_, _, again) = get(&link, None);
    assert!(String::from_utf8(again).unwrap().contains(&folder));
}

#[test]
fn a_relayed_cast_points_every_link_here_and_keeps_the_headers() {
    let r = relay();
    let ours = format!("http://{}/", r.shared.addr);
    let msg = json!({"t": "media", "via": "direct", "title": "Clip",
        "src": [{"url": "https://cdn.example/720.mp4", "h": 720}, {"url": "https://cdn.example/1080.mp4"}],
        "poster": "https://cdn.example/p.jpg", "headers": {"Cookie": "a=1", "Referer": "https://site.example/"},
        "subs": [{"id": "s0", "url": "https://cdn.example/en.vtt", "mime": "text/vtt"}]});
    let m = relayed(&msg, &r);
    assert_eq!(m["via"], "sender");
    assert!(
        m.get("headers").is_none(),
        "the page's cookies stay on this PC"
    );
    for u in [
        &m["src"][0]["url"],
        &m["src"][1]["url"],
        &m["poster"],
        &m["subs"][0]["url"],
    ] {
        assert!(u.as_str().unwrap().starts_with(&ours), "{m}");
    }
    assert_eq!(m["src"][0]["h"], 720);
    assert!(m["src"][1]["url"].as_str().unwrap().ends_with("/1080.mp4"));
    let kept = r
        .shared
        .items
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .unwrap();
    let Item::Link { headers, .. } = kept else {
        panic!()
    };
    assert!(headers.contains(&("Cookie".to_string(), "a=1".to_string())));
}

/// The same manifests as luchd's and the Mac's tests, so the senders agree.
#[test]
fn dash_manifests_point_back_here() {
    let folder = |dir: &str| format!("http://192.168.1.2:47810/T[{dir}]/");
    let plain = "<?xml version=\"1.0\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\"><Period><AdaptationSet><Representation id=\"0\"><SegmentTemplate initialization=\"init-$RepresentationID$.m4s\" media=\"chunk-$RepresentationID$-$Number%05d$.m4s\"/></Representation></AdaptationSet></Period></MPD>";
    let a = rewrite_mpd(plain, "https://cdn.example/v/1/clip.mpd?tok=9", folder);
    assert!(a.contains("type=\"static\"><BaseURL>http://192.168.1.2:47810/T[https://cdn.example/v/1/]/</BaseURL><Period>"), "{a}");
    assert!(
        a.contains("media=\"chunk-$RepresentationID$-$Number%05d$.m4s\""),
        "{a}"
    );
    let abs = "<MPD><BaseURL>https://media.example/a/</BaseURL><Period><AdaptationSet><BaseURL>audio/</BaseURL><SegmentTemplate media=\"https://seg.example/x/$RepresentationID$/$Number$.m4s\"/></AdaptationSet></Period></MPD>";
    let b = rewrite_mpd(abs, "https://cdn.example/m.mpd", folder);
    assert!(
        b.contains("<MPD><BaseURL>http://192.168.1.2:47810/T[https://media.example/a/]/</BaseURL>"),
        "{b}"
    );
    assert!(b.contains("<BaseURL>audio/</BaseURL>"), "{b}");
    assert!(b.contains("media=\"http://192.168.1.2:47810/T[https://seg.example/x/]/$RepresentationID$/$Number$.m4s\""), "{b}");
    assert_eq!(b.matches("<BaseURL>").count(), 2, "{b}");
    let top = rewrite_mpd(
        "<MPD><BaseURL>video/</BaseURL><Period/></MPD>",
        "https://cdn.example/d/m.mpd",
        folder,
    );
    assert_eq!(top, "<MPD><BaseURL>http://192.168.1.2:47810/T[https://cdn.example/d/video/]/</BaseURL><Period/></MPD>");
    assert!(is_dash("https://x.example/a/m.mpd?x=1", ""));
    assert!(is_dash("https://x.example/?id=1", "application/dash+xml"));
    assert!(!is_dash(
        "https://x.example/a.m3u8",
        "application/vnd.apple.mpegurl"
    ));
}

#[test]
fn links_resolve_and_split() {
    let b = "https://cdn.example/a/b/list.m3u8?x=1";
    assert_eq!(resolve(b, "seg.ts"), "https://cdn.example/a/b/seg.ts");
    assert_eq!(resolve(b, "../c/seg.ts"), "https://cdn.example/a/c/seg.ts");
    assert_eq!(resolve(b, "/root.ts"), "https://cdn.example/root.ts");
    assert_eq!(
        resolve(b, "//other.example/s.ts"),
        "https://other.example/s.ts"
    );
    assert_eq!(resolve(b, "http://x.example/y"), "http://x.example/y");
    assert_eq!(
        split_url("https://user@cdn.example:8443/a/b?c=1#f"),
        Some((true, "cdn.example".into(), 8443, "/a/b?c=1".into()))
    );
    assert_eq!(
        split_url("http://192.168.1.2?x"),
        Some((false, "192.168.1.2".into(), 80, "/?x".into()))
    );
    assert_eq!(
        split_url("http://[::1]:81/v"),
        Some((false, "::1".into(), 81, "/v".into()))
    );
    assert_eq!(split_url("ftp://x/y"), None);
}
