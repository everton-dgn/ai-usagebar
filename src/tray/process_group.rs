//! A process and whatever it starts: an installed CLI is often a script that
//! runs the real one. All of it ends with the value that stands for it.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

pub(crate) const POLL: Duration = Duration::from_millis(100);

/// Why nobody waits for a process any longer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GaveUp {
    Canceled,
    TimedOut,
}

pub(crate) struct ProcessGroup {
    leader: Child,
    /// Whether the group is only this process's, or the one of this app.
    own: bool,
}

impl ProcessGroup {
    pub(crate) fn spawn(command: &mut Command) -> Option<Self> {
        use std::os::unix::process::CommandExt;
        Self::begin(command.process_group(0), true)
    }

    /// In the group of this process, for the copy of this app that runs inside
    /// the one of a CLI: whoever ends that one ends all of it.
    pub(crate) fn spawn_in_ours(command: &mut Command) -> Option<Self> {
        Self::begin(command, false)
    }

    fn begin(command: &mut Command, own: bool) -> Option<Self> {
        for secret in crate::vendor::vendor_secret_env_vars_to_remove(&[]) {
            command.env_remove(secret);
        }
        let command = command
            .stderr(Stdio::null())
            .current_dir(std::env::temp_dir());
        let leader = command.spawn().ok()?;
        Some(Self { leader, own })
    }

    pub(crate) fn child(&mut self) -> &mut Child {
        &mut self.leader
    }

    /// Whether the process succeeded, once it ends by itself.
    pub(crate) fn wait(&self, canceled: &AtomicBool, deadline: Instant) -> Result<bool, GaveUp> {
        loop {
            if let Some(success) = self.ended() {
                return Ok(success);
            }
            if canceled.load(Ordering::Relaxed) {
                return Err(GaveUp::Canceled);
            }
            if Instant::now() >= deadline {
                return Err(GaveUp::TimedOut);
            }
            std::thread::sleep(POLL);
        }
    }

    /// Looks without collecting the process: until `drop` does, its id cannot
    /// come to name another group.
    fn ended(&self) -> Option<bool> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let status = waitid(WaitId::Pid(self.id()?), options).ok()??;
        Some(status.exit_status() == Some(0))
    }

    fn id(&self) -> Option<Pid> {
        Pid::from_raw(self.leader.id().cast_signed())
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Also after the process ended: what it started may still run.
        match self.id() {
            Some(id) if self.own => {
                let _ = kill_process_group(id, Signal::KILL);
            }
            _ => {
                let _ = self.leader.kill();
            }
        }
        let _ = self.leader.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOON: Duration = Duration::from_secs(20);

    fn shell(script: &str) -> ProcessGroup {
        let mut command = Command::new("/bin/sh");
        ProcessGroup::spawn(command.args(["-c", script])).unwrap()
    }

    fn wait(group: &ProcessGroup, patience: Duration) -> Result<bool, GaveUp> {
        group.wait(&AtomicBool::new(false), Instant::now() + patience)
    }

    #[test]
    fn the_end_of_a_process_says_whether_it_succeeded() {
        assert_eq!(wait(&shell("exit 0"), SOON), Ok(true));
        assert_eq!(wait(&shell("exit 3"), SOON), Ok(false));
        assert_eq!(wait(&shell("kill -KILL $$"), SOON), Ok(false));
        let slow = shell("sleep 60");
        assert_eq!(wait(&slow, Duration::ZERO), Err(GaveUp::TimedOut));
        let canceled = AtomicBool::new(true);
        let late = Instant::now() + SOON;
        assert_eq!(slow.wait(&canceled, late), Err(GaveUp::Canceled));
    }

    #[test]
    fn the_keys_of_the_providers_stay_with_this_app() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "[ -z \"$OPENROUTER_API_KEY\" ] && [ -n \"$KEPT\" ]"]);
        command.env("OPENROUTER_API_KEY", "k").env("KEPT", "k");
        let group = ProcessGroup::spawn(&mut command).unwrap();
        assert_eq!(wait(&group, SOON), Ok(true));
    }

    #[test]
    fn a_process_in_the_group_of_this_one_ends_with_whoever_ends_that() {
        let group = |of| rustix::process::getpgid(of).unwrap();
        let mut command = Command::new("/bin/sleep");
        let ours = ProcessGroup::spawn_in_ours(command.arg("60")).unwrap();
        let id = ours.id().unwrap();
        assert_eq!(group(Some(id)), group(None));
        // By itself it leaves the rest of the group, this test, alone.
        let begun = Instant::now();
        drop(ours);
        assert!(begun.elapsed() < SOON);
        assert!(rustix::process::test_kill_process(id).is_err());
        assert_ne!(group(shell("sleep 60").id()), group(None));
    }

    #[test]
    fn what_a_process_started_ends_with_it_however_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        for (name, ending) in [("done", "exit 0"), ("failed", "exit 1"), ("slow", "wait")] {
            let file = dir.path().join(name);
            let group = shell(&format!(
                "sleep 60 & echo $! > '{}'; {ending}",
                file.display()
            ));
            let limit = Instant::now() + SOON;
            let id = loop {
                match std::fs::read_to_string(&file) {
                    Ok(id) if id.ends_with('\n') => break id,
                    _ => assert!(Instant::now() < limit, "{name} never started"),
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            if name != "slow" {
                assert_eq!(wait(&group, SOON), Ok(name == "done"));
            }
            let started = Pid::from_raw(id.trim().parse().unwrap()).unwrap();
            let runs = || rustix::process::test_kill_process(started).is_ok();
            assert!(runs(), "{name}: it must outlive the process");
            drop(group);
            while runs() {
                assert!(Instant::now() < limit, "{name}: {id} still runs");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
