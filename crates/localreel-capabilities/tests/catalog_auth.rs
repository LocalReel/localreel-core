//! Authorization: per-call checks, grant/revoke, caller/provider scoping,
//! expiry with host time, injected authorizers and in-flight revocation.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use localreel_capabilities::{
    AuthorizationDecision, CallRequest, CapabilityCatalog, CatalogError, Grant, GrantTable,
    ResolveRequest,
};
use support::*;

#[test]
fn grant_is_required_and_revocation_takes_effect_on_the_next_call() {
    let catalog = CapabilityCatalog::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let handle = catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&calls), "media"),
        )
        .unwrap();

    // No grant yet: Unknown, not granted, binding never invoked.
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", Some("media.local"), None)
            .unwrap(),
        AuthorizationDecision::Unknown
    );
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::Unauthorized {
            caller: ALICE.to_string(),
            capability: "media.play".to_string(),
            provider_id: "media.local".to_string(),
            status: AuthorizationDecision::Unknown,
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Grant ALICE: the next call succeeds.
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", Some("media.local"), None)
            .unwrap(),
        AuthorizationDecision::Granted
    );
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap();
    assert_eq!(outcome.generation, handle.generation);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A second caller is unaffected by ALICE's grant.
    let error = catalog
        .call(CallRequest::new(BOB, "media.play", "probe"))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            status: AuthorizationDecision::Unknown,
            ..
        }
    ));

    // Revoke ALICE: the very next call fails; BOB's independent grant still works.
    catalog.grant(Grant::new(BOB, "media.play")).unwrap();
    assert!(catalog.revoke(ALICE, "media.play").unwrap());
    assert!(!catalog.revoke(ALICE, "media.play").unwrap());
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert!(matches!(error, CatalogError::Unauthorized { .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(catalog
        .call(CallRequest::new(BOB, "media.play", "probe"))
        .is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Pinned-handle calls are authorized per call too.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(handle.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::Unauthorized { .. }));
    let error = catalog
        .resolve(ResolveRequest::new(ALICE, "media.play"))
        .unwrap_err();
    assert!(matches!(error, CatalogError::Unauthorized { .. }));
}

#[test]
fn provider_scoped_grants_take_precedence_and_revoke_individually() {
    let catalog = CapabilityCatalog::new();
    let calls = Arc::new(AtomicUsize::new(0));
    catalog
        .register_bound(
            declaration("p1", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&calls), "p1"),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("p2", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&calls), "p2"),
        )
        .unwrap();

    // Capability-wide grant: both providers are authorized for ALICE.
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_provider("p1"))
        .is_ok());
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_provider("p2"))
        .is_ok());

    // Provider-scoped grant for p1 overrides the wide grant; expired here.
    catalog
        .grant(
            Grant::new(ALICE, "media.play")
                .for_provider("p1")
                .expires_at(100),
        )
        .unwrap();
    let error = catalog
        .call(
            CallRequest::new(ALICE, "media.play", "probe")
                .with_provider("p1")
                .with_now(100),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            ref provider_id,
            status: AuthorizationDecision::Expired,
            ..
        } if provider_id == "p1"
    ));
    // p2 still uses the wide grant at the same time.
    assert!(catalog
        .call(
            CallRequest::new(ALICE, "media.play", "probe")
                .with_provider("p2")
                .with_now(100)
        )
        .is_ok());
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", Some("p2"), Some(100))
            .unwrap(),
        AuthorizationDecision::Granted
    );

    // Revoking the scoped grant exposes the wide grant again.
    assert!(catalog.revoke_provider(ALICE, "media.play", "p1").unwrap());
    assert!(!catalog.revoke_provider(ALICE, "media.play", "p1").unwrap());
    assert!(catalog
        .call(
            CallRequest::new(ALICE, "media.play", "probe")
                .with_provider("p1")
                .with_now(100)
        )
        .is_ok());

    // Revoking the capability-wide grant removes every provider scope.
    assert!(catalog.revoke(ALICE, "media.play").unwrap());
    for provider_id in ["p1", "p2"] {
        assert!(matches!(
            catalog
                .call(CallRequest::new(ALICE, "media.play", "probe").with_provider(provider_id))
                .unwrap_err(),
            CatalogError::Unauthorized { .. }
        ));
    }
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", None, None)
            .unwrap(),
        AuthorizationDecision::Unknown
    );
}

#[test]
fn expiring_grants_use_host_time_and_fail_closed_without_it() {
    let catalog = CapabilityCatalog::new();
    let calls = Arc::new(AtomicUsize::new(0));
    catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&calls), "media"),
        )
        .unwrap();
    catalog
        .grant(Grant::new(ALICE, "media.play").expires_at(1_000))
        .unwrap();

    // Before expiry: granted.
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_now(999))
        .is_ok());
    // At expiry: expired.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_now(1_000))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            status: AuthorizationDecision::Expired,
            ..
        }
    ));
    // After expiry: expired.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_now(5_000))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            status: AuthorizationDecision::Expired,
            ..
        }
    ));
    // No host time with an expiring grant: fail closed.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            status: AuthorizationDecision::Expired,
            ..
        }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // The time is supplied by the host; the same state + same time is
    // deterministic and nothing reads a clock.
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", None, Some(999))
            .unwrap(),
        AuthorizationDecision::Granted
    );
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", None, Some(1_000))
            .unwrap(),
        AuthorizationDecision::Expired
    );

    // A non-expiring grant restores access.
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .is_ok());
}

#[test]
fn in_flight_call_completes_after_revocation_but_the_next_call_fails() {
    let catalog = CapabilityCatalog::new();
    let blocking = blocking_binding();
    let handle = catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            blocking.binding,
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let caller_catalog = catalog.clone();
    let caller_handle = handle.clone();
    let call = thread::spawn(move || {
        caller_catalog
            .call(CallRequest::new(ALICE, "media.play", "slow").with_handle(caller_handle))
    });

    // Wait until the binding is definitely executing (call has passed auth).
    blocking
        .started
        .recv_timeout(Duration::from_secs(5))
        .expect("binding should start");

    // Revoke while the call is in flight.
    assert!(catalog.revoke(ALICE, "media.play").unwrap());
    blocking.release.send(()).expect("release binding");

    // The in-flight call is allowed to complete.
    let outcome = call
        .join()
        .expect("call thread")
        .expect("in-flight call completes");
    assert_eq!(outcome.provider_id, "media.local");
    assert_eq!(outcome.value["done"], true);

    // The next call sees the revocation and never reaches the binding.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "next").with_handle(handle))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            status: AuthorizationDecision::Unknown,
            ..
        }
    ));
}

#[test]
fn injected_authorizer_is_consulted_on_every_call_and_toggle_takes_effect() {
    let authorizer = Arc::new(ToggleAuthorizer::new(true));
    let catalog = CapabilityCatalog::with_authorizer(authorizer.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            counting_binding(Arc::clone(&calls), "media"),
        )
        .unwrap();

    // Two calls -> at least two decisions (once per call, never cached).
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "one"))
        .is_ok());
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "two"))
        .is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(authorizer.calls(), 2);

    // Toggling the injected authorizer takes effect on the next call.
    authorizer.set(false);
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "three"))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            status: AuthorizationDecision::Unknown,
            ..
        }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", None, None)
            .unwrap(),
        AuthorizationDecision::Unknown
    );

    // The injected authorizer only implements decide; grant/revoke report
    // AuthorizationUnsupported instead of silently doing nothing.
    assert_eq!(
        catalog.grant(Grant::new(ALICE, "media.play")).unwrap_err(),
        CatalogError::AuthorizationUnsupported
    );
    assert_eq!(
        catalog.revoke(ALICE, "media.play").unwrap_err(),
        CatalogError::AuthorizationUnsupported
    );
    assert_eq!(
        catalog
            .revoke_provider(ALICE, "media.play", "media.local")
            .unwrap_err(),
        CatalogError::AuthorizationUnsupported
    );
}

#[test]
fn injected_authorizer_can_deny_and_the_decision_is_visible_in_queries() {
    let authorizer = Arc::new(FixedAuthorizer::new(AuthorizationDecision::Denied));
    let catalog = CapabilityCatalog::with_authorizer(authorizer.clone());
    catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            echo_binding(),
        )
        .unwrap();

    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::Unauthorized {
            caller: ALICE.to_string(),
            capability: "media.play".to_string(),
            provider_id: "media.local".to_string(),
            status: AuthorizationDecision::Denied,
        }
    );
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", None, None)
            .unwrap(),
        AuthorizationDecision::Denied
    );
    let status = catalog
        .provider_status("media.local", Some(&alice_view()))
        .unwrap();
    assert_eq!(
        status.capabilities[0].authorization,
        Some(AuthorizationDecision::Denied)
    );
    assert!(!status.capabilities[0].callable);
    // The structural view never consults the authorizer.
    let before = authorizer.calls();
    let structural = catalog.provider_status("media.local", None).unwrap();
    assert!(structural.capabilities[0].authorization.is_none());
    assert_eq!(authorizer.calls(), before);
}

#[test]
fn grants_can_precede_registration_and_the_builtin_table_is_reusable() {
    let table = Arc::new(GrantTable::new());
    let catalog = CapabilityCatalog::with_authorizer(table.clone());
    // An unknown capability simply has no grant: Unknown, not an error.
    assert_eq!(
        catalog
            .authorization_status(ALICE, "future.cap", None, None)
            .unwrap(),
        AuthorizationDecision::Unknown
    );
    // Grant before any provider exists.
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    assert_eq!(
        catalog
            .authorization_status(ALICE, "media.play", Some("media.local"), None)
            .unwrap(),
        AuthorizationDecision::Granted
    );
    assert_eq!(table.len(), 1);

    catalog
        .register_bound(
            declaration("media.local", "media.play", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .is_ok());

    // Validation of grant/revoke inputs is structural.
    assert!(matches!(
        catalog.grant(Grant::new("", "media.play")),
        Err(CatalogError::InvalidCaller { .. })
    ));
    assert!(matches!(
        catalog.grant(Grant::new(ALICE, "media")),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));
    assert!(matches!(
        catalog.grant(Grant::new(ALICE, "media.play").for_provider("Bad")),
        Err(CatalogError::InvalidProviderId { .. })
    ));
    assert!(matches!(
        catalog.revoke("", "media.play"),
        Err(CatalogError::InvalidCaller { .. })
    ));
    assert!(matches!(
        catalog.revoke(ALICE, "media"),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));
    assert!(matches!(
        catalog.revoke_provider(ALICE, "media.play", "Bad"),
        Err(CatalogError::InvalidProviderId { .. })
    ));
}
