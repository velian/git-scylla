//! The persisted configuration: roots, editor, terminal, custom commands, and
//! how the grid shows worktrees.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct Config {
    pub roots: Vec<PathBuf>,
    pub editor: Option<String>,
    pub terminal: Option<String>,
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub fetch_interval_secs: Option<u64>,
    pub custom: Vec<CustomCommand>,
    /// Whether a family's worktrees start shown or hidden under its parent.
    pub worktrees_start: WorktreesStart,
    /// The state the user picked for a parent, by its path, which beats
    /// `worktrees_start`. Cleared when `worktrees_start` changes.
    #[cfg_attr(feature = "ts", ts(type = "Record<string, boolean>"))]
    pub collapsed: BTreeMap<PathBuf, bool>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorktreesStart {
    #[default]
    Expanded,
    Collapsed,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomCommand {
    pub name: String,
    pub args: Vec<String>,
    pub network: bool,
    pub mutating: bool,
    pub acknowledged: bool,
}

impl Default for CustomCommand {
    fn default() -> Self {
        Self {
            name: String::new(),
            args: Vec::new(),
            network: true,
            mutating: true,
            acknowledged: false,
        }
    }
}

impl Config {
    pub fn put_custom(&mut self, mut command: CustomCommand) {
        match self.custom.iter_mut().find(|c| c.name == command.name) {
            Some(existing) => {
                if existing.args != command.args {
                    command.acknowledged = false;
                }
                *existing = command;
            }
            None => self.custom.push(command),
        }
        self.custom.sort_by(|a, b| a.name.cmp(&b.name));
    }

    pub fn remove_custom(&mut self, name: &str) -> bool {
        let before = self.custom.len();
        self.custom.retain(|c| c.name != name);
        self.custom.len() != before
    }
}

impl Config {
    /// Are this parent's worktrees hidden?
    pub fn is_collapsed(&self, parent: &Path) -> bool {
        self.collapsed
            .get(parent)
            .copied()
            .unwrap_or(self.worktrees_start == WorktreesStart::Collapsed)
    }

    /// Remember the state the user picked for one parent.
    pub fn set_collapsed(&mut self, parent: PathBuf, collapsed: bool) {
        self.collapsed.insert(parent, collapsed);
    }

    /// Change how every family starts, forgetting the states picked so far,
    /// so the new setting applies to every family. Setting it to what it is
    /// already changes nothing.
    pub fn set_worktrees_start(&mut self, start: WorktreesStart) {
        if self.worktrees_start != start {
            self.worktrees_start = start;
            self.collapsed.clear();
        }
    }

    pub fn add_root(&mut self, root: PathBuf) -> bool {
        if self.roots.iter().any(|r| root.starts_with(r)) {
            return false;
        }
        self.roots.retain(|r| !r.starts_with(&root));
        self.roots.push(root);
        self.roots.sort();
        true
    }

    pub fn remove_root(&mut self, root: &Path) -> bool {
        let before = self.roots.len();
        self.roots.retain(|r| r != root);
        self.roots.len() != before
    }
}

const FILE: &str = "config.json";

pub fn path() -> Option<PathBuf> {
    git_scylla_store::path(FILE)
}

pub fn load() -> Config {
    git_scylla_store::load_json(FILE).unwrap_or_default()
}

pub fn save(config: &Config) -> Result<(), git_scylla_store::StoreError> {
    git_scylla_store::save_json(FILE, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_custom_command_is_saved_and_replaced_by_name() {
        let mut c = Config::default();
        c.put_custom(CustomCommand {
            name: "prune".into(),
            args: vec!["remote".into(), "prune".into(), "origin".into()],
            ..Default::default()
        });
        c.put_custom(CustomCommand {
            name: "gc".into(),
            args: vec!["gc".into()],
            ..Default::default()
        });
        assert_eq!(c.custom.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["gc", "prune"]);
        assert!(c.remove_custom("gc"));
        assert!(!c.remove_custom("gc"));
        assert_eq!(c.custom.len(), 1);
    }

    #[test]
    fn editing_the_argv_clears_the_acknowledgement() {
        let mut c = Config::default();
        c.put_custom(CustomCommand {
            name: "thing".into(),
            args: vec!["gc".into()],
            acknowledged: true,
            ..Default::default()
        });
        c.put_custom(CustomCommand {
            name: "thing".into(),
            args: vec!["push".into(), "--mirror".into()],
            acknowledged: true,
            ..Default::default()
        });
        assert!(!c.custom[0].acknowledged, "an edited command kept its acknowledgement");
    }

    #[test]
    fn renaming_leaves_the_acknowledgement_alone() {
        let mut c = Config::default();
        c.put_custom(CustomCommand {
            name: "thing".into(),
            args: vec!["gc".into()],
            acknowledged: true,
            ..Default::default()
        });
        c.put_custom(CustomCommand {
            name: "thing".into(),
            args: vec!["gc".into()],
            acknowledged: true,
            ..Default::default()
        });
        assert!(c.custom[0].acknowledged);
    }

    #[test]
    fn a_root_inside_an_existing_one_is_not_added_twice() {
        let mut c = Config::default();
        assert!(c.add_root("/work".into()));
        assert!(!c.add_root("/work/api".into()));
        assert_eq!(c.roots, vec![PathBuf::from("/work")]);
    }

    #[test]
    fn a_root_containing_existing_ones_replaces_them() {
        let mut c = Config::default();
        c.add_root("/work/api".into());
        c.add_root("/work/web".into());
        assert!(c.add_root("/work".into()));
        assert_eq!(c.roots, vec![PathBuf::from("/work")]);
    }

    #[test]
    fn unrelated_roots_coexist_in_a_stable_order() {
        let mut c = Config::default();
        c.add_root("/b".into());
        c.add_root("/a".into());
        assert_eq!(c.roots, vec![PathBuf::from("/a"), PathBuf::from("/b")]);
    }

    #[test]
    fn a_sibling_with_a_shared_prefix_is_not_treated_as_nested() {
        let mut c = Config::default();
        c.add_root("/work".into());
        assert!(c.add_root("/work-old".into()));
        assert_eq!(c.roots.len(), 2);
    }

    #[test]
    fn removing_reports_whether_anything_went() {
        let mut c = Config::default();
        c.add_root("/a".into());
        assert!(c.remove_root(Path::new("/a")));
        assert!(!c.remove_root(Path::new("/a")));
        assert!(c.roots.is_empty());
    }

    #[test]
    fn worktrees_start_expanded_and_a_parents_own_choice_is_remembered() {
        let mut c = Config::default();
        assert_eq!(c.worktrees_start, WorktreesStart::Expanded);
        assert!(!c.is_collapsed(Path::new("/w/app")));

        c.set_collapsed("/w/app".into(), true);
        assert!(c.is_collapsed(Path::new("/w/app")));
        assert!(!c.is_collapsed(Path::new("/w/lib")));

        // Remembered across a restart: it is part of what is saved.
        let back: Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(back.is_collapsed(Path::new("/w/app")));
    }

    #[test]
    fn changing_how_worktrees_start_forgets_every_parents_choice() {
        let mut c = Config::default();
        c.set_collapsed("/w/app".into(), true);
        c.set_collapsed("/w/lib".into(), false);

        c.set_worktrees_start(WorktreesStart::Collapsed);
        assert!(c.collapsed.is_empty());
        assert!(c.is_collapsed(Path::new("/w/lib")), "the new default applies to every family");

        c.set_collapsed("/w/lib".into(), false);
        c.set_worktrees_start(WorktreesStart::Collapsed);
        assert!(!c.is_collapsed(Path::new("/w/lib")), "setting it to what it was is no change");
    }

    #[test]
    fn a_corrupt_file_leaves_the_application_usable() {
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("GIT_SCYLLA_STATE_DIR", tmp.path());
        std::fs::write(tmp.path().join("config.json"), b"{ not json").unwrap();
        assert_eq!(load(), Config::default());
        std::env::remove_var("GIT_SCYLLA_STATE_DIR");
    }
}
