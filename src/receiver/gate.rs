//! Who is asked about on this PC, and how often (PROTOCOL.md 3a, "Limits"): a sender picks its own `id` and key, so
//! refusals count against its key and against its address; after 3 within an hour both are not asked about for an
//! hour. One question at a time, and at most 5 in 10 minutes from all senders together. The times are passed in, so
//! the rules are tested without waiting.

use std::collections::HashMap;
use std::time::{Duration, Instant};

const STRIKES: usize = 3;
const BAN: Duration = Duration::from_secs(3600);
const PROMPTS: usize = 5;
const PROMPT_WINDOW: Duration = Duration::from_secs(600);
/// What a sender is told to wait while another one is being asked about.
const BUSY_RETRY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Ask the person; the caller says `ended` when the question is gone.
    Prompt,
    /// Refused too often: not asked about for this long.
    Banned(Duration),
    /// Another question is up, or too many came lately: try again after this long.
    Busy(Duration),
}

#[derive(Default)]
pub struct Gate {
    strikes: HashMap<String, Vec<Instant>>,
    prompts: Vec<Instant>,
    prompting: bool,
}

impl Gate {
    /// Whether a sender known by `keys` (its address, and its certificate's fingerprint over TLS) may be asked about
    /// now. `Prompt` takes the one question slot until `ended`.
    pub fn check(&mut self, keys: &[&str], now: Instant) -> Verdict {
        for list in self.strikes.values_mut() {
            list.retain(|t| now.duration_since(*t) < BAN);
        }
        self.strikes.retain(|_, l| !l.is_empty());
        let banned = keys
            .iter()
            .filter_map(|k| self.strikes.get(*k))
            .filter(|l| l.len() >= STRIKES)
            .map(|l| BAN - now.duration_since(l[l.len() - STRIKES]))
            .max();
        if let Some(left) = banned {
            return Verdict::Banned(left);
        }
        if self.prompting {
            return Verdict::Busy(BUSY_RETRY);
        }
        self.prompts
            .retain(|t| now.duration_since(*t) < PROMPT_WINDOW);
        if self.prompts.len() >= PROMPTS {
            return Verdict::Busy(PROMPT_WINDOW - now.duration_since(self.prompts[0]));
        }
        self.prompts.push(now);
        self.prompting = true;
        Verdict::Prompt
    }

    /// The question is gone (answered, closed, or the sender left): the next one may be asked.
    pub fn ended(&mut self) {
        self.prompting = false;
    }

    /// A refusal (Deny, a wrong code) against each of `keys`.
    pub fn strike(&mut self, keys: &[&str], now: Instant) {
        for k in keys {
            self.strikes.entry(k.to_string()).or_default().push(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_question_at_a_time() {
        let (mut g, t) = (Gate::default(), Instant::now());
        assert_eq!(g.check(&["192.168.1.2"], t), Verdict::Prompt);
        assert_eq!(g.check(&["192.168.1.3"], t), Verdict::Busy(BUSY_RETRY));
        g.ended();
        assert_eq!(g.check(&["192.168.1.3"], t), Verdict::Prompt);
    }

    #[test]
    fn three_refusals_ban_the_address_and_the_key_for_an_hour() {
        let (mut g, t) = (Gate::default(), Instant::now());
        for i in 0..3 {
            let at = t + Duration::from_secs(i * 60);
            assert_eq!(g.check(&["192.168.1.2", "fp"], at), Verdict::Prompt);
            g.strike(&["192.168.1.2", "fp"], at);
            g.ended();
        }
        let later = t + Duration::from_secs(180);
        assert!(matches!(
            g.check(&["192.168.1.2"], later),
            Verdict::Banned(_)
        ));
        assert!(
            matches!(g.check(&["192.168.1.9", "fp"], later), Verdict::Banned(_)),
            "the same key from elsewhere"
        );
        assert_eq!(g.check(&["192.168.1.9"], later), Verdict::Prompt);
        g.ended();
        let after = t + Duration::from_secs(3600 + 121);
        assert_eq!(g.check(&["192.168.1.2"], after), Verdict::Prompt);
    }

    #[test]
    fn at_most_five_questions_in_ten_minutes() {
        let (mut g, t) = (Gate::default(), Instant::now());
        for i in 0..5 {
            assert_eq!(g.check(&["a"], t + Duration::from_secs(i)), Verdict::Prompt);
            g.ended();
        }
        assert!(matches!(
            g.check(&["b"], t + Duration::from_secs(10)),
            Verdict::Busy(_)
        ));
        assert_eq!(
            g.check(&["b"], t + Duration::from_secs(601)),
            Verdict::Prompt
        );
    }
}
