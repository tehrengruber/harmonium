//! The files of a comparison, as a tree of their directories.
//!
//! The directories are worked out once per set of files ([`Index`]); the
//! tree's items are made from them for the directories open, so a filter
//! and a directory opened cost what is open, not what the repository has.

use std::collections::{BTreeMap, HashMap};

use gpui::SharedString;
use gpui_component::tree::TreeItem;

/// A directory's id: its path with a slash after it, which no file's has.
pub fn dir_id(path: &str) -> SharedString {
    format!("{path}/").into()
}

/// Files by directory: directories first, then files, each by name; a
/// directory holding a single directory and nothing else made one
/// (`src/review`).
#[derive(Default)]
pub struct Index {
    root: Dir,
}

#[derive(Default)]
struct Dir {
    id: SharedString,
    label: SharedString,
    dirs: Vec<Dir>,
    /// Name and path, by name.
    files: Vec<(SharedString, SharedString)>,
    /// The diff shows a file in it.
    shown: bool,
}

impl Index {
    /// The files at `paths`, each with whether the diff shows it.
    pub fn new<'a>(paths: impl IntoIterator<Item = (&'a str, bool)>) -> Self {
        #[derive(Default)]
        struct Raw {
            dirs: BTreeMap<String, Raw>,
            files: Vec<(String, String)>,
            shown: bool,
        }
        fn build(raw: Raw, at: &str, name: String) -> Dir {
            let mut raw = raw;
            let mut label = name;
            // One directory in another and nothing else: one row.
            while !label.is_empty() && raw.files.is_empty() && raw.dirs.len() == 1 {
                let (name, inner) = raw.dirs.into_iter().next().expect("one");
                label = format!("{label}/{name}");
                raw = inner;
            }
            let path = join(at, &label);
            let mut files = raw.files;
            files.sort();
            Dir {
                id: if path.is_empty() {
                    SharedString::default()
                } else {
                    dir_id(&path)
                },
                label: label.into(),
                dirs: raw
                    .dirs
                    .into_iter()
                    .map(|(name, inner)| build(inner, &path, name))
                    .collect(),
                files: files
                    .into_iter()
                    .map(|(name, path)| (name.into(), path.into()))
                    .collect(),
                shown: raw.shown,
            }
        }
        let mut root = Raw::default();
        for (path, shown) in paths {
            let mut dir = &mut root;
            let mut parts: Vec<&str> = path.split('/').collect();
            let name = parts.pop().unwrap_or_default();
            for part in parts {
                dir.shown |= shown;
                dir = dir.dirs.entry(part.to_string()).or_default();
            }
            dir.shown |= shown;
            dir.files.push((name.to_string(), path.to_string()));
        }
        Self {
            root: build(root, "", String::new()),
        }
    }

    /// The tree's items. A directory is open as `opened` says, by its id,
    /// and otherwise when the diff shows something in it. In an open one,
    /// only the files `filter` lets through, by path, and the directories
    /// with any left; a closed one is not looked into, and stays. A file's
    /// id is its path.
    pub fn items(
        &self,
        opened: &HashMap<SharedString, bool>,
        filter: Option<&dyn Fn(&str) -> bool>,
    ) -> Vec<TreeItem> {
        self.root.items(opened, filter)
    }
}

impl Dir {
    fn items(
        &self,
        opened: &HashMap<SharedString, bool>,
        filter: Option<&dyn Fn(&str) -> bool>,
    ) -> Vec<TreeItem> {
        let mut items = Vec::new();
        for dir in &self.dirs {
            let open = opened.get(&dir.id).copied().unwrap_or(dir.shown);
            let children = if open {
                let children = dir.items(opened, filter);
                if children.is_empty() {
                    continue;
                }
                children
            } else {
                // Made when it is opened; until then a folder needs a child.
                vec![TreeItem::new(format!("{}…", dir.id), "…")]
            };
            items.push(
                TreeItem::new(dir.id.clone(), dir.label.clone())
                    .children(children)
                    .expanded(open),
            );
        }
        items.extend(
            self.files
                .iter()
                .filter(|(_, path)| filter.is_none_or(|passes| passes(path)))
                .map(|(name, path)| TreeItem::new(path.clone(), name.clone())),
        );
        items
    }
}

fn join(at: &str, name: &str) -> String {
    if at.is_empty() {
        name.to_string()
    } else {
        format!("{at}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tree as lines: each item's label and id, indented by its depth,
    /// with `-` before a closed directory, whose made-up child is left out.
    fn lines(items: &[TreeItem], depth: usize, out: &mut Vec<String>) {
        for item in items {
            let closed = item.is_folder() && !item.is_expanded();
            let fold = if closed { "-" } else { "" };
            out.push(format!(
                "{}{fold}{} {}",
                "  ".repeat(depth),
                item.label,
                item.id
            ));
            if !closed {
                lines(&item.children, depth + 1, out);
            }
        }
    }

    fn tree(paths: &[(&str, bool)], opened: &[(&str, bool)], filter: Option<&str>) -> Vec<String> {
        let opened = opened
            .iter()
            .map(|(id, open)| (SharedString::from(*id), *open))
            .collect();
        let passes = |path: &str| path.contains(filter.unwrap_or_default());
        let filter = filter.map(|_| &passes as &dyn Fn(&str) -> bool);
        let mut out = Vec::new();
        lines(
            &Index::new(paths.iter().copied()).items(&opened, filter),
            0,
            &mut out,
        );
        out
    }

    #[test]
    fn directories_come_first_and_single_ones_are_joined() {
        let shown = |path| (path, true);
        assert_eq!(
            tree(
                &[
                    shown("README.md"),
                    shown("src/review/view.rs"),
                    shown("src/review/store.rs"),
                    shown("src/main.rs"),
                    shown("docs/a/b/c.md"),
                ],
                &[],
                None
            ),
            [
                "docs/a/b docs/a/b/",
                "  c.md docs/a/b/c.md",
                "src src/",
                "  review src/review/",
                "    store.rs src/review/store.rs",
                "    view.rs src/review/view.rs",
                "  main.rs src/main.rs",
                "README.md README.md",
            ]
        );
    }

    const PATHS: [(&str, bool); 4] = [
        ("src/a.rs", true),
        ("src/b/c.rs", false),
        ("lib/d.rs", false),
        ("e.rs", false),
    ];

    #[test]
    fn only_directories_with_files_shown_are_open_until_said_otherwise() {
        assert_eq!(
            tree(&PATHS, &[], None),
            [
                "-lib lib/",
                "src src/",
                "  -b src/b/",
                "  a.rs src/a.rs",
                "e.rs e.rs",
            ]
        );
        assert_eq!(
            tree(&PATHS, &[("lib/", true), ("src/", false)], None),
            ["lib lib/", "  d.rs lib/d.rs", "-src src/", "e.rs e.rs"]
        );
    }

    #[test]
    fn a_filter_narrows_what_is_open_and_leaves_closed_directories_be() {
        assert_eq!(
            tree(&PATHS, &[], Some("e.")),
            ["-lib lib/", "src src/", "  -b src/b/", "e.rs e.rs"],
            "src stays: its closed b is not looked into"
        );
        assert_eq!(
            tree(&PATHS, &[("src/b/", true), ("lib/", true)], Some("d.")),
            ["lib lib/", "  d.rs lib/d.rs"],
            "open directories with nothing left go"
        );
    }
}
