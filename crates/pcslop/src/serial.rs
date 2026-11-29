//! What each COM port is connected to on the host.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::Event;

#[derive(Clone, Debug, PartialEq)]
pub enum SerialSpec {
    /// The port exists but nothing is plugged in.
    None,
    Stderr,
    File(PathBuf),
    /// A TCP client that dials HOST:PORT, and dials again when the line drops.
    Tcp(String),
}

pub const USAGE: &str = "none | - | tcp:HOST:PORT | [file:]PATH";

pub fn parse(spec: &str) -> Result<SerialSpec, String> {
    Ok(match spec {
        "none" => SerialSpec::None,
        "-" | "stderr" => SerialSpec::Stderr,
        _ if let Some(addr) = spec.strip_prefix("tcp:") => {
            let (host, port) = addr.rsplit_once(':').ok_or_else(|| format!("{spec:?} is not tcp:HOST:PORT"))?;
            if host.is_empty() || port.parse::<u16>().is_err() {
                return Err(format!("{spec:?} is not tcp:HOST:PORT"));
            }
            SerialSpec::Tcp(addr.to_string())
        }
        _ => SerialSpec::File(PathBuf::from(spec.strip_prefix("file:").unwrap_or(spec))),
    })
}

/// Connects COM`port + 1` as `spec` says: the writer takes what the guest
/// sends, and bytes for the guest arrive as `Event::Serial`.
pub fn open(spec: &SerialSpec, port: usize, events: Sender<Event>) -> Result<Box<dyn Write + Send>, String> {
    Ok(match spec {
        SerialSpec::None => Box::new(std::io::sink()),
        SerialSpec::Stderr => Box::new(std::io::stderr()),
        SerialSpec::File(path) => Box::new(std::fs::File::create(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?),
        SerialSpec::Tcp(addr) => Box::new(TcpClient::start(addr.clone(), port, events)),
    })
}

// A writer thread keeps a slow peer from stalling the emulator. Bytes sent
// while the line is down are lost, as with nothing plugged in.
struct TcpClient {
    tx: Sender<Vec<u8>>,
}

impl TcpClient {
    fn start(addr: String, port: usize, events: Sender<Event>) -> TcpClient {
        let line: Arc<Mutex<Option<TcpStream>>> = Arc::default();
        let (tx, rx) = channel::<Vec<u8>>();
        let writer_line = line.clone();
        std::thread::spawn(move || {
            for bytes in rx {
                let mut line = writer_line.lock().unwrap();
                if let Some(s) = line.as_mut()
                    && s.write_all(&bytes).is_err()
                {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                    *line = None;
                }
            }
        });
        std::thread::spawn(move || dial(&addr, port, &line, &events));
        TcpClient { tx }
    }
}

fn dial(addr: &str, port: usize, line: &Mutex<Option<TcpStream>>, events: &Sender<Event>) {
    let name = format!("COM{}", port + 1);
    let mut said_waiting = false;
    loop {
        let mut stream = match TcpStream::connect(addr) {
            Ok(s) => s,
            Err(e) => {
                if !said_waiting {
                    eprintln!("{name}: cannot reach {addr} ({e}); trying again every second");
                    said_waiting = true;
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        said_waiting = false;
        eprintln!("{name}: connected to {addr}");
        let _ = stream.set_nodelay(true);
        match stream.try_clone() {
            Ok(w) => *line.lock().unwrap() = Some(w),
            Err(_) => continue,
        }
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if events.send(Event::Serial(port, buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
            }
        }
        *line.lock().unwrap() = None;
        eprintln!("{name}: {addr} hung up");
        std::thread::sleep(Duration::from_secs(1));
    }
}

impl Write for TcpClient {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.tx.send(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    #[test]
    fn parses_each_kind() {
        assert_eq!(parse("none"), Ok(SerialSpec::None));
        assert_eq!(parse("-"), Ok(SerialSpec::Stderr));
        assert_eq!(parse("tcp:127.0.0.1:5300"), Ok(SerialSpec::Tcp("127.0.0.1:5300".into())));
        assert_eq!(parse("file:tcp:x"), Ok(SerialSpec::File("tcp:x".into())));
        assert_eq!(parse("out.log"), Ok(SerialSpec::File("out.log".into())));
        for bad in ["tcp:5300", "tcp::5300", "tcp:host:port"] {
            assert!(parse(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn tcp_carries_both_ways_and_redials_after_a_hangup() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = channel();
        let mut com = open(&SerialSpec::Tcp(addr), 1, tx).unwrap();
        for round in 0..2u8 {
            let (mut peer, _) = listener.accept().unwrap();
            peer.write_all(&[b'A' + round]).unwrap();
            let Ok(Event::Serial(1, got)) = rx.recv_timeout(Duration::from_secs(5)) else { panic!("no bytes for the guest") };
            assert_eq!(got, [b'A' + round]);
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut buf = [0u8; 1];
            peer.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            loop {
                com.write_all(b"z").unwrap();
                if peer.read(&mut buf).is_ok_and(|n| n == 1) {
                    break;
                }
                assert!(Instant::now() < deadline, "the peer never heard the guest");
            }
        }
    }
}
