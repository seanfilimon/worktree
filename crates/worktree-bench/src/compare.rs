//! `--compare`: this run's rows next to the rows of an earlier `--json`
//! report (before / after / change).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::stats::Summary;

/// What is read from a row of the earlier report (other fields are
/// ignored, so reports of older versions still load).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BaselineRow {
    pub op: String,
    pub p50_ms: f64,
    pub ops_per_s: f64,
}

#[derive(Debug, Deserialize)]
struct BaselineReport {
    results: Vec<BaselineRow>,
}

/// Parse the rows of a `--json` report.
pub fn parse_baseline(json: &str) -> Result<Vec<BaselineRow>, String> {
    serde_json::from_str::<BaselineReport>(json)
        .map(|r| r.results)
        .map_err(|e| format!("not a worktree-bench --json report: {e}"))
}

/// Read the rows of the `--json` report at `path`.
pub fn load_baseline(path: &Path) -> Result<Vec<BaselineRow>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_baseline(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// One row of this run against the baseline row of the same operation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Comparison {
    pub op: String,
    /// `None`: the baseline has no such row.
    pub before_p50_ms: Option<f64>,
    pub after_p50_ms: f64,
    /// Change of the p50 latency in percent (negative = faster). `None`
    /// without a baseline value to relate it to.
    pub p50_change_pct: Option<f64>,
    pub before_ops_per_s: Option<f64>,
    pub after_ops_per_s: f64,
    /// Change of the throughput in percent (positive = faster).
    pub ops_change_pct: Option<f64>,
}

/// `after` relative to `before` in percent; `None` when `before` is not a
/// positive number.
fn change_pct(before: f64, after: f64) -> Option<f64> {
    (before.is_finite() && before > 0.0).then(|| (after - before) / before * 100.0)
}

/// Compare every row of this run with the baseline row of the same name
/// (the first one, should a report repeat a name). Baseline rows this run
/// did not produce are left out.
pub fn compare(baseline: &[BaselineRow], rows: &[Summary]) -> Vec<Comparison> {
    rows.iter()
        .map(|row| {
            let before = baseline.iter().find(|b| b.op == row.op);
            Comparison {
                op: row.op.clone(),
                before_p50_ms: before.map(|b| b.p50_ms),
                after_p50_ms: row.p50_ms,
                p50_change_pct: before.and_then(|b| change_pct(b.p50_ms, row.p50_ms)),
                before_ops_per_s: before.map(|b| b.ops_per_s),
                after_ops_per_s: row.ops_per_s,
                ops_change_pct: before.and_then(|b| change_pct(b.ops_per_s, row.ops_per_s)),
            }
        })
        .collect()
}

/// Render comparisons as an aligned text table.
pub fn table(rows: &[Comparison]) -> String {
    let header = [
        "op",
        "p50 before",
        "p50 after",
        "change",
        "ops/s before",
        "ops/s after",
        "change",
    ];
    let value = |v: Option<f64>, digits: usize| {
        v.map(|v| format!("{v:.digits$}"))
            .unwrap_or_else(|| "-".into())
    };
    let change = |v: Option<f64>| v.map(|v| format!("{v:+.1}%")).unwrap_or_else(|| "-".into());
    let mut cells: Vec<Vec<String>> = vec![header.iter().map(|s| s.to_string()).collect()];
    for r in rows {
        cells.push(vec![
            r.op.clone(),
            value(r.before_p50_ms, 1),
            value(Some(r.after_p50_ms), 1),
            change(r.p50_change_pct),
            value(r.before_ops_per_s, 2),
            value(Some(r.after_ops_per_s), 2),
            change(r.ops_change_pct),
        ]);
    }
    let widths: Vec<usize> = (0..header.len())
        .map(|c| cells.iter().map(|row| row[c].len()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for (i, row) in cells.iter().enumerate() {
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(c, v)| {
                if c == 0 {
                    format!("{v:<w$}", w = widths[c])
                } else {
                    format!("{v:>w$}", w = widths[c])
                }
            })
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
        if i == 0 {
            let total = widths.iter().sum::<usize>() + 2 * (widths.len() - 1);
            out.push_str(&"-".repeat(total));
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::stats::Samples;

    fn row(op: &str, ms: &[u64], wall_s: u64) -> Summary {
        let mut s = Samples::default();
        for &v in ms {
            s.ok(Duration::from_millis(v), 0);
        }
        s.summarize(op, Duration::from_secs(wall_s))
    }

    fn base(op: &str, p50_ms: f64, ops_per_s: f64) -> BaselineRow {
        BaselineRow {
            op: op.into(),
            p50_ms,
            ops_per_s,
        }
    }

    #[test]
    fn change_is_relative_to_the_baseline() {
        let baseline = [base("push", 200.0, 2.0), base("clone", 50.0, 10.0)];
        // push: p50 100 ms, 4 ops in 1 s; clone: p50 60 ms, 2 ops in 1 s.
        let rows = [
            row("push", &[100, 100, 100, 100], 1),
            row("clone", &[60, 60], 1),
        ];
        let cmp = compare(&baseline, &rows);
        assert_eq!(cmp.len(), 2);
        assert_eq!(cmp[0].op, "push");
        assert_eq!(cmp[0].before_p50_ms, Some(200.0));
        assert!((cmp[0].after_p50_ms - 100.0).abs() < 1e-9);
        assert!((cmp[0].p50_change_pct.unwrap() + 50.0).abs() < 1e-9);
        assert!((cmp[0].ops_change_pct.unwrap() - 100.0).abs() < 1e-9);
        assert!((cmp[1].p50_change_pct.unwrap() - 20.0).abs() < 1e-9);
        assert!((cmp[1].ops_change_pct.unwrap() + 80.0).abs() < 1e-9);
    }

    #[test]
    fn rows_are_matched_by_name_in_this_runs_order() {
        let baseline = [
            base("clone", 50.0, 10.0),
            base("search", 5.0, 100.0),
            base("push", 200.0, 2.0),
            base("push", 999.0, 9.0),
        ];
        let rows = [row("push", &[100], 1), row("local: log", &[7], 1)];
        let cmp = compare(&baseline, &rows);
        let ops: Vec<&str> = cmp.iter().map(|c| c.op.as_str()).collect();
        assert_eq!(
            ops,
            ["push", "local: log"],
            "baseline-only rows are left out"
        );
        assert_eq!(
            cmp[0].before_p50_ms,
            Some(200.0),
            "first row of a name wins"
        );
        // No baseline row: nothing to relate the new values to.
        assert_eq!(cmp[1].before_p50_ms, None);
        assert_eq!(cmp[1].before_ops_per_s, None);
        assert_eq!(cmp[1].p50_change_pct, None);
        assert_eq!(cmp[1].ops_change_pct, None);
        assert!((cmp[1].after_p50_ms - 7.0).abs() < 1e-9);
    }

    #[test]
    fn a_zero_baseline_has_no_percentage() {
        // A baseline row whose operations all failed reports zeros.
        let cmp = compare(&[base("push", 0.0, 0.0)], &[row("push", &[10], 1)]);
        assert_eq!(cmp[0].before_p50_ms, Some(0.0));
        assert_eq!(cmp[0].p50_change_pct, None);
        assert_eq!(cmp[0].ops_change_pct, None);
        assert_eq!(change_pct(f64::NAN, 1.0), None);
        assert_eq!(change_pct(-1.0, 1.0), None);
        assert_eq!(change_pct(4.0, 4.0), Some(0.0));
    }

    #[test]
    fn baseline_is_read_from_a_json_report() {
        // The report of a run, as `--json` prints it (extra fields and all).
        let report = serde_json::json!({
            "server": "http://127.0.0.1:1",
            "started_server": true,
            "workloads": ["push"],
            "concurrency": 1,
            "results": [row("push", &[10, 30], 2), row("snapshot (local)", &[4], 2)],
        });
        let rows = parse_baseline(&report.to_string()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], base("push", 10.0, 1.0));
        assert_eq!(rows[1].op, "snapshot (local)");

        assert!(parse_baseline("{}").unwrap_err().contains("--json report"));
        assert!(parse_baseline("not json").is_err());
        let missing = load_baseline(Path::new("/nonexistent/baseline.json")).unwrap_err();
        assert!(missing.contains("/nonexistent/baseline.json"), "{missing}");
    }

    #[test]
    fn comparison_serializes_missing_values_as_null() {
        let cmp = compare(&[], &[row("push", &[10], 1)]);
        let v = serde_json::to_value(&cmp).unwrap();
        assert!(v[0]["before_p50_ms"].is_null());
        assert!(v[0]["p50_change_pct"].is_null());
        assert_eq!(v[0]["op"], "push");
    }

    #[test]
    fn table_renders_changes_with_sign() {
        let baseline = [base("push", 200.0, 2.0)];
        let rows = [row("push", &[100, 100], 1), row("local: log", &[7], 1)];
        let t = table(&compare(&baseline, &rows));
        let lines: Vec<&str> = t.lines().collect();
        assert!(lines[0].starts_with("op"), "{t}");
        assert!(lines[1].starts_with("---"), "{t}");
        assert!(lines[2].starts_with("push"), "{t}");
        assert!(lines[2].contains("200.0"), "{t}");
        assert!(lines[2].contains("-50.0%"), "{t}");
        assert!(lines[2].contains("+0.0%"), "{t}");
        assert!(lines[3].starts_with("local: log"), "{t}");
        assert!(lines[3].trim_end().ends_with('-'), "{t}");
    }
}
