//! 18b candidate-level harness for the media library and the media scanner.
//!
//! This is deliberately **not** a production assembly: it never reads or writes
//! the user's configuration, data directory or real library, never installs a
//! real `.lrplug` package and never runs ffmpeg/ffprobe. Every scenario builds a
//! temporary SQLite database, a temporary fixture directory and in-process
//! components from the candidate crates.
//!
//! `--profile facade|candidate|alt|no-scanner|no-library` (default `facade`)
//! chooses which assembly the `H0-profile` smoke exercises. `H1`–`H7` always run
//! and internally compare/switch the profiles they are about:
//!
//! | scenario | what it proves |
//! |---|---|
//! | `H0-profile` | the selected profile assembles and behaves as declared |
//! | `H1-scan-apply-parity` | facade scan vs candidate scan apply identical fields, counts, order and ids |
//! | `H2-stop-scanning` | without a scanner the library still reads old entries; `scan_source` yields `media_scanner_unavailable`; no writes/probes; re-enabling restores a false `missing_at` and keeps user state |
//! | `H3-provider-replacement` | alt provider is the only one called; one batch through the library; duplicate enqueue dedupes; no duplicate rows/ids missing |
//! | `H4-library-removed` | no library -> `media_library_unavailable`, zero writes, direct T03/storage-local read unchanged |
//! | `H5-t02-invariants` | probe failure/cancel/incomplete/late probe/removal/restore/fingerprint-change T02 invariants |
//! | `H6-legacy-migration` | old DB re-applies 0 migrations, schema/data/ids/state preserved; fresh DB applies 13; read-only state |
//! | `H7-write-boundary` | static SQL audit + runtime snapshot: only library media/media_fts and scanner scan_* change |
//!
//! Scope honesty: this proves candidate/in-process assembly only. Real
//! `.lrplug` install/uninstall/replacement, compile-time removal, HTTP 503,
//! watch gating, `media_state` migration, tracks/variants migration and T07
//! catalog wiring are **not** covered (T10/T12/T17/T19/T20/18c).

pub mod scenarios;
pub mod support;

pub use support::{Checker, HarnessCounts, HarnessReport, Profile, ScenarioReport, SCENARIO_NAMES};

/// Harness identity string recorded in the JSON report.
pub const HARNESS_NAME: &str = "localreel-media-harness/18b";

/// Run H0 (selected profile) + H1–H7 and aggregate the result.
pub fn run(profile: Profile) -> HarnessReport {
    let scenarios = scenarios::run_all(profile);
    let assertions: usize = scenarios.iter().map(|scenario| scenario.assertions).sum();
    let failed_assertions: usize = scenarios
        .iter()
        .map(|scenario| scenario.failures.len())
        .sum();
    let passed_scenarios = scenarios.iter().filter(|scenario| scenario.passed).count();
    let passed = failed_assertions == 0 && passed_scenarios == scenarios.len();
    HarnessReport {
        harness: HARNESS_NAME,
        profile,
        passed,
        counts: HarnessCounts {
            scenarios: scenarios.len(),
            passed_scenarios,
            assertions,
            failed_assertions,
        },
        scenarios,
    }
}
