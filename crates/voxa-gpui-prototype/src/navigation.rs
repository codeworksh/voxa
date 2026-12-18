use gpui::{App, Context, FocusHandle, KeyBinding, Window, actions, div, prelude::*, px, rgb};

// Match the View and application menus in src/mac.m. The prototype owns
// disposable form drafts only, with no connection to live preferences.
const SECTIONS: [(&str, &str, &[&str]); 12] = [
    ("Home", "1", &[]),
    ("Insights", "2", &[]),
    ("Dictionary", "3", &[]),
    ("Snippets", "4", &[]),
    ("Shortcuts", "5", &[]),
    ("Models", "6", &[]),
    ("Dictation", "7", &[]),
    ("Recording", "8", &["Mute playback", "Reduce volume"]),
    ("Intelligence", "9", &[]),
    ("Output", "0", &[]),
    ("Meetings", "j", &[]),
    ("Settings", ",", &["Sound cues", "Launch at login"]),
];

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = voxa, no_json)]
struct Navigate(usize);

actions!(voxa, [CloseWindow, NextField, PreviousField]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("tab", NextField, None),
        KeyBinding::new("shift-tab", PreviousField, None),
    ]);
    cx.bind_keys(
        SECTIONS.iter().enumerate().map(|(index, (_, key, _))| {
            KeyBinding::new(&format!("cmd-{key}"), Navigate(index), None)
        }),
    );
}

struct Field {
    label: &'static str,
    focus: FocusHandle,
    checked: bool,
}

struct Page {
    last_focus: FocusHandle,
    fields: Vec<Field>,
}

pub struct Dashboard {
    active: usize,
    pages: [Page; SECTIONS.len()],
}

impl Dashboard {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pages = SECTIONS.map(|(_, _, labels)| {
            let fields: Vec<_> = labels
                .iter()
                .map(|label| Field {
                    label,
                    focus: cx.focus_handle().tab_stop(true),
                    checked: false,
                })
                .collect();
            let last_focus = fields
                .first()
                .map_or_else(|| cx.focus_handle(), |f| f.focus.clone());
            Page { last_focus, fields }
        });
        pages[0].last_focus.focus(window);
        Self { active: 0, pages }
    }

    fn navigate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Sidebar buttons deliberately leave focus in the outgoing page.
        if let Some(focus) = window.focused(cx) {
            self.pages[self.active].last_focus = focus;
        }
        self.active = index;
        self.pages[index].last_focus.focus(window);
        cx.notify();
    }

    fn toggle(&mut self, page: usize, index: usize, cx: &mut Context<Self>) {
        if self.active != page {
            return;
        }
        let field = &mut self.pages[self.active].fields[index];
        field.checked = !field.checked;
        cx.notify();
    }
}

impl Render for Dashboard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active;
        let page = &self.pages[active];
        let sidebar = div()
            .flex()
            .flex_col()
            .w(px(195.))
            .p_3()
            .bg(rgb(0x10202a))
            .child(div().px_3().py_2().text_xl().child("Voxa"))
            .children(SECTIONS.iter().enumerate().map(|(i, &(title, key, _))| {
                div()
                    .id(title)
                    .debug_selector(|| title.to_owned())
                    .flex()
                    .justify_between()
                    .items_center()
                    .rounded_md()
                    .px_3()
                    .h(px(35.))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x27414b)))
                    .when(i == self.active, |row| {
                        row.bg(rgb(0x265653)).text_color(rgb(0x95f2dc))
                    })
                    .child(title)
                    .child(div().text_sm().child(format!("⌘{}", key.to_uppercase())))
                    .on_click(cx.listener(move |this, _, window, cx| this.navigate(i, window, cx)))
            }));
        let content = div()
            .flex()
            .flex_col()
            .flex_1()
            .p_6()
            .gap_3()
            .when(page.fields.is_empty(), |panel| {
                panel.track_focus(&page.last_focus)
            })
            .child(div().text_3xl().child(SECTIONS[self.active].0))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0xafd0cd))
                    .child(if page.fields.is_empty() {
                        "Navigation preview • Try Settings or Recording to edit a draft."
                    } else {
                        "Preview only • Changes are discarded when you close this window."
                    }),
            )
            .children(page.fields.iter().enumerate().map(|(i, field)| {
                div()
                    .id(field.label)
                    .debug_selector(|| field.label.to_owned())
                    .track_focus(&field.focus)
                    .flex()
                    .justify_between()
                    .cursor_pointer()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x425661))
                    .focus(|style| style.border_color(rgb(0x87e2ce)))
                    .child(field.label)
                    .child(if field.checked { "On" } else { "Off" })
                    // GPUI synthesizes a keyboard click on release, even if focus
                    // moved to another page during the press. Act once on key down.
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                        let key = &event.keystroke;
                        if !event.is_held
                            && !key.modifiers.modified()
                            && matches!(key.key.as_str(), "space" | "enter")
                        {
                            this.toggle(active, i, cx);
                        }
                    }))
                    .on_click(cx.listener(move |this, event, _, cx| {
                        if matches!(event, gpui::ClickEvent::Mouse(_)) {
                            this.toggle(active, i, cx);
                        }
                    }))
            }));
        div()
            .size_full()
            .flex()
            .bg(rgb(0x15212c))
            .text_color(rgb(0xf5fafb))
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .on_action(|_: &NextField, window, _| window.focus_next())
            .on_action(|_: &PreviousField, window, _| window.focus_prev())
            .on_action(cx.listener(|this, action: &Navigate, window, cx| {
                this.navigate(action.0, window, cx)
            }))
            .child(sidebar)
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn view_shortcuts_match_the_native_dashboard(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (dashboard, cx) = cx.add_window_view(Dashboard::new);
        for (key, title) in [
            ("cmd-2", "Insights"),
            ("cmd-3", "Dictionary"),
            ("cmd-4", "Snippets"),
            ("cmd-5", "Shortcuts"),
            ("cmd-6", "Models"),
            ("cmd-7", "Dictation"),
            ("cmd-8", "Recording"),
            ("cmd-9", "Intelligence"),
            ("cmd-0", "Output"),
            ("cmd-j", "Meetings"),
            ("cmd-,", "Settings"),
            ("cmd-1", "Home"),
        ] {
            cx.simulate_keystrokes(key);
            cx.update(|_, cx| assert_eq!(SECTIONS[dashboard.read(cx).active].0, title));
        }
    }

    #[gpui::test]
    fn sidebar_and_shortcuts_restore_each_pages_focused_draft(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (dashboard, cx) = cx.add_window_view(Dashboard::new);
        cx.simulate_keystrokes("cmd-,");
        let login = cx.debug_bounds("Launch at login").unwrap().center();
        cx.simulate_click(login, Default::default());
        let recording = cx.debug_bounds("Recording").unwrap().center();
        cx.simulate_click(recording, Default::default());
        let mute = cx.debug_bounds("Mute playback").unwrap().center();
        cx.simulate_click(mute, Default::default());
        cx.simulate_keystrokes("cmd-1 cmd-,");
        cx.update(|window, cx| {
            let view = dashboard.read(cx);
            let fields = &view.pages[view.active].fields;
            assert_eq!(fields[1].label, "Launch at login");
            assert!(fields[1].focus.is_focused(window));
            assert!(fields[1].checked);
            assert!(!fields[0].checked);
        });
        cx.simulate_click(recording, Default::default());
        cx.update(|window, cx| {
            let view = dashboard.read(cx);
            let fields = &view.pages[view.active].fields;
            assert_eq!(fields[0].label, "Mute playback");
            assert!(fields[0].focus.is_focused(window));
            assert!(fields[0].checked);
            assert!(!fields[1].checked);
        });
    }

    #[gpui::test]
    fn releasing_space_after_navigation_does_not_edit_the_destination(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (dashboard, cx) = cx.add_window_view(Dashboard::new);
        cx.simulate_keystrokes("cmd-, space cmd-8");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        cx.update(|window, cx| {
            let view = dashboard.read(cx);
            let field = &view.pages[view.active].fields[0];
            assert_eq!(field.label, "Mute playback");
            assert!(field.focus.is_focused(window));
            assert!(!field.checked);
        });
    }

    #[gpui::test]
    fn keyboard_edits_once_and_restores_reverse_tab_focus(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (dashboard, cx) = cx.add_window_view(Dashboard::new);
        cx.simulate_keystrokes("cmd-8 tab shift-tab");
        for key in ["space", "enter"] {
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            cx.simulate_keystrokes(key);
            cx.simulate_event(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: true,
            });
            cx.simulate_event(gpui::KeyUpEvent { keystroke });
            cx.simulate_keystrokes("cmd-, cmd-8");
            cx.update(|window, cx| {
                let view = dashboard.read(cx);
                let fields = &view.pages[view.active].fields;
                assert!(fields[0].focus.is_focused(window));
                assert_eq!(fields[0].checked, key == "space");
                assert!(!fields[1].checked);
            });
        }
    }
}
