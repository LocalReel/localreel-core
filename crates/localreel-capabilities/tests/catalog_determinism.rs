//! Determinism: identical state + inputs give byte-identical query results,
//! errors and ordering, independent of registration/declaration order, and
//! queries never mutate or consume generations.

mod support;

use localreel_capabilities::{
    AuthorizationDecision, CallRequest, CapabilityCatalog, CatalogError, ExternalCapability, Grant,
    ProviderDeclaration, ProviderHandle, ProviderSource, ResolveRequest, Viewer,
};
use support::*;

/// Build a catalog with a representative mix of states. Everything is
/// deterministic: no clock, randomness, I/O or counters in outputs.
fn build() -> (CapabilityCatalog, ProviderHandle) {
    let catalog = CapabilityCatalog::new();
    let a_media = catalog
        .register_bound(
            ProviderDeclaration::new("a.media", "1.0.0")
                .with_roles(["server"])
                .with_platforms(["windows"])
                .with_arch(["x64"])
                .provide("media.play", "1.0.0")
                .require("storage.provider", "^1.0.0"),
            tagged_binding("a"),
        )
        .unwrap();
    catalog
        .register_bound(
            ProviderDeclaration::new("b.media", "2.0.0")
                .with_roles(["server", "desktop"])
                .with_platforms(["linux"])
                .with_arch(["arm64"])
                .with_source(ProviderSource::Sidecar {
                    plugin_id: "media".to_string(),
                })
                .with_package("localreel.media", Some("sidecar"))
                .provide("media.play", "2.0.0")
                .provide("zeta.cap", "1.0.0")
                .provide("alpha.cap", "1.0.0"),
            tagged_binding("b"),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("store.local", "storage.provider", "1.2.0"),
            tagged_binding("store"),
        )
        .unwrap();
    catalog
        .register_bound(
            ProviderDeclaration::new("cycle.a", "1.0.0")
                .with_roles(["server"])
                .provide("cycle.a.cap", "1.0.0")
                .require("cycle.b.cap", "^1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog
        .register_bound(
            ProviderDeclaration::new("cycle.b", "1.0.0")
                .with_roles(["server"])
                .provide("cycle.b.cap", "1.0.0")
                .require("cycle.a.cap", "^1.0.0"),
            echo_binding(),
        )
        .unwrap();
    let disabled = catalog
        .register_bound(
            declaration("disabled.provider", "disabled.cap", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog.disable(&disabled).unwrap();
    let failed = catalog
        .register_bound(
            declaration("failed.provider", "failed.cap", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog
        .report_failure(&failed, "plugin process exited")
        .unwrap();
    catalog
        .register_external(ExternalCapability::new("paired.cap", "1.0.0", "host"))
        .unwrap();
    catalog
        .register_external(ExternalCapability::new(
            "storage.provider",
            "2.0.0",
            "paired",
        ))
        .unwrap();
    for capability in [
        "media.play",
        "storage.provider",
        "cycle.a.cap",
        "cycle.b.cap",
        "disabled.cap",
        "failed.cap",
    ] {
        catalog.grant(Grant::new(ALICE, capability)).unwrap();
    }
    catalog
        .grant(Grant::new(BOB, "media.play").for_provider("b.media"))
        .unwrap();
    (catalog, a_media)
}

/// Serialize a representative set of queries, calls and errors.
fn observations(catalog: &CapabilityCatalog, a_media: &ProviderHandle) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<serde_json::Value>, value: serde_json::Value| out.push(value);

    push(
        &mut out,
        serde_json::to_value(catalog.list_providers()).unwrap(),
    );
    push(
        &mut out,
        serde_json::to_value(catalog.list_capabilities()).unwrap(),
    );
    push(
        &mut out,
        serde_json::to_value(catalog.external_capabilities()).unwrap(),
    );

    for capability in [
        "media.play",
        "storage.provider",
        "cycle.a.cap",
        "disabled.cap",
        "failed.cap",
        "paired.cap",
        "alpha.cap",
    ] {
        push(
            &mut out,
            serde_json::to_value(
                catalog
                    .describe_capability(capability, Some(&alice_view()))
                    .unwrap(),
            )
            .unwrap(),
        );
        push(
            &mut out,
            serde_json::to_value(catalog.describe_capability(capability, None).unwrap()).unwrap(),
        );
    }
    push(
        &mut out,
        serde_json::to_value(
            catalog
                .describe_capability("alpha.cap", Some(&bob_view()))
                .unwrap(),
        )
        .unwrap(),
    );

    for provider_id in [
        "a.media",
        "b.media",
        "store.local",
        "cycle.a",
        "disabled.provider",
        "failed.provider",
    ] {
        push(
            &mut out,
            serde_json::to_value(
                catalog
                    .provider_status(provider_id, Some(&alice_view()))
                    .unwrap(),
            )
            .unwrap(),
        );
        push(
            &mut out,
            serde_json::to_value(catalog.provider_status(provider_id, None).unwrap()).unwrap(),
        );
    }
    push(
        &mut out,
        serde_json::to_value(
            catalog
                .provider_status("a.media", Some(&bob_view()))
                .unwrap(),
        )
        .unwrap(),
    );

    for (caller, capability, provider_id) in [
        (ALICE, "media.play", None),
        (ALICE, "media.play", Some("a.media")),
        (ALICE, "media.play", Some("b.media")),
        (BOB, "media.play", None),
        (ALICE, "cycle.a.cap", None),
        (ALICE, "disabled.cap", None),
        (ALICE, "failed.cap", None),
        (ALICE, "paired.cap", None),
        (ALICE, "brand.new", None),
        (ALICE, "storage.provider", Some("store.local")),
    ] {
        let mut request =
            CallRequest::new(caller, capability, "probe").with_payload(serde_json::json!({"n": 1}));
        if let Some(provider_id) = provider_id {
            request = request.with_provider(provider_id);
        }
        push(
            &mut out,
            serde_json::to_value(catalog.call(request)).unwrap(),
        );
    }

    // Explicit authorize/query states.
    for (caller, capability, provider_id, now) in [
        (ALICE, "media.play", None, None),
        (ALICE, "media.play", Some("a.media"), None),
        (BOB, "media.play", Some("b.media"), None),
        (BOB, "media.play", Some("a.media"), None),
    ] {
        push(
            &mut out,
            serde_json::to_value(
                catalog
                    .authorization_status(caller, capability, provider_id, now)
                    .unwrap(),
            )
            .unwrap(),
        );
    }

    // Error shapes are deterministic too.
    let stale = ProviderHandle::new(a_media.provider_id.clone(), a_media.generation + 99);
    let errors: Vec<CatalogError> = vec![
        catalog
            .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(stale))
            .unwrap_err(),
        catalog
            .call(CallRequest::new(ALICE, "failed.cap", "probe").with_provider("failed.provider"))
            .unwrap_err(),
        catalog
            .resolve(ResolveRequest::new(ALICE, "media.play"))
            .unwrap_err(),
        catalog.describe_capability("brand.new", None).unwrap_err(),
        catalog.provider_status("nobody", None).unwrap_err(),
        catalog
            .call(CallRequest::new(ALICE, "alpha.cap", "probe"))
            .unwrap_err(),
    ];
    for error in errors {
        push(&mut out, serde_json::to_value(error).unwrap());
    }
    push(
        &mut out,
        serde_json::to_value(localreel_capabilities::Selection::preferred([
            "b.media", "a.media",
        ]))
        .unwrap(),
    );
    out
}

#[test]
fn identical_state_and_inputs_produce_identical_outputs() {
    let (first_catalog, first_handle) = build();
    let (second_catalog, second_handle) = build();
    assert_eq!(first_handle, second_handle);

    let first = observations(&first_catalog, &first_handle);
    let second = observations(&second_catalog, &second_handle);
    assert_eq!(first.len(), second.len());
    for (index, (left, right)) in first.iter().zip(second.iter()).enumerate() {
        assert_eq!(
            left, right,
            "observation {index} differs between identical catalogs"
        );
    }

    // Repeating the same queries against the same catalog is stable and does
    // not mutate state.
    let third = observations(&first_catalog, &first_handle);
    assert_eq!(first, third);
    let fourth = observations(&first_catalog, &first_handle);
    assert_eq!(first, fourth);
}

#[test]
fn query_results_are_sorted_independent_of_declaration_and_registration_order() {
    // Register the providers in opposite orders and declare capabilities in
    // opposite orders.
    let forward = CapabilityCatalog::new();
    forward
        .register_bound(
            ProviderDeclaration::new("p.one", "1.0.0")
                .with_roles(["server"])
                .provide("z.cap", "1.0.0")
                .provide("a.cap", "1.0.0")
                .provide("m.cap", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    forward
        .register_bound(
            ProviderDeclaration::new("p.two", "1.0.0")
                .with_roles(["server"])
                .provide("z.cap", "1.0.0")
                .provide("a.cap", "1.0.0"),
            echo_binding(),
        )
        .unwrap();

    let reverse = CapabilityCatalog::new();
    reverse
        .register_bound(
            ProviderDeclaration::new("p.two", "1.0.0")
                .with_roles(["server"])
                .provide("a.cap", "1.0.0")
                .provide("z.cap", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    reverse
        .register_bound(
            ProviderDeclaration::new("p.one", "1.0.0")
                .with_roles(["server"])
                .provide("m.cap", "1.0.0")
                .provide("z.cap", "1.0.0")
                .provide("a.cap", "1.0.0"),
            echo_binding(),
        )
        .unwrap();

    let forward_summary = forward.list_capabilities();
    let reverse_summary = reverse.list_capabilities();
    assert_eq!(forward_summary, reverse_summary);
    assert_eq!(
        forward_summary
            .iter()
            .map(|summary| summary.capability.as_str())
            .collect::<Vec<_>>(),
        ["a.cap", "m.cap", "z.cap"]
    );
    assert_eq!(forward_summary[0].providers, ["p.one", "p.two"]); // a.cap
    assert_eq!(forward_summary[1].providers, ["p.one"]); // m.cap
    assert_eq!(forward_summary[2].providers, ["p.one", "p.two"]); // z.cap

    let forward_status = forward.provider_status("p.one", None).unwrap();
    let reverse_status = reverse.provider_status("p.one", None).unwrap();
    // Declaration order is preserved inside `declaration`, while derived
    // `capabilities` rows are sorted by capability.
    assert_eq!(
        forward_status
            .declaration
            .provides
            .iter()
            .map(|offer| offer.capability.as_str())
            .collect::<Vec<_>>(),
        ["z.cap", "a.cap", "m.cap"]
    );
    assert_eq!(
        forward_status
            .capabilities
            .iter()
            .map(|capability| capability.capability.as_str())
            .collect::<Vec<_>>(),
        ["a.cap", "m.cap", "z.cap"]
    );
    assert_eq!(
        forward_status
            .capabilities
            .iter()
            .map(|capability| capability.capability.as_str())
            .collect::<Vec<_>>(),
        reverse_status
            .capabilities
            .iter()
            .map(|capability| capability.capability.as_str())
            .collect::<Vec<_>>()
    );

    let forward_description = forward.describe_capability("z.cap", None).unwrap();
    let reverse_description = reverse.describe_capability("z.cap", None).unwrap();
    assert_eq!(
        forward_description
            .providers
            .iter()
            .map(|candidate| candidate.provider_id.as_str())
            .collect::<Vec<_>>(),
        ["p.one", "p.two"]
    );
    assert_eq!(
        forward_description
            .providers
            .iter()
            .map(|candidate| candidate.provider_id.as_str())
            .collect::<Vec<_>>(),
        reverse_description
            .providers
            .iter()
            .map(|candidate| candidate.provider_id.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn repeated_calls_and_errors_are_identical() {
    let (catalog, _) = build();
    let alice = Viewer::new(ALICE);

    // Ambiguous selection, deterministic candidate order.
    let first = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    let second = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(first, second);
    assert_eq!(
        first,
        CatalogError::AmbiguousSelection {
            capability: "media.play".to_string(),
            candidates: vec!["a.media".to_string(), "b.media".to_string()],
        }
    );

    // Cycle path deterministic on every evaluation.
    let cycle_one = catalog
        .call(CallRequest::new(ALICE, "cycle.a.cap", "probe"))
        .unwrap_err();
    let cycle_two = catalog
        .call(CallRequest::new(ALICE, "cycle.a.cap", "probe"))
        .unwrap_err();
    assert_eq!(cycle_one, cycle_two);
    let status_one = catalog.provider_status("cycle.a", Some(&alice)).unwrap();
    let status_two = catalog.provider_status("cycle.a", Some(&alice)).unwrap();
    assert_eq!(status_one, status_two);
    assert_eq!(
        format!("{cycle_one}"),
        "provider \"cycle.a\" has unsatisfied required dependencies: cycle.b.cap (range ^1.0.0): candidates rejected: cycle.b@5: required dependency cycle: cycle.a --cycle.b.cap--> cycle.b --cycle.a.cap--> cycle.a"
    );

    // Dependency issues and provider state are identical on repeated calls.
    let dep_one = catalog
        .provider_status("failed.provider", Some(&alice))
        .unwrap();
    let dep_two = catalog
        .provider_status("failed.provider", Some(&alice))
        .unwrap();
    assert_eq!(dep_one, dep_two);
    assert_eq!(
        dep_one.availability,
        localreel_capabilities::Availability::Failed {
            reason: "plugin process exited".to_string()
        }
    );

    // Unauthorized determination is identical for repeated calls with the
    // same caller (BOB has no grant for `alpha.cap`).
    let bob_error = catalog
        .call(CallRequest::new(BOB, "alpha.cap", "probe"))
        .unwrap_err();
    let bob_before = catalog
        .authorization_status(BOB, "alpha.cap", Some("b.media"), None)
        .unwrap();
    assert_eq!(bob_before, AuthorizationDecision::Unknown);
    let bob_after = catalog
        .call(CallRequest::new(BOB, "alpha.cap", "probe"))
        .unwrap_err();
    assert_eq!(bob_error, bob_after);
    assert!(matches!(
        bob_error,
        CatalogError::Unauthorized {
            ref caller,
            ref capability,
            ref provider_id,
            status: AuthorizationDecision::Unknown,
        } if caller == BOB && capability == "alpha.cap" && provider_id == "b.media"
    ));
    // BOB's provider-scoped grant on b.media still lets an unpinned
    // `media.play` call resolve to b.media deterministically.
    let bob_outcome = catalog
        .call(CallRequest::new(BOB, "media.play", "probe"))
        .unwrap();
    assert_eq!(bob_outcome.provider_id, "b.media");
    assert_eq!(
        catalog
            .call(CallRequest::new(BOB, "media.play", "probe"))
            .unwrap()
            .provider_id,
        "b.media"
    );
}

#[test]
fn queries_do_not_mutate_state_or_consume_generations() {
    let catalog = CapabilityCatalog::new();
    let first = catalog
        .register_bound(declaration("p.one", "cap.one", "1.0.0"), echo_binding())
        .unwrap();
    assert_eq!(first.generation, 1);
    catalog.grant(Grant::new(ALICE, "cap.one")).unwrap();

    // Read-only operations and failed resolutions happen between registrations.
    for _ in 0..3 {
        let _ = catalog.list_providers();
        let _ = catalog.list_capabilities();
        let _ = catalog.external_capabilities();
        let _ = catalog
            .describe_capability("cap.one", Some(&alice_view()))
            .unwrap();
        let _ = catalog
            .provider_status("p.one", Some(&alice_view()))
            .unwrap();
        let _ = catalog
            .authorization_status(ALICE, "cap.one", Some("p.one"), None)
            .unwrap();
        let _ = catalog
            .call(CallRequest::new(ALICE, "cap.one", "probe").with_handle(first.clone()))
            .unwrap();
        let _ = catalog
            .resolve(ResolveRequest::new(ALICE, "cap.one"))
            .unwrap();
        // Failed lookups do not mutate anything.
        assert!(catalog.describe_capability("cap.missing", None).is_err());
        assert!(catalog.provider_status("p.missing", None).is_err());
        assert!(catalog
            .call(CallRequest::new(ALICE, "cap.missing", "probe"))
            .is_err());
    }

    // The generation counter advanced only for the one registration.
    let second = catalog
        .register_bound(declaration("p.two", "cap.two", "1.0.0"), echo_binding())
        .unwrap();
    assert_eq!(second.generation, 2);
    assert_eq!(first.generation, 1);
    assert_eq!(
        catalog.provider_status("p.one", None).unwrap().handle,
        first
    );
    assert_eq!(
        catalog.provider_status("p.two", None).unwrap().handle,
        second
    );
}
