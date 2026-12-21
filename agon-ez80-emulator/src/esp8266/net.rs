//! Network backends for the ESP8266 AT engine. All blocking network I/O
//! happens on worker threads, so the eZ80 thread never waits on the network.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Received data events waiting for the engine. When full, socket reader
/// threads block, and TCP flow control slows the remote end.
const EVENT_QUEUE_LEN: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Proto {
    Tcp,
    Udp,
    /// TLS over TCP, without certificate checking
    Ssl,
}

/// Each connection is identified by a serial number that the engine
/// chooses and never reuses, so events from closed connections can be
/// told apart from events of a new connection on the same link id.
#[derive(Debug, PartialEq)]
pub enum NetEvent {
    Connected {
        serial: u64,
        remote: SocketAddr,
        local_port: u16,
    },
    ConnectFailed {
        serial: u64,
        dns_failed: bool,
    },
    Data {
        serial: u64,
        data: Vec<u8>,
    },
    Closed {
        serial: u64,
    },
    Resolved {
        addr: Option<IpAddr>,
    },
}

pub trait NetBackend: Send {
    fn connect(
        &mut self,
        serial: u64,
        proto: Proto,
        host: &str,
        port: u16,
        local_port: Option<u16>,
    );
    fn send(&mut self, serial: u64, data: Vec<u8>);
    fn close(&mut self, serial: u64);
    fn resolve(&mut self, host: &str);
    fn poll_event(&mut self) -> Option<NetEvent>;
}

enum ConnCmd {
    Send(Vec<u8>),
    Close,
}

/// NetBackend using the host's network through std::net.
pub struct StdNetBackend {
    conns: HashMap<u64, mpsc::Sender<ConnCmd>>,
    event_tx: mpsc::SyncSender<NetEvent>,
    event_rx: mpsc::Receiver<NetEvent>,
}

impl StdNetBackend {
    pub fn new() -> Self {
        let (event_tx, event_rx) = mpsc::sync_channel(EVENT_QUEUE_LEN);
        StdNetBackend {
            conns: HashMap::new(),
            event_tx,
            event_rx,
        }
    }
}

impl Default for StdNetBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl NetBackend for StdNetBackend {
    fn connect(
        &mut self,
        serial: u64,
        proto: Proto,
        host: &str,
        port: u16,
        local_port: Option<u16>,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        self.conns.insert(serial, cmd_tx);

        let host = host.to_string();
        let events = self.event_tx.clone();
        std::thread::spawn(move || match proto {
            Proto::Tcp => tcp_worker(serial, &host, port, cmd_rx, events),
            #[cfg(feature = "esp8266-tls")]
            Proto::Ssl => tls_worker(serial, &host, port, cmd_rx, events),
            // The engine refuses SSL without the feature; fail safely anyway
            #[cfg(not(feature = "esp8266-tls"))]
            Proto::Ssl => {
                let _ = events.send(NetEvent::ConnectFailed {
                    serial,
                    dns_failed: false,
                });
            }
            Proto::Udp => udp_worker(serial, &host, port, local_port, cmd_rx, events),
        });
    }

    fn send(&mut self, serial: u64, data: Vec<u8>) {
        if let Some(conn) = self.conns.get(&serial) {
            let _ = conn.send(ConnCmd::Send(data));
        }
    }

    fn close(&mut self, serial: u64) {
        if let Some(conn) = self.conns.remove(&serial) {
            let _ = conn.send(ConnCmd::Close);
        }
    }

    fn resolve(&mut self, host: &str) {
        let host = host.to_string();
        let events = self.event_tx.clone();
        std::thread::spawn(move || {
            let addr = resolve(&host, 0).map(|a| a.ip());
            let _ = events.send(NetEvent::Resolved { addr });
        });
    }

    fn poll_event(&mut self) -> Option<NetEvent> {
        self.event_rx.try_recv().ok()
    }
}

/// Resolve a host name, preferring IPv4 like a real ESP8266 (IPv4 only).
fn resolve(host: &str, port: u16) -> Option<SocketAddr> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs().ok()?.collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or(addrs.first())
        .copied()
}

fn tcp_worker(
    serial: u64,
    host: &str,
    port: u16,
    cmds: mpsc::Receiver<ConnCmd>,
    events: mpsc::SyncSender<NetEvent>,
) {
    let Some(addr) = resolve(host, port) else {
        let _ = events.send(NetEvent::ConnectFailed {
            serial,
            dns_failed: true,
        });
        return;
    };

    let stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(_) => {
            let _ = events.send(NetEvent::ConnectFailed {
                serial,
                dns_failed: false,
            });
            return;
        }
    };
    let _ = stream.set_nodelay(true);

    let Ok(mut reader) = stream.try_clone() else {
        let _ = events.send(NetEvent::ConnectFailed {
            serial,
            dns_failed: false,
        });
        return;
    };

    let local_port = stream.local_addr().map_or(0, |a| a.port());
    if events
        .send(NetEvent::Connected {
            serial,
            remote: addr,
            local_port,
        })
        .is_err()
    {
        return;
    }

    let reader_events = events.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 1460];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let data = buf[..n].to_vec();
                    if reader_events.send(NetEvent::Data { serial, data }).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = reader_events.send(NetEvent::Closed { serial });
    });

    // Ends on Close, or when the backend drops the command sender
    let mut writer = stream;
    for cmd in cmds.iter() {
        match cmd {
            ConnCmd::Send(data) => {
                if writer.write_all(&data).is_err() {
                    break;
                }
            }
            ConnCmd::Close => break,
        }
    }
    let _ = writer.shutdown(Shutdown::Both);
}

/// How long a TLS connection's thread waits for data before looking for
/// commands from the engine.
#[cfg(feature = "esp8266-tls")]
const TLS_POLL: Duration = Duration::from_millis(10);

/// A TLS connection's thread. rustls can't share one connection between a
/// reader and a writer thread, so this one thread does both: it reads with a
/// short timeout and handles the engine's commands in between.
#[cfg(feature = "esp8266-tls")]
fn tls_worker(
    serial: u64,
    host: &str,
    port: u16,
    cmds: mpsc::Receiver<ConnCmd>,
    events: mpsc::SyncSender<NetEvent>,
) {
    let failed = |dns_failed| {
        let _ = events.send(NetEvent::ConnectFailed { serial, dns_failed });
    };

    let Some(addr) = resolve(host, port) else {
        return failed(true);
    };
    let Ok(server_name) = rustls::pki_types::ServerName::try_from(host.to_string()) else {
        return failed(false);
    };
    let Ok(conn) = rustls::ClientConnection::new(tls::client_config(), server_name) else {
        return failed(false);
    };
    let Ok(sock) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        return failed(false);
    };
    let _ = sock.set_nodelay(true);

    // The handshake: a failure is a failure to connect, as on the module
    let _ = sock.set_read_timeout(Some(CONNECT_TIMEOUT));
    let mut tls = rustls::StreamOwned::new(conn, sock);
    while tls.conn.is_handshaking() {
        if tls.conn.complete_io(&mut tls.sock).is_err() {
            return failed(false);
        }
    }
    let _ = tls.sock.set_read_timeout(Some(TLS_POLL));

    let local_port = tls.sock.local_addr().map_or(0, |a| a.port());
    if events
        .send(NetEvent::Connected {
            serial,
            remote: addr,
            local_port,
        })
        .is_err()
    {
        return;
    }

    let mut buf = [0u8; 1460];
    'conn: loop {
        loop {
            match cmds.try_recv() {
                Ok(ConnCmd::Send(data)) => {
                    if tls.write_all(&data).and_then(|_| tls.flush()).is_err() {
                        break 'conn;
                    }
                }
                Ok(ConnCmd::Close) | Err(mpsc::TryRecvError::Disconnected) => {
                    tls.conn.send_close_notify();
                    let _ = tls.conn.complete_io(&mut tls.sock);
                    let _ = tls.sock.shutdown(Shutdown::Both);
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        match tls.read(&mut buf) {
            // The server's close_notify, or (as many servers do) a plain close
            Ok(0) => break,
            Ok(n) => {
                let data = buf[..n].to_vec();
                if events.send(NetEvent::Data { serial, data }).is_err() {
                    return;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
    let _ = tls.sock.shutdown(Shutdown::Both);
    let _ = events.send(NetEvent::Closed { serial });
}

#[cfg(feature = "esp8266-tls")]
mod tls {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
    use std::sync::{Arc, OnceLock};

    /// The configuration of every TLS connection: like the AT firmware by
    /// default, it doesn't check the server's certificate.
    pub fn client_config() -> Arc<ClientConfig> {
        static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        CONFIG
            .get_or_init(|| {
                // ring rather than aws-lc-rs, which needs cmake and a C toolchain
                // for every target; the post-quantum key exchange that ring lacks
                // (the deprecation) doesn't matter here
                #[allow(deprecated)]
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let config = ClientConfig::builder_with_provider(provider.clone())
                    .with_safe_default_protocol_versions()
                    .expect("rustls: the ring provider supports the default TLS versions")
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
                    .with_no_client_auth();
                Arc::new(config)
            })
            .clone()
    }

    /// Accepts any certificate, but still checks the handshake's signatures
    /// (made with the certificate's key), so the connection works as TLS.
    #[derive(Debug)]
    struct AnyCertificate(Arc<CryptoProvider>);

    impl ServerCertVerifier for AnyCertificate {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
}

fn udp_worker(
    serial: u64,
    host: &str,
    port: u16,
    local_port: Option<u16>,
    cmds: mpsc::Receiver<ConnCmd>,
    events: mpsc::SyncSender<NetEvent>,
) {
    let failed = |dns_failed| {
        let _ = events.send(NetEvent::ConnectFailed { serial, dns_failed });
    };

    let Some(addr) = resolve(host, port) else {
        return failed(true);
    };

    let any_ip: IpAddr = if addr.is_ipv4() {
        std::net::Ipv4Addr::UNSPECIFIED.into()
    } else {
        std::net::Ipv6Addr::UNSPECIFIED.into()
    };
    let socket = match UdpSocket::bind((any_ip, local_port.unwrap_or(0)))
        .or_else(|_| UdpSocket::bind((any_ip, 0)))
    {
        Ok(s) => s,
        Err(_) => return failed(false),
    };
    if socket.connect(addr).is_err() {
        return failed(false);
    }

    let Ok(reader) = socket.try_clone() else {
        return failed(false);
    };
    let _ = reader.set_read_timeout(Some(Duration::from_millis(200)));

    let local_port = socket.local_addr().map_or(0, |a| a.port());
    if events
        .send(NetEvent::Connected {
            serial,
            remote: addr,
            local_port,
        })
        .is_err()
    {
        return;
    }

    let closed = Arc::new(AtomicBool::new(false));
    let reader_closed = closed.clone();
    let reader_events = events.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while !reader_closed.load(Ordering::Relaxed) {
            // Errors (timeouts, ICMP port unreachable) don't end a UDP "connection"
            if let Ok(n) = reader.recv(&mut buf) {
                let data = buf[..n].to_vec();
                if reader_events.send(NetEvent::Data { serial, data }).is_err() {
                    return;
                }
            }
        }
    });

    for cmd in cmds.iter() {
        match cmd {
            ConnCmd::Send(data) => {
                let _ = socket.send(&data);
            }
            ConnCmd::Close => break,
        }
    }
    closed.store(true, Ordering::Relaxed);
}
