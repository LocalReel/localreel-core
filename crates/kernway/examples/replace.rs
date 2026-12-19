//! Replace a formatter while the consumer stays registered.
#![forbid(unsafe_code)]
use kernway::{Plugin, Runtime};

struct Format(fn(&str) -> String);
struct Preview(String);

fn main() -> Result<(), String> {
    let mut app = Runtime::new();
    let preview = Plugin::new(|ctx| {
        let text = (ctx.service::<Format>()?.0)("Kernway");
        ctx.on_stop(|| println!("preview stopped"));
        ctx.provide(Preview(text))
    })
    .requires::<Format>();
    println!("{:?}", app.install("preview", preview)?);

    for (name, format) in [
        ("upper", Format(str::to_uppercase)),
        ("lower", Format(str::to_lowercase)),
    ] {
        app.install(name, Plugin::new(move |ctx| ctx.provide(Format(format.0))))?;
        println!("{}", app.service::<Preview>().ok_or("missing preview")?.0);
        app.remove(name);
        println!("{:?}", app.state("preview").unwrap());
    }
    Ok(())
}
