mod common;

use galv_core::run_metrics::{CompareReport, ParityStatus};

#[test]
fn zero_link_preserves_unwinding_tls_oncelock_threads_and_global_allocator() {
    let fixture = common::create_fixture(
        "zl_soundness",
        "",
        &[
            (
                "tests/unwinding_and_tls.rs",
                r#"
use std::cell::RefCell;
use std::sync::OnceLock;
use std::thread;

thread_local! {
    static COUNTER: RefCell<u32> = const { RefCell::new(10) };
}
static SHARED: OnceLock<String> = OnceLock::new();

#[test]
fn tls_oncelock_and_threads() {
    let main_val = COUNTER.with(|c| {
        *c.borrow_mut() += 5;
        *c.borrow()
    });
    assert_eq!(main_val, 15);
    assert_eq!(SHARED.get_or_init(|| "galv-zero-link".into()), "galv-zero-link");

    let child_val = thread::spawn(|| {
        COUNTER.with(|c| {
            *c.borrow_mut() += 2;
            *c.borrow()
        })
    })
    .join()
    .unwrap();
    assert_eq!(child_val, 12);
    assert!(std::env::current_exe().unwrap().is_file());
    assert_eq!(zl_soundness::double(21), 42);
}

#[test]
#[should_panic(expected = "expected-unwind-boom")]
fn panic_unwinding_works_natively() {
    panic!("expected-unwind-boom");
}
"#,
            ),
            (
                "tests/custom_allocator.rs",
                r#"
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn custom_global_allocator_receives_libstd_allocations() {
    let before = ALLOCS.load(Ordering::Relaxed);
    let mut v: Vec<String> = Vec::new();
    for i in 0..32 {
        v.push(format!("item-{i}-{}", zl_soundness::double(i)));
    }
    assert_eq!(v.len(), 32);
    let after = ALLOCS.load(Ordering::Relaxed);
    assert!(after > before, "expected CountingAlloc to be invoked across dylib boundary");
}
"#,
            ),
        ],
    );

    let out = common::run_galv(
        fixture.path(),
        &["test", "--zero-link", "--compare", "--json"],
    );
    assert!(
        out.status.success(),
        "zero-link soundness compare failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let report: CompareReport =
        serde_json::from_slice(&out.stdout).expect("valid CompareReport JSON");
    assert_eq!(
        report.parity,
        ParityStatus::Verified {
            expected: 4,
            actual: 4
        }
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let zl = report
            .accelerated
            .zero_link
            .expect("expected ZeroLinkSummary");
        assert!(zl.hot_links >= 2, "expected >= 2 hot links, got {zl:?}");
        assert_eq!(zl.fallbacks, 0, "expected 0 static fallbacks, got {zl:?}");
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    assert!(report.accelerated.zero_link.is_none());
}
