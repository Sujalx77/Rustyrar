//! The folders of the open archive, for the pane beside the file list.

use std::collections::HashSet;

use rustyrar_core::ArchiveEntry;

/// Levels that are shown. A name can have thousands of them, and each folder keeps its whole path. The
/// file list still leads to what is deeper.
const MAX_DEPTH: usize = 64;

pub struct Folder {
    /// Path inside the archive, as in the file list.
    pub path: String,
    /// 0 for a folder at the top of the archive.
    pub depth: usize,
    /// The index after the last folder below this one.
    end: usize,
}

impl Folder {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }
}

#[derive(Default)]
pub struct FolderTree {
    /// Each folder is followed by those below it.
    folders: Vec<Folder>,
    open: HashSet<String>,
    /// A folder to scroll to.
    wanted: Option<String>,
}

impl FolderTree {
    /// Folders do not need an entry of their own.
    pub fn new(entries: &[ArchiveEntry]) -> Self {
        let mut paths: HashSet<String> = HashSet::new();
        for entry in entries {
            let path = super::normalize_archive_path(&entry.path);
            let mut ends: Vec<usize> = path.match_indices('/').map(|(i, _)| i).collect();
            if entry.is_dir && !path.is_empty() {
                ends.push(path.len());
            }
            ends.truncate(MAX_DEPTH);
            // The parents of a folder that is known are known as well.
            for end in ends.into_iter().rev() {
                if !paths.insert(path[..end].to_owned()) {
                    break;
                }
            }
        }
        let mut paths: Vec<String> = paths.into_iter().collect();
        paths.sort_by_cached_key(|path| {
            path.split('/').map(|name| (name.to_lowercase(), name.to_owned())).collect::<Vec<_>>()
        });

        let mut folders: Vec<Folder> = Vec::with_capacity(paths.len());
        let mut parents: Vec<usize> = Vec::new();
        for (i, path) in paths.into_iter().enumerate() {
            let depth = path.matches('/').count();
            for done in parents.drain(depth..) {
                folders[done].end = i;
            }
            parents.push(i);
            folders.push(Folder { path, depth, end: i + 1 });
        }
        let count = folders.len();
        for last in parents {
            folders[last].end = count;
        }

        let mut tree = Self { folders, ..Self::default() };
        // A single folder that holds everything says little when it is closed.
        if tree.folders.first().is_some_and(|first| first.end == count) {
            tree.toggle(0);
        }
        tree
    }

    /// The indexes of the folders that no closed folder hides.
    pub fn rows(&self) -> Vec<usize> {
        let mut rows = Vec::new();
        let mut i = 0;
        while let Some(folder) = self.folders.get(i) {
            rows.push(i);
            i = if self.is_open(i) { i + 1 } else { folder.end };
        }
        rows
    }

    pub fn get(&self, i: usize) -> &Folder {
        &self.folders[i]
    }

    pub fn has_folders(&self, i: usize) -> bool {
        self.folders[i].end > i + 1
    }

    pub fn is_open(&self, i: usize) -> bool {
        self.open.contains(&self.folders[i].path)
    }

    pub fn toggle(&mut self, i: usize) {
        let path = &self.folders[i].path;
        if !self.open.remove(path) {
            self.open.insert(path.clone());
        }
    }

    /// Open the folders on the way to this one, and scroll to it.
    pub fn reveal(&mut self, path: &str) {
        for (end, _) in path.match_indices('/').take(MAX_DEPTH) {
            self.open.insert(path[..end].to_owned());
        }
        self.wanted = Some(path.to_owned());
    }

    /// The folder to scroll to, once.
    pub fn take_wanted(&mut self) -> Option<String> {
        self.wanted.take()
    }
}

/// The file or folder at the top of the archive, if there is only one.
#[cfg(any(windows, test))]
pub fn only_top_item(entries: &[ArchiveEntry]) -> Option<String> {
    let mut only: Option<String> = None;
    for entry in entries {
        let path = super::normalize_archive_path(&entry.path);
        let top = path.split('/').next().unwrap_or_default();
        match &only {
            _ if top.is_empty() => {}
            Some(known) if known != top => return None,
            Some(_) => {}
            None => only = Some(top.to_owned()),
        }
    }
    only
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(paths: &[&str]) -> Vec<ArchiveEntry> {
        paths.iter().map(|path| crate::followup_tests::entry(path, path.ends_with('/'))).collect()
    }

    fn shown(tree: &FolderTree) -> Vec<&str> {
        tree.rows().into_iter().map(|i| tree.get(i).path.as_str()).collect()
    }

    #[test]
    fn folders_open_and_close() {
        let mut tree = FolderTree::new(&entries(&["b/x/1.txt", "B2/", "a/y/z/2.txt", "a b/3.txt", "4.txt"]));
        assert_eq!(shown(&tree), ["a", "a b", "b", "B2"]);
        assert!(tree.has_folders(0));
        tree.toggle(0);
        assert_eq!(shown(&tree), ["a", "a/y", "a b", "b", "B2"]);
        tree.toggle(1);
        assert_eq!(shown(&tree), ["a", "a/y", "a/y/z", "a b", "b", "B2"]);
        assert_eq!((tree.get(2).name(), tree.get(2).depth), ("z", 2));
        assert!(!tree.has_folders(2));
        tree.toggle(0);
        assert_eq!(shown(&tree), ["a", "a b", "b", "B2"]);
    }

    #[test]
    fn the_way_to_a_folder_is_opened() {
        let mut tree = FolderTree::new(&entries(&["a/y/z/2.txt", "b/1.txt"]));
        tree.reveal("a/y/z");
        assert_eq!(shown(&tree), ["a", "a/y", "a/y/z", "b"]);
        assert_eq!(tree.take_wanted().as_deref(), Some("a/y/z"));
        assert_eq!(tree.take_wanted(), None);
    }

    #[test]
    fn a_single_folder_is_open() {
        assert_eq!(shown(&FolderTree::new(&entries(&["a/b/1.txt", "a/c/2.txt"]))), ["a", "a/b", "a/c"]);
        assert!(shown(&FolderTree::new(&entries(&["1.txt"]))).is_empty());
    }

    #[test]
    fn a_very_deep_name_is_cut() {
        let mut tree = FolderTree::new(&entries(&[&"a/".repeat(30_000)]));
        tree.reveal(&vec!["a"; 200].join("/"));
        assert_eq!(tree.rows().len(), MAX_DEPTH);
        assert_eq!(tree.open.len(), MAX_DEPTH);
    }

    #[test]
    fn one_item_at_the_top_is_found() {
        assert_eq!(only_top_item(&entries(&["a/", "a/1.txt", "a/b/2.txt"])).as_deref(), Some("a"));
        assert_eq!(only_top_item(&entries(&["1.txt"])).as_deref(), Some("1.txt"));
        assert_eq!(only_top_item(&entries(&["a/1.txt", "2.txt"])), None);
        assert_eq!(only_top_item(&entries(&["a/1.txt", "A/2.txt"])), None);
        assert_eq!(only_top_item(&[]), None);
    }
}
