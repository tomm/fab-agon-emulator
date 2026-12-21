//! Emulation of an ESP8266 (ESP-01S) Wi-Fi module running Espressif's AT
//! firmware, for connecting to the eZ80's UART1. Wi-Fi is pretend (always
//! connected); TCP, UDP and (with the esp8266-tls feature) SSL connections
//! use the host's network.

mod at_engine;
mod net;
mod parse;

pub use at_engine::{AtEngine, StationInfo};
pub use net::{NetBackend, NetEvent, Proto, StdNetBackend};

use crate::uart::SerialLink;
use std::net::{Ipv4Addr, UdpSocket};

/// Check for network events this often (in eZ80 cycles)
const POLL_INTERVAL_CYCLES: i32 = 1024;
/// Simulated Wi-Fi latency added to network events (10ms at 18.432MHz).
/// Without it, replies from a fast host network can arrive sooner than
/// guest software that busy-waits after sending (eg ntpsync) expects.
const WIFI_LATENCY_CYCLES: u64 = 184_320;

pub struct Esp8266Link {
    engine: AtEngine<StdNetBackend>,
    cycles_since_poll: i32,
    trace: Option<Tracer>,
}

impl Esp8266Link {
    /// With `trace`, the AT conversation is logged to stderr.
    pub fn new(trace: bool) -> Self {
        let mut engine = AtEngine::new(StdNetBackend::new(), host_station_info());
        engine.set_wifi_latency(WIFI_LATENCY_CYCLES);

        Esp8266Link {
            engine,
            cycles_since_poll: 0,
            trace: if trace { Some(Tracer::default()) } else { None },
        }
    }
}

impl SerialLink for Esp8266Link {
    fn send(&mut self, byte: u8) {
        if let Some(t) = &mut self.trace {
            t.log(true, byte);
        }

        self.engine.input(byte);
    }

    fn recv(&mut self) -> Option<u8> {
        let byte = self.engine.output();
        if let (Some(t), Some(b)) = (&mut self.trace, byte) {
            t.log(false, b);
        }
        byte
    }

    fn read_clear_to_send(&mut self) -> bool {
        true
    }

    fn tick(&mut self, cycles: i32) {
        self.engine.tick(cycles);

        if let Some(t) = &mut self.trace {
            t.cycles += cycles as u64;
        }

        self.cycles_since_poll += cycles;
        if self.cycles_since_poll >= POLL_INTERVAL_CYCLES {
            self.cycles_since_poll = 0;
            self.engine.poll();
        }
    }
}

/// Report the host's own IPv4 address as the station address, so that
/// AT+CIFSR shows something plausible. Connecting a UDP socket sends nothing.
fn host_station_info() -> StationInfo {
    let mut info = StationInfo::default();

    let host_ip = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| {
            s.connect((Ipv4Addr::new(8, 8, 8, 8), 53))?;
            s.local_addr()
        })
        .ok()
        .and_then(|a| match a.ip() {
            std::net::IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
            _ => None,
        });

    if let Some(ip) = host_ip {
        let [a, b, c, _] = ip.octets();
        info.ip = ip;
        info.gateway = Ipv4Addr::new(a, b, c, 1);
    }
    info
}

/// Logs each direction of the AT conversation a line at a time.
#[derive(Default)]
struct Tracer {
    to_esp: Vec<u8>,
    from_esp: Vec<u8>,
    /// eZ80 cycles elapsed, for timestamps
    cycles: u64,
}

impl Tracer {
    fn log(&mut self, to_esp: bool, byte: u8) {
        let (buf, label) = if to_esp {
            (&mut self.to_esp, "esp8266 <-")
        } else {
            (&mut self.from_esp, "esp8266 ->")
        };

        buf.push(byte);
        if byte == b'\n' || buf.len() >= 80 || buf.as_slice() == b"> " {
            // milliseconds at the standard 18.432MHz clock
            let ms = self.cycles as f64 / 18_432.0;
            eprintln!("[{:10.3}ms] {} {}", ms, label, buf.escape_ascii());
            buf.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    fn send(e: &mut AtEngine<StdNetBackend>, line: &str) {
        for b in line.bytes() {
            e.input(b);
        }
    }

    /// Collect output until it ends with `suffix`
    fn wait_for(e: &mut AtEngine<StdNetBackend>, suffix: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut out = vec![];
        while !out.ends_with(suffix.as_bytes()) {
            assert!(
                Instant::now() < deadline,
                "timed out. got {:?}",
                out.escape_ascii().to_string()
            );
            e.poll();
            match e.output() {
                Some(b) => out.push(b),
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Concatenated payloads of the "+IPD,<len>:<data>" frames in `s`
    fn ipd_payloads(s: &str) -> String {
        let mut payloads = String::new();
        let mut rest = s;
        while let Some(start) = rest.find("+IPD,") {
            let (len, data) = rest[start + 5..].split_once(':').unwrap();
            let len: usize = len.parse().unwrap();
            payloads.push_str(&data[..len]);
            rest = &data[len..];
        }
        payloads
    }

    #[test]
    fn tcp_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 5];
            sock.read_exact(&mut buf).unwrap();
            sock.write_all(b"echo:").unwrap();
            sock.write_all(&buf).unwrap();
            // closes the connection
        });

        let mut e = AtEngine::new(StdNetBackend::new(), StationInfo::default());
        send(&mut e, "ATE0\r\n");
        wait_for(&mut e, "OK\r\n");

        send(
            &mut e,
            &format!("AT+CIPSTART=\"TCP\",\"127.0.0.1\",{}\r\n", port),
        );
        assert_eq!(wait_for(&mut e, "OK\r\n"), "CONNECT\r\n\r\nOK\r\n");

        send(&mut e, "AT+CIPSEND=5\r\n");
        wait_for(&mut e, "> ");
        send(&mut e, "hello");
        wait_for(&mut e, "SEND OK\r\n");

        let rest = wait_for(&mut e, "CLOSED\r\n");
        assert_eq!(ipd_payloads(&rest), "echo:hello");

        server.join().unwrap();
    }

    /// Needs the internet:
    /// `cargo test --features esp8266-tls -- --ignored ssl_example_com`
    #[cfg(feature = "esp8266-tls")]
    #[test]
    #[ignore]
    fn ssl_example_com() {
        let mut e = AtEngine::new(StdNetBackend::new(), StationInfo::default());
        send(&mut e, "ATE0\r\n");
        wait_for(&mut e, "OK\r\n");

        send(&mut e, "AT+CIPSTART=\"SSL\",\"example.com\",443\r\n");
        assert_eq!(wait_for(&mut e, "OK\r\n"), "CONNECT\r\n\r\nOK\r\n");

        let request = "GET / HTTP/1.0\r\nHost: example.com\r\n\r\n";
        send(&mut e, &format!("AT+CIPSEND={}\r\n", request.len()));
        wait_for(&mut e, "> ");
        send(&mut e, request);
        wait_for(&mut e, "SEND OK\r\n");

        let rest = wait_for(&mut e, "CLOSED\r\n");
        let body = ipd_payloads(&rest);
        assert!(body.starts_with("HTTP/1."), "{}", body);
        assert!(body.contains("</html>"), "{}", body);
    }

    #[test]
    fn tcp_connection_refused() {
        // find a port with nothing listening
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        let mut e = AtEngine::new(StdNetBackend::new(), StationInfo::default());
        send(&mut e, "ATE0\r\n");
        wait_for(&mut e, "OK\r\n");
        send(
            &mut e,
            &format!("AT+CIPSTART=\"TCP\",\"127.0.0.1\",{}\r\n", port),
        );
        assert_eq!(wait_for(&mut e, "CLOSED\r\n"), "\r\nERROR\r\nCLOSED\r\n");
    }

    #[test]
    fn udp_loopback() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();

        let mut e = AtEngine::new(StdNetBackend::new(), StationInfo::default());
        send(&mut e, "ATE0\r\n");
        wait_for(&mut e, "OK\r\n");
        send(
            &mut e,
            &format!("AT+CIPSTART=\"UDP\",\"127.0.0.1\",{}\r\n", port),
        );
        wait_for(&mut e, "CONNECT\r\n\r\nOK\r\n");

        send(&mut e, "AT+CIPSEND=4\r\n");
        wait_for(&mut e, "> ");
        send(&mut e, "ping");
        wait_for(&mut e, "SEND OK\r\n");

        let mut buf = [0u8; 16];
        let (n, from) = server.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"ping");
        server.send_to(b"pong", from).unwrap();
        assert_eq!(wait_for(&mut e, "pong"), "\r\n+IPD,4:pong");

        send(&mut e, "AT+CIPCLOSE\r\n");
        wait_for(&mut e, "CLOSED\r\n\r\nOK\r\n");
    }
}
