//! A synchronous scope for processing a gateway answer that may contain a feed secret.
//! Catching a panic alone is not enough: the process panic hook runs before unwinding.

use std::cell::Cell;
use std::sync::Once;

thread_local! {
    static SENSITIVE_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Install before starting any gateway reader. Code outside a sensitive scope retains the
/// existing panic diagnostics. Replacing the process hook afterward would remove this protection.
#[allow(dead_code)] // The automatic reviewer has not yet installed its gateway sink.
pub(super) fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if SENSITIVE_DEPTH.try_with(|d| d.get() != 0).unwrap_or(false) {
                // Do not format or inspect the payload; its contents can be untrusted.
                use std::io::Write;
                let _ = writeln!(std::io::stderr().lock(), "mf: gateway message processing panicked (details withheld)");
            } else {
                previous(info);
            }
        }));
    });
}

struct Scope;

impl Scope {
    fn enter() -> Self {
        SENSITIVE_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Self
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        SENSITIVE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// The closure must run synchronously on this thread. Install at startup before readers as well;
/// this call also ensures a caller cannot accidentally enter the scope before installation.
/// Return no panic details: the payload can contain the response or a feed secret.
#[allow(dead_code)] // Used when the gateway sink is installed.
pub(super) fn run<T>(f: impl FnOnce() -> T) -> Result<T, ()> {
    install();
    // With abort there is no recovery and the dequeued response cannot remain pending.
    if cfg!(panic = "abort") { return Err(()); }
    let _scope = Scope::enter();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            // A user-defined panic payload can itself panic in Drop. Dispose of it while still
            // scoped, and leak only a second panic's payload rather than triggering another Drop.
            if let Err(second) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload))) {
                std::mem::forget(second);
            }
            Err(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    #[test]
    fn sensitive_panic_is_private_and_other_panics_keep_diagnostics() {
        const CHILD: &str = "MF_PANIC_SCOPE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            super::install();
            let result = super::run(|| {
                std::thread::spawn(|| {
                    let normal = std::panic::catch_unwind(|| panic!("other-thread-test-canary"));
                    assert!(normal.is_err());
                }).join().unwrap();
                panic!("sensitive-test-canary");
            });
            assert!(result.is_err());
            struct ExplodesOnDrop;
            impl Drop for ExplodesOnDrop {
                fn drop(&mut self) { panic!("drop-test-canary"); }
            }
            let result = super::run(|| std::panic::panic_any(ExplodesOnDrop));
            assert!(result.is_err());
            let normal = std::panic::catch_unwind(|| panic!("ordinary-test-canary"));
            assert!(normal.is_err());
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "auto_review::panic_scope::tests::sensitive_panic_is_private_and_other_panics_keep_diagnostics", "--nocapture"])
            .env(CHILD, "1").output().unwrap();
        assert!(output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("sensitive-test-canary"));
        assert!(!stderr.contains("drop-test-canary"));
        assert!(stderr.contains("gateway message processing panicked (details withheld)"));
        assert!(stderr.contains("ordinary-test-canary"));
        assert!(stderr.contains("other-thread-test-canary"));
    }
}
