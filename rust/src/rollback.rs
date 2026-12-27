//! Undo stack for multi-step operations.
//!
//! Each acquisition pushes the action that releases it. On failure
//! [`Rollback::unwind`] runs them newest-first; on success the stack is
//! simply dropped without running anything.

use std::future::Future;
use std::pin::Pin;

type Action = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Default)]
pub struct Rollback {
    actions: Vec<Action>,
}

impl Rollback {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an undo action. The future does not run unless `unwind` is called.
    pub fn push(&mut self, action: impl Future<Output = ()> + Send + 'static) {
        self.actions.push(Box::pin(action));
    }

    /// Run every registered action, newest first.
    pub async fn unwind(mut self) {
        while let Some(action) = self.actions.pop() {
            action.await;
        }
    }

    /// Finish `result`: undo everything on `Err`, keep everything on `Ok`.
    pub async fn settle<T, E>(self, result: Result<T, E>) -> Result<T, E> {
        if result.is_err() {
            self.unwind().await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn recorder() -> (Arc<Mutex<Vec<u32>>>, impl Fn(u32) -> Action) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        (log, move |n| {
            let l = l.clone();
            Box::pin(async move { l.lock().unwrap().push(n) })
        })
    }

    #[tokio::test]
    async fn unwinds_in_reverse_on_error() {
        let (log, act) = recorder();
        let mut rb = Rollback::new();
        rb.push(act(1));
        rb.push(act(2));
        rb.push(act(3));
        let out: Result<(), &str> = rb.settle(Err("boom")).await;
        assert!(out.is_err());
        assert_eq!(*log.lock().unwrap(), [3, 2, 1]);
    }

    #[tokio::test]
    async fn keeps_everything_on_success() {
        let (log, act) = recorder();
        let mut rb = Rollback::new();
        rb.push(act(1));
        let out: Result<u32, &str> = rb.settle(Ok(7)).await;
        assert_eq!(out, Ok(7));
        assert!(log.lock().unwrap().is_empty());
    }
}
