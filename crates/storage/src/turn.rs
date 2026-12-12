// SPDX-License-Identifier: AGPL-3.0-only

//! A mutex for tasks that serves them in order.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::task::{Poll, Waker};

#[derive(Default)]
struct State {
    taken: bool,
    next: u64,
    waiting: VecDeque<(u64, Waker)>,
}

/// Gives turns, one at a time.
#[derive(Default)]
pub(crate) struct Turns(RefCell<State>);

/// Until it is dropped nobody else has a turn.
pub(crate) struct Turn<'a>(&'a Turns);

impl Turns {
    /// Waits for a turn.
    pub(crate) async fn take(&self) -> Turn<'_> {
        let mut place = Place(self, None);
        poll_fn(|cx| {
            let mut state = self.0.borrow_mut();
            let first = state.waiting.front().map(|(ticket, _)| *ticket);
            if !state.taken && (first.is_none() || first == place.1) {
                state.taken = true;
                if place.1.take().is_some() {
                    state.waiting.pop_front();
                }
                return Poll::Ready(Turn(self));
            }
            let waker = cx.waker().clone();
            if let Some(waiting) = state.waiting.iter_mut().find(|w| Some(w.0) == place.1) {
                waiting.1 = waker;
            } else {
                let ticket = state.next;
                state.next += 1;
                state.waiting.push_back((ticket, waker));
                place.1 = Some(ticket);
            }
            Poll::Pending
        })
        .await
    }

    /// Wakes the first one if there is a turn for it.
    fn wake(&self) {
        let state = self.0.borrow();
        let first = state.waiting.front().filter(|_| !state.taken);
        let waker = first.map(|(_, waker)| waker.clone());
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.0.borrow_mut().taken = false;
        self.0.wake();
    }
}

/// A place in the queue, which ends when it is dropped.
struct Place<'a>(&'a Turns, Option<u64>);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if self.1.is_some() {
            let mut state = self.0.0.borrow_mut();
            state.waiting.retain(|(ticket, _)| Some(*ticket) != self.1);
            drop(state);
            self.0.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::Context;

    use super::*;

    #[test]
    fn turns_come_in_order_and_can_be_given_up() {
        let turns = Turns::default();
        let mut cx = Context::from_waker(Waker::noop());
        let mut a = pin!(turns.take());
        let Poll::Ready(first) = a.as_mut().poll(&mut cx) else {
            panic!("nobody has it");
        };
        let mut b = Box::pin(turns.take());
        let mut c = pin!(turns.take());
        let mut d = pin!(turns.take());
        assert!(b.as_mut().poll(&mut cx).is_pending());
        assert!(c.as_mut().poll(&mut cx).is_pending());
        assert!(c.as_mut().poll(&mut cx).is_pending());
        drop(first);
        // It is free, but others were earlier.
        assert!(d.as_mut().poll(&mut cx).is_pending());
        assert!(c.as_mut().poll(&mut cx).is_pending());
        drop(b);
        let Poll::Ready(third) = c.as_mut().poll(&mut cx) else {
            panic!("it is the first one now");
        };
        assert!(d.as_mut().poll(&mut cx).is_pending());
        drop(third);
        assert!(d.as_mut().poll(&mut cx).is_ready());
        assert!(turns.0.borrow().waiting.is_empty());
    }
}
