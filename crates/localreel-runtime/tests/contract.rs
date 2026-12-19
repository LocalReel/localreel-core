//! Public contract tests for `localreel-runtime` (T14/14a).
//!
//! These tests use only the public API and injected test doubles; no files,
//! sockets, threads, tool processes or databases are created.

use std::any::type_name;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use localreel_runtime::{
    AuthorizationPolicy, Clock, CoreHost, EventSink, HostEnvironment, HostError, HostEvent,
    HostSnapshot, InstanceHandle, InstanceInfo, InstanceState, Plugin, ResourceHandle,
    ResourceProvider, RestoreReport, SnapshotInstance, State, SystemClock,
};

const NOW: i64 = 1_700_000_000;
const CALLER: &str = "alice";
const CAP_ECHO: &str = "sim.echo";
const CAP_READ: &str = "sim.resource.read";

// ------------------------------------------------------------------ clock --

struct FixedClock {
    secs: i64,
    millis: i64,
}

impl FixedClock {
    fn new(secs: i64) -> Self {
        Self {
            secs,
            millis: secs * 1_000,
        }
    }
}

impl Clock for FixedClock {
    fn now_unix_secs(&self) -> i64 {
        self.secs
    }

    fn now_millis(&self) -> i64 {
        self.millis
    }
}

// ----------------------------------------------------------------- policy --

#[derive(Default)]
struct TestPolicy {
    callers: Mutex<HashSet<String>>,
    grants: Mutex<HashSet<(String, String)>>,
    checks: Mutex<Vec<(String, String)>>,
    grant_calls: Mutex<Vec<(String, String)>>,
    revoke_calls: Mutex<Vec<(String, String)>>,
    fail_check: Mutex<Option<HostError>>,
    fail_grant: Mutex<Option<HostError>>,
    fail_revoke: Mutex<Option<HostError>>,
}

impl TestPolicy {
    fn new() -> Self {
        Self::default()
    }

    fn allow_caller(&self, caller: &str) {
        self.callers.lock().unwrap().insert(caller.to_string());
    }

    fn set_fail_check(&self, error: Option<HostError>) {
        *self.fail_check.lock().unwrap() = error;
    }

    fn set_fail_grant(&self, error: Option<HostError>) {
        *self.fail_grant.lock().unwrap() = error;
    }

    fn set_fail_revoke(&self, error: Option<HostError>) {
        *self.fail_revoke.lock().unwrap() = error;
    }

    fn checks(&self) -> Vec<(String, String)> {
        self.checks.lock().unwrap().clone()
    }

    fn grant_calls(&self) -> Vec<(String, String)> {
        self.grant_calls.lock().unwrap().clone()
    }

    fn revoke_calls(&self) -> Vec<(String, String)> {
        self.revoke_calls.lock().unwrap().clone()
    }
}

impl AuthorizationPolicy for TestPolicy {
    fn check(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.checks
            .lock()
            .unwrap()
            .push((caller.to_string(), capability.to_string()));
        if let Some(error) = self.fail_check.lock().unwrap().clone() {
            return Err(error);
        }
        let caller_ok = self.callers.lock().unwrap().contains(caller);
        let grant_ok = self
            .grants
            .lock()
            .unwrap()
            .contains(&(caller.to_string(), capability.to_string()));
        if caller_ok && grant_ok {
            Ok(())
        } else {
            Err(HostError::PermissionDenied {
                caller: caller.to_string(),
                capability: capability.to_string(),
            })
        }
    }

    fn grant(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.grant_calls
            .lock()
            .unwrap()
            .push((caller.to_string(), capability.to_string()));
        if let Some(error) = self.fail_grant.lock().unwrap().clone() {
            return Err(error);
        }
        self.callers.lock().unwrap().insert(caller.to_string());
        self.grants
            .lock()
            .unwrap()
            .insert((caller.to_string(), capability.to_string()));
        Ok(())
    }

    fn revoke(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.revoke_calls
            .lock()
            .unwrap()
            .push((caller.to_string(), capability.to_string()));
        if let Some(error) = self.fail_revoke.lock().unwrap().clone() {
            return Err(error);
        }
        self.grants
            .lock()
            .unwrap()
            .remove(&(caller.to_string(), capability.to_string()));
        Ok(())
    }
}

// ----------------------------------------------------------------- events --

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<HostEvent>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self::default()
    }

    fn events(&self) -> Vec<HostEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for RecordingSink {
    fn emit(&self, event: HostEvent) {
        self.events.lock().unwrap().push(event);
    }
}

fn event_time(event: &HostEvent) -> i64 {
    match event {
        HostEvent::Installed { at_unix_secs, .. }
        | HostEvent::StateChanged { at_unix_secs, .. }
        | HostEvent::Removed { at_unix_secs, .. }
        | HostEvent::CapabilityGranted { at_unix_secs, .. }
        | HostEvent::CapabilityRevoked { at_unix_secs, .. }
        | HostEvent::Closed { at_unix_secs } => *at_unix_secs,
    }
}

// -------------------------------------------------------------- resources --

struct TestResources {
    next_id: Mutex<u64>,
    open: Mutex<HashMap<u64, (u32, Vec<u8>)>>,
    named: Mutex<HashMap<String, Vec<u8>>>,
    calls: Mutex<Vec<String>>,
}

impl TestResources {
    fn new() -> Self {
        Self {
            next_id: Mutex::new(1),
            open: Mutex::new(HashMap::new()),
            named: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn add(&self, name: &str, bytes: &[u8]) {
        self.named
            .lock()
            .unwrap()
            .insert(name.to_string(), bytes.to_vec());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ResourceProvider for TestResources {
    fn open(&self, name: &str) -> Result<ResourceHandle, HostError> {
        self.calls.lock().unwrap().push(format!("open:{name}"));
        let bytes = self
            .named
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| HostError::UnknownResource(name.to_string()))?;
        let mut next = self.next_id.lock().unwrap();
        let id = *next;
        *next += 1;
        let generation = 1;
        self.open.lock().unwrap().insert(id, (generation, bytes));
        Ok(ResourceHandle { id, generation })
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("read:{}:{offset}:{len}", handle.id));
        let open = self.open.lock().unwrap();
        let (generation, bytes) = open.get(&handle.id).ok_or(HostError::StaleResourceHandle)?;
        if *generation != handle.generation {
            return Err(HostError::StaleResourceHandle);
        }
        let size = bytes.len() as u64;
        let end =
            offset
                .checked_add(len)
                .ok_or(HostError::RangeOutOfBounds { offset, len, size })?;
        if end > size {
            return Err(HostError::RangeOutOfBounds { offset, len, size });
        }
        Ok(bytes[offset as usize..end as usize].to_vec())
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push(format!("close:{}", handle.id));
        let matches = self
            .open
            .lock()
            .unwrap()
            .get(&handle.id)
            .is_some_and(|(generation, _)| *generation == handle.generation);
        if matches {
            self.open.lock().unwrap().remove(&handle.id);
            true
        } else {
            false
        }
    }
}

/// Provider that always returns one chosen host error, to verify pass-through.
struct FailResources {
    error: HostError,
}

impl ResourceProvider for FailResources {
    fn open(&self, _name: &str) -> Result<ResourceHandle, HostError> {
        Err(self.error.clone())
    }

    fn read_at(
        &self,
        _handle: ResourceHandle,
        _offset: u64,
        _len: u64,
    ) -> Result<Vec<u8>, HostError> {
        Err(self.error.clone())
    }

    fn close(&self, _handle: ResourceHandle) -> bool {
        false
    }
}

// ---------------------------------------------------------------- plugins --

struct Base(u8);

trait Echo {
    fn echo(&self, input: &str) -> String;
}

struct BaseEcho {
    base: u8,
}

impl Echo for BaseEcho {
    fn echo(&self, input: &str) -> String {
        format!("{}:{input}", self.base)
    }
}

fn base_plugin(value: u8, cleanup: Option<Arc<AtomicU32>>) -> Plugin {
    Plugin::new(move |ctx| {
        if let Some(counter) = cleanup.clone() {
            ctx.on_stop(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
        ctx.provide(Base(value))
    })
}

fn echo_plugin(cleanup: Option<Arc<AtomicU32>>) -> Plugin {
    Plugin::new(move |ctx| {
        let base = ctx.service::<Base>()?.0;
        if let Some(counter) = cleanup.clone() {
            ctx.on_stop(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
        let service: Arc<dyn Echo> = Arc::new(BaseEcho { base });
        ctx.provide(service)
    })
    .requires::<Base>()
}

/// A consumer that provides no service of its own; useful to observe pending
/// activation/stop ordering without colliding with Kernway's one-provider-per-
/// type rule.
fn waiter_plugin(cleanup: Option<Arc<AtomicU32>>) -> Plugin {
    Plugin::new(move |ctx| {
        if let Some(counter) = cleanup.clone() {
            ctx.on_stop(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
        let _ = ctx.service::<Base>()?;
        Ok(())
    })
    .requires::<Base>()
}

fn failed_plugin(cleanup: Option<Arc<AtomicU32>>) -> Plugin {
    Plugin::new(move |ctx| {
        if let Some(counter) = cleanup.clone() {
            ctx.on_stop(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
        ctx.provide(Base(1))?;
        Err("boom".into())
    })
}

struct Never;

fn make_host_with_clock(
    secs: i64,
) -> (
    CoreHost,
    Arc<TestPolicy>,
    Arc<RecordingSink>,
    Arc<TestResources>,
) {
    let policy = Arc::new(TestPolicy::new());
    let sink = Arc::new(RecordingSink::new());
    let resources = Arc::new(TestResources::new());
    let env = HostEnvironment::new(
        Arc::new(FixedClock::new(secs)),
        policy.clone(),
        sink.clone(),
        resources.clone(),
    );
    (CoreHost::new(env), policy, sink, resources)
}

fn make_host() -> (
    CoreHost,
    Arc<TestPolicy>,
    Arc<RecordingSink>,
    Arc<TestResources>,
) {
    make_host_with_clock(NOW)
}

fn pending_base() -> InstanceState {
    InstanceState::Pending(vec![type_name::<Base>().to_string()])
}

// ------------------------------------------------------------------ tests --

#[test]
fn kernway_types_are_reexported_and_system_clock_works() {
    // 14b must be able to build recipes through localreel-runtime alone.
    let _: State = State::Active;
    let _: Option<Plugin> = None;

    let fixed = FixedClock::new(42);
    assert_eq!(fixed.now_unix_secs(), 42);
    assert_eq!(fixed.now_millis(), 42_000);

    let system = SystemClock;
    let secs = system.now_unix_secs();
    let millis = system.now_millis();
    assert!(secs > 1_700_000_000, "unexpected SystemClock secs: {secs}");
    assert!(
        millis > 1_700_000_000_000,
        "unexpected SystemClock millis: {millis}"
    );
    let _ = SystemClock::new();
}

#[test]
fn new_host_is_empty_and_has_no_side_effects() {
    let policy = Arc::new(TestPolicy::new());
    let sink = Arc::new(RecordingSink::new());
    let resources = Arc::new(TestResources::new());
    // Literal construction documents that the environment fields are public.
    let env = HostEnvironment {
        clock: Arc::new(FixedClock::new(NOW)),
        policy: policy.clone(),
        events: sink.clone(),
        resources: resources.clone(),
    };
    let host = CoreHost::new(env);

    assert!(!host.is_closed());
    assert!(host.is_empty());
    assert_eq!(host.instance("anything"), None);
    assert!(host.instances().is_empty());
    assert_eq!(host.snapshot(), HostSnapshot::default());
    assert!(sink.events().is_empty());
    assert!(policy.checks().is_empty());
    assert!(policy.grant_calls().is_empty());
    assert!(policy.revoke_calls().is_empty());
    assert!(resources.calls().is_empty());
}

#[test]
fn install_assigns_generations_and_instances_are_sorted() {
    let (mut host, _policy, sink, _resources) = make_host();
    let handle_b = host.install("b", base_plugin(1, None)).unwrap();
    assert_eq!(
        handle_b,
        InstanceHandle {
            id: "b".to_string(),
            generation: 1
        }
    );
    let handle_a = host.install("a", waiter_plugin(None)).unwrap();
    assert_eq!(
        handle_a,
        InstanceHandle {
            id: "a".to_string(),
            generation: 2
        }
    );

    assert!(!host.is_empty());
    assert_eq!(
        host.instances(),
        vec![
            InstanceInfo {
                id: "a".to_string(),
                generation: 2,
                state: InstanceState::Active
            },
            InstanceInfo {
                id: "b".to_string(),
                generation: 1,
                state: InstanceState::Active
            },
        ]
    );
    assert_eq!(
        host.instance("a"),
        Some(InstanceInfo {
            id: "a".to_string(),
            generation: 2,
            state: InstanceState::Active
        })
    );

    let events = sink.events();
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[0],
        HostEvent::Installed {
            id: "b".to_string(),
            generation: 1,
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[1],
        HostEvent::StateChanged {
            id: "b".to_string(),
            state: InstanceState::Active,
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[2],
        HostEvent::Installed {
            id: "a".to_string(),
            generation: 2,
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[3],
        HostEvent::StateChanged {
            id: "a".to_string(),
            state: InstanceState::Active,
            at_unix_secs: NOW
        }
    );
}

#[test]
fn remove_unknown_instance_returns_false_without_events() {
    let (mut host, _policy, sink, _resources) = make_host();
    assert!(!host.remove("missing"));
    assert!(sink.events().is_empty());
    assert!(host.is_empty());
}

#[test]
fn duplicate_and_kernway_rejected_installs_do_not_consume_generation() {
    let (mut host, _policy, sink, _resources) = make_host();
    let first = host.install("a", base_plugin(1, None)).unwrap();
    assert_eq!(first.generation, 1);

    let duplicate = host.install("a", base_plugin(2, None)).unwrap_err();
    assert_eq!(duplicate, HostError::DuplicateInstance("a".to_string()));

    let rejected = host.install("", base_plugin(3, None)).unwrap_err();
    assert!(matches!(rejected, HostError::Kernway(_)), "{rejected:?}");
    assert!(host.instance("").is_none());

    let second = host.install("b", waiter_plugin(None)).unwrap();
    assert_eq!(second.generation, 2, "failed installs must not consume ids");
    assert_eq!(host.instance("a").unwrap().state, InstanceState::Active);
    assert_eq!(host.instance("a").unwrap().generation, 1);
    assert_eq!(host.instance("b").unwrap().state, InstanceState::Active);

    let events = sink.events();
    assert_eq!(events.len(), 4);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, HostEvent::Installed { .. }))
            .count(),
        2
    );
}

#[test]
fn pending_consumer_activates_after_provider_with_deterministic_events() {
    let (mut host, _policy, sink, _resources) = make_host();

    let echo = host.install("echo", echo_plugin(None)).unwrap();
    assert_eq!(echo.generation, 1);
    assert_eq!(
        host.instance("echo").unwrap().state,
        InstanceState::Pending(vec![type_name::<Base>().to_string()])
    );

    let base = host.install("base", base_plugin(7, None)).unwrap();
    assert_eq!(base.generation, 2);
    assert_eq!(host.instance("echo").unwrap().state, InstanceState::Active);
    assert_eq!(host.instance("base").unwrap().state, InstanceState::Active);

    host.grant(CALLER, CAP_ECHO).unwrap();
    let echoed = host
        .call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("hi"))
        .unwrap();
    assert_eq!(echoed, "7:hi");

    let events = sink.events();
    assert_eq!(
        events,
        vec![
            HostEvent::Installed {
                id: "echo".to_string(),
                generation: 1,
                at_unix_secs: NOW
            },
            HostEvent::StateChanged {
                id: "echo".to_string(),
                state: pending_base(),
                at_unix_secs: NOW
            },
            HostEvent::Installed {
                id: "base".to_string(),
                generation: 2,
                at_unix_secs: NOW
            },
            HostEvent::StateChanged {
                id: "base".to_string(),
                state: InstanceState::Active,
                at_unix_secs: NOW
            },
            HostEvent::StateChanged {
                id: "echo".to_string(),
                state: InstanceState::Active,
                at_unix_secs: NOW
            },
            HostEvent::CapabilityGranted {
                caller: CALLER.to_string(),
                capability: CAP_ECHO.to_string(),
                at_unix_secs: NOW
            },
        ]
    );
    assert!(events.iter().all(|event| event_time(event) == NOW));
}

#[test]
fn concrete_typed_service_can_be_called() {
    let (mut host, _policy, _sink, _resources) = make_host();
    let base = host.install("base", base_plugin(9, None)).unwrap();
    host.grant(CALLER, "sim.base").unwrap();
    let value = host
        .call::<Base, _>(&base, CALLER, "sim.base", |service| service.0)
        .unwrap();
    assert_eq!(value, 9);
}

#[test]
fn default_deny_grant_revoke_cycle_and_state_unaffected() {
    let (mut host, policy, sink, _resources) = make_host();
    let echo = host.install("echo", echo_plugin(None)).unwrap();
    let _base = host.install("base", base_plugin(7, None)).unwrap();

    // Caller is unknown by default: policy denies before any service lookup.
    let denied = host
        .call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x"))
        .unwrap_err();
    assert_eq!(
        denied,
        HostError::PermissionDenied {
            caller: CALLER.to_string(),
            capability: CAP_ECHO.to_string()
        }
    );
    assert_eq!(
        policy.checks(),
        vec![(CALLER.to_string(), CAP_ECHO.to_string())]
    );

    host.grant(CALLER, CAP_ECHO).unwrap();
    assert_eq!(
        policy.grant_calls(),
        vec![(CALLER.to_string(), CAP_ECHO.to_string())]
    );
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x"))
            .unwrap(),
        "7:x"
    );

    host.revoke(CALLER, CAP_ECHO).unwrap();
    assert_eq!(
        policy.revoke_calls(),
        vec![(CALLER.to_string(), CAP_ECHO.to_string())]
    );
    let denied_again = host
        .call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x"))
        .unwrap_err();
    assert_eq!(
        denied_again,
        HostError::PermissionDenied {
            caller: CALLER.to_string(),
            capability: CAP_ECHO.to_string()
        }
    );
    // Revocation changes neither the instance state nor its services.
    assert_eq!(host.instance("echo").unwrap().state, InstanceState::Active);
    assert_eq!(host.instance("base").unwrap().state, InstanceState::Active);

    host.grant(CALLER, CAP_ECHO).unwrap();
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("y"))
            .unwrap(),
        "7:y"
    );

    let events = sink.events();
    let capability_events: Vec<&HostEvent> = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                HostEvent::CapabilityGranted { .. } | HostEvent::CapabilityRevoked { .. }
            )
        })
        .collect();
    assert_eq!(
        capability_events,
        vec![
            &HostEvent::CapabilityGranted {
                caller: CALLER.to_string(),
                capability: CAP_ECHO.to_string(),
                at_unix_secs: NOW
            },
            &HostEvent::CapabilityRevoked {
                caller: CALLER.to_string(),
                capability: CAP_ECHO.to_string(),
                at_unix_secs: NOW
            },
            &HostEvent::CapabilityGranted {
                caller: CALLER.to_string(),
                capability: CAP_ECHO.to_string(),
                at_unix_secs: NOW
            },
        ]
    );
}

#[test]
fn policy_errors_pass_through_and_failed_grant_revoke_emit_no_event() {
    let (mut host, policy, sink, resources) = make_host();
    let echo = host.install("echo", echo_plugin(None)).unwrap();
    let _base = host.install("base", base_plugin(7, None)).unwrap();

    let check_error = HostError::Unavailable("policy backend down".to_string());
    policy.set_fail_check(Some(check_error.clone()));
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x")),
        Err(check_error.clone())
    );
    assert_eq!(
        host.open_resource(CALLER, CAP_READ, "sample"),
        Err(check_error.clone())
    );
    let probe_handle = ResourceHandle {
        id: 1,
        generation: 1,
    };
    assert_eq!(
        host.read_resource(CALLER, CAP_READ, probe_handle, 0, 1),
        Err(check_error.clone())
    );
    assert_eq!(
        host.close_resource(CALLER, CAP_READ, probe_handle),
        Err(check_error.clone())
    );
    assert!(
        resources.calls().is_empty(),
        "provider must not be called when policy fails"
    );
    policy.set_fail_check(None);

    let grant_error = HostError::Kernway("grant rejected".to_string());
    policy.set_fail_grant(Some(grant_error.clone()));
    assert_eq!(host.grant(CALLER, CAP_ECHO), Err(grant_error.clone()));
    policy.set_fail_grant(None);

    let revoke_error = HostError::PermissionDenied {
        caller: "policy".to_string(),
        capability: "revoke".to_string(),
    };
    policy.set_fail_revoke(Some(revoke_error.clone()));
    assert_eq!(host.revoke(CALLER, CAP_ECHO), Err(revoke_error.clone()));
    policy.set_fail_revoke(None);

    let events = sink.events();
    assert!(!events.iter().any(|event| matches!(
        event,
        HostEvent::CapabilityGranted { .. } | HostEvent::CapabilityRevoked { .. }
    )));
}

#[test]
fn resource_provider_errors_pass_through_unchanged() {
    let policy = Arc::new(TestPolicy::new());
    policy.allow_caller(CALLER);
    let sink = Arc::new(RecordingSink::new());
    let error = HostError::Unavailable("resource backend down".to_string());
    let resources = Arc::new(FailResources {
        error: error.clone(),
    });
    let env = HostEnvironment::new(
        Arc::new(FixedClock::new(NOW)),
        policy.clone(),
        sink,
        resources,
    );
    let host = CoreHost::new(env);
    host.grant(CALLER, CAP_READ).unwrap();
    assert_eq!(
        host.open_resource(CALLER, CAP_READ, "sample"),
        Err(error.clone())
    );
    assert_eq!(
        host.read_resource(
            CALLER,
            CAP_READ,
            ResourceHandle {
                id: 1,
                generation: 1
            },
            0,
            1
        ),
        Err(error)
    );
}

#[test]
fn call_checks_inactive_and_unknown_before_policy() {
    let (mut host, policy, _sink, _resources) = make_host();
    let echo = host.install("echo", echo_plugin(None)).unwrap();

    // Pending instance: rejected with Unavailable(instance id) before policy.
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x")),
        Err(HostError::Unavailable("echo".to_string()))
    );
    assert!(policy.checks().is_empty());

    // Unknown instance: rejected before policy.
    let ghost = InstanceHandle {
        id: "ghost".to_string(),
        generation: 1,
    };
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&ghost, CALLER, CAP_ECHO, |service| service.echo("x")),
        Err(HostError::UnknownInstance("ghost".to_string()))
    );
    assert!(policy.checks().is_empty());

    // Failed instance: also non-active, rejected before policy.
    let bad = host.install("bad", failed_plugin(None)).unwrap();
    assert_eq!(
        host.instance("bad").unwrap().state,
        InstanceState::Failed("boom".to_string())
    );
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&bad, CALLER, CAP_ECHO, |service| service.echo("x")),
        Err(HostError::Unavailable("bad".to_string()))
    );
    assert!(policy.checks().is_empty());
}

#[test]
fn missing_service_after_policy_uses_capability_name() {
    let (mut host, policy, _sink, _resources) = make_host();
    let echo = host.install("echo", echo_plugin(None)).unwrap();
    let _base = host.install("base", base_plugin(7, None)).unwrap();
    host.grant(CALLER, CAP_ECHO).unwrap();
    let before = policy.checks().len();

    // The instance is active and the policy allows the call, but no plugin
    // provides `Never` in this runtime.
    let result = host.call::<Never, _>(&echo, CALLER, CAP_ECHO, |_| ());
    assert_eq!(result, Err(HostError::Unavailable(CAP_ECHO.to_string())));
    assert_eq!(policy.checks().len(), before + 1);
}

#[test]
fn removed_handles_are_unknown_and_reinstalled_handles_are_stale() {
    let (mut host, policy, _sink, _resources) = make_host();
    let echo = host.install("echo", echo_plugin(None)).unwrap();
    let _base = host.install("base", base_plugin(7, None)).unwrap();
    host.grant(CALLER, CAP_ECHO).unwrap();
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x"))
            .unwrap(),
        "7:x"
    );

    assert!(host.remove("echo"));
    let checks_before = policy.checks().len();
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x")),
        Err(HostError::UnknownInstance("echo".to_string()))
    );
    assert_eq!(policy.checks().len(), checks_before);

    let reinstalled = host.install("echo", echo_plugin(None)).unwrap();
    assert_eq!(reinstalled.generation, 3);
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x")),
        Err(HostError::StaleHandle {
            id: "echo".to_string(),
            expected: 3,
            actual: 1
        })
    );
    assert_eq!(policy.checks().len(), checks_before);
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&reinstalled, CALLER, CAP_ECHO, |service| {
            service.echo("x")
        })
        .unwrap(),
        "7:x"
    );
}

#[test]
fn removing_provider_pends_consumer_and_reinstall_reactivates_it() {
    let (mut host, _policy, sink, _resources) = make_host();
    let echo_cleanup = Arc::new(AtomicU32::new(0));
    let base_cleanup = Arc::new(AtomicU32::new(0));
    let echo = host
        .install("echo", echo_plugin(Some(echo_cleanup.clone())))
        .unwrap();
    let base = host
        .install("base", base_plugin(7, Some(base_cleanup.clone())))
        .unwrap();
    host.grant(CALLER, CAP_ECHO).unwrap();
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x"))
            .unwrap(),
        "7:x"
    );

    assert!(host.remove("base"));
    assert_eq!(base_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(echo_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(host.instance("base"), None);
    assert_eq!(host.instance("echo").unwrap().state, pending_base());
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x")),
        Err(HostError::Unavailable("echo".to_string()))
    );
    let events = sink.events();
    let tail: Vec<HostEvent> = events[events.len() - 2..].to_vec();
    assert_eq!(
        tail,
        vec![
            HostEvent::Removed {
                id: "base".to_string(),
                at_unix_secs: NOW
            },
            HostEvent::StateChanged {
                id: "echo".to_string(),
                state: pending_base(),
                at_unix_secs: NOW
            },
        ]
    );

    let base2 = host
        .install("base", base_plugin(9, Some(base_cleanup.clone())))
        .unwrap();
    assert_eq!(base2.generation, 3);
    assert_eq!(base_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(echo_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(host.instance("echo").unwrap().state, InstanceState::Active);
    assert_eq!(
        host.call::<Arc<dyn Echo>, _>(&echo, CALLER, CAP_ECHO, |service| service.echo("x"))
            .unwrap(),
        "9:x"
    );
    let _ = base;
}

#[test]
fn dependent_state_changes_are_emitted_in_ascending_id_order() {
    let (mut host, _policy, sink, _resources) = make_host();
    let _c = host.install("c", waiter_plugin(None)).unwrap();
    let _a = host.install("a", waiter_plugin(None)).unwrap();
    let _b = host.install("b", base_plugin(5, None)).unwrap();

    let events = sink.events();
    assert_eq!(events.len(), 8);
    assert_eq!(
        events[4],
        HostEvent::Installed {
            id: "b".to_string(),
            generation: 3,
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[5],
        HostEvent::StateChanged {
            id: "b".to_string(),
            state: InstanceState::Active,
            at_unix_secs: NOW
        }
    );
    // refresh_states walks ids in ascending order: a, b (unchanged), c.
    assert_eq!(
        events[6],
        HostEvent::StateChanged {
            id: "a".to_string(),
            state: InstanceState::Active,
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[7],
        HostEvent::StateChanged {
            id: "c".to_string(),
            state: InstanceState::Active,
            at_unix_secs: NOW
        }
    );
}

#[test]
fn failed_activation_is_reported_rolled_back_and_cleaned_once() {
    let (mut host, _policy, sink, _resources) = make_host();
    let cleanup = Arc::new(AtomicU32::new(0));
    let bad = host
        .install("bad", failed_plugin(Some(cleanup.clone())))
        .unwrap();
    assert_eq!(bad.generation, 1);
    assert_eq!(
        host.instance("bad").unwrap().state,
        InstanceState::Failed("boom".to_string())
    );
    assert_eq!(cleanup.load(Ordering::SeqCst), 1);

    // The failed plugin's staged Base service was rolled back.
    let echo = host.install("echo", echo_plugin(None)).unwrap();
    assert_eq!(echo.generation, 2);
    assert_eq!(host.instance("echo").unwrap().state, pending_base());

    let events = sink.events();
    assert_eq!(
        events[0],
        HostEvent::Installed {
            id: "bad".to_string(),
            generation: 1,
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[1],
        HostEvent::StateChanged {
            id: "bad".to_string(),
            state: InstanceState::Failed("boom".to_string()),
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[2],
        HostEvent::Installed {
            id: "echo".to_string(),
            generation: 2,
            at_unix_secs: NOW
        }
    );
    assert_eq!(
        events[3],
        HostEvent::StateChanged {
            id: "echo".to_string(),
            state: pending_base(),
            at_unix_secs: NOW
        }
    );

    assert!(host.remove("bad"));
    assert_eq!(cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(host.instance("bad"), None);
    assert!(!host.remove("bad"));
}

#[test]
fn shutdown_is_idempotent_blocks_operations_and_cleans_up_once() {
    let (mut host, _policy, sink, _resources) = make_host();
    let echo_cleanup = Arc::new(AtomicU32::new(0));
    let base_cleanup = Arc::new(AtomicU32::new(0));
    let echo = host
        .install("echo", echo_plugin(Some(echo_cleanup.clone())))
        .unwrap();
    let _base = host
        .install("base", base_plugin(7, Some(base_cleanup.clone())))
        .unwrap();
    host.grant(CALLER, CAP_ECHO).unwrap();
    let events_before = sink.events().len();

    host.shutdown();
    assert!(host.is_closed());
    assert!(host.is_empty());
    assert_eq!(host.instance("echo"), None);
    assert!(host.instances().is_empty());
    assert_eq!(host.snapshot(), HostSnapshot::default());
    assert_eq!(echo_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(base_cleanup.load(Ordering::SeqCst), 1);

    let events = sink.events();
    assert_eq!(events.len(), events_before + 1);
    assert_eq!(
        events.last(),
        Some(&HostEvent::Closed { at_unix_secs: NOW })
    );

    host.shutdown();
    host.shutdown();
    assert_eq!(sink.events().len(), events_before + 1);
    assert_eq!(echo_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(base_cleanup.load(Ordering::SeqCst), 1);

    assert!(matches!(
        host.install("late", base_plugin(1, None)),
        Err(HostError::Closed)
    ));
    assert_eq!(
        host.call::<Base, _>(&echo, CALLER, CAP_ECHO, |service| service.0),
        Err(HostError::Closed)
    );
    assert!(!host.remove("echo"));
    assert_eq!(host.grant(CALLER, CAP_ECHO), Err(HostError::Closed));
    assert_eq!(host.revoke(CALLER, CAP_ECHO), Err(HostError::Closed));
    assert_eq!(
        host.open_resource(CALLER, CAP_READ, "sample"),
        Err(HostError::Closed)
    );
    let probe_handle = ResourceHandle {
        id: 1,
        generation: 1,
    };
    assert_eq!(
        host.read_resource(CALLER, CAP_READ, probe_handle, 0, 1),
        Err(HostError::Closed)
    );
    assert_eq!(
        host.close_resource(CALLER, CAP_READ, probe_handle),
        Err(HostError::Closed)
    );

    let mut recipe_calls = 0;
    let restore = host.restore(
        &HostSnapshot {
            instances: vec![SnapshotInstance {
                id: "late".to_string(),
            }],
        },
        |_| {
            recipe_calls += 1;
            Some(base_plugin(1, None))
        },
    );
    assert_eq!(restore, Err(HostError::Closed));
    assert_eq!(recipe_calls, 0, "closed host must not call the recipe");

    drop(host);
    assert_eq!(echo_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(base_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(sink.events().len(), events_before + 1);
}

#[test]
fn drop_without_shutdown_runs_cleanups_and_emits_closed_once() {
    let sink = Arc::new(RecordingSink::new());
    let policy = Arc::new(TestPolicy::new());
    let resources = Arc::new(TestResources::new());
    let cleanup = Arc::new(AtomicU32::new(0));
    {
        let env = HostEnvironment::new(
            Arc::new(FixedClock::new(NOW)),
            policy,
            sink.clone(),
            resources,
        );
        let mut host = CoreHost::new(env);
        host.install("base", base_plugin(1, Some(cleanup.clone())))
            .unwrap();
    }
    assert_eq!(cleanup.load(Ordering::SeqCst), 1);
    let events = sink.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, HostEvent::Closed { .. }))
            .count(),
        1
    );
}

#[test]
fn shutdown_handles_pending_and_failed_instances_safely() {
    let (mut host, _policy, sink, _resources) = make_host();
    let pending_cleanup = Arc::new(AtomicU32::new(0));
    let failed_cleanup = Arc::new(AtomicU32::new(0));
    let _echo = host
        .install("echo", echo_plugin(Some(pending_cleanup.clone())))
        .unwrap();
    let _bad = host
        .install("bad", failed_plugin(Some(failed_cleanup.clone())))
        .unwrap();
    assert_eq!(failed_cleanup.load(Ordering::SeqCst), 1);

    host.shutdown();
    host.shutdown();
    assert!(host.is_closed());
    assert!(host.is_empty());
    assert!(host.instance("echo").is_none());
    assert!(host.instance("bad").is_none());
    assert_eq!(pending_cleanup.load(Ordering::SeqCst), 0);
    assert_eq!(failed_cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(
        sink.events()
            .iter()
            .filter(|event| matches!(event, HostEvent::Closed { .. }))
            .count(),
        1
    );
}

#[test]
fn resources_are_authorized_per_operation_and_delegate() {
    let (host, policy, _sink, resources) = make_host();
    resources.add("sample", b"0123456789");

    let denied = || HostError::PermissionDenied {
        caller: CALLER.to_string(),
        capability: CAP_READ.to_string(),
    };

    // Unknown caller: denied before provider.
    assert_eq!(
        host.open_resource(CALLER, CAP_READ, "sample"),
        Err(denied())
    );
    assert!(resources.calls().is_empty());

    // Caller allowed but capability not granted: still denied.
    policy.allow_caller(CALLER);
    assert_eq!(
        host.open_resource(CALLER, CAP_READ, "sample"),
        Err(denied())
    );
    assert!(resources.calls().is_empty());

    host.grant(CALLER, CAP_READ).unwrap();
    let handle = host.open_resource(CALLER, CAP_READ, "sample").unwrap();
    assert_eq!(
        handle,
        ResourceHandle {
            id: 1,
            generation: 1
        }
    );
    assert_eq!(resources.calls(), vec!["open:sample".to_string()]);

    assert_eq!(
        host.read_resource(CALLER, CAP_READ, handle, 2, 3).unwrap(),
        b"234".to_vec()
    );
    assert_eq!(
        host.read_resource(CALLER, CAP_READ, handle, 10, 0).unwrap(),
        Vec::<u8>::new()
    );
    assert_eq!(
        host.read_resource(CALLER, CAP_READ, handle, 8, 5),
        Err(HostError::RangeOutOfBounds {
            offset: 8,
            len: 5,
            size: 10
        })
    );
    assert_eq!(
        resources.calls(),
        vec![
            "open:sample".to_string(),
            "read:1:2:3".to_string(),
            "read:1:10:0".to_string(),
            "read:1:8:5".to_string(),
        ]
    );

    // Revocation is checked before the provider on every access.
    host.revoke(CALLER, CAP_READ).unwrap();
    assert_eq!(
        host.read_resource(CALLER, CAP_READ, handle, 0, 1),
        Err(denied())
    );
    assert_eq!(resources.calls().len(), 4);

    host.grant(CALLER, CAP_READ).unwrap();
    assert_eq!(
        host.read_resource(CALLER, CAP_READ, handle, 0, 1).unwrap(),
        b"0".to_vec()
    );
    assert!(host.close_resource(CALLER, CAP_READ, handle).unwrap());
    assert_eq!(
        host.read_resource(CALLER, CAP_READ, handle, 0, 1),
        Err(HostError::StaleResourceHandle)
    );
    assert!(!host.close_resource(CALLER, CAP_READ, handle).unwrap());

    assert_eq!(
        host.open_resource(CALLER, CAP_READ, "missing"),
        Err(HostError::UnknownResource("missing".to_string()))
    );

    let checks = policy.checks();
    assert!(checks
        .iter()
        .all(|(caller, capability)| caller == CALLER && capability == CAP_READ));
    assert!(checks.len() >= 8);
}

#[test]
fn snapshot_lists_ids_ascending_and_is_empty_after_shutdown() {
    let (mut host, _policy, _sink, _resources) = make_host();
    assert_eq!(host.snapshot(), HostSnapshot::default());

    let _b = host.install("b", base_plugin(1, None)).unwrap();
    let _a = host.install("a", waiter_plugin(None)).unwrap();
    assert_eq!(
        host.snapshot(),
        HostSnapshot {
            instances: vec![
                SnapshotInstance {
                    id: "a".to_string()
                },
                SnapshotInstance {
                    id: "b".to_string()
                },
            ]
        }
    );

    assert!(host.remove("b"));
    assert_eq!(
        host.snapshot(),
        HostSnapshot {
            instances: vec![SnapshotInstance {
                id: "a".to_string()
            }]
        }
    );

    host.shutdown();
    assert_eq!(host.snapshot(), HostSnapshot::default());
}

#[test]
fn restore_installs_recipes_and_reports_result() {
    let mut source = make_host().0;
    let _a = source.install("a", base_plugin(1, None)).unwrap();
    let _b = source.install("b", waiter_plugin(None)).unwrap();
    let snapshot = source.snapshot();
    assert_eq!(snapshot.instances.len(), 2);

    let mut target = make_host().0;
    let mut recipe_calls = Vec::new();
    let report = target
        .restore(&snapshot, |id| {
            recipe_calls.push(id.to_string());
            match id {
                "a" => Some(base_plugin(11, None)),
                "b" => Some(waiter_plugin(None)),
                _ => None,
            }
        })
        .unwrap();
    assert_eq!(recipe_calls, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(
        report,
        RestoreReport {
            restored: vec!["a".to_string(), "b".to_string()],
            missing: Vec::new(),
            failed: Vec::new(),
        }
    );
    assert_eq!(
        target.instances(),
        vec![
            InstanceInfo {
                id: "a".to_string(),
                generation: 1,
                state: InstanceState::Active
            },
            InstanceInfo {
                id: "b".to_string(),
                generation: 2,
                state: InstanceState::Active
            },
        ]
    );

    // Missing recipes are reported and do not prevent later ids from restoring.
    let mut target2 = make_host().0;
    let snapshot2 = HostSnapshot {
        instances: vec![
            SnapshotInstance {
                id: "known".to_string(),
            },
            SnapshotInstance {
                id: "gone".to_string(),
            },
        ],
    };
    let report2 = target2
        .restore(&snapshot2, |id| {
            if id == "known" {
                Some(base_plugin(3, None))
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(
        report2,
        RestoreReport {
            restored: vec!["known".to_string()],
            missing: vec!["gone".to_string()],
            failed: Vec::new(),
        }
    );
    assert!(target2.instance("known").is_some());
    assert!(target2.instance("gone").is_none());
}

#[test]
fn restore_counts_pending_and_failed_installs_as_restored() {
    let mut source = make_host().0;
    let _echo = source.install("echo", echo_plugin(None)).unwrap();
    let _bad = source.install("bad", failed_plugin(None)).unwrap();
    let snapshot = source.snapshot();
    assert_eq!(
        snapshot
            .instances
            .iter()
            .map(|instance| instance.id.as_str())
            .collect::<Vec<_>>(),
        vec!["bad", "echo"]
    );

    let mut target = make_host().0;
    let report = target
        .restore(&snapshot, |id| match id {
            "bad" => Some(failed_plugin(None)),
            "echo" => Some(echo_plugin(None)),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        report,
        RestoreReport {
            restored: vec!["bad".to_string(), "echo".to_string()],
            missing: Vec::new(),
            failed: Vec::new(),
        }
    );
    assert_eq!(
        target.instance("bad").unwrap().state,
        InstanceState::Failed("boom".to_string())
    );
    assert_eq!(target.instance("echo").unwrap().state, pending_base());
}

#[test]
fn restore_does_not_clear_existing_host_and_reports_duplicates() {
    let (mut target, _policy, _sink, _resources) = make_host();
    let existing = target.install("a", base_plugin(1, None)).unwrap();
    let snapshot = HostSnapshot {
        instances: vec![
            SnapshotInstance {
                id: "a".to_string(),
            },
            SnapshotInstance {
                id: "b".to_string(),
            },
        ],
    };
    let report = target
        .restore(&snapshot, |id| match id {
            "a" => Some(base_plugin(2, None)),
            "b" => Some(waiter_plugin(None)),
            _ => None,
        })
        .unwrap();
    assert_eq!(report.restored, vec!["b".to_string()]);
    assert!(report.missing.is_empty());
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "a");
    assert!(
        report.failed[0].1.contains("already installed"),
        "unexpected failure text: {}",
        report.failed[0].1
    );

    // Existing instance is untouched; new one gets the next generation.
    assert_eq!(
        target.instance("a").unwrap().generation,
        existing.generation
    );
    assert_eq!(target.instance("a").unwrap().state, InstanceState::Active);
    assert_eq!(target.instance("b").unwrap().generation, 2);
    assert_eq!(target.instance("b").unwrap().state, InstanceState::Active);
    assert_eq!(target.instances().len(), 2);

    // Duplicate ids inside a snapshot behave the same way.
    let mut target2 = make_host().0;
    let duplicate_snapshot = HostSnapshot {
        instances: vec![
            SnapshotInstance {
                id: "x".to_string(),
            },
            SnapshotInstance {
                id: "x".to_string(),
            },
        ],
    };
    let report2 = target2
        .restore(&duplicate_snapshot, |_| Some(base_plugin(4, None)))
        .unwrap();
    assert_eq!(report2.restored, vec!["x".to_string()]);
    assert!(report2.missing.is_empty());
    assert_eq!(report2.failed.len(), 1);
    assert_eq!(report2.failed[0].0, "x");
    assert!(report2.failed[0].1.contains("already installed"));
    assert_eq!(target2.instances().len(), 1);
}

#[test]
fn restore_reports_failed_install_errors() {
    let mut host = make_host().0;
    let snapshot = HostSnapshot {
        instances: vec![SnapshotInstance { id: String::new() }],
    };
    let report = host
        .restore(&snapshot, |_| Some(base_plugin(1, None)))
        .unwrap();
    assert!(report.restored.is_empty());
    assert!(report.missing.is_empty());
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "");
    assert!(
        report.failed[0].1.contains("kernway"),
        "unexpected failure text: {}",
        report.failed[0].1
    );
    assert!(host.is_empty());
}

#[test]
fn injected_clock_stamps_every_event() {
    let (mut host, _policy, sink, _resources) = make_host_with_clock(42);
    let _base = host.install("base", base_plugin(1, None)).unwrap();
    host.grant(CALLER, CAP_ECHO).unwrap();
    host.revoke(CALLER, CAP_ECHO).unwrap();
    assert!(host.remove("base"));
    host.shutdown();

    let events = sink.events();
    assert!(!events.is_empty());
    assert!(
        events.iter().all(|event| event_time(event) == 42),
        "events must use the injected clock: {events:?}"
    );
    assert_eq!(events.last(), Some(&HostEvent::Closed { at_unix_secs: 42 }));
}

#[test]
fn restore_report_and_snapshot_have_default_values() {
    assert_eq!(
        HostSnapshot::default(),
        HostSnapshot {
            instances: Vec::new()
        }
    );
    assert_eq!(
        SnapshotInstance::default(),
        SnapshotInstance { id: String::new() }
    );
    assert_eq!(
        RestoreReport::default(),
        RestoreReport {
            restored: Vec::new(),
            missing: Vec::new(),
            failed: Vec::new(),
        }
    );
}
