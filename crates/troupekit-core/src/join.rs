//! Waiting on many futures at once without an extra dependency.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

/// A boxed, sendable future, for trait objects and callbacks that return
/// one. Input: the lifetime it borrows for. Output: the future's value.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

tokio::task_local! {
    static POLLS: RefCell<VecDeque<Box<dyn FnOnce()>>>;
}

struct Nested<T> {
    work: BoxFuture<'static, T>,
    output: Option<T>,
}

/// Polls recursive member work on the same task after the parent poll
/// unwinds. The queue lasts one poll and borrows no caller stack frames.
/// Only the caller owns the work, so dropping it cancels the child too.
#[doc(hidden)]
pub fn nested<T: Send + 'static>(work: BoxFuture<'static, T>) -> BoxFuture<'static, T> {
    let state = Arc::new(Mutex::new(Nested { work, output: None }));
    Box::pin(poll_fn(move |cx| {
        let mut child = state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(value) = child.output.take() {
            return Poll::Ready(value);
        }
        let queued = POLLS.try_with(|polls| {
            let weak = Arc::downgrade(&state);
            let waker = cx.waker().clone();
            let scope = troupekit_trace::current();
            polls.borrow_mut().push_back(Box::new(move || {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                let mut child = state.lock().unwrap_or_else(|p| p.into_inner());
                if child.output.is_some() {
                    return;
                }
                let mut poll = || child.work.as_mut().poll(&mut Context::from_waker(&waker));
                let result = match scope {
                    Some(scope) => scope.enter(poll),
                    None => poll(),
                };
                if let Poll::Ready(value) = result {
                    child.output = Some(value);
                    drop(child);
                    waker.wake();
                }
            }));
        });
        if queued.is_ok() {
            return Poll::Pending;
        }
        POLLS.sync_scope(RefCell::default(), || {
            let result = child.work.as_mut().poll(cx);
            drop(child);
            while let Some(poll) = POLLS.with(|q| q.borrow_mut().pop_front()) {
                poll();
            }
            result
        })
    }))
}

enum Slot<F: Future> {
    Pending(Pin<Box<F>>),
    Done(Option<F::Output>),
}

struct Woken {
    queue: Vec<usize>,
    queued: Vec<bool>,
    parent: Option<Waker>,
}

struct Shared {
    woken: Mutex<Woken>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Woken> {
        self.woken
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct ChildWaker {
    index: usize,
    shared: Arc<Shared>,
}

impl Wake for ChildWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let parent = {
            let mut woken = self.shared.lock();
            if woken.queued[self.index] {
                return;
            }
            woken.queued[self.index] = true;
            woken.queue.push(self.index);
            woken.parent.clone()
        };
        if let Some(parent) = parent {
            parent.wake();
        }
    }
}

/// The future `join_all` returns. It polls every future once, then only the
/// futures whose own waker fired, and dropping it drops the futures that
/// have not finished.
#[must_use = "futures do nothing unless awaited"]
pub struct JoinAll<F: Future> {
    slots: Vec<Slot<F>>,
    wakers: Vec<Waker>,
    shared: Arc<Shared>,
    remaining: usize,
}

impl<F: Future> Unpin for JoinAll<F> {}

/// Runs every future in `futures` concurrently on the current task.
/// Input: the futures. Output: a future of their outputs, in the order
/// the futures were given, ready once every one has finished. Each future
/// is polled again only after its own waker fires, so `n` futures cost
/// `O(n)` polls rather than `O(n^2)`.
pub fn join_all<I>(futures: I) -> JoinAll<I::Item>
where
    I: IntoIterator,
    I::Item: Future,
{
    let slots: Vec<Slot<I::Item>> = futures
        .into_iter()
        .map(|f| Slot::Pending(Box::pin(f)))
        .collect();
    let count = slots.len();
    let shared = Arc::new(Shared {
        woken: Mutex::new(Woken {
            queue: (0..count).collect(),
            queued: vec![true; count],
            parent: None,
        }),
    });
    let wakers = (0..count)
        .map(|index| {
            Waker::from(Arc::new(ChildWaker {
                index,
                shared: shared.clone(),
            }))
        })
        .collect();
    JoinAll {
        slots,
        wakers,
        shared,
        remaining: count,
    }
}

impl<F: Future> Future for JoinAll<F> {
    type Output = Vec<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let ready = {
            let mut woken = this.shared.lock();
            match &mut woken.parent {
                Some(parent) => parent.clone_from(cx.waker()),
                None => woken.parent = Some(cx.waker().clone()),
            }
            let ready = std::mem::take(&mut woken.queue);
            for &index in &ready {
                woken.queued[index] = false;
            }
            ready
        };
        for index in ready {
            if let Slot::Pending(future) = &mut this.slots[index] {
                let mut child_cx = Context::from_waker(&this.wakers[index]);
                if let Poll::Ready(value) = future.as_mut().poll(&mut child_cx) {
                    this.slots[index] = Slot::Done(Some(value));
                    this.remaining -= 1;
                }
            }
        }
        if this.remaining > 0 {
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
    fn nested_polls_keep_the_callers_scope_and_wake_their_join_slot_without_a_runtime() {
        let tracer = troupekit_trace::Tracer::builder()
            .sink(Arc::new(troupekit_trace::MemorySink::default()))
            .build()
            .unwrap();
        let trace_id = tracer.trace_id();
        let mut work = nested(Box::pin(async move {
            let children = [1, 2].map(|i| {
                nested(Box::pin(async move {
                    assert_eq!(troupekit_trace::current().unwrap().trace_id(), trace_id);
                    i
                }))
            });
            tracer.in_scope(join_all(children)).await
        }));
        assert!(poll_once(&mut work).is_pending());
        assert!(troupekit_trace::current().is_none());
        assert_eq!(poll_once(&mut work), Poll::Ready(vec![1, 2]));
    }

    #[test]
    fn dropping_a_queued_child_prevents_its_first_poll() {
        let mut work = nested(Box::pin(async {
            let mut child = nested(Box::pin(async { panic!("cancelled child ran") }));
            poll_fn(move |cx| {
                assert!(child.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await
        }));
        assert_eq!(poll_once(&mut work), Poll::Ready(()));
    }

    #[test]
    fn dropping_the_parent_drops_pending_member_work() {
        let guard = Arc::new(());
        let weak = Arc::downgrade(&guard);
        let mut work = nested(Box::pin(async move {
            nested(Box::pin(async move {
                std::future::pending::<()>().await;
                drop(guard);
            }))
            .await
        }));
        assert!(poll_once(&mut work).is_pending());
        assert!(weak.upgrade().is_some());
        drop(work);
        assert!(weak.upgrade().is_none());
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
