//! The `local` workload: the operations a developer runs between pushes
//! (snapshot, status, diff, switch, log) on a synthetic tree, through the
//! SDK and without a server.
//!
//! Every measured operation opens the repository first, as each `wt`
//! command does, so nothing cached by an earlier operation is reused.

use std::path::Path;
use std::time::{Duration, Instant};

use tokio::task::JoinSet;
use worktree_sdk::{DiffOptions, InitOptions, Repository, SwitchOptions};

use crate::stats::Samples;
use crate::workloads::{file_content, file_path, round_files, snapshot, Op, Plan};

/// Files edited per round when `--changed` is 0.
const DEFAULT_CHANGED: u32 = 10;

/// `log` is measured at most this many times: one run walks the whole
/// history, which grows with `--iterations`.
const MAX_LOG_RUNS: u32 = 20;

/// Branch created next to the default one for the switch measurement.
const OTHER_BRANCH: &str = "bench-other";

/// The rows of this workload, in report order.
const OPS: [&str; 6] = [
    "local: first snapshot",
    "local: status (clean)",
    "local: diff",
    "local: snapshot",
    "local: switch",
    "local: log",
];

const FIRST: usize = 0;
const STATUS: usize = 1;
const DIFF: usize = 2;
const SNAPSHOT: usize = 3;
const SWITCH: usize = 4;
const LOG: usize = 5;

/// N workers, each with its own tree of `--files` × `--file-size`:
///
/// 1. "local: first snapshot": every file is new.
/// 2. `--iterations` rounds of "local: status (clean)", then `--changed`
///    files (default 10) rewritten, "local: diff" (working tree against the
///    head, with patches) and "local: snapshot".
/// 3. "local: switch": `--iterations` switches back and forth between two
///    branches that differ in `--changed` files.
/// 4. "local: log": the whole history (`--iterations` + 2 snapshots), at
///    most 20 times.
pub async fn local(plan: &Plan) -> Vec<Op> {
    let started = Instant::now();
    let mut set = JoinSet::new();
    for w in 0..plan.concurrency {
        let plan = plan.clone();
        set.spawn_blocking(move || worker(&plan, w));
    }
    let mut all: [Samples; OPS.len()] = Default::default();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(samples) => {
                for (total, s) in all.iter_mut().zip(samples) {
                    total.merge(s);
                }
            }
            Err(e) => all[FIRST].err(format!("worker panicked: {e}")),
        }
    }
    let wall = started.elapsed();
    OPS.iter()
        .zip(all)
        .map(|(name, samples)| Op::new(name, samples, wall))
        .collect()
}

fn worker(plan: &Plan, w: u32) -> [Samples; OPS.len()] {
    let mut samples: [Samples; OPS.len()] = Default::default();
    let name = format!("{}-local-{w}", plan.run_id);
    let root = plan.work.join(&name);
    // A failed step leaves nothing sensible to measure after it: the error
    // is counted on the row that failed and the worker stops.
    if let Err((op, e)) = run(plan, &name, &root, &mut samples) {
        samples[op].err(e);
    }
    samples
}

/// Time `f` on a freshly opened repository.
fn timed<T>(
    root: &Path,
    f: impl FnOnce(&Repository) -> Result<T, String>,
) -> Result<Duration, String> {
    let t = Instant::now();
    let repo = Repository::open(root).map_err(|e| format!("open: {e}"))?;
    f(&repo)?;
    Ok(t.elapsed())
}

fn write_files(
    root: &Path,
    which: &[u32],
    round: u32,
    name: &str,
    plan: &Plan,
) -> Result<(), String> {
    for &i in which {
        let path = root.join(file_path(i));
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let data = file_content(i, round, name, plan.file_size, &plan.query);
        std::fs::write(&path, data).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    Ok(())
}

fn run(
    plan: &Plan,
    name: &str,
    root: &Path,
    samples: &mut [Samples; OPS.len()],
) -> Result<(), (usize, String)> {
    let changed = if plan.changed == 0 {
        DEFAULT_CHANGED.min(plan.files)
    } else {
        plan.changed.min(plan.files)
    };
    let at = |op: usize| move |e: String| (op, e);

    // 1. First snapshot.
    Repository::init(
        root,
        InitOptions {
            name: Some(name.to_string()),
            default_branch: None,
        },
    )
    .map_err(|e| (FIRST, format!("init {}: {e}", root.display())))?;
    let all: Vec<u32> = (0..plan.files).collect();
    write_files(root, &all, 0, name, plan).map_err(at(FIRST))?;
    let d = timed(root, |repo| snapshot(repo, name, 0)).map_err(at(FIRST))?;
    samples[FIRST].ok(d, plan.files as u64 * plan.file_size);

    // 2. Status, diff and snapshot of a few changed files.
    for round in 1..=plan.iterations {
        let d = timed(root, |repo| {
            let report = repo.status(name).map_err(|e| format!("status: {e}"))?;
            if report.changes.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "status: {} changes in a clean tree",
                    report.changes.len()
                ))
            }
        })
        .map_err(at(STATUS))?;
        samples[STATUS].ok(d, 0);

        let which = round_files(round, plan.files, changed);
        write_files(root, &which, round, name, plan).map_err(at(DIFF))?;
        let d = timed(root, |repo| {
            let diffs = repo
                .diff_working(name, None, &DiffOptions::default())
                .map_err(|e| format!("diff: {e}"))?;
            if diffs.len() == which.len() {
                Ok(())
            } else {
                Err(format!(
                    "diff: {} files differ, {} were rewritten",
                    diffs.len(),
                    which.len()
                ))
            }
        })
        .map_err(at(DIFF))?;
        samples[DIFF].ok(d, 0);

        let d = timed(root, |repo| snapshot(repo, name, round)).map_err(at(SNAPSHOT))?;
        samples[SNAPSHOT].ok(d, 0);
    }

    // 3. Two branches that differ in `changed` files.
    let repo = Repository::open(root).map_err(|e| (SWITCH, format!("open: {e}")))?;
    let main = repo
        .current_branch(name)
        .map_err(|e| (SWITCH, e.to_string()))?;
    repo.switch_branch(
        name,
        OTHER_BRANCH,
        SwitchOptions {
            create: true,
            force: false,
        },
    )
    .map_err(|e| (SWITCH, format!("create {OTHER_BRANCH}: {e}")))?;
    let which = round_files(plan.iterations + 1, plan.files, changed);
    write_files(root, &which, plan.iterations + 1, name, plan).map_err(at(SWITCH))?;
    snapshot(&repo, name, plan.iterations + 1).map_err(at(SWITCH))?;
    drop(repo);
    for i in 0..plan.iterations {
        let target = if i % 2 == 0 { &main } else { OTHER_BRANCH };
        let d = timed(root, |repo| {
            repo.switch_branch(name, target, SwitchOptions::default())
                .map_err(|e| format!("switch to {target}: {e}"))
        })
        .map_err(at(SWITCH))?;
        samples[SWITCH].ok(d, 0);
    }

    // 4. The whole history of the current branch.
    for _ in 0..plan.iterations.min(MAX_LOG_RUNS) {
        let d = timed(root, |repo| {
            let history = repo
                .log(name, None, None)
                .map_err(|e| format!("log: {e}"))?;
            if history.len() > plan.iterations as usize {
                Ok(())
            } else {
                Err(format!("log: only {} snapshots", history.len()))
            }
        })
        .map_err(at(LOG))?;
        samples[LOG].ok(d, 0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(work: &Path) -> Plan {
        Plan {
            server: String::new(),
            tenant: String::new(),
            token: String::new(),
            work: work.to_path_buf(),
            run_id: "bench-test".into(),
            concurrency: 1,
            iterations: 3,
            files: 12,
            file_size: 256,
            changed: 2,
            query: "benchneedle".into(),
        }
    }

    #[test]
    fn worker_measures_every_operation() {
        let dir = tempfile::tempdir().unwrap();
        let samples = worker(&plan(dir.path()), 0);
        for (name, s) in OPS.iter().zip(&samples) {
            assert_eq!(s.errors, 0, "{name}: {:?}", s.error_examples);
        }
        let counts: Vec<usize> = samples.iter().map(|s| s.latencies.len()).collect();
        assert_eq!(counts, vec![1, 3, 3, 3, 3, 3]);
        assert_eq!(samples[FIRST].bytes, 12 * 256);

        // Three switches (main, other, main) end on main, with nothing
        // uncommitted.
        let repo = Repository::open(&dir.path().join("bench-test-local-0")).unwrap();
        assert_eq!(repo.current_branch("bench-test-local-0").unwrap(), "main");
        assert!(repo
            .status("bench-test-local-0")
            .unwrap()
            .changes
            .is_empty());
        // The first snapshot and 3 rounds on main; the other branch has
        // one more.
        assert_eq!(repo.log("bench-test-local-0", None, None).unwrap().len(), 4);
        assert_eq!(
            repo.log("bench-test-local-0", Some(OTHER_BRANCH), None)
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn a_failing_step_is_counted_on_its_row() {
        let dir = tempfile::tempdir().unwrap();
        // The work directory is a file: init cannot create the tree.
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let samples = worker(&plan(&file), 0);
        assert_eq!(samples[FIRST].errors, 1);
        assert!(samples.iter().all(|s| s.latencies.is_empty()));
    }

    #[test]
    fn changed_defaults_and_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = plan(dir.path());
        p.changed = 0;
        p.files = 4;
        p.iterations = 1;
        let samples = worker(&p, 1);
        for (name, s) in OPS.iter().zip(&samples) {
            assert_eq!(s.errors, 0, "{name}: {:?}", s.error_examples);
        }
    }
}
