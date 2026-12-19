//! Host-owned grant ledger (file-backed), aligned with T17's
//! `localreel.grant-ledger/v1`.
//!
//! T18/18a moves **plugin permission grants** (and revocations) out of the
//! business database into host state:
//!
//! ```text
//! <data_dir>/user/grants.json        strict T17 ledger: schema/revision/active/revoked
//! <data_dir>/user/grants.meta.json   host metadata: scope/expiry/version/import marker
//! ```
//!
//! `grants.json` contains only the T17 triple entries `{subject, capability,
//! provider}`. Plugin permissions are stored as
//! `subject = plugin:<plugin-id>:<version-token>`, `provider = core`,
//! `capability = <fs.read|net.fetch|...>`. Everything the old `plugin_grants`
//! table carried that T17 has no field for (scope, scope digest, tier,
//! granted_by/at, expiry, version token -> original version) lives in the
//! companion `grants.meta.json`, which is **not** part of the authorization
//! identity: the ledger is authoritative. If metadata is missing or no longer
//! matches a capability's scope schema, a plugin permission is conservatively
//! treated as *not granted* (the plugin must be granted again).
//!
//! Service authorizations (T16/T17 caller -> provider, for example
//! `viewer` / `storage.provider` / `webdav`) use the T17 triple directly and
//! need no metadata. Note that T17's `check_access` does **not** cover plugin
//! permission entries (`provider = core` never "provides" `fs.read` in a
//! release lock); [`HostGrantLedger::check_access`] handles both categories for
//! the host.
//!
//! The old DB table `plugin_grants` is *frozen*: [`HostGrantLedger::import_legacy_grants`]
//! reads it once (read-only) and writes the ledger; `GrantStore` stays for old
//! tests and old host constructors. New hosts never write the table again.
//!
//! # Cross-process serialization (T18/18ar F3 → T19)
//!
//! Every ledger access serializes with the in-process mutex and, once a ledger
//! (or lock file) exists, an OS advisory lock on the sibling `grants.json.lock`
//! file; state is reloaded from disk after acquiring the lock. Writers create
//! the directory and lock file before reading, so even the first grant from
//! two processes is serialized. The OS releases the lock if a process dies,
//! and reads observe another process's committed ledger instead of a stale
//! in-memory copy. External tools must still use the ledger API or the same
//! lock; direct file editors are outside this contract.
//!
//! Writes use a `grants.journal.json` commit record containing both target
//! documents. It is atomically created before either target file; a crash in
//! the two-file update window is repaired from the journal on the next load.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use localreel_kernel::time::now_secs;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::capability::{self, CapabilityRequest};
use crate::grants::CapabilityGrant;

/// Schema string of `grants.json` (T17).
pub const GRANT_LEDGER_SCHEMA: &str = "localreel.grant-ledger/v1";
/// Schema string of the companion metadata file (host-owned, not T17).
pub const GRANT_META_SCHEMA: &str = "localreel.grant-metadata/v1";
/// Provider id used for host capabilities granted to plugins.
pub const HOST_PROVIDER: &str = "core";
/// Directory under the host data directory that holds host state.
pub const HOST_USER_DIR: &str = "user";
pub const GRANTS_FILE: &str = "grants.json";
pub const META_FILE: &str = "grants.meta.json";
pub const JOURNAL_FILE: &str = "grants.journal.json";
const GRANT_JOURNAL_SCHEMA: &str = "localreel.grant-journal/v1";

/// One T17 ledger entry: exactly `{subject, capability, provider}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantEntry {
    pub subject: String,
    pub capability: String,
    pub provider: String,
}

impl GrantEntry {
    pub fn new(subject: &str, capability: &str, provider: &str) -> Self {
        Self {
            subject: subject.to_string(),
            capability: capability.to_string(),
            provider: provider.to_string(),
        }
    }

    fn value(&self) -> Value {
        // `json!` builds a serde_json Map (BTreeMap without `preserve_order`),
        // so the keys serialize sorted, matching T17 canonical JSON.
        json!({
            "subject": self.subject,
            "capability": self.capability,
            "provider": self.provider,
        })
    }
}

/// Identity triple of a grant: `(subject, capability, provider)`.
type GrantKey = (String, String, String);

fn meta_key(key: &GrantKey) -> String {
    format!("{}|{}|{}", key.0, key.1, key.2)
}

fn key_from_meta_key(raw: &str) -> Option<GrantKey> {
    let mut parts = raw.split('|');
    let subject = parts.next()?;
    let capability = parts.next()?;
    let provider = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    Some((
        subject.to_string(),
        capability.to_string(),
        provider.to_string(),
    ))
}

/// Metadata for one active plugin permission. Stored in `grants.meta.json`,
/// never in `grants.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetaEntry {
    #[serde(default)]
    plugin_id: String,
    #[serde(default)]
    plugin_version: String,
    #[serde(default)]
    scope: Value,
    #[serde(default)]
    scope_digest: String,
    #[serde(default)]
    tier: u8,
    #[serde(default)]
    granted_by: Option<i64>,
    #[serde(default)]
    granted_at: i64,
    #[serde(default)]
    expires_at: Option<i64>,
}

/// Tombstone metadata for a revoked triple (timestamp + original version for
/// `GrantStore::list`-compatible views). Not used for authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tombstone {
    #[serde(default)]
    revoked_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_version: Option<String>,
}

/// Marker recording the one-time import of the legacy `plugin_grants` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedFrom {
    pub table: String,
    pub at: i64,
    pub rows: usize,
    #[serde(default)]
    pub imported: usize,
    #[serde(default)]
    pub active: usize,
    #[serde(default)]
    pub revoked: usize,
    #[serde(default)]
    pub rejected: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MetaDoc {
    #[serde(default)]
    schema: String,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    entries: BTreeMap<String, MetaEntry>,
    #[serde(
        default,
        rename = "revokedEntries",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    revoked_entries: BTreeMap<String, Tombstone>,
    #[serde(
        default,
        rename = "importedFrom",
        skip_serializing_if = "Option::is_none"
    )]
    imported_from: Option<ImportedFrom>,
}

type GrantMap = BTreeMap<GrantKey, GrantEntry>;

#[derive(Debug, Clone, Default)]
struct LedgerState {
    revision: u64,
    active: GrantMap,
    /// Revoked tombstones (T17 `revoked`).
    revoked: GrantMap,
    meta: MetaDoc,
}

struct LedgerGuard<'a> {
    state: MutexGuard<'a, LedgerState>,
    _file_lock: Option<File>,
}

impl Deref for LedgerGuard<'_> {
    type Target = LedgerState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for LedgerGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

/// A file-backed host grant ledger. Cloning is cheap and shares the same
/// in-memory state; writes are serialized through an in-process mutex and
/// replaced atomically on disk. See the module docs for the cross-process
/// concurrency limitation (F3, T19): this type does not lock or reload across
/// processes.
#[derive(Clone)]
pub struct HostGrantLedger {
    inner: Arc<Mutex<LedgerState>>,
    grants_path: PathBuf,
    meta_path: PathBuf,
}

/// Path of `grants.json` under a host data directory (`<data_dir>/user/`).
pub fn grants_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join(HOST_USER_DIR).join(GRANTS_FILE)
}

/// Path of `grants.meta.json` under a host data directory.
pub fn meta_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join(HOST_USER_DIR).join(META_FILE)
}

impl HostGrantLedger {
    /// Open the host ledger for `data_dir` (`<data_dir>/user/grants.json`).
    ///
    /// A missing file is an empty ledger at revision 0. A present but corrupt
    /// or schema-invalid ledger is an error (the caller must not silently
    /// overwrite it); metadata errors are errors too, while missing metadata
    /// only makes plugin permissions conservative (not granted).
    pub fn open(data_dir: &Path) -> Result<Self> {
        Self::open_at(grants_path_in(data_dir))
    }

    /// Open a ledger at an explicit `grants.json` path. The metadata file is
    /// the sibling `grants.meta.json` for the standard file name, otherwise
    /// `<file>.meta.json`.
    pub fn open_at(grants_path: impl Into<PathBuf>) -> Result<Self> {
        let grants_path = grants_path.into();
        let meta_path = sibling_meta_path(&grants_path);
        let state = load_state(&grants_path, &meta_path)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(state)),
            grants_path,
            meta_path,
        })
    }

    pub fn grants_path(&self) -> &Path {
        &self.grants_path
    }

    pub fn meta_path(&self) -> &Path {
        &self.meta_path
    }

    pub fn revision(&self) -> Result<u64> {
        Ok(self.lock()?.revision)
    }

    /// Raw T17-shaped snapshot of the ledger (active + revoked + marker).
    pub fn snapshot(&self) -> Result<GrantLedgerSnapshot> {
        let state = self.lock()?;
        Ok(GrantLedgerSnapshot {
            schema: GRANT_LEDGER_SCHEMA,
            revision: state.revision,
            active: state.active.values().cloned().collect(),
            revoked: state.revoked.values().cloned().collect(),
            imported_from: state.meta.imported_from.clone(),
        })
    }

    /// T17-shaped ledger document, useful for compatibility checks.
    pub fn ledger_value(&self) -> Result<Value> {
        let state = self.lock()?;
        Ok(grants_value(&state))
    }

    /// Portable backup of the authorization ledger (grants + metadata).
    /// Restore never revives a revocation: see `restore_backup_document`.
    pub fn backup_document(&self) -> Result<Value> {
        let state = self.lock()?;
        Ok(json!({
            "schema": "localreel.grant-backup/v1",
            "grants": grants_value(&state),
            "meta": meta_doc_of(&state),
        }))
    }

    /// Restore a backup while unioning revocation tombstones with the live
    /// ledger. Active grants come from the backup minus every revoked triple
    /// in either document, so restoring an older backup cannot resurrect a
    /// permission that was revoked after that backup was taken.
    pub fn restore_backup_document(&self, backup: &Value) -> Result<GrantLedgerSnapshot> {
        if backup.get("schema").and_then(Value::as_str) != Some("localreel.grant-backup/v1") {
            return Err(KernelError::InvalidInput(
                "backup is not a localreel.grant-backup/v1 document".into(),
            ));
        }
        let grants = backup
            .get("grants")
            .ok_or_else(|| KernelError::InvalidInput("backup has no grants document".into()))?;
        let (_, backup_active, backup_revoked) =
            parse_grants_value(grants, Path::new("backup grants"))?;
        let backup_meta: MetaDoc = serde_json::from_value(
            backup
                .get("meta")
                .cloned()
                .ok_or_else(|| KernelError::InvalidInput("backup has no metadata".into()))?,
        )
        .map_err(|error| {
            KernelError::InvalidInput(format!("backup metadata is invalid: {error}"))
        })?;
        if backup_meta.schema != GRANT_META_SCHEMA {
            return Err(KernelError::InvalidInput(
                "backup metadata has an unexpected schema".into(),
            ));
        }

        let mut state = self.lock_for_write()?;
        let mut revoked = state.revoked.clone();
        revoked.extend(backup_revoked);
        let active = backup_active
            .into_iter()
            .filter(|(key, _)| !revoked.contains_key(key))
            .collect::<GrantMap>();
        let mut next = state.clone();
        next.revision = state.revision.saturating_add(1);
        next.active = active;
        next.revoked = revoked;
        for (raw_key, entry) in &backup_meta.entries {
            if key_from_meta_key(raw_key).is_some_and(|key| next.active.contains_key(&key)) {
                next.meta.entries.insert(raw_key.clone(), entry.clone());
            }
        }
        for (raw_key, tombstone) in &backup_meta.revoked_entries {
            if key_from_meta_key(raw_key).is_some_and(|key| next.revoked.contains_key(&key)) {
                next.meta
                    .revoked_entries
                    .entry(raw_key.clone())
                    .or_insert_with(|| tombstone.clone());
            }
        }
        if let Some(imported) = backup_meta.imported_from {
            next.meta.imported_from.get_or_insert(imported);
        }
        self.persist_and_commit(&mut state, next.clone())?;
        Ok(GrantLedgerSnapshot {
            schema: GRANT_LEDGER_SCHEMA,
            revision: next.revision,
            active: next.active.values().cloned().collect(),
            revoked: next.revoked.values().cloned().collect(),
            imported_from: next.meta.imported_from,
        })
    }

    /// Grant (or re-grant) one capability for one plugin version.
    ///
    /// Mirrors `GrantStore::grant`: the scope is validated against the host
    /// capability schema and stored normalized; granting a revoked triple again
    /// is an explicit decision that clears that version's tombstone. A grant
    /// for version A never authorizes version B.
    pub fn grant(
        &self,
        plugin_id: &str,
        plugin_version: &str,
        capability: &str,
        scope: Value,
        granted_by: Option<i64>,
        expires_at: Option<i64>,
    ) -> Result<CapabilityGrant> {
        if plugin_id.trim().is_empty() || plugin_version.trim().is_empty() {
            return Err(KernelError::InvalidInput(
                "plugin id and version are required".into(),
            ));
        }
        let subject = plugin_subject(plugin_id, plugin_version)?;
        let validated = capability::validate_request(&CapabilityRequest {
            name: capability.to_string(),
            scope,
        })
        .map_err(|error| KernelError::InvalidInput(error.to_string()))?;
        let key: GrantKey = (
            subject.clone(),
            capability.to_string(),
            HOST_PROVIDER.to_string(),
        );
        let now = now_secs();

        let mut state = self.lock_for_write()?;
        let mut next = state.clone();
        ensure_no_token_collision(&next, &subject, plugin_version)?;
        let unchanged = next.active.contains_key(&key)
            && next.meta.entries.get(&meta_key(&key)).is_some_and(|meta| {
                meta.plugin_id == plugin_id
                    && meta.plugin_version == plugin_version
                    && meta.scope == validated.scope
                    && meta.scope_digest == validated.scope_digest
                    && meta.tier == validated.tier
                    && meta.granted_by == granted_by
                    && meta.expires_at == expires_at
            });

        if !unchanged {
            let entry = GrantEntry::new(&subject, capability, HOST_PROVIDER);
            next.active.insert(key.clone(), entry);
            next.revoked.remove(&key);
            next.meta.entries.insert(
                meta_key(&key),
                MetaEntry {
                    plugin_id: plugin_id.to_string(),
                    plugin_version: plugin_version.to_string(),
                    scope: validated.scope,
                    scope_digest: validated.scope_digest,
                    tier: validated.tier,
                    granted_by,
                    granted_at: now,
                    expires_at,
                },
            );
            next.meta.revoked_entries.remove(&meta_key(&key));
            next.revision = next.revision.saturating_add(1);
            self.persist_and_commit(&mut state, next)?;
        }

        active_grant(&state, &key, now)
            .ok_or_else(|| KernelError::Config("grant was not persisted".into()))
    }

    /// All grants for one plugin across versions, or all plugins (plugin
    /// permission entries only, active and revoked), shaped exactly like
    /// `GrantStore::list` so `capability_report` and old callers keep working.
    pub fn list(&self, plugin_id: Option<&str>) -> Result<Vec<CapabilityGrant>> {
        let state = self.lock()?;
        let now = now_secs();
        let mut grants = Vec::new();
        for key in state.active.keys() {
            let Some((id, _)) = parse_plugin_subject(&key.0) else {
                continue;
            };
            if key.2 != HOST_PROVIDER {
                continue;
            }
            if plugin_id.is_some_and(|wanted| wanted != id) {
                continue;
            }
            if let Some(grant) = active_grant(&state, key, now) {
                grants.push(grant);
            }
        }
        for key in state.revoked.keys() {
            let Some((id, token)) = parse_plugin_subject(&key.0) else {
                continue;
            };
            if key.2 != HOST_PROVIDER {
                continue;
            }
            if plugin_id.is_some_and(|wanted| wanted != id) {
                continue;
            }
            let tombstone = state.meta.revoked_entries.get(&meta_key(key));
            let version = tombstone
                .and_then(|entry| entry.plugin_version.clone())
                .unwrap_or(token);
            let revoked_at = tombstone.map(|entry| entry.revoked_at).unwrap_or(0);
            grants.push(CapabilityGrant {
                id: synthetic_id(key),
                plugin_id: id,
                plugin_version: version,
                capability: key.1.clone(),
                scope: Value::Null,
                scope_digest: String::new(),
                tier: 0,
                granted_by: None,
                granted_at: revoked_at,
                expires_at: None,
                revoked_at: Some(revoked_at),
            });
        }
        grants.sort_by(|left, right| {
            left.plugin_id
                .cmp(&right.plugin_id)
                .then(left.capability.cmp(&right.capability))
                .then(left.plugin_version.cmp(&right.plugin_version))
        });
        Ok(grants)
    }

    /// Active (not revoked, not expired) grants for one plugin version.
    ///
    /// A plugin permission whose metadata is missing/invalid is *not* listed:
    /// without an approved scope the broker cannot safely enforce it, so the
    /// host treats it as requiring a fresh grant.
    pub fn active(&self, plugin_id: &str, plugin_version: &str) -> Result<Vec<CapabilityGrant>> {
        let now = now_secs();
        let state = self.lock()?;
        let subject = plugin_subject(plugin_id, plugin_version)?;
        let mut grants = Vec::new();
        for key in state.active.keys() {
            if key.0 != subject || key.2 != HOST_PROVIDER {
                continue;
            }
            let Some(grant) = active_grant(&state, key, now) else {
                continue;
            };
            // The subject is only the version *token* (`0.1.0+build` and
            // `0.1.0_build` share one). Never authorize a caller that asked for
            // one original version with a grant recorded for another.
            if grant.is_active_at(now) && grant.plugin_version == plugin_version {
                grants.push(grant);
            }
        }
        grants.sort_by(|left, right| left.capability.cmp(&right.capability));
        Ok(grants)
    }

    pub fn is_active(
        &self,
        plugin_id: &str,
        plugin_version: &str,
        capability: &str,
    ) -> Result<bool> {
        let subject = plugin_subject(plugin_id, plugin_version)?;
        let key: GrantKey = (subject, capability.to_string(), HOST_PROVIDER.to_string());
        let now = now_secs();
        let state = self.lock()?;
        Ok(active_grant(&state, &key, now)
            .is_some_and(|grant| grant.plugin_version == plugin_version && grant.is_active_at(now)))
    }

    /// Revoke a capability for one plugin across every recorded version.
    ///
    /// Mirrors `GrantStore::revoke`: it ignores the version argument, revokes
    /// every published version that has a row for this capability, and writes
    /// durable tombstones so rolling back to an older package does not revive a
    /// withdrawn permission. Explicitly granting a version again clears only
    /// that version's tombstone.
    ///
    /// Returns `true` when at least one active grant was withdrawn (or a
    /// tombstone had to be created for an existing revoked row), matching the
    /// old store's "changed" answer closely enough for API callers.
    pub fn revoke(&self, plugin_id: &str, _plugin_version: &str, capability: &str) -> Result<bool> {
        if plugin_id.trim().is_empty() {
            return Err(KernelError::InvalidInput("plugin id is required".into()));
        }
        let now = now_secs();
        let mut state = self.lock_for_write()?;
        let mut next = state.clone();

        // Every version that currently has a row for this plugin+capability.
        let mut keys: BTreeSet<GrantKey> = BTreeSet::new();
        for key in next.active.keys().chain(next.revoked.keys()) {
            if key.1 != capability || key.2 != HOST_PROVIDER {
                continue;
            }
            if parse_plugin_subject(&key.0).is_some_and(|(id, _)| id == plugin_id) {
                keys.insert(key.clone());
            }
        }

        let mut changed = false;
        for key in keys {
            let original_version = next
                .meta
                .entries
                .get(&meta_key(&key))
                .map(|meta| meta.plugin_version.clone());
            if next.active.remove(&key).is_some() {
                changed = true;
            }
            next.meta.entries.remove(&meta_key(&key));
            let meta_slot = meta_key(&key);
            if !next.revoked.contains_key(&key) {
                next.revoked
                    .insert(key.clone(), GrantEntry::new(&key.0, &key.1, &key.2));
                changed = true;
            }
            match next.meta.revoked_entries.entry(meta_slot) {
                Entry::Vacant(slot) => {
                    slot.insert(Tombstone {
                        revoked_at: now,
                        plugin_id: Some(plugin_id.to_string()),
                        // Keep the original version when it is known (normal
                        // active -> revoke path). `None` means "unknown", which
                        // is treated conservatively by the collision check; the
                        // token fallback is only applied when *displaying*.
                        plugin_version: original_version,
                    });
                    changed = true;
                }
                Entry::Occupied(mut slot) => {
                    let tombstone = slot.get_mut();
                    if tombstone.plugin_id.is_none() {
                        tombstone.plugin_id = Some(plugin_id.to_string());
                    }
                    if tombstone.plugin_version.is_none() && original_version.is_some() {
                        tombstone.plugin_version = original_version;
                    }
                }
            }
        }

        if changed {
            next.revision = next.revision.saturating_add(1);
            self.persist_and_commit(&mut state, next)?;
        }
        Ok(changed)
    }

    /// Grant a T17 service authorization triple directly (no plugin metadata).
    /// This is the entry shape T17's own `grant`/`check_access` understands.
    pub fn grant_service(
        &self,
        subject: &str,
        capability: &str,
        provider: &str,
    ) -> Result<GrantChange> {
        validate_triple(subject, capability, provider)?;
        let key: GrantKey = (
            subject.to_string(),
            capability.to_string(),
            provider.to_string(),
        );
        let mut state = self.lock_for_write()?;
        let mut next = state.clone();
        let already_active = next.active.contains_key(&key) && !next.revoked.contains_key(&key);
        if !already_active {
            next.active
                .insert(key.clone(), GrantEntry::new(subject, capability, provider));
            next.revoked.remove(&key);
            next.meta.revoked_entries.remove(&meta_key(&key));
            next.revision = next.revision.saturating_add(1);
            self.persist_and_commit(&mut state, next)?;
        }
        Ok(GrantChange {
            changed: !already_active,
            revision: state.revision,
            subject: subject.to_string(),
            capability: capability.to_string(),
            provider: provider.to_string(),
        })
    }

    /// Revoke a T17 service authorization triple (durable tombstone).
    pub fn revoke_service(
        &self,
        subject: &str,
        capability: &str,
        provider: &str,
    ) -> Result<GrantChange> {
        validate_triple(subject, capability, provider)?;
        let key: GrantKey = (
            subject.to_string(),
            capability.to_string(),
            provider.to_string(),
        );
        let mut state = self.lock_for_write()?;
        let mut next = state.clone();
        let was_active = next.active.remove(&key).is_some();
        let already_revoked = next.revoked.contains_key(&key);
        let changed = was_active || !already_revoked;
        if changed {
            next.revoked
                .insert(key.clone(), GrantEntry::new(subject, capability, provider));
            next.meta.revoked_entries.remove(&meta_key(&key));
            next.revision = next.revision.saturating_add(1);
            self.persist_and_commit(&mut state, next)?;
        }
        Ok(GrantChange {
            changed,
            revision: state.revision,
            subject: subject.to_string(),
            capability: capability.to_string(),
            provider: provider.to_string(),
        })
    }

    /// Evaluate an access request against the ledger and the host's current
    /// provider set, following the T17 decision order and reasons for service
    /// authorizations, and adding the host-side plugin-permission category
    /// (`provider = core` + host capability catalog).
    ///
    /// `device:<id>` subjects follow the T17 model in which the device must
    /// also report/select the capability; 18a does not wire device reporting, so
    /// such requests are reported as `device-selection-required` (never
    /// allowed) with T17/T20 left to connect the device table.
    pub fn check_access(
        &self,
        subject: &str,
        capability: &str,
        provider: &str,
        active_providers: &[ActiveProvider],
    ) -> Result<AccessDecision> {
        validate_triple(subject, capability, provider)?;
        let key: GrantKey = (
            subject.to_string(),
            capability.to_string(),
            provider.to_string(),
        );
        let state = self.lock()?;
        let plugin_permission = parse_plugin_subject(subject).is_some()
            && provider == HOST_PROVIDER
            && capability::descriptor(capability).is_some();
        let provider_active = if plugin_permission {
            // The host itself provides its capability catalog (`core`).
            true
        } else {
            active_providers.iter().any(|candidate| {
                candidate.id == provider && candidate.provides.iter().any(|name| name == capability)
            })
        };
        let ledger_state = if state.active.contains_key(&key) {
            "granted"
        } else if state.revoked.contains_key(&key) {
            "revoked"
        } else {
            "missing"
        };
        let device_subject = subject.starts_with("device:");
        let now = now_secs();
        let mut allowed = false;
        let reason: &'static str;

        if !provider_active {
            reason = "provider-not-active";
        } else if device_subject {
            reason = "device-selection-required";
        } else if ledger_state == "revoked" {
            reason = "grant-revoked";
        } else if ledger_state == "missing" {
            reason = "not-granted";
        } else if plugin_permission {
            match active_grant(&state, &key, now) {
                None => {
                    // Active in grants.json but metadata is missing/invalid: the
                    // approved scope is unknown, so the host conservatively
                    // refuses and asks for a re-grant.
                    reason = "grant-metadata-missing";
                }
                Some(grant) if !grant.is_active_at(now) => {
                    reason = "grant-expired";
                }
                Some(_) => {
                    allowed = true;
                    reason = "granted";
                }
            }
        } else {
            allowed = true;
            reason = "granted";
        }

        Ok(AccessDecision {
            subject: subject.to_string(),
            capability: capability.to_string(),
            provider: provider.to_string(),
            provider_active,
            ledger: ledger_state,
            granted: ledger_state == "granted",
            allowed,
            reason,
        })
    }

    /// One-time, read-only import of the legacy `plugin_grants` table.
    ///
    /// * Only runs on a fresh ledger (no entries and no `importedFrom` marker);
    ///   otherwise it reports `already-imported` / `ledger-not-empty` and writes
    ///   nothing. The legacy table is never modified.
    /// * Rows with `revoked_at IS NOT NULL` become `revoked` tombstones, active
    ///   rows become `active` + metadata.
    /// * Rows with an invalid plugin id, version token or scope are rejected and
    ///   reported (never silently renamed or repaired).
    /// * Writes are atomic and roll back both files if the second replace fails;
    ///   the legacy table is untouched on failure.
    pub fn import_legacy_grants(&self, db: &Database) -> Result<LegacyImportReport> {
        {
            let state = self.lock()?;
            if state.meta.imported_from.is_some() {
                return Ok(LegacyImportReport::skipped("already-imported", &state));
            }
            if !state.active.is_empty() || !state.revoked.is_empty() {
                return Ok(LegacyImportReport::skipped("ledger-not-empty", &state));
            }
        }

        let rows = read_legacy_rows(db)?;
        let table_present = rows.is_some();
        let rows = rows.unwrap_or_default();
        let now = now_secs();

        let mut state = self.lock_for_write()?;
        let mut next = state.clone();
        let mut rejected = Vec::new();
        let mut imported = 0usize;
        let mut imported_active = 0usize;
        let mut imported_revoked = 0usize;
        let mut versions_by_subject: BTreeMap<String, (String, String)> = BTreeMap::new();

        for row in &rows {
            match map_legacy_row(row, now) {
                Ok(mapped) => {
                    // Reject a version-token collision rather than merging two
                    // different versions into one subject.
                    if let Some((previous_id, previous_version)) =
                        versions_by_subject.get(&mapped.subject)
                    {
                        if previous_id != &mapped.plugin_id
                            || previous_version != &mapped.plugin_version
                        {
                            rejected.push(LegacyRejection {
                                plugin_id: row.plugin_id.clone(),
                                plugin_version: row.plugin_version.clone(),
                                capability: row.capability.clone(),
                                reason: format!(
                                    "version-token collision with {}@{}",
                                    previous_id, previous_version
                                ),
                            });
                            continue;
                        }
                    }
                    versions_by_subject.insert(
                        mapped.subject.clone(),
                        (mapped.plugin_id.clone(), mapped.plugin_version.clone()),
                    );
                    let key: GrantKey = (
                        mapped.subject.clone(),
                        mapped.capability.clone(),
                        HOST_PROVIDER.to_string(),
                    );
                    let entry = GrantEntry::new(&mapped.subject, &mapped.capability, HOST_PROVIDER);
                    if let Some(revoked_at) = mapped.revoked_at {
                        next.revoked.insert(key.clone(), entry);
                        next.meta.revoked_entries.insert(
                            meta_key(&key),
                            Tombstone {
                                revoked_at,
                                plugin_id: Some(mapped.plugin_id.clone()),
                                plugin_version: Some(mapped.plugin_version.clone()),
                            },
                        );
                        imported_revoked += 1;
                    } else {
                        next.active.insert(key.clone(), entry);
                        next.meta.entries.insert(
                            meta_key(&key),
                            MetaEntry {
                                plugin_id: mapped.plugin_id.clone(),
                                plugin_version: mapped.plugin_version.clone(),
                                scope: mapped.scope,
                                scope_digest: mapped.scope_digest,
                                tier: mapped.tier,
                                granted_by: mapped.granted_by,
                                granted_at: mapped.granted_at,
                                expires_at: mapped.expires_at,
                            },
                        );
                        imported_active += 1;
                    }
                    imported += 1;
                }
                Err(reason) => rejected.push(LegacyRejection {
                    plugin_id: row.plugin_id.clone(),
                    plugin_version: row.plugin_version.clone(),
                    capability: row.capability.clone(),
                    reason,
                }),
            }
        }

        if imported > 0 {
            next.revision = next.revision.saturating_add(1);
        }
        next.meta.imported_from = Some(ImportedFrom {
            table: "plugin_grants".to_string(),
            at: now,
            rows: rows.len(),
            imported,
            active: imported_active,
            revoked: imported_revoked,
            rejected: rejected.len(),
        });
        self.persist_and_commit(&mut state, next)?;

        Ok(LegacyImportReport {
            status: "imported",
            table_present,
            imported,
            active: imported_active,
            revoked: imported_revoked,
            rejected,
            revision: state.revision,
        })
    }

    /// Import the legacy table only when the ledger is untouched; convenient
    /// for a host startup hook. Returns the report of what happened.
    pub fn import_legacy_if_needed(&self, db: &Database) -> Result<LegacyImportReport> {
        self.import_legacy_grants(db)
    }

    fn lock_file_path(&self) -> PathBuf {
        self.grants_path.with_file_name(format!(
            "{}.lock",
            self.grants_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "grants.json".to_string())
        ))
    }

    fn open_lock_file(&self, create_parent: bool) -> Result<File> {
        let lock_path = self.lock_file_path();
        if create_parent {
            let parent = lock_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            fs::create_dir_all(parent).map_err(|error| {
                KernelError::Config(format!(
                    "cannot create ledger lock directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| {
                KernelError::Config(format!(
                    "cannot open ledger lock {}: {error}",
                    lock_path.display()
                ))
            })?;
        fs4::fs_std::FileExt::lock_exclusive(&file).map_err(|error| {
            KernelError::Config(format!(
                "cannot lock ledger {}: {error}",
                lock_path.display()
            ))
        })?;
        Ok(file)
    }

    fn lock(&self) -> Result<LedgerGuard<'_>> {
        let mut state = self
            .inner
            .lock()
            .map_err(|_| KernelError::LockPoisoned("host grant ledger".into()))?;
        // Reads on a never-created ledger must not create the user directory.
        // Once either ledger file exists, serialize and reload under the file
        // lock; a writer uses lock_for_write(), which also creates the lock on
        // the very first grant.
        let file_lock = if self.grants_path.exists() || self.meta_path.exists() {
            let file = self.open_lock_file(false)?;
            *state = load_state(&self.grants_path, &self.meta_path)?;
            Some(file)
        } else {
            None
        };
        Ok(LedgerGuard {
            state,
            _file_lock: file_lock,
        })
    }

    fn lock_for_write(&self) -> Result<LedgerGuard<'_>> {
        let mut state = self
            .inner
            .lock()
            .map_err(|_| KernelError::LockPoisoned("host grant ledger".into()))?;
        let file = self.open_lock_file(true)?;
        *state = load_state(&self.grants_path, &self.meta_path)?;
        Ok(LedgerGuard {
            state,
            _file_lock: Some(file),
        })
    }

    fn persist_and_commit(&self, state: &mut LedgerState, next: LedgerState) -> Result<()> {
        self.persist(&next)?;
        *state = next;
        Ok(())
    }

    fn persist(&self, state: &LedgerState) -> Result<()> {
        let grants_bytes = canonical_bytes(&grants_value(state))?;
        let meta_value = serde_json::to_value(meta_doc_of(state)).map_err(|error| {
            KernelError::Config(format!("cannot encode grant metadata: {error}"))
        })?;
        let meta_bytes = canonical_bytes(&meta_value)?;
        let journal = json!({
            "schema": GRANT_JOURNAL_SCHEMA,
            "grants": grants_value(state),
            "meta": meta_value,
        });
        let journal_bytes = canonical_bytes(&journal)?;
        let journal_path = self.grants_path.with_file_name(JOURNAL_FILE);
        // The journal is the commit record. It is atomically created before
        // either target file, so a crash between the two target writes is
        // recovered on the next load instead of losing a revocation.
        atomic_write(&journal_path, &journal_bytes)?;
        atomic_write(&self.grants_path, &grants_bytes)?;
        atomic_write(&self.meta_path, &meta_bytes)?;
        let _ = fs::remove_file(&journal_path);
        Ok(())
    }
}

/// Raw T17-shaped ledger snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct GrantLedgerSnapshot {
    pub schema: &'static str,
    pub revision: u64,
    pub active: Vec<GrantEntry>,
    pub revoked: Vec<GrantEntry>,
    pub imported_from: Option<ImportedFrom>,
}

/// Result of granting/revoking a service triple.
#[derive(Debug, Clone, Serialize)]
pub struct GrantChange {
    pub changed: bool,
    pub revision: u64,
    pub subject: String,
    pub capability: String,
    pub provider: String,
}

/// One provider active in the host view, used by [`HostGrantLedger::check_access`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveProvider {
    pub id: String,
    pub provides: Vec<String>,
}

impl ActiveProvider {
    pub fn new(id: &str, provides: &[&str]) -> Self {
        Self {
            id: id.to_string(),
            provides: provides.iter().map(|name| (*name).to_string()).collect(),
        }
    }
}

/// Result of a host-side access check. Field names follow T17's dict so
/// evidence/tools can compare the two directly.
#[derive(Debug, Clone, Serialize)]
pub struct AccessDecision {
    pub subject: String,
    pub capability: String,
    pub provider: String,
    pub provider_active: bool,
    pub ledger: &'static str,
    pub granted: bool,
    pub allowed: bool,
    pub reason: &'static str,
}

/// Report of a legacy `plugin_grants` import.
#[derive(Debug, Clone, Serialize)]
pub struct LegacyImportReport {
    pub status: &'static str,
    pub table_present: bool,
    pub imported: usize,
    pub active: usize,
    pub revoked: usize,
    pub rejected: Vec<LegacyRejection>,
    pub revision: u64,
}

impl LegacyImportReport {
    fn skipped(status: &'static str, state: &LedgerState) -> Self {
        let marker = state.meta.imported_from.clone();
        Self {
            status,
            table_present: true,
            imported: 0,
            active: marker.as_ref().map(|entry| entry.active).unwrap_or(0),
            revoked: marker.as_ref().map(|entry| entry.revoked).unwrap_or(0),
            rejected: Vec::new(),
            revision: state.revision,
        }
    }
}

/// One legacy row that could not be imported, with the reason.
#[derive(Debug, Clone, Serialize)]
pub struct LegacyRejection {
    pub plugin_id: String,
    pub plugin_version: String,
    pub capability: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
struct LegacyRow {
    plugin_id: String,
    plugin_version: String,
    capability: String,
    scope_json: Option<String>,
    granted_by: Option<i64>,
    granted_at: i64,
    expires_at: Option<i64>,
    revoked_at: Option<i64>,
}

struct MappedLegacy {
    subject: String,
    plugin_id: String,
    plugin_version: String,
    capability: String,
    scope: Value,
    scope_digest: String,
    tier: u8,
    granted_by: Option<i64>,
    granted_at: i64,
    expires_at: Option<i64>,
    revoked_at: Option<i64>,
}

fn map_legacy_row(row: &LegacyRow, _now: i64) -> std::result::Result<MappedLegacy, String> {
    if !valid_id(&row.plugin_id) {
        return Err("invalid plugin id for T17 subject/provider charset".to_string());
    }
    if row.plugin_version.trim().is_empty() {
        return Err("empty plugin version".to_string());
    }
    let subject =
        plugin_subject(&row.plugin_id, &row.plugin_version).map_err(|error| error.to_string())?;
    let scope = match row.scope_json.as_deref() {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(raw)
            .map_err(|error| format!("invalid scope_json: {error}"))?,
        _ => Value::Null,
    };
    let validated = capability::validate_request(&CapabilityRequest {
        name: row.capability.clone(),
        scope,
    })
    .map_err(|error| format!("invalid capability/scope: {error}"))?;
    Ok(MappedLegacy {
        subject,
        plugin_id: row.plugin_id.clone(),
        plugin_version: row.plugin_version.clone(),
        capability: row.capability.clone(),
        scope: validated.scope,
        scope_digest: validated.scope_digest,
        tier: validated.tier,
        granted_by: row.granted_by,
        granted_at: row.granted_at,
        expires_at: row.expires_at,
        revoked_at: row.revoked_at,
    })
}

fn read_legacy_rows(db: &Database) -> Result<Option<Vec<LegacyRow>>> {
    db.with_read(|connection| {
        let present: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'plugin_grants'",
            [],
            |row| row.get(0),
        )?;
        if present == 0 {
            return Ok(None);
        }
        let mut statement = connection.prepare(
            "SELECT plugin_id, plugin_version, capability, scope_json, granted_by,
                    granted_at, expires_at, revoked_at
             FROM plugin_grants
             ORDER BY plugin_id, capability, plugin_version",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(LegacyRow {
                    plugin_id: row.get(0)?,
                    plugin_version: row.get(1)?,
                    capability: row.get(2)?,
                    scope_json: row.get(3)?,
                    granted_by: row.get(4)?,
                    granted_at: row.get(5)?,
                    expires_at: row.get(6)?,
                    revoked_at: row.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Some(rows))
    })
}

/// T17 `grants.json` document from ledger state.
fn grants_value(state: &LedgerState) -> Value {
    let active: Vec<Value> = state.active.values().map(GrantEntry::value).collect();
    let revoked: Vec<Value> = state.revoked.values().map(GrantEntry::value).collect();
    json!({
        "schema": GRANT_LEDGER_SCHEMA,
        "revision": state.revision,
        "active": active,
        "revoked": revoked,
    })
}

fn meta_doc_of(state: &LedgerState) -> MetaDoc {
    let mut entries = BTreeMap::new();
    for (raw_key, meta) in &state.meta.entries {
        if key_from_meta_key(raw_key).is_some_and(|key| state.active.contains_key(&key)) {
            entries.insert(raw_key.clone(), meta.clone());
        }
    }
    let mut revoked_entries = BTreeMap::new();
    for (raw_key, tombstone) in &state.meta.revoked_entries {
        if key_from_meta_key(raw_key).is_some_and(|key| state.revoked.contains_key(&key)) {
            revoked_entries.insert(raw_key.clone(), tombstone.clone());
        }
    }
    MetaDoc {
        schema: GRANT_META_SCHEMA.to_string(),
        revision: state.revision,
        entries,
        revoked_entries,
        imported_from: state.meta.imported_from.clone(),
    }
}

pub fn canonical_bytes(value: &Value) -> Result<Vec<u8>> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|error| KernelError::Config(format!("cannot encode ledger JSON: {error}")))?;
    text.push('\n');
    Ok(text.into_bytes())
}

fn load_state(grants_path: &Path, meta_path: &Path) -> Result<LedgerState> {
    let journal_path = grants_path.with_file_name(JOURNAL_FILE);
    let (revision, active, revoked, mut meta) = if journal_path.is_file() {
        let bytes = fs::read(&journal_path).map_err(|error| {
            KernelError::Config(format!(
                "cannot read grant journal {}: {error}",
                journal_path.display()
            ))
        })?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            KernelError::Config(format!(
                "grant journal {} is not valid JSON: {error}",
                journal_path.display()
            ))
        })?;
        if value.get("schema").and_then(Value::as_str) != Some(GRANT_JOURNAL_SCHEMA) {
            return Err(KernelError::Config(format!(
                "grant journal {} has an unexpected schema",
                journal_path.display()
            )));
        }
        let grants = value.get("grants").ok_or_else(|| {
            KernelError::Config(format!(
                "grant journal {} has no grants document",
                journal_path.display()
            ))
        })?;
        let meta_value = value.get("meta").ok_or_else(|| {
            KernelError::Config(format!(
                "grant journal {} has no metadata document",
                journal_path.display()
            ))
        })?;
        let (revision, active, revoked) = parse_grants_value(grants, &journal_path)?;
        let meta: MetaDoc = serde_json::from_value(meta_value.clone()).map_err(|error| {
            KernelError::Config(format!(
                "grant journal {} metadata is invalid: {error}",
                journal_path.display()
            ))
        })?;
        if meta.schema != GRANT_META_SCHEMA {
            return Err(KernelError::Config(format!(
                "grant journal {} metadata has an unexpected schema",
                journal_path.display()
            )));
        }
        // Complete the interrupted two-file commit from the authoritative
        // journal before anyone (including old T17 tooling) can read the
        // half-written target files.
        atomic_write(grants_path, &canonical_bytes(grants)?)?;
        atomic_write(meta_path, &canonical_bytes(meta_value)?)?;
        let _ = fs::remove_file(&journal_path);
        (revision, active, revoked, meta)
    } else {
        let (revision, active, revoked) = if grants_path.is_file() {
            let bytes = fs::read(grants_path).map_err(|error| {
                KernelError::Config(format!(
                    "cannot read grant ledger {}: {error}",
                    grants_path.display()
                ))
            })?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                KernelError::Config(format!(
                    "grant ledger {} is not valid JSON: {error}",
                    grants_path.display()
                ))
            })?;
            parse_grants_value(&value, grants_path)?
        } else {
            (0, BTreeMap::new(), BTreeMap::new())
        };
        let meta = if meta_path.is_file() {
            let bytes = fs::read(meta_path).map_err(|error| {
                KernelError::Config(format!(
                    "cannot read grant metadata {}: {error}",
                    meta_path.display()
                ))
            })?;
            let doc: MetaDoc = serde_json::from_slice(&bytes).map_err(|error| {
                KernelError::Config(format!(
                    "grant metadata {} is not valid: {error}",
                    meta_path.display()
                ))
            })?;
            if doc.schema != GRANT_META_SCHEMA {
                return Err(KernelError::Config(format!(
                    "grant metadata {} has unexpected schema {:?}",
                    meta_path.display(),
                    doc.schema
                )));
            }
            doc
        } else {
            MetaDoc::default()
        };
        if meta.revision > revision {
            return Err(KernelError::Config(format!(
                "grant metadata {} is newer (revision {}) than grants {} (revision {}); \
                 refusing to report active grants from a half-written commit",
                meta_path.display(),
                meta.revision,
                grants_path.display(),
                revision
            )));
        }
        (revision, active, revoked, meta)
    };

    // Metadata is only an attribute store: keep entries that belong to active
    // plugin permissions and still validate against the current capability
    // schema. Anything stale or invalid is dropped (conservative: not granted).
    //
    // If T17 tooling (or another writer that only touches `grants.json`) moves
    // a plugin permission from `active` to `revoked`, the old metadata entry is
    // no longer active. Carry its original version into `revokedEntries` so the
    // token-collision check and an explicit re-grant of that version keep
    // working; the revocation time is unknown to T17, so it is recorded as 0.
    let mut carried_tombstones = Vec::new();
    for (raw_key, entry) in &meta.entries {
        let Some(key) = key_from_meta_key(raw_key) else {
            continue;
        };
        if !revoked.contains_key(&key)
            || key.2 != HOST_PROVIDER
            || meta.revoked_entries.contains_key(raw_key)
        {
            continue;
        }
        let Some((plugin_id, token)) = parse_plugin_subject(&key.0) else {
            continue;
        };
        if entry.plugin_id != plugin_id || version_token(&entry.plugin_version) != token {
            continue;
        }
        carried_tombstones.push((
            raw_key.clone(),
            Tombstone {
                revoked_at: 0,
                plugin_id: Some(entry.plugin_id.clone()),
                plugin_version: Some(entry.plugin_version.clone()),
            },
        ));
    }
    for (raw_key, tombstone) in carried_tombstones {
        meta.revoked_entries.entry(raw_key).or_insert(tombstone);
    }
    meta.entries.retain(|raw_key, entry| {
        let Some(key) = key_from_meta_key(raw_key) else {
            return false;
        };
        if !active.contains_key(&key) || key.2 != HOST_PROVIDER {
            return false;
        }
        let Some((plugin_id, token)) = parse_plugin_subject(&key.0) else {
            return false;
        };
        if entry.plugin_id != plugin_id || version_token(&entry.plugin_version) != token {
            return false;
        }
        validate_stored_meta(&key.1, entry).is_ok()
    });
    meta.revoked_entries.retain(|raw_key, _| {
        key_from_meta_key(raw_key).is_some_and(|key| revoked.contains_key(&key))
    });
    meta.schema = GRANT_META_SCHEMA.to_string();
    meta.revision = revision;

    Ok(LedgerState {
        revision,
        active,
        revoked,
        meta,
    })
}

fn parse_grants_value(value: &Value, path: &Path) -> Result<(u64, GrantMap, GrantMap)> {
    let invalid = |message: String| {
        KernelError::Config(format!(
            "invalid grant ledger {}: {message}",
            path.display()
        ))
    };
    let object = value
        .as_object()
        .ok_or_else(|| invalid("top level must be an object".to_string()))?;
    match object.get("schema").and_then(Value::as_str) {
        Some(schema) if schema == GRANT_LEDGER_SCHEMA => {}
        other => {
            return Err(invalid(format!(
                "schema must be {GRANT_LEDGER_SCHEMA:?}, found {other:?}"
            )))
        }
    }
    let revision = object
        .get("revision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("revision must be a non-negative integer".to_string()))?;
    let active = parse_grant_list(object.get("active"), "active", &invalid)?;
    let revoked = parse_grant_list(object.get("revoked"), "revoked", &invalid)?;
    if active.keys().any(|key| revoked.contains_key(key)) {
        return Err(invalid(
            "a grant cannot be both active and revoked".to_string(),
        ));
    }
    Ok((revision, active, revoked))
}

fn parse_grant_list(
    raw: Option<&Value>,
    context: &str,
    invalid: &impl Fn(String) -> KernelError,
) -> Result<GrantMap> {
    let items = raw
        .and_then(Value::as_array)
        .ok_or_else(|| invalid(format!("{context} must be a list")))?;
    let mut entries = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        let object = item
            .as_object()
            .ok_or_else(|| invalid(format!("{context}[{index}] must be an object")))?;
        if object.len() != 3
            || !object.contains_key("subject")
            || !object.contains_key("capability")
            || !object.contains_key("provider")
        {
            return Err(invalid(format!(
                "{context}[{index}] must contain exactly subject, capability and provider"
            )));
        }
        let subject = object["subject"]
            .as_str()
            .ok_or_else(|| invalid(format!("{context}[{index}].subject must be a string")))?;
        let capability = object["capability"]
            .as_str()
            .ok_or_else(|| invalid(format!("{context}[{index}].capability must be a string")))?;
        let provider = object["provider"]
            .as_str()
            .ok_or_else(|| invalid(format!("{context}[{index}].provider must be a string")))?;
        if !valid_subject(subject) {
            return Err(invalid(format!(
                "{context}[{index}] has invalid subject {subject:?}"
            )));
        }
        if !valid_capability(capability) {
            return Err(invalid(format!(
                "{context}[{index}] has invalid capability {capability:?}"
            )));
        }
        if !valid_id(provider) {
            return Err(invalid(format!(
                "{context}[{index}] has invalid provider {provider:?}"
            )));
        }
        let entry = GrantEntry::new(subject, capability, provider);
        entries.insert(
            (
                entry.subject.clone(),
                entry.capability.clone(),
                entry.provider.clone(),
            ),
            entry,
        );
    }
    Ok(entries)
}

/// Build the `CapabilityGrant` view of an active ledger entry, or `None` when
/// its metadata is missing or no longer valid (conservative: not granted).
fn active_grant(state: &LedgerState, key: &GrantKey, _now: i64) -> Option<CapabilityGrant> {
    let entry = state.active.get(key)?;
    let meta = state.meta.entries.get(&meta_key(key))?;
    let (plugin_id, token) = parse_plugin_subject(&entry.subject)?;
    if meta.plugin_id != plugin_id || version_token(&meta.plugin_version) != token {
        return None;
    }
    if entry.provider != HOST_PROVIDER {
        return None;
    }
    let validated = validate_stored_meta(&entry.capability, meta).ok()?;
    Some(CapabilityGrant {
        id: synthetic_id(key),
        plugin_id,
        plugin_version: meta.plugin_version.clone(),
        capability: entry.capability.clone(),
        scope: validated.scope,
        scope_digest: validated.scope_digest,
        tier: validated.tier,
        granted_by: meta.granted_by,
        granted_at: meta.granted_at,
        expires_at: meta.expires_at,
        revoked_at: None,
    })
}

fn validate_stored_meta(
    capability: &str,
    meta: &MetaEntry,
) -> std::result::Result<capability::ValidatedCapability, String> {
    let validated = capability::validate_request(&CapabilityRequest {
        name: capability.to_string(),
        scope: meta.scope.clone(),
    })
    .map_err(|error| error.to_string())?;
    if validated.scope_digest != meta.scope_digest {
        return Err("scope digest no longer matches the stored scope".to_string());
    }
    if validated.tier != meta.tier {
        return Err("tier no longer matches the current capability schema".to_string());
    }
    Ok(validated)
}

/// Stable non-persistent id for a grant triple (the old DB used row ids; the
/// file ledger has no rows, so ids are derived from the triple).
fn synthetic_id(key: &GrantKey) -> i64 {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(key.0.as_bytes());
    hasher.update(b"|");
    hasher.update(key.1.as_bytes());
    hasher.update(b"|");
    hasher.update(key.2.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    // Positive, non-zero ids keep JSON/UI consumers that expect an integer happy.
    (i64::from_be_bytes(bytes) & 0x7fff_ffff_ffff_ffff).max(1)
}

fn ensure_no_token_collision(
    state: &LedgerState,
    subject: &str,
    plugin_version: &str,
) -> Result<()> {
    let token = version_token(plugin_version);
    let mut known_versions: BTreeSet<String> = BTreeSet::new();
    // Active grants keep their original version in `meta.entries`.
    for (raw_key, meta) in &state.meta.entries {
        if key_from_meta_key(raw_key).is_some_and(|key| key.0 == subject) {
            known_versions.insert(meta.plugin_version.clone());
        }
    }
    // Revoked grants keep it in `meta.revokedEntries`. This is the F2 case:
    // revoking `0.1.0+build` removes `meta.entries` but must still block
    // granting `0.1.0_build` (same token, different original version).
    for (raw_key, tombstone) in &state.meta.revoked_entries {
        if key_from_meta_key(raw_key).is_none_or(|key| key.0 != subject) {
            continue;
        }
        if let Some(version) = &tombstone.plugin_version {
            known_versions.insert(version.clone());
        }
    }
    for known in &known_versions {
        if known != plugin_version {
            return Err(KernelError::InvalidInput(format!(
                "plugin version {:?} maps to the same T17 version token as {:?}; refusing to merge grants",
                plugin_version, known
            )));
        }
    }
    // A subject can exist without any recorded original version (a T17-written
    // file, or metadata that was lost). If the requested version is not
    // literally the token, granting it could silently take over an unknown
    // original version, so refuse it. Re-granting the raw token itself is
    // allowed: that is the only unambiguous repair for such entries.
    let subject_present = state
        .active
        .keys()
        .chain(state.revoked.keys())
        .any(|key| key.0 == subject);
    if known_versions.is_empty() && subject_present && plugin_version != token {
        return Err(KernelError::InvalidInput(format!(
            "plugin version {:?} maps to the same T17 version token as an existing grant with an unknown original version; refusing to merge grants",
            plugin_version
        )));
    }
    Ok(())
}

/// Convert a semver-ish plugin version into the T17 subject token: characters
/// outside `[A-Za-z0-9._-]` (for example `+build` metadata) become `_`. The
/// original version always stays in metadata.
pub fn version_token(version: &str) -> String {
    version
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Canonical T17 subject for a plugin permission: `plugin:<id>:<version-token>`.
pub fn plugin_subject(plugin_id: &str, plugin_version: &str) -> Result<String> {
    if !valid_id(plugin_id) {
        return Err(KernelError::InvalidInput(format!(
            "plugin id {plugin_id:?} is not valid for a T17 ledger subject"
        )));
    }
    let token = version_token(plugin_version);
    if token.is_empty() || token.len() > 128 || plugin_version.trim().is_empty() {
        return Err(KernelError::InvalidInput(format!(
            "plugin version {plugin_version:?} cannot be represented as a T17 version token"
        )));
    }
    Ok(format!("plugin:{plugin_id}:{token}"))
}

/// Parse `plugin:<id>:<version-token>` when the subject has that shape and a
/// valid plugin id; service subjects return `None`.
pub fn parse_plugin_subject(subject: &str) -> Option<(String, String)> {
    let rest = subject.strip_prefix("plugin:")?;
    let (plugin_id, token) = rest.split_once(':')?;
    if !valid_id(plugin_id) || token.is_empty() || token.len() > 128 {
        return None;
    }
    if !token
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return None;
    }
    Some((plugin_id.to_string(), token.to_string()))
}

/// T17 provider/capability charset: `^[a-z0-9][a-z0-9._-]*$`.
pub fn valid_id(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
}

pub fn valid_capability(value: &str) -> bool {
    valid_id(value)
}

/// T17 subject charset: `^[A-Za-z0-9][A-Za-z0-9:._-]*$`.
pub fn valid_subject(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '.' | '_' | '-'))
}

fn validate_triple(subject: &str, capability: &str, provider: &str) -> Result<()> {
    if !valid_subject(subject) {
        return Err(KernelError::InvalidInput(format!(
            "invalid grant subject {subject:?}"
        )));
    }
    if !valid_capability(capability) {
        return Err(KernelError::InvalidInput(format!(
            "invalid grant capability {capability:?}"
        )));
    }
    if !valid_id(provider) {
        return Err(KernelError::InvalidInput(format!(
            "invalid grant provider {provider:?}"
        )));
    }
    Ok(())
}

fn sibling_meta_path(grants_path: &Path) -> PathBuf {
    match grants_path.file_name().and_then(|name| name.to_str()) {
        Some(GRANTS_FILE) => grants_path.with_file_name(META_FILE),
        _ => {
            let name = grants_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| GRANTS_FILE.to_string());
            grants_path.with_file_name(format!("{name}.meta.json"))
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| {
        KernelError::Config(format!(
            "cannot create ledger directory {}: {error}",
            parent.display()
        ))
    })?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "grants".to_string());
    let temp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        {
            if path.exists() {
                let _ = fs::remove_file(path);
            }
        }
        fs::rename(&temp, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(KernelError::Config(format!(
            "cannot write {}: {error}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_subjects_use_version_tokens() {
        assert_eq!(
            plugin_subject("webdav", "0.1.0+build.7").unwrap(),
            "plugin:webdav:0.1.0_build.7"
        );
        assert_eq!(
            parse_plugin_subject("plugin:webdav:0.1.0_build.7"),
            Some(("webdav".into(), "0.1.0_build.7".into()))
        );
        assert_eq!(parse_plugin_subject("viewer"), None);
        assert_eq!(parse_plugin_subject("plugin:Bad:0.1.0"), None);
        assert!(plugin_subject("webdav", " ").is_err());
        assert!(plugin_subject("WebDAV", "0.1.0").is_err());
    }

    #[test]
    fn t17_charsets_are_enforced() {
        assert!(valid_subject("plugin:webdav:0.1.0"));
        assert!(valid_subject("viewer"));
        assert!(valid_subject("device:tv"));
        assert!(!valid_subject("-bad"));
        assert!(valid_id("storage.local"));
        assert!(valid_capability("storage.provider"));
        assert!(!valid_id("Storage.Provider"));
        assert!(!valid_id("has:colon"));
    }

    #[test]
    fn canonical_json_is_pretty_sorted_and_newline_terminated() {
        let value = json!({"b": 1, "a": [{"z": 2, "a": 1}]});
        let bytes = canonical_bytes(&value).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(
            text,
            "{\n  \"a\": [\n    {\n      \"a\": 1,\n      \"z\": 2\n    }\n  ],\n  \"b\": 1\n}\n"
        );
        assert!(!text.contains('\r'));
    }

    #[test]
    fn two_open_ledgers_do_not_lose_a_cross_handle_grant() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let first = HostGrantLedger::open(&data).unwrap();
        let second = HostGrantLedger::open(&data).unwrap();
        let one = first.clone();
        let two = second.clone();
        let left = std::thread::spawn(move || {
            one.grant(
                "plugin-a",
                "1.0.0",
                "net.fetch",
                json!({"hosts": ["nas.local"]}),
                None,
                None,
            )
            .unwrap();
        });
        let right = std::thread::spawn(move || {
            two.grant(
                "plugin-b",
                "1.0.0",
                "net.fetch",
                json!({"hosts": ["nas.local"]}),
                None,
                None,
            )
            .unwrap();
        });
        left.join().unwrap();
        right.join().unwrap();
        let grants = first.list(None).unwrap();
        assert!(
            grants.iter().any(|grant| grant.plugin_id == "plugin-a")
                && grants.iter().any(|grant| grant.plugin_id == "plugin-b"),
            "both concurrently opened ledgers must survive: {grants:?}"
        );
        assert_eq!(first.revision().unwrap(), 2);
        assert_eq!(second.revision().unwrap(), 2);
        assert!(first
            .grants_path()
            .with_file_name("grants.json.lock")
            .exists());
    }

    #[test]
    fn restoring_an_older_backup_never_revives_a_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = HostGrantLedger::open(dir.path()).unwrap();
        ledger
            .grant(
                "plugin-a",
                "1.0.0",
                "net.fetch",
                json!({"hosts": ["nas.local"]}),
                None,
                None,
            )
            .unwrap();
        let old_backup = ledger.backup_document().unwrap();
        ledger.revoke("plugin-a", "", "net.fetch").unwrap();
        let snapshot = ledger.restore_backup_document(&old_backup).unwrap();
        assert!(
            snapshot.active.is_empty(),
            "revoked grant was revived: {snapshot:?}"
        );
        assert!(
            snapshot
                .revoked
                .iter()
                .any(|grant| grant.capability == "net.fetch"),
            "revocation tombstone must survive restore: {snapshot:?}"
        );
    }

    #[test]
    fn journal_recovers_a_revocation_from_the_two_file_crash_window() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = HostGrantLedger::open(dir.path()).unwrap();
        ledger
            .grant(
                "plugin-a",
                "1.0.0",
                "net.fetch",
                json!({"hosts": ["nas.local"]}),
                None,
                None,
            )
            .unwrap();
        let old_grants = fs::read(ledger.grants_path()).unwrap();
        let old_meta = fs::read(ledger.meta_path()).unwrap();
        ledger.revoke("plugin-a", "", "net.fetch").unwrap();
        let new_grants: Value =
            serde_json::from_slice(&fs::read(ledger.grants_path()).unwrap()).unwrap();
        let new_meta: Value =
            serde_json::from_slice(&fs::read(ledger.meta_path()).unwrap()).unwrap();
        // Simulate a process dying after the journal was committed but before
        // either target file was replaced: old grants + old meta + journal.
        fs::write(ledger.grants_path(), &old_grants).unwrap();
        fs::write(ledger.meta_path(), &old_meta).unwrap();
        let journal = json!({
            "schema": GRANT_JOURNAL_SCHEMA,
            "grants": new_grants,
            "meta": new_meta,
        });
        atomic_write(
            &ledger.grants_path().with_file_name(JOURNAL_FILE),
            &canonical_bytes(&journal).unwrap(),
        )
        .unwrap();
        let reopened = HostGrantLedger::open(dir.path()).unwrap();
        let snapshot = reopened.snapshot().unwrap();
        assert!(snapshot.active.is_empty());
        assert!(snapshot
            .revoked
            .iter()
            .any(|grant| grant.capability == "net.fetch"));
        assert!(!ledger.grants_path().with_file_name(JOURNAL_FILE).exists());
    }

    #[test]
    fn a_newer_metadata_file_without_journal_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = HostGrantLedger::open(dir.path()).unwrap();
        ledger
            .grant(
                "plugin-a",
                "1.0.0",
                "net.fetch",
                json!({"hosts": ["nas.local"]}),
                None,
                None,
            )
            .unwrap();
        let old_grants = fs::read(ledger.grants_path()).unwrap();
        ledger.revoke("plugin-a", "", "net.fetch").unwrap();
        fs::write(ledger.grants_path(), old_grants).unwrap();
        // New meta + old grants with no journal: must not report active=true.
        assert!(HostGrantLedger::open(dir.path()).is_err());
    }
}
