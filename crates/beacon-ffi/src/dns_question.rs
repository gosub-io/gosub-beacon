//! The question before a name goes to the system's DNS, over the C ABI.
//!
//! The question, its texts and the rules for an answer are `beacon_core::dns_question`'s; a
//! shell draws them above the page. Never asked until a shell says it can show it.

use std::ffi::c_char;

use beacon_core::dns_question::{words, Choice, Words, ALLOW_ALL, ALLOW_NAME, CLOSE, DENY};
use beacon_core::event::BeaconEvent;

use crate::{runtime, to_c_string, BeaconBrowser};

/// `BeaconDnsChoice` in the header. A plain number here, as C can pass any.
fn choice_of(choice: u32) -> Option<Choice> {
    match choice {
        0 => Some(Choice::Deny),
        1 => Some(Choice::AllowName),
        2 => Some(Choice::AllowAll),
        3 => Some(Choice::Close),
        _ => None,
    }
}

fn label(choice: Choice) -> &'static str {
    match choice {
        Choice::Deny => DENY,
        Choice::AllowName => ALLOW_NAME,
        Choice::AllowAll => ALLOW_ALL,
        Choice::Close => CLOSE,
    }
}

impl BeaconBrowser {
    /// Ask the engine which question is out. It does not say when it takes one back.
    pub(crate) fn sync_dns_question(&mut self) {
        let events = self.beacon.sync_dns_question(self.engine.dns_question());
        self.queue(events);
    }

    fn dns_words(&self) -> Option<Words> {
        self.beacon.dns_question().map(words)
    }
}

/// Have the browser ask before a name goes to the system's DNS, with
/// `dns.remote.fallback = ask`. Only for a shell that shows the question: without this `ask`
/// acts as `off`. Call it before the first tab.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_enable_dns_question(browser: *mut BeaconBrowser) {
    let b = browser!(browser);
    b.engine.enable_dns_question(runtime());
}

/// The id of the question that is out, or 0.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_question(browser: *mut BeaconBrowser) -> u64 {
    let b = browser!(browser, 0);
    b.beacon.dns_question().map_or(0, |question| question.token)
}

/// The question's heading. Free with [`crate::beacon_string_free`]; NULL when none is out.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_question_heading(browser: *mut BeaconBrowser) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    b.dns_words().map_or(std::ptr::null_mut(), |words| to_c_string(&words.heading))
}

/// What the user should know before answering. Free with [`crate::beacon_string_free`]; NULL
/// when none is out.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_question_text(browser: *mut BeaconBrowser) -> *mut c_char {
    let b = browser!(browser, std::ptr::null_mut());
    b.dns_words().map_or(std::ptr::null_mut(), |words| to_c_string(&words.text))
}

/// Whether to show the question as a warning: the server's certificate was rejected.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_question_is_warning(browser: *mut BeaconBrowser) -> bool {
    let b = browser!(browser, false);
    b.dns_words().is_some_and(|words| words.warning)
}

/// What the button for `choice` says; for closing, its tooltip. Free with
/// [`crate::beacon_string_free`]; NULL for a number that is no choice.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_choice_label(browser: *mut BeaconBrowser, choice: u32) -> *mut c_char {
    let _ = browser!(browser, std::ptr::null_mut());
    choice_of(choice).map_or(std::ptr::null_mut(), |choice| to_c_string(label(choice)))
}

/// Answer question `question`. An allow loads the pages that wait for it again. False, and
/// nothing is answered, when that is not the question out, `choice` is none, or an allow came
/// so soon after the question that it was not meant for it.
///
/// # Safety
/// `browser` must be a live handle from [`crate::beacon_new`].
#[no_mangle]
pub unsafe extern "C" fn beacon_dns_question_answer(browser: *mut BeaconBrowser, question: u64, choice: u32) -> bool {
    let b = browser!(browser, false);
    let Some(choice) = choice_of(choice) else { return false };
    if b.beacon.dns_question().map(|out| out.token) != Some(question) {
        return false;
    }
    let Some((token, answer)) = b.beacon.answer_dns_question(choice) else {
        return false;
    };
    b.engine.answer_dns_question(runtime(), token, answer);
    // For the shell's other windows, which show it too.
    b.queue(vec![BeaconEvent::DnsQuestionChanged]);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_choice_of_the_header_has_its_label() {
        let labels: Vec<_> = (0..4).map(|choice| choice_of(choice).map(label)).collect();
        assert_eq!(labels, [Some(DENY), Some(ALLOW_NAME), Some(ALLOW_ALL), Some(CLOSE)]);
        assert_eq!(choice_of(4), None);
        assert_eq!(choice_of(u32::MAX), None);
    }

    #[test]
    fn no_browser_has_no_question() {
        let none = std::ptr::null_mut();
        // SAFETY: every one of them takes a NULL browser.
        unsafe {
            beacon_enable_dns_question(none);
            assert_eq!(beacon_dns_question(none), 0);
            assert!(beacon_dns_question_heading(none).is_null());
            assert!(beacon_dns_question_text(none).is_null());
            assert!(!beacon_dns_question_is_warning(none));
            assert!(beacon_dns_choice_label(none, 0).is_null());
            assert!(!beacon_dns_question_answer(none, 1, 0));
        }
    }
}
