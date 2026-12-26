//! What the first answers from sites say about how far away the internet is.

use std::collections::HashSet;
use std::time::Duration;

/// Only a high satellite takes this long for every site.
const FAR: Duration = Duration::from_millis(300);
/// How many sites have to answer before that counts.
pub(super) const ENOUGH_ANSWERS: usize = 3;

/// How long sites took to answer the start of encryption on one network.
#[derive(Default)]
pub(super) struct Answers {
    /// The first few sites that answered.
    sites: HashSet<String>,
    fastest: Option<Duration>,
}

impl Answers {
    pub(super) fn add(&mut self, host: &str, took: Duration) {
        if self.sites.len() < ENOUGH_ANSWERS && !self.sites.contains(host) {
            self.sites.insert(host.to_string());
        }
        self.fastest = Some(self.fastest.map_or(took, |fastest| fastest.min(took)));
    }

    /// Goes by the fastest answer, because any site can be slow.
    pub(super) fn are_far(&self) -> bool {
        self.sites.len() >= ENOUGH_ANSWERS && self.fastest.is_some_and(|fastest| fastest >= FAR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(from: &[(&str, u64)]) -> Answers {
        let mut answers = Answers::default();
        for (host, ms) in from {
            answers.add(host, Duration::from_millis(*ms));
        }
        answers
    }

    #[test]
    fn one_quick_answer_shows_that_the_internet_is_near() {
        assert!(answers(&[("a", 610), ("b", 580), ("c", 900)]).are_far());
        assert!(!answers(&[("a", 610), ("b", 40), ("c", 900)]).are_far());
        assert!(!answers(&[("a", 610), ("b", 580)]).are_far());
        let one_far_site = [("a", 610), ("a", 580), ("a", 900), ("a", 700)];
        assert!(!answers(&one_far_site).are_far());
    }
}
