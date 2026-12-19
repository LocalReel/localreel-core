//! Multi-provider selection: explicit provider ids, strict preferences,
//! version/role/platform/arch filters, ambiguity and no silent fallback.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use localreel_capabilities::{
    AuthorizationDecision, CandidateFailure, CapabilityCatalog, CatalogError, Grant,
    OfferedVersion, ProviderDeclaration, ProviderHandle, ProviderSource, ResolveRequest, Selection,
};
use support::*;

struct Fixture {
    catalog: CapabilityCatalog,
    old: ProviderHandle,
    new: ProviderHandle,
    any: ProviderHandle,
    old_calls: Arc<AtomicUsize>,
    new_calls: Arc<AtomicUsize>,
    any_calls: Arc<AtomicUsize>,
}

impl Fixture {
    fn total_calls(&self) -> usize {
        self.old_calls.load(Ordering::SeqCst)
            + self.new_calls.load(Ordering::SeqCst)
            + self.any_calls.load(Ordering::SeqCst)
    }
}

/// Three providers for `media.play`:
///
/// * `p-old` — 1.0.0, roles `[server]`, platforms `[windows]`, arch `[x64]`,
///   `Builtin`, replies `tag: old`.
/// * `p-new` — 2.0.0, roles `[server, desktop]`, platforms `[linux]`, arch
///   `[arm64]`, `Sidecar { plugin_id: "media" }`, replies `tag: new`.
/// * `p-any` — 1.5.0, roles `[server]`, no platform/arch constraints,
///   `InProcess`, replies `tag: any`.
///
/// ALICE is granted `media.play` capability-wide; BOB has no grants.
fn fixture() -> Fixture {
    let catalog = CapabilityCatalog::new();
    let old_calls = Arc::new(AtomicUsize::new(0));
    let new_calls = Arc::new(AtomicUsize::new(0));
    let any_calls = Arc::new(AtomicUsize::new(0));

    let old = catalog
        .register_bound(
            ProviderDeclaration::new("p-old", "1.0.0")
                .with_roles(["server"])
                .with_platforms(["windows"])
                .with_arch(["x64"])
                .with_source(ProviderSource::Builtin)
                .provide("media.play", "1.0.0"),
            counting_binding(Arc::clone(&old_calls), "old"),
        )
        .unwrap();
    let new = catalog
        .register_bound(
            ProviderDeclaration::new("p-new", "2.0.0")
                .with_roles(["server", "desktop"])
                .with_platforms(["linux"])
                .with_arch(["arm64"])
                .with_source(ProviderSource::Sidecar {
                    plugin_id: "media".to_string(),
                })
                .with_package("localreel.media", Some("sidecar"))
                .provide("media.play", "2.0.0"),
            counting_binding(Arc::clone(&new_calls), "new"),
        )
        .unwrap();
    let any = catalog
        .register_bound(
            ProviderDeclaration::new("p-any", "1.5.0")
                .with_roles(["server"])
                .with_source(ProviderSource::InProcess)
                .provide("media.play", "1.5.0"),
            counting_binding(Arc::clone(&any_calls), "any"),
        )
        .unwrap();
    catalog.grant(Grant::new(ALICE, "media.play")).unwrap();

    Fixture {
        catalog,
        old,
        new,
        any,
        old_calls,
        new_calls,
        any_calls,
    }
}

#[test]
fn unpinned_selection_with_multiple_eligible_providers_is_ambiguous() {
    let fixture = fixture();

    let error = fixture
        .catalog
        .call(localreel_capabilities::CallRequest::new(
            ALICE,
            "media.play",
            "probe",
        ))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::AmbiguousSelection {
            capability: "media.play".to_string(),
            candidates: vec![
                "p-any".to_string(),
                "p-new".to_string(),
                "p-old".to_string()
            ],
        }
    );
    // Nothing was invoked while the selection was ambiguous.
    assert_eq!(fixture.total_calls(), 0);

    let error = fixture
        .catalog
        .resolve(ResolveRequest::new(ALICE, "media.play"))
        .unwrap_err();
    assert!(matches!(error, CatalogError::AmbiguousSelection { .. }));

    // The description shows all three as independently eligible.
    let description = fixture
        .catalog
        .describe_capability("media.play", Some(&alice_view()))
        .unwrap();
    assert_eq!(description.providers.len(), 3);
    assert!(description
        .providers
        .iter()
        .all(|candidate| candidate.callable));
    assert_eq!(fixture.total_calls(), 0);
}

#[test]
fn explicit_provider_id_pins_one_provider_and_never_falls_back() {
    let fixture = fixture();

    let outcome = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_provider("p-old"),
        )
        .unwrap();
    assert_eq!(outcome.provider_id, "p-old");
    assert_eq!(outcome.generation, fixture.old.generation);
    assert_eq!(outcome.offered_version, "1.0.0");
    assert_eq!(outcome.value["tag"], "old");

    let outcome = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_selection(Selection::for_provider("p-new")),
        )
        .unwrap();
    assert_eq!(outcome.provider_id, "p-new");
    assert_eq!(outcome.offered_version, "2.0.0");
    assert_eq!(outcome.value["tag"], "new");

    // A pinned provider that does not match the version range fails; it does
    // not fall back to another provider with a matching version.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_selection(Selection::for_provider("p-old").with_version_range("^2.0.0")),
        )
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::VersionMismatch {
            capability: "media.play".to_string(),
            range: "^2.0.0".to_string(),
            offered: vec![OfferedVersion {
                provider_id: "p-old".to_string(),
                version: "1.0.0".to_string(),
                external: false,
            }],
        }
    );

    // Explicit id with static filters: failures are specific, not "no
    // provider" or an ambiguity.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_selection(Selection::for_provider("p-old").with_roles(["desktop"])),
        )
        .unwrap_err();
    match error {
        CatalogError::SelectionRejected {
            ref provider_id,
            ref capability,
            failure:
                CandidateFailure::RoleNotSupported {
                    required,
                    supported,
                },
        } => {
            assert_eq!(provider_id, "p-old");
            assert_eq!(capability, "media.play");
            assert_eq!(required, "desktop");
            assert_eq!(supported, ["server"]);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_selection(Selection::for_provider("p-old").with_platform("linux")),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::SelectionRejected {
            failure: CandidateFailure::PlatformNotSupported { .. },
            ..
        }
    ));
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_selection(Selection::for_provider("p-new").with_arch("x64")),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::SelectionRejected {
            failure: CandidateFailure::ArchNotSupported { .. },
            ..
        }
    ));

    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_provider("p-missing"),
        )
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderNotRegistered {
            provider_id: "p-missing".to_string()
        }
    );

    // BOB is unauthorized on the pinned provider: no fallback either.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(BOB, "media.play", "probe")
                .with_provider("p-old"),
        )
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::Unauthorized {
            caller: BOB.to_string(),
            capability: "media.play".to_string(),
            provider_id: "p-old".to_string(),
            status: AuthorizationDecision::Unknown,
        }
    );
}

#[test]
fn preferred_list_is_strict_and_skips_only_earlier_preferred_candidates() {
    let fixture = fixture();

    let pick = |preferred: &[&str]| {
        fixture
            .catalog
            .call(
                localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                    .with_selection(Selection::preferred(preferred.iter().copied())),
            )
            .unwrap()
            .provider_id
    };
    assert_eq!(pick(&["p-new", "p-old"]), "p-new");
    assert_eq!(pick(&["p-old", "p-new"]), "p-old");
    // An earlier preferred id that does not exist is skipped; a later
    // preferred id still wins.
    assert_eq!(pick(&["p-missing", "p-old"]), "p-old");
    // Only one preferred id: the others, even though eligible, are not
    // considered.
    assert_eq!(pick(&["p-any"]), "p-any");

    // A single preferred provider that fails the version filter reports its
    // concrete failure; there is no fallback to a non-listed eligible provider.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_selection(Selection::preferred(["p-new"]).with_version_range("^1.0.0")),
        )
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::VersionMismatch {
            capability: "media.play".to_string(),
            range: "^1.0.0".to_string(),
            offered: vec![OfferedVersion {
                provider_id: "p-new".to_string(),
                version: "2.0.0".to_string(),
                external: false,
            }],
        }
    );
    // With two preferred candidates, the aggregate diagnostic reports each
    // preferred candidate's reason and still does not fall back.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe").with_selection(
                Selection::preferred(["p-new", "p-any"]).with_version_range("^3.0.0"),
            ),
        )
        .unwrap_err();
    match error {
        CatalogError::NoCallableProvider {
            ref capability,
            ref diagnostics,
        } => {
            assert_eq!(capability, "media.play");
            assert_eq!(
                diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.provider_id.as_str())
                    .collect::<Vec<_>>(),
                ["p-any", "p-new"]
            );
            assert_eq!(
                diagnostics[0].failure,
                CandidateFailure::VersionMismatch {
                    range: "^3.0.0".to_string(),
                    offered: "1.5.0".to_string(),
                }
            );
            assert_eq!(diagnostics[1].offered_version.as_deref(), Some("2.0.0"));
            assert!(matches!(
                diagnostics[1].failure,
                CandidateFailure::VersionMismatch { .. }
            ));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // BOB is unauthorized for every provider; a preferred list reports each
    // preferred candidate's failure and does not fall back.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(BOB, "media.play", "probe")
                .with_selection(Selection::preferred(["p-old", "p-any"])),
        )
        .unwrap_err();
    match error {
        CatalogError::NoCallableProvider {
            ref diagnostics, ..
        } => {
            // Diagnostics are sorted by provider id even though the
            // preference order was p-old then p-any.
            assert_eq!(
                diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.provider_id.as_str())
                    .collect::<Vec<_>>(),
                ["p-any", "p-old"]
            );
            for diagnostic in diagnostics {
                assert_eq!(
                    diagnostic.failure,
                    CandidateFailure::Unauthorized {
                        status: AuthorizationDecision::Unknown
                    }
                );
            }
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // A single unknown preferred id reports NotRegistered directly.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                .with_selection(Selection::preferred(["p-missing"])),
        )
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::ProviderNotRegistered {
            provider_id: "p-missing".to_string()
        }
    );
    // Unknown + registered preferred ids aggregate their diagnostics.
    let error = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe").with_selection(
                Selection::preferred(["p-missing", "p-new"]).with_version_range("^1.0.0"),
            ),
        )
        .unwrap_err();
    match error {
        CatalogError::NoCallableProvider { diagnostics, .. } => {
            assert_eq!(
                diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.provider_id.as_str())
                    .collect::<Vec<_>>(),
                ["p-missing", "p-new"]
            );
            assert!(matches!(
                diagnostics[0].failure,
                CandidateFailure::NotRegistered
            ));
            assert_eq!(diagnostics[0].generation, None);
            assert!(matches!(
                diagnostics[1].failure,
                CandidateFailure::VersionMismatch { .. }
            ));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Preferred ordering also drives resolve().
    let resolved = fixture
        .catalog
        .resolve(
            ResolveRequest::new(ALICE, "media.play")
                .with_selection(Selection::preferred(["p-old", "p-new"])),
        )
        .unwrap();
    assert_eq!(resolved.handle, fixture.old);
    assert_eq!(resolved.offered_version, "1.0.0");
}

#[test]
fn version_role_platform_and_arch_filters_narrow_candidates() {
    let fixture = fixture();

    let pick = |selection: Selection| -> Result<String, CatalogError> {
        fixture
            .catalog
            .call(
                localreel_capabilities::CallRequest::new(ALICE, "media.play", "probe")
                    .with_selection(selection),
            )
            .map(|outcome| outcome.provider_id)
    };

    // Version range: only p-new offers 2.x.
    assert_eq!(
        pick(Selection::new().with_version_range("^2.0.0")).unwrap(),
        "p-new"
    );
    // Version range 1.x leaves p-old (1.0.0) and p-any (1.5.0): ambiguous.
    let error = pick(Selection::new().with_version_range("^1.0.0")).unwrap_err();
    assert_eq!(
        error,
        CatalogError::AmbiguousSelection {
            capability: "media.play".to_string(),
            candidates: vec!["p-any".to_string(), "p-old".to_string()],
        }
    );
    // Range matching nothing: diagnostics explain the version mismatch.
    let error = pick(Selection::new().with_version_range("^3.0.0")).unwrap_err();
    match error {
        CatalogError::NoCallableProvider { diagnostics, .. } => {
            assert_eq!(diagnostics.len(), 3);
            for diagnostic in &diagnostics {
                assert!(matches!(
                    diagnostic.failure,
                    CandidateFailure::VersionMismatch { .. }
                ));
            }
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Role filter: only p-new declares `desktop`.
    assert_eq!(
        pick(Selection::new().with_roles(["desktop"])).unwrap(),
        "p-new"
    );
    // Role nobody declares: every candidate is rejected with a specific reason.
    let error = pick(Selection::new().with_roles(["web"])).unwrap_err();
    match error {
        CatalogError::NoCallableProvider { diagnostics, .. } => {
            assert_eq!(diagnostics.len(), 3);
            assert!(diagnostics.iter().all(|diagnostic| matches!(
                diagnostic.failure,
                CandidateFailure::RoleNotSupported { .. }
            )));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Platform filter: p-old is windows-only, p-new is linux-only, p-any
    // declares no platforms and therefore matches any platform. A platform
    // filter alone therefore still leaves p-any eligible alongside a matching
    // constrained provider; a version pin isolates one of them.
    let error = pick(Selection::new().with_platform("linux")).unwrap_err();
    assert_eq!(
        error,
        CatalogError::AmbiguousSelection {
            capability: "media.play".to_string(),
            candidates: vec!["p-any".to_string(), "p-new".to_string()],
        }
    );
    assert_eq!(
        pick(
            Selection::new()
                .with_version_range("=2.0.0")
                .with_platform("linux")
        )
        .unwrap(),
        "p-new"
    );
    assert_eq!(
        pick(
            Selection::new()
                .with_version_range("=1.0.0")
                .with_platform("windows")
        )
        .unwrap(),
        "p-old"
    );
    assert_eq!(
        pick(Selection::new().with_platform("android")).unwrap(),
        "p-any"
    );

    // Arch filter: same behaviour for x64/arm64/x86.
    assert_eq!(
        pick(
            Selection::new()
                .with_version_range("=1.0.0")
                .with_arch("x64")
        )
        .unwrap(),
        "p-old"
    );
    assert_eq!(
        pick(
            Selection::new()
                .with_version_range("=2.0.0")
                .with_arch("arm64")
        )
        .unwrap(),
        "p-new"
    );
    assert_eq!(pick(Selection::new().with_arch("x86")).unwrap(), "p-any");

    // Combined filters: desktop + linux + arm64 + ^2 uniquely select p-new.
    let combined = Selection::new()
        .with_version_range("^2.0.0")
        .with_roles(["server", "desktop"])
        .with_platform("linux")
        .with_arch("arm64");
    assert_eq!(pick(combined).unwrap(), "p-new");

    // Empty provider platform/arch lists mean "any": p-any still matches
    // macos, so it is selected; the two constrained providers are filtered out.
    assert_eq!(
        pick(Selection::new().with_platform("macos")).unwrap(),
        "p-any"
    );

    // When a version constraint excludes p-any and a platform filter excludes
    // the remaining providers, every candidate has a distinct rejection reason.
    let error = pick(
        Selection::new()
            .with_version_range("^2.0.0")
            .with_platform("android"),
    )
    .unwrap_err();
    match error {
        CatalogError::NoCallableProvider { diagnostics, .. } => {
            assert_eq!(
                diagnostics
                    .iter()
                    .map(|d| (d.provider_id.as_str(), &d.failure))
                    .collect::<Vec<_>>(),
                [
                    (
                        "p-any",
                        &CandidateFailure::VersionMismatch {
                            range: "^2.0.0".to_string(),
                            offered: "1.5.0".to_string(),
                        }
                    ),
                    (
                        "p-new",
                        &CandidateFailure::PlatformNotSupported {
                            required: "android".to_string(),
                            supported: vec!["linux".to_string()],
                        }
                    ),
                    (
                        "p-old",
                        &CandidateFailure::VersionMismatch {
                            range: "^2.0.0".to_string(),
                            offered: "1.0.0".to_string(),
                        }
                    ),
                ]
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn unpinned_selection_re_resolves_against_the_current_eligible_set() {
    let fixture = fixture();

    // Initially ambiguous.
    assert!(matches!(
        fixture
            .catalog
            .call(localreel_capabilities::CallRequest::new(
                ALICE,
                "media.play",
                "probe"
            )),
        Err(CatalogError::AmbiguousSelection { .. })
    ));

    // Disable p-new and p-any: only p-old remains eligible.
    fixture.catalog.disable(&fixture.new).unwrap();
    fixture.catalog.disable(&fixture.any).unwrap();
    let outcome = fixture
        .catalog
        .call(localreel_capabilities::CallRequest::new(
            ALICE,
            "media.play",
            "probe",
        ))
        .unwrap();
    assert_eq!(outcome.provider_id, "p-old");

    // Re-enable p-any: ambiguous again (p-any + p-old).
    fixture.catalog.enable(&fixture.any).unwrap();
    let error = fixture
        .catalog
        .call(localreel_capabilities::CallRequest::new(
            ALICE,
            "media.play",
            "probe",
        ))
        .unwrap_err();
    assert_eq!(
        error,
        CatalogError::AmbiguousSelection {
            capability: "media.play".to_string(),
            candidates: vec!["p-any".to_string(), "p-old".to_string()],
        }
    );

    // Replace the capability-wide grant with provider-scoped grants for
    // p-old and p-new: p-any is no longer authorized for ALICE, so p-old is
    // the sole eligible provider.
    assert!(fixture.catalog.revoke(ALICE, "media.play").unwrap());
    fixture
        .catalog
        .grant(Grant::new(ALICE, "media.play").for_provider("p-old"))
        .unwrap();
    fixture
        .catalog
        .grant(Grant::new(ALICE, "media.play").for_provider("p-new"))
        .unwrap();
    let outcome = fixture
        .catalog
        .call(localreel_capabilities::CallRequest::new(
            ALICE,
            "media.play",
            "probe",
        ))
        .unwrap();
    assert_eq!(outcome.provider_id, "p-old");

    // Disable p-old: p-any is enabled but now unauthorized for ALICE, p-new is
    // disabled -> no eligible provider; diagnostics name each reason.
    fixture.catalog.disable(&fixture.old).unwrap();
    let error = fixture
        .catalog
        .call(localreel_capabilities::CallRequest::new(
            ALICE,
            "media.play",
            "probe",
        ))
        .unwrap_err();
    match error {
        CatalogError::NoCallableProvider { diagnostics, .. } => {
            assert_eq!(
                diagnostics
                    .iter()
                    .map(|d| (d.provider_id.as_str(), &d.failure))
                    .collect::<Vec<_>>(),
                [
                    (
                        "p-any",
                        &CandidateFailure::Unauthorized {
                            status: AuthorizationDecision::Unknown
                        }
                    ),
                    ("p-new", &CandidateFailure::Disabled),
                    ("p-old", &CandidateFailure::Disabled),
                ]
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Revoke the capability-wide grant: nothing is eligible for ALICE and no
    // call slipped through to an unauthorized provider.
    fixture.catalog.enable(&fixture.new).unwrap();
    fixture.catalog.enable(&fixture.old).unwrap();
    assert!(fixture.catalog.revoke(ALICE, "media.play").unwrap());
    let error = fixture
        .catalog
        .call(localreel_capabilities::CallRequest::new(
            ALICE,
            "media.play",
            "probe",
        ))
        .unwrap_err();
    match error {
        CatalogError::NoCallableProvider { diagnostics, .. } => {
            assert_eq!(diagnostics.len(), 3);
            assert!(diagnostics.iter().all(|d| matches!(
                d.failure,
                CandidateFailure::Unauthorized {
                    status: AuthorizationDecision::Unknown
                }
            )));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(fixture.total_calls(), 2);
}

#[test]
fn source_runtime_identity_and_call_outcome_are_visible() {
    let fixture = fixture();

    let description = fixture
        .catalog
        .describe_capability("media.play", None)
        .unwrap();
    let sources: Vec<(&str, &ProviderSource)> = description
        .providers
        .iter()
        .map(|candidate| {
            (
                candidate.provider_id.as_str(),
                &candidate.declaration.source,
            )
        })
        .collect();
    assert_eq!(
        sources,
        [
            ("p-any", &ProviderSource::InProcess),
            (
                "p-new",
                &ProviderSource::Sidecar {
                    plugin_id: "media".to_string()
                }
            ),
            ("p-old", &ProviderSource::Builtin),
        ]
    );
    let new_declaration = &description.providers[1].declaration;
    assert_eq!(
        new_declaration.package,
        Some(localreel_capabilities::PackageIdentity::new(
            "localreel.media",
            Some("sidecar")
        ))
    );

    let outcome = fixture
        .catalog
        .call(
            localreel_capabilities::CallRequest::new(ALICE, "media.play", "seek")
                .with_payload(serde_json::json!({"position": 42}))
                .with_provider("p-new"),
        )
        .unwrap();
    assert_eq!(outcome.provider_id, "p-new");
    assert_eq!(outcome.generation, fixture.new.generation);
    assert_eq!(outcome.capability, "media.play");
    assert_eq!(outcome.offered_version, "2.0.0");
    assert_eq!(outcome.value["tag"], "new");
    assert_eq!(outcome.value["operation"], "seek");
    assert_eq!(outcome.value["payload"]["position"], 42);
    assert_eq!(fixture.new_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.old_calls.load(Ordering::SeqCst), 0);
}
