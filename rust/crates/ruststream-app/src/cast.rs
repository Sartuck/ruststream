//! Playing a link on a TV: Chromecast and FCast receivers on the local network.
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::{ExtractorLink, LinkType};
use rust_cast::channels::media::{Media, StreamType};
use rust_cast::channels::receiver::CastDeviceApp;
use rust_cast::CastDevice;
use serde_json::json;

const CHROMECAST: &str = "_googlecast._tcp.local.";
const FCAST: &str = "_fcast._tcp.local.";
const DEFAULT_RECEIVER: &str = "CC1AD845";
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastKind {
    Chromecast,
    FCast,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastTarget {
    pub name: String,
    pub kind: CastKind,
    pub address: SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastCommand {
    Pause,
    Resume,
    Stop,
}

fn err(e: impl std::fmt::Display) -> RustStreamError {
    RustStreamError::Network(format!("casting: {e}"))
}

/// Look for receivers for a few seconds. Blocks.
pub fn discover() -> Result<Vec<CastTarget>, RustStreamError> {
    let daemon = ServiceDaemon::new().map_err(err)?;
    let mut found: Vec<CastTarget> = Vec::new();
    let browsing = [
        (CastKind::Chromecast, daemon.browse(CHROMECAST).map_err(err)?),
        (CastKind::FCast, daemon.browse(FCAST).map_err(err)?),
    ];
    let end = Instant::now() + Duration::from_secs(4);
    while Instant::now() < end {
        for (kind, events) in &browsing {
            while let Ok(event) = events.recv_timeout(Duration::from_millis(100)) {
                let ServiceEvent::ServiceResolved(info) = event else { continue };
                let Some(ip) = info.get_addresses_v4().into_iter().next() else { continue };
                let plain = info.get_fullname().split("._").next().unwrap_or_default();
                let target = CastTarget {
                    name: info.get_property_val_str("fn").unwrap_or(plain).to_string(),
                    kind: *kind,
                    address: SocketAddr::new(IpAddr::V4(ip), info.get_port()),
                };
                if !found.iter().any(|t| t.address == target.address) {
                    found.push(target);
                }
            }
        }
    }
    let _ = daemon.shutdown();
    Ok(found)
}

fn mime(link: &ExtractorLink) -> &'static str {
    match link.effective_link_type() {
        LinkType::Hls => "application/x-mpegURL",
        LinkType::Dash => "application/dash+xml",
        LinkType::Video => "video/mp4",
    }
}

/// Start a link on a receiver. Blocks.
// shortcut: the receiver fetches the link itself, so a Chromecast cannot play sources that need
// headers and neither can play local files; serve them from here when that is wanted.
pub fn play(target: &CastTarget, link: &ExtractorLink, position_ms: u64) -> Result<(), RustStreamError> {
    let seconds = position_ms as f64 / 1000.0;
    match target.kind {
        CastKind::FCast => {
            let mut headers = link.headers.clone();
            if !link.referer.is_empty() {
                headers.entry("Referer".into()).or_insert_with(|| link.referer.clone());
            }
            let body = json!({ "container": mime(link), "url": link.url, "time": seconds, "speed": 1.0, "headers": headers });
            send_fcast(target.address, 1, &body.to_string())
        }
        CastKind::Chromecast => {
            let device = connect(target)?;
            let app = device.receiver.launch_app(&CastDeviceApp::Custom(DEFAULT_RECEIVER.into())).map_err(err)?;
            device.connection.connect(app.transport_id.as_str()).map_err(err)?;
            let media = Media {
                content_id: link.url.clone(),
                stream_type: StreamType::Buffered,
                content_type: mime(link).into(),
                metadata: None,
                duration: None,
            };
            let status = device
                .media
                .load(app.transport_id.as_str(), app.session_id.as_str(), &media)
                .map_err(err)?;
            if let (Some(entry), true) = (status.entries.first(), seconds > 0.0) {
                device
                    .media
                    .seek(app.transport_id.as_str(), entry.media_session_id, Some(seconds as f32), None)
                    .map_err(err)?;
            }
            Ok(())
        }
    }
}

/// Blocks.
pub fn control(target: &CastTarget, command: CastCommand) -> Result<(), RustStreamError> {
    match target.kind {
        CastKind::FCast => {
            let opcode = match command {
                CastCommand::Pause => 2,
                CastCommand::Resume => 3,
                CastCommand::Stop => 4,
            };
            send_fcast(target.address, opcode, "")
        }
        CastKind::Chromecast => {
            let device = connect(target)?;
            let status = device.receiver.get_status().map_err(err)?;
            let Some(app) = status.applications.iter().find(|a| a.app_id == DEFAULT_RECEIVER) else { return Ok(()) };
            if command == CastCommand::Stop {
                return device.receiver.stop_app(app.session_id.as_str()).map_err(err);
            }
            device.connection.connect(app.transport_id.as_str()).map_err(err)?;
            let playing = device.media.get_status(app.transport_id.as_str(), None).map_err(err)?;
            let Some(entry) = playing.entries.first() else { return Ok(()) };
            let id = entry.media_session_id;
            match command {
                CastCommand::Pause => device.media.pause(app.transport_id.as_str(), id),
                _ => device.media.play(app.transport_id.as_str(), id),
            }
            .map(|_| ())
            .map_err(err)
        }
    }
}

fn connect(target: &CastTarget) -> Result<CastDevice<'static>, RustStreamError> {
    // Two TLS backends are compiled in, and the casting library needs one marked as the default.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // The library waits for a dead address far longer than anyone would.
    TcpStream::connect_timeout(&target.address, TIMEOUT).map_err(err)?;
    // Chromecasts sign their own certificates, so there is nothing to verify against.
    let device = CastDevice::connect_without_host_verification(target.address.ip().to_string(), target.address.port())
        .map_err(err)?;
    device.connection.connect("receiver-0").map_err(err)?;
    Ok(device)
}

/// Length (little endian, counting the opcode), opcode, JSON.
fn fcast_packet(opcode: u8, body: &str) -> Vec<u8> {
    let mut packet = (body.len() as u32 + 1).to_le_bytes().to_vec();
    packet.push(opcode);
    packet.extend(body.as_bytes());
    packet
}

fn send_fcast(address: SocketAddr, opcode: u8, body: &str) -> Result<(), RustStreamError> {
    let mut conn = TcpStream::connect_timeout(&address, TIMEOUT).map_err(err)?;
    conn.write_all(&fcast_packet(opcode, body)).map_err(err)?;
    conn.shutdown(std::net::Shutdown::Write).map_err(err)?;
    // Closing with unread status messages would reset the connection and could drop the command.
    conn.set_read_timeout(Some(Duration::from_millis(500))).map_err(err)?;
    let end = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 1024];
    while Instant::now() < end && matches!(conn.read(&mut buf), Ok(n) if n > 0) {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fcast_receiver_gets_the_link_with_its_headers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target =
            CastTarget { name: "TV".into(), kind: CastKind::FCast, address: listener.local_addr().unwrap() };
        let receiver = std::thread::spawn(move || {
            let mut got = Vec::new();
            listener.accept().unwrap().0.read_to_end(&mut got).unwrap();
            got
        });
        let mut link = ExtractorLink::new("s", "n", "https://x.test/v.m3u8", true);
        link.referer = "https://x.test/".into();
        play(&target, &link, 1500).unwrap();
        let got = receiver.join().unwrap();
        assert_eq!(u32::from_le_bytes(got[..4].try_into().unwrap()) as usize, got.len() - 4);
        assert_eq!(got[4], 1);
        let body: serde_json::Value = serde_json::from_slice(&got[5..]).unwrap();
        assert_eq!((body["time"].as_f64(), body["container"].as_str()), (Some(1.5), Some("application/x-mpegURL")));
        assert_eq!(body["headers"]["Referer"], "https://x.test/");
        assert_eq!(fcast_packet(4, ""), [1, 0, 0, 0, 4]);
    }
}
