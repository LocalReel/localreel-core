//! Registration, discovery, four-state queries, validation and serde.

mod support;

use localreel_capabilities::{
    Availability, CallRequest, CatalogError, ExternalCapability, Grant, PackageIdentity,
    ProviderDeclaration, ProviderHandle, ProviderLifecycle, ProviderSource, Requirement,
    ResolveRequest, Selection, Viewer,
};
use support::*;

#[test]
fn multiple_providers_are_listed_in_deterministic_sorted_order() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();

    // Registered deliberately out of id order; generations follow registration.
    let zeta = catalog
        .register_bound(
            declaration("zeta", "media.play", "1.0.0"),
            tagged_binding("zeta"),
        )
        .unwrap();
    let alpha = catalog
        .register_bound(
            declaration("alpha", "media.play", "1.0.0"),
            tagged_binding("alpha"),
        )
        .unwrap();
    let beta = catalog
        .register_bound(
            declaration("beta", "storage.provider", "1.0.0"),
            tagged_binding("beta"),
        )
        .unwrap();

    assert_eq!(zeta, ProviderHandle::new("zeta", 1));
    assert_eq!(alpha, ProviderHandle::new("alpha", 2));
    assert_eq!(beta, ProviderHandle::new("beta", 3));

    let providers = catalog.list_providers();
    let ids: Vec<&str> = providers.iter().map(|p| p.provider_id.as_str()).collect();
    assert_eq!(ids, ["alpha", "beta", "zeta"]);
    for provider in &providers {
        assert_eq!(provider.lifecycle, ProviderLifecycle::Active);
        assert!(provider.has_binding);
        assert_eq!(provider.availability, Availability::Available);
        assert!(provider.degraded.is_empty());
        assert!(provider.capabilities[0].authorization.is_none());
        assert!(!provider.capabilities[0].callable);
    }

    let capabilities = catalog.list_capabilities();
    assert_eq!(
        capabilities
            .iter()
            .map(|c| c.capability.as_str())
            .collect::<Vec<_>>(),
        ["media.play", "storage.provider"]
    );
    assert_eq!(capabilities[0].providers, ["alpha", "zeta"]);
    assert_eq!(capabilities[1].providers, ["beta"]);
    assert!(capabilities[0].external.is_empty());

    let description = catalog
        .describe_capability("media.play", Some(&alice_view()))
        .unwrap();
    assert_eq!(description.capability, "media.play");
    let provider_ids: Vec<&str> = description
        .providers
        .iter()
        .map(|candidate| candidate.provider_id.as_str())
        .collect();
    assert_eq!(provider_ids, ["alpha", "zeta"]);
    for candidate in &description.providers {
        assert_eq!(candidate.offered_version, "1.0.0");
        assert_eq!(
            candidate.handle.generation,
            if candidate.provider_id == "alpha" {
                2
            } else {
                1
            }
        );
        assert_eq!(candidate.availability, Availability::Available);
        assert_eq!(
            candidate.authorization,
            Some(localreel_capabilities::AuthorizationDecision::Unknown)
        );
        assert!(!candidate.callable);
        assert!(candidate.has_binding);
    }
    assert!(description.external.is_empty());

    // Structural describe: no authorization is evaluated.
    let structural = catalog.describe_capability("media.play", None).unwrap();
    for candidate in &structural.providers {
        assert!(candidate.authorization.is_none());
        assert!(!candidate.callable);
    }
}

#[test]
fn declaration_availability_authorization_and_instance_are_separate_states() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();
    let handle = catalog
        .register_bound(
            ProviderDeclaration::new("media.local", "1.0.0")
                .with_roles(["server", "desktop"])
                .provide("media.play", "1.0.0"),
            echo_binding(),
        )
        .unwrap();

    // Declared + available + authorized=Unknown + instance generation 1.
    let status = catalog
        .provider_status("media.local", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.handle, handle);
    assert_eq!(status.provider_id, "media.local");
    assert_eq!(status.declaration.provider_id, "media.local");
    assert_eq!(status.declaration.provides[0].capability, "media.play");
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);
    assert!(status.has_binding);
    assert_eq!(status.availability, Availability::Available);
    assert_eq!(status.capabilities.len(), 1);
    assert_eq!(status.capabilities[0].capability, "media.play");
    assert_eq!(status.capabilities[0].version, "1.0.0");
    assert_eq!(
        status.capabilities[0].authorization,
        Some(localreel_capabilities::AuthorizationDecision::Unknown)
    );
    assert!(!status.capabilities[0].callable);

    // Declared and available, but unauthorized: call fails distinctly.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Unauthorized {
            ref caller,
            ref capability,
            ref provider_id,
            status: localreel_capabilities::AuthorizationDecision::Unknown,
        } if caller == ALICE && capability == "media.play" && provider_id == "media.local"
    ));

    // Authorization changes without touching declaration/availability/instance.
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    let status = catalog
        .provider_status("media.local", Some(&alice_view()))
        .unwrap();
    assert_eq!(
        status.capabilities[0].authorization,
        Some(localreel_capabilities::AuthorizationDecision::Granted)
    );
    assert!(status.capabilities[0].callable);
    assert_eq!(status.availability, Availability::Available);
    assert_eq!(status.handle.generation, 1);

    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap();
    assert_eq!(outcome.provider_id, "media.local");
    assert_eq!(outcome.generation, 1);
    assert_eq!(outcome.offered_version, "1.0.0");
    assert_eq!(outcome.value["operation"], "probe");

    // Disabled: declaration + auth stay, availability is Disabled, not callable.
    catalog.disable(&handle).unwrap();
    let status = catalog
        .provider_status("media.local", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.lifecycle, ProviderLifecycle::Disabled);
    assert_eq!(status.availability, Availability::Disabled);
    assert_eq!(
        status.capabilities[0].authorization,
        Some(localreel_capabilities::AuthorizationDecision::Granted)
    );
    assert!(!status.capabilities[0].callable);
    assert_eq!(status.handle.generation, 1);
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderDisabled {
            provider_id: "media.local".to_string()
        }
    );
    // The same disabled provider fails through a pinned handle too.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(handle.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderDisabled { .. }));

    // Enabled again without a new generation.
    catalog.enable(&handle).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .is_ok());
    assert_eq!(
        catalog
            .provider_status("media.local", None)
            .unwrap()
            .handle
            .generation,
        1
    );

    // Removed: the declaration is gone from discovery and old handles fail
    // with a distinct error; the tombstone still distinguishes "removed" from
    // "never registered".
    catalog.remove(&handle).unwrap();
    let error = catalog.provider_status("media.local", None).unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderRemoved {
            provider_id: "media.local".to_string()
        }
    );
    let error = catalog
        .describe_capability("media.play", Some(&alice_view()))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::CapabilityNotFound {
            capability: "media.play".to_string()
        }
    );
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(handle.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderRemoved { .. }));
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderRemoved {
            provider_id: "media.local".to_string()
        }
    );
}

#[test]
fn declaration_only_provider_is_not_bound_until_bind() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();
    let handle = catalog
        .declare(declaration("media.declared", "media.play", "1.0.0"))
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let status = catalog
        .provider_status("media.declared", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);
    assert!(!status.has_binding);
    assert_eq!(status.availability, Availability::NotBound);
    // Authorization exists even though the provider is not callable yet.
    assert_eq!(
        status.capabilities[0].authorization,
        Some(localreel_capabilities::AuthorizationDecision::Granted)
    );
    assert!(!status.capabilities[0].callable);

    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderNotBound {
            provider_id: "media.declared".to_string()
        }
    );
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(handle.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderNotBound { .. }));

    // The declared provider shows up in discovery with its declaration.
    let description = catalog.describe_capability("media.play", None).unwrap();
    assert_eq!(description.providers.len(), 1);
    assert_eq!(description.providers[0].provider_id, "media.declared");
    assert_eq!(
        description.providers[0].availability,
        Availability::NotBound
    );
    assert!(!description.providers[0].has_binding);

    // Binding activates the same generation; a second bind is rejected.
    catalog.bind(&handle, echo_binding()).unwrap();
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap();
    assert_eq!(outcome.generation, 1);
    let error = catalog.bind(&handle, echo_binding()).unwrap_err();
    assert!(matches!(
        error,
        CatalogError::ProviderAlreadyBound {
            ref provider_id,
            generation: 1,
        } if provider_id == "media.declared"
    ));

    // Binding a disabled declaration keeps it disabled.
    let disabled_handle = catalog
        .declare(declaration("media.disabled", "media.play", "1.0.0"))
        .unwrap();
    catalog.disable(&disabled_handle).unwrap();
    catalog.bind(&disabled_handle, echo_binding()).unwrap();
    let status = catalog.provider_status("media.disabled", None).unwrap();
    assert_eq!(status.lifecycle, ProviderLifecycle::Disabled);
    assert!(status.has_binding);
    assert_eq!(status.availability, Availability::Disabled);
}

#[test]
fn registering_the_same_id_twice_is_rejected_and_replacement_makes_handles_stale() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();
    let first = catalog
        .register_bound(
            declaration("media.play", "media.play", "1.0.0"),
            tagged_binding("v1"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    let error = catalog
        .register_bound(
            declaration("media.play", "media.play", "1.0.0"),
            tagged_binding("dup"),
        )
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderExists {
            provider_id: "media.play".to_string()
        }
    );

    // Replace with a new binding (same capability, new version).
    let second = catalog
        .replace_bound(
            &first,
            declaration("media.play", "media.play", "2.0.0"),
            tagged_binding("v2"),
        )
        .unwrap();
    assert_eq!(second, ProviderHandle::new("media.play", 2));

    // New calls route to the new generation.
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap();
    assert_eq!(outcome.generation, 2);
    assert_eq!(outcome.offered_version, "2.0.0");
    assert_eq!(outcome.value["tag"], "v2");

    // Old handle: host operations and handle-pinned calls fail as stale.
    let error = catalog.disable(&first).unwrap_err();
    assert_eq!(
        error,
        CatalogError::StaleHandle {
            provider_id: "media.play".to_string(),
            expected_generation: 2,
            actual_generation: 1,
        }
    );
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(first.clone()))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::StaleHandle {
            expected_generation: 2,
            actual_generation: 1,
            ..
        }
    ));
    // The current handle works.
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(second.clone()))
        .is_ok());

    // A declaration with a different provider id cannot replace the handle.
    let error = catalog
        .replace_bound(
            &second,
            declaration("other.provider", "media.play", "1.0.0"),
            tagged_binding("other"),
        )
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderIdMismatch { .. }));

    // Unknown and removed handles get distinct errors.
    let error = catalog
        .disable(&ProviderHandle::new("never.registered", 1))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderNotRegistered { .. }));

    catalog.remove(&second).unwrap();
    let error = catalog
        .disable(&ProviderHandle::new("media.play", 2))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderRemoved { .. }));

    // Re-registering a removed id consumes a new generation; the old handle is
    // stale again and the tombstone is cleared.
    let third = catalog
        .register_bound(
            declaration("media.play", "media.play", "3.0.0"),
            tagged_binding("v3"),
        )
        .unwrap();
    assert_eq!(third, ProviderHandle::new("media.play", 3));
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_handle(second.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::StaleHandle { .. }));
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe"))
        .unwrap();
    assert_eq!(outcome.generation, 3);
}

#[test]
fn declarations_are_validated_before_registration() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();

    let invalid_name = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .provide("storage", "1.0.0");
    assert!(matches!(
        catalog.register_bound(invalid_name, echo_binding()),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));

    let invalid_id = declaration("Bad/Id", "media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(invalid_id, echo_binding()),
        Err(CatalogError::InvalidProviderId { .. })
    ));

    let invalid_version = ProviderDeclaration::new("p", "1.2")
        .with_roles(["server"])
        .provide("media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(invalid_version, echo_binding()),
        Err(CatalogError::InvalidVersion { ref field, .. }) if field == "provider.version"
    ));

    let invalid_offer_version = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .provide("media.play", "1.2");
    assert!(matches!(
        catalog.register_bound(invalid_offer_version, echo_binding()),
        Err(CatalogError::InvalidVersion { .. })
    ));

    let invalid_range = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .provide("media.play", "1.0.0")
        .require("storage.provider", "=>1.0.0");
    assert!(matches!(
        catalog.register_bound(invalid_range, echo_binding()),
        Err(CatalogError::InvalidRange { .. })
    ));

    let unknown_role = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["storage"])
        .provide("media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(unknown_role, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let no_roles = ProviderDeclaration::new("p", "1.0.0").provide("media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(no_roles, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let repeated_role = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server", "server"])
        .provide("media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(repeated_role, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let bad_platform = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .with_platforms(["win32"])
        .provide("media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(bad_platform, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let bad_arch = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .with_arch(["x86_64"])
        .provide("media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(bad_arch, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let no_provides = ProviderDeclaration::new("p", "1.0.0").with_roles(["server"]);
    assert!(matches!(
        catalog.register_bound(no_provides, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let repeated_provides = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .provide("media.play", "1.0.0")
        .provide("media.play", "2.0.0");
    assert!(matches!(
        catalog.register_bound(repeated_provides, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let repeated_requires = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .provide("media.play", "1.0.0")
        .require("storage.provider", "*")
        .require_optional("storage.provider", "*");
    assert!(matches!(
        catalog.register_bound(repeated_requires, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let bad_require_name = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .provide("media.play", "1.0.0")
        .require("Storage", "*");
    assert!(matches!(
        catalog.register_bound(bad_require_name, echo_binding()),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));

    let bad_package = ProviderDeclaration::new("p", "1.0.0")
        .with_package("Bad.Package", None::<String>)
        .with_roles(["server"])
        .provide("media.play", "1.0.0");
    assert!(matches!(
        catalog.register_bound(bad_package, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let bad_sidecar = declaration_with_source(
        "p",
        "media.play",
        "1.0.0",
        ProviderSource::Sidecar {
            plugin_id: "Not A Plugin".to_string(),
        },
    );
    assert!(matches!(
        catalog.register_bound(bad_sidecar, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    let bad_other = declaration_with_source(
        "p",
        "media.play",
        "1.0.0",
        ProviderSource::Other {
            name: "  ".to_string(),
        },
    );
    assert!(matches!(
        catalog.register_bound(bad_other, echo_binding()),
        Err(CatalogError::InvalidDeclaration { .. })
    ));

    // None of the rejected registrations registered anything or consumed a
    // generation.
    assert!(catalog.list_providers().is_empty());
    let handle = catalog
        .register_bound(declaration("p", "media.play", "1.0.0"), echo_binding())
        .unwrap();
    assert_eq!(handle.generation, 1);

    // Failure reason validation for host-reported failures.
    let error = catalog.report_failure(&handle, "  ").unwrap_err();
    assert!(matches!(error, CatalogError::InvalidFailureReason { .. }));
    let error = catalog.report_failure(&handle, "bad\nreason").unwrap_err();
    assert!(matches!(error, CatalogError::InvalidFailureReason { .. }));
}

#[test]
fn external_capabilities_are_discovery_sources_but_not_callable() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();

    catalog
        .register_external(ExternalCapability::new("storage.provider", "1.0.0", "host"))
        .unwrap();
    catalog
        .register_external(ExternalCapability::new(
            "storage.provider",
            "2.0.0",
            "paired",
        ))
        .unwrap();

    let external = catalog.external_capabilities();
    assert_eq!(
        external,
        vec![
            ExternalCapability::new("storage.provider", "1.0.0", "host"),
            ExternalCapability::new("storage.provider", "2.0.0", "paired"),
        ]
    );
    let capabilities = catalog.list_capabilities();
    assert_eq!(capabilities.len(), 1);
    assert_eq!(capabilities[0].capability, "storage.provider");
    assert!(capabilities[0].providers.is_empty());
    assert_eq!(capabilities[0].external, ["host", "paired"]);

    let description = catalog
        .describe_capability("storage.provider", Some(&alice_view()))
        .unwrap();
    assert!(description.providers.is_empty());
    assert_eq!(
        description.external,
        vec![
            ExternalCapability::new("storage.provider", "1.0.0", "host"),
            ExternalCapability::new("storage.provider", "2.0.0", "paired"),
        ]
    );

    // External-only capabilities cannot be invoked through the catalog.
    let error = catalog
        .call(CallRequest::new(ALICE, "storage.provider", "read"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ExternalCapabilityNotCallable {
            capability: "storage.provider".to_string()
        }
    );
    let error = catalog
        .resolve(ResolveRequest::new(ALICE, "storage.provider"))
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::ExternalCapabilityNotCallable { .. }
    ));

    // Duplicate (capability, source) pairs are rejected.
    let error = catalog
        .register_external(ExternalCapability::new("storage.provider", "1.0.0", "host"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ExternalAlreadyRegistered {
            capability: "storage.provider".to_string(),
            source: "host".to_string(),
        }
    );

    // Validation.
    assert!(matches!(
        catalog.register_external(ExternalCapability::new("storage", "1.0.0", "host")),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));
    assert!(matches!(
        catalog.register_external(ExternalCapability::new("storage.provider", "1.2", "host")),
        Err(CatalogError::InvalidVersion { .. })
    ));
    assert!(matches!(
        catalog.register_external(ExternalCapability::new("storage.provider", "1.0.0", "Host")),
        Err(CatalogError::InvalidExternal { .. })
    ));

    // Removal, including removing the last source of a capability.
    assert!(catalog.remove_external("storage.provider", "host").unwrap());
    assert!(!catalog.remove_external("storage.provider", "host").unwrap());
    assert_eq!(catalog.external_capabilities().len(), 1);
    assert!(catalog
        .describe_capability("storage.provider", None)
        .is_ok());
    assert!(catalog
        .remove_external("storage.provider", "paired")
        .unwrap());
    assert!(catalog.list_capabilities().is_empty());
    assert_eq!(
        catalog
            .describe_capability("storage.provider", None)
            .unwrap_err(),
        CatalogError::CapabilityNotFound {
            capability: "storage.provider".to_string()
        }
    );
    // Removing an absent capability is not an error.
    assert!(!catalog.remove_external("storage.provider", "host").unwrap());
    assert!(matches!(
        catalog.remove_external("storage", "host"),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));
    assert!(matches!(
        catalog.remove_external("storage.provider", "Host"),
        Err(CatalogError::InvalidExternal { .. })
    ));
}

#[test]
fn queries_and_diagnostics_round_trip_through_serde() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();
    let declaration = ProviderDeclaration::new("webdav.sidecar", "1.2.3")
        .with_package("localreel.webdav", Some("sidecar"))
        .with_source(ProviderSource::Sidecar {
            plugin_id: "webdav".to_string(),
        })
        .with_roles(["server", "desktop"])
        .with_platforms(["windows", "linux"])
        .with_arch(["x64", "arm64"])
        .provide("storage.provider", "1.2.0")
        .provide("library.browse", "1.0.0")
        .require("media.decode.h264", "^1.0.0")
        .require_optional("ui.theme.pack", ">=1.0.0")
        .provide("z.cap", "1.0.0")
        .provide("a.cap", "1.0.0");
    let serialized = serde_json::to_value(&declaration).unwrap();
    let round_trip: ProviderDeclaration = serde_json::from_value(serialized.clone()).unwrap();
    assert_eq!(round_trip, declaration);
    assert_eq!(
        round_trip.package,
        Some(PackageIdentity::new("localreel.webdav", Some("sidecar")))
    );
    assert_eq!(round_trip.requires.len(), 2);
    assert_eq!(
        round_trip.requires[0],
        Requirement::required("media.decode.h264", "^1.0.0")
    );
    assert_eq!(
        round_trip.requires[1],
        Requirement::optional("ui.theme.pack", ">=1.0.0")
    );

    let handle = catalog
        .register_bound(declaration.clone(), tagged_binding("webdav"))
        .unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();
    // Satisfy the required dependency externally so the provider is callable;
    // the optional `ui.theme.pack` remains degraded (no provider).
    catalog
        .register_external(ExternalCapability::new(
            "media.decode.h264",
            "1.0.0",
            "host",
        ))
        .unwrap();

    // Per-capability status rows are sorted by capability, independent of
    // declaration order.
    let status = catalog
        .provider_status("webdav.sidecar", Some(&alice_view()))
        .unwrap();
    let capability_names: Vec<&str> = status
        .capabilities
        .iter()
        .map(|capability| capability.capability.as_str())
        .collect();
    assert_eq!(
        capability_names,
        ["a.cap", "library.browse", "storage.provider", "z.cap"]
    );
    let status_json = serde_json::to_value(&status).unwrap();
    let status_round_trip: localreel_capabilities::ProviderStatus =
        serde_json::from_value(status_json).unwrap();
    assert_eq!(status_round_trip, status);

    let description = catalog
        .describe_capability("storage.provider", Some(&alice_view()))
        .unwrap();
    let description_json = serde_json::to_value(&description).unwrap();
    let description_round_trip: localreel_capabilities::CapabilityDescription =
        serde_json::from_value(description_json).unwrap();
    assert_eq!(description_round_trip, description);

    let outcome = catalog
        .call(
            CallRequest::new(ALICE, "storage.provider", "read")
                .with_payload(serde_json::json!({"k": 1})),
        )
        .unwrap();
    let outcome_json = serde_json::to_value(&outcome).unwrap();
    assert_eq!(outcome_json["provider_id"], "webdav.sidecar");
    assert_eq!(outcome_json["generation"], handle.generation);
    let outcome_round_trip: localreel_capabilities::CallOutcome =
        serde_json::from_value(outcome_json).unwrap();
    assert_eq!(outcome_round_trip, outcome);

    // Errors serialize/deserialize structurally too.
    let error = catalog
        .call(CallRequest::new(BOB, "storage.provider", "read"))
        .unwrap_err();
    let error_json = serde_json::to_value(&error).unwrap();
    assert_eq!(error_json["kind"], "unauthorized");
    assert_eq!(error_json["status"], "unknown");
    let error_round_trip: CatalogError = serde_json::from_value(error_json).unwrap();
    assert_eq!(error_round_trip, error);

    // Selection serde round-trip.
    let selection = Selection::for_provider("webdav.sidecar")
        .with_version_range("^1.0.0")
        .with_roles(["server"])
        .with_platform("windows")
        .with_arch("x64");
    let selection_json = serde_json::to_value(&selection).unwrap();
    let selection_round_trip: Selection = serde_json::from_value(selection_json).unwrap();
    assert_eq!(selection_round_trip, selection);
}

#[test]
fn invalid_queries_and_requests_are_structured_errors() {
    let catalog = localreel_capabilities::CapabilityCatalog::new();
    let handle = catalog
        .register_bound(
            declaration("media.play", "media.play", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    assert!(matches!(
        catalog.describe_capability("media", None),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));
    assert!(matches!(
        catalog.describe_capability("media.play", Some(&Viewer::new(""))),
        Err(CatalogError::InvalidCaller { .. })
    ));
    assert!(matches!(
        catalog.provider_status("Bad Id", None),
        Err(CatalogError::InvalidProviderId { .. })
    ));
    assert!(matches!(
        catalog.authorization_status("", "media.play", None, None),
        Err(CatalogError::InvalidCaller { .. })
    ));
    assert!(matches!(
        catalog.authorization_status(ALICE, "media", None, None),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));
    assert!(matches!(
        catalog.authorization_status(ALICE, "media.play", Some("Bad"), None),
        Err(CatalogError::InvalidProviderId { .. })
    ));

    // Caller, capability and operation validation.
    assert!(matches!(
        catalog.call(CallRequest::new("", "media.play", "probe")),
        Err(CatalogError::InvalidCaller { .. })
    ));
    assert!(matches!(
        catalog.call(CallRequest::new(ALICE, "media", "probe")),
        Err(CatalogError::InvalidCapabilityName { .. })
    ));
    assert!(matches!(
        catalog.call(CallRequest::new(ALICE, "media.play", "bad operation")),
        Err(CatalogError::InvalidOperation { .. })
    ));
    assert!(matches!(
        catalog.call(CallRequest::new(ALICE, "media.play", "")),
        Err(CatalogError::InvalidOperation { .. })
    ));

    // Selection validation.
    let both = Selection {
        provider_id: Some("media.play".to_string()),
        preferred: vec!["media.play".to_string()],
        ..Selection::default()
    };
    assert!(matches!(
        catalog.call(CallRequest::new(ALICE, "media.play", "probe").with_selection(both)),
        Err(CatalogError::InvalidSelection { .. })
    ));
    let duplicate = Selection::preferred(["a", "a"]);
    assert!(matches!(
        catalog.resolve(ResolveRequest::new(ALICE, "media.play").with_selection(duplicate)),
        Err(CatalogError::InvalidSelection { .. })
    ));
    assert!(matches!(
        catalog.resolve(
            ResolveRequest::new(ALICE, "media.play")
                .with_selection(Selection::new().with_version_range("^not-a-version"))
        ),
        Err(CatalogError::InvalidRange { .. })
    ));
    assert!(matches!(
        catalog.resolve(
            ResolveRequest::new(ALICE, "media.play")
                .with_selection(Selection::new().with_roles(["storage"]))
        ),
        Err(CatalogError::InvalidSelection { .. })
    ));
    assert!(matches!(
        catalog.resolve(
            ResolveRequest::new(ALICE, "media.play")
                .with_selection(Selection::new().with_platform("win32"))
        ),
        Err(CatalogError::InvalidSelection { .. })
    ));
    assert!(matches!(
        catalog.resolve(
            ResolveRequest::new(ALICE, "media.play")
                .with_selection(Selection::new().with_arch("x86_64"))
        ),
        Err(CatalogError::InvalidSelection { .. })
    ));
    assert!(matches!(
        catalog.resolve(
            ResolveRequest::new(ALICE, "media.play")
                .with_selection(Selection::for_provider("Bad Id"))
        ),
        Err(CatalogError::InvalidProviderId { .. })
    ));

    // A handle-pinned call must not carry selection constraints.
    let pinned_with_selection = CallRequest::new(ALICE, "media.play", "probe")
        .with_selection(Selection::for_provider("media.play"));
    let mut request = pinned_with_selection;
    request.handle = Some(handle.clone());
    assert!(matches!(
        catalog.call(request),
        Err(CatalogError::InvalidSelection { .. })
    ));
    // A handle with an invalid provider id is a validation error.
    let error = catalog
        .call(
            CallRequest::new(ALICE, "media.play", "probe")
                .with_handle(ProviderHandle::new("Bad Id", 1)),
        )
        .unwrap_err();
    assert!(matches!(error, CatalogError::InvalidProviderId { .. }));

    // A capability nobody offers is a distinct "no provider" error.
    let error = catalog
        .call(CallRequest::new(ALICE, "brand.new", "probe"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::NoProvider {
            capability: "brand.new".to_string()
        }
    );
    let error = catalog
        .resolve(ResolveRequest::new(ALICE, "brand.new"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::NoProvider {
            capability: "brand.new".to_string()
        }
    );
    let error = catalog.describe_capability("brand.new", None).unwrap_err();
    assert_eq!(
        error,
        CatalogError::CapabilityNotFound {
            capability: "brand.new".to_string()
        }
    );

    // An explicit provider that does not exist is distinct from "no provider".
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "probe").with_provider("media.other"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderNotRegistered {
            provider_id: "media.other".to_string()
        }
    );

    // The provider exists but does not offer the requested capability.
    let error = catalog
        .call(CallRequest::new(ALICE, "storage.provider", "read").with_provider("media.play"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::CapabilityNotOffered {
            provider_id: "media.play".to_string(),
            capability: "storage.provider".to_string(),
        }
    );
}

#[test]
fn diagnostic_enums_round_trip_through_serde() {
    use localreel_capabilities::{
        Availability, CandidateDiagnostic, CandidateFailure, CapabilityStatus, CycleStep,
        DependencyIssue, DependencyProblem, OfferedVersion, ProviderCandidate, ProviderError,
        ProviderHandle, ProviderLifecycle, ProviderStatus, RejectedCandidate, RejectionReason,
    };

    let cycle = RejectionReason::Cycle {
        path: vec![CycleStep {
            provider_id: "p".to_string(),
            capability: "dep.cap".to_string(),
        }],
    };
    let nested = DependencyIssue {
        capability: "dep.cap".to_string(),
        range: "*".to_string(),
        optional: false,
        problem: DependencyProblem::Unavailable {
            candidates: vec![RejectedCandidate {
                provider_id: "q".to_string(),
                generation: 1,
                reason: cycle.clone(),
            }],
        },
    };
    let samples = vec![
        CatalogError::NoCallableProvider {
            capability: "media.play".to_string(),
            diagnostics: vec![CandidateDiagnostic {
                provider_id: "p".to_string(),
                generation: Some(1),
                offered_version: Some("1.0.0".to_string()),
                failure: CandidateFailure::VersionMismatch {
                    range: "^2.0.0".to_string(),
                    offered: "1.0.0".to_string(),
                },
            }],
        },
        CatalogError::NoCallableProvider {
            capability: "media.play".to_string(),
            diagnostics: vec![CandidateDiagnostic {
                provider_id: "p".to_string(),
                generation: Some(2),
                offered_version: Some("1.0.0".to_string()),
                failure: CandidateFailure::DependencyUnsatisfied {
                    issues: vec![nested.clone()],
                },
            }],
        },
        CatalogError::NoCallableProvider {
            capability: "media.play".to_string(),
            diagnostics: vec![CandidateDiagnostic {
                provider_id: "p".to_string(),
                generation: Some(2),
                offered_version: None,
                failure: CandidateFailure::RoleNotSupported {
                    required: "desktop".to_string(),
                    supported: vec!["server".to_string()],
                },
            }],
        },
        CatalogError::NoCallableProvider {
            capability: "media.play".to_string(),
            diagnostics: vec![CandidateDiagnostic {
                provider_id: "p".to_string(),
                generation: None,
                offered_version: None,
                failure: CandidateFailure::NotRegistered,
            }],
        },
        CatalogError::DependencyUnsatisfied {
            provider_id: "p".to_string(),
            issues: vec![nested.clone()],
        },
        CatalogError::DependencyUnsatisfied {
            provider_id: "p".to_string(),
            issues: vec![DependencyIssue {
                capability: "dep.cap".to_string(),
                range: "^1.0.0".to_string(),
                optional: false,
                problem: DependencyProblem::VersionMismatch {
                    offered: vec![OfferedVersion {
                        provider_id: "q".to_string(),
                        version: "2.0.0".to_string(),
                        external: false,
                    }],
                },
            }],
        },
        CatalogError::DependencyUnsatisfied {
            provider_id: "p".to_string(),
            issues: vec![DependencyIssue {
                capability: "dep.cap".to_string(),
                range: "*".to_string(),
                optional: false,
                problem: DependencyProblem::NoProvider,
            }],
        },
        CatalogError::ProviderError {
            provider_id: "p".to_string(),
            generation: 1,
            error: ProviderError::new("io", "broken"),
        },
        CatalogError::ProviderPanicked {
            provider_id: "p".to_string(),
            generation: 1,
            message: "boom".to_string(),
        },
        CatalogError::StaleHandle {
            provider_id: "p".to_string(),
            expected_generation: 2,
            actual_generation: 1,
        },
        CatalogError::AuthorizationUnsupported,
    ];
    for error in &samples {
        let json = serde_json::to_value(error).unwrap();
        let back: CatalogError = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&back, error, "json: {json}");
    }

    // Full status views with every diagnostic state round-trip as well.
    let declaration = ProviderDeclaration::new("p", "1.0.0")
        .with_roles(["server"])
        .provide("media.play", "1.0.0");
    let status = ProviderStatus {
        handle: ProviderHandle::new("p", 2),
        provider_id: "p".to_string(),
        declaration: declaration.clone(),
        lifecycle: ProviderLifecycle::Failed {
            reason: "crashed".to_string(),
        },
        has_binding: true,
        availability: Availability::DependencyUnsatisfied {
            issues: vec![nested.clone()],
        },
        degraded: vec![DependencyIssue {
            capability: "optional.cap".to_string(),
            range: "*".to_string(),
            optional: true,
            problem: DependencyProblem::NoProvider,
        }],
        capabilities: vec![CapabilityStatus {
            capability: "media.play".to_string(),
            version: "1.0.0".to_string(),
            authorization: Some(localreel_capabilities::AuthorizationDecision::Expired),
            callable: false,
        }],
    };
    let json = serde_json::to_value(&status).unwrap();
    let back: ProviderStatus = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back, status, "json: {json}");
    assert_eq!(json["availability"]["state"], "dependency_unsatisfied");
    assert_eq!(json["lifecycle"]["state"], "failed");
    assert_eq!(json["capabilities"][0]["authorization"], "expired");

    let candidate = ProviderCandidate {
        handle: ProviderHandle::new("p", 2),
        provider_id: "p".to_string(),
        offered_version: "1.0.0".to_string(),
        declaration,
        lifecycle: ProviderLifecycle::Disabled,
        has_binding: false,
        availability: Availability::NotBound,
        authorization: None,
        callable: false,
    };
    let json = serde_json::to_value(&candidate).unwrap();
    let back: ProviderCandidate = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back, candidate, "json: {json}");
    assert_eq!(json["lifecycle"]["state"], "disabled");
    assert_eq!(json["availability"]["state"], "not_bound");
}
