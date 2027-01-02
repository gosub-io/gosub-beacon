//! The question the user gets before a name goes to the system's DNS: with
//! `dns.remote.fallback = ask` the engine asks it while the DoH or DoT server cannot be used.
//!
//! The engine puts one question at a time, for the whole window and not for a tab. This keeps
//! the one that is out, says it in words and turns what the user chose into the engine's
//! answer, so a frontend only draws it. A frontend that can show it turns the prompt on with
//! [`crate::engine::BrowserEngine::enable_dns_question`]; without that it is never asked.

use std::time::{Duration, Instant};

use gosub_engine::events::{DnsFallbackAnswer, DnsFallbackQuestion, DnsFallbackReason};

/// An allow this soon after the question appeared is not taken. The answer for one name can
/// bring the next question at once, under the pointer of a double click.
const TOO_SOON: Duration = Duration::from_millis(500);

/// How often a frontend asks the engine whether the question it shows is still out.
pub const CHECK_EVERY: Duration = Duration::from_secs(1);

pub const DENY: &str = "Don't Allow";
pub const ALLOW_NAME: &str = "Allow This Name";
pub const ALLOW_ALL: &str = "Allow Every Name";
/// The tooltip of the close button.
pub const CLOSE: &str = "Close without allowing it";

/// What the user can do with the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// The name asked about may go to the system's DNS; another name asks again.
    AllowName,
    /// Every name may, until the server answers again.
    AllowAll,
    Deny,
    /// Closed without a choice. A no: the engine asks nothing else while a question is out,
    /// and no one could answer this one any more.
    Close,
}

/// The question in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Words {
    pub heading: String,
    pub text: String,
    /// The server's certificate was rejected: to be shown as a warning.
    pub warning: bool,
}

/// What `question` says to the user.
pub fn words(question: &DnsFallbackQuestion) -> Words {
    let DnsFallbackQuestion { server, host, .. } = question;
    let warning = question.reason == DnsFallbackReason::CertificateRejected;
    let (heading, mut text) = if warning {
        (
            "Someone may be intercepting your DNS lookups".to_string(),
            format!(
                "The certificate of the secure DNS server {server} was rejected. Someone may be \
                 intercepting the connection; a network that wants you to sign in first does \
                 this too. Your system's DNS can look up {host} instead."
            ),
        )
    } else {
        (
            format!("Look up {host} without encryption?"),
            format!(
                "The secure DNS server {server} cannot be reached. Your system's DNS can look up \
                 {host} instead."
            ),
        )
    };
    text.push_str(
        " That lookup goes out unencrypted: whoever runs the network's DNS can see the names of \
         the sites you visit.",
    );
    if question.proxy {
        text.push_str(" It also goes past your proxy, straight from this computer.");
    }
    if warning {
        text.push_str(" Allow it only if you trust this network.");
    }
    text.push_str(&format!(" Your answer holds until {server} can be used again."));
    Words { heading, text, warning }
}

/// The question that is out, if any.
#[derive(Debug, Default)]
pub struct DnsQuestion {
    /// With when it was first shown.
    out: Option<(DnsFallbackQuestion, Instant)>,
    /// The highest token seen. The engine counts up, so a question at or below it that is not
    /// the one out was replaced or answered before its event came in.
    seen: u64,
}

impl DnsQuestion {
    pub fn get(&self) -> Option<&DnsFallbackQuestion> {
        self.out.as_ref().map(|(question, _)| question)
    }

    /// The engine asked `question`, which takes the place of the one before. Whether anything
    /// changed.
    pub(crate) fn ask(&mut self, question: DnsFallbackQuestion, now: Instant) -> bool {
        if question.token <= self.seen {
            return false;
        }
        self.seen = question.token;
        self.out = Some((question, now));
        true
    }

    /// The engine says `out` is the question out. With none, the server answered again or the
    /// DNS settings changed, and there is nothing left to ask. Whether anything changed.
    pub(crate) fn sync(&mut self, out: Option<DnsFallbackQuestion>, now: Instant) -> bool {
        match out {
            Some(question) => self.ask(question, now),
            None => self.out.take().is_some(),
        }
    }

    /// The user chose: the token and the answer for the engine, and the question is gone.
    /// `None`, and it stays, for an allow that came too soon to be meant for it.
    pub(crate) fn answer(&mut self, choice: Choice, now: Instant) -> Option<(u64, DnsFallbackAnswer)> {
        let (question, shown) = self.out.as_ref()?;
        let answer = match choice {
            Choice::AllowName => DnsFallbackAnswer::ThisName,
            Choice::AllowAll => DnsFallbackAnswer::UntilRecovered,
            Choice::Deny | Choice::Close => DnsFallbackAnswer::Deny,
        };
        if answer != DnsFallbackAnswer::Deny && now.duration_since(*shown) < TOO_SOON {
            return None;
        }
        let token = question.token;
        self.out = None;
        Some((token, answer))
    }
}

/// A question as the engine asks it, for the tests.
#[cfg(test)]
pub(crate) fn question(token: u64, host: &str) -> DnsFallbackQuestion {
    DnsFallbackQuestion {
        token,
        server: "dns.example".into(),
        host: host.into(),
        reason: DnsFallbackReason::Unreachable,
        proxy: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(asked: &DnsQuestion) -> Option<&str> {
        asked.get().map(|q| q.host.as_str())
    }

    #[test]
    fn the_words_name_the_server_and_the_name_and_say_who_can_see_it() {
        for reason in [DnsFallbackReason::Unreachable, DnsFallbackReason::CertificateRejected] {
            let said = words(&DnsFallbackQuestion {
                reason,
                ..question(1, "a.test")
            });
            let all = format!("{} {}", said.heading, said.text);
            for part in ["dns.example", "a.test", "unencrypted", "whoever runs the network's DNS can see"] {
                assert!(all.contains(part), "{part}: {all}");
            }
            assert!(!all.contains("proxy"), "{all}");
        }
    }

    #[test]
    fn only_a_rejected_certificate_warns_of_interception() {
        let unreachable = words(&question(1, "a.test"));
        assert!(!unreachable.warning);
        assert!(!unreachable.text.contains("intercepting"));
        let rejected = words(&DnsFallbackQuestion {
            reason: DnsFallbackReason::CertificateRejected,
            ..question(1, "a.test")
        });
        assert!(rejected.warning);
        assert!(rejected.heading.contains("intercepting"));
        assert!(rejected.text.contains("only if you trust this network"));
    }

    #[test]
    fn a_proxy_in_use_is_said() {
        let said = words(&DnsFallbackQuestion {
            proxy: true,
            ..question(1, "a.test")
        });
        assert!(said.text.contains("goes past your proxy"), "{}", said.text);
    }

    #[test]
    fn each_choice_gives_its_answer_with_the_token() {
        let now = Instant::now();
        for (choice, answer) in [
            (Choice::AllowName, DnsFallbackAnswer::ThisName),
            (Choice::AllowAll, DnsFallbackAnswer::UntilRecovered),
            (Choice::Deny, DnsFallbackAnswer::Deny),
            (Choice::Close, DnsFallbackAnswer::Deny),
        ] {
            let mut asked = DnsQuestion::default();
            assert!(asked.ask(question(7, "a.test"), now));
            assert_eq!(asked.answer(choice, now + TOO_SOON), Some((7, answer)));
            assert_eq!(asked.get(), None);
            assert_eq!(asked.answer(choice, now + TOO_SOON), None);
        }
    }

    #[test]
    fn a_new_question_takes_the_place_of_the_old_one() {
        let now = Instant::now();
        let mut asked = DnsQuestion::default();
        asked.ask(question(1, "a.test"), now);
        assert!(asked.ask(question(2, "b.test"), now));
        assert_eq!(host(&asked), Some("b.test"));
        assert_eq!(asked.answer(Choice::Deny, now), Some((2, DnsFallbackAnswer::Deny)));
    }

    #[test]
    fn a_late_event_brings_no_old_question_back() {
        let now = Instant::now();
        let mut asked = DnsQuestion::default();
        // Read back from the engine with the events of both still queued.
        assert!(asked.sync(Some(question(2, "b.test")), now));
        assert!(!asked.ask(question(1, "a.test"), now));
        assert!(!asked.ask(question(2, "b.test"), now));
        assert_eq!(host(&asked), Some("b.test"));
        asked.answer(Choice::Deny, now);
        assert!(!asked.ask(question(2, "b.test"), now));
        assert_eq!(asked.get(), None);
    }

    #[test]
    fn a_question_the_engine_no_longer_has_goes() {
        let now = Instant::now();
        let mut asked = DnsQuestion::default();
        assert!(!asked.sync(None, now));
        asked.ask(question(1, "a.test"), now);
        assert!(!asked.sync(Some(question(1, "a.test")), now));
        assert_eq!(host(&asked), Some("a.test"));
        assert!(asked.sync(None, now));
        assert_eq!(asked.get(), None);
    }

    #[test]
    fn an_allow_right_after_the_question_appeared_is_not_taken() {
        let now = Instant::now();
        let mut asked = DnsQuestion::default();
        asked.ask(question(1, "a.test"), now);
        for choice in [Choice::AllowName, Choice::AllowAll] {
            assert_eq!(asked.answer(choice, now), None);
            assert_eq!(host(&asked), Some("a.test"));
        }
        // The engine saying the same again does not start the wait over.
        asked.sync(Some(question(1, "a.test")), now + TOO_SOON);
        assert!(asked.answer(Choice::AllowName, now + TOO_SOON).is_some());
        // A no is taken at once.
        asked.ask(question(2, "b.test"), now);
        assert!(asked.answer(Choice::Close, now).is_some());
    }
}
