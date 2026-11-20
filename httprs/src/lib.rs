use std::time::Duration;

pub mod http;
pub mod server;
pub mod util;
pub mod worker;

use crate::{
    http::{Http1, handler::Handler},
    server::{Server, ServerArgs, ServerWorkerInfo, tcp::TcpWorker},
};

pub struct Httprs<T: Handler> {
    pub process_cnt: u32,
    pub thread_cnt: u32,

    pub host: String,
    pub port: u16,

    pub max_header_size: usize,

    pub read_timeout: Duration,
    pub write_timeout: Duration,

    pub handler: T,
}

impl<T> Httprs<T>
where
    T: Handler,
{
    pub fn run<'a>(&'a self) -> Result<(), String> {
        let processor = Http1::new(self.max_header_size, &self.handler);
        let worker = TcpWorker::new(
            self.read_timeout,
            format!("{}:{}", self.host, self.port),
            &processor,
        );
        let worker_infos = vec![ServerWorkerInfo {
            worker_count: self.process_cnt,
            worker: &worker,
        }];

        let mut server = Server::new(ServerArgs {
            worker_infos: worker_infos,
            timeout_ms: self.read_timeout.as_millis() as u64,
        });

        server.open_server();
        Ok(())
    }
}
