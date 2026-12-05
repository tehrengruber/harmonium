//! The log panel under the terminal: harmonium's own log, in a field the
//! text can be selected and copied out of.

use super::*;

impl Workspace {
    pub(super) fn toggle_log_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.state.settings.log_panel_open;
        self.state.settings.log_panel_open = open;
        if open {
            self.log_version = log::version();
            self.sync_log_text(window, cx);
            self.log_scroll.scroll_to_bottom();
            self.start_log_polling(window, cx);
        } else {
            self.log_task = None;
        }
        self.persist(cx);
        cx.notify();
    }

    /// Put the log into the field that displays it. Called only when the
    /// log has actually changed: rewriting a field drops whatever was
    /// selected in it, and a panel that cleared your selection every tick
    /// would be a panel you cannot copy out of.
    pub(super) fn sync_log_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = log::entries()
            .into_iter()
            .map(|entry| match entry.level {
                // The level has to survive in the text: one field is one
                // colour, so there is no red line to scan for any more.
                log::Level::Error => format!("{}  error: {}", entry.time, entry.message),
                log::Level::Info => format!("{}  {}", entry.time, entry.message),
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.log_text
            .update(cx, |state, cx| state.set_value(text, window, cx));
    }

    /// Writers to the log have no handle to the UI, so while the panel is
    /// open we poll its version and repaint when it changes.
    pub(super) fn start_log_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.log_task = Some(cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            let keep_polling = this
                .update_in(cx, |this, window, cx| {
                    if !this.state.settings.log_panel_open {
                        return false;
                    }
                    let version = log::version();
                    if version != this.log_version {
                        this.log_version = version;
                        this.sync_log_text(window, cx);
                        this.log_scroll.scroll_to_bottom();
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if !keep_polling {
                break;
            }
        }));
    }

    pub(super) fn render_log_panel(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let empty = log::entries().is_empty();
        let body = div()
            .p_2()
            .font_family(theme::terminal_font().family.clone())
            .text_size(px(theme::base_font_size(cx) - 1.))
            .when(empty, |body| {
                body.text_color(theme::fg_dim())
                    .child("Nothing logged yet.")
            })
            // One field holding the whole log, so a selection can run across
            // entries and `ctrl-shift-c` takes the lot. The cost is colour:
            // a field is one colour throughout, so the level is written into
            // the line instead of shown in red.
            .when(!empty, |body| {
                body.text_color(theme::fg())
                    .child(ui::readonly_field(&self.log_text))
            });

        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px_2()
                .py_0p5()
                .rounded(theme::CORNER_RADIUS)
                .text_xs()
                .text_color(theme::fg_dim())
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                .child(label)
        };

        div()
            .flex()
            .flex_col()
            .flex_none()
            .h(px(180.))
            .bg(theme::panel_bg())
            .border_t_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme::border())
                    .child(div().text_color(theme::fg_dim()).text_xs().child("Log"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(button("log-clear", "Clear").on_click(cx.listener(
                                |this, _, window, cx| {
                                    log::clear();
                                    this.log_version = log::version();
                                    this.sync_log_text(window, cx);
                                    cx.notify();
                                },
                            )))
                            .child(button("log-close", "×").on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_log_panel(window, cx);
                                },
                            ))),
                    ),
            )
            .child(
                div()
                    .id("log-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .child(body),
            )
            .into_any_element()
    }
}
