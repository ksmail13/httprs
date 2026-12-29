use std::{
    process::exit,
    sync::atomic::{AtomicBool, Ordering},
};

use nix::{
    errno::Errno,
    sys::{
        signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, sigaction},
        wait::{WaitStatus, wait},
    },
    unistd::{ForkResult, Pid, fork},
};

use crate::worker::{WorkerGroup, error::WaitError};

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn sigint_handler(_: i32) {
    RUNNING.store(false, Ordering::Relaxed);
}

pub trait ChildManager {
    fn make_child(&self, group: &WorkerGroup) -> Result<Pid, Errno>;
    fn wait(&self) -> Result<Pid, WaitError>;
    fn kill(&self, pid: Pid) -> Result<Pid, Errno>;
    fn register_signal(&self) -> Result<(), Errno>;
    fn is_running(&self) -> bool;
}

pub struct ProcessManager;

impl ChildManager for ProcessManager {
    fn make_child(&self, group: &WorkerGroup) -> Result<Pid, Errno> {
        return match unsafe { fork() } {
            Ok(ForkResult::Parent { child }) => Ok(child),
            Ok(ForkResult::Child) => {
                let mut ctx = group.worker.init();
                group.worker.run(&mut ctx);
                group.worker.cleanup(&mut ctx);
                exit(0);
            }
            Err(err) => Err(err),
        };
    }

    fn wait(&self) -> Result<Pid, WaitError> {
        let wait_result = wait();
        return match wait_result {
            Ok(WaitStatus::Exited(pid, excode)) => {
                if excode == 0 {
                    Ok(pid)
                } else {
                    Err(WaitError::ErrorExit(pid, excode))
                }
            }
            Ok(ws) => Err(WaitError::NotExited(ws)),
            Err(e) => Err(WaitError::WaitFailed(e)),
        };
    }

    fn kill(&self, pid: Pid) -> Result<Pid, Errno> {
        log::trace!(target: "WorkerCleaner.kill", "kill {pid}");
        return kill(pid, Signal::SIGINT).map(|_| pid);
    }

    fn register_signal(&self) -> Result<(), Errno> {
        RUNNING.store(true, Ordering::Relaxed);
        let mut sigset = SigSet::empty();
        sigset.add(Signal::SIGINT);
        unsafe {
            sigaction(
                Signal::SIGINT,
                &SigAction::new(
                    SigHandler::Handler(sigint_handler),
                    SaFlags::SA_ONSTACK,
                    sigset,
                ),
            )
        }
        .map(|_| ())
    }

    fn is_running(&self) -> bool {
        RUNNING.load(Ordering::Relaxed)
    }
}
