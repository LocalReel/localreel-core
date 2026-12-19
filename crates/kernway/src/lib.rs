#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

use std::any::{Any, TypeId, type_name};
use std::collections::{BTreeMap, HashMap, HashSet};

type Services = HashMap<TypeId, Box<dyn Any>>;
type Start = dyn Fn(&mut Context<'_>) -> Result<(), String>;

/// A plugin can wait for services, run, or report an activation error.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum State {
    /// Names of the service types still needed.
    Pending(Vec<&'static str>),
    /// All services and cleanups were committed together.
    Active,
    /// Startup failed. Remove and install again to retry.
    Failed(String),
}

/// A recipe that can be activated again when its dependencies return.
pub struct Plugin {
    requires: Vec<(TypeId, &'static str)>,
    start: Box<Start>,
}

impl Plugin {
    /// Define a synchronous activation function. It may run more than once.
    pub fn new(start: impl Fn(&mut Context<'_>) -> Result<(), String> + 'static) -> Self {
        Self {
            start: Box::new(start),
            requires: Vec::new(),
        }
    }

    /// Request a typed service and track its lifetime.
    pub fn requires<T: 'static>(mut self) -> Self {
        let key = TypeId::of::<T>();
        if !self.requires.iter().any(|(id, _)| *id == key) {
            self.requires.push((key, type_name::<T>()));
        }
        self
    }

    fn missing(&self, services: &Services) -> Vec<&'static str> {
        self.requires
            .iter()
            .filter(|(key, _)| !services.contains_key(key))
            .map(|(_, name)| *name)
            .collect()
    }
}

#[derive(Default)]
struct Effects(Vec<Box<dyn FnOnce()>>);

impl Drop for Effects {
    fn drop(&mut self) {
        while let Some(cleanup) = self.0.pop() {
            cleanup();
        }
    }
}

/// A temporary activation scope. Changes become visible only on success.
pub struct Context<'a> {
    plugin: &'a Plugin,
    available: &'a Services,
    effects: Effects,
    staged: Services,
}

impl Context<'_> {
    /// Borrow a declared dependency for the duration of activation.
    pub fn service<T: 'static>(&self) -> Result<&T, String> {
        let key = TypeId::of::<T>();
        if !self.plugin.requires.iter().any(|(id, _)| *id == key) {
            return Err(format!("undeclared dependency: {}", type_name::<T>()));
        }
        self.available
            .get(&key)
            .and_then(|s| s.downcast_ref())
            .ok_or_else(|| format!("missing service: {}", type_name::<T>()))
    }

    /// Publish a value. Each service type has at most one active provider.
    pub fn provide<T: 'static>(&mut self, service: T) -> Result<(), String> {
        let key = TypeId::of::<T>();
        if self.available.contains_key(&key) || self.staged.contains_key(&key) {
            return Err(format!("duplicate service: {}", type_name::<T>()));
        }
        self.staged.insert(key, Box::new(service));
        Ok(())
    }

    /// Register a non-panicking cleanup. Cleanups run last-in first-out.
    pub fn on_stop(&mut self, cleanup: impl FnOnce() + 'static) {
        self.effects.0.push(Box::new(cleanup));
    }
}

struct Entry {
    plugin: Plugin,
    state: State,
    provided: Vec<TypeId>,
    effects: Effects,
}

/// A single-threaded registry for trusted, statically linked plugins.
#[derive(Default)]
pub struct Runtime {
    entries: BTreeMap<String, Entry>,
    services: Services,
    // Every provider precedes all its consumers.
    active: Vec<String>,
}

impl Runtime {
    /// Create an empty runtime. No filesystem or network initialization occurs.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a unique instance and activate all newly satisfied dependents.
    /// An activation failure is retained as a diagnostic in the returned state.
    pub fn install(&mut self, id: &str, plugin: Plugin) -> Result<State, String> {
        if id.trim().is_empty() || self.entries.contains_key(id) {
            return Err(format!("empty or duplicate plugin id: {id:?}"));
        }
        self.entries.insert(
            id.to_owned(),
            Entry {
                plugin,
                state: State::Pending(Vec::new()),
                provided: Vec::new(),
                effects: Effects::default(),
            },
        );
        self.activate_ready();
        Ok(self.entries[id].state.clone())
    }

    /// Inspect a registered instance, including unresolved service types.
    pub fn state(&self, id: &str) -> Option<&State> {
        self.entries.get(id).map(|entry| &entry.state)
    }

    /// Borrow a live service. Rust prevents mutation of this registry while borrowed.
    pub fn service<T: 'static>(&self) -> Option<&T> {
        self.services.get(&TypeId::of::<T>())?.downcast_ref()
    }

    fn activate_ready(&mut self) {
        loop {
            let mut published = false;
            for (id, entry) in &mut self.entries {
                if !matches!(entry.state, State::Pending(_)) {
                    continue;
                }
                let missing = entry.plugin.missing(&self.services);
                if !missing.is_empty() {
                    entry.state = State::Pending(missing);
                    continue;
                }
                let mut ctx = Context {
                    plugin: &entry.plugin,
                    available: &self.services,
                    effects: Effects::default(),
                    staged: Services::new(),
                };
                if let Err(message) = (entry.plugin.start)(&mut ctx) {
                    entry.state = State::Failed(message);
                    continue;
                }
                entry.provided = ctx.staged.keys().copied().collect();
                published |= !entry.provided.is_empty();
                entry.effects = ctx.effects;
                self.services.extend(ctx.staged);
                entry.state = State::Active;
                self.active.push(id.clone());
            }
            if !published {
                break;
            }
        }
    }

    /// Unregister one instance. Affected consumers stop first and wait for replacements.
    /// Unrelated instances stay active.
    pub fn remove(&mut self, id: &str) -> bool {
        if !self.entries.contains_key(id) {
            return false;
        }
        let mut lost = HashSet::new();
        let mut affected = Vec::new();
        for (index, name) in self.active.iter().enumerate() {
            let entry = &self.entries[name];
            if name == id
                || entry
                    .plugin
                    .requires
                    .iter()
                    .any(|(key, _)| lost.contains(key))
            {
                lost.extend(entry.provided.iter().copied());
                affected.push(index);
            }
        }
        for index in affected.into_iter().rev() {
            let name = self.active.remove(index);
            self.stop(&name);
        }
        self.entries.remove(id);
        self.activate_ready();
        true
    }

    fn stop(&mut self, id: &str) {
        let entry = self
            .entries
            .get_mut(id)
            .expect("active instance is registered");
        entry.state = State::Pending(Vec::new());
        drop(std::mem::take(&mut entry.effects));
        for key in entry.provided.drain(..) {
            self.services.remove(&key);
        }
    }

    /// Stop consumers before providers, then forget all plugins. Safe to repeat.
    pub fn clear(&mut self) {
        while let Some(id) = self.active.pop() {
            self.stop(&id);
        }
        self.entries.clear();
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.clear();
    }
}
