//! CLI for the 18c candidate-level harness. Exit 0 only when every scenario passes.

use localreel_media_18c_harness::run;

fn main() {
    let json = std::env::args().any(|argument| argument == "--json");
    let report = run();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("encode 18c harness report")
        );
    } else {
        println!(
            "harness={} passed={} scenarios={}/{} assertions={} failed={}",
            report.harness,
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
