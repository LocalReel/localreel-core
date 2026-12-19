//! Required/optional dependency resolution, external capability sources,
//! missing/version/state/authorization diagnostics, cycles and removal.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use localreel_capabilities::{
    Availability, CallRequest, CapabilityCatalog, CatalogError, CycleStep, DependencyIssue,
    DependencyProblem, ExternalCapability, Grant, OfferedVersion, ProviderDeclaration,
    ProviderHandle, RejectionReason, ResolveRequest, Viewer,
};
use support::*;

fn consumer_declaration(requires: &[(&str, &str, bool)]) -> ProviderDeclaration {
    let mut declaration = ProviderDeclaration::new("media.player", "1.0.0")
        .with_roles(["server"])
        .provide("media.play", "1.0.0");
    for (capability, range, optional) in requires {
        declaration = if *optional {
            declaration.require_optional(*capability, *range)
        } else {
            declaration.require(*capability, *range)
        };
    }
    declaration
}

/// Fetch the `DependencyUnsatisfied` issues from a call error.
fn dependency_issues(error: &CatalogError) -> &[DependencyIssue] {
    match error {
        CatalogError::DependencyUnsatisfied { issues, .. } => issues,
        other => panic!("expected DependencyUnsatisfied, got {other:?}"),
    }
}

/// Fetch the issues from the availability of a provider status.
fn availability_issues(availability: &Availability) -> &[DependencyIssue] {
    match availability {
        Availability::DependencyUnsatisfied { issues } => issues,
        other => panic!("expected DependencyUnsatisfied availability, got {other:?}"),
    }
}

#[test]
fn required_dependency_gates_availability_and_calls() {
    let catalog = CapabilityCatalog::new();
    let player_calls = Arc::new(AtomicUsize::new(0));
    let consumer = catalog
        .register_bound(
            consumer_declaration(&[("storage.provider", "^1.0.0", false)]),
            counting_binding(Arc::clone(&player_calls), "player"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    // Consumer is declared and bound, but its required dependency has no
    // provider at all: availability is DependencyUnsatisfied / NoProvider.
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(
        status.lifecycle,
        localreel_capabilities::ProviderLifecycle::Active
    );
    assert!(status.has_binding);
    let issues = availability_issues(&status.availability);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].capability, "storage.provider");
    assert_eq!(issues[0].range, "^1.0.0");
    assert!(!issues[0].optional);
    assert_eq!(issues[0].problem, DependencyProblem::NoProvider);
    assert!(status.degraded.is_empty());
    assert!(!status.capabilities[0].callable);
    assert_eq!(
        status.capabilities[0].authorization,
        Some(localreel_capabilities::AuthorizationDecision::Granted)
    );

    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::DependencyUnsatisfied {
            provider_id: "media.player".to_string(),
            issues: issues.to_vec(),
        }
    );
    assert_eq!(player_calls.load(Ordering::SeqCst), 0);
    // Pinned-handle calls enforce dependencies as well.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play").with_handle(consumer.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::DependencyUnsatisfied { .. }));
    // resolve() applies the same check.
    let error = catalog
        .resolve(ResolveRequest::new(ALICE, "media.play"))
        .unwrap_err();
    assert!(matches!(error, CatalogError::DependencyUnsatisfied { .. }));

    // Register a satisfying provider: the consumer becomes available and
    // callable; ALICE is granted the dependency capability as well.
    let store = catalog
        .register_bound(
            declaration("store.local", "storage.provider", "1.2.0"),
            tagged_binding("store"),
        )
        .unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();

    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.availability, Availability::Available);
    let outcome = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap();
    assert_eq!(outcome.provider_id, "media.player");
    assert_eq!(outcome.generation, consumer.generation);
    assert_eq!(outcome.value["tag"], "player");
    assert_eq!(player_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        catalog
            .resolve(ResolveRequest::new(ALICE, "media.play"))
            .unwrap()
            .handle,
        consumer
    );
    assert_eq!(catalog.list_providers().len(), 2);
    assert_eq!(store, ProviderHandle::new("store.local", 2));
}

#[test]
fn dependency_version_mismatch_lists_every_offer_including_externals() {
    let catalog = CapabilityCatalog::new();
    catalog
        .register_bound(
            consumer_declaration(&[("storage.provider", "^1.0.0", false)]),
            echo_binding(),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("store.local", "storage.provider", "2.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog
        .register_external(ExternalCapability::new("storage.provider", "2.5.0", "host"))
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();

    let expected = vec![
        OfferedVersion {
            provider_id: "host".to_string(),
            version: "2.5.0".to_string(),
            external: true,
        },
        OfferedVersion {
            provider_id: "store.local".to_string(),
            version: "2.0.0".to_string(),
            external: false,
        },
    ];
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    assert_eq!(issues.len(), 1);
    assert_eq!(
        issues[0].problem,
        DependencyProblem::VersionMismatch {
            offered: expected.clone()
        }
    );
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(
        availability_issues(&status.availability)[0].problem,
        DependencyProblem::VersionMismatch {
            offered: expected.clone()
        }
    );

    // An additional in-range provider satisfies the requirement.
    catalog
        .register_bound(
            declaration("store.compat", "storage.provider", "1.5.0"),
            echo_binding(),
        )
        .unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.availability, Availability::Available);
}

#[test]
fn dependency_provider_states_are_distinguished() {
    let catalog = CapabilityCatalog::new();
    catalog
        .register_bound(
            consumer_declaration(&[("storage.provider", "*", false)]),
            echo_binding(),
        )
        .unwrap();
    let store = catalog
        .register_bound(
            declaration("store.local", "storage.provider", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();

    // Baseline: usable.
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    let candidate_reason = |error: &CatalogError| -> Vec<(String, u64, RejectionReason)> {
        dependency_issues(error)
            .iter()
            .flat_map(|issue| match &issue.problem {
                DependencyProblem::Unavailable { candidates } => candidates
                    .iter()
                    .map(|candidate| {
                        (
                            candidate.provider_id.clone(),
                            candidate.generation,
                            candidate.reason.clone(),
                        )
                    })
                    .collect::<Vec<_>>(),
                other => panic!("expected Unavailable, got {other:?}"),
            })
            .collect()
    };

    // Unauthorized dependency provider.
    assert!(catalog.revoke(ALICE, "storage.provider").unwrap());
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        candidate_reason(&error),
        vec![(
            "store.local".to_string(),
            store.generation,
            RejectionReason::Unauthorized {
                status: localreel_capabilities::AuthorizationDecision::Unknown
            }
        )]
    );
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(
        availability_issues(&status.availability)[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "store.local".to_string(),
                generation: store.generation,
                reason: RejectionReason::Unauthorized {
                    status: localreel_capabilities::AuthorizationDecision::Unknown
                },
            }]
        }
    );
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();

    // Disabled dependency provider.
    catalog.disable(&store).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        candidate_reason(&error),
        vec![(
            "store.local".to_string(),
            store.generation,
            RejectionReason::Disabled
        )]
    );

    // Failed dependency provider.
    catalog.enable(&store).unwrap();
    catalog
        .report_failure(&store, "plugin exited with code 7")
        .unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        candidate_reason(&error),
        vec![(
            "store.local".to_string(),
            store.generation,
            RejectionReason::Failed {
                reason: "plugin exited with code 7".to_string()
            }
        )]
    );
    let status = catalog.provider_status("store.local", None).unwrap();
    assert_eq!(
        status.availability,
        Availability::Failed {
            reason: "plugin exited with code 7".to_string()
        }
    );

    // Recovered by enable: usable again.
    catalog.enable(&store).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Not bound: the provider is declared but has no binding.
    catalog.remove(&store).unwrap();
    let declared = catalog
        .declare(declaration("store.local", "storage.provider", "1.0.0"))
        .unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        candidate_reason(&error),
        vec![(
            "store.local".to_string(),
            declared.generation,
            RejectionReason::NotBound
        )]
    );
    let error = catalog
        .call(CallRequest::new(ALICE, "storage.provider", "read").with_handle(declared.clone()))
        .unwrap_err();
    assert!(matches!(error, CatalogError::ProviderNotBound { .. }));

    // Bound again -> usable.
    catalog.bind(&declared, echo_binding()).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Removed: tombstones keep the provider id and last generation in the
    // diagnostic so consumers learn which provider was removed.
    catalog.remove(&declared).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        candidate_reason(&error),
        vec![(
            "store.local".to_string(),
            declared.generation,
            RejectionReason::Removed
        )]
    );
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(
        availability_issues(&status.availability)[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "store.local".to_string(),
                generation: declared.generation,
                reason: RejectionReason::Removed,
            }]
        }
    );
}

#[test]
fn external_capabilities_satisfy_requirements_without_grants_and_yield_to_nothing() {
    let catalog = CapabilityCatalog::new();
    catalog
        .register_bound(
            consumer_declaration(&[("storage.provider", "^1.0.0", false)]),
            echo_binding(),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    // Host-provided capability satisfies the requirement even though ALICE has
    // no `storage.provider` grant and no provider is registered.
    catalog
        .register_external(ExternalCapability::new("storage.provider", "1.2.0", "host"))
        .unwrap();
    assert_eq!(
        catalog
            .authorization_status(ALICE, "storage.provider", None, None)
            .unwrap(),
        localreel_capabilities::AuthorizationDecision::Unknown
    );
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // External sources are checked before registered providers: a registered
    // provider that ALICE is not authorized for does not block the requirement.
    let store = catalog
        .register_bound(
            declaration("store.local", "storage.provider", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Removing the external source exposes the registered provider, which is
    // then rejected for lack of authorization (no silent authorization).
    assert!(catalog.remove_external("storage.provider", "host").unwrap());
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    assert_eq!(
        issues[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "store.local".to_string(),
                generation: store.generation,
                reason: RejectionReason::Unauthorized {
                    status: localreel_capabilities::AuthorizationDecision::Unknown
                },
            }]
        }
    );
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // External version mismatch is reported in the offered list.
    catalog.remove(&store).unwrap();
    catalog
        .register_external(ExternalCapability::new(
            "storage.provider",
            "2.0.0",
            "paired",
        ))
        .unwrap();
    // The removed provider's declaration would have matched ^1.0.0, so the
    // tombstone is reported instead of a version mismatch.
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        dependency_issues(&error)[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "store.local".to_string(),
                generation: store.generation,
                reason: RejectionReason::Removed,
            }]
        }
    );

    // A fresh catalog with only an out-of-range external source reports the
    // external offer in the version mismatch.
    let fresh = CapabilityCatalog::new();
    fresh
        .register_bound(
            consumer_declaration(&[("storage.provider", "^1.0.0", false)]),
            echo_binding(),
        )
        .unwrap();
    fresh
        .register_external(ExternalCapability::new(
            "storage.provider",
            "2.0.0",
            "paired",
        ))
        .unwrap();
    fresh.grant(Grant::new(ALICE, "media.play")).unwrap();
    let error = fresh
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        dependency_issues(&error)[0].problem,
        DependencyProblem::VersionMismatch {
            offered: vec![OfferedVersion {
                provider_id: "paired".to_string(),
                version: "2.0.0".to_string(),
                external: true,
            }]
        }
    );
}

#[test]
fn direct_required_cycle_is_reported_with_a_single_step_path() {
    let catalog = CapabilityCatalog::new();
    let declaration = ProviderDeclaration::new("self.loop", "1.0.0")
        .with_roles(["server"])
        .provide("loop.cap", "1.0.0")
        .require("loop.cap", "*");
    let handle = catalog.register_bound(declaration, echo_binding()).unwrap();
    catalog.grant(Grant::new(ALICE, "loop.cap")).unwrap();

    let expected_path = vec![CycleStep {
        provider_id: "self.loop".to_string(),
        capability: "loop.cap".to_string(),
    }];
    let expected_problem = DependencyProblem::Unavailable {
        candidates: vec![localreel_capabilities::RejectedCandidate {
            provider_id: "self.loop".to_string(),
            generation: handle.generation,
            reason: RejectionReason::Cycle {
                path: expected_path.clone(),
            },
        }],
    };

    let status = catalog
        .provider_status("self.loop", Some(&alice_view()))
        .unwrap();
    let issues = availability_issues(&status.availability);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].capability, "loop.cap");
    assert!(!issues[0].optional);
    assert_eq!(issues[0].problem, expected_problem);
    assert_eq!(
        render_cycle(&first_cycle_path(issues).expect("cycle path")),
        "self.loop --loop.cap--> self.loop"
    );
    assert_eq!(
        localreel_capabilities::format_cycle_path(&expected_path),
        "self.loop --loop.cap--> self.loop"
    );

    let error = catalog
        .call(CallRequest::new(ALICE, "loop.cap", "run"))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::DependencyUnsatisfied {
            provider_id: "self.loop".to_string(),
            issues: issues.to_vec(),
        }
    );
    assert!(format!("{error}").contains("self.loop --loop.cap--> self.loop"));
    let error = catalog
        .call(CallRequest::new(ALICE, "loop.cap", "run").with_handle(handle))
        .unwrap_err();
    assert!(matches!(error, CatalogError::DependencyUnsatisfied { .. }));

    // An optional self-dependency is not part of the required graph.
    let optional = ProviderDeclaration::new("opt.self", "1.0.0")
        .with_roles(["server"])
        .provide("opt.cap", "1.0.0")
        .require_optional("opt.cap", "*");
    catalog.register_bound(optional, echo_binding()).unwrap();
    catalog.grant(Grant::new(ALICE, "opt.cap")).unwrap();
    let status = catalog
        .provider_status("opt.self", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.availability, Availability::Available);
    assert!(status.degraded.is_empty());
    assert!(catalog
        .call(CallRequest::new(ALICE, "opt.cap", "run"))
        .is_ok());
}

#[test]
fn indirect_required_cycles_report_readable_paths() {
    let catalog = CapabilityCatalog::new();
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
    catalog.grant(Grant::new(ALICE, "cycle.a.cap")).unwrap();
    catalog.grant(Grant::new(ALICE, "cycle.b.cap")).unwrap();

    // Root at cycle.a: a --cycle.b.cap--> b --cycle.a.cap--> a.
    let error = catalog
        .call(CallRequest::new(ALICE, "cycle.a.cap", "run"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    let path = first_cycle_path(issues).expect("cycle path");
    assert_eq!(
        path,
        vec![
            CycleStep {
                provider_id: "cycle.a".to_string(),
                capability: "cycle.b.cap".to_string(),
            },
            CycleStep {
                provider_id: "cycle.b".to_string(),
                capability: "cycle.a.cap".to_string(),
            },
        ]
    );
    assert_eq!(
        render_cycle(&path),
        "cycle.a --cycle.b.cap--> cycle.b --cycle.a.cap--> cycle.a"
    );

    // Root at cycle.b: the path starts at cycle.b and closes at cycle.b.
    let error = catalog
        .call(CallRequest::new(ALICE, "cycle.b.cap", "run"))
        .unwrap_err();
    let path = first_cycle_path(dependency_issues(&error)).expect("cycle path");
    assert_eq!(
        render_cycle(&path),
        "cycle.b --cycle.a.cap--> cycle.a --cycle.b.cap--> cycle.b"
    );

    // Three-provider cycle: a -> b -> c -> a.
    let three = CapabilityCatalog::new();
    three
        .register_bound(
            ProviderDeclaration::new("node.a", "1.0.0")
                .with_roles(["server"])
                .provide("node.a.cap", "1.0.0")
                .require("node.b.cap", "*"),
            echo_binding(),
        )
        .unwrap();
    three
        .register_bound(
            ProviderDeclaration::new("node.b", "1.0.0")
                .with_roles(["server"])
                .provide("node.b.cap", "1.0.0")
                .require("node.c.cap", "*"),
            echo_binding(),
        )
        .unwrap();
    three
        .register_bound(
            ProviderDeclaration::new("node.c", "1.0.0")
                .with_roles(["server"])
                .provide("node.c.cap", "1.0.0")
                .require("node.a.cap", "*"),
            echo_binding(),
        )
        .unwrap();
    for capability in ["node.a.cap", "node.b.cap", "node.c.cap"] {
        three.grant(Grant::new(ALICE, capability)).unwrap();
    }
    let error = three
        .call(CallRequest::new(ALICE, "node.a.cap", "run"))
        .unwrap_err();
    let path = first_cycle_path(dependency_issues(&error)).expect("cycle path");
    assert_eq!(
        render_cycle(&path),
        "node.a --node.b.cap--> node.b --node.c.cap--> node.c --node.a.cap--> node.a"
    );
    let error = three
        .call(CallRequest::new(ALICE, "node.c.cap", "run"))
        .unwrap_err();
    let path = first_cycle_path(dependency_issues(&error)).expect("cycle path");
    assert_eq!(
        render_cycle(&path),
        "node.c --node.a.cap--> node.a --node.b.cap--> node.b --node.c.cap--> node.c"
    );
    // The status view reports the same cycle for the root provider.
    let status = three
        .provider_status("node.a", Some(&alice_view()))
        .unwrap();
    let path = first_cycle_path(availability_issues(&status.availability)).expect("cycle path");
    assert_eq!(
        render_cycle(&path),
        "node.a --node.b.cap--> node.b --node.c.cap--> node.c --node.a.cap--> node.a"
    );
}

#[test]
fn a_cycle_through_one_candidate_does_not_block_another_usable_candidate() {
    let catalog = CapabilityCatalog::new();
    catalog
        .register_bound(
            ProviderDeclaration::new("cycle.consumer", "1.0.0")
                .with_roles(["server"])
                .provide("app.cap", "1.0.0")
                .require("x.cap", "^1.0.0"),
            tagged_binding("consumer"),
        )
        .unwrap();
    catalog
        .register_bound(
            ProviderDeclaration::new("cycle.bad", "1.0.0")
                .with_roles(["server"])
                .provide("x.cap", "1.0.0")
                .require("app.cap", "^1.0.0"),
            tagged_binding("bad"),
        )
        .unwrap();
    let good = catalog
        .register_bound(
            declaration("cycle.good", "x.cap", "1.0.0"),
            tagged_binding("good"),
        )
        .unwrap();
    for capability in ["app.cap", "x.cap"] {
        catalog.grant(Grant::new(ALICE, capability)).unwrap();
    }

    // cycle.bad sorts before cycle.good and closes a cycle; cycle.good still
    // satisfies the requirement.
    let status = catalog
        .provider_status("cycle.consumer", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.availability, Availability::Available);
    let outcome = catalog
        .call(CallRequest::new(ALICE, "app.cap", "run"))
        .unwrap();
    assert_eq!(outcome.value["tag"], "consumer");

    // Once the good candidate is removed, only the cyclic candidate remains.
    catalog.remove(&good).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "app.cap", "run"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].capability, "x.cap");
    let path = first_cycle_path(issues).expect("cycle path");
    assert_eq!(
        render_cycle(&path),
        "cycle.consumer --x.cap--> cycle.bad --app.cap--> cycle.consumer"
    );
    let status = catalog
        .provider_status("cycle.consumer", Some(&alice_view()))
        .unwrap();
    assert!(matches!(
        status.availability,
        Availability::DependencyUnsatisfied { .. }
    ));
}

#[test]
fn optional_dependencies_degrade_without_blocking_calls() {
    let catalog = CapabilityCatalog::new();
    let player_calls = Arc::new(AtomicUsize::new(0));
    catalog
        .register_bound(
            consumer_declaration(&[
                ("storage.provider", "^1.0.0", true),
                ("media.decode.h264", "^1.0.0", true),
            ]),
            counting_binding(Arc::clone(&player_calls), "player"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    // No optional dependencies available: degraded only, still available.
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.availability, Availability::Available);
    assert_eq!(status.degraded.len(), 2);
    assert_eq!(status.degraded[0].capability, "storage.provider");
    assert!(status.degraded[0].optional);
    assert_eq!(status.degraded[0].problem, DependencyProblem::NoProvider);
    assert_eq!(status.degraded[1].capability, "media.decode.h264");
    assert_eq!(status.degraded[1].problem, DependencyProblem::NoProvider);
    assert!(status.capabilities[0].callable);
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Version mismatch on one optional dependency and a disabled provider on
    // the other: both are degraded diagnostics, neither blocks the call.
    catalog
        .register_bound(
            declaration("store.old", "storage.provider", "2.0.0"),
            echo_binding(),
        )
        .unwrap();
    let decoder = catalog
        .register_bound(
            declaration("decoder.sidecar", "media.decode.h264", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog.disable(&decoder).unwrap();
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.availability, Availability::Available);
    assert_eq!(
        status.degraded[0].problem,
        DependencyProblem::VersionMismatch {
            offered: vec![OfferedVersion {
                provider_id: "store.old".to_string(),
                version: "2.0.0".to_string(),
                external: false,
            }]
        }
    );
    assert_eq!(
        status.degraded[1].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "decoder.sidecar".to_string(),
                generation: decoder.generation,
                reason: RejectionReason::Disabled,
            }]
        }
    );
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Enable the decoder, but ALICE is not authorized for the optional
    // capability: it is degraded as unauthorized until granted.
    catalog.enable(&decoder).unwrap();
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(
        status.degraded[1].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "decoder.sidecar".to_string(),
                generation: decoder.generation,
                reason: RejectionReason::Unauthorized {
                    status: localreel_capabilities::AuthorizationDecision::Unknown
                },
            }]
        }
    );
    catalog
        .grant(Grant::new(ALICE, "media.decode.h264"))
        .unwrap();
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.degraded.len(), 1);
    assert_eq!(status.degraded[0].capability, "storage.provider");

    // Satisfy the remaining optional dependency: no degradation left.
    catalog
        .register_bound(
            declaration("store.compat", "storage.provider", "1.5.0"),
            echo_binding(),
        )
        .unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert!(status.degraded.is_empty());
    assert_eq!(status.availability, Availability::Available);
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());
    assert_eq!(player_calls.load(Ordering::SeqCst), 3);
}

#[test]
fn optional_only_cycles_are_not_required_cycles() {
    let catalog = CapabilityCatalog::new();
    catalog
        .register_bound(
            ProviderDeclaration::new("opt.a", "1.0.0")
                .with_roles(["server"])
                .provide("opt.a.cap", "1.0.0")
                .require_optional("opt.b.cap", "^1.0.0"),
            tagged_binding("a"),
        )
        .unwrap();
    catalog
        .register_bound(
            ProviderDeclaration::new("opt.b", "1.0.0")
                .with_roles(["server"])
                .provide("opt.b.cap", "1.0.0")
                .require_optional("opt.a.cap", "^1.0.0"),
            tagged_binding("b"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "opt.a.cap")).unwrap();
    catalog.grant(Grant::new(ALICE, "opt.b.cap")).unwrap();

    // Neither optional edge enters the required graph; both providers are
    // available and their optional edges are satisfied (no degradation).
    for provider_id in ["opt.a", "opt.b"] {
        let status = catalog
            .provider_status(provider_id, Some(&alice_view()))
            .unwrap();
        assert_eq!(
            status.availability,
            Availability::Available,
            "{provider_id}"
        );
        assert!(status.degraded.is_empty(), "{provider_id}");
    }
    assert_eq!(
        catalog
            .call(CallRequest::new(ALICE, "opt.a.cap", "run"))
            .unwrap()
            .value["tag"],
        "a"
    );
    assert_eq!(
        catalog
            .call(CallRequest::new(ALICE, "opt.b.cap", "run"))
            .unwrap()
            .value["tag"],
        "b"
    );
}

#[test]
fn revoking_or_removing_dependency_providers_blocks_consumers_without_silent_fallback() {
    let catalog = CapabilityCatalog::new();
    let player_calls = Arc::new(AtomicUsize::new(0));
    catalog
        .register_bound(
            consumer_declaration(&[("storage.provider", "^1.0.0", false)]),
            counting_binding(Arc::clone(&player_calls), "player"),
        )
        .unwrap();
    let backup = catalog
        .register_bound(
            declaration("store.backup", "storage.provider", "1.0.0"),
            tagged_binding("backup"),
        )
        .unwrap();
    let primary = catalog
        .register_bound(
            declaration("store.primary", "storage.provider", "1.0.0"),
            tagged_binding("primary"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();

    // Both dependency providers are authorized: resolution picks the first
    // usable candidate in ascending id order.
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Disabling one dependency provider lets the consumer continue with the
    // other authorized provider (dependency resolution is dynamic).
    catalog.disable(&backup).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());

    // Revoking the dependency capability blocks the consumer: no candidate is
    // authorized and there is no fallback to an unauthorized provider.
    assert!(catalog.revoke(ALICE, "storage.provider").unwrap());
    let before = player_calls.load(Ordering::SeqCst);
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].capability, "storage.provider");
    assert_eq!(
        issues[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![
                localreel_capabilities::RejectedCandidate {
                    provider_id: "store.backup".to_string(),
                    generation: backup.generation,
                    reason: RejectionReason::Disabled,
                },
                localreel_capabilities::RejectedCandidate {
                    provider_id: "store.primary".to_string(),
                    generation: primary.generation,
                    reason: RejectionReason::Unauthorized {
                        status: localreel_capabilities::AuthorizationDecision::Unknown
                    },
                },
            ]
        }
    );
    assert_eq!(player_calls.load(Ordering::SeqCst), before);
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert!(matches!(
        status.availability,
        Availability::DependencyUnsatisfied { .. }
    ));

    // A provider-scoped grant for the disabled backup is still not usable...
    catalog
        .grant(Grant::new(ALICE, "storage.provider").for_provider("store.backup"))
        .unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert!(matches!(
        &dependency_issues(&error)[0].problem,
        DependencyProblem::Unavailable { candidates } if matches!(candidates[0].reason, RejectionReason::Disabled)
    ));
    // ...until it is enabled; then the consumer works again via backup.
    catalog.enable(&backup).unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());
    assert_eq!(player_calls.load(Ordering::SeqCst), before + 1);

    // Revoking the scoped grant blocks again; revoking the consumer's own
    // grant is reported separately.
    assert!(catalog
        .revoke_provider(ALICE, "storage.provider", "store.backup")
        .unwrap());
    assert!(matches!(
        catalog
            .call(CallRequest::new(ALICE, "media.play", "play"))
            .unwrap_err(),
        CatalogError::DependencyUnsatisfied { .. }
    ));
    assert!(catalog.revoke(ALICE, "media.play").unwrap());
    assert!(matches!(
        catalog
            .call(CallRequest::new(ALICE, "media.play", "play"))
            .unwrap_err(),
        CatalogError::Unauthorized { .. }
    ));
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    // Removing both providers reports both as removed (tombstones).
    catalog.remove(&backup).unwrap();
    catalog.remove(&primary).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .unwrap_err();
    assert_eq!(
        dependency_issues(&error)[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![
                localreel_capabilities::RejectedCandidate {
                    provider_id: "store.backup".to_string(),
                    generation: backup.generation,
                    reason: RejectionReason::Removed,
                },
                localreel_capabilities::RejectedCandidate {
                    provider_id: "store.primary".to_string(),
                    generation: primary.generation,
                    reason: RejectionReason::Removed,
                },
            ]
        }
    );

    // Re-registering the primary provider (new generation) restores the
    // consumer with a provider-scoped grant; the backup tombstone is ignored
    // because an active usable candidate exists.
    let replacement = catalog
        .register_bound(
            declaration("store.primary", "storage.provider", "1.0.0"),
            tagged_binding("primary-v2"),
        )
        .unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider").for_provider("store.primary"))
        .unwrap();
    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());
    let status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(status.availability, Availability::Available);
    assert_eq!(replacement.generation, primary.generation + 1);
}

#[test]
fn nested_dependency_failures_name_the_missing_link() {
    let catalog = CapabilityCatalog::new();
    // app -> playlist (playlist.cap) -> storage (storage.provider).
    catalog
        .register_bound(
            ProviderDeclaration::new("app.consumer", "1.0.0")
                .with_roles(["server"])
                .provide("app.cap", "1.0.0")
                .require("playlist.cap", "^1.0.0"),
            echo_binding(),
        )
        .unwrap();
    catalog
        .register_bound(
            ProviderDeclaration::new("playlist.provider", "1.0.0")
                .with_roles(["server"])
                .provide("playlist.cap", "1.0.0")
                .require("storage.provider", "^1.0.0"),
            echo_binding(),
        )
        .unwrap();
    let store = catalog
        .register_bound(
            declaration("store.local", "storage.provider", "1.0.0"),
            echo_binding(),
        )
        .unwrap();
    for capability in ["app.cap", "playlist.cap", "storage.provider"] {
        catalog.grant(Grant::new(ALICE, capability)).unwrap();
    }
    assert!(catalog
        .call(CallRequest::new(ALICE, "app.cap", "play"))
        .is_ok());

    // Disable the leaf: the middle provider reports a nested Disabled issue and
    // the root reports the middle provider as DependencyUnsatisfied.
    catalog.disable(&store).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "app.cap", "play"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].capability, "playlist.cap");
    let nested = match &issues[0].problem {
        DependencyProblem::Unavailable { candidates } => {
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].provider_id, "playlist.provider");
            match &candidates[0].reason {
                RejectionReason::DependencyUnsatisfied { issues } => issues.clone(),
                other => panic!("expected nested issues, got {other:?}"),
            }
        }
        other => panic!("expected Unavailable, got {other:?}"),
    };
    assert_eq!(nested.len(), 1);
    assert_eq!(nested[0].capability, "storage.provider");
    assert_eq!(
        nested[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "store.local".to_string(),
                generation: store.generation,
                reason: RejectionReason::Disabled,
            }]
        }
    );
    assert!(format!("{error}").contains("storage.provider"));
    assert!(format!("{error}").contains("playlist.provider"));

    // Removing the leaf: the nested issue reports Removed with the provider id.
    catalog.remove(&store).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "app.cap", "play"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    match &issues[0].problem {
        DependencyProblem::Unavailable { candidates } => match &candidates[0].reason {
            RejectionReason::DependencyUnsatisfied { issues } => {
                assert_eq!(issues[0].capability, "storage.provider");
                assert_eq!(
                    issues[0].problem,
                    DependencyProblem::Unavailable {
                        candidates: vec![localreel_capabilities::RejectedCandidate {
                            provider_id: "store.local".to_string(),
                            generation: store.generation,
                            reason: RejectionReason::Removed,
                        }]
                    }
                );
            }
            other => panic!("expected nested issues, got {other:?}"),
        },
        other => panic!("expected Unavailable, got {other:?}"),
    }

    // If the middle provider itself is disabled, the root only reports that
    // direct fact (no deeper walk).
    let middle = ProviderHandle::new("playlist.provider", 2);
    catalog.disable(&middle).unwrap();
    let error = catalog
        .call(CallRequest::new(ALICE, "app.cap", "play"))
        .unwrap_err();
    assert_eq!(
        dependency_issues(&error)[0].problem,
        DependencyProblem::Unavailable {
            candidates: vec![localreel_capabilities::RejectedCandidate {
                provider_id: "playlist.provider".to_string(),
                generation: 2,
                reason: RejectionReason::Disabled,
            }]
        }
    );
}

#[test]
fn callers_affect_dependency_authorization_independently() {
    let catalog = CapabilityCatalog::new();
    catalog
        .register_bound(
            consumer_declaration(&[("storage.provider", "^1.0.0", false)]),
            echo_binding(),
        )
        .unwrap();
    catalog
        .register_bound(
            declaration("store.local", "storage.provider", "1.0.0"),
            echo_binding(),
        )
        .unwrap();

    // ALICE has both grants; BOB has only the consumer capability.
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();
    catalog
        .grant(Grant::new(ALICE, "storage.provider"))
        .unwrap();
    catalog.grant(Grant::new(BOB, "media.play")).unwrap();

    assert!(catalog
        .call(CallRequest::new(ALICE, "media.play", "play"))
        .is_ok());
    let error = catalog
        .call(CallRequest::new(BOB, "media.play", "play"))
        .unwrap_err();
    let issues = dependency_issues(&error);
    assert!(matches!(
        &issues[0].problem,
        DependencyProblem::Unavailable { candidates }
            if matches!(
                candidates[0].reason,
                RejectionReason::Unauthorized {
                    status: localreel_capabilities::AuthorizationDecision::Unknown
                }
            )
    ));

    // A caller-specific query view reports BOB's dependency blockage while
    // ALICE's view reports the same provider as available.
    let bob_status = catalog
        .provider_status("media.player", Some(&Viewer::new(BOB)))
        .unwrap();
    assert!(matches!(
        bob_status.availability,
        Availability::DependencyUnsatisfied { .. }
    ));
    let alice_status = catalog
        .provider_status("media.player", Some(&alice_view()))
        .unwrap();
    assert_eq!(alice_status.availability, Availability::Available);
    // Structural view ignores authorization and is available.
    assert_eq!(
        catalog
            .provider_status("media.player", None)
            .unwrap()
            .availability,
        Availability::Available
    );
    // Grant BOB the dependency: works.
    catalog.grant(Grant::new(BOB, "storage.provider")).unwrap();
    assert!(catalog
        .call(CallRequest::new(BOB, "media.play", "play"))
        .is_ok());
}
