//! Fault isolation: provider errors, provider panics and authorizer panics
//! must be caught, typed and scoped to one call without polluting catalog state.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use localreel_capabilities::{
    AuthorizationDecision, Availability, CallRequest, CapabilityCatalog, CatalogError, Grant,
    ProviderBinding, ProviderError, ProviderLifecycle, ProviderRequest,
};
use support::*;

#[test]
fn provider_errors_are_typed_and_do_not_affect_other_providers() {
    let catalog = CapabilityCatalog::new();
    let good_calls = Arc::new(AtomicUsize::new(0));
    let failing = catalog
        .register_bound(
            declaration("cap.failing", "cap.failing", "1.0.0"),
            error_binding("not_found", "the thing is missing"),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("cap.good", "cap.good", "1.0.0"),
            counting_binding(Arc::clone(&good_calls), "good"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "cap.failing")).unwrap();
    catalog.grant(Grant::new(ALICE, "cap.good")).unwrap();

    for _ in 0..2 {
        let error = catalog
            .call(CallRequest::new(ALICE, "cap.failing", "read"))
            .unwrap_err();
        assert_eq!(
            error,
            CatalogError::ProviderError {
                provider_id: "cap.failing".to_string(),
                generation: failing.generation,
                error: ProviderError::new("not_found", "the thing is missing"),
            }
        );
        let message = format!("{error}");
        assert!(message.contains("cap.failing"));
        assert!(message.contains("not_found"));
        assert!(message.contains("the thing is missing"));
    }

    // The provider's declaration/availability are untouched by a provider error.
    let status = catalog
        .provider_status("cap.failing", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);
    assert_eq!(status.availability, Availability::Available);
    assert!(status.capabilities[0].callable);
    assert_eq!(status.handle, failing);

    // Other providers keep working before, between and after the failures.
    for expected in 1..=3 {
        let outcome = catalog
            .call(CallRequest::new(ALICE, "cap.good", "read"))
            .unwrap();
        assert_eq!(outcome.value["count"], expected);
    }
    assert_eq!(good_calls.load(Ordering::SeqCst), 3);

    // The failing provider is also reachable via an unpinned call (only one
    // provider offers the capability) and still maps to ProviderError.
    let error = catalog
        .call(CallRequest::new(ALICE, "cap.failing", "read"))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderError { .. }));
}

#[test]
fn provider_panics_are_caught_and_converted_without_poisoning_catalog_state() {
    let catalog = CapabilityCatalog::new();
    let good_calls = Arc::new(AtomicUsize::new(0));
    let panicking = catalog
        .register_bound(
            declaration("cap.panic", "cap.panic", "1.0.0"),
            panic_binding("boom inside provider"),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("cap.good", "cap.good", "1.0.0"),
            counting_binding(Arc::clone(&good_calls), "good"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "cap.panic")).unwrap();
    catalog.grant(Grant::new(ALICE, "cap.good")).unwrap();

    for _ in 0..3 {
        let error = catalog
            .call(CallRequest::new(ALICE, "cap.panic", "read"))
            .unwrap_err();
        assert_eq!(
            error,
            CatalogError::ProviderPanicked {
                provider_id: "cap.panic".to_string(),
                generation: panicking.generation,
                message: "boom inside provider".to_string(),
            }
        );
        assert!(format!("{error}").contains("boom inside provider"));
    }

    // Catalog state is not poisoned: the status is still available and
    // callable, and other providers keep working.
    let status = catalog
        .provider_status("cap.panic", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);
    assert_eq!(status.availability, Availability::Available);
    assert!(status.capabilities[0].callable);
    assert_eq!(status.handle, panicking);

    for expected in 1..=2 {
        let outcome = catalog
            .call(CallRequest::new(ALICE, "cap.good", "read"))
            .unwrap();
        assert_eq!(outcome.value["count"], expected);
    }
    assert_eq!(good_calls.load(Ordering::SeqCst), 2);

    // Host-driven mutations still acquire the (unpoisoned) lock and work.
    catalog
        .register_bound(
            declaration("cap.after", "cap.after", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "cap.after")).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "cap.after", "read"))
        .is_ok());
    catalog.disable(&panicking).unwrap();
    catalog.enable(&panicking).unwrap();
    catalog.remove(&panicking).unwrap();
    assert_eq!(
        catalog
            .call(CallRequest::new(ALICE, "cap.panic", "read"))
            .unwrap_err(),
        CatalogError::ProviderRemoved {
            provider_id: "cap.panic".to_string()
        }
    );
    // The good provider is still callable after the panic provider was removed.
    assert!(catalog
        .call(CallRequest::new(ALICE, "cap.good", "read"))
        .is_ok());
}

#[test]
fn panic_payloads_are_converted_to_bounded_deterministic_messages() {
    let catalog = CapabilityCatalog::new();

    // Non-string panic payload.
    let non_string: Arc<dyn ProviderBinding> = Arc::new(
        |_request: &ProviderRequest| -> Result<serde_json::Value, ProviderError> {
            std::panic::panic_any(42_u32)
        },
    );
    let handle = catalog
        .register_bound(
            declaration("cap.nonstring", "cap.nonstring", "1.0.0"),
            non_string,
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "cap.nonstring")).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "cap.nonstring", "read"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderPanicked {
            provider_id: "cap.nonstring".to_string(),
            generation: handle.generation,
            message: "non-string panic payload".to_string(),
        }
    );

    // Long formatted panic message: bounded to 512 characters.
    let long: Arc<dyn ProviderBinding> = Arc::new(
        |_request: &ProviderRequest| -> Result<serde_json::Value, ProviderError> {
            let huge = "x".repeat(700);
            panic!("long panic: {huge}");
        },
    );
    catalog
        .register_bound(declaration("cap.long", "cap.long", "1.0.0"), long)
        .unwrap();
    catalog.grant(Grant::new(ALICE, "cap.long")).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "cap.long", "read"))
        .unwrap_err();
    match error {
        CatalogError::ProviderPanicked { message, .. } => {
            assert_eq!(message.chars().count(), 512);
            assert!(message.starts_with("long panic: xxx"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn panicking_authorizer_is_caught_and_catalog_lifecycle_remains_usable() {
    let catalog = CapabilityCatalog::with_authorizer(Arc::new(PanickingAuthorizer));
    let handle = catalog
        .register_bound(declaration("cap.good", "cap.good", "1.0.0"), echo_binding())
        .unwrap();

    // Calls report AuthorizerPanicked rather than unwinding into the host.
    let error = catalog
        .call(CallRequest::new(ALICE, "cap.good", "read"))
        .unwrap_err();
    match &error {
        CatalogError::AuthorizerPanicked { message } => {
            assert!(message.contains("authorizer exploded"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(format!("{error}").contains("authorizer panicked"));

    // Caller-aware queries report the same typed error.
    assert!(matches!(
        catalog.provider_status("cap.good", Some(&alice_view())),
        Err(CatalogError::AuthorizerPanicked { .. })
    ));
    assert!(matches!(
        catalog.describe_capability("cap.good", Some(&alice_view())),
        Err(CatalogError::AuthorizerPanicked { .. })
    ));
    assert!(matches!(
        catalog.authorization_status(ALICE, "cap.good", None, None),
        Err(CatalogError::AuthorizerPanicked { .. })
    ));

    // The default grant/revoke methods on the custom authorizer report
    // AuthorizationUnsupported (they never reach a panic).
    assert_eq!(
        catalog.grant(Grant::new(ALICE, "cap.good")).unwrap_err(),
        CatalogError::AuthorizationUnsupported
    );
    assert_eq!(
        catalog.revoke(ALICE, "cap.good").unwrap_err(),
        CatalogError::AuthorizationUnsupported
    );

    // Structural queries and host-driven mutations still work: no lock was
    // poisoned because authorizer calls happen outside catalog locks.
    let structural = catalog.provider_status("cap.good", None).unwrap();
    assert_eq!(structural.availability, Availability::Available);
    assert!(structural.capabilities[0].authorization.is_none());
    assert_eq!(catalog.list_providers().len(), 1);
    assert_eq!(
        catalog
            .describe_capability("cap.good", None)
            .unwrap()
            .providers
            .len(),
        1
    );
    catalog.disable(&handle).unwrap();
    catalog.enable(&handle).unwrap();
    catalog
        .register_bound(
            declaration("cap.other", "cap.other", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    assert_eq!(catalog.list_providers().len(), 2);
    catalog.remove(&handle).unwrap();
    assert_eq!(catalog.list_providers().len(), 1);
}

#[test]
fn panicking_authorizer_during_dependency_evaluation_is_also_caught() {
    // A custom authorizer that only panics when asked about the dependency
    // capability: the consumer's own capability passes, the dependency check
    // panics, and the error must still be typed.
    struct DependencyPanicker;
    impl localreel_capabilities::Authorizer for DependencyPanicker {
        fn decide(
            &self,
            request: &localreel_capabilities::AuthorizationRequest<'_>,
        ) -> AuthorizationDecision {
            if request.capability == "storage.provider" {
                panic!("dependency authorization exploded");
            }
            AuthorizationDecision::Granted
        }
    }

    let catalog = CapabilityCatalog::with_authorizer(Arc::new(DependencyPanicker));
    catalog
        .register_bound(
            declaration("media.player", "media.play", "1.0.0")
                .require("storage.provider", "^1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("store.local", "storage.provider", "1.0.0"),
            echo_binding(),
        )
        .unwrap();

    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    match &error {
        CatalogError::AuthorizerPanicked { message } => {
            assert!(message.contains("dependency authorization exploded"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    // A direct call that also needs a `storage.provider` decision reports the
    // same typed authorizer panic instead of unwinding.
    assert!(matches!(
        catalog
            .call(CallRequest::new(ALICE, "storage.provider", "read").with_provider("store.local"))
            .unwrap_err(),
        CatalogError::AuthorizerPanicked { .. }
    ));
    // Structural status is unaffected.
    assert_eq!(
        catalog
            .provider_status("store.local", None)
            .unwrap()
            .availability,
        Availability::Available
    );
}
