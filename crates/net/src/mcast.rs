//! A hub shared through UDP multicast, as QEMU's `-netdev socket,mcast=`
//! makes one: each datagram on the group is one Ethernet frame. Every
//! emulator that joins the group, here or on another host of the LAN,
//! sees every frame the others send.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::Backend;

/// QEMU's example group, which most guides copy.
pub const DEFAULT_GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(230, 0, 0, 1), 1234);
/// Frames waiting for the card beyond this are dropped, as a busy hub would.
const QUEUE_LIMIT: usize = 512;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct McastNet {
    pub group: SocketAddrV4,
    /// The interface to send and listen on, by its address.
    pub localaddr: Option<Ipv4Addr>,
}

impl McastNet {
    /// Parses the options after `socket`: `mcast=ADDR:PORT[,localaddr=ADDR]`.
    pub fn from_opts<'a>(opts: impl IntoIterator<Item = &'a str>) -> Result<McastNet, String> {
        let mut group = None;
        let mut localaddr = None;
        for opt in opts {
            match opt.split_once('=') {
                Some(("mcast", v)) => {
                    let addr: SocketAddrV4 = v.parse().map_err(|_| format!("mcast {v:?} is not ADDR:PORT"))?;
                    if !addr.ip().is_multicast() {
                        return Err(format!("{} is not a multicast address (224.0.0.0/4)", addr.ip()));
                    }
                    group = Some(addr);
                }
                Some(("localaddr", v)) => localaddr = Some(v.parse().map_err(|_| format!("localaddr {v:?} is not an IPv4 address"))?),
                _ => return Err(format!("unknown socket network option {opt:?}")),
            }
        }
        Ok(McastNet { group: group.ok_or("socket networks need mcast=ADDR:PORT")?, localaddr })
    }
}

pub struct Mcast {
    socket: UdpSocket,
    group: SocketAddrV4,
    queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Mcast {
    /// Joins the group. Frames from `mac`, the card's own address, are its own
    /// coming back through multicast loopback and are dropped.
    pub fn start(cfg: &McastNet, mac: [u8; 6], wake_guest: Box<dyn Fn() + Send + Sync>) -> Result<Mcast, String> {
        let socket = bind_shared(cfg.group).map_err(|e| format!("cannot bind {}: {e}", cfg.group))?;
        let iface = cfg.localaddr.unwrap_or(Ipv4Addr::UNSPECIFIED);
        socket.join_multicast_v4(cfg.group.ip(), &iface).map_err(|e| format!("cannot join {}: {e}", cfg.group.ip()))?;
        socket.set_multicast_loop_v4(true).map_err(|e| e.to_string())?;
        socket.set_multicast_ttl_v4(1).map_err(|e| e.to_string())?;
        if let Some(addr) = cfg.localaddr {
            set_multicast_if(&socket, addr).map_err(|e| format!("cannot send through {addr}: {e}"))?;
        }
        socket.set_read_timeout(Some(Duration::from_millis(100))).map_err(|e| e.to_string())?;
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let socket = socket.try_clone().map_err(|e| e.to_string())?;
            let (queue, stop) = (queue.clone(), stop.clone());
            std::thread::Builder::new()
                .name("mcast".into())
                .spawn(move || receive(socket, mac, queue, stop, wake_guest))
                .map_err(|e| e.to_string())?
        };
        Ok(Mcast { socket, group: cfg.group, queue, stop, thread: Some(thread) })
    }
}

fn receive(socket: UdpSocket, mac: [u8; 6], queue: Arc<Mutex<VecDeque<Vec<u8>>>>, stop: Arc<AtomicBool>, wake: Box<dyn Fn() + Send + Sync>) {
    let mut buf = vec![0u8; 65536];
    while !stop.load(Ordering::Relaxed) {
        let n = match socket.recv(&mut buf) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => continue,
            Err(_) => return,
        };
        if n < 14 || buf[6..12] == mac {
            continue;
        }
        let mut q = queue.lock().unwrap();
        if q.len() < QUEUE_LIMIT {
            q.push_back(buf[..n].to_vec());
        }
        drop(q);
        wake();
    }
}

// Binds every address, not the group's: macOS cannot send from a socket
// bound to a multicast address.
fn bind_shared(group: SocketAddrV4) -> io::Result<UdpSocket> {
    let check = |r: libc::c_int| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) };
    unsafe {
        let fd = check(libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0))?;
        let socket = UdpSocket::from_raw_fd(fd);
        let one: libc::c_int = 1;
        for opt in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
            check(libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&raw const one).cast(), size_of::<libc::c_int>() as libc::socklen_t))?;
        }
        let mut sa: libc::sockaddr_in = std::mem::zeroed();
        #[cfg(target_os = "macos")]
        {
            sa.sin_len = size_of::<libc::sockaddr_in>() as u8;
        }
        sa.sin_family = libc::AF_INET as libc::sa_family_t;
        sa.sin_port = group.port().to_be();
        check(libc::bind(fd, (&raw const sa).cast(), size_of::<libc::sockaddr_in>() as libc::socklen_t))?;
        Ok(socket)
    }
}

fn set_multicast_if(socket: &UdpSocket, addr: Ipv4Addr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let a = libc::in_addr { s_addr: u32::from(addr).to_be() };
    let r = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&raw const a).cast(),
            size_of::<libc::in_addr>() as libc::socklen_t,
        )
    };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

impl Backend for Mcast {
    fn send(&mut self, frame: &[u8]) {
        let _ = self.socket.send_to(frame, self.group);
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        self.queue.lock().unwrap().pop_front()
    }
}

impl Drop for Mcast {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn parses_qemu_options() {
        let n = McastNet::from_opts(["mcast=230.0.0.1:1234", "localaddr=192.168.1.5"]).unwrap();
        assert_eq!(n, McastNet { group: DEFAULT_GROUP, localaddr: Some(Ipv4Addr::new(192, 168, 1, 5)) });
        assert!(McastNet::from_opts(["mcast=10.0.0.1:1234"]).is_err());
        assert!(McastNet::from_opts(["localaddr=127.0.0.1"]).is_err());
        assert!(McastNet::from_opts(["mcast=230.0.0.1:1234", "fd=3"]).is_err());
    }

    fn frame(src: u8) -> Vec<u8> {
        let mut f = vec![0xff; 6];
        f.extend([0x52, 0x54, 0, 0, 0, src]);
        f.extend([0x08, 0x00]);
        f.extend([src; 46]);
        f
    }

    fn wait_for(b: &mut Mcast) -> Option<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(f) = b.recv() {
                return Some(f);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn two_members_hear_each_other_but_not_themselves() {
        let cfg = McastNet { group: SocketAddrV4::new(Ipv4Addr::new(239, 255, 86, 1), 41234), localaddr: Some(Ipv4Addr::LOCALHOST) };
        let start = |last| Mcast::start(&cfg, [0x52, 0x54, 0, 0, 0, last], Box::new(|| ()));
        let (Ok(mut a), Ok(mut b)) = (start(1), start(2)) else {
            eprintln!("skipping: this host has no multicast on loopback");
            return;
        };
        a.send(&frame(1));
        assert_eq!(wait_for(&mut b), Some(frame(1)));
        b.send(&frame(2));
        assert_eq!(wait_for(&mut a), Some(frame(2)));
        assert_eq!(a.recv(), None, "a does not hear its own frame");
    }
}
