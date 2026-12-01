//! The state of one walk over the `extends` chain of an `ESLint` config.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use rustc_hash::{FxHashMap, FxHashSet};

/// The configs already read, and the workspace packages of the project.
///
/// A project without an install has no `node_modules` link for a workspace
/// package, so an `extends` entry that names one is found by package name.
/// The walk gets the workspace index once, when the first entry needs it.
pub(super) struct ExtendsWalk<'a> {
    pub(super) visited: FxHashSet<PathBuf>,
    project_root: &'a Path,
    workspaces: Option<Arc<WorkspaceIndex>>,
}

impl<'a> ExtendsWalk<'a> {
    pub(super) fn new(project_root: &'a Path) -> Self {
        Self {
            visited: FxHashSet::default(),
            project_root,
            workspaces: None,
        }
    }

    /// The directory of the workspace package `name`, if the project declares
    /// one with that name.
    pub(super) fn workspace_package_dir(&mut self, name: &str) -> Option<PathBuf> {
        let project_root = self.project_root;
        self.workspaces
            .get_or_insert_with(|| workspace_index(project_root))
            .dirs
            .get(name)
            .cloned()
    }
}

/// The workspace packages of a project by name, and the stamps of the files
/// and directories that the discovery read.
struct WorkspaceIndex {
    dirs: FxHashMap<String, PathBuf>,
    stamps: Vec<(PathBuf, Stamp)>,
}

impl WorkspaceIndex {
    fn build(project_root: &Path) -> Self {
        let workspaces = fallow_config::discover_workspaces(project_root);
        let mut stamped: Vec<PathBuf> = ROOT_MANIFESTS
            .iter()
            .map(|name| project_root.join(name))
            .collect();
        for workspace in &workspaces {
            stamped.push(workspace.root.join("package.json"));
            if let Some(parent) = workspace.root.parent() {
                stamped.push(parent.to_path_buf());
            }
        }
        stamped.sort_unstable();
        stamped.dedup();
        Self {
            dirs: workspaces
                .into_iter()
                .map(|workspace| (workspace.name, workspace.root))
                .collect(),
            stamps: stamped
                .into_iter()
                .map(|path| {
                    let stamp = stamp(&path);
                    (path, stamp)
                })
                .collect(),
        }
    }

    /// True when no file or directory that the discovery read has changed.
    /// A new package directory changes the entries of its parent directory.
    fn is_current(&self) -> bool {
        self.stamps
            .iter()
            .all(|(path, stamped)| stamp(path) == *stamped)
    }
}

/// The root files that declare the workspace patterns.
const ROOT_MANIFESTS: &[&str] = &["package.json", "pnpm-workspace.yaml"];

/// A file's or directory's modification time and, for a directory, its entry
/// names. File times come from a coarse kernel clock, so a directory created
/// in the same tick as the last change leaves its parent's time unchanged
/// (measured: 199 of 200 back-to-back creations); its entries still differ.
#[derive(PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    entries: Option<Vec<OsString>>,
}

fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok();
    let entries = if meta.as_ref().is_some_and(std::fs::Metadata::is_dir) {
        entry_names(path)
    } else {
        None
    };
    Stamp {
        modified: meta.and_then(|meta| meta.modified().ok()),
        entries,
    }
}

fn entry_names(dir: &Path) -> Option<Vec<OsString>> {
    let mut names: Vec<OsString> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    names.sort_unstable();
    Some(names)
}

/// Workspace discovery reads every workspace manifest, and a project can have
/// one `ESLint` config per package. One index per project root, rebuilt when
/// a stamp changes, keeps the cost to one discovery per analysis run.
static WORKSPACE_INDEXES: LazyLock<Mutex<FxHashMap<PathBuf, Arc<WorkspaceIndex>>>> =
    LazyLock::new(Mutex::default);

fn workspace_index(project_root: &Path) -> Arc<WorkspaceIndex> {
    let cached = WORKSPACE_INDEXES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(project_root)
        .cloned();
    if let Some(index) = cached.filter(|index| index.is_current()) {
        return index;
    }
    let index = Arc::new(WorkspaceIndex::build(project_root));
    WORKSPACE_INDEXES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(project_root.to_path_buf(), Arc::clone(&index));
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn workspace_index_finds_packages_and_sees_a_new_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "package.json",
            r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
        );
        write(root, "packages/a/package.json", r#"{"name":"pkg-a"}"#);

        let mut walk = ExtendsWalk::new(root);
        assert_eq!(
            walk.workspace_package_dir("pkg-a"),
            Some(root.join("packages/a"))
        );
        assert_eq!(walk.workspace_package_dir("pkg-b"), None);

        write(root, "packages/b/package.json", r#"{"name":"pkg-b"}"#);
        let mut next_walk = ExtendsWalk::new(root);
        assert_eq!(
            next_walk.workspace_package_dir("pkg-b"),
            Some(root.join("packages/b"))
        );
    }

    #[test]
    fn workspace_index_sees_a_new_package_that_left_its_parent_time_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "package.json",
            r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
        );
        write(root, "packages/a/package.json", r#"{"name":"pkg-a"}"#);
        let packages = root.join("packages");
        let before = std::fs::metadata(&packages).unwrap().modified().unwrap();
        assert_eq!(ExtendsWalk::new(root).workspace_package_dir("pkg-b"), None);

        write(root, "packages/b/package.json", r#"{"name":"pkg-b"}"#);
        // What a coarse kernel clock does when both directories land in one tick.
        std::fs::File::open(&packages)
            .unwrap()
            .set_modified(before)
            .unwrap();
        assert_eq!(
            ExtendsWalk::new(root).workspace_package_dir("pkg-b"),
            Some(packages.join("b"))
        );
    }
}
