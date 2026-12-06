//! The files a comparison changes, as a tree of their directories.

use std::collections::{BTreeMap, HashSet};

use gpui::SharedString;
use gpui_component::tree::TreeItem;

/// A directory's id: its path with a slash after it, which no file's has.
pub fn dir_id(path: &str) -> SharedString {
    format!("{path}/").into()
}

/// `paths` as a tree: directories first, then files, each by name; a
/// directory holding a single directory and nothing else shown as one
/// (`src/review`). Every directory is open but those in `collapsed`. A
/// file's id is its path.
pub fn items<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    collapsed: &HashSet<SharedString>,
) -> Vec<TreeItem> {
    let mut root = Dir::default();
    for path in paths {
        let mut dir = &mut root;
        let mut parts: Vec<&str> = path.split('/').collect();
        let name = parts.pop().unwrap_or_default();
        for part in parts {
            dir = dir.dirs.entry(part.to_string()).or_default();
        }
        dir.files.push((name.to_string(), path.to_string()));
    }
    root.items("", collapsed)
}

#[derive(Default)]
struct Dir {
    dirs: BTreeMap<String, Dir>,
    /// Name and path.
    files: Vec<(String, String)>,
}

impl Dir {
    fn items(self, at: &str, collapsed: &HashSet<SharedString>) -> Vec<TreeItem> {
        let mut items = Vec::new();
        for (name, mut dir) in self.dirs {
            let mut label = name;
            let mut path = join(at, &label);
            // One directory in another and nothing else: one row.
            while dir.files.is_empty() && dir.dirs.len() == 1 {
                let (name, inner) = dir.dirs.into_iter().next().expect("one");
                label = format!("{label}/{name}");
                path = join(at, &label);
                dir = inner;
            }
            let id = dir_id(&path);
            let open = !collapsed.contains(&id);
            items.push(
                TreeItem::new(id, label)
                    .children(dir.items(&path, collapsed))
                    .expanded(open),
            );
        }
        let mut files = self.files;
        files.sort();
        items.extend(
            files
                .into_iter()
                .map(|(name, path)| TreeItem::new(path, name)),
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

    /// The tree as lines: each item's id, indented by its depth, with `-`
    /// for a collapsed directory.
    fn lines(items: &[TreeItem], depth: usize, out: &mut Vec<String>) {
        for item in items {
            let fold = if item.is_folder() && !item.is_expanded() {
                "-"
            } else {
                ""
            };
            out.push(format!(
                "{}{fold}{} {}",
                "  ".repeat(depth),
                item.label,
                item.id
            ));
            lines(&item.children, depth + 1, out);
        }
    }

    fn tree(paths: &[&str], collapsed: &[&str]) -> Vec<String> {
        let collapsed = collapsed.iter().map(|id| SharedString::from(*id)).collect();
        let mut out = Vec::new();
        lines(&items(paths.iter().copied(), &collapsed), 0, &mut out);
        out
    }

    #[test]
    fn directories_come_first_and_single_ones_are_joined() {
        assert_eq!(
            tree(
                &[
                    "README.md",
                    "src/review/view.rs",
                    "src/review/store.rs",
                    "src/main.rs",
                    "docs/a/b/c.md",
                ],
                &[]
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

    #[test]
    fn collapsed_directories_stay_collapsed() {
        assert_eq!(
            tree(&["src/a.rs", "lib/b.rs"], &["src/"]),
            [
                "lib lib/",
                "  b.rs lib/b.rs",
                "-src src/",
                "  a.rs src/a.rs"
            ]
        );
    }
}
