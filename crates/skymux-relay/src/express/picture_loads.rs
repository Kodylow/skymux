//! Loads the pictures of a page, several at once, so that those which get no answer do not hold up
//! the others.

use super::images::{self, Preview, Shrunk};
use super::loader::Loader;
use crate::places::{Place, Places};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, Stream};
use futures_util::FutureExt;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use url::{Origin, Url};

const PARALLEL_FETCHES: usize = 8;
/// With those whose answer is overdue, so the most connections that a page's pictures use.
const MAX_UNDER_WAY: usize = 24;
/// From one site, or a slow one could get so many requests that it answers none in time.
const MAX_FROM_SITE: usize = 8;

type Load<T> = Box<dyn Fn(usize, Url, Arc<Place>) -> BoxFuture<'static, Option<T>> + Send + Sync>;

struct Started {
    number: usize,
    site: Origin,
    place: Arc<Place>,
    is_done: bool,
}

/// How a site does so far.
#[derive(Default)]
struct Record {
    under_way: usize,
    /// Under way, and not overdue yet or being read.
    in_time: usize,
    answered: usize,
    unanswered: usize,
}

impl Record {
    /// Whether to ask the site for another picture. One whose answers are all overdue gets one more
    /// request at a time, because only some of its pictures may be missing.
    fn may_get_more(&self) -> bool {
        let has_given_up = self.answered == 0 && self.unanswered > self.under_way;
        self.under_way < MAX_FROM_SITE || self.in_time == 0 || has_given_up
    }

    fn debt(&self) -> usize {
        self.unanswered.saturating_sub(self.answered)
    }
}

/// Each picture is loaded once. Which one is next depends only on the page and on how soon sites
/// answer, never on what the browser asks for, or a site could learn what the reader does.
pub(super) struct PictureLoads<T> {
    /// By number, in the order in which they start if every site answers.
    waiting: VecDeque<(usize, Url)>,
    load: Load<T>,
    places: Places,
    under_way: FuturesUnordered<BoxFuture<'static, (usize, Option<T>)>>,
    /// Every load so far, also those that are done.
    started: Vec<Started>,
}

impl<T: Send + 'static> PictureLoads<T> {
    /// `finish` gets each picture's number and runs where it may take long.
    pub(super) fn new(
        pictures: impl IntoIterator<Item = (usize, Url)>,
        loader: Loader,
        preview: Preview,
        finish: impl Fn(usize, Shrunk) -> T + Send + Sync + 'static,
    ) -> Self {
        let finish = Arc::new(finish);
        let places = Places::new(PARALLEL_FETCHES, loader.cpu.pictures());
        let load = move |i, url, place| {
            let (loader, finish) = (loader.clone(), finish.clone());
            async move {
                let cpu = loader.cpu.clone();
                let resp = loader.load_picture(url, place).await?;
                cpu.run(move || {
                    let content_type = resp.header("content-type").to_ascii_lowercase();
                    Some(finish(
                        i,
                        images::shrink(&content_type, resp.into_picture()?, preview)?,
                    ))
                })
                .await?
            }
            .boxed()
        };
        Self::with(pictures, places, Box::new(load))
    }

    fn with(
        pictures: impl IntoIterator<Item = (usize, Url)>,
        places: Places,
        load: Load<T>,
    ) -> Self {
        Self {
            waiting: pictures.into_iter().collect(),
            load,
            places,
            under_way: FuturesUnordered::new(),
            started: Vec::new(),
        }
    }

    /// The next picture that is done, with `None` for one that did not load. Starts more only if
    /// `has_room`. Returns `None` when nothing is under way. Nothing is lost if this is cancelled.
    pub(super) async fn next(&mut self, has_room: bool) -> Option<(usize, Option<T>)> {
        let done = std::future::poll_fn(|cx| loop {
            while has_room && self.start_next() {}
            let done = Pin::new(&mut self.under_way).poll_next(cx);
            // Places become free only while the loads run, which is just above.
            if done.is_ready() || !has_room || self.next_up().is_none() {
                break done;
            }
        })
        .await?;
        for started in &mut self.started {
            started.is_done |= started.number == done.0;
        }
        Some(done)
    }

    pub(super) fn is_done(&self, has_room: bool) -> bool {
        self.under_way.is_empty() && (self.waiting.is_empty() || !has_room)
    }

    fn start_next(&mut self) -> bool {
        let Some(next) = self.next_up() else {
            return false;
        };
        let Some(place) = self.places.take() else {
            return false;
        };
        let Some((i, url)) = self.waiting.remove(next) else {
            return false;
        };
        let place = Arc::new(place);
        self.started.push(Started {
            number: i,
            site: url.origin(),
            place: place.clone(),
            is_done: false,
        });
        let load = (self.load)(i, url, place.clone());
        self.under_way.push(
            async move {
                let picture = load.await;
                place.leave();
                (i, picture)
            }
            .boxed(),
        );
        true
    }

    /// Where the next picture to load waits, if one can start: the first of all or, once an answer is
    /// overdue, the first from the site that owes the fewest answers, less those it has given.
    fn next_up(&self) -> Option<usize> {
        if self.under_way.len() >= MAX_UNDER_WAY || self.places.is_full() {
            return None;
        }
        if !self.started.iter().any(|load| load.place.is_overdue()) {
            return (!self.waiting.is_empty()).then_some(0);
        }
        let waiting = self.waiting.iter().enumerate();
        let records = waiting.map(|(at, (_, url))| (at, self.record(&url.origin())));
        let open = records.filter(|(_, site)| site.may_get_more());
        open.min_by_key(|(_, site)| site.debt()).map(|(at, _)| at)
    }

    fn record(&self, site: &Origin) -> Record {
        let mut record = Record::default();
        for load in self.started.iter().filter(|load| load.site == *site) {
            let is_answered = load.place.is_answered();
            record.answered += usize::from(is_answered);
            record.unanswered += usize::from(!is_answered);
            record.under_way += usize::from(!load.is_done);
            record.in_time += usize::from(!load.is_done && !load.place.is_overdue());
        }
        record
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::Instant;

    /// Loads pictures from hosts that answer after so many milliseconds. Returns when each picture
    /// was asked for and when it was done.
    async fn load(pictures: &[(&str, u64)]) -> (Vec<u128>, Vec<u128>) {
        let begin = Instant::now();
        let delays: Vec<u64> = pictures.iter().map(|(_, delay)| *delay).collect();
        let urls = pictures.iter().map(|(host, _)| format!("https://{host}/"));
        let urls = urls.map(|url| Url::parse(&url).unwrap()).enumerate();
        let load = move |i: usize, _, place: Arc<Place>| {
            let delay = Duration::from_millis(delays[i]);
            let asked = begin.elapsed().as_millis();
            async move {
                let answer = place.during(async {
                    tokio::time::sleep(delay).await;
                    place.answered().await;
                });
                let _ = tokio::time::timeout(Duration::from_secs(5), answer).await;
                Some(asked)
            }
            .boxed()
        };
        let mut loads = PictureLoads::with(urls, Places::new(PARALLEL_FETCHES, []), Box::new(load));
        let mut asked = vec![0; pictures.len()];
        let mut done = asked.clone();
        while let Some((i, at)) = loads.next(true).await {
            asked[i] = at.unwrap();
            done[i] = begin.elapsed().as_millis();
        }
        assert!(loads.is_done(true));
        (asked, done)
    }

    const NEVER: u64 = 1_000_000;

    #[tokio::test(start_paused = true)]
    async fn hosts_that_do_not_answer_hold_nobody_up() {
        // Five dead hosts, and the pictures that work come last.
        let dead = ["a", "b", "c", "d", "e"].map(|host| [(host, NEVER); 8]);
        let page = [dead.as_flattened(), &[("good", 100); 20]].concat();
        let (_, done) = load(&page).await;
        // The dead hosts keep seven of the places from the first second to the second.
        assert!(done[40..].iter().all(|at| *at < 2_500), "{done:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn pictures_pass_dead_ones_of_their_own_host() {
        let page = [[("a", NEVER); 10], [("a", 50); 10]].concat();
        let (_, done) = load(&page).await;
        // Well before the dead ones are given up.
        assert!(done[10..].iter().all(|at| *at < 4_000), "{done:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_site_is_not_asked_for_everything_at_once() {
        let (asked, done) = load(&[("a", 3_000); 24]).await;
        let under_way = |at| (0..24).filter(|i| asked[*i] <= at && at < done[*i]).count();
        let most = (0..=done[23]).step_by(100).map(under_way).max();
        assert!(most <= Some(11), "{most:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn pictures_load_in_order_when_every_site_answers() {
        let page: Vec<_> = (0..40).map(|i| (["a", "b"][i % 2], 900)).collect();
        let (asked, _) = load(&page).await;
        let expected: Vec<u128> = (0..40).map(|i| i / 8 * 900).collect();
        assert_eq!(asked, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_answer_waits_for_a_place() {
        let places = Places::new(1, []);
        let slow = places.take().unwrap();
        let answer = slow.during(async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            slow.answered().await;
        });
        let other = async {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            let other = places.take().unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            other.leave();
        };
        let begin = Instant::now();
        tokio::join!(answer, other);
        assert_eq!(begin.elapsed().as_millis(), 4_500);
        assert!(places.take().is_none());
    }
}
