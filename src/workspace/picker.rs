//! The sidebar's list, for picking from: the same rows, walked by
//! [`Workspace::list_rows`] and drawn with the sidebar's own pieces, with
//! folds of its own and what a row does left to whoever shows it. See
//! [`Host::agent_picker`](crate::extension::Host::agent_picker).

use std::rc::Rc;

use super::sidebar::ListView;
use super::*;

/// The most of the list shown before it scrolls.
const MAX_HEIGHT: f32 = 260.;

/// A row that can be picked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PickerRow {
    Project { path: PathBuf },
    Group { project: PathBuf, name: String },
    Agent { id: AgentId, project: PathBuf },
}

pub struct PickerHooks {
    /// Whether the row is picked: it is drawn selected.
    pub picked: Box<dyn Fn(&PickerRow, &App) -> bool>,
    /// The row was clicked, anywhere but its fold triangle and what
    /// `trailing` put there.
    pub click: Box<dyn Fn(&PickerRow, &mut Window, &mut App)>,
    /// Drawn at the row's right end, always. A control in it stops the
    /// click's propagation, or the row hears it too.
    pub trailing: Box<dyn Fn(&PickerRow, &App) -> Option<AnyElement>>,
}

pub struct AgentPicker {
    workspace: WeakEntity<Workspace>,
    open_projects: HashSet<PathBuf>,
    /// Groups are open unless folded here: inside an unfolded project,
    /// what it holds is what the user came to see.
    closed_groups: HashSet<(PathBuf, String)>,
    hooks: Rc<PickerHooks>,
}

impl AgentPicker {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        open_project: Option<PathBuf>,
        hooks: PickerHooks,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|_| Self {
            workspace,
            open_projects: open_project.into_iter().collect(),
            closed_groups: HashSet::new(),
            hooks: Rc::new(hooks),
        })
    }

    /// The fold triangle, which folds and does not pick.
    fn fold(
        id: impl Into<ElementId>,
        expanded: bool,
        toggle: impl Fn(&mut Self) + 'static,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .w_4()
            .flex_none()
            .text_color(theme::fg_dim())
            .child(if expanded { "▾" } else { "▸" })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                toggle(this);
                cx.notify();
            }))
    }

    /// A row's chrome, picked or not, with what clicking it does: `leading`,
    /// then what the hooks put at its end.
    fn row(
        &self,
        id: impl Into<ElementId>,
        row: PickerRow,
        leading: Vec<AnyElement>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let picked = (self.hooks.picked)(&row, cx);
        let trailing = (self.hooks.trailing)(&row, cx);
        Workspace::sidebar_row(id)
            .when(picked, |s| s.bg(theme::selected_bg()))
            .on_click(cx.listener(move |this, _, window, cx| {
                let hooks = this.hooks.clone();
                (hooks.click)(&row, window, cx);
                cx.notify();
            }))
            .children(leading)
            .children(trailing)
    }
}

impl Render for AgentPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = div()
            .id("agent-picker")
            .flex()
            .flex_col()
            .gap_0p5()
            .p_1()
            .max_h(px(MAX_HEIGHT))
            .overflow_x_hidden()
            .overflow_y_scroll()
            .rounded(theme::CORNER_RADIUS)
            .border_1()
            .border_color(theme::border())
            .bg(theme::panel());
        let Some(workspace) = self.workspace.upgrade() else {
            return list;
        };
        let workspace = workspace.read(cx);
        let rows = workspace.list_rows(
            &ListView {
                needle: String::new(),
                project_open: &|project| self.open_projects.contains(&project.path),
                group_open: &|project, group| {
                    !self
                        .closed_groups
                        .contains(&(project.path.clone(), group.name.clone()))
                },
                editing: false,
            },
            cx,
        );
        let projects = &workspace.state.projects;
        let elements = rows.into_iter().filter_map(|row| match row {
            SidebarRow::NoProjects => Some(
                div()
                    .p_2()
                    .text_color(theme::fg_dim())
                    .text_sm()
                    .child("No projects yet.")
                    .into_any_element(),
            ),
            SidebarRow::Project {
                project: index,
                expanded,
            } => {
                let project = &projects[index];
                let path = project.path.clone();
                let fold = Self::fold(
                    ("picker-fold", index),
                    expanded,
                    move |this| {
                        if !this.open_projects.remove(&path) {
                            this.open_projects.insert(path.clone());
                        }
                    },
                    cx,
                )
                .text_sm();
                let row = PickerRow::Project {
                    path: project.path.clone(),
                };
                Some(
                    self.row(
                        ("picker-project", index),
                        row,
                        vec![
                            fold.into_any_element(),
                            Workspace::row_label(project.name.clone(), theme::fg())
                                .into_any_element(),
                        ],
                        cx,
                    )
                    .py_1()
                    .debug_selector({
                        let name = project.name.clone();
                        move || format!("picker-project:{name}")
                    })
                    .into_any_element(),
                )
            }
            SidebarRow::NoAgents { .. } => Some(
                div()
                    .pl_8()
                    .py_0p5()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .child("no agents")
                    .into_any_element(),
            ),
            SidebarRow::GroupHeader {
                project: project_index,
                group,
            } => {
                let project = &projects[project_index];
                let record = &project.groups[group];
                let key = (project.path.clone(), record.name.clone());
                let expanded = !self.closed_groups.contains(&key);
                let fold = Self::fold(
                    ("picker-group-fold", project_index * 1000 + group),
                    expanded,
                    move |this| {
                        if !this.closed_groups.remove(&key) {
                            this.closed_groups.insert(key.clone());
                        }
                    },
                    cx,
                )
                .text_xs();
                let row = PickerRow::Group {
                    project: project.path.clone(),
                    name: record.name.clone(),
                };
                Some(
                    self.row(
                        ("picker-group", project_index * 1000 + group),
                        row,
                        vec![
                            fold.into_any_element(),
                            Workspace::group_label(&record.name, cx).into_any_element(),
                            Workspace::group_rule(cx).into_any_element(),
                        ],
                        cx,
                    )
                    .ml_4()
                    .py_0p5()
                    .debug_selector({
                        let name = record.name.clone();
                        move || format!("picker-group:{name}")
                    })
                    .into_any_element(),
                )
            }
            SidebarRow::Agent { project, agent } => {
                let record = &projects[project].agents[agent];
                let decoration = RowDecoration {
                    // Something wanting the user is the sidebar's to say.
                    attention: false,
                    ..workspace.extension_row(&record.id, cx)
                };
                let row = PickerRow::Agent {
                    id: record.id.clone(),
                    project: projects[project].path.clone(),
                };
                Some(
                    self.row(
                        ("picker-agent", project * 1000 + agent),
                        row,
                        vec![
                            workspace.agent_indicator(&record.id, cx),
                            Workspace::agent_label(record.name.clone(), decoration)
                                .into_any_element(),
                        ],
                        cx,
                    )
                    .gap_2()
                    .ml_4()
                    .py_1()
                    .debug_selector({
                        let name = record.name.clone();
                        move || format!("picker-agent:{name}")
                    })
                    .into_any_element(),
                )
            }
            // Not in a list that is only read.
            SidebarRow::NewGroup { .. }
            | SidebarRow::Draft { .. }
            | SidebarRow::NothingMatches
            | SidebarRow::NewProject => None,
        });
        list.children(elements)
    }
}
