//! `experience.json`: the declarative document the host renders.
//!
//! The document is a tree of generic nodes plus contributions (tabs, pages,
//! overlays, gestures, policies, profile and settings entries). It contains no
//! code, no colours and no pixel values: styles are token names from the shared
//! design package, so a package cannot drift from the approved visual system
//! and cannot smuggle in a colour the user never approved.
//!
//! Every node type, binding, action and style token is a closed set. An unknown
//! name is a refusal with a stable code, never a silently ignored property.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Code, ExperienceError, Result};
use crate::manifest::{self, LocalizedText, SCHEMA};

pub const MAX_NODES: usize = 2000;
pub const MAX_DEPTH: usize = 24;
pub const MAX_PAGES: usize = 64;
pub const MAX_TABS: usize = 8;

/// Pages the host draws itself. A package may point a tab or its startup page at
/// one of these without declaring it: they cannot be replaced, only referenced.
pub const HOST_PAGES: &[&str] = &["library", "extensions", "settings", "profile"];

/// Node types the host knows how to draw. Containers first.
pub const NODE_TYPES: &[&str] = &[
    // containers
    "stack",
    "row",
    "column",
    "scroll",
    "list",
    "grid",
    "safeArea",
    "drawer",
    "overlay",
    "section",
    // leaves
    "text",
    "image",
    "icon",
    "spacer",
    "divider",
    "search",
    "chips",
    "button",
    "progress",
    "cover",
    "folderCard",
    "mediaCard",
    "episodeGrid",
    "historyList",
    "profileList",
    "settingsList",
    "backButton",
    "badge",
    "empty",
    "immersiveStage",
    "playerSurface",
    "playerControls",
    "episodeDrawer",
];

/// Datasets a node may bind to. The host resolves them from the server; a
/// package can never name an arbitrary URL.
pub const BINDINGS: &[&str] = &[
    "library.media",
    "library.folders",
    "works.items",
    "series.episodes",
    "discovery.items",
    "history.items",
    "account.profile",
    "state.flags",
];

/// Actions a node may dispatch.
pub const ACTIONS: &[&str] = &[
    "navigate", "open", "play", "toggle", "command", "back", "close", "settings",
];

/// Commands the host implements. A package names one; it cannot add one.
pub const COMMANDS: &[&str] = &[
    "seek",
    "rate",
    "fullscreen",
    "episodes",
    "historyMode",
    "deleteHistory",
    "playQueue",
    "install",
    "ignore",
    "uninstall",
    "refresh",
    "switchExperience",
    "restorePure",
];

pub const ICONS: &[&str] = &[
    "clapperboard",
    "library",
    "settings",
    "user",
    "search",
    "heart",
    "bookmark",
    "history",
    "play",
    "pause",
    "next",
    "previous",
    "volume",
    "volume-off",
    "maximize",
    "minimize",
    "menu",
    "more",
    "check",
    "x",
    "monitor",
    "sparkles",
    "episodes",
    "folder",
    "arrow-left",
    "arrow-right",
    "clock",
    "trash",
    "download",
    "refresh",
];

/// Style tokens. Values come from `localreel-design`; a package may only name
/// them.
pub const SPACING: &[&str] = &["none", "xs", "sm", "md", "lg", "xl", "xxl", "hero"];
pub const TONES: &[&str] = &[
    "fg",
    "muted",
    "faint",
    "accent",
    "accentInk",
    "white",
    "liked",
    "danger",
    "success",
];
pub const TEXT_SIZES: &[&str] = &[
    "micro", "tiny", "caption", "small", "body", "reading", "title", "heading", "display",
];
pub const RADII: &[&str] = &["none", "sm", "md", "lg", "sheet", "pill"];
pub const ALIGNS: &[&str] = &["start", "center", "end", "stretch", "space-between"];
pub const SORTS: &[&str] = &["recent", "title", "duration", "episode"];
pub const DIRECTIONS: &[&str] = &["asc", "desc"];
pub const END_POLICIES: &[&str] = &["nextEpisode", "nextWork", "loop", "pause"];
pub const STARTUP_PAGES: &[&str] = &["discover", "library", "continue", "last", "page"];
pub const PREFERENCES: &[&str] = &[
    "autoNext",
    "keepAwake",
    "compatible",
    "feedMuted",
    "watchMuted",
    "watchVolume",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct When {
    #[serde(default)]
    pub installed: Option<String>,
    #[serde(default)]
    pub capability: Option<String>,
}

impl When {
    fn validate(&self) -> Result<()> {
        if self.installed.is_none() && self.capability.is_none() {
            return Err(ExperienceError::new(
                Code::DocumentJson,
                "a when clause needs `installed` or `capability`",
            ));
        }
        if let Some(id) = &self.installed {
            manifest::validate_id(id)?;
        }
        if let Some(capability) = &self.capability {
            if !manifest::CAPABILITIES.contains(&capability.as_str()) {
                return Err(ExperienceError::new(
                    Code::CapabilityUnknown,
                    format!("unknown capability {capability:?}"),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Action {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub page: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

impl Action {
    fn validate(&self, pages: &BTreeMap<String, Page>) -> Result<()> {
        if !ACTIONS.contains(&self.kind.as_str()) {
            return Err(ExperienceError::new(
                Code::ActionInvalid,
                format!("unknown action {:?}", self.kind),
            ));
        }
        match self.kind.as_str() {
            "navigate" => {
                let page = self.page.as_deref().ok_or_else(|| {
                    ExperienceError::new(Code::ActionInvalid, "navigate needs `page`")
                })?;
                if !pages.contains_key(page) {
                    return Err(ExperienceError::new(
                        Code::PageUnknown,
                        format!("navigate targets unknown page {page:?}"),
                    ));
                }
            }
            "open" => {
                let target = self.target.as_deref().unwrap_or("item");
                if !matches!(target, "item" | "media" | "series" | "folder" | "history") {
                    return Err(ExperienceError::new(
                        Code::ActionInvalid,
                        format!("open target {target:?} is not known"),
                    ));
                }
            }
            "play" => {
                let target = self.target.as_deref().unwrap_or("item");
                if !matches!(target, "item" | "next" | "previous" | "queue" | "random") {
                    return Err(ExperienceError::new(
                        Code::ActionInvalid,
                        format!("play target {target:?} is not known"),
                    ));
                }
            }
            "toggle" => {
                let name = self.name.as_deref().unwrap_or("");
                if !matches!(name, "liked" | "favorite") {
                    return Err(ExperienceError::new(
                        Code::ActionInvalid,
                        format!("toggle {name:?} is not known"),
                    ));
                }
            }
            "command" => {
                let name = self.name.as_deref().unwrap_or("");
                if !COMMANDS.contains(&name) {
                    return Err(ExperienceError::new(
                        Code::ActionInvalid,
                        format!("unknown command {name:?}"),
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Style {
    #[serde(default)]
    pub gap: Option<String>,
    #[serde(default)]
    pub padding: Option<String>,
    #[serde(default)]
    pub padding_x: Option<String>,
    #[serde(default)]
    pub padding_y: Option<String>,
    #[serde(default)]
    pub margin: Option<String>,
    #[serde(default)]
    pub tone: Option<String>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub radius: Option<String>,
    #[serde(default)]
    pub align: Option<String>,
    #[serde(default)]
    pub columns: Option<u8>,
    #[serde(default)]
    pub grow: Option<bool>,
    #[serde(default)]
    pub aspect: Option<f32>,
}

impl Style {
    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("gap", self.gap.as_deref()),
            ("padding", self.padding.as_deref()),
            ("padding_x", self.padding_x.as_deref()),
            ("padding_y", self.padding_y.as_deref()),
            ("margin", self.margin.as_deref()),
        ] {
            if let Some(value) = value {
                if !SPACING.contains(&value) {
                    return Err(ExperienceError::new(
                        Code::DocumentJson,
                        format!("{name} token {value:?} is not a spacing token"),
                    ));
                }
            }
        }
        if let Some(value) = &self.tone {
            if !TONES.contains(&value.as_str()) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("tone token {value:?} is not a colour token"),
                ));
            }
        }
        if let Some(value) = &self.size {
            if !TEXT_SIZES.contains(&value.as_str()) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("size token {value:?} is not a type token"),
                ));
            }
        }
        if let Some(value) = &self.radius {
            if !RADII.contains(&value.as_str()) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("radius token {value:?} is not a radius token"),
                ));
            }
        }
        if let Some(value) = &self.align {
            if !ALIGNS.contains(&value.as_str()) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("align {value:?} is not known"),
                ));
            }
        }
        if let Some(columns) = self.columns {
            if !(1..=6).contains(&columns) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    "columns must be 1..=6",
                ));
            }
        }
        if let Some(aspect) = self.aspect {
            if !(0.2..=4.0).contains(&aspect) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    "aspect must be between 0.2 and 4.0",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Node {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub bind: Option<String>,
    #[serde(default)]
    pub text: Option<LocalizedText>,
    /// A fixed string the host renders (counts, labels the server owns).
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub style: Style,
    #[serde(default)]
    pub action: Option<Action>,
    #[serde(default, rename = "when")]
    pub condition: Option<When>,
    #[serde(default)]
    pub props: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub children: Vec<Node>,
}

impl Node {
    fn validate(
        &self,
        pages: &BTreeMap<String, Page>,
        depth: usize,
        budget: &mut usize,
    ) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(ExperienceError::new(
                Code::TreeTooDeep,
                format!("node tree is deeper than {MAX_DEPTH}"),
            ));
        }
        *budget += 1;
        if *budget > MAX_NODES {
            return Err(ExperienceError::new(
                Code::TreeTooBig,
                format!("node tree has more than {MAX_NODES} nodes"),
            ));
        }
        if !NODE_TYPES.contains(&self.kind.as_str()) {
            return Err(ExperienceError::new(
                Code::NodeUnknown,
                format!("unknown node type {:?}", self.kind),
            ));
        }
        if let Some(bind) = &self.bind {
            if !BINDINGS.contains(&bind.as_str()) {
                return Err(ExperienceError::new(
                    Code::BindingUnknown,
                    format!("unknown binding {bind:?}"),
                ));
            }
        }
        if let Some(icon) = &self.icon {
            if !ICONS.contains(&icon.as_str()) {
                return Err(ExperienceError::new(
                    Code::NodeUnknown,
                    format!("unknown icon {icon:?}"),
                ));
            }
        }
        self.style.validate()?;
        if let Some(action) = &self.action {
            action.validate(pages)?;
        }
        if let Some(condition) = &self.condition {
            condition.validate()?;
        }
        let is_container = matches!(
            self.kind.as_str(),
            "stack"
                | "row"
                | "column"
                | "scroll"
                | "list"
                | "grid"
                | "safeArea"
                | "drawer"
                | "overlay"
                | "section"
        );
        if !is_container && !self.children.is_empty() {
            return Err(ExperienceError::new(
                Code::DocumentJson,
                format!("{} cannot have children", self.kind),
            ));
        }
        if is_container && self.children.is_empty() && self.bind.is_none() {
            return Err(ExperienceError::new(
                Code::DocumentJson,
                format!("{} needs children or a binding", self.kind),
            ));
        }
        for child in &self.children {
            child.validate(pages, depth + 1, budget)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Page {
    #[serde(default)]
    pub title: Option<LocalizedText>,
    pub node: Node,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tab {
    pub key: String,
    pub label: LocalizedText,
    pub icon: String,
    pub page: String,
    #[serde(default)]
    pub order: i32,
    #[serde(default, rename = "when")]
    pub condition: Option<When>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Startup {
    pub page: String,
    #[serde(default)]
    pub fallback: Option<String>,
    /// One of `STARTUP_PAGES`; the host records the user's own choice and does
    /// not let a later package overwrite it.
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Gestures {
    #[serde(default)]
    pub vertical: Option<String>,
    #[serde(default)]
    pub horizontal: Option<String>,
    #[serde(default, rename = "doubleTap")]
    pub double_tap: Option<String>,
    #[serde(default, rename = "longPress")]
    pub long_press: Option<String>,
}

impl Gestures {
    fn validate(&self) -> Result<()> {
        for (name, value, allowed) in [
            ("vertical", self.vertical.as_deref(), &["work", "none"][..]),
            (
                "horizontal",
                self.horizontal.as_deref(),
                &["episode", "none"][..],
            ),
            (
                "doubleTap",
                self.double_tap.as_deref(),
                &["like", "none"][..],
            ),
            (
                "longPress",
                self.long_press.as_deref(),
                &["rate2", "none"][..],
            ),
        ] {
            if let Some(value) = value {
                if !allowed.contains(&value) {
                    return Err(ExperienceError::new(
                        Code::DocumentJson,
                        format!("gesture {name} {value:?} is not known"),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndPolicy {
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
}

impl EndPolicy {
    fn validate(&self) -> Result<()> {
        if let Some(default) = &self.default {
            if !END_POLICIES.contains(&default.as_str()) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("end policy {default:?} is not known"),
                ));
            }
        }
        for option in &self.options {
            if !END_POLICIES.contains(&option.as_str()) {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("end policy {option:?} is not known"),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Player {
    /// Extra controls for the fullscreen overlay, drawn after the host's own
    /// transport controls.
    #[serde(default)]
    pub overlay: Vec<Node>,
    /// Extra controls for the inline player.
    #[serde(default)]
    pub inline: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub key: String,
    pub label: LocalizedText,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub action: Option<Action>,
    #[serde(default)]
    pub detail: Option<LocalizedText>,
    #[serde(default)]
    pub order: i32,
    #[serde(default, rename = "when")]
    pub condition: Option<When>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    pub key: String,
    pub label: LocalizedText,
    /// `toggle`, `choice` or `page`.
    pub kind: String,
    #[serde(default)]
    pub pref: Option<String>,
    #[serde(default)]
    pub options: Vec<serde_json::Value>,
    #[serde(default)]
    pub action: Option<Action>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortRule {
    pub key: String,
    pub label: LocalizedText,
    pub field: String,
    pub direction: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Discovery {
    #[serde(default)]
    pub strategy: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub page_size: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DataDoc {
    #[serde(default)]
    pub discovery: Option<Discovery>,
    #[serde(default)]
    pub sort: Vec<SortRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Navigation {
    /// The tab keys, in order, when this package owns the main experience.
    #[serde(default)]
    pub tabs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub schema: String,
    pub id: String,
    pub api: u32,
    #[serde(default)]
    pub startup: Option<Startup>,
    #[serde(default)]
    pub navigation: Option<Navigation>,
    #[serde(default)]
    pub tabs: Vec<Tab>,
    #[serde(default)]
    pub pages: BTreeMap<String, Page>,
    #[serde(default)]
    pub gestures: Option<Gestures>,
    #[serde(default, rename = "endPolicy")]
    pub end_policy: Option<EndPolicy>,
    #[serde(default)]
    pub player: Option<Player>,
    #[serde(default)]
    pub profile: Vec<Entry>,
    #[serde(default)]
    pub settings: Vec<Setting>,
    #[serde(default)]
    pub data: Option<DataDoc>,
}

impl Document {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let document: Document = serde_json::from_slice(bytes)
            .map_err(|error| ExperienceError::new(Code::DocumentJson, error.to_string()))?;
        document.validate()?;
        Ok(document)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema != SCHEMA {
            return Err(ExperienceError::new(
                Code::SchemaUnsupported,
                format!("expected {SCHEMA}, found {:?}", self.schema),
            ));
        }
        manifest::validate_id(&self.id)?;
        if self.api != 1 {
            return Err(ExperienceError::new(
                Code::SchemaUnsupported,
                format!("api {} is not supported", self.api),
            ));
        }
        if self.pages.len() > MAX_PAGES {
            return Err(ExperienceError::new(
                Code::TreeTooBig,
                format!("more than {MAX_PAGES} pages"),
            ));
        }
        if self.tabs.len() > MAX_TABS {
            return Err(ExperienceError::new(
                Code::TreeTooBig,
                format!("more than {MAX_TABS} tabs"),
            ));
        }

        let mut budget = 0usize;
        for (key, page) in &self.pages {
            if key.is_empty() || key.len() > 40 {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("page key {key:?} is not usable"),
                ));
            }
            page.node.validate(&self.pages, 1, &mut budget)?;
        }

        let mut seen_tabs = Vec::new();
        for tab in &self.tabs {
            if tab.key.is_empty() || tab.key.len() > 32 {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    "tab keys are 1..=32 characters",
                ));
            }
            if !HOST_PAGES.contains(&tab.page.as_str()) && !self.pages.contains_key(&tab.page) {
                return Err(ExperienceError::new(
                    Code::PageUnknown,
                    format!("tab {:?} targets unknown page {:?}", tab.key, tab.page),
                ));
            }
            if !ICONS.contains(&tab.icon.as_str()) {
                return Err(ExperienceError::new(
                    Code::NodeUnknown,
                    format!("unknown icon {:?}", tab.icon),
                ));
            }
            if seen_tabs.contains(&tab.key) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate tab {:?}", tab.key),
                ));
            }
            if let Some(condition) = &tab.condition {
                condition.validate()?;
            }
            seen_tabs.push(tab.key.clone());
        }

        if let Some(navigation) = &self.navigation {
            for key in &navigation.tabs {
                if !seen_tabs.contains(key) {
                    return Err(ExperienceError::new(
                        Code::PageUnknown,
                        format!("navigation names unknown tab {key:?}"),
                    ));
                }
            }
        }

        if let Some(startup) = &self.startup {
            if !HOST_PAGES.contains(&startup.page.as_str())
                && !self.pages.contains_key(&startup.page)
            {
                return Err(ExperienceError::new(
                    Code::PageUnknown,
                    format!("startup page {:?} does not exist", startup.page),
                ));
            }
            if let Some(fallback) = &startup.fallback {
                if !HOST_PAGES.contains(&fallback.as_str()) && !self.pages.contains_key(fallback) {
                    return Err(ExperienceError::new(
                        Code::PageUnknown,
                        format!("startup fallback {:?} does not exist", fallback),
                    ));
                }
            }
            if let Some(mode) = &startup.mode {
                if !STARTUP_PAGES.contains(&mode.as_str()) {
                    return Err(ExperienceError::new(
                        Code::DocumentJson,
                        format!("startup mode {mode:?} is not known"),
                    ));
                }
            }
        }

        if let Some(gestures) = &self.gestures {
            gestures.validate()?;
        }
        if let Some(policy) = &self.end_policy {
            policy.validate()?;
        }
        if let Some(player) = &self.player {
            for node in player.overlay.iter().chain(player.inline.iter()) {
                node.validate(&self.pages, 1, &mut budget)?;
            }
        }

        let mut seen_entries = Vec::new();
        for entry in &self.profile {
            if entry.key.is_empty() || entry.key.len() > 32 {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    "profile keys are 1..=32 characters",
                ));
            }
            if seen_entries.contains(&entry.key) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate profile entry {:?}", entry.key),
                ));
            }
            if let Some(icon) = &entry.icon {
                if !ICONS.contains(&icon.as_str()) {
                    return Err(ExperienceError::new(
                        Code::NodeUnknown,
                        format!("unknown icon {icon:?}"),
                    ));
                }
            }
            if let Some(action) = &entry.action {
                action.validate(&self.pages)?;
            }
            if let Some(condition) = &entry.condition {
                condition.validate()?;
            }
            seen_entries.push(entry.key.clone());
        }

        let mut seen_settings = Vec::new();
        for setting in &self.settings {
            if !matches!(setting.kind.as_str(), "toggle" | "choice" | "page") {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("setting kind {:?} is not known", setting.kind),
                ));
            }
            if seen_settings.contains(&setting.key) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate setting {:?}", setting.key),
                ));
            }
            if setting.kind == "toggle" {
                let pref = setting.pref.as_deref().unwrap_or("");
                if !PREFERENCES.contains(&pref) {
                    return Err(ExperienceError::new(
                        Code::DocumentJson,
                        format!("setting preference {pref:?} is not known"),
                    ));
                }
            }
            if setting.kind == "choice" && setting.options.is_empty() {
                return Err(ExperienceError::new(
                    Code::DocumentJson,
                    format!("choice setting {:?} needs options", setting.key),
                ));
            }
            if setting.kind == "page" {
                if let Some(action) = &setting.action {
                    action.validate(&self.pages)?;
                }
            }
            seen_settings.push(setting.key.clone());
        }

        if let Some(data) = &self.data {
            if let Some(discovery) = &data.discovery {
                if let Some(strategy) = &discovery.strategy {
                    if !matches!(strategy.as_str(), "random" | "sequential" | "continue") {
                        return Err(ExperienceError::new(
                            Code::DocumentJson,
                            format!("discovery strategy {strategy:?} is not known"),
                        ));
                    }
                }
                if let Some(scope) = &discovery.scope {
                    if !matches!(scope.as_str(), "library" | "folder" | "series") {
                        return Err(ExperienceError::new(
                            Code::DocumentJson,
                            format!("discovery scope {scope:?} is not known"),
                        ));
                    }
                }
                if let Some(size) = discovery.page_size {
                    if !(1..=60).contains(&size) {
                        return Err(ExperienceError::new(
                            Code::DocumentJson,
                            "discovery page_size must be 1..=60",
                        ));
                    }
                }
            }
            let mut seen_sorts = Vec::new();
            for rule in &data.sort {
                if !SORTS.contains(&rule.field.as_str()) {
                    return Err(ExperienceError::new(
                        Code::DocumentJson,
                        format!("sort field {:?} is not known", rule.field),
                    ));
                }
                if !DIRECTIONS.contains(&rule.direction.as_str()) {
                    return Err(ExperienceError::new(
                        Code::DocumentJson,
                        format!("sort direction {:?} is not known", rule.direction),
                    ));
                }
                if seen_sorts.contains(&rule.key) {
                    return Err(ExperienceError::new(
                        Code::DuplicateKey,
                        format!("duplicate sort {:?}", rule.key),
                    ));
                }
                seen_sorts.push(rule.key.clone());
            }
        }
        Ok(())
    }

    pub fn page(&self, key: &str) -> Option<&Page> {
        self.pages.get(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> serde_json::Value {
        serde_json::json!({
            "schema": SCHEMA,
            "id": "lr.example.demo",
            "api": 1,
            "pages": {
                "home": { "node": { "type": "stack", "children": [
                    { "type": "text", "text": { "en": "Hello", "zh": "你好" } }
                ] } }
            },
            "tabs": [
                { "key": "home", "label": { "en": "Home", "zh": "首页" }, "icon": "clapperboard", "page": "home", "order": 10 }
            ]
        })
    }

    fn parse(value: &serde_json::Value) -> Result<Document> {
        Document::parse(&serde_json::to_vec(value).unwrap())
    }

    fn code(value: &serde_json::Value) -> Code {
        parse(value).unwrap_err().code()
    }

    #[test]
    fn accepts_a_minimal_document() {
        let document = parse(&document()).unwrap();
        assert!(document.page("home").is_some());
        assert_eq!(document.tabs.len(), 1);
    }

    #[test]
    fn refuses_an_unknown_node_type() {
        let mut value = document();
        value["pages"]["home"]["node"]["children"][0] = serde_json::json!({ "type": "webview" });
        assert_eq!(code(&value), Code::NodeUnknown);
    }

    #[test]
    fn refuses_a_binding_that_is_not_a_dataset() {
        let mut value = document();
        value["pages"]["home"]["node"]["children"][0] = serde_json::json!({
            "type": "list",
            "bind": "http://example.com/x"
        });
        assert_eq!(code(&value), Code::BindingUnknown);
    }

    #[test]
    fn refuses_unknown_actions_and_commands() {
        let mut value = document();
        value["pages"]["home"]["node"]["children"][0] = serde_json::json!({
            "type": "button",
            "action": { "type": "run_script" }
        });
        assert_eq!(code(&value), Code::ActionInvalid);

        let mut value = document();
        value["pages"]["home"]["node"]["children"][0] = serde_json::json!({
            "type": "button",
            "action": { "type": "command", "name": "rm -rf" }
        });
        assert_eq!(code(&value), Code::ActionInvalid);
    }

    #[test]
    fn refuses_a_navigation_target_that_does_not_exist() {
        let mut value = document();
        value["pages"]["home"]["node"]["children"][0] = serde_json::json!({
            "type": "button",
            "action": { "type": "navigate", "page": "ghost" }
        });
        assert_eq!(code(&value), Code::PageUnknown);
    }

    #[test]
    fn a_tab_may_point_at_a_host_page_without_declaring_it() {
        let mut value = document();
        value["tabs"] = serde_json::json!([
            { "key": "library", "label": { "en": "Library" }, "icon": "library", "page": "library" },
            { "key": "profile", "label": { "en": "Me" }, "icon": "user", "page": "profile" }
        ]);
        value["startup"] = serde_json::json!({ "page": "library", "fallback": "profile" });
        assert!(parse(&value).is_ok(), "host pages are valid tab targets");
    }

    #[test]
    fn refuses_a_tab_that_points_at_no_page() {
        let mut value = document();
        value["tabs"][0]["page"] = serde_json::json!("ghost");
        assert_eq!(code(&value), Code::PageUnknown);
    }

    #[test]
    fn refuses_a_tree_that_is_too_deep() {
        let mut node = serde_json::json!({ "type": "text", "text": { "en": "leaf" } });
        for _ in 0..(MAX_DEPTH + 2) {
            node = serde_json::json!({ "type": "stack", "children": [node] });
        }
        let mut value = document();
        value["pages"]["home"]["node"] = node;
        assert_eq!(code(&value), Code::TreeTooDeep);
    }

    #[test]
    fn refuses_a_container_with_neither_children_nor_a_binding() {
        let mut value = document();
        value["pages"]["home"]["node"] = serde_json::json!({ "type": "stack" });
        assert_eq!(code(&value), Code::DocumentJson);
    }

    #[test]
    fn refuses_style_values_that_are_not_tokens() {
        let mut value = document();
        value["pages"]["home"]["node"]["children"][0]["style"] =
            serde_json::json!({ "tone": "#ff00aa" });
        assert_eq!(code(&value), Code::DocumentJson);

        let mut value = document();
        value["pages"]["home"]["node"]["children"][0]["style"] = serde_json::json!({ "gap": 14 });
        assert_eq!(code(&value), Code::DocumentJson);
    }

    #[test]
    fn refuses_a_duplicate_tab_and_a_duplicate_profile_entry() {
        let mut value = document();
        let tab = value["tabs"][0].clone();
        value["tabs"] = serde_json::json!([tab.clone(), tab]);
        assert_eq!(code(&value), Code::DuplicateKey);

        let mut value = document();
        value["profile"] = serde_json::json!([
            { "key": "history", "label": { "en": "History" } },
            { "key": "history", "label": { "en": "History" } }
        ]);
        assert_eq!(code(&value), Code::DuplicateKey);
    }

    #[test]
    fn refuses_a_setting_that_names_an_unknown_preference() {
        let mut value = document();
        value["settings"] = serde_json::json!([
            { "key": "x", "label": { "en": "X" }, "kind": "toggle", "pref": "deleteEverything" }
        ]);
        assert_eq!(code(&value), Code::DocumentJson);
    }
}
