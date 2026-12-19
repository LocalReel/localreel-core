//! Public API lifecycle checks.
#![forbid(unsafe_code)]
use kernway::{Plugin, Runtime, State};
use std::{cell::RefCell, rc::Rc};

#[derive(Debug, PartialEq)]
struct Source(u8);
struct Middle(u8);
struct ResultValue(u8);

fn source(value: u8) -> Plugin {
    Plugin::new(move |ctx| ctx.provide(Source(value)))
}

#[test]
fn missing_dependency_reactivates_after_replacement() {
    let mut app = Runtime::new();
    let consumer = Plugin::new(|ctx| ctx.provide(ResultValue(ctx.service::<Middle>()?.0)))
        .requires::<Middle>();
    let middle =
        Plugin::new(|ctx| ctx.provide(Middle(ctx.service::<Source>()?.0))).requires::<Source>();
    app.install("a", consumer).unwrap();
    app.install("b", middle).unwrap();
    assert_eq!(
        app.state("b"),
        Some(&State::Pending(vec![std::any::type_name::<Source>()]))
    );
    app.install("c", source(1)).unwrap();
    assert_eq!(app.service::<ResultValue>().unwrap().0, 1);
    assert!(app.remove("c"));
    assert!(!app.remove("c"));
    assert!(app.service::<ResultValue>().is_none());
    assert!(app.service::<Middle>().is_none());
    app.install("d", source(2)).unwrap();
    assert_eq!(app.service::<ResultValue>().unwrap().0, 2);
}

#[test]
fn remove_stops_consumers_first_and_leaves_unrelated_plugins_running() {
    let log = Rc::new(RefCell::new(vec![]));
    let mut app = Runtime::new();
    for name in ["source", "other", "child"] {
        let events = log.clone();
        let mut plugin = Plugin::new(move |ctx| {
            let events = events.clone();
            ctx.on_stop(move || events.borrow_mut().push(name));
            if name == "source" {
                ctx.provide(Source(1))?;
            }
            Ok(())
        });
        if name == "child" {
            plugin = plugin.requires::<Source>();
        }
        app.install(name, plugin).unwrap();
    }
    app.remove("source");
    assert_eq!(*log.borrow(), ["child", "source"]);
    assert_eq!(app.state("other"), Some(&State::Active));
    app.clear();
    app.clear();
    assert_eq!(*log.borrow(), ["child", "source", "other"]);
}

#[test]
fn failed_activation_rolls_back_services_and_effects() {
    let events = Rc::new(RefCell::new(vec![]));
    let log = events.clone();
    let plugin = Plugin::new(move |ctx| {
        ctx.provide(Source(42))?;
        for i in [1, 2] {
            let log = log.clone();
            ctx.on_stop(move || log.borrow_mut().push(i));
        }
        Err("cannot start".into())
    });
    let mut app = Runtime::new();
    assert_eq!(
        app.install("bad", plugin).unwrap(),
        State::Failed("cannot start".into())
    );
    assert!(app.service::<Source>().is_none());
    assert_eq!(*events.borrow(), [2, 1]);
    app.remove("bad");
    assert_eq!(*events.borrow(), [2, 1]);
}

#[test]
fn duplicate_ids_and_services_cannot_replace_the_original() {
    let mut app = Runtime::new();
    assert!(app.install("", source(0)).is_err());
    app.install("one", source(1)).unwrap();
    assert!(app.install("one", source(2)).is_err());
    assert!(matches!(
        app.install("two", source(2)),
        Ok(State::Failed(_))
    ));
    assert_eq!(app.service::<Source>(), Some(&Source(1)));
    app.remove("two");
    assert_eq!(app.service::<Source>(), Some(&Source(1)));
}

#[test]
fn undeclared_dependencies_fail_and_registries_are_independent() {
    let mut app = Runtime::new();
    app.install("one", source(1)).unwrap();
    let observer = Plugin::new(|ctx| {
        ctx.service::<Source>()?;
        Ok(())
    });
    assert!(matches!(app.install("x", observer), Ok(State::Failed(_))));
    assert!(Runtime::new().service::<Source>().is_none());
}

#[test]
fn dropping_runtime_releases_resources_once() {
    let count = Rc::new(RefCell::new(0));
    let handle = count.clone();
    let mut app = Runtime::new();
    app.install(
        "watch",
        Plugin::new(move |ctx| {
            let handle = handle.clone();
            ctx.on_stop(move || *handle.borrow_mut() += 1);
            Ok(())
        }),
    )
    .unwrap();
    drop(app);
    assert_eq!(*count.borrow(), 1);
}
