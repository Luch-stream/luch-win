//! Chromecasts and Google TVs announce `_googlecast._tcp` over mDNS; AirPlay devices `_airplay._tcp` and
//! `_raop._tcp`; Miracast sinks on the LAN (MS-MICE) `_display._tcp`. One question asks for all of them, the way this
//! program asks for Luch receivers (crate::mdns), and each service heard becomes a device: a Chromecast's TXT names it
//! (`id` stable, `fn` its name, `md` its model, `ca` a bit set of what it can do, 1: video out), airplay/mod.rs reads
//! an AirPlay device's, wfd/mice.rs a sink's.
//!
//! luchd follows the same types through Avahi; what it makes of each record is the same code.

use std::{collections::HashMap, net::Ipv4Addr, time::Duration};

use super::{airplay, wfd::mice, Control, Device, Kind};

pub const CAST_TYPE: &str = "_googlecast._tcp";
/// Every type asked, Luch's own first (the tray asks for them in one question).
pub const TYPES: [&str; 5] = [
    crate::mdns::LUCH,
    CAST_TYPE,
    airplay::AIRPLAY_TYPE,
    airplay::RAOP_TYPE,
    mice::SERVICE,
];
/// `ca` bit: the device shows video (speakers and speaker groups do not).
const VIDEO_OUT: u32 = 1;

/// A Chromecast from its resolved address, port and TXT; None for one without an id. One without a screen (a
/// speaker, or a speaker group: model "Google Cast Group") takes this PC's sound only.
pub fn device(address: &str, port: u16, txt: &HashMap<String, String>) -> Option<Device> {
    let id = txt.get("id").filter(|s| !s.is_empty())?;
    let ca: u32 = txt
        .get("ca")
        .and_then(|c| c.parse().ok())
        .unwrap_or(VIDEO_OUT);
    let model = txt.get("md").cloned().unwrap_or_default();
    let control = if ca & VIDEO_OUT == 0 {
        Control::CastSpeaker {
            group: model == super::live_sound::CAST_GROUP_MODEL,
        }
    } else {
        Control::Cast
    };
    Some(Device {
        id: format!("cast:{id}"),
        kind: Kind::Cast,
        name: txt
            .get("fn")
            .cloned()
            .unwrap_or_else(|| "Chromecast".into()),
        model,
        address: address.parse().ok()?,
        port,
        local: None,
        control,
    })
}

/// The device a service heard is, if it is a TV of ours to show: a Chromecast, an AirPlay device, a Miracast sink.
pub fn of(s: &crate::mdns::Service) -> Option<Device> {
    let address = s.address.to_string();
    match s.kind.as_str() {
        CAST_TYPE => device(&address, s.port, &s.txt),
        airplay::AIRPLAY_TYPE => airplay::from_airplay(&s.instance, &address, s.port, &s.txt),
        airplay::RAOP_TYPE => airplay::from_raop(&s.instance, &address, s.port, &s.txt),
        mice::SERVICE => mice::device(&s.instance, &address, s.port, &s.txt),
        _ => None,
    }
}

/// The devices among `heard`, each with our address on its network (`local_for`, the LANs' own), an AirPlay
/// device's two announcements made one.
pub fn devices(
    heard: &[crate::mdns::Service],
    local_for: impl Fn(Ipv4Addr) -> Option<Ipv4Addr>,
) -> Vec<Device> {
    let mut out: Vec<Device> = Vec::new();
    for s in heard {
        let Some(mut d) = of(s) else { continue };
        d.local = local_for(s.address).map(Into::into);
        // An AirPlay announcement without a device id is the device at its address: the one named by its MAC takes
        // it in, keeping the `_airplay._tcp` instance's name (`_raop._tcp`'s has the MAC before it).
        if d.kind == super::Kind::AirPlay {
            let by_address = |out: &[Device], id_known: bool| {
                out.iter().position(|o| {
                    o.kind == super::Kind::AirPlay
                        && o.address == d.address
                        && airplay::at(&o.id).is_some() != id_known
                })
            };
            if airplay::at(&d.id).is_some() {
                if let Some(i) = by_address(&out, true) {
                    d.id = out[i].id.clone();
                    out[i].name = d.name.clone();
                }
            } else if let Some(i) = by_address(&out, false) {
                let had = out.remove(i);
                if let (Control::AirPlay(old), Control::AirPlay(new)) =
                    (had.control, &mut d.control)
                {
                    let mut info = old;
                    info.merge(new);
                    *new = info;
                    d.port = new.way().map_or(d.port, |(_, p, _)| p);
                }
                d.name = had.name;
            }
        }
        match out.iter_mut().find(|x| x.id == d.id) {
            Some(x) => {
                if let (Control::AirPlay(had), Control::AirPlay(new)) = (&mut x.control, &d.control)
                {
                    had.merge(new);
                    x.port = had.way().map_or(x.port, |(_, p, _)| p);
                } else {
                    *x = d;
                }
            }
            None => out.push(d),
        }
    }
    out
}

/// Every TV of ours on the LANs of `locals` within `wait` (Luch receivers left to crate::mdns).
pub fn browse(locals: &[Ipv4Addr], wait: Duration) -> std::io::Result<Vec<Device>> {
    let heard = crate::mdns::browse_services(locals, &TYPES[1..], wait)?;
    Ok(devices(&heard, |ip| {
        match crate::control::local_for(ip.into(), None) {
            Some(std::net::IpAddr::V4(a)) => Some(a),
            _ => None,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_txt_record_makes_a_chromecast_and_a_speaker_and_a_group() {
        let txt = crate::tvs::txt_map(&[
            b"id=1c4f3a2b9d8e7f60a1b2c3d4e5f60718".to_vec(),
            b"cd=0A1B2C3D4E5F".to_vec(),
            b"md=Chromecast".to_vec(),
            b"fn=Living room TV".to_vec(),
            b"ca=465413".to_vec(),
            b"ve=05".to_vec(),
        ]);
        let d = device("192.168.1.41", 8009, &txt).unwrap();
        assert_eq!(d.id, "cast:1c4f3a2b9d8e7f60a1b2c3d4e5f60718");
        assert_eq!(d.name, "Living room TV");
        assert_eq!(d.model, "Chromecast");
        assert_eq!(
            (d.address.to_string().as_str(), d.port),
            ("192.168.1.41", 8009)
        );
        assert_eq!(d.control, Control::Cast);
        let mut speaker = txt.clone();
        speaker.insert("ca".into(), "199172".into()); // audio, no video bit
        speaker.insert("md".into(), "Google Nest Mini".into());
        let s = device("192.168.1.42", 8009, &speaker).unwrap();
        assert_eq!(s.control, Control::CastSpeaker { group: false });
        let mut group = speaker.clone();
        group.insert("md".into(), "Google Cast Group".into());
        group.insert("id".into(), "9a8b".into());
        let g = device("192.168.1.42", 32187, &group).unwrap();
        assert_eq!(g.control, Control::CastSpeaker { group: true });
        assert_eq!((g.id.as_str(), g.port), ("cast:9a8b", 32187));
        let mut no_id = txt;
        no_id.remove("id");
        assert!(device("192.168.1.41", 8009, &no_id).is_none());
    }

    fn service(
        instance: &str,
        kind: &str,
        port: u16,
        txt: &[&str],
        at: &str,
    ) -> crate::mdns::Service {
        crate::mdns::Service {
            instance: instance.into(),
            kind: kind.into(),
            port,
            txt: crate::tvs::txt_map(
                &txt.iter()
                    .map(|t| t.as_bytes().to_vec())
                    .collect::<Vec<_>>(),
            ),
            address: at.parse().unwrap(),
            addresses: vec![(at.parse().unwrap(), String::new())],
        }
    }

    /// What one search hears becomes the devices: a Chromecast, one AirPlay TV from its two announcements (the
    /// screen's port is the AirPlay 2 one), a Miracast sink on the LAN; each knows our address on its network.
    #[test]
    fn what_is_heard_becomes_one_device_each() {
        let heard = [
            service(
                "Chromecast-1c4f",
                CAST_TYPE,
                8009,
                &["id=1c4f", "fn=Living room TV", "md=Chromecast", "ca=4101"],
                "192.168.1.41",
            ),
            service(
                "A28CC9004060@Bedroom TV",
                airplay::RAOP_TYPE,
                7000,
                &["am=OLED65C5", "ft=0x4A7FCFD5,0x38174FDE", "et=0,4"],
                "192.168.1.50",
            ),
            service(
                "Bedroom TV",
                airplay::AIRPLAY_TYPE,
                7000,
                &[
                    "deviceid=A2:8C:C9:00:40:60",
                    "model=OLED65C5",
                    "features=0x4A7FCFD5,0x38174FDE",
                ],
                "192.168.1.50",
            ),
            service(
                "Meeting room",
                mice::SERVICE,
                7250,
                &["container_id={5F1C2E3D-0000-1000-8000-0123456789AB}"],
                "192.168.1.60",
            ),
            service("Printer", "_ipp._tcp", 631, &[], "192.168.1.70"),
        ];
        let local = |ip: Ipv4Addr| (ip.octets()[2] == 1).then_some(Ipv4Addr::new(192, 168, 1, 20));
        let d = devices(&heard, local);
        let ids: Vec<&str> = d.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "cast:1c4f",
                "airplay:a28cc9004060",
                "miracast:5f1c2e3d-0000-1000-8000-0123456789ab"
            ]
        );
        assert!(d
            .iter()
            .all(|d| d.local == Some("192.168.1.20".parse().unwrap())));
        let Control::AirPlay(info) = &d[1].control else {
            panic!()
        };
        assert!(info.ap2.is_some() && info.raop.is_some(), "{info:?}");
        assert_eq!(d[1].name, "Bedroom TV");
        assert_eq!((d[2].kind, d[2].port), (Kind::Miracast, 7250));
    }
}
