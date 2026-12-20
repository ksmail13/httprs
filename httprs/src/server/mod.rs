use std::fmt::Display;

use crate::{
    server::tcp::ConnectionLifetime,
    worker::{AnyWorker, WorkerGroup, helper::ProcessManager, manager::WorkerManager},
};

pub mod acceptor;
pub mod manager;
pub mod tcp;

pub struct ServerWorkerInfo<'a> {
    pub worker_count: u32,
    pub worker: &'a (dyn AnyWorker + 'a),
}

pub struct ServerArgs<'a> {
    pub worker_infos: Vec<ServerWorkerInfo<'a>>,
    pub timeout_ms: u64,
}

pub struct Server<'a> {
    config: ServerArgs<'a>,
}

impl<'a> Server<'a> {
    pub fn new(config: ServerArgs<'a>) -> Self {
        Self { config }
    }

    pub fn open_server(&mut self) {
        let config = &self.config;

        let group: Vec<WorkerGroup> = config
            .worker_infos
            .iter()
            .map(|i| WorkerGroup::new(i.worker_count, i.worker))
            .collect();

        let manager = WorkerManager::new(group, ProcessManager {});
        let mut group_list = manager.start();

        manager.run(&mut group_list);
    }
}

#[derive(Debug, PartialEq)]
#[allow(dead_code)]
pub enum Error {
    ParseFail(ConnectionLifetime, String),
    IoFail(ConnectionLifetime, String),
    EOF,
}

impl std::error::Error for Error {}

impl Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParseFail(_, m) => write!(f, "ParseFail : {}", m),
            Self::IoFail(_, m) => write!(f, "IoFail : {}", m),
            Self::EOF => write!(f, "EOF"),
        }
    }
}

impl Into<ConnectionLifetime> for Error {
    fn into(self) -> ConnectionLifetime {
        match self {
            Self::ParseFail(lt, _) => lt,
            Self::IoFail(lt, _) => lt,
            Self::EOF => ConnectionLifetime::Onetime,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
