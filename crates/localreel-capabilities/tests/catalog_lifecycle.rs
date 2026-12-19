//! Host-driven lifecycle: report_failure/disable/enable/replace/remove,
//! generation handles, stale handles, in-flight calls and consumer diagnostics.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use localreel_capabilities::{
    Availability, CallRequest, CapabilityCatalog, CatalogError, Grant, ProviderDeclaration,
    ProviderHandle, ProviderLifecycle, RejectionReason,
};
use support::*;

fn declared(id: &str, capability: &str, version: &str) -> ProviderDeclaration {
    declaration(id, capability, version)
}

#[test]
fn lifecycle_operations_require_current_handles_and_stale_handles_fail_distinctly() {
    let catalog = CapabilityCatalog::new();
    let first = catalog
        .register_bound(
            declared("media.play", "media.play", "1.0.0"),
            tagged_binding("v1"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    // A handle-pinned call for a capability the provider does not offer is
    // reported as CapabilityNotOffered (not hidden behind another error).
    let error = catalog
        .call(CallRequest::new(ALICE, "storage.provider", "read").with_handle(first.clone()))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::CapabilityNotOffered {
            provider_id: "media.play".to_string(),
            capability: "storage.provider".to_string(),
        }
    );

    // report_failure -> call fails distinctly; enable restores the same generation.
    catalog.report_failure(&first, "crashed").unwrap();
    let status = catalog.provider_status("media.play", None).unwrap();
    assert_eq!(
        status.lifecycle,
        ProviderLifecycle::Failed {
            reason: "crashed".to_string()
        }
    );
    assert_eq!(
        status.availability,
        Availability::Failed {
            reason: "crashed".to_string()
        }
    );
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderFailed {
            provider_id: "media.play".to_string(),
            reason: "crashed".to_string(),
        }
    );
    catalog.enable(&first).unwrap();
    assert_eq!(
        catalog.provider_status("media.play", None).unwrap().handle,
        first
    );
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .is_ok());

    // disable/enable are idempotent and keep the generation.
    catalog.disable(&first).unwrap();
    catalog.disable(&first).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderDisabled { .. }));
    catalog.enable(&first).unwrap();
    catalog.enable(&first).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .is_ok());

    // A failure reported while disabled is cleared by enable.
    catalog.disable(&first).unwrap();
    catalog.report_failure(&first, "late failure").unwrap();
    let status = catalog.provider_status("media.play", None).unwrap();
    assert!(matches!(status.lifecycle, ProviderLifecycle::Failed { .. }));
    catalog.enable(&first).unwrap();
    assert_eq!(
        catalog
            .provider_status("media.play", None)
            .unwrap()
            .lifecycle,
        ProviderLifecycle::Active
    );

    // Replace -> new generation; every operation on the old handle is stale.
    let second = catalog
        .replace_bound(
            &first,
            declared("media.play", "media.play", "2.0.0"),
            tagged_binding("v2"),
        )
        .unwrap();
    assert_eq!(second, ProviderHandle::new("media.play", 2));
    assert_eq!(
        catalog.disable(&first).unwrap_err(),
        CatalogError::StaleHandle {
            provider_id: "media.play".to_string(),
            expected_generation: 2,
            actual_generation: 1,
        }
    );
    assert!(matches!(
        catalog.enable(&first).unwrap_err(),
        CatalogError::StaleHandle { .. }
    ));
    assert!(matches!(
        catalog.report_failure(&first, "x").unwrap_err(),
        CatalogError::StaleHandle { .. }
    ));
    assert!(matches!(
        catalog.remove(&first).unwrap_err(),
        CatalogError::StaleHandle { .. }
    ));
    assert!(matches!(
        catalog.bind(&first, tagged_binding("x")).unwrap_err(),
        CatalogError::StaleHandle { .. }
    ));
    assert!(matches!(
        catalog
            .replace_bound(
                &first,
                declared("media.play", "media.play", "3.0.0"),
                echo_binding()
            )
            .unwrap_err(),
        CatalogError::StaleHandle { .. }
    ));
    assert!(matches!(
        catalog
            .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(first.clone()))
            .unwrap_err(),
        CatalogError::StaleHandle {
            expected_generation: 2,
            actual_generation: 1,
            ..
        }
    ));
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap();
    assert_eq!(outcome.generation, 2);
    assert_eq!(outcome.value["tag"], "v2");

    // Replacing with an unbound declaration yields a declaration-only new
    // generation.
    let third = catalog
        .replace(&second, declared("media.play", "media.play", "3.0.0"), None)
        .unwrap();
    assert_eq!(third, ProviderHandle::new("media.play", 3));
    let status = catalog.provider_status("media.play", None).unwrap();
    assert_eq!(status.availability, Availability::NotBound);
    assert_eq!(
        catalog
            .call(CallRequest::new(ALICE, "media.play", "probe"))
            .unwrap_err(),
        CatalogError::ProviderNotBound {
            provider_id: "media.play".to_string()
        }
    );
    catalog.bind(&third, tagged_binding("v3")).unwrap();
    assert_eq!(
        catalog
            .call(CallRequest::new(ALICE, "media.play", "probe"))
            .unwrap()
            .value["tag"],
        "v3"
    );
    assert!(matches!(
        catalog.bind(&third, echo_binding()).unwrap_err(),
        CatalogError::ProviderAlreadyBound { generation: 3, .. }
    ));

    // Removed: both the current and any older handle report ProviderRemoved.
    catalog.remove(&third).unwrap();
    for handle in [&first, &second, &third] {
        assert!(matches!(
            catalog.remove(handle).unwrap_err(),
            CatalogError::ProviderRemoved { .. }
        ));
        assert!(matches!(
            catalog
                .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(handle.clone()))
                .unwrap_err(),
            CatalogError::ProviderRemoved { .. }
        ));
    }
}

#[test]
fn replace_while_a_call_is_in_flight_routes_new_calls_to_the_new_generation() {
    let catalog = CapabilityCatalog::new();
    let blocking = blocking_binding();
    let first = catalog
        .register_bound(
            declared("media.play", "media.play", "1.0.0"),
            blocking.binding,
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let caller_handle = first.clone();
    let caller_catalog = catalog.clone();
    let call = thread::spawn(move || {
        caller_catalog
            .call(CallRequest::new(ALICE, "media.play", "in-flight").with_handle(caller_handle))
    });
    blocking
        .started
        .recv_timeout(Duration::from_secs(5))
        .expect("binding should start");

    // replace must not block on the in-flight call (calls run outside locks).
    let second = catalog
        .replace_bound(
            &first,
            declared("media.play", "media.play", "2.0.0"),
            tagged_binding("v2"),
        )
        .unwrap();
    assert_eq!(second.generation, 2);

    // While the old call is still running, new calls already route to the new
    // generation and the old handle is stale.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "pinned-old").with_handle(first.clone()))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::StaleHandle {
            expected_generation: 2,
            actual_generation: 1,
            ..
        }
    ));
    let routed = catalog
        .call(CallRequest::new(ALICE, "media.play", "routed-new"))
        .unwrap();
    assert_eq!(routed.generation, 2);
    assert_eq!(routed.value["tag"], "v2");

    // Release the old in-flight call: it completes on the old generation.
    blocking.release.send(()).expect("release binding");
    let in_flight = call
        .join()
        .expect("call thread")
        .expect("in-flight call completes");
    assert_eq!(in_flight.generation, 1);
    assert_eq!(in_flight.value["done"], true);

    // Later calls still never use the old generation.
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "after"))
        .unwrap();
    assert_eq!(outcome.generation, 2);
    assert_eq!(
        catalog.provider_status("media.play", None).unwrap().handle,
        second
    );
}

#[test]
fn disable_and_remove_while_a_call_is_in_flight_let_it_complete_but_block_later_calls() {
    let catalog = CapabilityCatalog::new();
    let blocking = blocking_binding();
    let handle = catalog
        .register_bound(
            declared("media.play", "media.play", "1.0.0"),
            blocking.binding,
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    // Disable while a call is in flight.
    let caller_catalog = catalog.clone();
    let caller_handle = handle.clone();
    let call = thread::spawn(move || {
        caller_catalog.call(CallRequest::new(ALICE, "media.play", "one").with_handle(caller_handle))
    });
    blocking
        .started
        .recv_timeout(Duration::from_secs(5))
        .expect("binding should start");
    catalog.disable(&handle).unwrap();
    // Catalog state reflects the disable immediately while the call is running.
    assert_eq!(
        catalog
            .provider_status("media.play", None)
            .unwrap()
            .availability,
        Availability::Disabled
    );
    blocking.release.send(()).expect("release binding");
    let in_flight = call
        .join()
        .expect("call thread")
        .expect("in-flight call completes");
    assert_eq!(in_flight.generation, 1);

    // Subsequent calls fail until the host enables the provider.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "two").with_handle(handle.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderDisabled { .. }));
    catalog.enable(&handle).unwrap();

    // Remove while another call is in flight.
    let caller_catalog = catalog.clone();
    let caller_handle = handle.clone();
    let call = thread::spawn(move || {
        caller_catalog
            .call(CallRequest::new(ALICE, "media.play", "three").with_handle(caller_handle))
    });
    blocking
        .started
        .recv_timeout(Duration::from_secs(5))
        .expect("binding should start");
    catalog.remove(&handle).unwrap();
    blocking.release.send(()).expect("release binding");
    let in_flight = call
        .join()
        .expect("call thread")
        .expect("in-flight call completes");
    assert_eq!(in_flight.generation, 1);

    // Later calls fail with ProviderRemoved (pinned) or Removed diagnostics.
    assert!(matches!(
        catalog
            .call(CallRequest::new(ALICE, "media.play", "four").with_handle(handle.clone()))
            .unwrap_err(),
        CatalogError::ProviderRemoved { .. }
    ));
    assert_eq!(
        catalog
            .call(CallRequest::new(ALICE, "media.play", "five"))
            .unwrap_err(),
        CatalogError::ProviderRemoved {
            provider_id: "media.play".to_string()
        }
    );
}

#[test]
fn failure_reported_during_an_in_flight_call_does_not_pollute_catalog_state() {
    let catalog = CapabilityCatalog::new();
    let blocking = blocking_binding();
    let handle = catalog
        .register_bound(
            declared("media.play", "media.play", "1.0.0"),
            blocking.binding,
        )
        .unwrap();
    let other_calls = Arc::new(AtomicUsize::new(0));
    let other = catalog
        .register_bound(
            declared("storage.local", "storage.provider", "1.0.0"),
            counting_binding(Arc::clone(&other_calls), "other"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();

    let caller_catalog = catalog.clone();
    let caller_handle = handle.clone();
    let call = thread::spawn(move || {
        caller_catalog
            .call(CallRequest::new(ALICE, "media.play", "slow").with_handle(caller_handle))
    });
    blocking
        .started
        .recv_timeout(Duration::from_secs(5))
        .expect("binding should start");

    // Host reports the provider failed while its call is still executing.
    catalog.report_failure(&handle, "watchdog timeout").unwrap();
    // Another provider keeps working immediately.
    assert!(catalog
        .call(CallRequest::new(ALICE, "storage.provider", "read"))
        .is_ok());
    assert_eq!(other_calls.load(Ordering::SeqCst), 1);

    blocking.release.send(()).expect("release binding");
    let in_flight = call
        .join()
        .expect("call thread")
        .expect("in-flight call completes");
    assert_eq!(in_flight.generation, 1);

    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "next").with_handle(handle.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderFailed { .. }));
    let status = catalog.provider_status("storage.local", None).unwrap();
    assert_eq!(status.availability, Availability::Available);
    assert_eq!(other, ProviderHandle::new("storage.local", 2));

    // The failed provider becomes callable again after enable.
    catalog.enable(&handle).unwrap();
    assert_eq!(
        catalog
            .provider_status("media.play", None)
            .unwrap()
            .availability,
        Availability::Available
    );
    blocking.release.send(()).expect("release binding");
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "recovered").with_handle(handle))
        .unwrap();
    assert_eq!(outcome.generation, 1);
}

#[test]
fn consumer_diagnostics_follow_dependency_lifecycle_events() {
    let catalog = CapabilityCatalog::new();
    let consumer = catalog
        .register_bound(
            ProviderDeclaration::new("media.player", "1.0.0")
                .with_roles(["server"])
                .provide("media.play", "1.0.0")
                .require("storage.provider", "^1.0.0"),
            tagged_binding("player"),
        )
        .unwrap();
    let store = catalog
        .register_bound(
            declared("store.local", "storage.provider", "1.0.0"),
            tagged_binding("store"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    let problem_of = |catalog: &CapabilityCatalog| {
        let error = catalog
            .call(CallRequest::new(ALICE, "media.play", "play"))
            .unwrap_err();
        match error {
            CatalogError::DependencyUnsatisfied { issues, .. } => {
                assert_eq!(issues.len(), 1);
                assert_eq!(issues[0].capability, "storage.provider");
                issues[0].problem.clone()
            }
            other => panic!("expected DependencyUnsatisfied, got {other:?}"),
        }
    };

    // Disable the dependency provider.
    catalog.disable(&store).unwrap();
    let problem = problem_of(&catalog);
    assert!(matches!(
        problem,
        localreel_capabilities::DependencyProblem::Unavailable { ref candidates }
            if candidates[0].reason == RejectionReason::Disabled
    ));
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert!(matches!(
        status.availability,
        Availability::DependencyUnsatisfied { .. }
    ));
    catalog.enable(&store).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Report failure on the dependency provider.
    catalog.report_failure(&store, "exited").unwrap();
    let problem = problem_of(&catalog);
    assert!(matches!(
        problem,
        localreel_capabilities::DependencyProblem::Unavailable { ref candidates }
            if matches!(&candidates[0].reason, RejectionReason::Failed { reason } if reason == "exited")
    ));
    catalog.enable(&store).unwrap();

    // Replace the dependency provider with an incompatible version.
    let store_v2 = catalog
        .replace_bound(
            &store,
            declared("store.local", "storage.provider", "2.0.0"),
            tagged_binding("store-v2"),
        )
        .unwrap();
    let problem = problem_of(&catalog);
    assert!(matches!(
        problem,
        localreel_capabilities::DependencyProblem::VersionMismatch { .. }
    ));
    // Replace again with a compatible version: the consumer works on the new
    // generation.
    let store_v3 = catalog
        .replace_bound(
            &store_v2,
            declared("store.local", "storage.provider", "1.5.0"),
            tagged_binding("store-v3"),
        )
        .unwrap();
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap();
    assert_eq!(outcome.provider_id, "media.player");
    assert_eq!(outcome.generation, consumer.generation);
    assert_eq!(store_v3.generation, 4);

    // Remove the dependency provider.
    catalog.remove(&store_v3).unwrap();
    let problem = problem_of(&catalog);
    assert!(matches!(
        problem,
        localreel_capabilities::DependencyProblem::Unavailable { ref candidates }
            if candidates[0].reason == RejectionReason::Removed
    ));

    // Re-registering the dependency under a new generation restores the consumer.
    catalog
        .register_bound(
            declared("store.local", "storage.provider", "1.0.0"),
            tagged_binding("store-v4"),
        )
        .unwrap();
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap();
    assert_eq!(outcome.generation, consumer.generation);
}

#[test]
fn a_failed_provider_does_not_affect_other_providers() {
    let catalog = CapabilityCatalog::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let failing = catalog
        .register_bound(
            declared("media.play", "media.play", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog
        .register_bound(
            declared("storage.local", "storage.provider", "1.0.0"),
            counting_binding(Arc::clone(&calls), "storage"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();

    catalog.report_failure(&failing, "crashed").unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_provider("media.play"))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderFailed { .. }));

    // The other provider is unaffected.
    for _ in 0..3 {
        assert!(catalog
            .call(CallRequest::new(ALICE, "storage.provider", "read"))
            .is_ok());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // Unpinned calls for `media.play` explain the failure of the only candidate.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderFailed {
            provider_id: "media.play".to_string(),
            reason: "crashed".to_string(),
        }
    );
}

#[test]
fn binding_a_stale_or_removed_handle_is_rejected() {
    let catalog = CapabilityCatalog::new();
    let first = catalog
        .declare(declared("media.play", "media.play", "1.0.0"))
        .unwrap();
    let second = catalog
        .replace(&first, declared("media.play", "media.play", "2.0.0"), None)
        .unwrap();
    assert!(matches!(
        catalog.bind(&first, echo_binding()).unwrap_err(),
        CatalogError::StaleHandle { .. }
    ));
    catalog.remove(&second).unwrap();
    assert!(matches!(
        catalog.bind(&second, echo_binding()).unwrap_err(),
        CatalogError::ProviderRemoved { .. }
    ));
}

#[test]
fn provider_ids_are_unique_instances_with_generations() {
    let catalog = CapabilityCatalog::new();
    let a1 = catalog
        .register_bound(declared("p.a", "cap.a", "1.0.0"), echo_binding())
        .unwrap();
    let b1 = catalog
        .register_bound(declared("p.b", "cap.b", "1.0.0"), echo_binding())
        .unwrap();
    assert_eq!(a1, ProviderHandle::new("p.a", 1));
    assert_eq!(b1, ProviderHandle::new("p.b", 2));
    // Replacing one provider allocates the next global generation and leaves
    // the other provider's handle current.
    let a2 = catalog
        .replace_bound(&a1, declared("p.a", "cap.a", "2.0.0"), echo_binding())
        .unwrap();
    assert_eq!(a2, ProviderHandle::new("p.a", 3));
    catalog.disable(&b1).unwrap();
    assert_eq!(catalog.provider_status("p.b", None).unwrap().handle, b1);
    assert_eq!(catalog.provider_status("p.a", None).unwrap().handle, a2);
}
