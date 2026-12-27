use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use parking_lot::Mutex;

type Job = Box<dyn FnOnce() + Send>;

pub(crate) struct Stops {
    ended: Sender<()>,
    waiting: Receiver<()>,
    asked: usize,
}

impl Stops {
    pub(crate) fn new() -> Self {
        let (ended, waiting) = channel();
        Stops {
            ended,
            waiting,
            asked: 0,
        }
    }

    pub(crate) fn stop_on_a_thread(
        &mut self,
        name: &'static str,
        stop: impl FnOnce() -> bool + Send + 'static,
    ) {
        self.ask(stop, |job| {
            crate::counted::thread_under(name, crate::counted::token(), job)
        });
    }

    fn ask(
        &mut self,
        stop: impl FnOnce() -> bool + Send + 'static,
        start: impl FnOnce(Job) -> std::io::Result<()>,
    ) {
        let ended = self.ended.clone();
        self.asked += 1;
        let started = start(Box::new(move || {
            if stop() {
                let _ = ended.send(());
            }
        }));
        if let Err(problem) = started {
            log::warn!("no thread started to stop something at quit: {problem}");
        }
    }

    pub(crate) fn ended_by(self, deadline: Instant) -> bool {
        drop(self.ended);
        (0..self.asked).all(|_| {
            let left = deadline.saturating_duration_since(Instant::now());
            self.waiting.recv_timeout(left).is_ok()
        })
    }
}

#[derive(Default)]
pub(crate) struct OneStopAtATime {
    left_running: Mutex<bool>,
}

impl OneStopAtATime {
    pub(crate) fn stop_by(&self, deadline: Instant, stop: impl FnOnce() -> bool) -> bool {
        let Some(mut left_running) = self.left_running.try_lock_until(deadline) else {
            return false;
        };
        let before = std::mem::replace(&mut *left_running, true);
        let ended = stop();
        *left_running = before || !ended;
        !*left_running
    }

    pub(crate) fn left_running_by(&self, deadline: Instant) -> bool {
        self.stop_by(deadline, || false)
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Stop {
        Ends,
        SaysItStillRuns,
        Panics,
        NeverStarts,
    }

    const STOPS: [Stop; 4] = [
        Stop::Ends,
        Stop::SaysItStillRuns,
        Stop::Panics,
        Stop::NeverStarts,
    ];
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];

    fn stop_service(how: Stop, runs: &AtomicBool) -> bool {
        match how {
            Stop::Ends => runs.store(false, Ordering::Release),
            Stop::Panics => resume_unwind(Box::new("a stop that panics")),
            Stop::SaysItStillRuns | Stop::NeverStarts => {}
        }
        how == Stop::Ends
    }

    fn says_everything_ended(hows: &[Stop], order: [usize; 3], done_in_time: usize) -> bool {
        let runs: Vec<_> = hows
            .iter()
            .map(|_| Arc::new(AtomicBool::new(true)))
            .collect();
        let mut stops = Stops::new();
        let mut jobs: Vec<Option<Job>> = Vec::new();
        for (how, runs) in hows.iter().copied().zip(&runs) {
            let runs = Arc::clone(runs);
            let mut started = None;
            stops.ask(
                move || stop_service(how, &runs),
                |job| {
                    if how == Stop::NeverStarts {
                        return Err(std::io::Error::other("no thread"));
                    }
                    started = Some(job);
                    Ok(())
                },
            );
            jobs.push(started);
        }
        let mut in_order = order.into_iter().filter(|at| *at < hows.len());
        for at in in_order.by_ref().take(done_in_time) {
            if let Some(job) = jobs[at].take() {
                let _ = catch_unwind(AssertUnwindSafe(job));
            }
        }
        let ended = stops.ended_by(Instant::now());
        let one_runs = runs.iter().any(|runs| runs.load(Ordering::Acquire));
        assert_eq!(
            ended, !one_runs,
            "{hows:?} in the order {order:?}, {done_in_time} done in time"
        );
        for job in in_order.filter_map(|at| jobs[at].take()) {
            let _ = catch_unwind(AssertUnwindSafe(job));
        }
        ended
    }

    #[test]
    fn no_order_of_stops_says_everything_ended_while_one_still_runs() {
        let mut said = [0, 0];
        for count in 0..=3 {
            for pick in 0..STOPS.len().pow(count) {
                let hows: Vec<_> = (0..count)
                    .map(|at| STOPS[pick / STOPS.len().pow(at) % STOPS.len()])
                    .collect();
                for order in ORDERS {
                    for done_in_time in 0..=hows.len() {
                        let ended = says_everything_ended(&hows, order, done_in_time);
                        said[usize::from(ended)] += 1;
                    }
                }
            }
        }
        assert_eq!(said, [1854, 24]);
    }

    #[test]
    fn a_quit_without_a_thread_waits_for_the_stop_already_under_way() {
        let one = &OneStopAtATime::default();
        let (inside, began) = channel();
        let (finish, finishing) = channel::<()>();
        let saved = &AtomicBool::new(false);
        std::thread::scope(move |scope| {
            scope.spawn(move || {
                one.stop_by(Instant::now() + Duration::from_secs(60), || {
                    inside.send(()).unwrap();
                    finishing.recv().unwrap();
                    saved.store(true, Ordering::Release);
                    true
                })
            });
            began.recv().unwrap();
            assert!(!one.left_running_by(Instant::now()), "no time left");
            finish.send(()).unwrap();
            assert!(!one.left_running_by(Instant::now() + Duration::from_secs(60)));
            assert!(
                saved.load(Ordering::Acquire),
                "it left before the save was done"
            );
        });
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Moment {
        BeforeItStops,
        BeforeItAnswers,
        AfterItAnswered,
    }

    #[test]
    fn overlapping_quits_never_say_everything_ended_while_a_service_runs() {
        use Moment::{AfterItAnswered, BeforeItAnswers, BeforeItStops};
        for how in STOPS {
            for second in [BeforeItStops, BeforeItAnswers, AfterItAnswered] {
                for third in [BeforeItStops, BeforeItAnswers, AfterItAnswered] {
                    let case = format!("{how:?}, second {second:?}, third {third:?}");
                    let one = OneStopAtATime::default();
                    let (runs, stopping) = (AtomicBool::new(true), AtomicBool::new(false));
                    let wrong = std::cell::Cell::new(false);
                    let checked = |answer: bool| {
                        let still_runs = runs.load(Ordering::Acquire);
                        wrong.set(wrong.get() || answer && still_runs);
                        answer
                    };
                    let other_quits = |now: Moment| {
                        for _ in [second, third].iter().filter(|moment| **moment == now) {
                            let answer = one.stop_by(Instant::now(), || {
                                let first_is_done = !stopping.load(Ordering::Acquire);
                                wrong.set(wrong.get() || !first_is_done);
                                true
                            });
                            checked(answer);
                        }
                    };
                    let first = catch_unwind(AssertUnwindSafe(|| {
                        one.stop_by(Instant::now(), || {
                            stopping.store(true, Ordering::Release);
                            other_quits(BeforeItStops);
                            let ended = stop_service(how, &runs);
                            other_quits(BeforeItAnswers);
                            ended
                        })
                    }));
                    stopping.store(false, Ordering::Release);
                    checked(first.unwrap_or(false));
                    other_quits(AfterItAnswered);
                    let last = one.stop_by(Instant::now() + Duration::from_secs(60), || true);
                    assert_eq!(checked(last), how == Stop::Ends, "{case}");
                    assert!(!wrong.get(), "{case}");
                }
            }
        }
    }
}
