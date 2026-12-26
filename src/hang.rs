//! A call that does not come back. A driver that freezes inside a call gives no error, so nothing would say why the
//! picture stands still: a thread of its own looks at the calls going on, and one that takes over `LIMIT` is said in
//! the log and reported (crash.rs) while it still hangs.

use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

/// Longer than an encoder's own time limit (win/mf.rs, `STALL`, a few times over), which ends a call with an error.
pub const LIMIT: Duration = Duration::from_secs(12);
const LOOK: Duration = Duration::from_secs(2);

struct Call {
    id: u64,
    what: &'static str,
    since: Instant,
    told: bool,
}

struct Calls {
    next: u64,
    on: Vec<Call>,
}

impl Calls {
    const fn new() -> Self {
        Calls {
            next: 0,
            on: Vec::new(),
        }
    }

    fn begin(&mut self, what: &'static str, now: Instant) -> u64 {
        self.next += 1;
        self.on.push(Call {
            id: self.next,
            what,
            since: now,
            told: false,
        });
        self.next
    }

    /// The call is over; how long it took if it had been told as hanging.
    fn end(&mut self, id: u64, now: Instant) -> Option<(&'static str, Duration)> {
        let i = self.on.iter().position(|c| c.id == id)?;
        let c = self.on.swap_remove(i);
        c.told.then(|| (c.what, now.duration_since(c.since)))
    }

    /// The calls going on for `LIMIT` by now, each once.
    fn hanging(&mut self, now: Instant) -> Vec<&'static str> {
        self.on
            .iter_mut()
            .filter(|c| !c.told && now.duration_since(c.since) >= LIMIT)
            .map(|c| {
                c.told = true;
                c.what
            })
            .collect()
    }
}

static CALLS: Mutex<Calls> = Mutex::new(Calls::new());
static LOOKING: Once = Once::new();

fn calls() -> std::sync::MutexGuard<'static, Calls> {
    CALLS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Runs `f`, watched as `what`.
pub fn watched<T>(what: &'static str, f: impl FnOnce() -> T) -> T {
    struct Over(u64);
    impl Drop for Over {
        fn drop(&mut self) {
            let over = calls().end(self.0, Instant::now());
            if let Some((what, took)) = over {
                eprintln!("[luch-win] {what} came back after {} s", took.as_secs());
            }
        }
    }
    LOOKING.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("luch-hang".into())
            .spawn(|| loop {
                std::thread::sleep(LOOK);
                let hanging = calls().hanging(Instant::now());
                for what in hanging {
                    let said = format!(
                        "{what} has not come back for {} s ({})",
                        LIMIT.as_secs(),
                        crate::gpu_class::trouble()
                    );
                    eprintln!("[luch-win] {said}");
                    crate::crash::error("encoder", &said);
                }
            });
    });
    let _over = Over(calls().begin(what, Instant::now()));
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_hangs_is_told_once_and_its_end_too() {
        let t = Instant::now();
        let mut c = Calls::new();
        let a = c.begin("encoding", t);
        let b = c.begin("ending the encoder", t + Duration::from_secs(5));
        assert!(c.hanging(t + Duration::from_secs(11)).is_empty());
        assert_eq!(c.hanging(t + LIMIT), ["encoding"]);
        assert!(c.hanging(t + LIMIT).is_empty(), "once");
        assert_eq!(
            c.end(a, t + Duration::from_secs(20)),
            Some(("encoding", Duration::from_secs(20)))
        );
        assert_eq!(
            c.end(b, t + Duration::from_secs(6)),
            None,
            "an ordinary end"
        );
        assert!(c.hanging(t + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn the_result_goes_through() {
        assert_eq!(watched("a test", || 7), 7);
    }
}
