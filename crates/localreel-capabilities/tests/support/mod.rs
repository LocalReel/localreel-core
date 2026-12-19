//! Shared helpers for the `localreel-capabilities` integration tests.
#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use localreel_capabilities::{
    AuthorizationDecision, AuthorizationRequest, Authorizer, CycleStep, DependencyIssue,
    DependencyProblem, ProviderBinding, ProviderDeclaration, ProviderError, ProviderLifecycle,
    ProviderRequest, RejectionReason, Viewer,
};
use serde_json::Value;

pub const ALICE: &str = "user:alice";
pub const BOB: &str = "user:bob";

/// A minimal provider declaration: one capability, one role (`server`), no
/// platform/arch constraints, `Builtin` source, no dependencies.
pub fn declaration(
    provider_id: &str,
    capability: &str,
    capability_version: &str,
) -> ProviderDeclaration {
    ProviderDeclaration::new(provider_id, "1.0.0")
        .with_roles(["server"])
        .provide(capability, capability_version)
}

/// Declaration with a custom provider `source`.
pub fn declaration_with_source(
    provider_id: &str,
    capability: &str,
    capability_version: &str,
    source: localreel_capabilities::ProviderSource,
) -> ProviderDeclaration {
    declaration(provider_id, capability, capability_version).with_source(source)
}

/// Echo binding: replies with capability/operation/payload.
pub fn echo_binding() -> Arc<dyn ProviderBinding> {
    Arc::new(
        |request: &ProviderRequest| -> Result<Value, ProviderError> {
            Ok(serde_json::json!({
                "capability": request.capability,
                "operation": request.operation,
                "payload": request.payload,
            }))
        },
    )
}

/// Binding that replies with a fixed tag and echoes the operation/payload.
pub fn tagged_binding(tag: &'static str) -> Arc<dyn ProviderBinding> {
    Arc::new(
        move |request: &ProviderRequest| -> Result<Value, ProviderError> {
            Ok(serde_json::json!({
                "tag": tag,
                "operation": request.operation,
                "payload": request.payload,
            }))
        },
    )
}

/// Binding that returns a provider error for every call.
pub fn error_binding(code: &'static str, message: &'static str) -> Arc<dyn ProviderBinding> {
    Arc::new(
        move |_request: &ProviderRequest| -> Result<Value, ProviderError> {
            Err(ProviderError::new(code, message))
        },
    )
}

/// Binding that panics with `message` on every call.
pub fn panic_binding(message: &'static str) -> Arc<dyn ProviderBinding> {
    Arc::new(
        move |_request: &ProviderRequest| -> Result<Value, ProviderError> {
            panic!("{message}");
        },
    )
}

/// Binding that counts invocations and replies with `tag`.
pub fn counting_binding(counter: Arc<AtomicUsize>, tag: &'static str) -> Arc<dyn ProviderBinding> {
    Arc::new(
        move |request: &ProviderRequest| -> Result<Value, ProviderError> {
            let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(serde_json::json!({
                "tag": tag,
                "count": count,
                "operation": request.operation,
                "payload": request.payload,
            }))
        },
    )
}

/// A binding that signals when it starts and blocks until released.
///
/// Returns `(binding, started_receiver, release_sender)` so a test can
/// deterministically create an in-flight call without sleeping.
pub struct BlockingCall {
    pub binding: Arc<dyn ProviderBinding>,
    pub started: mpsc::Receiver<()>,
    pub release: mpsc::Sender<()>,
}

struct BlockingState {
    started: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
}

pub fn blocking_binding() -> BlockingCall {
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let state = Arc::new(BlockingState {
        started: Mutex::new(started_tx),
        release: Mutex::new(release_rx),
    });
    let binding: Arc<dyn ProviderBinding> = Arc::new(move |_request: &ProviderRequest| {
        let _ = state
            .started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send(());
        let _ = state
            .release
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv();
        Ok(serde_json::json!({"done": true}))
    });
    BlockingCall {
        binding,
        started: started_rx,
        release: release_tx,
    }
}

/// Authorizer that always returns a fixed decision and counts `decide` calls.
pub struct FixedAuthorizer {
    pub decision: AuthorizationDecision,
    pub calls: AtomicUsize,
}

impl FixedAuthorizer {
    pub fn new(decision: AuthorizationDecision) -> Self {
        Self {
            decision,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Authorizer for FixedAuthorizer {
    fn decide(&self, _request: &AuthorizationRequest<'_>) -> AuthorizationDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}

/// Authorizer that can be toggled at runtime and counts `decide` calls.
pub struct ToggleAuthorizer {
    pub allow: AtomicBool,
    pub calls: AtomicUsize,
}

impl ToggleAuthorizer {
    pub fn new(allow: bool) -> Self {
        Self {
            allow: AtomicBool::new(allow),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn set(&self, allow: bool) {
        self.allow.store(allow, Ordering::SeqCst);
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Authorizer for ToggleAuthorizer {
    fn decide(&self, _request: &AuthorizationRequest<'_>) -> AuthorizationDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.allow.load(Ordering::SeqCst) {
            AuthorizationDecision::Granted
        } else {
            AuthorizationDecision::Unknown
        }
    }
}

/// Authorizer that panics on every `decide` call.
pub struct PanickingAuthorizer;

impl Authorizer for PanickingAuthorizer {
    fn decide(&self, _request: &AuthorizationRequest<'_>) -> AuthorizationDecision {
        panic!("authorizer exploded");
    }
}

/// Viewer for ALICE at the default (no host time).
pub fn alice_view() -> Viewer<'static> {
    Viewer::new(ALICE)
}

/// Viewer for BOB at the default (no host time).
pub fn bob_view() -> Viewer<'static> {
    Viewer::new(BOB)
}

/// Find the first cycle path in a dependency issue list (recursively through
/// nested `DependencyUnsatisfied` reasons).
pub fn first_cycle_path(issues: &[DependencyIssue]) -> Option<Vec<CycleStep>> {
    for issue in issues {
        if let DependencyProblem::Unavailable { candidates } = &issue.problem {
            for candidate in candidates {
                match &candidate.reason {
                    RejectionReason::Cycle { path } => return Some(path.clone()),
                    RejectionReason::DependencyUnsatisfied { issues } => {
                        if let Some(path) = first_cycle_path(issues) {
                            return Some(path);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

/// Readable cycle path rendering without importing the crate helper.
pub fn render_cycle(path: &[CycleStep]) -> String {
    let Some(first) = path.first() else {
        return String::new();
    };
    let mut out = String::new();
    for step in path {
        out.push_str(&step.provider_id);
        out.push_str(" --");
        out.push_str(&step.capability);
        out.push_str("--> ");
    }
    out.push_str(&first.provider_id);
    out
}

/// Assert a lifecycle state is active.
pub fn assert_active(lifecycle: &ProviderLifecycle) {
    assert_eq!(lifecycle, &ProviderLifecycle::Active);
}
