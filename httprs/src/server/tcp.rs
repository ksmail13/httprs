use std::{
    fmt::Display,
    io::ErrorKind,
    net::{SocketAddr, TcpListener, TcpStream},
    os::fd::AsRawFd,
    time::Duration,
};

use nix::sys::signal::{SigSet, Signal::SIGINT};
use socket2::{Domain, Protocol, Socket, Type};

#[cfg(any(target_os = "macos"))]
use crate::server::acceptor::KqueueAcceptor;

#[cfg(any(target_os = "linux"))]
use crate::server::acceptor::EpollAcceptor;

use crate::server::{
    Error,
    acceptor::{
        Accepted::{self},
        Acceptor, AcceptorData,
    },
    manager::ConnectionManager,
};
use crate::worker::Worker;

fn register_signal() -> SigSet {
    let mut sigset = SigSet::empty();

    sigset.add(SIGINT);
    sigset.thread_block().expect("Signal must block");
    return sigset;
}

pub struct TcpWorker<'a> {
    timeout: Duration,
    tcp_process: &'a (dyn Process + 'a),
    host: String,
    default_lifetime: ConnectionLifetime,
}

pub struct TcpWorkerContext {
    pub listener: TcpListener,
    pub sigset: SigSet,
}

impl Worker for TcpWorker<'_> {
    type Context = TcpWorkerContext;

    fn run(&self, context: &mut Self::Context) {
        #[cfg(any(target_os = "linux"))]
        let mut acceptor = EpollAcceptor::new(&context.listener, &context.sigset).unwrap();

        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        let mut acceptor = KqueueAcceptor::new(&context.listener, &context.sigset).unwrap();

        self.run_with_acceptor(&mut acceptor);
    }

    fn init(&self) -> Self::Context {
        let pid = nix::unistd::getpid();
        let process = &self.tcp_process.name();
        log::trace!(target: "TcpWorker.init", "TcpWorker start[{pid}:{process}]");
        log::debug!(target: "TcpWorker.new", "TcpWorker start host: {}", &self.host);

        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        socket
            .set_nonblocking(true)
            .and_then(|_| socket.set_reuse_address(true))
            .and_then(|_| socket.set_reuse_port(true))
            .and_then(|_| {
                self.host
                    .parse::<SocketAddr>()
                    .map_err(|e| std::io::Error::new(ErrorKind::AddrNotAvailable, e))
            })
            .and_then(|addr| socket.bind(&addr.into()))
            .and_then(|_| socket.listen(128))
            .unwrap();
        let listener = socket.into();

        let sigset = register_signal();

        return Self::Context { listener, sigset };
    }

    fn cleanup(&self, _: &mut Self::Context) {
        let pid = nix::unistd::getpid();
        let process = &self.tcp_process.name();
        log::trace!(target: "TcpWorker.cleanup", "TcpWorker stop[{pid}:{process}]");
    }
}

impl<'a> TcpWorker<'a> {
    pub fn new(
        timeout: Duration,
        host: String,
        tcp_process: &'a (dyn Process + 'a),
        keep_alive: ConnectionLifetime,
    ) -> Self {
        return Self {
            timeout,
            tcp_process,
            host,
            default_lifetime: keep_alive,
        };
    }

    pub(crate) fn run_with_acceptor<A: Acceptor>(&self, acceptor: &mut A) {
        let mut cm = match self.default_lifetime {
            ConnectionLifetime::Time(d, _) => ConnectionManager::new(d),
            ConnectionLifetime::Onetime => ConnectionManager::new(Duration::from_secs(1)),
        };

        loop {
            match acceptor.accept(1000 as u16) {
                Ok(accepted) => {
                    log::trace!(target: "TcpWorker::run", "Accepted event: {}", &accepted.len());
                    for event in accepted {
                        match event {
                            Accepted::Ready(stream, addr, data, channel) => {
                                cm.remove(&stream);
                                let lifetime = match self.tcp_process.process(
                                    &stream,
                                    &addr,
                                    if data > 0 { Some(data) } else { None },
                                ) {
                                    Ok(res) => {
                                        log::info!("{} r:{} o:{}", addr, res.readed, res.written);
                                        res.lifetime
                                    }
                                    Err(err) => {
                                        if err != Error::EOF {
                                            log::warn!("process failed {:?}", err);
                                        }
                                        err.into()
                                    }
                                };
                                channel.complete(stream, lifetime);
                            }
                            Accepted::Completed(stream, lifetime) => {
                                match lifetime {
                                    ConnectionLifetime::Onetime => {
                                        log::trace!("{:?} closing", &stream.peer_addr());
                                        cm.remove(&stream);
                                        drop(stream);
                                    }
                                    ConnectionLifetime::Time(d, data) => {
                                        cm.update_with_time(&stream, d);
                                        if let Err((stream, e)) = acceptor.register(stream, data) {
                                            log::warn!("reregister failed {:?}", e);
                                            cm.remove(&stream);
                                        }
                                    }
                                };
                            }
                            Accepted::Signal(signal) => {
                                log::trace!(target: "TcpWorker::run", "Signal received {:?}", signal);
                                return;
                            }
                            Accepted::Connected(stream, addr) => {
                                let _ = stream.set_write_timeout(Some(self.timeout));
                                let _ = stream.set_read_timeout(Some(self.timeout));
                                log::trace!(target: "TcpWorker::run", "Connected: {}", addr);
                                cm.update(&stream);
                                if let Err((stream, e)) = acceptor.register(stream, None) {
                                    log::warn!("register failed {:?}", e);
                                    cm.remove(&stream);
                                }
                            }
                            Accepted::Timeout => (),
                        }
                    }
                    for expired in cm.get_expired() {
                        log::trace!(
                            target: "TcpWorker::run",
                            "Closing expired connection fd: {}",
                            expired.as_raw_fd()
                        );
                        drop(expired);
                    }
                }
                Err(err) => {
                    log::trace!(target: "TcpWorker::run", "Accept failed: {}", err);
                    return;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConnectionLifetime {
    Onetime,
    Time(Duration, Option<AcceptorData>),
}

#[derive(Debug)]
pub struct ProcessResult {
    pub readed: usize,
    pub written: usize,
    pub lifetime: ConnectionLifetime,
}

#[allow(dead_code)]
pub trait Process {
    fn process(
        &self,
        stream: &TcpStream,
        client_addr: &SocketAddr,
        data: Option<AcceptorData>,
    ) -> Result<ProcessResult, Error>;

    fn name(&self) -> String {
        return "process".to_string();
    }
}

impl Display for dyn Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        return f.write_str(&self.name());
    }
}

#[cfg(test)]
mod test {
    use std::{
        io::{self, ErrorKind, Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::Mutex,
        thread,
        time::{Duration, Instant},
    };

    use nix::sys::signal::Signal;

    use crate::server::{
        Error,
        acceptor::{
            AcceptorData,
            mock::{MockAcceptor, MockAcceptorHandle},
        },
        tcp::{ConnectionLifetime, Process, ProcessResult, TcpWorker},
    };

    #[test]
    fn success() {
        let process = EchoProcess {
            prefix: Some("test".to_string()),
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let local_addr = listener.local_addr().unwrap();

        let t = std::thread::spawn(move || {
            let (stream, remote_addr) = listener.accept().unwrap();
            process.process(&stream, &remote_addr, None)
        });

        let mut client = std::net::TcpStream::connect(local_addr).unwrap();
        let _ = client.set_read_timeout(Some(std::time::Duration::from_secs(1)));

        let written = client.write("echo".as_bytes()).unwrap();
        let _ = client.flush();

        let mut v = vec![0; written + 6];
        client.read_exact(&mut v).unwrap();
        let received = String::from_utf8_lossy(&v);
        println!("received : {}", received);
        assert_eq!("test: echo".to_string(), received);

        drop(client);

        let result = t.join().unwrap().unwrap();
        assert_eq!(result.readed, 4);
        assert_eq!(result.written, 4);
    }

    #[derive(Debug)]
    #[allow(dead_code)]
    pub struct EchoProcess {
        pub prefix: Option<String>,
    }

    impl Process for EchoProcess {
        fn process(
            &self,
            mut stream: &std::net::TcpStream,
            client: &SocketAddr,
            _data: Option<AcceptorData>,
        ) -> Result<ProcessResult, Error> {
            let pid = nix::unistd::getpid();
            let mut all_readed = 0;
            let mut all_writed = 0;

            let mut bufs: Vec<u8> = vec![0; 1024];

            loop {
                let read_result = stream.read(&mut bufs);

                let echo_result = match read_result {
                    Ok(readed) => {
                        if readed == 0 {
                            break;
                        }
                        all_readed += readed;
                        if let Some(prefix) = &self.prefix {
                            let _ = stream.write(prefix.as_bytes());
                            let _ = stream.write(": ".as_bytes());
                        }

                        let received = &bufs[..readed];

                        log::debug!(
                            "Echo server received : {}",
                            String::from_utf8(received.to_vec()).unwrap()
                        );
                        stream.write(received)
                    }
                    Err(ref read_err) if read_err.kind() == ErrorKind::WouldBlock => Ok(0),
                    Err(ref read_err) => {
                        match read_err.kind() {
                            ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset => break,
                            _ => {
                                log::error!(target: "MainWorker.process", "Read error: {}", read_err.kind())
                            }
                        };
                        stream.write_fmt(format_args!("{read_err}")).map(|_| 0)
                    }
                };

                if echo_result.is_err() {
                    break;
                }

                let _ = stream.flush();

                all_writed += echo_result.unwrap();
            }

            log::info!(target:"access log", "{pid} {client} {all_readed} {all_writed}");

            return Ok(ProcessResult {
                readed: all_readed,
                written: all_writed,
                lifetime: ConnectionLifetime::Onetime,
            });
        }

        fn name(&self) -> String {
            return "EchoProcess".to_string();
        }
    }

    fn read_line_raw<R: Read>(stream: &mut R) -> io::Result<String> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => {
                    return String::from_utf8(buf)
                        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e));
                }
                Ok(_) => {
                    buf.push(byte[0]);
                    if byte[0] == b'\n' {
                        return String::from_utf8(buf)
                            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    struct LineProcess {
        response_lifetime: ConnectionLifetime,
        handled: Mutex<Vec<(SocketAddr, String)>>,
    }

    impl LineProcess {
        fn new(response_lifetime: ConnectionLifetime) -> Self {
            Self {
                response_lifetime,
                handled: Mutex::new(Vec::new()),
            }
        }
    }

    impl Process for LineProcess {
        fn process(
            &self,
            stream: &TcpStream,
            client_addr: &SocketAddr,
            _data: Option<AcceptorData>,
        ) -> Result<ProcessResult, Error> {
            let mut stream_ref = stream;
            let line = read_line_raw(&mut stream_ref)
                .map_err(|e| Error::IoFail(ConnectionLifetime::Onetime, e.to_string()))?;

            if line.is_empty() {
                return Err(Error::IoFail(
                    ConnectionLifetime::Onetime,
                    "eof".to_string(),
                ));
            }

            self.handled
                .lock()
                .unwrap()
                .push((*client_addr, line.clone()));

            if line == "CLOSE\n" {
                stream_ref
                    .write_all(b"BYE\n")
                    .and_then(|_| stream_ref.flush())
                    .map_err(|e| Error::IoFail(ConnectionLifetime::Onetime, e.to_string()))?;
                return Ok(ProcessResult {
                    readed: line.len(),
                    written: 4,
                    lifetime: ConnectionLifetime::Onetime,
                });
            }

            if line == "ERROR_CLOSE\n" {
                return Err(Error::ParseFail(
                    ConnectionLifetime::Onetime,
                    "bad request".to_string(),
                ));
            }

            let resp = format!("ACK:{}", line);
            stream_ref
                .write_all(resp.as_bytes())
                .and_then(|_| stream_ref.flush())
                .map_err(|e| Error::IoFail(ConnectionLifetime::Onetime, e.to_string()))?;

            Ok(ProcessResult {
                readed: line.len(),
                written: resp.len(),
                lifetime: self.response_lifetime,
            })
        }

        fn name(&self) -> String {
            "LineProcess".to_string()
        }
    }

    fn create_tcp_pair() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, client_addr) = listener.accept().unwrap();

        let timeout = Some(Duration::from_secs(2));
        client.set_read_timeout(timeout).unwrap();
        client.set_write_timeout(timeout).unwrap();

        (client, server, client_addr)
    }

    fn run_with_mock_worker<F>(
        process: &LineProcess,
        timeout: Duration,
        default_lifetime: ConnectionLifetime,
        client_fn: F,
    ) where
        F: FnOnce(&MockAcceptorHandle),
    {
        let (mut acceptor, handle) = MockAcceptor::new();

        thread::scope(|s| {
            let worker_thread = s.spawn(move || {
                let worker = TcpWorker::new(
                    timeout,
                    "127.0.0.1:0".to_string(),
                    process,
                    default_lifetime,
                );
                worker.run_with_acceptor(&mut acceptor);
            });

            client_fn(&handle);
            handle.signal(Signal::SIGINT);
            worker_thread.join().unwrap();
        });
    }

    #[test]
    fn test_worker_onetime_closes_after_single_request() {
        let process = LineProcess::new(ConnectionLifetime::Onetime);

        run_with_mock_worker(
            &process,
            Duration::from_secs(2),
            ConnectionLifetime::Onetime,
            |handle| {
                let (mut client1, server1, client_addr1) = create_tcp_pair();
                handle.connect(server1, client_addr1);
                assert_eq!(handle.wait_registered(), None);

                client1.write_all(b"hello\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client1).unwrap(), "ACK:hello\n");

                let start = Instant::now();
                let mut eof_buf = [0u8; 1];
                let n = client1.read(&mut eof_buf).unwrap();
                assert_eq!(n, 0, "expected EOF after onetime request");
                assert!(
                    start.elapsed() < Duration::from_millis(500),
                    "connection should close immediately without waiting for timeout"
                );

                let (mut client2, server2, client_addr2) = create_tcp_pair();
                handle.connect(server2, client_addr2);
                assert_eq!(handle.wait_registered(), None);

                client2.write_all(b"world\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client2).unwrap(), "ACK:world\n");
                assert_eq!(client2.read(&mut eof_buf).unwrap(), 0);
            },
        );

        let handled = process.handled.lock().unwrap();
        assert_eq!(handled.len(), 2);
        assert_ne!(handled[0].0, handled[1].0);
    }

    #[test]
    fn test_worker_reuses_connection_until_onetime_close() {
        let process = LineProcess::new(ConnectionLifetime::Time(Duration::from_secs(5), None));
        let mut expected_client_addr = None;

        run_with_mock_worker(
            &process,
            Duration::from_secs(2),
            ConnectionLifetime::Time(Duration::from_secs(5), None),
            |handle| {
                let (mut client, server, client_addr) = create_tcp_pair();
                expected_client_addr = Some(client_addr);
                handle.connect(server, client_addr);
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"req1\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client).unwrap(), "ACK:req1\n");
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"req2\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client).unwrap(), "ACK:req2\n");
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"req3\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client).unwrap(), "ACK:req3\n");
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"CLOSE\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client).unwrap(), "BYE\n");

                let mut eof_buf = [0u8; 1];
                assert_eq!(client.read(&mut eof_buf).unwrap(), 0);
            },
        );

        let client_addr = expected_client_addr.unwrap();
        let handled = process.handled.lock().unwrap();
        assert_eq!(handled.len(), 4);
        assert!(handled.iter().all(|(addr, _)| *addr == client_addr));
    }

    #[test]
    fn test_worker_expires_idle_reused_connection() {
        let lifetime = Duration::from_millis(100);
        let process = LineProcess::new(ConnectionLifetime::Time(lifetime, None));
        let mut expected_client_addr = None;

        run_with_mock_worker(
            &process,
            Duration::from_secs(2),
            ConnectionLifetime::Time(lifetime, None),
            |handle| {
                let (mut client, server, client_addr) = create_tcp_pair();
                expected_client_addr = Some(client_addr);
                handle.connect(server, client_addr);
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"ping1\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client).unwrap(), "ACK:ping1\n");
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"ping2\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client).unwrap(), "ACK:ping2\n");
                assert_eq!(handle.wait_registered(), None);

                thread::sleep(lifetime + Duration::from_millis(30));
                handle.timeout();

                let mut eof_buf = [0u8; 1];
                assert_eq!(
                    client.read(&mut eof_buf).unwrap(),
                    0,
                    "idle reused connection should be closed after expiration"
                );
            },
        );

        let client_addr = expected_client_addr.unwrap();
        let handled = process.handled.lock().unwrap();
        assert_eq!(handled.len(), 2);
        assert!(handled.iter().all(|(addr, _)| *addr == client_addr));
    }

    #[test]
    fn test_worker_closes_reused_connection_on_process_error() {
        let process = LineProcess::new(ConnectionLifetime::Time(Duration::from_secs(5), None));

        run_with_mock_worker(
            &process,
            Duration::from_secs(2),
            ConnectionLifetime::Time(Duration::from_secs(5), None),
            |handle| {
                let (mut client, server, client_addr) = create_tcp_pair();
                handle.connect(server, client_addr);
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"ok\n").unwrap();
                handle.ready();
                assert_eq!(read_line_raw(&mut client).unwrap(), "ACK:ok\n");
                assert_eq!(handle.wait_registered(), None);

                client.write_all(b"ERROR_CLOSE\n").unwrap();
                handle.ready();
                let mut eof_buf = [0u8; 1];
                assert_eq!(
                    client.read(&mut eof_buf).unwrap(),
                    0,
                    "connection should close on process error"
                );
            },
        );
    }
}
