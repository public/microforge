//! One dequeued gateway answer retained until a consumer has durably sanitized it.
//! The caller must serialize access and must process this slot before reading the gateway again.

#[allow(dead_code)] // The gateway reader integration is a separate step.
#[derive(Default)]
pub(crate) struct Pending {
    // Never derive Debug: this is the original, potentially secret-bearing response.
    raw: Option<String>,
}

#[allow(dead_code)] // The gateway reader integration is a separate step.
#[derive(PartialEq, Eq)]
pub(crate) enum Delivery {
    Empty,
    /// The consumer has durably persisted the answer and returned its sanitized representation.
    Saved(String),
    /// Keep the exact original for retry. Details of a failure may themselves contain secrets.
    Blocked,
}

impl std::fmt::Debug for Delivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("Empty"),
            Self::Saved(_) => f.write_str("Saved([withheld])"),
            Self::Blocked => f.write_str("Blocked"),
        }
    }
}

#[allow(dead_code)] // The gateway reader integration is a separate step.
impl Pending {
    /// Never replace an unpersisted answer; a refused caller still owns its input.
    pub(crate) fn put(&mut self, raw: &str) -> bool {
        if self.raw.is_some() { return false; }
        self.raw = Some(raw.to_owned());
        true
    }

    /// The callback is synchronous and returns only a sanitized value after durable persistence.
    /// Both errors and panics leave the slot intact. A retry after commit must be idempotent.
    pub(crate) fn deliver(&mut self, sink: impl FnOnce(&str) -> Result<String, ()>) -> Delivery {
        let Some(raw) = self.raw.as_deref() else { return Delivery::Empty };
        match super::panic_scope::run(|| sink(raw)) {
            Ok(Ok(safe)) => { self.raw = None; Delivery::Saved(safe) }
            Ok(Err(())) | Err(()) => Delivery::Blocked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Delivery, Pending};
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;

    #[test]
    fn retries_the_identical_answer_after_errors_and_panics_without_replacement() {
        let mut pending = Pending::default();
        assert!(pending.put("first answer"));
        assert!(!pending.put("second answer"));
        let calls = RefCell::new(Vec::new());
        let failed = pending.deliver(|raw| { calls.borrow_mut().push(raw.to_owned()); Err(()) });
        assert_eq!(failed, Delivery::Blocked);
        let panicked = pending.deliver(|raw| { calls.borrow_mut().push(raw.to_owned()); panic!("test panic") });
        assert_eq!(panicked, Delivery::Blocked);
        let saved = pending.deliver(|raw| { calls.borrow_mut().push(raw.to_owned()); Ok("sanitized".into()) });
        assert_eq!(saved, Delivery::Saved("sanitized".into()));
        assert_eq!(&*calls.borrow(), &["first answer", "first answer", "first answer"]);
        assert_eq!(pending.deliver(|_| unreachable!()), Delivery::Empty);
        assert!(pending.put("second answer"));
    }

    #[test]
    fn debug_never_formats_a_delivery_value() {
        assert_eq!(format!("{:?}", Delivery::Saved("test-canary".into())), "Saved([withheld])");
    }

    #[test]
    fn retry_after_commit_then_panic_can_be_idempotent() {
        let mut pending = Pending::default();
        assert!(pending.put("answer with stable message id"));
        let durable = RefCell::new(HashSet::new());
        let deliveries = Cell::new(0);
        let sink = |raw: &str| -> Result<String, ()> {
            durable.borrow_mut().insert(raw.to_owned());
            deliveries.set(deliveries.get() + 1);
            if deliveries.get() == 1 { panic!("after commit"); }
            Ok("sanitized".into())
        };
        assert_eq!(pending.deliver(sink), Delivery::Blocked);
        assert_eq!(pending.deliver(sink), Delivery::Saved("sanitized".into()));
        assert_eq!(durable.borrow().len(), 1);
        assert_eq!(deliveries.get(), 2);
    }
}
