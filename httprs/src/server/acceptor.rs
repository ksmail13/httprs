#[cfg(any(target_os = "macos", target_os = "freebsd"))]
use std::ffi::c_long;
use std::io::ErrorKind::WouldBlock;
#[cfg(any(target_os = "linux"))]
use std::os::fd::RawFd;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::sync::{
    Arc,
    mpsc::{Receiver, Sender, channel},
};
#[cfg(any(target_os = "linux"))]
use std::collections::HashMap;
use std::{
    fmt::Display,
    net::{SocketAddr, TcpListener, TcpStream},
};

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
use nix::libc::intptr_t;
#[cfg(any(target_os = "linux"))]
use nix::sys::{
    epoll::*,
    eventfd::{EfdFlags, EventFd},
    signalfd::{SfdFlags, SignalFd},
};
use nix::{
    errno::Errno,
    sys::signal::{SigSet, Signal},
};
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
use nix::{
    libc::timespec,
    sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
};

use crate::server::tcp::ConnectionLifetime;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcceptError {
    PollError(Errno),
    AcceptError(Errno),
}

impl std::error::Error for AcceptError {}

impl Display for AcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcceptError::PollError(e) => write!(f, "poll error with code: {}", e),
            AcceptError::AcceptError(e) => write!(f, "accept error with code: {}", e),
        }
    }
}

pub(super) enum Accepted {
    Connected(TcpStream, SocketAddr),
    Ready(TcpStream, SocketAddr, AcceptorData, CompleteChannel),
    Completed(TcpStream, ConnectionLifetime),
    Signal(Signal),
    Timeout,
}

pub(super) struct CompleteChannel {
    sender: Sender<(TcpStream, ConnectionLifetime)>,
    #[cfg(any(target_os = "linux"))]
    event_fd: Arc<EventFd>,
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    kqueue: Arc<Kqueue>,
}

impl CompleteChannel {
    #[cfg(any(target_os = "linux"))]
    pub(crate) fn new(
        sender: Sender<(TcpStream, ConnectionLifetime)>,
        event_fd: Arc<EventFd>,
    ) -> Self {
        Self { sender, event_fd }
    }

    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    pub(crate) fn new(
        sender: Sender<(TcpStream, ConnectionLifetime)>,
        kqueue: Arc<Kqueue>,
    ) -> Self {
        Self { sender, kqueue }
    }

    pub(crate) fn complete(&self, stream: TcpStream, lifetime: ConnectionLifetime) {
        let _ = self.sender.send((stream, lifetime));
        #[cfg(any(target_os = "linux"))]
        let _ = self.event_fd.write(1);
        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        {
            let trigger = [KEvent::new(
                0,
                EventFilter::EVFILT_USER,
                EvFlags::empty(),
                FilterFlag::NOTE_TRIGGER,
                0,
                0,
            )];
            let _ = self.kqueue.kevent(&trigger, &mut [], None);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
pub type AcceptorData = intptr_t;

pub(super) trait Acceptor {
    fn accept(&mut self, timeout_ms: u16) -> Result<Vec<Accepted>, AcceptError>;
    fn register(
        &mut self,
        tcp_stream: TcpStream,
        data: Option<AcceptorData>,
    ) -> Result<(), (TcpStream, Errno)>;
}

#[cfg(any(target_os = "linux"))]
pub struct EpollAcceptor<'a> {
    epoll: Epoll,
    tcp_listener: &'a TcpListener,
    signal_fd: SignalFd,
    slab: HashMap<RawFd, AcceptorData>,
    event_fd: Arc<EventFd>,
    sender: Sender<(TcpStream, ConnectionLifetime)>,
    receiver: Receiver<(TcpStream, ConnectionLifetime)>,
}

#[cfg(any(target_os = "linux"))]
impl Acceptor for EpollAcceptor<'_> {
    fn accept(&mut self, timeout_ms: u16) -> Result<Vec<Accepted>, AcceptError> {
        let mut events = [EpollEvent::empty(); 64];

        let num_events = match self.epoll.wait(&mut events, timeout_ms) {
            Ok(n) => n,
            Err(Errno::EINTR) => return Ok(vec![Accepted::Timeout]),
            Err(e) => return Err(AcceptError::PollError(e)),
        };

        let mut result = Vec::with_capacity(num_events);

        for e in &events[..num_events] {
            if e.data() == 0 {
                let accept_res = self.tcp_listener.accept();
                if let Err(e) = accept_res {
                    if e.kind() == WouldBlock {
                        result.push(Accepted::Timeout);
                        continue;
                    }
                    return Err(AcceptError::AcceptError(Errno::from_raw(
                        e.raw_os_error().unwrap_or(0),
                    )));
                }
                let (tcp_stream, socket_addr) = accept_res.unwrap();
                result.push(Accepted::Connected(tcp_stream, socket_addr));
            } else if e.data() == 1 {
                let sig_opt = self
                    .signal_fd
                    .read_signal()
                    .map_err(AcceptError::AcceptError)?;
                match sig_opt {
                    Some(sig) => {
                        let signal = Signal::try_from(sig.ssi_signo as i32)
                            .map_err(AcceptError::AcceptError)?;
                        result.push(Accepted::Signal(signal));
                    }
                    None => result.push(Accepted::Timeout),
                }
            } else if e.data() == 2 {
                let _ = self.event_fd.read();
                while let Ok((stream, lifetime)) = self.receiver.try_recv() {
                    result.push(Accepted::Completed(stream, lifetime));
                }
            } else {
                let stream_fd = e.data() as i32;
                let stream = unsafe { TcpStream::from_raw_fd(stream_fd) };
                let _ = self.epoll.delete(&stream);
                let data = self.slab.remove(&stream_fd).unwrap_or(0);
                let peer_addr = stream.peer_addr().map_err(|e| {
                    AcceptError::AcceptError(Errno::from_raw(e.raw_os_error().unwrap_or_default()))
                })?;
                let channel = CompleteChannel::new(self.sender.clone(), self.event_fd.clone());
                result.push(Accepted::Ready(stream, peer_addr, data, channel));
            }
        }

        Ok(result)
    }

    fn register(
        &mut self,
        tcp_stream: TcpStream,
        data: Option<AcceptorData>,
    ) -> Result<(), (TcpStream, Errno)> {
        match self.epoll.add(
            &tcp_stream,
            EpollEvent::new(
                EpollFlags::EPOLLIN | EpollFlags::EPOLLONESHOT,
                tcp_stream.as_raw_fd() as u64,
            ),
        ) {
            Ok(()) => {
                let fd = tcp_stream.into_raw_fd();
                if let Some(d) = data {
                    self.slab.insert(fd, d);
                } else {
                    self.slab.remove(&fd);
                }
                Ok(())
            }
            Err(e) => {
                self.slab.remove(&tcp_stream.as_raw_fd());
                Err((tcp_stream, e))
            }
        }
    }
}

#[cfg(any(target_os = "linux"))]
impl<'a> EpollAcceptor<'a> {
    pub fn new(tcp_listener: &'a TcpListener, sigset: &'a SigSet) -> Result<Self, &'static str> {
        let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC).map_err(|e| e.desc())?;
        epoll
            .add(&tcp_listener, EpollEvent::new(EpollFlags::EPOLLIN, 0))
            .map_err(|e| e.desc())?;

        sigset.thread_block().map_err(|e| e.desc())?;
        let signal_fd =
            SignalFd::with_flags(&sigset, SfdFlags::SFD_NONBLOCK).map_err(|e| e.desc())?;

        epoll
            .add(&signal_fd, EpollEvent::new(EpollFlags::EPOLLIN, 1))
            .map_err(|e| e.desc())?;

        let event_fd = EventFd::from_flags(EfdFlags::EFD_NONBLOCK | EfdFlags::EFD_CLOEXEC)
            .map_err(|e| e.desc())?;
        epoll
            .add(&event_fd, EpollEvent::new(EpollFlags::EPOLLIN, 2))
            .map_err(|e| e.desc())?;

        let (sender, receiver) = channel();

        Ok(Self {
            epoll,
            tcp_listener,
            signal_fd,
            slab: HashMap::new(),
            event_fd: Arc::new(event_fd),
            sender,
            receiver,
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
pub struct KqueueAcceptor<'a> {
    kqueue: Arc<Kqueue>,
    tcp_listener: &'a TcpListener,
    new_conn: Vec<(TcpStream, Option<AcceptorData>)>,
    sender: Sender<(TcpStream, ConnectionLifetime)>,
    receiver: Receiver<(TcpStream, ConnectionLifetime)>,
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
impl Acceptor for KqueueAcceptor<'_> {
    fn accept(&mut self, timeout_ms: u16) -> Result<Vec<Accepted>, AcceptError> {
        let ev: Vec<KEvent> = self
            .new_conn
            .drain(0..)
            .into_iter()
            .map(|(stream, data)| {
                let raw_fd = stream.into_raw_fd();
                KEvent::new(
                    raw_fd as usize,
                    EventFilter::EVFILT_READ,
                    EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_ONESHOT,
                    FilterFlag::empty(),
                    0,
                    data.unwrap_or(0),
                )
            })
            .collect();

        let mut ret_ev = [KEvent::new(
            0,
            EventFilter::EVFILT_AIO,
            EvFlags::empty(),
            FilterFlag::empty(),
            0,
            0,
        ); 1024];

        let ev_cnt = self
            .kqueue
            .kevent(
                &ev,
                &mut ret_ev,
                Some(timespec {
                    tv_sec: 0,
                    tv_nsec: timeout_ms as c_long * 1000000,
                }),
            )
            .map_err(|e| AcceptError::PollError(e))?;

        let mut result = Vec::with_capacity(ev_cnt);

        for i in 0..ev_cnt {
            let event = ret_ev[i];
            let event_filter = event.filter().map_err(|e| AcceptError::PollError(e))?;
            if event_filter == EventFilter::EVFILT_SIGNAL {
                let signal = Signal::try_from(event.ident() as i32)
                    .map_err(|e| AcceptError::AcceptError(e))?;
                result.push(Accepted::Signal(signal));
                continue;
            }

            if event_filter == EventFilter::EVFILT_USER {
                while let Ok((stream, lifetime)) = self.receiver.try_recv() {
                    result.push(Accepted::Completed(stream, lifetime));
                }
                continue;
            }

            if event.ident() == self.tcp_listener.as_raw_fd().try_into().unwrap() {
                match self.tcp_listener.accept() {
                    Err(e) => {
                        if e.kind() == WouldBlock {
                            result.push(Accepted::Timeout);
                        } else {
                            return Err(AcceptError::AcceptError(Errno::from_raw(
                                e.raw_os_error().unwrap_or_default(),
                            )));
                        }
                    }
                    Ok((stream, addr)) => {
                        result.push(Accepted::Connected(stream, addr));
                    }
                }

                continue;
            }

            let stream_fd = event.ident().try_into().expect("must valid fd");
            let stream = unsafe { TcpStream::from_raw_fd(stream_fd) };
            let peer_addr = stream.peer_addr().map_err(|e| {
                AcceptError::AcceptError(Errno::from_raw(e.raw_os_error().unwrap_or_default()))
            })?;
            let channel = CompleteChannel::new(self.sender.clone(), self.kqueue.clone());
            result.push(Accepted::Ready(stream, peer_addr, event.udata(), channel));
        }

        return Ok(result);
    }

    fn register(
        &mut self,
        tcp_stream: TcpStream,
        data: Option<AcceptorData>,
    ) -> Result<(), (TcpStream, Errno)> {
        self.new_conn.push((tcp_stream, data));
        return Ok(());
    }
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
impl<'a> KqueueAcceptor<'a> {
    pub fn new(tcp_listener: &'a TcpListener, sigset: &'a SigSet) -> Result<Self, &'static str> {
        let kqueue = Kqueue::new().map_err(|e| e.desc())?;

        let mut event = vec![
            KEvent::new(
                tcp_listener.as_raw_fd() as usize,
                EventFilter::EVFILT_READ,
                EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_RECEIPT,
                FilterFlag::empty(),
                0,
                0,
            ),
            KEvent::new(
                0,
                EventFilter::EVFILT_USER,
                EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_CLEAR | EvFlags::EV_RECEIPT,
                FilterFlag::empty(),
                0,
                0,
            ),
        ];

        let mut signal_events = sigset
            .iter()
            .map(|s| {
                KEvent::new(
                    s as usize,
                    EventFilter::EVFILT_SIGNAL,
                    EvFlags::EV_ADD | EvFlags::EV_ENABLE | EvFlags::EV_RECEIPT,
                    FilterFlag::empty(),
                    0,
                    0,
                )
            })
            .collect();

        event.append(&mut signal_events);

        let mut res_ev = [];
        kqueue
            .kevent(
                &event,
                &mut res_ev,
                Some(timespec {
                    tv_sec: 0,
                    tv_nsec: 1000000,
                }),
            )
            .map_err(|e| e.desc())?;
        let (sender, receiver) = channel();
        return Ok(Self {
            kqueue: Arc::new(kqueue),
            tcp_listener,
            new_conn: Vec::new(),
            sender,
            receiver,
        });
    }
}

#[cfg(test)]
mod tests {
    use nix::{
        errno::Errno,
        sys::signal::{SigSet, Signal},
    };
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
    };

    #[cfg(any(target_os = "linux"))]
    use crate::server::acceptor::EpollAcceptor;
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    use crate::server::acceptor::KqueueAcceptor;
    use crate::server::acceptor::{AcceptError, Accepted, Acceptor};

    #[cfg(any(target_os = "linux"))]
    type PlatformAcceptor<'a> = EpollAcceptor<'a>;

    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    type PlatformAcceptor<'a> = KqueueAcceptor<'a>;

    fn create_nonblocking_listener() -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    fn send_test_signal(sig: Signal) {
        #[cfg(any(target_os = "linux"))]
        nix::sys::signal::raise(sig).unwrap();

        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        nix::sys::signal::kill(nix::unistd::getpid(), sig).unwrap();
    }

    #[test]
    fn test_accept_error_display_and_traits() {
        let poll_err = AcceptError::PollError(Errno::EINVAL);
        assert_eq!(
            format!("{}", poll_err),
            format!("poll error with code: {}", Errno::EINVAL)
        );

        let accept_err = AcceptError::AcceptError(Errno::EAGAIN);
        assert_eq!(
            format!("{}", accept_err),
            format!("accept error with code: {}", Errno::EAGAIN)
        );

        let cloned = poll_err;
        assert_eq!(poll_err, cloned);
        assert_ne!(poll_err, accept_err);

        let err_ref: &dyn std::error::Error = &poll_err;
        assert!(err_ref.source().is_none());
    }

    #[test]
    fn test_acceptor_timeout() {
        let listener = create_nonblocking_listener();
        let sigset = SigSet::empty();
        let mut acceptor = PlatformAcceptor::new(&listener, &sigset).unwrap();

        let events = acceptor.accept(50).unwrap();
        assert!(
            events.is_empty() || events.iter().all(|e| matches!(e, Accepted::Timeout)),
            "Expected empty or Timeout events on timeout"
        );
    }

    #[test]
    fn test_acceptor_single_connection() {
        let listener = create_nonblocking_listener();
        let addr = listener.local_addr().unwrap();
        let sigset = SigSet::empty();
        let mut acceptor = PlatformAcceptor::new(&listener, &sigset).unwrap();

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"ping").unwrap();

        let connected_events = acceptor.accept(500).unwrap();
        assert_eq!(connected_events.len(), 1);
        match connected_events.into_iter().next().unwrap() {
            Accepted::Connected(stream, peer_addr) => {
                assert_eq!(peer_addr, client.local_addr().unwrap());
                acceptor.register(stream, None).unwrap();
            }
            _ => panic!("Expected Accepted::Connected"),
        }

        let events = acceptor.accept(500).unwrap();
        assert_eq!(events.len(), 1);

        match &events[0] {
            Accepted::Ready(stream, peer_addr, _, _) => {
                assert_eq!(*peer_addr, client.local_addr().unwrap());
                let mut stream_clone = stream.try_clone().unwrap();
                let mut buf = [0u8; 4];
                stream_clone.read_exact(&mut buf).unwrap();
                assert_eq!(&buf, b"ping");
            }
            _ => panic!("Expected Accepted::Ready"),
        }
    }

    #[test]
    fn test_acceptor_multiple_connections() {
        let listener = create_nonblocking_listener();
        let addr = listener.local_addr().unwrap();
        let sigset = SigSet::empty();
        let mut acceptor = PlatformAcceptor::new(&listener, &sigset).unwrap();

        let mut client1 = TcpStream::connect(addr).unwrap();
        let mut client2 = TcpStream::connect(addr).unwrap();
        client1.write_all(b"one").unwrap();
        client2.write_all(b"two").unwrap();

        let mut accepted_addrs = Vec::new();
        for _ in 0..4 {
            let events = acceptor.accept(500).unwrap();
            for event in events {
                match event {
                    Accepted::Connected(stream, _) => {
                        acceptor.register(stream, None).unwrap();
                    }
                    Accepted::Ready(_, peer_addr, _, _) => {
                        accepted_addrs.push(peer_addr);
                    }
                    _ => {}
                }
            }
            if accepted_addrs.len() == 2 {
                break;
            }
        }

        assert_eq!(accepted_addrs.len(), 2);
        assert!(accepted_addrs.contains(&client1.local_addr().unwrap()));
        assert!(accepted_addrs.contains(&client2.local_addr().unwrap()));
    }

    #[test]
    fn test_acceptor_signal() {
        let listener = create_nonblocking_listener();
        let mut sigset = SigSet::empty();
        sigset.add(Signal::SIGURG);
        sigset.thread_block().unwrap();

        let mut acceptor = PlatformAcceptor::new(&listener, &sigset).unwrap();

        send_test_signal(Signal::SIGURG);

        let events = acceptor.accept(500).unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Accepted::Signal(Signal::SIGURG))),
            "Expected Accepted::Signal(SIGURG)"
        );
    }

    #[test]
    fn test_acceptor_connection_and_signal() {
        let listener = create_nonblocking_listener();
        let addr = listener.local_addr().unwrap();
        let mut sigset = SigSet::empty();
        sigset.add(Signal::SIGWINCH);
        sigset.thread_block().unwrap();

        let mut acceptor = PlatformAcceptor::new(&listener, &sigset).unwrap();

        let _client = TcpStream::connect(addr).unwrap();
        send_test_signal(Signal::SIGWINCH);

        let mut got_connection = false;
        let mut got_signal = false;

        for _ in 0..4 {
            let events = acceptor.accept(500).unwrap();
            for event in events {
                match event {
                    Accepted::Connected(_, _) => got_connection = true,
                    Accepted::Signal(Signal::SIGWINCH) => got_signal = true,
                    _ => {}
                }
            }
            if got_connection && got_signal {
                break;
            }
        }

        assert!(got_connection, "Expected Accepted::Connected");
        assert!(got_signal, "Expected Accepted::Signal(SIGWINCH)");
    }

    #[test]
    fn test_acceptor_reregister_keepalive() {
        let listener = create_nonblocking_listener();
        let addr = listener.local_addr().unwrap();
        let sigset = SigSet::empty();
        let mut acceptor = PlatformAcceptor::new(&listener, &sigset).unwrap();

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"ping").unwrap();

        let connected_events = acceptor.accept(500).unwrap();
        assert_eq!(connected_events.len(), 1);
        match connected_events.into_iter().next().unwrap() {
            Accepted::Connected(stream, peer_addr) => {
                assert_eq!(peer_addr, client.local_addr().unwrap());
                acceptor.register(stream, None).unwrap();
            }
            _ => panic!("Expected Accepted::Connected"),
        }

        let events = acceptor.accept(500).unwrap();
        assert_eq!(events.len(), 1);

        let stream = match events.into_iter().next().unwrap() {
            Accepted::Ready(mut stream, peer_addr, _, _) => {
                assert_eq!(peer_addr, client.local_addr().unwrap());
                let mut buf = [0u8; 4];
                stream.read_exact(&mut buf).unwrap();
                assert_eq!(&buf, b"ping");
                stream
            }
            _ => panic!("Expected Accepted::Ready"),
        };

        acceptor.register(stream, None).unwrap();
        client.write_all(b"pong").unwrap();

        let events2 = acceptor.accept(500).unwrap();
        assert_eq!(events2.len(), 1);

        match events2.into_iter().next().unwrap() {
            Accepted::Ready(mut stream2, peer_addr, _, _) => {
                assert_eq!(peer_addr, client.local_addr().unwrap());
                let mut buf = [0u8; 4];
                stream2.read_exact(&mut buf).unwrap();
                assert_eq!(&buf, b"pong");
            }
            _ => panic!("Expected Accepted::Ready"),
        }
    }

    #[test]
    fn test_acceptor_data_and_complete_channel() {
        use crate::server::tcp::ConnectionLifetime;

        let listener = create_nonblocking_listener();
        let addr = listener.local_addr().unwrap();
        let sigset = SigSet::empty();
        let mut acceptor = PlatformAcceptor::new(&listener, &sigset).unwrap();

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"ping").unwrap();

        let connected_events = acceptor.accept(500).unwrap();
        assert_eq!(connected_events.len(), 1);
        match connected_events.into_iter().next().unwrap() {
            Accepted::Connected(stream, peer_addr) => {
                assert_eq!(peer_addr, client.local_addr().unwrap());
                acceptor.register(stream, Some(3)).unwrap();
            }
            _ => panic!("Expected Accepted::Connected"),
        }

        let events = acceptor.accept(500).unwrap();
        assert_eq!(events.len(), 1);
        let expected_peer = client.local_addr().unwrap();

        match events.into_iter().next().unwrap() {
            Accepted::Ready(stream, peer_addr, data, channel) => {
                assert_eq!(peer_addr, expected_peer);
                assert_eq!(data, 3);
                channel.complete(stream, ConnectionLifetime::Onetime);
            }
            _ => panic!("Expected Accepted::Ready"),
        }

        let completed_events = acceptor.accept(500).unwrap();
        assert_eq!(completed_events.len(), 1);
        match completed_events.into_iter().next().unwrap() {
            Accepted::Completed(stream, lifetime) => {
                assert_eq!(stream.peer_addr().unwrap(), expected_peer);
                assert_eq!(lifetime, ConnectionLifetime::Onetime);
            }
            _ => panic!("Expected Accepted::Completed"),
        }
    }
}
