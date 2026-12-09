//! The About page of the settings: which build this is, harmonium's license,
//! and the notices of everything third-party compiled in, as
//! `packaging/third-party-licenses.sh` collected them (see `build.rs`).

use std::collections::HashSet;
use std::sync::LazyLock;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, svg, AnyElement, Context, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};

use crate::theme;
use crate::ui;

const LICENSE: &str = include_str!("../LICENSE");
const THIRD_PARTY: &str = include_str!(concat!(env!("OUT_DIR"), "/third-party-licenses"));

/// One license text, and the crates (or other parts) it is the notice of.
#[derive(Debug, PartialEq)]
struct Notice {
    used_by: Vec<String>,
    text: String,
}

/// The notices under one license, in the file's order.
#[derive(Debug, PartialEq)]
struct Group {
    license: String,
    notices: Vec<Notice>,
}

static GROUPS: LazyLock<Vec<Group>> = LazyLock::new(|| parse(THIRD_PARTY));

/// Reads `packaging/about.hbs`'s layout: each notice opens with its license's
/// name between two rules of `=`, then the crates under `Used by:` up to a
/// blank line, then the text up to the next notice. A part the script adds
/// (a crate's NOTICE file, the icons) has no `Used by:`; its heading names
/// it instead.
fn parse(file: &str) -> Vec<Group> {
    let lines: Vec<&str> = file.lines().collect();
    let is_rule = |line: &str| line.len() >= 40 && line.chars().all(|c| c == '=');
    let heading_at = |i: usize| {
        i + 2 < lines.len()
            && is_rule(lines[i])
            && is_rule(lines[i + 2])
            && !lines[i + 1].is_empty()
    };
    let mut groups: Vec<Group> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !heading_at(i) {
            i += 1;
            continue;
        }
        let license = lines[i + 1].trim().to_string();
        i += 3;
        while i < lines.len() && lines[i].trim().is_empty() {
            i += 1;
        }
        let mut used_by = Vec::new();
        if lines.get(i).is_some_and(|line| line.trim() == "Used by:") {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                used_by.push(lines[i].trim().to_string());
                i += 1;
            }
        }
        let start = i;
        while i < lines.len() && !heading_at(i) {
            i += 1;
        }
        let text = lines[start..i].join("\n").trim().to_string();
        let notice = Notice { used_by, text };
        match groups.iter_mut().find(|group| group.license == license) {
            Some(group) => group.notices.push(notice),
            None => groups.push(Group {
                license,
                notices: vec![notice],
            }),
        }
    }
    groups
}

/// A `Used by:` line without its repository: `name version (url)` to
/// `name version`. The repository is shown with the text, once opened.
fn crate_name(line: &str) -> &str {
    line.split_once(" (").map_or(line, |(name, _)| name)
}

/// What this binary was built from, as `build.rs` found it.
fn build_rows() -> Vec<(&'static str, String)> {
    let commit = env!("HARMONIUM_COMMIT");
    let commit = if commit.is_empty() {
        "unknown (not built from a git checkout)".to_string()
    } else {
        let mut text = commit.to_string();
        let date = env!("HARMONIUM_COMMIT_DATE");
        if !date.is_empty() {
            text.push_str(&format!(" ({date})"));
        }
        if env!("HARMONIUM_DIRTY") == "true" {
            text.push_str(", with uncommitted changes");
        }
        text
    };
    vec![
        ("Version", env!("CARGO_PKG_VERSION").to_string()),
        ("Commit", commit),
        (
            "Build",
            format!(
                "{}, {}",
                env!("HARMONIUM_PROFILE"),
                env!("HARMONIUM_TARGET")
            ),
        ),
    ]
}

/// Which disclosure rows are open: a group by its index, a notice by its
/// group's and its own.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Row {
    Group(usize),
    Notice(usize, usize),
}

#[derive(Default)]
pub struct AboutPage {
    open: HashSet<Row>,
}

impl AboutPage {
    fn toggle(&mut self, row: Row, cx: &mut Context<Self>) {
        if !self.open.remove(&row) {
            self.open.insert(row);
        }
        cx.notify();
    }

    /// A row that opens and closes what is under it.
    fn disclosure(
        &self,
        id: impl Into<ElementId>,
        row: Row,
        label: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let open = self.open.contains(&row);
        div()
            .id(id)
            .flex()
            // At the top, beside the first line of a label that wraps.
            .items_start()
            .gap_1()
            .px_1()
            .rounded(theme::CORNER_RADIUS)
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover_bg()))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(row, cx)))
            .child(
                svg()
                    .path(if open {
                        "icons/chevron-down.svg"
                    } else {
                        "icons/chevron-right.svg"
                    })
                    .size_3()
                    .flex_none()
                    .mt_1()
                    .text_color(theme::fg_dim()),
            )
            .child(div().min_w_0().text_color(theme::fg()).child(label.into()))
            .children(detail.map(|detail| div().text_color(theme::fg_dim()).child(detail)))
            .into_any_element()
    }
}

/// A heading within the page, as the other settings pages draw theirs.
fn section(text: &'static str, about: Option<&'static str>, first: bool) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .when(!first, |s| s.mt_4())
        .child(
            div()
                .text_color(theme::fg())
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(text),
        )
        .children(about.map(|about| div().text_color(theme::fg_dim()).text_xs().child(about)))
        .into_any_element()
}

/// A license's text: small, and selectable to copy from.
fn license_text(id: impl Into<ElementId>, text: impl Into<SharedString>) -> AnyElement {
    div()
        .pl_4()
        .text_xs()
        .text_color(theme::fg_dim())
        .child(ui::selectable(id, text))
        .into_any_element()
}

impl Render for AboutPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows = vec![section(
            "Harmonium",
            Some(env!("CARGO_PKG_DESCRIPTION")),
            true,
        )];
        rows.extend(build_rows().into_iter().map(|(label, value)| {
            div()
                .flex()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .w_24()
                        .flex_none()
                        .text_xs()
                        .text_color(theme::fg_dim())
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(theme::fg())
                        .child(ui::selectable(ElementId::Name(label.into()), value)),
                )
                .into_any_element()
        }));
        rows.push(section(
            "License",
            Some("Harmonium is distributed under the MIT license."),
            false,
        ));
        rows.push(license_text("license-text", LICENSE));

        let groups = &*GROUPS;
        let crates: usize = groups
            .iter()
            .flat_map(|group| &group.notices)
            .map(|notice| notice.used_by.len())
            .sum();
        rows.push(section(
            "Third-party software",
            Some("Harmonium is built with these, each under its own license."),
            false,
        ));
        if groups.is_empty() {
            rows.push(
                div()
                    .text_sm()
                    .text_color(theme::fg_dim())
                    .child(
                        "Not included in this build. Packaged builds carry them; \
                         packaging/third-party-licenses.sh collects them before building.",
                    )
                    .into_any_element(),
            );
        } else {
            rows.push(
                div()
                    .text_xs()
                    .text_color(theme::fg_dim())
                    .child(format!("{crates} crates, and the icons."))
                    .into_any_element(),
            );
        }
        for (g, group) in groups.iter().enumerate() {
            let used: usize = group.notices.iter().map(|n| n.used_by.len()).sum();
            let detail = (used > 0).then(|| {
                SharedString::from(format!("{used} crate{}", if used == 1 { "" } else { "s" }))
            });
            rows.push(self.disclosure(
                ElementId::Name(format!("license-group-{g}").into()),
                Row::Group(g),
                group.license.clone(),
                detail,
                cx,
            ));
            if !self.open.contains(&Row::Group(g)) {
                continue;
            }
            // A part added by hand is its group's only notice: its text
            // straight under the heading, with nothing more to open.
            if let [notice] = group.notices.as_slice() {
                if notice.used_by.is_empty() {
                    rows.push(license_text(
                        ElementId::Name(format!("license-{g}-0").into()),
                        notice.text.clone(),
                    ));
                    continue;
                }
            }
            for (n, notice) in group.notices.iter().enumerate() {
                let row = Row::Notice(g, n);
                rows.push(
                    div()
                        .pl_4()
                        .child(
                            self.disclosure(
                                ElementId::Name(format!("license-{g}-{n}").into()),
                                row,
                                notice
                                    .used_by
                                    .iter()
                                    .map(|crate_| crate_name(crate_))
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                None,
                                cx,
                            ),
                        )
                        .into_any_element(),
                );
                if self.open.contains(&row) {
                    rows.push(
                        div()
                            .pl_4()
                            .child(license_text(
                                ElementId::Name(format!("license-text-{g}-{n}").into()),
                                format!("{}\n\n{}", notice.used_by.join("\n"), notice.text),
                            ))
                            .into_any_element(),
                    );
                }
            }
        }
        div().flex().flex_col().gap_1().children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_notices_file() {
        let rule = "=".repeat(80);
        let file = format!(
            "Third-party software in Harmonium\n\n  2  MIT License\n\n\
             {rule}\nMIT License\n{rule}\n\nUsed by:\n  a 1.0.0\n  b 2.0.0 (https://b)\n\n\
             MIT text a\n\nmore\n\n\
             {rule}\nApache License 2.0\n{rule}\n\nUsed by:\n  c 0.1.0\n\nApache text\n\n\
             {rule}\nMIT License\n{rule}\n\nUsed by:\n  d 3.0.0\n\nMIT text d\n\n\
             {rule}\nIcons (assets/icons)\n{rule}\n\nISC text\n"
        );
        let groups = parse(&file);
        let names: Vec<_> = groups.iter().map(|g| g.license.as_str()).collect();
        assert_eq!(
            names,
            ["MIT License", "Apache License 2.0", "Icons (assets/icons)"]
        );
        assert_eq!(
            groups[0].notices,
            [
                Notice {
                    used_by: vec!["a 1.0.0".into(), "b 2.0.0 (https://b)".into()],
                    text: "MIT text a\n\nmore".into(),
                },
                Notice {
                    used_by: vec!["d 3.0.0".into()],
                    text: "MIT text d".into()
                },
            ]
        );
        assert_eq!(
            groups[2].notices,
            [Notice {
                used_by: vec![],
                text: "ISC text".into()
            }]
        );
    }

    #[test]
    fn a_crate_is_named_without_its_repository() {
        assert_eq!(crate_name("b 2.0.0 (https://b)"), "b 2.0.0");
        assert_eq!(crate_name("a 1.0.0"), "a 1.0.0");
    }

    #[test]
    fn nothing_to_read_is_no_groups() {
        assert!(parse("").is_empty());
    }

    #[test]
    fn embeds_the_license() {
        assert!(LICENSE.starts_with("MIT License"));
    }
}
