//! Branches, remote-tracking refs and tags.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{fsutil, names, Repository};
use crate::error::{Result, SdkError};
use crate::model::{BranchInfo, ReflogEntry, Snapshot, SnapshotId, SwitchOptions, TagInfo};

/// Remote whose tracking refs populate [`BranchInfo::upstream_tip`].
const UPSTREAM_REMOTE: &str = "origin";

/// Per-branch metadata stored in `refs/branches.meta.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BranchMeta {
    created_at: DateTime<Utc>,
    #[serde(default)]
    archived: bool,
}

type BranchMetaMap = BTreeMap<String, BranchMeta>;

impl Repository {
    // ----------------------------------------------------------------
    // Branches
    // ----------------------------------------------------------------

    /// Non-archived branches (all if `include_archived`), sorted by name.
    pub fn branches(&self, tree: &str, include_archived: bool) -> Result<Vec<BranchInfo>> {
        self.load_tree(tree)?;
        let current = self.head_branch(tree)?;
        let meta = self.branch_meta(tree)?;
        let dir = self.branches_dir(tree);
        let mut out = Vec::new();
        for name in list_ref_files(&dir, "")? {
            let m = meta.get(&name);
            let archived = m.is_some_and(|m| m.archived);
            if archived && !include_archived {
                continue;
            }
            let created_at = match m {
                Some(m) => m.created_at,
                None => file_mtime(&dir.join(&name))?,
            };
            out.push(BranchInfo {
                tip: self.read_tip(tree, &name)?,
                is_current: name == current,
                created_at,
                archived,
                upstream_tip: self.remote_tip(tree, UPSTREAM_REMOTE, &name)?,
                name,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Every branch name of `tree` with its archived flag, sorted by name.
    ///
    /// Reads only the ref directory and `branches.meta.json` — no tips, no
    /// lock — so it stays fast on trees with many branches (shell
    /// completion). `TreeNotFound` if the tree does not exist.
    pub fn branch_names(&self, tree: &str) -> Result<Vec<(String, bool)>> {
        self.load_tree(tree)?;
        let meta = self.branch_meta(tree)?;
        Ok(list_ref_files(&self.branches_dir(tree), "")?
            .into_iter()
            .map(|name| {
                let archived = meta.get(&name).is_some_and(|m| m.archived);
                (name, archived)
            })
            .collect())
    }

    /// The branch `HEAD` points at.
    pub fn current_branch(&self, tree: &str) -> Result<String> {
        self.load_tree(tree)?;
        self.head_branch(tree)
    }

    /// Create `name` pointing at `from` (a revision; default current head).
    /// `BranchExists` if the name is taken (including by an archived branch).
    pub fn create_branch(&self, tree: &str, name: &str, from: Option<&str>) -> Result<BranchInfo> {
        let _lock = self.lock_tree(tree)?;
        self.create_branch_unlocked(tree, name, from)
    }

    /// Switch branches, rewriting the working directory to the target head.
    /// `DirtyWorkingTree` if there are uncommitted changes and not `force`.
    /// When both branches point at the same snapshot, uncommitted changes
    /// are carried over untouched (unless `force`).
    ///
    /// Afterwards the `post-switch` hooks run (failures are reported on
    /// stderr only); not when `name` is already current and not `force`.
    pub fn switch_branch(&self, tree: &str, name: &str, opts: SwitchOptions) -> Result<()> {
        if let Some(hook) = self.switch_branch_unhooked(tree, name, opts)? {
            hook.post(self);
        }
        Ok(())
    }

    /// [`Repository::switch_branch`] without running the `post-switch`
    /// hooks; returns their context when the switch did something. The
    /// caller runs them once the switch is complete (after the tree lock
    /// is released).
    pub(crate) fn switch_branch_unhooked(
        &self,
        tree: &str,
        name: &str,
        opts: SwitchOptions,
    ) -> Result<Option<crate::hooks::SwitchHook>> {
        let _lock = self.lock_tree(tree)?;
        let rec = self.load_tree(tree)?;
        if self.merge_state(tree)?.is_some() {
            return Err(SdkError::MergeInProgress);
        }
        let current = self.head_branch(tree)?;
        let current_tip = self.tip_or_none(tree, &current)?;
        if opts.create {
            self.create_branch_unlocked(tree, name, None)?;
        } else {
            self.ensure_active_branch(tree, name)?;
        }
        if name == current && !opts.force {
            return Ok(None);
        }
        let target_tip = self.read_tip(tree, name)?;
        if target_tip != current_tip || opts.force {
            let head = self.manifest_of_tip(current_tip.as_deref())?;
            let mut working = self.build_working(&rec, &head, false, false)?;
            let changes = super::snapshotting::compute_changes(&head, &working.manifest);
            if !changes.is_empty() && !opts.force {
                return Err(SdkError::DirtyWorkingTree(changes.len()));
            }
            let target = self.manifest_of_tip(target_tip.as_deref())?;
            let tracked = head.entries.iter().map(|e| e.path.clone()).collect();
            self.apply_manifest(
                &rec,
                &target,
                &tracked,
                &working.manifest,
                &mut working.index,
            )?;
            self.save_index(tree, &working.index)?;
        }
        self.write_head(tree, name)?;
        self.append_reflog(&ReflogEntry {
            at: Utc::now(),
            tree: tree.to_string(),
            branch: name.to_string(),
            action: "switch".into(),
            old: current_tip.clone(),
            new: target_tip.clone(),
            message: format!("moving from {current} to {name}"),
        })?;
        Ok(Some(crate::hooks::SwitchHook {
            tree: rec,
            from: current,
            to: name.to_string(),
            old_tip: current_tip,
            new_tip: target_tip,
            created: opts.create,
        }))
    }

    /// Soft-delete (archive) a branch. History stays reachable; the name can
    /// be reused only after `restore_branch`. Cannot archive the current or
    /// default branch.
    pub fn archive_branch(&self, tree: &str, name: &str) -> Result<()> {
        let _lock = self.lock_tree(tree)?;
        let rec = self.load_tree(tree)?;
        self.ensure_active_branch(tree, name)?;
        if name == self.head_branch(tree)? {
            return Err(SdkError::InvalidArgument(format!(
                "cannot archive the current branch {name}"
            )));
        }
        if name == rec.default_branch {
            return Err(SdkError::InvalidArgument(format!(
                "cannot archive the default branch {name}"
            )));
        }
        self.set_archived(tree, name, true)?;
        let tip = self.read_tip(tree, name)?;
        self.append_reflog(&ReflogEntry {
            at: Utc::now(),
            tree: tree.to_string(),
            branch: name.to_string(),
            action: "branch.archive".into(),
            old: tip,
            new: None,
            message: format!("archived branch {name}"),
        })
    }

    /// Un-archive a branch previously archived with `archive_branch`.
    pub fn restore_branch(&self, tree: &str, name: &str) -> Result<()> {
        let _lock = self.lock_tree(tree)?;
        self.load_tree(tree)?;
        if !self.branch_ref_path(tree, name)?.is_file() {
            return Err(SdkError::BranchNotFound(name.to_string()));
        }
        let meta = self.branch_meta(tree)?;
        if !meta.get(name).is_some_and(|m| m.archived) {
            return Err(SdkError::InvalidArgument(format!(
                "branch {name} is not archived"
            )));
        }
        self.set_archived(tree, name, false)?;
        let tip = self.read_tip(tree, name)?;
        self.append_reflog(&ReflogEntry {
            at: Utc::now(),
            tree: tree.to_string(),
            branch: name.to_string(),
            action: "branch.restore".into(),
            old: None,
            new: tip,
            message: format!("restored branch {name}"),
        })
    }

    // ----------------------------------------------------------------
    // Plumbing: branch and remote tips
    // ----------------------------------------------------------------

    /// Tip of a local branch (`None` for an empty branch);
    /// `BranchNotFound` if the branch does not exist.
    pub fn branch_tip(&self, tree: &str, branch: &str) -> Result<Option<SnapshotId>> {
        self.load_tree(tree)?;
        self.read_tip(tree, branch)
    }

    /// Move (or create) a branch ref. Does not touch the working tree.
    /// `SnapshotNotFound` if `tip` is not a stored snapshot.
    pub fn set_branch_tip(&self, tree: &str, branch: &str, tip: Option<&str>) -> Result<()> {
        let _lock = self.lock_tree(tree)?;
        if let Some(id) = tip {
            if !self.has_snapshot(id) {
                return Err(SdkError::SnapshotNotFound(id.to_string()));
            }
        }
        self.write_tip(tree, branch, tip)
    }

    /// Last known tip of `<remote>/<branch>`; `None` if unknown.
    pub fn remote_tip(&self, tree: &str, remote: &str, branch: &str) -> Result<Option<SnapshotId>> {
        let path = self.remote_ref_path(tree, remote, branch)?;
        read_ref(&path).map(Option::flatten)
    }

    /// Record (or with `None`, forget) the tip of `<remote>/<branch>`.
    pub fn set_remote_tip(
        &self,
        tree: &str,
        remote: &str,
        branch: &str,
        tip: Option<&str>,
    ) -> Result<()> {
        self.load_tree(tree)?;
        let path = self.remote_ref_path(tree, remote, branch)?;
        match tip {
            Some(id) => fsutil::write_atomic(&path, id.as_bytes()),
            None => {
                fsutil::remove_file_if_exists(&path)?;
                if let Some(parent) = path.parent() {
                    fsutil::prune_empty_dirs(parent, &self.remotes_dir(tree));
                }
                Ok(())
            }
        }
    }

    /// All remote-tracking refs of `remote` as (branch, tip), sorted by branch.
    pub fn remote_branches(&self, tree: &str, remote: &str) -> Result<Vec<(String, SnapshotId)>> {
        self.load_tree(tree)?;
        names::validate_remote_name(remote)?;
        let dir = self.remotes_dir(tree).join(remote);
        let mut out = Vec::new();
        for name in list_ref_files(&dir, "")? {
            if let Some(Some(tip)) = read_ref(&dir.join(&name))? {
                out.push((name, tip));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Every remote-tracking ref of `tree` as `REMOTE/BRANCH` (the revision
    /// spelling), sorted. Reads only the ref directories (no tips, no lock).
    pub fn remote_branch_names(&self, tree: &str) -> Result<Vec<String>> {
        self.load_tree(tree)?;
        list_ref_files(&self.remotes_dir(tree), "")
    }

    // ----------------------------------------------------------------
    // Tags
    // ----------------------------------------------------------------

    /// Tag `rev` (default HEAD) as `name`. `TagExists` if taken.
    pub fn create_tag(
        &self,
        tree: &str,
        name: &str,
        rev: Option<&str>,
        message: Option<&str>,
    ) -> Result<TagInfo> {
        let _lock = self.lock_tree(tree)?;
        let path = self.tag_path(tree, name)?;
        if path.is_file() {
            return Err(SdkError::TagExists(name.to_string()));
        }
        let target = self.resolve(tree, rev.unwrap_or("HEAD"))?;
        let tag = TagInfo {
            name: name.to_string(),
            target: target.id.clone(),
            message: message.map(str::to_string),
            tagger: self.author(),
            created_at: Utc::now(),
            signature: None,
        };
        fsutil::write_json(&path, &tag)?;
        self.append_reflog(&ReflogEntry {
            at: tag.created_at,
            tree: tree.to_string(),
            branch: self.head_branch(tree)?,
            action: "tag.create".into(),
            old: None,
            new: Some(target.id),
            message: format!("tagged {name}"),
        })?;
        Ok(tag)
    }

    /// All tags of a tree, sorted by name.
    pub fn tags(&self, tree: &str) -> Result<Vec<TagInfo>> {
        self.load_tree(tree)?;
        let dir = self.tags_dir(tree);
        let mut out = Vec::new();
        for name in list_ref_files(&dir, ".json")? {
            if let Some(tag) = fsutil::read_json_opt::<TagInfo>(&dir.join(format!("{name}.json")))?
            {
                out.push(tag);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Every tag name of a tree, sorted. Reads only the tag directory (no
    /// tag records, no lock), for fast listings such as shell completion.
    pub fn tag_names(&self, tree: &str) -> Result<Vec<String>> {
        self.load_tree(tree)?;
        list_ref_files(&self.tags_dir(tree), ".json")
    }

    /// Delete a tag; `TagNotFound` if absent. The tagged snapshot is kept.
    pub fn delete_tag(&self, tree: &str, name: &str) -> Result<()> {
        let _lock = self.lock_tree(tree)?;
        let path = self.tag_path(tree, name)?;
        let tag: TagInfo =
            fsutil::read_json_opt(&path)?.ok_or_else(|| SdkError::TagNotFound(name.to_string()))?;
        fsutil::remove_file_if_exists(&path)?;
        if let Some(parent) = path.parent() {
            fsutil::prune_empty_dirs(parent, &self.tags_dir(tree));
        }
        self.append_reflog(&ReflogEntry {
            at: Utc::now(),
            tree: tree.to_string(),
            branch: self.head_branch(tree)?,
            action: "tag.delete".into(),
            old: Some(tag.target),
            new: None,
            message: format!("deleted tag {name}"),
        })
    }

    /// Write a tag record directly (used by pull/import).
    pub fn put_tag(&self, tree: &str, tag: &TagInfo) -> Result<()> {
        self.load_tree(tree)?;
        let path = self.tag_path(tree, &tag.name)?;
        fsutil::write_json(&path, tag)
    }

    /// Look up one tag; `None` if absent.
    pub(crate) fn find_tag(&self, tree: &str, name: &str) -> Result<Option<TagInfo>> {
        if names::validate_ref_name("tag", name).is_err() {
            return Ok(None);
        }
        fsutil::read_json_opt(&self.tag_path(tree, name)?)
    }

    // ----------------------------------------------------------------
    // Internal helpers
    // ----------------------------------------------------------------

    fn branches_dir(&self, tree: &str) -> PathBuf {
        self.tree_meta_dir(tree).join("refs").join("branches")
    }

    fn remotes_dir(&self, tree: &str) -> PathBuf {
        self.tree_meta_dir(tree).join("refs").join("remotes")
    }

    fn tags_dir(&self, tree: &str) -> PathBuf {
        self.tree_meta_dir(tree).join("refs").join("tags")
    }

    fn branch_meta_path(&self, tree: &str) -> PathBuf {
        self.tree_meta_dir(tree)
            .join("refs")
            .join("branches.meta.json")
    }

    fn branch_ref_path(&self, tree: &str, branch: &str) -> Result<PathBuf> {
        names::validate_ref_name("branch", branch)?;
        Ok(self.branches_dir(tree).join(branch))
    }

    fn remote_ref_path(&self, tree: &str, remote: &str, branch: &str) -> Result<PathBuf> {
        names::validate_remote_name(remote)?;
        names::validate_ref_name("branch", branch)?;
        Ok(self.remotes_dir(tree).join(remote).join(branch))
    }

    fn tag_path(&self, tree: &str, name: &str) -> Result<PathBuf> {
        names::validate_ref_name("tag", name)?;
        Ok(self.tags_dir(tree).join(format!("{name}.json")))
    }

    /// Branch name stored in `HEAD`.
    pub(crate) fn head_branch(&self, tree: &str) -> Result<String> {
        let path = self.tree_meta_dir(tree).join("HEAD");
        let head = fsutil::read_string_opt(&path)?
            .ok_or_else(|| SdkError::TreeNotFound(tree.to_string()))?;
        let head = head.trim();
        if head.is_empty() {
            return Err(SdkError::InvalidConfig(format!(
                "{} is empty",
                path.display()
            )));
        }
        Ok(head.to_string())
    }

    pub(crate) fn write_head(&self, tree: &str, branch: &str) -> Result<()> {
        names::validate_ref_name("branch", branch)?;
        fsutil::write_atomic(
            &self.tree_meta_dir(tree).join("HEAD"),
            format!("{branch}\n").as_bytes(),
        )
    }

    /// Whether a local branch ref exists (archived or not).
    pub(crate) fn branch_exists(&self, tree: &str, branch: &str) -> bool {
        self.branch_ref_path(tree, branch)
            .is_ok_and(|p| p.is_file())
    }

    /// Tip of an existing branch; `BranchNotFound` if it does not exist.
    pub(crate) fn read_tip(&self, tree: &str, branch: &str) -> Result<Option<SnapshotId>> {
        let path = self.branch_ref_path(tree, branch)?;
        read_ref(&path)?.ok_or_else(|| SdkError::BranchNotFound(branch.to_string()))
    }

    /// Tip of a branch, treating a missing branch like an empty one.
    pub(crate) fn tip_or_none(&self, tree: &str, branch: &str) -> Result<Option<SnapshotId>> {
        match self.read_tip(tree, branch) {
            Err(SdkError::BranchNotFound(_)) => Ok(None),
            other => other,
        }
    }

    /// Current branch name and its tip.
    pub(crate) fn head_tip(&self, tree: &str) -> Result<(String, Option<SnapshotId>)> {
        let branch = self.head_branch(tree)?;
        let tip = self.tip_or_none(tree, &branch)?;
        Ok((branch, tip))
    }

    /// Write a branch ref (creating the branch and its metadata if needed).
    pub(crate) fn write_tip(&self, tree: &str, branch: &str, tip: Option<&str>) -> Result<()> {
        self.write_tips(tree, &[(branch, tip)], Vec::new())
    }

    /// Store the record of a snapshot just created and move `branch` to
    /// it, as one commit point.
    pub(crate) fn commit_snapshot(
        &self,
        tree: &str,
        branch: &str,
        snapshot: &Snapshot,
    ) -> Result<()> {
        let record = self.snapshot_record_file(snapshot)?;
        self.write_tips(
            tree,
            &[(branch, Some(&snapshot.id))],
            record.into_iter().collect(),
        )
    }

    /// Store the records of `snapshots` (those not stored yet) and point
    /// the branches in `tips` at their new tips, as one commit point.
    /// `SnapshotNotFound` if a tip is neither stored nor in `snapshots`.
    pub(crate) fn commit_history(
        &self,
        tree: &str,
        snapshots: &[Snapshot],
        tips: &[(&str, Option<&str>)],
    ) -> Result<()> {
        let mut files = Vec::with_capacity(snapshots.len() + tips.len());
        let mut fresh = HashSet::new();
        for snapshot in snapshots {
            if !fresh.insert(snapshot.id.as_str()) {
                continue;
            }
            if let Some(file) = self.snapshot_record_file(snapshot)? {
                files.push(file);
            }
        }
        if tips.is_empty() {
            return fsutil::write_atomic_commit_batch(&files);
        }
        let _lock = self.lock_tree(tree)?;
        for (_, tip) in tips {
            if let Some(id) = tip {
                if !fresh.contains(id) && !self.has_snapshot(id) {
                    return Err(SdkError::SnapshotNotFound(id.to_string()));
                }
            }
        }
        self.write_tips(tree, tips, files)
    }

    /// Write branch refs (creating branches and their metadata as needed)
    /// as one commit point. `files` are written in the same commit and
    /// renamed into place before the refs: what the new tips refer to.
    fn write_tips(
        &self,
        tree: &str,
        tips: &[(&str, Option<&str>)],
        mut files: Vec<(PathBuf, Vec<u8>)>,
    ) -> Result<()> {
        // A ref without a tip refers to nothing and an empty file is its
        // whole content, so it needs neither the data written so far nor
        // itself flushed: after a crash the branch is as it was or empty.
        let commit = !files.is_empty() || tips.iter().any(|(_, tip)| tip.is_some());
        for (branch, tip) in tips {
            let path = self.branch_ref_path(tree, branch)?;
            if !path.is_file() {
                self.check_ref_layout(&self.branches_dir(tree), branch)?;
            }
            files.push((path, tip.unwrap_or("").as_bytes().to_vec()));
        }
        if commit {
            // The commit point: objects and snapshot records written so far
            // are made durable before the refs that make them reachable.
            fsutil::write_atomic_commit_batch(&files)?;
        } else {
            for (path, data) in &files {
                fsutil::write_atomic(path, data)?;
            }
        }
        let mut meta = self.branch_meta(tree)?;
        let mut created = false;
        for (branch, _) in tips {
            if !meta.contains_key(*branch) {
                meta.insert(
                    branch.to_string(),
                    BranchMeta {
                        created_at: Utc::now(),
                        archived: false,
                    },
                );
                created = true;
            }
        }
        if created {
            fsutil::write_json(&self.branch_meta_path(tree), &meta)?;
        }
        Ok(())
    }

    /// Refuse names that collide with the directory layout of existing refs
    /// (`a` vs `a/b`).
    fn check_ref_layout(&self, dir: &Path, name: &str) -> Result<()> {
        let mut prefix = String::new();
        let parts: Vec<&str> = name.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if dir.join(&prefix).is_file() {
                return Err(SdkError::InvalidArgument(format!(
                    "branch name {name} conflicts with existing branch {prefix}"
                )));
            }
        }
        if dir.join(name).is_dir() {
            return Err(SdkError::InvalidArgument(format!(
                "branch name {name} conflicts with existing branches under {name}/"
            )));
        }
        Ok(())
    }

    fn branch_meta(&self, tree: &str) -> Result<BranchMetaMap> {
        Ok(fsutil::read_json_opt(&self.branch_meta_path(tree))?.unwrap_or_default())
    }

    fn set_archived(&self, tree: &str, branch: &str, archived: bool) -> Result<()> {
        let mut meta = self.branch_meta(tree)?;
        let created_at = match meta.get(branch) {
            Some(m) => m.created_at,
            None => file_mtime(&self.branch_ref_path(tree, branch)?)?,
        };
        meta.insert(
            branch.to_string(),
            BranchMeta {
                created_at,
                archived,
            },
        );
        fsutil::write_json(&self.branch_meta_path(tree), &meta)
    }

    /// `BranchNotFound` if missing; `InvalidArgument` if archived.
    fn ensure_active_branch(&self, tree: &str, name: &str) -> Result<()> {
        if !self.branch_exists(tree, name) {
            return Err(SdkError::BranchNotFound(name.to_string()));
        }
        if self
            .branch_meta(tree)?
            .get(name)
            .is_some_and(|m| m.archived)
        {
            return Err(SdkError::InvalidArgument(format!(
                "branch {name} is archived; restore it first"
            )));
        }
        Ok(())
    }

    // ---- history-v2 (§16.10): ref restoration for `wt undo` / `wt redo` ----

    /// Set a branch ref (tip and archived flag) or, with `None`, remove the
    /// branch. Does not touch the working tree or the reflog.
    pub(crate) fn restore_branch_ref(
        &self,
        tree: &str,
        name: &str,
        state: Option<&super::oplog::BranchRef>,
    ) -> Result<()> {
        match state {
            Some(b) => {
                self.write_tip(tree, name, b.tip.as_deref())?;
                if self
                    .branch_meta(tree)?
                    .get(name)
                    .is_some_and(|m| m.archived)
                    != b.archived
                {
                    self.set_archived(tree, name, b.archived)?;
                }
                Ok(())
            }
            None => {
                let path = self.branch_ref_path(tree, name)?;
                fsutil::remove_file_if_exists(&path)?;
                if let Some(parent) = path.parent() {
                    fsutil::prune_empty_dirs(parent, &self.branches_dir(tree));
                }
                let mut meta = self.branch_meta(tree)?;
                if meta.remove(name).is_some() {
                    fsutil::write_json(&self.branch_meta_path(tree), &meta)?;
                }
                Ok(())
            }
        }
    }

    /// Write a tag record or, with `None`, remove the tag.
    pub(crate) fn restore_tag_ref(
        &self,
        tree: &str,
        name: &str,
        tag: Option<&TagInfo>,
    ) -> Result<()> {
        let path = self.tag_path(tree, name)?;
        match tag {
            Some(t) => fsutil::write_json(&path, t),
            None => {
                fsutil::remove_file_if_exists(&path)?;
                if let Some(parent) = path.parent() {
                    fsutil::prune_empty_dirs(parent, &self.tags_dir(tree));
                }
                Ok(())
            }
        }
    }

    // ---- end history-v2 ----

    pub(crate) fn create_branch_unlocked(
        &self,
        tree: &str,
        name: &str,
        from: Option<&str>,
    ) -> Result<BranchInfo> {
        self.load_tree(tree)?;
        names::validate_ref_name("branch", name)?;
        if self.branch_exists(tree, name) {
            return Err(SdkError::BranchExists(name.to_string()));
        }
        let tip = match from {
            Some(rev) => Some(self.resolve(tree, rev)?.id),
            None => self.head_tip(tree)?.1,
        };
        self.write_tip(tree, name, tip.as_deref())?;
        self.append_reflog(&ReflogEntry {
            at: Utc::now(),
            tree: tree.to_string(),
            branch: name.to_string(),
            action: "branch.create".into(),
            old: None,
            new: tip.clone(),
            message: format!("created branch {name}"),
        })?;
        let created_at = self
            .branch_meta(tree)?
            .get(name)
            .map(|m| m.created_at)
            .unwrap_or_else(Utc::now);
        Ok(BranchInfo {
            name: name.to_string(),
            tip,
            is_current: self.head_branch(tree)? == name,
            created_at,
            archived: false,
            upstream_tip: self.remote_tip(tree, UPSTREAM_REMOTE, name)?,
        })
    }
}

/// Read a ref file: `None` if missing, `Some(None)` if empty.
fn read_ref(path: &Path) -> Result<Option<Option<SnapshotId>>> {
    Ok(fsutil::read_string_opt(path)?.map(|s| {
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_string())
    }))
}

fn file_mtime(path: &Path) -> Result<DateTime<Utc>> {
    Ok(DateTime::<Utc>::from(fs::metadata(path)?.modified()?))
}

/// Recursively list ref files under `dir` as '/'-joined names, stripping
/// `suffix` (files without it are skipped). Temp files are ignored.
fn list_ref_files(dir: &Path, suffix: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, prefix)) = stack.pop() {
        let entries = match fs::read_dir(&path) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name.starts_with(fsutil::TEMP_PREFIX) {
                continue;
            }
            let full = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push((entry.path(), full));
            } else if ft.is_file() {
                if let Some(stripped) = full.strip_suffix(suffix) {
                    out.push(stripped.to_string());
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{InitOptions, Manifest};

    fn init() -> (tempfile::TempDir, Repository, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path(), InitOptions::default()).unwrap();
        let tree = repo.root_tree().unwrap().name;
        (dir, repo, tree)
    }

    /// A snapshot record that is not stored yet.
    fn record(repo: &Repository, id: &str, parents: &[&str]) -> Snapshot {
        Snapshot {
            id: id.to_string(),
            tree_id: "tree".into(),
            branch: "main".into(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            manifest: repo.write_manifest(&Manifest::default()).unwrap(),
            author: "test".into(),
            message: id.to_string(),
            created_at: Utc::now(),
            auto_generated: false,
            dependencies: Vec::new(),
            reverts: None,
            signature: None,
        }
    }

    #[test]
    fn commit_history_stores_records_and_moves_branches() {
        let (_dir, repo, tree) = init();
        let (s1, s2) = (record(&repo, "s1", &[]), record(&repo, "s2", &["s1"]));
        repo.commit_history(
            &tree,
            &[s1.clone(), s2.clone(), s1.clone()],
            &[
                ("main", Some("s2")),
                ("team/feature", Some("s1")),
                ("blank", None),
            ],
        )
        .unwrap();
        assert_eq!(repo.get_snapshot("s1").unwrap(), s1);
        assert_eq!(repo.get_snapshot("s2").unwrap(), s2);
        assert_eq!(repo.read_tip(&tree, "main").unwrap().as_deref(), Some("s2"));
        assert_eq!(
            repo.read_tip(&tree, "team/feature").unwrap().as_deref(),
            Some("s1")
        );
        assert_eq!(repo.read_tip(&tree, "blank").unwrap(), None);
        // New branches are listed (their metadata was written once).
        let names: Vec<String> = repo
            .branches(&tree, false)
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        assert_eq!(names, ["blank", "main", "team/feature"]);

        // Records alone (a fetch), and records that are already stored.
        let s3 = record(&repo, "s3", &["s2"]);
        repo.commit_history(&tree, &[s3.clone(), s1], &[]).unwrap();
        assert!(repo.has_snapshot("s3"));
        assert_eq!(repo.read_tip(&tree, "main").unwrap().as_deref(), Some("s2"));
        repo.commit_history(&tree, &[], &[]).unwrap();
    }

    #[test]
    fn commit_history_refuses_a_tip_without_a_record() {
        let (_dir, repo, tree) = init();
        let s1 = record(&repo, "s1", &[]);
        let err = repo
            .commit_history(
                &tree,
                std::slice::from_ref(&s1),
                &[("main", Some("s1")), ("other", Some("missing"))],
            )
            .unwrap_err();
        assert!(matches!(err, SdkError::SnapshotNotFound(id) if id == "missing"));
        // Nothing of the commit was written.
        assert!(!repo.has_snapshot("s1"));
        assert_eq!(repo.read_tip(&tree, "main").unwrap(), None);
        assert!(!repo.branch_exists(&tree, "other"));
    }

    #[test]
    fn commit_snapshot_writes_the_record_with_the_ref() {
        let (_dir, repo, tree) = init();
        let s1 = record(&repo, "s1", &[]);
        repo.commit_snapshot(&tree, "main", &s1).unwrap();
        assert_eq!(repo.get_snapshot("s1").unwrap(), s1);
        assert_eq!(repo.read_tip(&tree, "main").unwrap().as_deref(), Some("s1"));
        // An empty tip needs no commit point; the branch becomes empty.
        repo.write_tip(&tree, "main", None).unwrap();
        assert_eq!(repo.read_tip(&tree, "main").unwrap(), None);
        assert!(repo.has_snapshot("s1"));
    }
}
