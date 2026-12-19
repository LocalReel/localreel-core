//! CLI for the 18b media harness.
//!
//! ```text
//! localreel-media-harness [--profile facade|candidate|alt|no-scanner|no-library] [--json]
//! ```
//!
//! Exit code 0 only when every scenario passes. `--profile` defaults to
//! `facade` and only affects the `H0-profile` smoke assembly; H1–H7 always run.
//! Nothing outside a temporary directory is read or written.

use localreel_media_harness::{run, Profile, SCENARIO_NAMES};

fn usage() -> String {
    format!(
        "usage: localreel-media-harness [--profile facade|candidate|alt|no-scanner|no-library] [--json]\n\
         profiles: facade (default), candidate, alt, no-scanner, no-library\n\
         scenarios: {}",
        SCENARIO_NAMES.join(", ")
    )
}

fn main() {
    let mut profile = Profile::Facade;
    let mut json = false;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--profile" => {
                let Some(value) = args.next() else {
                    eprintln!("error: --profile requires a value\n{}", usage());
                    std::process::exit(2);
                };
                let Some(parsed) = Profile::parse(&value) else {
                    eprintln!("error: unknown profile '{value}'\n{}", usage());
                    std::process::exit(2);
                };
                profile = parsed;
            }
            "--json" => json = true,
            "--help" | "-h" => {
                println!("{}", usage());
                return;
            }
            other => {
                eprintln!("error: unknown argument '{other}'\n{}", usage());
                std::process::exit(2);
            }
        }
    }

    let report = run(profile);
    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("error: failed to encode report: {error}");
                std::process::exit(2);
            }
        }
    } else {
        println!(
            "harness={} profile={} passed={} scenarios={}/{} assertions={} failed={}",
            report.harness,
            report.profile.as_str(),
            report.passed,
            report.counts.passed_scenarios,
            report.counts.scenarios,
            report.counts.assertions,
            report.counts.failed_assertions
        );
        for scenario in &report.scenarios {
            println!(
                "  [{}] {} assertions={} {}",
                if scenario.passed { "PASS" } else { "FAIL" },
                scenario.name,
                scenario.assertions,
                scenario.detail
            );
            for failure in &scenario.failures {
                println!("      - {failure}");
            }
        }
    }
    if !report.passed {
        std::process::exit(1);
    }
}
