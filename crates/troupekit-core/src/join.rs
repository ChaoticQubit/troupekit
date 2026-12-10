//! Waiting on many futures at once without an extra dependency.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// A boxed, sendable future, for trait objects and callbacks that return
/// one. Input: the lifetime it borrows for. Output: the future's value.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

enum Slot<F: Future> {
    Pending(Pin<Box<F>>),
    Done(Option<F::Output>),
}

/// The future `join_all` returns. It polls every pending future on each
/// wake, and dropping it drops the futures that have not finished.
#[must_use = "futures do nothing unless awaited"]
pub struct JoinAll<F: Future> {
    slots: Vec<Slot<F>>,
}

impl<F: Future> Unpin for JoinAll<F> {}

/// Runs every future in `futures` concurrently on the current task.
/// Input: the futures. Output: a future of their outputs, in the order
/// the futures were given, ready once every one has finished.
pub fn join_all<I>(futures: I) -> JoinAll<I::Item>
where
    I: IntoIterator,
    I::Item: Future,
{
    JoinAll {
        slots: futures
            .into_iter()
            .map(|f| Slot::Pending(Box::pin(f)))
            .collect(),
    }
}

impl<F: Future> Future for JoinAll<F> {
    type Output = Vec<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut pending = false;
        for slot in &mut this.slots {
            if let Slot::Pending(future) = slot {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => *slot = Slot::Done(Some(value)),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            return Poll::Pending;
        }
        let outputs: Vec<F::Output> = this
            .slots
            .iter_mut()
            .map(|slot| match slot {
                Slot::Done(value) => value.take().expect("each output is taken once"),
                Slot::Pending(_) => unreachable!("no future is pending here"),
            })
            .collect();
        assert_eq!(outputs.len(), this.slots.len(), "one output per future");
        Poll::Ready(outputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::task::Waker;

    struct After {
        polls_left: u32,
        value: u32,
        log: Rc<RefCell<Vec<u32>>>,
    }

    impl Future for After {
        type Output = u32;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
            self.log.borrow_mut().push(self.value);
            if self.polls_left == 0 {
                return Poll::Ready(self.value);
            }
            self.polls_left -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }

    struct Dropped(Rc<RefCell<u32>>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            *self.0.borrow_mut() += 1;
        }
    }

    fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        Pin::new(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn outputs_keep_the_input_order_when_later_futures_finish_first() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut all = join_all([2, 1, 0].map(|n| After {
            polls_left: n,
            value: n,
            log: log.clone(),
        }));
        assert!(poll_once(&mut all).is_pending());
        assert!(poll_once(&mut all).is_pending());
        assert_eq!(poll_once(&mut all), Poll::Ready(vec![2, 1, 0]));
    }

    #[test]
    fn every_future_is_polled_on_the_first_poll() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut all = join_all([1, 1, 1].map(|n| After {
            polls_left: n,
            value: n,
            log: log.clone(),
        }));
        assert!(poll_once(&mut all).is_pending());
        assert_eq!(*log.borrow(), vec![1, 1, 1]);
    }

    #[test]
    fn dropping_the_join_drops_unfinished_futures() {
        let drops = Rc::new(RefCell::new(0));
        let futures = (0..3).map(|_| {
            let guard = Dropped(drops.clone());
            async move {
                let _guard = guard;
                std::future::pending::<()>().await
            }
        });
        let mut all = join_all(futures);
        assert!(poll_once(&mut all).is_pending());
        drop(all);
        assert_eq!(*drops.borrow(), 3);
    }

    struct Gate {
        polls: Rc<RefCell<u32>>,
        open: Rc<RefCell<bool>>,
        waker: Rc<RefCell<Option<Waker>>>,
    }

    impl Future for Gate {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            *self.polls.borrow_mut() += 1;
            if *self.open.borrow() {
                return Poll::Ready(());
            }
            *self.waker.borrow_mut() = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    #[test]
    fn each_child_is_polled_once_per_own_wake() {
        const N: usize = 64;
        let polls: Vec<_> = (0..N).map(|_| Rc::new(RefCell::new(0u32))).collect();
        let opens: Vec<_> = (0..N).map(|_| Rc::new(RefCell::new(false))).collect();
        let wakers: Vec<_> = (0..N).map(|_| Rc::new(RefCell::new(None))).collect();
        let mut all = join_all((0..N).map(|i| Gate {
            polls: polls[i].clone(),
            open: opens[i].clone(),
            waker: wakers[i].clone(),
        }));
        assert!(poll_once(&mut all).is_pending());
        for i in 0..N {
            *opens[i].borrow_mut() = true;
            wakers[i].borrow().as_ref().expect("stored").wake_by_ref();
            let done = poll_once(&mut all);
            assert_eq!(done.is_ready(), i == N - 1);
        }
        for (i, count) in polls.iter().enumerate() {
            assert_eq!(*count.borrow(), 2, "child {i} polls");
        }
    }

    #[test]
    fn an_empty_join_is_ready_at_once() {
        let mut all = join_all(Vec::<std::future::Ready<u8>>::new());
        assert_eq!(poll_once(&mut all), Poll::Ready(Vec::new()));
    }
}
