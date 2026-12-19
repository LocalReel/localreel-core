//! J10 integration tests for the empty LocalReel host.
//!
//! These tests construct `CoreHost` with in-memory host-side examples
//! (`MemoryPolicy`, `RecordingEvents`, `MemoryResources`), never touch a real
//! library, database, socket or child process, and run the real
//! `localreel-empty-host` binary inside a fresh temporary empty directory.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use localreel_empty_host::{
    echo_plugin, echo_plugin_with, EchoService, MemoryPolicy, MemoryResources, RecordingEvents,
    ResourceCounters, ECHO_CAPABILITY,
};
use localreel_runtime::{
    Clock, CoreHost, HostEnvironment, HostError, HostEvent, HostSnapshot, InstanceHandle,
    InstanceInfo, InstanceState, Plugin, ResourceHandle, SnapshotInstance,
};

// ---------------------------------------------------------------------------
// Deterministic host fixture
// ---------------------------------------------------------------------------

struct FixedClock {
    now: AtomicI64,
}

impl FixedClock {
    fn new(now: i64) -> Self {
        Self {
            now: AtomicI64::new(now),
        }
    }

    fn set(&self, now: i64) {
        self.now.store(now, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_unix_secs(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn now_millis(&self) -> i64 {
        self.now.load(Ordering::SeqCst).saturating_mul(1000)
    }
}

struct Fixture {
    clock: Arc<FixedClock>,
    policy: Arc<MemoryPolicy>,
    events: Arc<RecordingEvents>,
    resources: Arc<MemoryResources>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            clock: Arc::new(FixedClock::new(1_700_000_000)),
            policy: Arc::new(MemoryPolicy::new()),
            events: Arc::new(RecordingEvents::new()),
            resources: Arc::new(MemoryResources::new()),
        }
    }

    fn host(&self) -> CoreHost {
        CoreHost::new(HostEnvironment::new(
            self.clock.clone(),
            self.policy.clone(),
            self.events.clone(),
            self.resources.clone(),
        ))
    }

    fn events(&self) -> Vec<HostEvent> {
        self.events.events()
    }
}

// Types used to exercise Kernway dependencies through the host wrapper.
struct DepService(&'static str);
struct DerivedService(String);

fn provider_plugin() -> Plugin {
    Plugin::new(|ctx| ctx.provide(DepService("dep")))
}

fn noop_plugin(cleanups: Option<Arc<AtomicUsize>>) -> Plugin {
    Plugin::new(move |ctx| {
        if let Some(counter) = cleanups.clone() {
            ctx.on_stop(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
        Ok(())
    })
}

fn consumer_plugin(cleanups: Option<Arc<AtomicUsize>>) -> Plugin {
    Plugin::new(move |ctx| {
        if let Some(counter) = cleanups.clone() {
            ctx.on_stop(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
        let dependency = ctx.service::<DepService>()?;
        ctx.provide(DerivedService(format!("{}-derived", dependency.0)))
    })
    .requires::<DepService>()
}

fn closed_count(events: &[HostEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, HostEvent::Closed { .. }))
        .count()
}

// ---------------------------------------------------------------------------
// J10: empty host, repeated shutdown
// ---------------------------------------------------------------------------

#[test]
fn empty_host_constructs_and_shuts_down_idempotently() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    assert!(host.is_empty());
    assert!(!host.is_closed());
    assert_eq!(host.instance("anything"), None);
    assert!(host.instances().is_empty());
    assert!(host.snapshot().instances.is_empty());

    host.shutdown();
    host.shutdown();

    assert!(host.is_closed());
    assert!(host.is_empty());
    assert_eq!(host.instance("anything"), None);
    assert!(host.instances().is_empty());
    assert!(host.snapshot().instances.is_empty());
    assert!(!host.remove("anything"));
    assert_eq!(
        host.install("blocked", echo_plugin(None)),
        Err(HostError::Closed)
    );
    assert_eq!(host.grant("alice", ECHO_CAPABILITY), Err(HostError::Closed));
    assert_eq!(
        host.revoke("alice", ECHO_CAPABILITY),
        Err(HostError::Closed)
    );
    assert_eq!(
        host.open_resource("alice", "sim.resource", "clip"),
        Err(HostError::Closed)
    );
    let handle = ResourceHandle {
        id: 1,
        generation: 1,
    };
    assert_eq!(
        host.read_resource("alice", "sim.resource", handle, 0, 1),
        Err(HostError::Closed)
    );
    assert_eq!(
        host.close_resource("alice", "sim.resource", handle),
        Err(HostError::Closed)
    );
    let snapshot = HostSnapshot {
        instances: vec![SnapshotInstance { id: "a".into() }],
    };
    assert_eq!(host.restore(&snapshot, |_| None), Err(HostError::Closed));

    let events = fixture.events();
    assert_eq!(closed_count(&events), 1);
    assert_eq!(
        events,
        vec![HostEvent::Closed {
            at_unix_secs: 1_700_000_000
        }]
    );
}

#[test]
fn shutdown_runs_cleanups_once_and_drop_is_idempotent() {
    let fixture = Fixture::new();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let mut host = fixture.host();
    let handle = host
        .install("echo", echo_plugin(Some(cleanups.clone())))
        .unwrap();

    host.shutdown();
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(closed_count(&fixture.events()), 1);
    assert!(!host.remove("echo"));
    // A held handle cannot be called once the host is closed.
    assert_eq!(
        host.call::<EchoService, String>(&handle, "alice", ECHO_CAPABILITY, |echo| {
            echo.echo("x")
        }),
        Err(HostError::Closed)
    );

    // Repeated shutdown and Drop do not re-run cleanups or re-emit Closed.
    host.shutdown();
    drop(host);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(closed_count(&fixture.events()), 1);

    // Dropping a host without an explicit shutdown still cleans up exactly once.
    let fixture2 = Fixture::new();
    let cleanups2 = Arc::new(AtomicUsize::new(0));
    let mut host2 = fixture2.host();
    let _ = host2
        .install("echo", echo_plugin(Some(cleanups2.clone())))
        .unwrap();
    drop(host2);
    assert_eq!(cleanups2.load(Ordering::SeqCst), 1);
    let events2 = fixture2.events();
    assert_eq!(closed_count(&events2), 1);
    assert_eq!(
        events2.last(),
        Some(&HostEvent::Closed {
            at_unix_secs: 1_700_000_000
        })
    );
}

// ---------------------------------------------------------------------------
// J10: install -> deny -> grant -> call -> revoke -> remove -> reinstall
// ---------------------------------------------------------------------------

#[test]
fn install_grant_call_revoke_remove_reinstall_generation_and_events() {
    let fixture = Fixture::new();
    fixture.clock.set(100);
    let mut host = fixture.host();
    let cleanups = Arc::new(AtomicUsize::new(0));

    let first = host
        .install("echo", echo_plugin(Some(cleanups.clone())))
        .unwrap();
    assert_eq!(
        first,
        InstanceHandle {
            id: "echo".into(),
            generation: 1
        }
    );
    assert_eq!(
        host.instance("echo"),
        Some(InstanceInfo {
            id: "echo".into(),
            generation: 1,
            state: InstanceState::Active
        })
    );
    assert_eq!(
        fixture.events(),
        vec![
            HostEvent::Installed {
                id: "echo".into(),
                generation: 1,
                at_unix_secs: 100
            },
            HostEvent::StateChanged {
                id: "echo".into(),
                state: InstanceState::Active,
                at_unix_secs: 100
            },
        ]
    );

    // Default deny: the called closure must not run.
    let invoked = Arc::new(AtomicUsize::new(0));
    let denied = host.call::<EchoService, String>(&first, "alice", ECHO_CAPABILITY, |echo| {
        invoked.fetch_add(1, Ordering::SeqCst);
        echo.echo("hello")
    });
    assert_eq!(
        denied,
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into()
        })
    );
    assert_eq!(invoked.load(Ordering::SeqCst), 0);

    // Grant is scoped by caller + capability and does not change plugin state.
    host.grant("alice", ECHO_CAPABILITY).unwrap();
    assert_eq!(
        host.instance("echo").map(|info| info.state),
        Some(InstanceState::Active)
    );
    assert_eq!(
        fixture.events().last(),
        Some(&HostEvent::CapabilityGranted {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into(),
            at_unix_secs: 100
        })
    );
    assert_eq!(
        host.call::<EchoService, String>(&first, "alice", ECHO_CAPABILITY, |echo| {
            invoked.fetch_add(1, Ordering::SeqCst);
            echo.echo("hello")
        }),
        Ok("echo:hello".to_string())
    );
    assert_eq!(invoked.load(Ordering::SeqCst), 1);
    assert_eq!(
        host.call::<EchoService, String>(&first, "bob", ECHO_CAPABILITY, |echo| {
            echo.echo("hello")
        }),
        Err(HostError::PermissionDenied {
            caller: "bob".into(),
            capability: ECHO_CAPABILITY.into()
        })
    );
    assert_eq!(
        host.call::<EchoService, String>(&first, "alice", "sim.other", |echo| {
            echo.echo("hello")
        }),
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: "sim.other".into()
        })
    );
    // Authorized call on an Active instance but with a service type nobody provides.
    assert_eq!(
        host.call::<String, String>(&first, "alice", ECHO_CAPABILITY, |value: &String| {
            value.clone()
        }),
        Err(HostError::Unavailable(ECHO_CAPABILITY.to_string()))
    );

    // Revocation is effective on the next access; the plugin stays Active.
    host.revoke("alice", ECHO_CAPABILITY).unwrap();
    assert_eq!(
        fixture.events().last(),
        Some(&HostEvent::CapabilityRevoked {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into(),
            at_unix_secs: 100
        })
    );
    assert_eq!(
        host.call::<EchoService, String>(&first, "alice", ECHO_CAPABILITY, |echo| {
            echo.echo("x")
        }),
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into()
        })
    );
    assert_eq!(
        host.instance("echo").map(|info| info.state),
        Some(InstanceState::Active)
    );

    // Remove runs the cleanup once and forgets the instance.
    fixture.clock.set(200);
    assert!(host.remove("echo"));
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.events().last(),
        Some(&HostEvent::Removed {
            id: "echo".into(),
            at_unix_secs: 200
        })
    );
    assert_eq!(host.instance("echo"), None);
    assert!(!host.remove("echo"));
    assert_eq!(
        host.call::<EchoService, String>(&first, "alice", ECHO_CAPABILITY, |echo| {
            echo.echo("x")
        }),
        Err(HostError::UnknownInstance("echo".into()))
    );

    // Reinstall allocates the next generation and makes the old handle stale.
    fixture.clock.set(300);
    let second = host
        .install("echo", echo_plugin(Some(cleanups.clone())))
        .unwrap();
    assert_eq!(
        second,
        InstanceHandle {
            id: "echo".into(),
            generation: 2
        }
    );
    assert_eq!(
        host.instances(),
        vec![InstanceInfo {
            id: "echo".into(),
            generation: 2,
            state: InstanceState::Active
        }]
    );
    assert_eq!(
        host.call::<EchoService, String>(&first, "alice", ECHO_CAPABILITY, |echo| {
            echo.echo("x")
        }),
        Err(HostError::StaleHandle {
            id: "echo".into(),
            expected: 2,
            actual: 1
        })
    );

    // Duplicate install while an instance with that id exists is rejected
    // without starting another plugin or emitting events.
    let before_duplicate = fixture.events().len();
    assert_eq!(
        host.install("echo", echo_plugin(Some(cleanups.clone()))),
        Err(HostError::DuplicateInstance("echo".into()))
    );
    assert_eq!(fixture.events().len(), before_duplicate);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);

    host.grant("alice", ECHO_CAPABILITY).unwrap();
    assert_eq!(
        host.call::<EchoService, String>(&second, "alice", ECHO_CAPABILITY, |echo| {
            echo.echo("again")
        }),
        Ok("echo:again".to_string())
    );

    fixture.clock.set(400);
    assert!(host.remove("echo"));
    assert_eq!(cleanups.load(Ordering::SeqCst), 2);

    let expected_events = vec![
        HostEvent::Installed {
            id: "echo".into(),
            generation: 1,
            at_unix_secs: 100,
        },
        HostEvent::StateChanged {
            id: "echo".into(),
            state: InstanceState::Active,
            at_unix_secs: 100,
        },
        HostEvent::CapabilityGranted {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into(),
            at_unix_secs: 100,
        },
        HostEvent::CapabilityRevoked {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into(),
            at_unix_secs: 100,
        },
        HostEvent::Removed {
            id: "echo".into(),
            at_unix_secs: 200,
        },
        HostEvent::Installed {
            id: "echo".into(),
            generation: 2,
            at_unix_secs: 300,
        },
        HostEvent::StateChanged {
            id: "echo".into(),
            state: InstanceState::Active,
            at_unix_secs: 300,
        },
        HostEvent::CapabilityGranted {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into(),
            at_unix_secs: 300,
        },
        HostEvent::Removed {
            id: "echo".into(),
            at_unix_secs: 400,
        },
    ];
    assert_eq!(fixture.events(), expected_events);
}

#[test]
fn custom_echo_prefix_is_visible_through_call() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    let handle = host
        .install("custom", echo_plugin_with("> ", None))
        .unwrap();
    host.grant("alice", ECHO_CAPABILITY).unwrap();
    assert_eq!(
        host.call::<EchoService, String>(&handle, "alice", ECHO_CAPABILITY, |echo| {
            echo.echo("hi")
        }),
        Ok("> hi".to_string())
    );
}

// ---------------------------------------------------------------------------
// J10: dependencies Pending -> Active -> Pending
// ---------------------------------------------------------------------------

#[test]
fn dependency_waits_then_activates_and_deactivates_with_the_provider() {
    let fixture = Fixture::new();
    fixture.clock.set(10);
    let mut host = fixture.host();
    let consumer_cleanups = Arc::new(AtomicUsize::new(0));

    // Consumer first: waits for DepService.
    let consumer = host
        .install("consumer", consumer_plugin(Some(consumer_cleanups.clone())))
        .unwrap();
    let missing = vec![std::any::type_name::<DepService>().to_string()];
    assert_eq!(
        host.instance("consumer"),
        Some(InstanceInfo {
            id: "consumer".into(),
            generation: 1,
            state: InstanceState::Pending(missing.clone())
        })
    );
    assert_eq!(
        fixture.events(),
        vec![
            HostEvent::Installed {
                id: "consumer".into(),
                generation: 1,
                at_unix_secs: 10
            },
            HostEvent::StateChanged {
                id: "consumer".into(),
                state: InstanceState::Pending(missing.clone()),
                at_unix_secs: 10
            },
        ]
    );

    // A Pending instance is unavailable even when the caller is authorized.
    host.grant("alice", "svc.derived").unwrap();
    assert_eq!(
        host.call::<DerivedService, String>(&consumer, "alice", "svc.derived", |service| {
            service.0.clone()
        }),
        Err(HostError::Unavailable("consumer".into()))
    );

    // The provider arrives; both become Active and the dependent is activated.
    fixture.clock.set(20);
    let before_provider = fixture.events().len();
    let provider = host.install("provider", provider_plugin()).unwrap();
    assert_eq!(
        provider,
        InstanceHandle {
            id: "provider".into(),
            generation: 2
        }
    );
    assert_eq!(
        host.instance("provider").map(|info| info.state),
        Some(InstanceState::Active)
    );
    assert_eq!(
        host.instance("consumer").map(|info| info.state),
        Some(InstanceState::Active)
    );
    assert_eq!(
        host.instances()
            .iter()
            .map(|info| info.id.as_str())
            .collect::<Vec<_>>(),
        vec!["consumer", "provider"]
    );
    let new_events = fixture.events()[before_provider..].to_vec();
    assert!(matches!(
        new_events.first(),
        Some(HostEvent::Installed { id, generation: 2, .. }) if id.as_str() == "provider"
    ));
    assert!(new_events.contains(&HostEvent::StateChanged {
        id: "provider".into(),
        state: InstanceState::Active,
        at_unix_secs: 20,
    }));
    assert!(new_events.contains(&HostEvent::StateChanged {
        id: "consumer".into(),
        state: InstanceState::Active,
        at_unix_secs: 20,
    }));
    assert_eq!(
        host.call::<DerivedService, String>(&consumer, "alice", "svc.derived", |service| {
            service.0.clone()
        }),
        Ok("dep-derived".to_string())
    );

    // Removing the provider stops the consumer and runs its cleanup once.
    fixture.clock.set(30);
    assert!(host.remove("provider"));
    assert_eq!(consumer_cleanups.load(Ordering::SeqCst), 1);
    let after_remove = fixture.events();
    assert!(after_remove.contains(&HostEvent::Removed {
        id: "provider".into(),
        at_unix_secs: 30,
    }));
    assert!(after_remove.contains(&HostEvent::StateChanged {
        id: "consumer".into(),
        state: InstanceState::Pending(missing.clone()),
        at_unix_secs: 30,
    }));
    assert_eq!(
        host.instance("consumer").map(|info| info.state),
        Some(InstanceState::Pending(missing.clone()))
    );
    assert_eq!(host.instance("provider"), None);
    assert_eq!(
        host.instances()
            .iter()
            .map(|info| info.id.as_str())
            .collect::<Vec<_>>(),
        vec!["consumer"]
    );
    assert_eq!(
        host.call::<DerivedService, String>(&consumer, "alice", "svc.derived", |service| {
            service.0.clone()
        }),
        Err(HostError::Unavailable("consumer".into()))
    );

    // Reinstalling the provider activates the consumer again; a second removal
    // runs the consumer cleanup a second time.
    fixture.clock.set(40);
    let reinstalled_provider = host.install("provider", provider_plugin()).unwrap();
    assert_eq!(
        reinstalled_provider,
        InstanceHandle {
            id: "provider".into(),
            generation: 3
        }
    );
    assert_eq!(
        host.instance("consumer").map(|info| info.state),
        Some(InstanceState::Active)
    );
    assert_eq!(
        host.call::<DerivedService, String>(&consumer, "alice", "svc.derived", |service| {
            service.0.clone()
        }),
        Ok("dep-derived".to_string())
    );
    fixture.clock.set(50);
    assert!(host.remove("provider"));
    assert_eq!(consumer_cleanups.load(Ordering::SeqCst), 2);
    assert_eq!(
        host.instance("consumer").map(|info| info.state),
        Some(InstanceState::Pending(missing))
    );
}

#[test]
fn failed_activation_is_reported_rolled_back_and_removable() {
    let fixture = Fixture::new();
    fixture.clock.set(5);
    let mut host = fixture.host();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let cleanups_for_plugin = cleanups.clone();
    let plugin = Plugin::new(move |ctx| -> Result<(), String> {
        let counter = cleanups_for_plugin.clone();
        ctx.on_stop(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        Err("boom".to_string())
    });
    let handle = host.install("failing", plugin).unwrap();
    assert_eq!(
        host.instance("failing"),
        Some(InstanceInfo {
            id: "failing".into(),
            generation: 1,
            state: InstanceState::Failed("boom".into())
        })
    );
    // Kernway rolls back a failed activation immediately, running cleanups once.
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.events(),
        vec![
            HostEvent::Installed {
                id: "failing".into(),
                generation: 1,
                at_unix_secs: 5
            },
            HostEvent::StateChanged {
                id: "failing".into(),
                state: InstanceState::Failed("boom".into()),
                at_unix_secs: 5
            },
        ]
    );

    host.grant("alice", "svc.failing").unwrap();
    assert_eq!(
        host.call::<String, String>(&handle, "alice", "svc.failing", |value: &String| {
            value.clone()
        }),
        Err(HostError::Unavailable("failing".into()))
    );
    assert!(host.remove("failing"));
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert!(host.is_empty());
    assert_eq!(
        fixture.events().last(),
        Some(&HostEvent::Removed {
            id: "failing".into(),
            at_unix_secs: 5
        })
    );
}

// ---------------------------------------------------------------------------
// J10: snapshot / restore
// ---------------------------------------------------------------------------

#[test]
fn snapshot_and_restore_report_restored_missing_failed_and_keep_existing() {
    let fixture = Fixture::new();
    fixture.clock.set(100);
    let mut host = fixture.host();
    host.install("beta", echo_plugin(None)).unwrap();
    host.install("alpha", echo_plugin(None)).unwrap();

    let snapshot = host.snapshot();
    assert_eq!(
        snapshot,
        HostSnapshot {
            instances: vec![
                SnapshotInstance { id: "alpha".into() },
                SnapshotInstance { id: "beta".into() },
            ]
        }
    );
    assert_eq!(
        snapshot
            .instances
            .iter()
            .map(|instance| instance.id.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );

    // Restore into another host that already has "existing".
    let target_fixture = Fixture::new();
    target_fixture.clock.set(200);
    let mut target = target_fixture.host();
    let existing_cleanups = Arc::new(AtomicUsize::new(0));
    target
        .install("existing", noop_plugin(Some(existing_cleanups.clone())))
        .unwrap();
    let before_restore = target_fixture.events().len();

    let restore_snapshot = HostSnapshot {
        instances: vec![
            SnapshotInstance { id: "alpha".into() },
            SnapshotInstance {
                id: "existing".into(),
            },
            SnapshotInstance {
                id: "failing".into(),
            },
            SnapshotInstance {
                id: "missing".into(),
            },
            SnapshotInstance {
                id: "pending".into(),
            },
        ],
    };
    let report = target
        .restore(&restore_snapshot, |id| match id {
            "alpha" => Some(echo_plugin(None)),
            "existing" => Some(noop_plugin(None)),
            "failing" => Some(Plugin::new(|_ctx| -> Result<(), String> {
                Err("boom".to_string())
            })),
            "pending" => Some(consumer_plugin(None)),
            _ => None,
        })
        .unwrap();

    let mut restored = report.restored.clone();
    restored.sort();
    assert_eq!(
        restored,
        vec![
            "alpha".to_string(),
            "failing".to_string(),
            "pending".to_string()
        ]
    );
    assert_eq!(report.missing, vec!["missing".to_string()]);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "existing");
    assert!(!report.failed[0].1.is_empty());

    let missing_dep = vec![std::any::type_name::<DepService>().to_string()];
    assert_eq!(
        target.instance("alpha").map(|info| info.state),
        Some(InstanceState::Active)
    );
    assert_eq!(
        target.instance("existing").map(|info| info.state),
        Some(InstanceState::Active)
    );
    assert_eq!(
        target.instance("failing").map(|info| info.state),
        Some(InstanceState::Failed("boom".into()))
    );
    assert_eq!(
        target.instance("pending").map(|info| info.state),
        Some(InstanceState::Pending(missing_dep))
    );
    assert_eq!(target.instance("missing"), None);
    // Generations are host-wide: existing=1, alpha=2, failing=3, pending=4.
    assert_eq!(
        target.instance("existing").map(|info| info.generation),
        Some(1)
    );
    assert_eq!(
        target.instance("alpha").map(|info| info.generation),
        Some(2)
    );
    assert_eq!(
        target.instance("failing").map(|info| info.generation),
        Some(3)
    );
    assert_eq!(
        target.instance("pending").map(|info| info.generation),
        Some(4)
    );
    assert_eq!(
        target
            .instances()
            .iter()
            .map(|instance| instance.id.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "existing", "failing", "pending"]
    );
    assert_eq!(
        target
            .snapshot()
            .instances
            .iter()
            .map(|instance| instance.id.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "existing", "failing", "pending"]
    );
    // The pre-existing instance was not stopped or replaced.
    assert_eq!(existing_cleanups.load(Ordering::SeqCst), 0);

    let new_events = target_fixture.events()[before_restore..].to_vec();
    for (id, generation) in [("alpha", 2u64), ("failing", 3u64), ("pending", 4u64)] {
        assert!(
            new_events.iter().any(|event| matches!(
                event,
                HostEvent::Installed {
                    id: installed,
                    generation: installed_generation,
                    ..
                } if installed.as_str() == id && *installed_generation == generation
            )),
            "missing Installed event for {id}: {new_events:?}"
        );
    }
    assert!(!new_events.iter().any(|event| matches!(
        event,
        HostEvent::Installed { id, .. } if id.as_str() == "existing"
    )));
    assert!(!new_events.iter().any(|event| matches!(
        event,
        HostEvent::StateChanged { id, .. } if id.as_str() == "existing"
    )));

    // Restoring a snapshot into an empty host with no recipe only reports
    // missing ids and leaves the host empty.
    let empty_fixture = Fixture::new();
    let mut empty = empty_fixture.host();
    let report2 = empty.restore(&restore_snapshot, |_| None).unwrap();
    assert!(report2.restored.is_empty());
    assert!(report2.failed.is_empty());
    let mut missing2 = report2.missing.clone();
    missing2.sort();
    assert_eq!(
        missing2,
        vec![
            "alpha".to_string(),
            "existing".to_string(),
            "failing".to_string(),
            "missing".to_string(),
            "pending".to_string()
        ]
    );
    assert!(empty.is_empty());
    assert!(empty_fixture.events().is_empty());

    // A round-trip snapshot of the target restores the same instance ids.
    let round_trip = target.snapshot();
    let round_fixture = Fixture::new();
    let mut round = round_fixture.host();
    let round_report = round
        .restore(&round_trip, |id| match id {
            "alpha" => Some(echo_plugin(None)),
            "existing" => Some(noop_plugin(None)),
            "failing" => Some(Plugin::new(|_ctx| -> Result<(), String> {
                Err("boom".to_string())
            })),
            "pending" => Some(consumer_plugin(None)),
            _ => None,
        })
        .unwrap();
    let mut round_restored = round_report.restored.clone();
    round_restored.sort();
    assert_eq!(
        round_restored,
        vec![
            "alpha".to_string(),
            "existing".to_string(),
            "failing".to_string(),
            "pending".to_string()
        ]
    );
    assert!(round_report.missing.is_empty());
    assert!(round_report.failed.is_empty());
}

// ---------------------------------------------------------------------------
// J10: resources authorization and bounds
// ---------------------------------------------------------------------------

#[test]
fn resource_access_requires_authorization_and_checks_ranges_and_handles() {
    let fixture = Fixture::new();
    fixture.resources.insert("clip", b"0123456789".to_vec());
    let host = fixture.host();
    let capability = "sim.resource";

    // Default deny: the provider is never called.
    assert_eq!(
        host.open_resource("alice", capability, "clip"),
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: capability.into()
        })
    );
    assert_eq!(fixture.resources.counters(), ResourceCounters::default());

    host.grant("alice", capability).unwrap();
    let handle = host.open_resource("alice", capability, "clip").unwrap();
    assert_eq!(
        host.read_resource("alice", capability, handle, 0, 4),
        Ok(b"0123".to_vec())
    );
    assert_eq!(
        host.read_resource("alice", capability, handle, 4, 6),
        Ok(b"456789".to_vec())
    );
    assert_eq!(
        host.read_resource("alice", capability, handle, 10, 0),
        Ok(Vec::new())
    );
    assert_eq!(
        host.read_resource("alice", capability, handle, 8, 5),
        Err(HostError::RangeOutOfBounds {
            offset: 8,
            len: 5,
            size: 10
        })
    );
    assert_eq!(
        host.read_resource("alice", capability, handle, u64::MAX, 2),
        Err(HostError::RangeOutOfBounds {
            offset: u64::MAX,
            len: 2,
            size: 10
        })
    );
    assert_eq!(
        host.read_resource("alice", capability, handle, 11, 0),
        Err(HostError::RangeOutOfBounds {
            offset: 11,
            len: 0,
            size: 10
        })
    );
    // Authorized access to an unknown name reaches the provider and reports it.
    assert_eq!(
        host.open_resource("alice", capability, "missing"),
        Err(HostError::UnknownResource("missing".into()))
    );
    // Wrong capability is denied before the provider is touched.
    assert_eq!(
        host.read_resource("alice", ECHO_CAPABILITY, handle, 0, 1),
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: ECHO_CAPABILITY.into()
        })
    );
    assert_eq!(
        fixture.resources.counters(),
        ResourceCounters {
            opens: 2,
            reads: 6,
            closes: 0
        }
    );

    // Revoking the capability blocks the next open/read/close without calling
    // the provider.
    host.revoke("alice", capability).unwrap();
    assert_eq!(
        host.open_resource("alice", capability, "clip"),
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: capability.into()
        })
    );
    assert_eq!(
        host.read_resource("alice", capability, handle, 0, 1),
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: capability.into()
        })
    );
    assert_eq!(
        host.close_resource("alice", capability, handle),
        Err(HostError::PermissionDenied {
            caller: "alice".into(),
            capability: capability.into()
        })
    );
    assert_eq!(
        fixture.resources.counters(),
        ResourceCounters {
            opens: 2,
            reads: 6,
            closes: 0
        }
    );

    // Re-grant: closing works once, then the handle is stale.
    host.grant("alice", capability).unwrap();
    assert_eq!(host.close_resource("alice", capability, handle), Ok(true));
    assert_eq!(
        host.read_resource("alice", capability, handle, 0, 1),
        Err(HostError::StaleResourceHandle)
    );
    assert_eq!(host.close_resource("alice", capability, handle), Ok(false));

    let forged = ResourceHandle {
        id: handle.id,
        generation: handle.generation.wrapping_add(1),
    };
    assert_eq!(
        host.read_resource("alice", capability, forged, 0, 1),
        Err(HostError::StaleResourceHandle)
    );
    assert_eq!(host.close_resource("alice", capability, forged), Ok(false));
    let unknown = ResourceHandle {
        id: 9_999_999,
        generation: 1,
    };
    assert_eq!(
        host.read_resource("alice", capability, unknown, 0, 1),
        Err(HostError::StaleResourceHandle)
    );
    assert_eq!(host.close_resource("alice", capability, unknown), Ok(false));
    assert_eq!(
        fixture.resources.counters(),
        ResourceCounters {
            opens: 2,
            reads: 9,
            closes: 4
        }
    );
    assert_eq!(fixture.resources.open_handle_count(), 0);
}

// ---------------------------------------------------------------------------
// J10: the real binary in a temporary empty directory
// ---------------------------------------------------------------------------

fn run_binary(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_localreel-empty-host"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn localreel-empty-host")
}

fn entries(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .expect("read temporary directory")
        .count()
}

#[test]
fn real_binary_runs_in_empty_directory_without_writing_files() {
    let cases: &[(&[&str], &str)] = &[
        (&[], "empty host"),
        (&["--demo"], "demo: PASS"),
        (&["--help"], "USAGE"),
    ];
    for (args, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(entries(dir.path()), 0, "temp dir not empty before run");
        let output = run_binary(dir.path(), args);
        assert!(
            output.status.success(),
            "args={args:?} status={:?} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(expected), "args={args:?} stdout={stdout}");
        assert!(
            output.stderr.is_empty(),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(entries(dir.path()), 0, "args={args:?} left files behind");
    }

    // Default mode prints the empty-host result; demo prints its key steps.
    let dir = tempfile::tempdir().unwrap();
    let empty = run_binary(dir.path(), &[]);
    let empty_stdout = String::from_utf8_lossy(&empty.stdout);
    assert!(empty_stdout.contains("instances=0"));
    assert!(empty_stdout.contains("closed_events=1"));
    assert_eq!(entries(dir.path()), 0);

    let dir = tempfile::tempdir().unwrap();
    let demo = run_binary(dir.path(), &["--demo"]);
    let demo_stdout = String::from_utf8_lossy(&demo.stdout);
    for expected in [
        "default deny ok",
        "granted call ok: echo:hello",
        "revoked call denied",
        "cleanup=1",
        "closed_events=1",
    ] {
        assert!(
            demo_stdout.contains(expected),
            "missing {expected:?} in demo stdout: {demo_stdout}"
        );
    }
    assert_eq!(entries(dir.path()), 0);

    // Unknown arguments go to stderr and exit with code 2, without writing.
    let dir = tempfile::tempdir().unwrap();
    let unknown = run_binary(dir.path(), &["--bogus"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("unknown argument"),
        "stderr={}",
        String::from_utf8_lossy(&unknown.stderr)
    );
    assert_eq!(entries(dir.path()), 0);
}
