//! What a person has of a TV to add it by: the link of the QR code its Luch shows (PROTOCOL.md 1e,
//! `luch://connect?host=<address>&port=<port>&id=<8 hex>&t=<token>`, an IPv6 host in brackets), or its address typed
//! (`IP`, `IP:PORT`, `[IPv6]:PORT`), as the Mac app's Card.parseLink reads them (addr::read_link, spec/addresses.json
//! `links`). Unknown parameters are ignored.

use std::net::SocketAddr;

use luch_proto::CONTROL_PORT;
use serde_json::Value;

pub const PREFIX: &str = crate::addr::LINK_PREFIX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// A link-local IPv6 host comes without a zone (it would name the receiver's interface): it is tried through each
    /// of this PC's LAN interfaces (addr::connect, addr::scoped), and the one it answers on is kept (addr::reached).
    pub to: SocketAddr,
    /// The first 8 hex digits of the receiver's id (lowercase), checked against its welcome; "" when not given.
    pub id: String,
    /// The one-time token of the QR code (8 lowercase hex digits): proof that this is the TV whose screen was seen.
    pub token: Option<String>,
    /// From a QR link, not typed as an address.
    pub qr: bool,
}

/// A receiver's link or address; None for anything else (a host name, port 0, 0.0.0.0, `::`).
pub fn parse(s: &str) -> Option<Link> {
    let l = crate::addr::read_link(s, CONTROL_PORT)?;
    Some(Link {
        to: SocketAddr::new(l.host, l.port),
        id: l.id,
        token: l.token,
        qr: l.qr,
    })
}

/// The receiver that answered at the link's address, checked against the link: an id that differs is another TV than
/// the one whose QR code was read. Ok carries a remark for the person: its token no longer taken (used already, or
/// the TV restarted), which does not stop it being added.
pub fn check(link: &Link, welcome: &Value) -> Result<Option<String>, String> {
    let name = welcome["name"].as_str().unwrap_or("TV");
    let id: String = welcome["id"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| *c != '-')
        .collect::<String>()
        .to_lowercase();
    if !link.id.is_empty() && !id.starts_with(&link.id) {
        return Err(format!(
            "{} is another receiver ({name}) than the one in the link",
            link.to
        ));
    }
    Ok(match (&link.token, welcome["token"].as_str()) {
        (Some(_), Some("ok")) | (None, _) => None,
        (Some(_), _) => Some(format!(
            "{name}: its QR code has changed since it was read (that does not matter for pairing)"
        )),
    })
}

/// The receiver of a link or address, asked who it is on its plain port (the token with it) and checked: what it
/// is, and the remark of `check`.
pub fn reach(
    text: &str,
    me: (&str, &str),
) -> Result<(crate::control::Target, Option<String>), String> {
    let link = parse(text).ok_or_else(|| format!("not a TV's link or address: {}", text.trim()))?;
    let (target, welcome) =
        crate::control::Channel::probe(link.to, None, me.0, me.1, link.token.as_deref())
            .map_err(|e| format!("{}: {e}", link.to))?;
    let remark = check(&link, &welcome)?;
    Ok((target, remark))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A receiver answering one probe hello; returns what the hello said.
    fn tv(welcome: Value) -> (SocketAddr, std::thread::JoinHandle<Value>) {
        tv_on("127.0.0.1", welcome)
    }

    fn tv_on(at: &str, welcome: Value) -> (SocketAddr, std::thread::JoinHandle<Value>) {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind((at, 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            s.write_all(luch_proto::control::line(&welcome).as_bytes())
                .unwrap();
            serde_json::from_str(&line).unwrap()
        });
        (addr, h)
    }

    #[test]
    fn reaching_a_link_sends_its_token_in_a_probe() {
        let (addr, rx) = tv(
            json!({"t": "welcome", "v": 0, "id": "0b6f1c2a-1", "name": "Den",
            "tls_port": 47804, "token": "ok"}),
        );
        let link = format!(
            "luch://connect?host={}&port={}&id=0b6f1c2a&t=0badf00d",
            crate::addr::url_host(addr.ip()),
            addr.port()
        );
        let (t, remark) = reach(&link, ("pc", "PC")).unwrap();
        assert_eq!((t.name.as_str(), t.tls_port, remark), ("Den", 47804, None));
        let hello = rx.join().unwrap();
        assert_eq!(hello["token"], "0badf00d");
        assert_eq!(hello["probe"], true);
        assert!(reach("tv.local", ("pc", "PC")).is_err());
    }

    #[test]
    fn an_ipv6_link_reaches_its_receiver() {
        let (addr, rx) = tv_on(
            "::1",
            json!({"t": "welcome", "v": 0, "id": "0b6f1c2a-1", "name": "Den", "tls_port": 47804}),
        );
        let link = format!("luch://connect?host=[::1]&port={}&t=0badf00d", addr.port());
        let (t, _) = reach(&link, ("pc", "PC")).unwrap();
        assert_eq!((t.name.as_str(), t.to), ("Den", addr));
        assert_eq!(rx.join().unwrap()["token"], "0badf00d");
    }

    #[test]
    fn ipv6_links_and_addresses() {
        let l = parse("luch://connect?host=[2001:db8::20]&port=47801&t=0badf00d").unwrap();
        assert_eq!(l.to, "[2001:db8::20]:47801".parse().unwrap());
        let zoned = parse("luch://connect?host=[fe80::1%25wlan0]").unwrap();
        assert_eq!(
            zoned.to,
            "[fe80::1]:47800".parse().unwrap(),
            "the receiver's zone is dropped"
        );
        assert_eq!(parse("[2001:db8::20]:5000").unwrap().to.port(), 5000);
        assert_eq!(parse("2001:db8::20").unwrap().to.port(), CONTROL_PORT);
        assert_eq!(
            parse("luch://connect?host=[::ffff:192.168.1.20]")
                .unwrap()
                .to,
            "192.168.1.20:47800".parse().unwrap()
        );
    }

    #[test]
    fn a_qr_link() {
        let l = parse("  luch://connect?host=192.168.1.20&port=47800&id=0B6F1C2A&t=0BADF00D&x=1\n")
            .unwrap();
        assert_eq!(l.to, "192.168.1.20:47800".parse().unwrap());
        assert_eq!(l.id, "0b6f1c2a");
        assert_eq!(l.token.as_deref(), Some("0badf00d"));
        assert!(l.qr);
        let bare = parse("luch://connect?host=10.0.0.5").unwrap();
        assert_eq!(bare.to.port(), CONTROL_PORT);
        assert_eq!((bare.id.as_str(), bare.token.as_deref()), ("", None));
        assert_eq!(
            parse("luch://connect?host=10.0.0.5&t=xyz").unwrap().token,
            None,
            "a token that is not hex is left out"
        );
    }

    #[test]
    fn an_address() {
        let l = parse("192.168.1.20").unwrap();
        assert_eq!(l.to, "192.168.1.20:47800".parse().unwrap());
        assert!(!l.qr);
        assert_eq!(parse("192.168.1.20:5000").unwrap().to.port(), 5000);
    }

    #[test]
    fn not_a_receiver() {
        for s in [
            "",
            "tv.local",
            "luch://connect?port=47800",
            "luch://connect?host=10.0.0.5&port=x",
            "luch://connect?host=10.0.0.5&port=0",
            "0.0.0.0",
            "10.0.0.5:",
            "10.0.0.5:70000",
            "https://example.com",
            "::",
            "[2001:db8::20:47801",
            "luch://connect?host=192.168.1.20&port=+5",
        ] {
            assert_eq!(parse(s), None, "{s}");
        }
    }

    #[test]
    fn the_welcome_is_checked_against_the_link() {
        let l = parse("luch://connect?host=10.0.0.5&id=0b6f1c2a&t=0badf00d").unwrap();
        let w = json!({"name": "Den", "id": "0B6F1C2A-0000-4000-8000-000000000000", "token": "ok"});
        assert_eq!(check(&l, &w), Ok(None));
        let used = json!({"name": "Den", "id": "0b6f1c2a-0000", "token": "bad"});
        assert!(check(&l, &used).unwrap().unwrap().contains("changed"));
        let other = json!({"name": "Kitchen", "id": "ffff0000-0000"});
        assert!(check(&l, &other).unwrap_err().contains("Kitchen"));
        assert_eq!(check(&parse("10.0.0.5").unwrap(), &other), Ok(None));
    }
}
