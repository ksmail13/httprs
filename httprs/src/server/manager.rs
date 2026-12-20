use std::{
    collections::HashMap,
    net::TcpStream,
    os::fd::{AsRawFd, FromRawFd, RawFd},
    time::{Duration, Instant},
};

pub struct ConnectionManager {
    lifetime: Duration,
    connection_list: HashMap<RawFd, Instant>,
}

impl ConnectionManager {
    pub fn new(lifetime: Duration) -> Self {
        return Self {
            lifetime,
            connection_list: HashMap::new(),
        };
    }

    pub fn update(&mut self, tcp_stream: &TcpStream) {
        self.update_with_time(tcp_stream, self.lifetime);
    }

    pub fn update_with_time(&mut self, tcp_stream: &TcpStream, d: Duration) {
        self.connection_list
            .insert(tcp_stream.as_raw_fd(), Instant::now() + d);
    }

    pub fn remove(&mut self, tcp_stream: &TcpStream) {
        self.connection_list.remove(&tcp_stream.as_raw_fd());
    }

    pub fn get_expired(&mut self) -> Vec<TcpStream> {
        let now = Instant::now();
        let mut expired = Vec::new();
        self.connection_list.retain(|&fd, &mut expire_at| {
            if expire_at < now {
                expired.push(unsafe { TcpStream::from_raw_fd(fd) });
                false
            } else {
                true
            }
        });
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::fd::IntoRawFd;
    use std::thread;

    fn create_tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn test_connection_not_expired_before_lifetime() {
        let (_client, server) = create_tcp_pair();
        let mut cm = ConnectionManager::new(Duration::from_secs(5));
        cm.update(&server);

        let expired = cm.get_expired();
        let count = expired.into_iter().map(|s| s.into_raw_fd()).count();
        assert_eq!(count, 0);

        cm.remove(&server);
    }

    #[test]
    fn test_connection_expired_after_lifetime_and_removed() {
        let (_client, server) = create_tcp_pair();
        let mut cm = ConnectionManager::new(Duration::from_millis(50));
        let raw_fd = server.as_raw_fd();
        cm.update(&server);
        // Transfer fd ownership out of `server` so only `get_expired()` drops it.
        let _ = server.into_raw_fd();

        thread::sleep(Duration::from_millis(80));

        let expired = cm.get_expired();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].as_raw_fd(), raw_fd);

        // Keep `expired` alive so OS doesn't reuse `raw_fd` before checking `get_expired()` again.
        let expired_again = cm.get_expired();
        let dup_count = expired_again.into_iter().map(|s| s.into_raw_fd()).count();
        assert_eq!(
            dup_count, 0,
            "expired connections must be removed from ConnectionManager after get_expired()"
        );
    }

    #[test]
    fn test_connection_update_extends_lifetime() {
        let (_client, server) = create_tcp_pair();
        let mut cm = ConnectionManager::new(Duration::from_millis(120));
        cm.update(&server);

        thread::sleep(Duration::from_millis(70));
        cm.update(&server);

        thread::sleep(Duration::from_millis(70));

        let expired = cm.get_expired();
        let count = expired.into_iter().map(|s| s.into_raw_fd()).count();
        assert_eq!(count, 0, "refreshed connection should not expire early");

        cm.remove(&server);
    }

    #[test]
    fn test_connection_remove_prevents_expiration() {
        let (_client, server) = create_tcp_pair();
        let mut cm = ConnectionManager::new(Duration::from_millis(50));
        cm.update(&server);
        cm.remove(&server);

        thread::sleep(Duration::from_millis(80));

        let expired = cm.get_expired();
        let count = expired.into_iter().map(|s| s.into_raw_fd()).count();
        assert_eq!(count, 0);
    }
}
