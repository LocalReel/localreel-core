# Kernway compatibility snapshot

LocalReel embeds the synchronous Rust API of [Kernway](https://github.com/Kernway/kernway)
for trusted, statically linked plugins. This private workspace member keeps
standalone builds reproducible. Kernway development takes place upstream.
Use the workspace dependency in the root manifest to select a compatible
upstream release when one is available.

The runtime resolves services by Rust type. Plugins wait for missing services
and stop when a provider is removed. A failed activation discards staged
services and runs cleanup in reverse order. Each runtime owns its services.
It provides no sandbox, dynamic loader, or asynchronous task management.

```rust
use kernway::{Plugin, Runtime, State};

struct Prefix(&'static str);
struct Greeting(String);

let mut app = Runtime::new();
let greeting = Plugin::new(|ctx| {
    let text = format!("{} Kernway", ctx.service::<Prefix>()?.0);
    ctx.provide(Greeting(text))
}).requires::<Prefix>();

app.install("greeting", greeting)?;
assert!(matches!(app.state("greeting"), Some(State::Pending(_))));
app.install("language", Plugin::new(|ctx| ctx.provide(Prefix("Hello"))))?;
assert_eq!(app.service::<Greeting>().unwrap().0, "Hello Kernway");
app.remove("language");
assert!(app.service::<Greeting>().is_none());
# Ok::<(), String>(())
```

Run `cargo test --locked -p kernway -p localreel-runtime` from the Core root.
