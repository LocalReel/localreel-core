//! Concurrency: thread safety, per-call authorization, generation safety under
//! concurrent replacement/disable, and isolation under parallel panics.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use localreel_capabilities::{
    AuthorizationDecision, AuthorizationRequest, Authorizer, CallRequest, CapabilityCatalog,
    CatalogError, Grant, GrantTable, ProviderHandle,
};
use support::*;

#[test]
fn catalog_and_views_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<CapabilityCatalog>();
    assert_send_sync::<localreel_capabilities::ProviderDeclaration>();
    assert_send_sync::<localreel_capabilities::ProviderHandle>();
    assert_send_sync::<localreel_capabilities::Selection>();
    assert_send_sync::<localreel_capabilities::Grant>();
    assert_send_sync::<localreel_capabilities::ProviderStatus>();
    assert_send_sync::<localreel_capabilities::CatalogError>();
    assert_send_sync::<Arc<dyn localreel_capabilities::ProviderBinding>>();
    assert_send_sync::<Arc<dyn localreel_capabilities::Authorizer>>();
}

#[test]
fn many_threads_can_call_one_provider_concurrently() {
    let catalog = CapabilityCatalog::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let handle = catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&calls), "media"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let threads = 8;
    let per_thread = 25;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for thread_index in 0..threads {
        let catalog = catalog.clone();
        let barrier = Arc::clone(&barrier);
        let handle = handle.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for call_index in 0..per_thread {
                let outcome = catalog
                    .call(
                        CallRequest::new(ALICE, "media.play", "probe")
                            .with_handle(handle.clone())
                            .with_payload(serde_json::json!({
                                "thread": thread_index,
                                "call": call_index,
                            })),
                    )
                    .expect("concurrent call succeeds");
                assert_eq!(outcome.provider_id, "media.local");
                assert_eq!(outcome.generation, handle.generation);
                assert_eq!(outcome.value["tag"], "media");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("caller thread");
    }
    assert_eq!(calls.load(Ordering::SeqCst), threads * per_thread);
}

#[test]
fn concurrent_replacement_never_routes_late_callers_to_the_old_generation() {
    let catalog = CapabilityCatalog::new();
    let old_calls = Arc::new(AtomicUsize::new(0));
    let old = catalog
        .register_bound(
            declaration("media.play", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&old_calls), "v1"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let threads = 4;
    let calls_per_phase = 20;
    let start = Arc::new(Barrier::new(threads + 1));
    let replaced = Arc::new(Barrier::new(threads + 1));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let catalog = catalog.clone();
        let start = Arc::clone(&start);
        let replaced = Arc::clone(&replaced);
        let old = old.clone();
        handles.push(thread::spawn(move || {
            let mut phase1_ok = 0_usize;
            let mut phase1_stale = 0_usize;
            start.wait();
            for _ in 0..calls_per_phase {
                match catalog
                    .call(CallRequest::new(ALICE, "media.play", "phase1").with_handle(old.clone()))
                {
                    Ok(outcome) => {
                        // A call that wins the race before replacement still
                        // reports the old generation and never a new one.
                        assert_eq!(outcome.generation, 1);
                        assert_eq!(outcome.value["tag"], "v1");
                        phase1_ok += 1;
                    }
                    Err(CatalogError::StaleHandle { .. }) => phase1_stale += 1,
                    Err(other) => panic!("unexpected error in phase 1: {other:?}"),
                }
            }
            replaced.wait();
            // After replacement returned, no old-handle call may succeed.
            for _ in 0..calls_per_phase {
                match catalog
                    .call(CallRequest::new(ALICE, "media.play", "phase2").with_handle(old.clone()))
                {
                    Err(CatalogError::StaleHandle { .. }) => {}
                    Ok(outcome) => panic!(
                        "stale handle invoked generation {} after replacement",
                        outcome.generation
                    ),
                    Err(other) => panic!("unexpected error in phase 2: {other:?}"),
                }
            }
            (phase1_ok, phase1_stale)
        }));
    }

    // Main thread: release the threads, replace while they are calling, then
    // release phase 2 only after the replacement has completed.
    start.wait();
    let current = catalog
        .replace_bound(
            &old,
            declaration("media.play", "media.play", "2.0.0"),
            tagged_binding("v2"),
        )
        .unwrap();
    assert_eq!(current.generation, 2);
    replaced.wait();

    let mut total_ok = 0;
    let mut total_stale = 0;
    for handle in handles {
        let (ok, stale) = handle.join().expect("caller thread");
        total_ok += ok;
        total_stale += stale;
    }
    // Every phase-1 call either completed on generation 1 or was rejected as
    // stale; exactly the successful ones reached the old binding.
    assert_eq!(total_ok + total_stale, threads * calls_per_phase);
    assert_eq!(old_calls.load(Ordering::SeqCst), total_ok);

    // Late unpinned calls use the new generation only.
    for _ in 0..3 {
        let outcome = catalog
            .call(CallRequest::new(ALICE, "media.play", "after"))
            .unwrap();
        assert_eq!(outcome.generation, 2);
        assert_eq!(outcome.value["tag"], "v2");
    }
    assert_eq!(old_calls.load(Ordering::SeqCst), total_ok);
}

#[test]
fn concurrent_disable_and_enable_never_allow_calls_after_disable_completed() {
    let catalog = CapabilityCatalog::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let handle = catalog
        .register_bound(
            declaration("media.play", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&calls), "v1"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let threads = 4;
    let calls_per_phase = 20;
    let start = Arc::new(Barrier::new(threads + 1));
    let disabled = Arc::new(Barrier::new(threads + 1));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let catalog = catalog.clone();
        let start = Arc::clone(&start);
        let disabled = Arc::clone(&disabled);
        let handle = handle.clone();
        handles.push(thread::spawn(move || {
            let mut phase1_ok = 0_usize;
            start.wait();
            for _ in 0..calls_per_phase {
                match catalog.call(
                    CallRequest::new(ALICE, "media.play", "before").with_handle(handle.clone()),
                ) {
                    Ok(outcome) => {
                        assert_eq!(outcome.generation, 1);
                        phase1_ok += 1;
                    }
                    Err(CatalogError::ProviderDisabled { .. }) => {}
                    Err(other) => panic!("unexpected error in phase 1: {other:?}"),
                }
            }
            disabled.wait();
            for _ in 0..calls_per_phase {
                match catalog.call(
                    CallRequest::new(ALICE, "media.play", "after").with_handle(handle.clone()),
                ) {
                    Err(CatalogError::ProviderDisabled { .. }) => {}
                    Ok(_) => panic!("call succeeded after disable completed"),
                    Err(other) => panic!("unexpected error in phase 2: {other:?}"),
                }
            }
            phase1_ok
        }));
    }

    start.wait();
    catalog.disable(&handle).unwrap();
    disabled.wait();

    let mut total_ok = 0;
    for handle in handles {
        total_ok += handle.join().expect("caller thread");
    }
    // Only successful calls reached the binding.
    assert_eq!(calls.load(Ordering::SeqCst), total_ok);

    // Enabling restores calls.
    catalog.enable(&handle).unwrap();
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "reenabled").with_handle(handle))
        .unwrap();
    assert_eq!(outcome.generation, 1);
    assert_eq!(calls.load(Ordering::SeqCst), total_ok + 1);
}

#[test]
fn concurrent_panics_and_errors_stay_isolated_per_call() {
    let catalog = CapabilityCatalog::new();
    let good_calls = Arc::new(AtomicUsize::new(0));
    catalog
        .register_bound(
            declaration("cap.panic", "cap.panic", "1.0.0"),
            panic_binding("concurrent boom"),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("cap.error", "cap.error", "1.0.0"),
            error_binding("io", "broken"),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("cap.good", "cap.good", "1.0.0"),
            counting_binding(Arc::clone(&good_calls), "good"),
        )
        .unwrap();
    for capability in ["cap.panic", "cap.error", "cap.good"] {
        catalog.grant(Grant::new(ALICE, capability)).unwrap();
    }

    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let catalog = catalog.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..15 {
                match catalog.call(CallRequest::new(ALICE, "cap.panic", "run")) {
                    Err(CatalogError::ProviderPanicked { provider_id, .. }) => {
                        assert_eq!(provider_id, "cap.panic");
                    }
                    other => panic!("expected ProviderPanicked, got {other:?}"),
                }
            }
        }));
    }
    for _ in 0..2 {
        let catalog = catalog.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..15 {
                match catalog.call(CallRequest::new(ALICE, "cap.error", "run")) {
                    Err(CatalogError::ProviderError { provider_id, .. }) => {
                        assert_eq!(provider_id, "cap.error");
                    }
                    other => panic!("expected ProviderError, got {other:?}"),
                }
            }
        }));
    }
    for _ in 0..2 {
        let catalog = catalog.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..15 {
                assert!(catalog
                    .call(CallRequest::new(ALICE, "cap.good", "run"))
                    .is_ok());
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }
    assert_eq!(good_calls.load(Ordering::SeqCst), 30);
    // State is intact after 30 panics and 30 errors.
    assert_eq!(catalog.list_providers().len(), 3);
    assert!(catalog
        .call(CallRequest::new(ALICE, "cap.good", "after"))
        .is_ok());
}

#[test]
fn injected_authorizer_is_checked_per_call_under_concurrency() {
    let authorizer = Arc::new(FixedAuthorizer::new(AuthorizationDecision::Granted));
    let catalog = CapabilityCatalog::with_authorizer(authorizer.clone());
    catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            echo_binding(),
        )
        .unwrap();

    let threads = 4;
    let per_thread = 10;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let catalog = catalog.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..per_thread {
                assert!(catalog
                    .call(CallRequest::new(ALICE, "media.play", "probe"))
                    .is_ok());
            }
        }));
    }
    for handle in handles {
        handle.join().expect("caller thread");
    }
    // One authorization query per call; no cross-call caching.
    assert_eq!(authorizer.calls(), threads * per_thread);
}

#[test]
fn concurrent_registrations_queries_and_calls_are_consistent() {
    let catalog = CapabilityCatalog::new();
    let shared_calls = Arc::new(AtomicUsize::new(0));
    let shared = catalog
        .register_bound(
            declaration("shared.media", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&shared_calls), "shared"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let threads = 4;
    let per_thread = 10;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for thread_index in 0..threads {
        let catalog = catalog.clone();
        let barrier = Arc::clone(&barrier);
        let shared = shared.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for item in 0..per_thread {
                let provider_id = format!("p-{thread_index}-{item}");
                let capability = format!("cap.t{thread_index}.i{item}");
                catalog
                    .register_bound(
                        declaration(&provider_id, &capability, "1.0.0"),
                        echo_binding(),
                    )
                    .expect("registration succeeds");
                catalog.grant(Grant::new(ALICE, &capability)).unwrap();
                // Self-consistent view of the provider being registered.
                let status = catalog.provider_status(&provider_id, None).unwrap();
                assert_eq!(
                    status.availability,
                    localreel_capabilities::Availability::Available
                );
                assert!(catalog
                    .call(CallRequest::new(ALICE, &capability, "probe").with_provider(provider_id))
                    .is_ok());
                // The shared provider remains callable throughout.
                assert!(catalog
                    .call(
                        CallRequest::new(ALICE, "media.play", "probe").with_handle(shared.clone())
                    )
                    .is_ok());
                // Listings are always sorted, so concurrent snapshots are
                // deterministic even while other threads register.
                let provider_ids: Vec<String> = catalog
                    .list_providers()
                    .into_iter()
                    .map(|status| status.provider_id)
                    .collect();
                let mut sorted = provider_ids.clone();
                sorted.sort();
                assert_eq!(provider_ids, sorted);
                let capabilities: Vec<String> = catalog
                    .list_capabilities()
                    .into_iter()
                    .map(|summary| summary.capability)
                    .collect();
                let mut sorted = capabilities.clone();
                sorted.sort();
                assert_eq!(capabilities, sorted);
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }

    assert_eq!(shared_calls.load(Ordering::SeqCst), threads * per_thread);
    assert_eq!(catalog.list_providers().len(), threads * per_thread + 1);
    assert_eq!(catalog.list_capabilities().len(), threads * per_thread + 1);
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "final"))
        .is_ok());
    // Every registered provider can still be removed by its current handle.
    let registered: Vec<ProviderHandle> = catalog
        .list_providers()
        .into_iter()
        .filter(|status| status.provider_id != "shared.media")
        .map(|status| status.handle)
        .collect();
    assert_eq!(registered.len(), threads * per_thread);
    for handle in registered {
        catalog.remove(&handle).unwrap();
    }
    assert_eq!(catalog.list_providers().len(), 1);
}

/// Authorizer that blocks inside `decide` until released, then delegates to a
/// real grant table. Used to prove no catalog lock is held while foreign code
/// (authorization) runs.
struct BlockingAuthorizer {
    started: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
    table: GrantTable,
}

impl BlockingAuthorizer {
    fn new() -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let authorizer = Arc::new(Self {
            started: Mutex::new(started_tx),
            release: Mutex::new(release_rx),
            table: GrantTable::new(),
        });
        (authorizer, started_rx, release_tx)
    }
}

impl Authorizer for BlockingAuthorizer {
    fn decide(&self, request: &AuthorizationRequest<'_>) -> AuthorizationDecision {
        let _ = self
            .started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send(());
        let _ = self
            .release
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv();
        self.table.decide(request)
    }

    fn grant(&self, grant: Grant) -> Result<(), CatalogError> {
        self.table.grant(grant)
    }
}

#[test]
fn no_catalog_lock_is_held_while_the_authorizer_runs() {
    let (authorizer, started, release) = BlockingAuthorizer::new();
    let catalog = CapabilityCatalog::with_authorizer(authorizer.clone());
    let first = catalog
        .register_bound(declaration("p.one", "cap.one", "1.0.0"), echo_binding())
        .unwrap();
    catalog.grant(Grant::new(ALICE, "cap.one")).unwrap();

    let caller_catalog = catalog.clone();
    let caller_handle = first.clone();
    let call = thread::spawn(move || {
        caller_catalog.call(CallRequest::new(ALICE, "cap.one", "probe").with_handle(caller_handle))
    });
    started
        .recv_timeout(Duration::from_secs(5))
        .expect("authorizer should start");

    // While `decide` is blocked, host-driven mutations and queries proceed:
    // no catalog lock is held across the authorizer call.
    let second = catalog
        .register_bound(declaration("p.two", "cap.two", "1.0.0"), echo_binding())
        .unwrap();
    assert_eq!(second.generation, 2);
    assert_eq!(catalog.list_providers().len(), 2);
    catalog.remove(&first).unwrap();
    assert_eq!(catalog.list_providers().len(), 1);

    release.send(()).expect("release authorizer");
    // The in-flight call had already resolved its target and is allowed to
    // complete on the removed generation; the next call sees the removal.
    let outcome = call
        .join()
        .expect("call thread")
        .expect("in-flight call completes");
    assert_eq!(outcome.provider_id, "p.one");
    assert_eq!(outcome.generation, 1);
    assert_eq!(
        catalog
            .call(CallRequest::new(ALICE, "cap.one", "next").with_handle(first))
            .unwrap_err(),
        CatalogError::ProviderRemoved {
            provider_id: "p.one".to_string()
        }
    );
}
