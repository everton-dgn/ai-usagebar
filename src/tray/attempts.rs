//! The sign-ins under way, by report entry, each in a thread of its own.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// One sign-in under way. Setting it gives up on that one, and only that one.
pub(crate) type Attempt = Arc<AtomicBool>;

/// The vendor of the report entry `id`.
pub(crate) fn vendor_of(id: &str) -> &str {
    id.split('@').next().unwrap_or(id)
}

const CLAUDE: &str = "anthropic";
const CODEX: &str = "openai";

#[derive(Default)]
pub(crate) struct Attempts {
    latest: HashMap<String, (Attempt, Option<JoinHandle<()>>)>,
    /// Every thread holds a copy until it ends, also one that another thread
    /// waits for.
    running: Arc<()>,
}

impl Attempts {
    /// Run `sign_in` for the entry `id`, once the ones it replaces are over.
    /// Whether it started.
    pub(crate) fn start(
        &mut self,
        id: &str,
        sign_in: impl FnOnce(Attempt) + Send + 'static,
    ) -> bool {
        // Codex always listens on the same local port for the end of a sign-in.
        let codex = vendor_of(id) == CODEX;
        let replaced = self.give_up(|other| other == id || (codex && vendor_of(other) == CODEX));
        let attempt = Attempt::default();
        let own = attempt.clone();
        let running = self.running.clone();
        let spawned = std::thread::Builder::new()
            .name("ai-usagebar-tray-sign-in".into())
            .spawn(move || {
                join(replaced);
                sign_in(own);
                drop(running);
            });
        let Ok(thread) = spawned else {
            return false;
        };
        self.latest.insert(id.to_owned(), (attempt, Some(thread)));
        true
    }

    /// Give up on the sign-ins of the entries that `which` picks. Their CLIs are
    /// gone when the threads are, unless an earlier call has those.
    pub(crate) fn give_up(&mut self, which: impl Fn(&str) -> bool) -> Vec<JoinHandle<()>> {
        let picked = self.latest.iter_mut().filter(|(id, _)| which(id));
        picked
            .filter_map(|(_, (attempt, thread))| {
                attempt.store(true, Ordering::Relaxed);
                thread.take()
            })
            .collect()
    }

    /// Give up on the sign-ins that cannot run beside a switch of `vendor`'s
    /// account. Claude Code writes the new session where its account was when
    /// the sign-in began, over the one that the switch puts there.
    pub(crate) fn give_up_for_switch(&mut self, vendor: &str) -> Vec<JoinHandle<()>> {
        self.give_up(|id| vendor == CLAUDE && vendor_of(id) == CLAUDE)
    }

    /// Forget `attempt`, which ended. `false` when a later one took its place.
    pub(crate) fn end(&mut self, id: &str, attempt: &Attempt) -> bool {
        let current = self
            .latest
            .get(id)
            .is_some_and(|(current, _)| Arc::ptr_eq(current, attempt));
        if current {
            self.latest.remove(id);
        }
        current
    }

    /// Give up on every sign-in, for a caller that cannot wait for longer than
    /// `patience`. Whether all of them ended, with their CLIs.
    pub(crate) fn end_all_within(&mut self, patience: Duration) -> bool {
        self.give_up(|_| true);
        let limit = Instant::now() + patience;
        while Arc::strong_count(&self.running) > 1 {
            if Instant::now() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

pub(crate) fn join(threads: Vec<JoinHandle<()>>) {
    for thread in threads {
        let _ = thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const SOON: Duration = Duration::from_secs(20);

    /// A sign-in that says when it begins, waits until somebody gives up on it
    /// and takes a while to end.
    fn waiting(
        name: &'static str,
        said: &mpsc::Sender<String>,
    ) -> impl FnOnce(Attempt) + Send + 'static {
        let said = said.clone();
        move |attempt| {
            said.send(format!("{name} begins")).unwrap();
            while !attempt.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(50));
            said.send(format!("{name} ends")).unwrap();
        }
    }

    #[test]
    fn a_sign_in_begins_after_the_one_it_replaces_is_over() {
        let (said, says) = mpsc::channel();
        let next = || says.recv_timeout(SOON).unwrap();
        let mut attempts = Attempts::default();
        assert!(attempts.start("anthropic@a", waiting("first", &said)));
        assert_eq!(next(), "first begins");
        assert!(attempts.start("anthropic@a", waiting("second", &said)));
        assert_eq!([next(), next()], ["first ends", "second begins"]);

        assert!(attempts.start("anthropic@b", waiting("another account", &said)));
        assert_eq!(next(), "another account begins");
        assert!(attempts.start("openai@a", waiting("codex", &said)));
        assert_eq!(next(), "codex begins");
        assert!(attempts.start("openai", waiting("other codex", &said)));
        assert_eq!([next(), next()], ["codex ends", "other codex begins"]);

        assert!(attempts.end_all_within(SOON));
        let mut ends = [next(), next(), next()];
        ends.sort();
        assert_eq!(
            ends,
            ["another account ends", "other codex ends", "second ends"]
        );
    }

    #[test]
    fn quitting_waits_for_a_sign_in_that_a_switch_waits_for() {
        let (said, says) = mpsc::channel();
        let mut attempts = Attempts::default();
        attempts.start("anthropic@a", waiting("claude", &said));
        assert_eq!(says.recv_timeout(SOON).unwrap(), "claude begins");
        let for_the_switch = attempts.give_up_for_switch("anthropic");
        assert_eq!(for_the_switch.len(), 1);
        assert!(!attempts.end_all_within(Duration::ZERO));
        assert!(attempts.end_all_within(SOON));
        assert_eq!(says.try_recv().unwrap(), "claude ends");
    }

    #[test]
    fn a_switch_begins_after_the_sign_ins_it_would_undo_are_over() {
        let (said, says) = mpsc::channel();
        let mut attempts = Attempts::default();
        attempts.start("anthropic@a", waiting("claude", &said));
        assert!(attempts.give_up_for_switch("openai").is_empty());
        attempts.start("openai@a", waiting("codex", &said));
        let begun = [(); 2].map(|()| says.recv_timeout(SOON).unwrap());
        assert!(begun.iter().all(|said| said.ends_with("begins")));

        join(attempts.give_up_for_switch("anthropic"));
        assert_eq!(says.try_recv().unwrap(), "claude ends");
        assert!(says.try_recv().is_err(), "the other one goes on");
        assert!(attempts.give_up(|id| id == "anthropic@a").is_empty());

        assert!(!attempts.end_all_within(Duration::ZERO));
        assert_eq!(says.recv_timeout(SOON).unwrap(), "codex ends");
    }

    #[test]
    fn only_the_last_attempt_of_an_entry_ends_it() {
        let (tx, attempts_of) = mpsc::channel();
        let mut attempts = Attempts::default();
        for _ in 0..2 {
            let tx = tx.clone();
            attempts.start("openai", move |attempt| tx.send(attempt).unwrap());
        }
        let [first, last] = [(); 2].map(|()| attempts_of.recv_timeout(SOON).unwrap());
        assert!(!attempts.end("openai", &first));
        assert!(attempts.end("openai", &last));
        assert!(!attempts.end("openai", &last));
    }
}
