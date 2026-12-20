//! Versioned, closed media flows shared by declarative and web components.
//! Only *.flow.json entries opt in. Legacy documents keep their original grammar.
use crate::{PackageError, Result};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    id: String,
    flow: u8,
    start: Start,
    browse: Vec<Section>,
    #[serde(default, deserialize_with = "present")]
    detail: Option<Vec<Detail>>,
    #[serde(default, deserialize_with = "present")]
    watch: Option<Player>,
}

// Optional pages must be omitted, never null.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Start {
    Home,
    Library,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    bind: Binding,
    layout: Layout,
    select: Action,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Binding {
    Series,
    Recent,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Layout {
    Grid,
    List,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Action {
    Detail,
    Play,
    None,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Detail {
    Title,
    Episodes,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Player {
    presentation: Presentation,
    controls: Vec<Control>,
    back: Destination,
    ended: Destination,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Presentation {
    Inline,
    Fullscreen,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Control {
    Toggle,
    Rewind,
    Forward,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Destination {
    Start,
    Detail,
}

fn unique<T: PartialEq>(values: &[T]) -> bool {
    values
        .iter()
        .enumerate()
        .all(|(i, item)| !values[..i].contains(item))
}

pub fn validate_flow(bytes: &[u8], component: &str) -> Result<()> {
    let invalid = |msg: &str| PackageError::new("document_invalid", msg.to_string());
    let doc: Document = serde_json::from_slice(bytes).map_err(|e| invalid(&e.to_string()))?;
    if doc.id != component {
        return Err(PackageError::new(
            "document_id_mismatch",
            "unexpected flow component",
        ));
    }
    let _ = doc.start;
    let sources: Vec<_> = doc.browse.iter().map(|s| &s.bind).collect();
    if doc.flow != 1 || sources.is_empty() || !unique(&sources) {
        return Err(invalid("expected flow 1 and unique nonempty bindings"));
    }
    let mut detail = false;
    let mut direct = false;
    for section in doc.browse {
        let _ = section.layout;
        match (section.bind, section.select) {
            (Binding::Series, Action::Detail) => detail = true,
            (Binding::Recent, Action::Play) => direct = true,
            (_, Action::None) => (),
            _ => return Err(invalid("action not supported by binding")),
        }
    }
    if detail != doc.detail.is_some()
        || doc
            .detail
            .as_ref()
            .is_some_and(|nodes| !unique(nodes) || !nodes.contains(&Detail::Episodes))
    {
        return Err(invalid(
            "detail must be reachable and contain unique nodes including episodes",
        ));
    }
    if let Some(player) = doc.watch {
        let _ = player.presentation;
        if !direct && !detail
            || !unique(&player.controls)
            || !player.controls.contains(&Control::Toggle)
        {
            return Err(invalid("unreachable player or missing/duplicate controls"));
        }
        if direct
            && (matches!(player.back, Destination::Detail)
                || matches!(player.ended, Destination::Detail))
        {
            return Err(invalid("a direct play has no detail destination"));
        }
    } else if direct {
        return Err(invalid("play requires a watch declaration"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn action_targets_and_controls_are_closed() {
        let mut doc = json!({"id":"test.web","flow":1,"start":"home","browse":[{"bind":"recent","layout":"list","select":"play"}],
            "watch":{"presentation":"fullscreen","controls":["toggle"],"back":"start","ended":"start"}});
        let valid =
            |doc: &serde_json::Value| validate_flow(doc.to_string().as_bytes(), "test.web").is_ok();
        assert!(valid(&doc));
        for (ptr, value) in [
            ("/id", json!("other")),
            ("/flow", json!(2)),
            ("/watch", json!(null)),
            ("/watch/controls", json!(["toggle", "toggle"])),
            ("/watch/ended", json!("detail")),
            ("/browse/0/select", json!("authorize")),
        ] {
            let mut bad = doc.clone();
            *bad.pointer_mut(ptr).unwrap() = value;
            assert!(!valid(&bad));
        }
        doc["script"] = json!("no");
        assert!(!valid(&doc));
    }
}
