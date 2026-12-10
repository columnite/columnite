// SPDX-License-Identifier: AGPL-3.0-only

//! Task plumbing shared by the runtime backends.
//!
//! Connection tasks are pinned to one worker thread (decision D3), so a
//! task's result can be handed to its [`JoinHandle`] through an `Rc` without
//! atomics.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

/// A spawned task, type-erased. Spawning allocates once; polling does not.
pub(crate) type LocalTask = Pin<Box<dyn Future<Output = ()>>>;

struct JoinState<T> {
    result: Option<T>,
    waiter: Option<Waker>,
}

/// Awaits the result of a spawned task.
///
/// Dropping the handle detaches the task; it keeps running. If the task is
/// destroyed without finishing (for example by a simulated crash), the
/// handle stays pending forever.
pub struct JoinHandle<T> {
    state: Rc<RefCell<JoinState<T>>>,
}

impl<T> JoinHandle<T> {
    /// `true` once the task has produced its result.
    pub fn is_finished(&self) -> bool {
        self.state.borrow().result.is_some()
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut st = self.state.borrow_mut();
        if let Some(v) = st.result.take() {
            Poll::Ready(v)
        } else {
            st.waiter = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

/// Wraps `fut` so that its output is delivered to the returned handle.
pub(crate) fn joinable<F>(fut: F) -> (LocalTask, JoinHandle<F::Output>)
where
    F: Future + 'static,
    F::Output: 'static,
{
    let state = Rc::new(RefCell::new(JoinState {
        result: None,
        waiter: None,
    }));
    let st = Rc::clone(&state);
    let task = Box::pin(async move {
        let v = fut.await;
        let waiter = {
            let mut s = st.borrow_mut();
            s.result = Some(v);
            s.waiter.take()
        };
        if let Some(w) = waiter {
            w.wake();
        }
    });
    (task, JoinHandle { state })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    struct CountWake(AtomicUsize);
    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn delivers_result_and_wakes_waiter() {
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);
        let (mut task, mut handle) = joinable(async { 41 + 1 });
        assert!(!handle.is_finished());
        assert!(Pin::new(&mut handle).poll(&mut cx).is_pending());
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert!(handle.is_finished());
        assert_eq!(Pin::new(&mut handle).poll(&mut cx), Poll::Ready(42));
    }

    #[test]
    fn finishing_without_waiter() {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let (mut task, mut handle) = joinable(async { "x" });
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert_eq!(Pin::new(&mut handle).poll(&mut cx), Poll::Ready("x"));
    }
}
