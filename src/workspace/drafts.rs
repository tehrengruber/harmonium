//! Agents being described before they are spawned. A draft is an entry in
//! the sidebar, not a dialog: the user can leave it for another agent —
//! to copy a path, read what it found — and come back to it as they left it.
//! Drafts are not saved; they last as long as the window.

use super::*;

pub(super) struct Draft {
    pub(super) id: u64,
    pub(super) form: Entity<NewAgentForm>,
    _subscription: Subscription,
}

impl Draft {
    pub(super) fn project_path<'a>(&self, cx: &'a App) -> &'a Path {
        &self.form.read(cx).project_path
    }

    pub(super) fn group<'a>(&self, cx: &'a App) -> Option<&'a str> {
        self.form.read(cx).group.as_deref()
    }
}

impl Workspace {
    /// Start describing a new agent for `project_path`, in `group` if given —
    /// or go back to the draft already started there.
    pub(super) fn open_draft(
        &mut self,
        project_path: PathBuf,
        group: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self.drafts.iter().find(|draft| {
            draft.project_path(cx) == project_path && draft.group(cx) == group.as_deref()
        });
        if let Some(id) = existing.map(|draft| draft.id) {
            self.show_draft(id, window, cx);
            return;
        }
        // Folded away, the entry could not be seen being made.
        if let Some(project) = self
            .state
            .projects
            .iter_mut()
            .find(|p| p.path == project_path)
        {
            project.expanded = true;
            if let Some(record) = group
                .as_ref()
                .and_then(|name| project.groups.iter_mut().find(|g| &g.name == name))
            {
                record.expanded = true;
            }
            self.persist(cx);
        }
        let environments = self.offered_environments(cx);
        let last_used = self.last_spawned_preset(&project_path);
        let sections = self.form_sections(
            &extension::AgentForm {
                project_path: project_path.clone(),
                agent: None,
            },
            window,
            cx,
        );
        let form = cx.new(|cx| {
            let settings = &self.state.settings;
            let last_used = last_used.as_deref();
            let mut form = NewAgentForm::new(
                project_path,
                group,
                last_used,
                settings,
                environments,
                window,
                cx,
            );
            form.in_pane = true;
            form.sections = sections;
            form
        });
        let id = self.next_draft;
        self.next_draft += 1;
        let subscription =
            cx.subscribe_in(
                &form,
                window,
                move |this, form, event, window, cx| match event {
                    NewAgentEvent::Spawn => this.spawn_agent(form, None, window, cx),
                    NewAgentEvent::Cancel => this.discard_draft(id, window, cx),
                },
            );
        self.drafts.push(Draft {
            id,
            form,
            _subscription: subscription,
        });
        self.show_draft(id, window, cx);
    }

    /// ctrl-shift-n: a new task where the user is — in the selected agent's
    /// group, or the first group of its project when it has none. On a
    /// draft, that draft; with nothing on screen, the first project.
    pub(super) fn new_task(
        &mut self,
        _: &crate::NewTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.shown_draft {
            self.show_draft(id, window, cx);
            return;
        }
        let selected = self.selected.as_ref().and_then(|id| {
            self.state.projects.iter().find_map(|project| {
                let agent = project.agents.iter().find(|agent| &agent.id == id)?;
                Some((project, agent.group.clone()))
            })
        });
        let Some((project, group)) =
            selected.or_else(|| self.state.projects.first().map(|project| (project, None)))
        else {
            self.show_error("No project to start a task in — add one first", cx);
            return;
        };
        let group = group
            .filter(|name| project.groups.iter().any(|g| &g.name == name))
            .or_else(|| project.groups.first().map(|g| g.name.clone()));
        let path = project.path.clone();
        self.open_draft(path, group, window, cx);
    }

    /// Put the draft in the main pane and the keyboard in it. The agent shown
    /// until now is remembered, to go back to when the draft is discarded.
    pub(super) fn show_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.drafts.iter().find(|draft| draft.id == id) else {
            return;
        };
        let focus = draft.form.read(cx).first_focus(cx);
        if let Some(agent) = self.selected.take() {
            self.before_draft = Some(agent);
        }
        self.shown_draft = Some(id);
        self.inline_edit = None;
        self.pending_focus = None;
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(super) fn shown_draft(&self) -> Option<&Draft> {
        let id = self.shown_draft?;
        self.drafts.iter().find(|draft| draft.id == id)
    }

    /// Throw the draft away, and go back to the agent shown before it if it
    /// was on screen.
    pub(super) fn discard_draft(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.drafts.retain(|draft| draft.id != id);
        if self.shown_draft == Some(id) {
            self.leave_draft(window, cx);
        }
        cx.notify();
    }

    /// The draft behind `form` has been spawned: it is done with. A side
    /// task leaves the user where they were before the draft; otherwise the
    /// new agent is about to be selected.
    pub(super) fn draft_spawned(
        &mut self,
        form: &WeakEntity<NewAgentForm>,
        side_task: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self
            .drafts
            .iter()
            .find(|draft| draft.form.downgrade() == *form)
            .map(|draft| draft.id)
        else {
            return;
        };
        self.drafts.retain(|draft| draft.id != id);
        if self.shown_draft == Some(id) {
            self.shown_draft = None;
            if side_task {
                self.leave_draft(window, cx);
            }
        }
    }

    /// Off the shown draft, back to the agent before it — or to nothing.
    fn leave_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shown_draft = None;
        match self.before_draft.take() {
            Some(agent) if self.has_agent(&agent, cx) => self.select_agent(&agent, window, cx),
            _ => self.focus_active_terminal(window, cx),
        }
    }

    /// The drafts started in `project`, outside any group if `group` is
    /// `None`.
    pub(super) fn drafts_in(&self, project: &Path, group: Option<&str>, cx: &App) -> Vec<u64> {
        self.drafts
            .iter()
            .filter(|draft| draft.project_path(cx) == project)
            .filter(|draft| {
                let own = draft.group(cx);
                // One whose group has since gone sits with the ungrouped.
                match group {
                    Some(group) => own == Some(group),
                    None => own.is_none_or(|own| {
                        !self
                            .state
                            .projects
                            .iter()
                            .find(|p| p.path == project)
                            .is_some_and(|p| p.groups.iter().any(|g| g.name == own))
                    }),
                }
            })
            .map(|draft| draft.id)
            .collect()
    }

    pub(super) fn render_draft_row(&self, id: u64, cx: &Context<Self>) -> AnyElement {
        let Some(draft) = self.drafts.iter().find(|draft| draft.id == id) else {
            return div().into_any_element();
        };
        let form = draft.form.read(cx);
        let hovered_row = HoveredRow::Draft(id);
        let is_hovered = self.hovered_row.as_ref() == Some(&hovered_row);
        let is_shown = self.shown_draft == Some(id);
        // Nothing while it is being written: the slot is kept so the label
        // lines up with the agents' names.
        let indicator = if form.planning {
            Some(Self::row_icon("icons/hourglass.svg", theme::fg_dim()).into_any_element())
        } else if form.error.is_some() {
            Some(
                div()
                    .text_color(theme::error())
                    .text_xs()
                    .child("●")
                    .into_any_element(),
            )
        } else {
            None
        };
        Self::sidebar_row(("draft", id as usize))
            .debug_selector(move || format!("draft:{id}"))
            .gap_2()
            .ml_4()
            .py_1()
            .when(is_shown, |s| s.bg(theme::selected_bg()))
            // Dashed: there is no agent yet, only the description of one.
            .border_1()
            .border_dashed()
            .border_color(if is_shown {
                theme::accent()
            } else {
                theme::border()
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.set_hovered_row(HoveredRow::Draft(id), *hovered, cx);
            }))
            .on_click(cx.listener(move |this, _, window, cx| this.show_draft(id, window, cx)))
            .child(
                div()
                    .flex_none()
                    .w_3()
                    .flex()
                    .justify_center()
                    .children(indicator),
            )
            .child(Self::row_label("New task", theme::fg()).italic())
            .when(is_hovered, |row| {
                row.child(Self::row_action(
                    ("discard-draft", id as usize),
                    theme::fg_dim(),
                    theme::error(),
                    "×",
                    move |this, window, cx| this.discard_draft(id, window, cx),
                    cx,
                ))
            })
            .into_any_element()
    }
}
