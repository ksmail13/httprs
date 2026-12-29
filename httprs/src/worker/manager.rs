use nix::{Error, errno::Errno, unistd::Pid};

use crate::worker::{WorkerGroup, error::WaitError, helper::ChildManager};

pub struct WorkerManager<'a, T: ChildManager> {
    groups: Vec<WorkerGroup<'a>>,
    manager: T,
}

impl<'a, T: ChildManager> WorkerManager<'a, T> {
    pub fn new(groups: Vec<WorkerGroup<'a>>, manager: T) -> Self {
        return Self {
            groups: groups,
            manager: manager,
        };
    }

    pub fn start(&self) -> Vec<(&WorkerGroup<'a>, Vec<Pid>)> {
        let mut vec = vec![];
        for g in &self.groups {
            let mut pids = vec![];
            let mut remain = g.count;
            while remain > 0 {
                match self.manager.make_child(&g) {
                    Ok(pid) => {
                        pids.push(pid);
                        remain -= 1;
                    }
                    Err(e) => {
                        log::error!("fork failed: {e}");
                    }
                }
            }
            vec.push((g, pids));
        }

        return vec;
    }

    fn collect_and_fork(
        &self,
        group: &WorkerGroup<'a>,
        pids: &mut Vec<Pid>,
        pid: Pid,
    ) -> Result<Option<Pid>, Error> {
        let idx: Option<usize> = pids.iter().position(|p| p.as_raw() == pid.as_raw());

        if idx.is_none() {
            return Ok(None);
        }

        pids.remove(idx.unwrap());
        return self.manager.make_child(group).map(|p: Pid| Some(p));
    }

    pub fn run(&self, vec: &mut Vec<(&WorkerGroup<'a>, Vec<Pid>)>) {
        if let Err(e) = self.manager.register_signal() {
            log::error!(target: "WorkerManager.run", "sigaction failed: {e}");
        }

        while self.manager.is_running() {
            match self.manager.wait() {
                Ok(pid) => {
                    for (g, pids) in &mut *vec {
                        match self.collect_and_fork(g, pids, pid) {
                            Ok(Some(pid)) => pids.push(pid),
                            Ok(None) => {
                                log::trace!(target:"WorkerManager.run", "pid[{pid}] is not in group")
                            }
                            Err(err) => {
                                log::error!(target: "WorkerManager.run", "fork failed {err}")
                            }
                        }
                    }
                }
                Err(WaitError::WaitFailed(e)) => match e {
                    Errno::EINTR => log::trace!("process over"),
                    Errno::ECHILD => (),
                    _ => log::error!(target: "WorkerManager.run", "wait failed {e}"),
                },
                Err(WaitError::ErrorExit(pid, err)) => {
                    log::error!(target: "WorkerManager.run", "Child[{}] killed by error[{}]", pid, err);
                    for (g, pids) in &mut *vec {
                        match self.collect_and_fork(g, pids, pid) {
                            Ok(Some(pid)) => pids.push(pid),
                            Ok(None) => {
                                log::trace!(target:"WorkerManager.run", "pid[{pid}] is not in group")
                            }
                            Err(err) => {
                                log::error!(target: "WorkerManager.run", "fork failed {err}")
                            }
                        }
                    }
                }
                Err(e) => {
                    log::error!(target: "WorkerManager.run", "wait error {e}");
                    return;
                }
            }
        }

        log::trace!("loop out");

        for (_, pids) in vec {
            let pid_len = pids.len();
            for pid in pids {
                let result = self.manager.kill(*pid);
                if result.is_err() {
                    log::trace!("kill child[{pid}] failed")
                }
            }

            for _ in 0..pid_len {
                match self.manager.wait() {
                    Ok(_) => (),
                    Err(e) => log::error!("wait failed {e}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
    };

    use crate::worker::Worker;

    use super::*;

    struct DummyWorker;

    impl Worker for DummyWorker {
        type Context = ();

        fn init(&self) -> Self::Context {}

        fn run(&self, _: &mut Self::Context) {}

        fn cleanup(&self, _: &mut Self::Context) {}
    }

    struct MockChildManager {
        next_pid: Cell<i32>,
        make_child_results: RefCell<VecDeque<Result<Pid, Errno>>>,
        wait_events: RefCell<VecDeque<(Result<Pid, WaitError>, bool)>>,
        running: Cell<bool>,
        signal_registered: Cell<bool>,
        killed: RefCell<Vec<Pid>>,
        wait_count: Cell<usize>,
    }

    impl MockChildManager {
        fn new(
            start_pid: i32,
            make_child_results: Vec<Result<Pid, Errno>>,
            wait_events: Vec<(Result<Pid, WaitError>, bool)>,
        ) -> Self {
            Self {
                next_pid: Cell::new(start_pid),
                make_child_results: RefCell::new(make_child_results.into()),
                wait_events: RefCell::new(wait_events.into()),
                running: Cell::new(true),
                signal_registered: Cell::new(false),
                killed: RefCell::new(Vec::new()),
                wait_count: Cell::new(0),
            }
        }
    }

    impl ChildManager for MockChildManager {
        fn make_child(&self, _: &WorkerGroup) -> Result<Pid, Errno> {
            if let Some(scripted) = self.make_child_results.borrow_mut().pop_front() {
                return scripted;
            }
            let pid = self.next_pid.get();
            self.next_pid.set(pid + 1);
            Ok(Pid::from_raw(pid))
        }

        fn wait(&self) -> Result<Pid, WaitError> {
            if let Some((event, stop_running_after)) = self.wait_events.borrow_mut().pop_front() {
                if stop_running_after {
                    self.running.set(false);
                }
                return event;
            }
            self.wait_count.set(self.wait_count.get() + 1);
            Ok(Pid::from_raw(0))
        }

        fn kill(&self, pid: Pid) -> Result<Pid, Errno> {
            self.killed.borrow_mut().push(pid);
            Ok(pid)
        }

        fn register_signal(&self) -> Result<(), Errno> {
            self.signal_registered.set(true);
            Ok(())
        }

        fn is_running(&self) -> bool {
            self.running.get()
        }
    }

    #[test]
    fn test_manager() {
        let worker = DummyWorker;
        let group = WorkerGroup::new(2, &worker);
        let mock = MockChildManager::new(
            100,
            vec![Err(Errno::EAGAIN)],
            vec![
                (Ok(Pid::from_raw(100)), false),
                (Err(WaitError::ErrorExit(Pid::from_raw(101), 1)), false),
                (Err(WaitError::WaitFailed(Errno::EINTR)), true),
            ],
        );

        let manager = WorkerManager::new(vec![group], mock);
        let mut group_vec = manager.start();
        assert_eq!(group_vec[0].1, vec![Pid::from_raw(100), Pid::from_raw(101)]);

        manager.run(&mut group_vec);

        assert!(manager.manager.signal_registered.get());
        assert_eq!(group_vec[0].1, vec![Pid::from_raw(102), Pid::from_raw(103)]);
        assert_eq!(
            *manager.manager.killed.borrow(),
            vec![Pid::from_raw(102), Pid::from_raw(103)]
        );
        assert_eq!(manager.manager.wait_count.get(), 2);
    }
}
