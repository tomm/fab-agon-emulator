//! ESP8266 AT command interpreter: bytes from the eZ80 in, response bytes
//! out. It does no I/O of its own; network access goes through a NetBackend.
//!
//! Responses follow Espressif's NONOS AT firmware 1.7.x, the dialect that
//! Agon network software (netman, snail, the Radiotux tools) was written for.

use super::net::{NetBackend, NetEvent, Proto};
use super::parse::{parse_command, CmdKind, Param};
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};

const MAX_LINKS: usize = 5;
const MAX_LINE_LEN: usize = 256;
const MAX_SEND_LEN: usize = 2048;
const MAX_RECVDATA_LEN: usize = 2048;

/// Stop taking network events while this much output waits for the eZ80...
const OUTPUT_HIGH_WATER: usize = 4096;
/// ...or this much passive-mode data waits for AT+CIPRECVDATA.
const PASSIVE_HIGH_WATER: usize = 16384;

/// Network events taken from the backend but not yet due for delivery.
/// When full, the backend's own queue fills and slows the remote end.
const MAX_IN_FLIGHT: usize = 32;

/// eZ80 clock cycles from AT+RST to "ready" (0.25s at 18.432MHz)
const RESET_CYCLES: i64 = 4_608_000;

const DEFAULT_SSID: &str = "FabAgonWiFi";
const FAKE_BSSID: &str = "02:fa:b0:00:00:01";

/// Cosmetic details of the emulated Wi-Fi station.
#[derive(Debug, Clone)]
pub struct StationInfo {
    pub ip: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub mac: String,
}

impl Default for StationInfo {
    fn default() -> Self {
        StationInfo {
            ip: Ipv4Addr::new(192, 168, 1, 100),
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            mac: "5c:cf:7f:a6:0e:01".to_string(),
        }
    }
}

struct Link {
    serial: u64,
    proto: Proto,
    remote: SocketAddr,
    local_port: u16,
}

enum Mode {
    Command,
    /// After AT+CIPSEND: collecting exactly `remaining` more payload bytes
    SendPayload {
        link: usize,
        remaining: usize,
        buf: Vec<u8>,
    },
    /// After AT+CIPSTART, until the backend reports the outcome
    WaitConnect {
        link: usize,
        serial: u64,
        proto: Proto,
    },
    /// After AT+CIPDOMAIN, until the backend resolves the name
    WaitDns,
    /// After AT+RST or AT+RESTORE
    Resetting {
        cycles_left: i64,
    },
}

pub struct AtEngine<B: NetBackend> {
    pub(crate) backend: B,
    station: StationInfo,
    out: VecDeque<u8>,
    line: Vec<u8>,
    line_overflow: bool,
    mode: Mode,

    echo: bool,
    mux: bool,
    passive_recv: bool,
    dinfo: bool,
    cwmode: i64,
    autoconn: bool,
    ssid: Option<String>,

    links: [Option<Link>; MAX_LINKS],
    passive_bufs: [VecDeque<u8>; MAX_LINKS],
    next_serial: u64,
    had_connection: bool,

    /// Emulated time, in eZ80 cycles
    now: u64,
    /// Delay (in eZ80 cycles) before network events reach the engine, as
    /// the Wi-Fi hop of a real module would add
    wifi_latency: u64,
    /// Network events and the time they are due
    in_flight: VecDeque<(u64, NetEvent)>,
}

impl<B: NetBackend> AtEngine<B> {
    pub fn new(backend: B, station: StationInfo) -> Self {
        AtEngine {
            backend,
            station,
            out: VecDeque::new(),
            line: vec![],
            line_overflow: false,
            mode: Mode::Command,
            echo: true,
            mux: false,
            passive_recv: false,
            dinfo: false,
            cwmode: 1,
            autoconn: true,
            ssid: Some(DEFAULT_SSID.to_string()),
            links: Default::default(),
            passive_bufs: Default::default(),
            next_serial: 0,
            had_connection: false,
            now: 0,
            wifi_latency: 0,
            in_flight: VecDeque::new(),
        }
    }

    /// Delay network events by `cycles` of emulated time.
    pub fn set_wifi_latency(&mut self, cycles: u64) {
        self.wifi_latency = cycles;
    }

    /// A byte from the eZ80.
    pub fn input(&mut self, byte: u8) {
        match &mut self.mode {
            Mode::Resetting { .. } => {}
            Mode::SendPayload {
                link,
                remaining,
                buf,
            } => {
                buf.push(byte);
                *remaining -= 1;
                if *remaining == 0 {
                    let link = *link;
                    let buf = std::mem::take(buf);
                    self.mode = Mode::Command;
                    self.finish_send(link, buf);
                }
            }
            Mode::Command => {
                if let Some(line) = self.assemble_line(byte) {
                    match line {
                        Ok(line) => self.execute(&line),
                        Err(()) => self.error(),
                    }
                }
            }
            Mode::WaitConnect { .. } | Mode::WaitDns => {
                if self.assemble_line(byte).is_some() {
                    self.push_line("busy p...");
                }
            }
        }
    }

    /// The next byte for the eZ80.
    pub fn output(&mut self) -> Option<u8> {
        self.out.pop_front()
    }

    /// Advance emulated time.
    pub fn tick(&mut self, cycles: i32) {
        self.now += cycles.max(0) as u64;

        if let Mode::Resetting { cycles_left } = &mut self.mode {
            *cycles_left -= cycles as i64;
            if *cycles_left <= 0 {
                self.mode = Mode::Command;
                self.push_str("\r\nready\r\n");
                if self.autoconn && self.ssid.is_some() {
                    self.push_line("WIFI CONNECTED");
                    self.push_line("WIFI GOT IP");
                }
            }
        }
    }

    /// Take network events from the backend, and handle those whose Wi-Fi
    /// latency has passed, as far as buffer space allows.
    pub fn poll(&mut self) {
        while self.in_flight.len() < MAX_IN_FLIGHT {
            match self.backend.poll_event() {
                Some(event) => self
                    .in_flight
                    .push_back((self.now + self.wifi_latency, event)),
                None => break,
            }
        }

        while self
            .in_flight
            .front()
            .is_some_and(|(due, _)| *due <= self.now)
        {
            let waiting = matches!(self.mode, Mode::WaitConnect { .. } | Mode::WaitDns);
            let passive_len: usize = self.passive_bufs.iter().map(|b| b.len()).sum();
            if !waiting
                && (self.out.len() >= OUTPUT_HIGH_WATER || passive_len >= PASSIVE_HIGH_WATER)
            {
                break;
            }

            let (_, event) = self.in_flight.pop_front().unwrap();
            self.handle_event(event);
        }
    }

    /// Returns a completed command line (without "AT" and CR LF), or Err for
    /// an overlong line. Like the real firmware, bytes before "AT" are ignored.
    fn assemble_line(&mut self, byte: u8) -> Option<Result<Vec<u8>, ()>> {
        if self.echo {
            self.out.push_back(byte);
        }

        match (self.line.len(), byte) {
            (0, b'A') | (1, b'T') => {
                self.line.push(byte);
                return None;
            }
            (0, _) => return None,
            (1, _) => {
                self.line.clear();
                if byte == b'A' {
                    self.line.push(byte);
                }
                return None;
            }
            _ => {}
        }

        if byte == b'\n' {
            let mut line = std::mem::take(&mut self.line);
            if std::mem::take(&mut self.line_overflow) {
                return Some(Err(()));
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Some(Ok(line.split_off(2)));
        }

        if self.line.len() < MAX_LINE_LEN {
            self.line.push(byte);
        } else {
            self.line_overflow = true;
        }
        None
    }

    fn push_str(&mut self, s: &str) {
        self.out.extend(s.as_bytes());
    }

    fn push_line(&mut self, s: &str) {
        self.push_str(s);
        self.push_str("\r\n");
    }

    fn ok(&mut self) {
        self.push_str("\r\nOK\r\n");
    }

    fn error(&mut self) {
        self.push_str("\r\nERROR\r\n");
    }

    /// "<id>," in multiple connection mode, else ""
    fn link_prefix(&self, link: usize) -> String {
        if self.mux {
            format!("{},", link)
        } else {
            String::new()
        }
    }

    fn execute(&mut self, line: &[u8]) {
        let Ok(cmd) = parse_command(line) else {
            return self.error();
        };

        let name = cmd.name.clone();
        let base = cmd.base_name().to_string();
        let empty = vec![];
        let params = match &cmd.kind {
            CmdKind::Set(p) => p,
            _ => &empty,
        };

        match (base.as_str(), &cmd.kind) {
            ("", CmdKind::Exec) => self.ok(),
            ("E0", _) => {
                self.echo = false;
                self.ok();
            }
            ("E1", _) => {
                self.echo = true;
                self.ok();
            }
            ("+RST", CmdKind::Exec) | ("+RESTORE", CmdKind::Exec) => {
                self.ok();
                self.reset();
            }
            ("+GMR", CmdKind::Exec) => {
                self.push_line("AT version:1.7.4.0(May 11 2020 19:13:04)");
                self.push_line("SDK version:3.0.4(9532ceb)");
                self.push_line("compile time:fab-agon-emulator");
                self.push_line("Bin version(Wroom 02):1.7.4");
                self.push_line("OK");
            }
            ("+UART", CmdKind::Set(_))
            | ("+CWDHCP", CmdKind::Set(_))
            | ("+CIPSTO", CmdKind::Set(_)) => self.ok(),
            ("+UART", CmdKind::Query) => self.query_reply(&name, "115200,8,1,0,0"),
            ("+CWDHCP", CmdKind::Query) => self.query_reply(&name, "3"),
            ("+CIPSTO", CmdKind::Query) => self.query_reply(&name, "180"),
            ("+CWMODE", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(m @ 1..=3) => {
                    self.cwmode = m;
                    self.ok();
                }
                _ => self.error(),
            },
            ("+CWMODE", CmdKind::Query) => self.query_reply(&name, &self.cwmode.to_string()),
            ("+CWMODE", CmdKind::Test) => self.query_reply("+CWMODE", "(1-3)"),
            ("+CWAUTOCONN", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(v @ 0..=1) => {
                    self.autoconn = v == 1;
                    self.ok();
                }
                _ => self.error(),
            },
            ("+CWAUTOCONN", CmdKind::Query) => {
                self.query_reply(&name, if self.autoconn { "1" } else { "0" })
            }
            ("+CWJAP", CmdKind::Set(_)) => self.cwjap(params),
            ("+CWJAP", CmdKind::Query) => match self.ssid.clone() {
                Some(ssid) => {
                    self.query_reply(&name, &format!("\"{}\",\"{}\",6,-45", ssid, FAKE_BSSID))
                }
                None => {
                    self.push_line("No AP");
                    self.ok();
                }
            },
            ("+CWLAP", CmdKind::Exec) | ("+CWLAP", CmdKind::Set(_)) => {
                self.push_line(&format!(
                    "+CWLAP:(3,\"{}\",-45,\"{}\",6,0,0,4,4,7,0)",
                    DEFAULT_SSID, FAKE_BSSID
                ));
                self.ok();
            }
            ("+CWQAP", CmdKind::Exec) => {
                self.ok();
                if self.ssid.take().is_some() {
                    self.close_all_links();
                    self.push_line("WIFI DISCONNECT");
                }
            }
            ("+CIFSR", CmdKind::Exec) => {
                let ip = if self.ssid.is_some() {
                    self.station.ip
                } else {
                    Ipv4Addr::UNSPECIFIED
                };
                self.push_line(&format!("+CIFSR:STAIP,\"{}\"", ip));
                self.push_line(&format!("+CIFSR:STAMAC,\"{}\"", self.station.mac));
                self.ok();
            }
            ("+CIPSTA", CmdKind::Query) => {
                let s = self.station.clone();
                self.push_line(&format!("{}:ip:\"{}\"", name, s.ip));
                self.push_line(&format!("{}:gateway:\"{}\"", name, s.gateway));
                self.push_line(&format!("{}:netmask:\"{}\"", name, s.netmask));
                self.ok();
            }
            ("+CIPSTAMAC", CmdKind::Query) => {
                let mac = self.station.mac.clone();
                self.query_reply(&name, &format!("\"{}\"", mac));
            }
            ("+CIPSTA", CmdKind::Set(_)) | ("+CIPSTAMAC", CmdKind::Set(_)) => self.ok(),
            ("+CIPMUX", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(v @ 0..=1) => {
                    if self.links.iter().any(|l| l.is_some()) {
                        self.push_line("link is builded");
                        self.error();
                    } else {
                        self.mux = v == 1;
                        self.ok();
                    }
                }
                _ => self.error(),
            },
            ("+CIPMUX", CmdKind::Query) => {
                self.query_reply(&name, if self.mux { "1" } else { "0" })
            }
            // Transparent mode (CIPMODE=1) is not emulated yet
            ("+CIPMODE", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(0) => self.ok(),
                _ => self.error(),
            },
            ("+CIPMODE", CmdKind::Query) => self.query_reply(&name, "0"),
            ("+CIPDINFO", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(v @ 0..=1) => {
                    self.dinfo = v == 1;
                    self.ok();
                }
                _ => self.error(),
            },
            ("+CIPRECVMODE", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(v @ 0..=1) => {
                    self.passive_recv = v == 1;
                    self.ok();
                }
                _ => self.error(),
            },
            ("+CIPRECVMODE", CmdKind::Query) => {
                self.query_reply(&name, if self.passive_recv { "1" } else { "0" })
            }
            ("+CIPRECVLEN", CmdKind::Query) => {
                let lens: Vec<String> = self
                    .passive_bufs
                    .iter()
                    .map(|b| b.len().to_string())
                    .collect();
                self.query_reply(&name, &lens.join(","));
            }
            ("+CIPRECVDATA", CmdKind::Set(_)) => self.ciprecvdata(params),
            ("+CIPSTART", CmdKind::Set(_)) => self.cipstart(params),
            // TLS settings (NONOS buffer size; ESP-AT 2.x certificate checking and
            // server name): accepted and ignored, as certificates are never checked
            // and the server name is the host given to AT+CIPSTART
            ("+CIPSSLSIZE", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(2048..=4096) => self.ok(),
                _ => self.error(),
            },
            ("+CIPSSLCCONF", CmdKind::Set(_)) | ("+CIPSSLCSNI", CmdKind::Set(_)) => self.ok(),
            ("+CIPSEND", CmdKind::Set(_)) => self.cipsend(params),
            ("+CIPCLOSE", CmdKind::Exec) => {
                if !self.mux && self.close_link(0) {
                    self.ok();
                } else {
                    self.error();
                }
            }
            ("+CIPCLOSE", CmdKind::Set(_)) => match int_param(params, 0) {
                Some(5) if self.mux => {
                    self.close_all_links();
                    self.ok();
                }
                Some(id @ 0..=4) if self.mux && self.close_link(id as usize) => self.ok(),
                _ => self.error(),
            },
            ("+CIPSTATUS", CmdKind::Exec) => self.cipstatus(),
            ("+CIPDOMAIN", CmdKind::Set(_)) => match params.first().and_then(|p| p.str()) {
                Some(host) if !host.is_empty() => {
                    let host = host.to_string();
                    self.backend.resolve(&host);
                    self.mode = Mode::WaitDns;
                }
                _ => self.error(),
            },
            ("+CIUPDATE", CmdKind::Exec) => {
                // Pretend the firmware is already up to date
                for i in 1..=4 {
                    self.push_line(&format!("+CIPUPDATE:{}", i));
                }
                self.ok();
            }
            _ => self.error(),
        }
    }

    fn query_reply(&mut self, name: &str, value: &str) {
        self.push_line(&format!("{}:{}", name, value));
        self.ok();
    }

    fn reset(&mut self) {
        self.close_links_silently();
        for buf in &mut self.passive_bufs {
            buf.clear();
        }
        self.line.clear();
        self.line_overflow = false;
        self.echo = true;
        self.mux = false;
        self.passive_recv = false;
        self.dinfo = false;
        self.ssid = Some(DEFAULT_SSID.to_string());
        self.mode = Mode::Resetting {
            cycles_left: RESET_CYCLES,
        };
    }

    fn cwjap(&mut self, params: &[Param]) {
        match params.first().and_then(|p| p.str()) {
            Some(ssid) if params.len() >= 2 => {
                let ssid = ssid.to_string();
                if self.ssid.is_some() {
                    self.close_all_links();
                    self.push_line("WIFI DISCONNECT");
                }
                self.ssid = Some(ssid);
                self.push_line("WIFI CONNECTED");
                self.push_line("WIFI GOT IP");
                self.ok();
            }
            _ => self.error(),
        }
    }

    /// Split off the link id parameter in multiple connection mode.
    fn link_and_params<'a>(&self, params: &'a [Param]) -> Option<(usize, &'a [Param])> {
        if self.mux {
            match int_param(params, 0) {
                Some(id @ 0..=4) => Some((id as usize, &params[1..])),
                _ => None,
            }
        } else {
            Some((0, params))
        }
    }

    fn cipstart(&mut self, params: &[Param]) {
        let Some((link, params)) = self.link_and_params(params) else {
            return self.error();
        };

        let proto = match params.first().and_then(|p| p.str()) {
            Some("TCP") => Proto::Tcp,
            Some("UDP") => Proto::Udp,
            Some("SSL") if cfg!(feature = "esp8266-tls") => Proto::Ssl,
            _ => return self.error(),
        };
        let host = match params.get(1).and_then(|p| p.str()) {
            Some(h) if !h.is_empty() => h.to_string(),
            _ => return self.error(),
        };
        let port = match int_param(params, 2) {
            Some(p @ 1..=65535) => p as u16,
            _ => return self.error(),
        };
        let local_port = match proto {
            Proto::Udp => int_param(params, 3).and_then(|p| u16::try_from(p).ok()),
            Proto::Tcp | Proto::Ssl => None,
        };

        if self.ssid.is_none() {
            self.push_line("no ip");
            return self.error();
        }
        if self.links[link].is_some() {
            self.push_line("ALREADY CONNECTED");
            return self.error();
        }

        let serial = self.next_serial;
        self.next_serial += 1;
        self.backend.connect(serial, proto, &host, port, local_port);
        self.mode = Mode::WaitConnect {
            link,
            serial,
            proto,
        };
    }

    fn cipsend(&mut self, params: &[Param]) {
        let Some((link, params)) = self.link_and_params(params) else {
            return self.error();
        };

        let len = match int_param(params, 0) {
            Some(n) if n >= 1 && n as usize <= MAX_SEND_LEN => n as usize,
            _ => return self.error(),
        };

        if self.links[link].is_none() {
            self.push_line("link is not valid");
            return self.error();
        }

        self.ok();
        self.push_str("> ");
        self.mode = Mode::SendPayload {
            link,
            remaining: len,
            buf: Vec::with_capacity(len),
        };
    }

    fn finish_send(&mut self, link: usize, data: Vec<u8>) {
        self.push_str(&format!("\r\nRecv {} bytes\r\n", data.len()));
        match &self.links[link] {
            Some(l) => {
                let serial = l.serial;
                self.backend.send(serial, data);
                self.push_str("\r\nSEND OK\r\n");
            }
            None => self.push_str("\r\nSEND FAIL\r\n"),
        }
    }

    fn ciprecvdata(&mut self, params: &[Param]) {
        let Some((link, params)) = self.link_and_params(params) else {
            return self.error();
        };

        let len = match int_param(params, 0) {
            Some(n) if n >= 1 => (n as usize).min(MAX_RECVDATA_LEN),
            _ => return self.error(),
        };

        let buf = &mut self.passive_bufs[link];
        if !buf.is_empty() {
            let n = len.min(buf.len());
            let data: Vec<u8> = buf.drain(..n).collect();
            self.push_str(&format!("+CIPRECVDATA,{}:", n));
            self.out.extend(data);
            self.ok();
        } else if self.links[link].is_some() {
            // Nothing received yet, but the connection is still open
            self.ok();
        } else {
            self.error();
        }
    }

    fn cipstatus(&mut self) {
        let status = if self.ssid.is_none() {
            5
        } else if self.links.iter().any(|l| l.is_some()) {
            3
        } else if self.had_connection {
            4
        } else {
            2
        };
        self.push_line(&format!("STATUS:{}", status));

        let lines: Vec<String> = self
            .links
            .iter()
            .enumerate()
            .filter_map(|(id, l)| {
                let l = l.as_ref()?;
                Some(format!(
                    "+CIPSTATUS:{},\"{}\",\"{}\",{},{},0",
                    id,
                    proto_name(l.proto),
                    l.remote.ip(),
                    l.remote.port(),
                    l.local_port
                ))
            })
            .collect();
        for line in lines {
            self.push_line(&line);
        }
        self.ok();
    }

    /// Close a link at the eZ80's request. Returns false if it wasn't open.
    fn close_link(&mut self, link: usize) -> bool {
        match self.links[link].take() {
            Some(l) => {
                self.backend.close(l.serial);
                self.passive_bufs[link].clear();
                self.had_connection = true;
                let prefix = self.link_prefix(link);
                self.push_line(&format!("{}CLOSED", prefix));
                true
            }
            None => false,
        }
    }

    fn close_all_links(&mut self) {
        for link in 0..MAX_LINKS {
            self.close_link(link);
        }
    }

    fn close_links_silently(&mut self) {
        for link in &mut self.links {
            if let Some(l) = link.take() {
                self.backend.close(l.serial);
            }
        }
    }

    fn link_by_serial(&self, serial: u64) -> Option<usize> {
        self.links
            .iter()
            .position(|l| l.as_ref().is_some_and(|l| l.serial == serial))
    }

    fn handle_event(&mut self, event: NetEvent) {
        match event {
            NetEvent::Connected {
                serial,
                remote,
                local_port,
            } => match self.mode {
                Mode::WaitConnect {
                    link,
                    serial: s,
                    proto,
                } if s == serial => {
                    self.mode = Mode::Command;
                    self.links[link] = Some(Link {
                        serial,
                        proto,
                        remote,
                        local_port,
                    });
                    self.passive_bufs[link].clear();
                    let prefix = self.link_prefix(link);
                    self.push_line(&format!("{}CONNECT", prefix));
                    self.ok();
                }
                // A connection nobody is waiting for any more (eg after AT+RST)
                _ => self.backend.close(serial),
            },
            NetEvent::ConnectFailed { serial, dns_failed } => {
                if let Mode::WaitConnect {
                    link, serial: s, ..
                } = self.mode
                {
                    if s == serial {
                        self.mode = Mode::Command;
                        self.backend.close(serial);
                        if dns_failed {
                            self.push_line("DNS Fail");
                            self.error();
                        } else {
                            self.error();
                            let prefix = self.link_prefix(link);
                            self.push_line(&format!("{}CLOSED", prefix));
                        }
                    }
                }
            }
            NetEvent::Data { serial, data } => {
                let Some(link) = self.link_by_serial(serial) else {
                    return;
                };
                let ipd_link = if self.mux {
                    format!("{},", link)
                } else {
                    String::new()
                };

                // Passive mode is for TCP (and, as in ESP-AT 2.x and ESP_ATMod
                // rather than NONOS 1.x, SSL) only: UDP datagrams are always
                // pushed, keeping their boundaries
                let tcp = self.links[link]
                    .as_ref()
                    .is_some_and(|l| l.proto != Proto::Udp);
                if self.passive_recv && tcp {
                    self.passive_bufs[link].extend(&data);
                    self.push_line(&format!("+IPD,{}{}", ipd_link, data.len()));
                } else {
                    let dinfo = match (&self.links[link], self.dinfo) {
                        (Some(l), true) => format!(",{},{}", l.remote.ip(), l.remote.port()),
                        _ => String::new(),
                    };
                    self.push_str(&format!("\r\n+IPD,{}{}{}:", ipd_link, data.len(), dinfo));
                    self.out.extend(data);
                }
            }
            NetEvent::Closed { serial } => {
                // Passive mode data stays readable after the remote end closes
                if let Some(link) = self.link_by_serial(serial) {
                    self.links[link] = None;
                    self.backend.close(serial);
                    self.had_connection = true;
                    let prefix = self.link_prefix(link);
                    self.push_line(&format!("{}CLOSED", prefix));
                }
            }
            NetEvent::Resolved { addr } => {
                if let Mode::WaitDns = self.mode {
                    self.mode = Mode::Command;
                    match addr {
                        Some(ip) => {
                            self.push_line(&format!("+CIPDOMAIN:{}", ip));
                            self.ok();
                        }
                        None => {
                            self.push_line("DNS Fail");
                            self.error();
                        }
                    }
                }
            }
        }
    }
}

fn int_param(params: &[Param], i: usize) -> Option<i64> {
    params.get(i).and_then(|p| p.int())
}

fn proto_name(proto: Proto) -> &'static str {
    match proto {
        Proto::Tcp => "TCP",
        Proto::Udp => "UDP",
        Proto::Ssl => "SSL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    #[derive(Default)]
    struct MockBackend {
        connects: Vec<(u64, Proto, String, u16, Option<u16>)>,
        sent: Vec<(u64, Vec<u8>)>,
        closed: Vec<u64>,
        resolves: Vec<String>,
        events: VecDeque<NetEvent>,
    }

    impl NetBackend for MockBackend {
        fn connect(
            &mut self,
            serial: u64,
            proto: Proto,
            host: &str,
            port: u16,
            local_port: Option<u16>,
        ) {
            self.connects
                .push((serial, proto, host.to_string(), port, local_port));
        }
        fn send(&mut self, serial: u64, data: Vec<u8>) {
            self.sent.push((serial, data));
        }
        fn close(&mut self, serial: u64) {
            self.closed.push(serial);
        }
        fn resolve(&mut self, host: &str) {
            self.resolves.push(host.to_string());
        }
        fn poll_event(&mut self) -> Option<NetEvent> {
            self.events.pop_front()
        }
    }

    fn engine() -> AtEngine<MockBackend> {
        AtEngine::new(MockBackend::default(), StationInfo::default())
    }

    /// Engine with echo off, as most clients set up
    fn quiet_engine() -> AtEngine<MockBackend> {
        let mut e = engine();
        e.echo = false;
        e
    }

    fn send(e: &mut AtEngine<MockBackend>, bytes: &[u8]) {
        for b in bytes {
            e.input(*b);
        }
    }

    fn take(e: &mut AtEngine<MockBackend>) -> String {
        e.poll();
        String::from_utf8_lossy(&e.out.drain(..).collect::<Vec<u8>>()).into_owned()
    }

    fn cmd(e: &mut AtEngine<MockBackend>, line: &str) -> String {
        send(e, line.as_bytes());
        send(e, b"\r\n");
        take(e)
    }

    fn remote() -> SocketAddr {
        "93.184.215.14:80".parse().unwrap()
    }

    /// Connect link `link`, returning its serial
    fn connect(e: &mut AtEngine<MockBackend>, line: &str) -> u64 {
        assert_eq!(cmd(e, line), "");
        let serial = e.backend.connects.last().unwrap().0;
        e.backend.events.push_back(NetEvent::Connected {
            serial,
            remote: remote(),
            local_port: 4321,
        });
        take(e);
        serial
    }

    #[test]
    fn echo_and_basic_commands() {
        let mut e = engine();
        assert_eq!(cmd(&mut e, "AT"), "AT\r\n\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "ATE0"), "ATE0\r\n\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "ATE1"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT"), "AT\r\n\r\nOK\r\n");
    }

    #[test]
    fn junk_before_at_is_ignored() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "+++AT"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "xAxAT"), "\r\nOK\r\n");
        // a bare newline, or a line that never starts with AT, does nothing
        assert_eq!(cmd(&mut e, "hello"), "");
    }

    #[test]
    fn partial_lines() {
        let mut e = quiet_engine();
        send(&mut e, b"AT+CIP");
        assert_eq!(take(&mut e), "");
        send(&mut e, b"MUX?\r");
        assert_eq!(take(&mut e), "");
        send(&mut e, b"\n");
        assert_eq!(take(&mut e), "+CIPMUX:0\r\n\r\nOK\r\n");
    }

    #[test]
    fn errors() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "AT+NOSUCH"), "\r\nERROR\r\n");
        assert_eq!(cmd(&mut e, "AT+CWJAP=\"unterminated"), "\r\nERROR\r\n");
        assert_eq!(
            cmd(&mut e, &format!("AT+CWJAP=\"{}\"", "x".repeat(300))),
            "\r\nERROR\r\n"
        );
        assert_eq!(cmd(&mut e, "AT"), "\r\nOK\r\n");
    }

    #[test]
    fn netman_init_sequence() {
        let mut e = engine();
        for line in [
            "AT",
            "ATE0",
            "AT+CWMODE_DEF=1",
            "AT+CWAUTOCONN=1",
            "AT+CIPDINFO=0",
            "AT+CIPMUX=0",
        ] {
            assert!(cmd(&mut e, line).ends_with("\r\nOK\r\n"), "{}", line);
        }

        assert!(cmd(&mut e, "AT+CWLAP").starts_with("+CWLAP:(3,\"FabAgonWiFi\","));
        assert_eq!(
            cmd(&mut e, "AT+CWJAP=\"MyNet\",\"secret\""),
            "WIFI DISCONNECT\r\nWIFI CONNECTED\r\nWIFI GOT IP\r\n\r\nOK\r\n"
        );
        assert!(cmd(&mut e, "AT+CWJAP?").starts_with("+CWJAP:\"MyNet\","));
        assert_eq!(cmd(&mut e, "AT+CWQAP"), "\r\nOK\r\nWIFI DISCONNECT\r\n");
        assert_eq!(cmd(&mut e, "AT+CWJAP?"), "No AP\r\n\r\nOK\r\n");
    }

    #[test]
    fn station_info() {
        let mut e = quiet_engine();
        assert_eq!(
            cmd(&mut e, "AT+CIFSR"),
            "+CIFSR:STAIP,\"192.168.1.100\"\r\n+CIFSR:STAMAC,\"5c:cf:7f:a6:0e:01\"\r\n\r\nOK\r\n"
        );
        assert_eq!(
            cmd(&mut e, "AT+CIPSTA?"),
            "+CIPSTA:ip:\"192.168.1.100\"\r\n+CIPSTA:gateway:\"192.168.1.1\"\r\n\
             +CIPSTA:netmask:\"255.255.255.0\"\r\n\r\nOK\r\n"
        );
        assert!(cmd(&mut e, "AT+CIPSTA_CUR?").starts_with("+CIPSTA_CUR:ip:"));
        assert_eq!(
            cmd(&mut e, "AT+CIPSTAMAC?"),
            "+CIPSTAMAC:\"5c:cf:7f:a6:0e:01\"\r\n\r\nOK\r\n"
        );
        assert!(cmd(&mut e, "AT+GMR").starts_with("AT version:1.7.4.0"));
    }

    #[test]
    fn tcp_connect_send_receive_close() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "AT+CIPSTART=\"TCP\",\"example.com\",80"), "");
        assert_eq!(
            e.backend.connects,
            vec![(0, Proto::Tcp, "example.com".to_string(), 80, None)]
        );

        // busy until the backend reports the outcome
        assert_eq!(cmd(&mut e, "AT"), "busy p...\r\n");
        e.backend.events.push_back(NetEvent::Connected {
            serial: 0,
            remote: remote(),
            local_port: 4321,
        });
        assert_eq!(take(&mut e), "CONNECT\r\n\r\nOK\r\n");

        assert_eq!(
            cmd(&mut e, "AT+CIPSTART=\"TCP\",\"example.com\",80"),
            "ALREADY CONNECTED\r\n\r\nERROR\r\n"
        );

        // payload bytes are not interpreted, not even CR LF or "AT"
        assert_eq!(cmd(&mut e, "AT+CIPSEND=6"), "\r\nOK\r\n> ");
        send(&mut e, b"AT\r\n");
        assert_eq!(take(&mut e), "");
        send(&mut e, b"xy");
        assert_eq!(take(&mut e), "\r\nRecv 6 bytes\r\n\r\nSEND OK\r\n");
        assert_eq!(e.backend.sent, vec![(0, b"AT\r\nxy".to_vec())]);

        e.backend.events.push_back(NetEvent::Data {
            serial: 0,
            data: b"hello".to_vec(),
        });
        assert_eq!(take(&mut e), "\r\n+IPD,5:hello");

        assert_eq!(
            cmd(&mut e, "AT+CIPSTATUS"),
            "STATUS:3\r\n+CIPSTATUS:0,\"TCP\",\"93.184.215.14\",80,4321,0\r\n\r\nOK\r\n"
        );

        assert_eq!(cmd(&mut e, "AT+CIPCLOSE"), "CLOSED\r\n\r\nOK\r\n");
        assert_eq!(e.backend.closed, vec![0]);
        assert_eq!(cmd(&mut e, "AT+CIPCLOSE"), "\r\nERROR\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPSTATUS"), "STATUS:4\r\n\r\nOK\r\n");
    }

    #[test]
    fn remote_close() {
        let mut e = quiet_engine();
        let serial = connect(&mut e, "AT+CIPSTART=\"TCP\",\"example.com\",80");
        e.backend.events.push_back(NetEvent::Closed { serial });
        assert_eq!(take(&mut e), "CLOSED\r\n");
        assert_eq!(
            cmd(&mut e, "AT+CIPSEND=1"),
            "link is not valid\r\n\r\nERROR\r\n"
        );

        // events from the old connection are ignored
        e.backend.events.push_back(NetEvent::Data {
            serial,
            data: b"late".to_vec(),
        });
        assert_eq!(take(&mut e), "");
    }

    #[test]
    fn connect_failures() {
        let mut e = quiet_engine();
        assert_eq!(
            cmd(&mut e, "AT+CIPSTART=\"TCP\",\"nowhere.invalid\",80"),
            ""
        );
        e.backend.events.push_back(NetEvent::ConnectFailed {
            serial: 0,
            dns_failed: true,
        });
        assert_eq!(take(&mut e), "DNS Fail\r\n\r\nERROR\r\n");

        assert_eq!(cmd(&mut e, "AT+CIPSTART=\"TCP\",\"localhost\",1"), "");
        e.backend.events.push_back(NetEvent::ConnectFailed {
            serial: 1,
            dns_failed: false,
        });
        assert_eq!(take(&mut e), "\r\nERROR\r\nCLOSED\r\n");

        assert_eq!(
            cmd(&mut e, "AT+CIPSTART=\"SSLv6\",\"localhost\",1"),
            "\r\nERROR\r\n"
        );
        assert_eq!(
            cmd(&mut e, "AT+CIPSTART=\"TCP\",\"localhost\",0"),
            "\r\nERROR\r\n"
        );
    }

    #[test]
    fn multiple_connections() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "AT+CIPMUX=1"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPDINFO=1"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPSTART=2,\"TCP\",\"example.com\",80"), "");
        e.backend.events.push_back(NetEvent::Connected {
            serial: 0,
            remote: remote(),
            local_port: 4321,
        });
        assert_eq!(take(&mut e), "2,CONNECT\r\n\r\nOK\r\n");
        assert_eq!(
            cmd(&mut e, "AT+CIPMUX=0"),
            "link is builded\r\n\r\nERROR\r\n"
        );

        e.backend.events.push_back(NetEvent::Data {
            serial: 0,
            data: b"hi".to_vec(),
        });
        assert_eq!(take(&mut e), "\r\n+IPD,2,2,93.184.215.14,80:hi");

        assert_eq!(
            cmd(&mut e, "AT+CIPSEND=1,1"),
            "link is not valid\r\n\r\nERROR\r\n"
        );
        assert_eq!(cmd(&mut e, "AT+CIPSEND=2,1"), "\r\nOK\r\n> ");
        send(&mut e, b"!");
        assert_eq!(take(&mut e), "\r\nRecv 1 bytes\r\n\r\nSEND OK\r\n");

        assert_eq!(cmd(&mut e, "AT+CIPCLOSE=5"), "2,CLOSED\r\n\r\nOK\r\n");
    }

    #[test]
    fn passive_receive_like_snail() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "AT+CIPRECVMODE=1"), "\r\nOK\r\n");
        let serial = connect(&mut e, "AT+CIPSTART=\"TCP\",\"gopher.example\",70");

        // open, but nothing received yet
        assert_eq!(cmd(&mut e, "AT+CIPRECVDATA=1024"), "\r\nOK\r\n");

        e.backend.events.push_back(NetEvent::Data {
            serial,
            data: b"0123456789".to_vec(),
        });
        e.backend.events.push_back(NetEvent::Closed { serial });
        assert_eq!(take(&mut e), "+IPD,10\r\nCLOSED\r\n");
        assert_eq!(
            cmd(&mut e, "AT+CIPRECVLEN?"),
            "+CIPRECVLEN:10,0,0,0,0\r\n\r\nOK\r\n"
        );

        // data stays readable after the remote end has closed
        assert_eq!(
            cmd(&mut e, "AT+CIPRECVDATA=4"),
            "+CIPRECVDATA,4:0123\r\nOK\r\n"
        );
        assert_eq!(
            cmd(&mut e, "AT+CIPRECVDATA=1024"),
            "+CIPRECVDATA,6:456789\r\nOK\r\n"
        );
        assert_eq!(cmd(&mut e, "AT+CIPRECVDATA=1024"), "\r\nERROR\r\n");
    }

    #[test]
    fn udp() {
        let mut e = quiet_engine();
        assert_eq!(
            cmd(&mut e, "AT+CIPSTART=\"UDP\",\"pool.ntp.org\",123,1234"),
            ""
        );
        assert_eq!(
            e.backend.connects,
            vec![(0, Proto::Udp, "pool.ntp.org".to_string(), 123, Some(1234))]
        );
    }

    #[cfg(not(feature = "esp8266-tls"))]
    #[test]
    fn ssl_refused_without_tls_feature() {
        let mut e = quiet_engine();
        assert_eq!(
            cmd(&mut e, "AT+CIPSTART=\"SSL\",\"example.com\",443"),
            "\r\nERROR\r\n"
        );
        assert!(e.backend.connects.is_empty());
    }

    #[cfg(feature = "esp8266-tls")]
    #[test]
    fn ssl_like_tcp_in_passive_mode() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "AT+CIPMUX=1"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPRECVMODE=1"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPSSLSIZE=4096"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPSSLCCONF=0,0"), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPSSLCSNI=0,\"example.com\""), "\r\nOK\r\n");
        assert_eq!(cmd(&mut e, "AT+CIPSTART=0,\"SSL\",\"example.com\",443"), "");
        assert_eq!(
            e.backend.connects,
            vec![(0, Proto::Ssl, "example.com".to_string(), 443, None)]
        );
        e.backend.events.push_back(NetEvent::Connected {
            serial: 0,
            remote: remote(),
            local_port: 50000,
        });
        assert_eq!(take(&mut e), "0,CONNECT\r\n\r\nOK\r\n");
        e.backend.events.push_back(NetEvent::Data {
            serial: 0,
            data: b"hello".to_vec(),
        });
        assert_eq!(take(&mut e), "+IPD,0,5\r\n");
        assert_eq!(
            cmd(&mut e, "AT+CIPRECVDATA=0,100"),
            "+CIPRECVDATA,5:hello\r\nOK\r\n"
        );
    }

    #[test]
    fn passive_mode_is_tcp_only() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "AT+CIPRECVMODE=1"), "\r\nOK\r\n");
        let serial = connect(&mut e, "AT+CIPSTART=\"UDP\",\"pool.ntp.org\",123");
        e.backend.events.push_back(NetEvent::Data {
            serial,
            data: b"one".to_vec(),
        });
        e.backend.events.push_back(NetEvent::Data {
            serial,
            data: b"two".to_vec(),
        });
        assert_eq!(take(&mut e), "\r\n+IPD,3:one\r\n+IPD,3:two");
        assert_eq!(cmd(&mut e, "AT+CIPRECVDATA=1024"), "\r\nOK\r\n");
    }

    #[test]
    fn cipdomain() {
        let mut e = quiet_engine();
        assert_eq!(cmd(&mut e, "AT+CIPDOMAIN=\"example.com\""), "");
        assert_eq!(e.backend.resolves, vec!["example.com"]);
        e.backend.events.push_back(NetEvent::Resolved {
            addr: Some(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))),
        });
        assert_eq!(take(&mut e), "+CIPDOMAIN:1.2.3.4\r\n\r\nOK\r\n");

        assert_eq!(cmd(&mut e, "AT+CIPDOMAIN=\"nowhere.invalid\""), "");
        e.backend
            .events
            .push_back(NetEvent::Resolved { addr: None });
        assert_eq!(take(&mut e), "DNS Fail\r\n\r\nERROR\r\n");
    }

    #[test]
    fn reset() {
        let mut e = quiet_engine();
        let serial = connect(&mut e, "AT+CIPSTART=\"TCP\",\"example.com\",80");
        assert_eq!(cmd(&mut e, "AT+RST"), "\r\nOK\r\n");
        assert_eq!(e.backend.closed, vec![serial]);

        // input is ignored while rebooting
        assert_eq!(cmd(&mut e, "AT"), "");
        e.tick((RESET_CYCLES - 1) as i32);
        assert_eq!(take(&mut e), "");
        e.tick(1);
        assert_eq!(
            take(&mut e),
            "\r\nready\r\nWIFI CONNECTED\r\nWIFI GOT IP\r\n"
        );

        // echo is back on after reset
        assert_eq!(cmd(&mut e, "AT"), "AT\r\n\r\nOK\r\n");
    }

    #[test]
    fn wifi_latency_delays_network_events() {
        let mut e = quiet_engine();
        e.set_wifi_latency(1000);
        assert_eq!(cmd(&mut e, "AT+CIPSTART=\"TCP\",\"example.com\",80"), "");
        e.backend.events.push_back(NetEvent::Connected {
            serial: 0,
            remote: remote(),
            local_port: 4321,
        });
        assert_eq!(take(&mut e), "");

        e.tick(999);
        assert_eq!(take(&mut e), "");
        e.tick(1);
        assert_eq!(take(&mut e), "CONNECT\r\n\r\nOK\r\n");

        // the delay counts from when the event reached the engine
        e.backend.events.push_back(NetEvent::Data {
            serial: 0,
            data: b"hi".to_vec(),
        });
        e.tick(500);
        assert_eq!(take(&mut e), "");
        e.tick(999);
        assert_eq!(take(&mut e), "");
        e.tick(1);
        assert_eq!(take(&mut e), "\r\n+IPD,2:hi");
    }

    #[test]
    fn network_events_wait_while_output_is_full() {
        let mut e = quiet_engine();
        let serial = connect(&mut e, "AT+CIPSTART=\"TCP\",\"example.com\",80");
        for _ in 0..10 {
            e.backend.events.push_back(NetEvent::Data {
                serial,
                data: vec![b'x'; 1000],
            });
        }

        e.poll();
        assert!(e.out.len() >= OUTPUT_HIGH_WATER && e.out.len() < OUTPUT_HIGH_WATER + 1100);
        assert!(!e.in_flight.is_empty());

        let all = take_all(&mut e);
        assert_eq!(all.iter().filter(|b| **b == b'x').count(), 10_000);
    }

    fn take_all(e: &mut AtEngine<MockBackend>) -> Vec<u8> {
        let mut all = vec![];
        loop {
            e.poll();
            match e.output() {
                Some(b) => all.push(b),
                None => return all,
            }
        }
    }
}
