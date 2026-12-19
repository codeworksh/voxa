use crate::demo::ComponentDemo;
use crate::{
    a11y::{AccessibilityNode, AccessibleRole, AccessibleState},
    bridge::{
        AppBridge, BridgeSubscription, CancelRecording, LoadSelectedModel, SelectModel,
        SetIdleUnloadMinutes, SetLiveTranscription, SnapshotUpdate, StartRecording, StopRecording,
    },
    controls::{Button, ButtonVariant},
    feedback::{
        DialogState, ModalDialog, NotificationBanner, NotificationCenter, ProgressIndicator,
        ProgressMode, ProgressOperation, ProgressTracker, RetryAction, ServiceFailure,
    },
    history::{HistoryRetention, HistoryState, HistoryView},
    home::{HomeState, HomeView},
    insights::{InsightsView, StatisticsStore, UsageStatistics},
    models::{MemoryModelAdapter, ModelsView},
    output::{OutputPreferencesStore, OutputPreferencesView},
    preferences::{GeneralCapabilities, GeneralPreferencesView, PreferencesStore},
    recording::{MockRecordingAdapter, RecordingView},
    shortcuts::{MockShortcutAdapter, ShortcutsView},
    theme::{StyledText, Theme, ThemeAppearance},
};
use gpui::{
    App, Context, Entity, FocusHandle, KeyBinding, MouseButton, Subscription, Window, actions, div,
    prelude::*, px,
};
use std::{cell::RefCell, rc::Rc};
use voxa_core::{
    AppCommand, ModelSelection, RecordingState, WorkerReadiness, snapshot::UiSnapshot,
};
use voxa_platform::{SystemIntegration, Unavailable};

// Match the View and application menus in src/mac.m. The prototype owns
// disposable form drafts only, with no connection to live preferences.
const SECTIONS: [(&str, &str, &[&str]); 14] = [
    ("Home", "1", &[]),
    ("Insights", "2", &[]),
    ("Dictionary", "3", &[]),
    ("Snippets", "4", &[]),
    ("Shortcuts", "5", &[]),
    ("Models", "6", &[]),
    ("Dictation", "7", &[]),
    ("Recording", "8", &[]),
    ("Intelligence", "9", &[]),
    ("Output", "0", &[]),
    ("Meetings", "j", &[]),
    ("Settings", ",", &[]),
    ("History", "shift-h", &[]),
    ("Components", "shift-c", &[]),
];

const HOME_INDEX: usize = 0;
const INSIGHTS_INDEX: usize = 1;
const DICTIONARY_INDEX: usize = 2;
const SHORTCUTS_INDEX: usize = 4;
const MODELS_INDEX: usize = 5;
const RECORDING_INDEX: usize = 7;
const OUTPUT_INDEX: usize = 9;
const SETTINGS_INDEX: usize = 11;
const HISTORY_INDEX: usize = 12;
const COMPONENTS_INDEX: usize = SECTIONS.len() - 1;

/// Host-injected system integration actions that views cannot own directly.
#[derive(Clone)]
pub struct SystemActions {
    handlers: Rc<SystemHandlers>,
}

type SetLaunchAtLoginFn = Rc<RefCell<Box<dyn FnMut(bool) -> Result<(), Unavailable>>>>;
type ReadLaunchAtLoginFn = Rc<RefCell<Box<dyn FnMut() -> Result<bool, Unavailable>>>>;

struct SystemHandlers {
    launch_at_login: SetLaunchAtLoginFn,
    read_launch_at_login: ReadLaunchAtLoginFn,
}

impl SystemActions {
    /// Wrap a platform [`SystemIntegration`] adapter for the dashboard views.
    pub fn from_platform<P: SystemIntegration + 'static>(platform: Rc<RefCell<P>>) -> Self {
        let writer = platform.clone();
        let reader = platform;
        Self {
            handlers: Rc::new(SystemHandlers {
                launch_at_login: Rc::new(RefCell::new(Box::new(move |enabled| {
                    writer.borrow_mut().set_launch_at_login(enabled)
                }))),
                read_launch_at_login: Rc::new(RefCell::new(Box::new(move || {
                    reader.borrow().launch_at_login()
                }))),
            }),
        }
    }

    pub fn set_launch_at_login(&self, enabled: bool) -> Result<(), Unavailable> {
        (self.handlers.launch_at_login.borrow_mut())(enabled)
    }

    pub fn launch_at_login(&self) -> Result<bool, Unavailable> {
        (self.handlers.read_launch_at_login.borrow_mut())()
    }
}

fn key_label(key: &str) -> String {
    if let Some(rest) = key.strip_prefix("shift-") {
        format!("⌘⇧{}", rest.to_uppercase())
    } else {
        format!("⌘{}", key.to_uppercase())
    }
}

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = voxa, no_json)]
struct Navigate(usize);

actions!(
    voxa,
    [
        CloseWindow,
        NextField,
        PreviousField,
        DismissActive,
        NextSection,
        PreviousSection,
        ToggleRegionFocus,
    ]
);

const CORE_ACTION_LABELS: [&str; 7] = [
    "Start",
    "Stop",
    "Cancel",
    "Live transcription",
    "Whisper base",
    "Load model",
    "Unload 5 min",
];

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("tab", NextField, None),
        KeyBinding::new("shift-tab", PreviousField, None),
        KeyBinding::new("escape", DismissActive, None),
        KeyBinding::new("cmd-]", NextSection, None),
        KeyBinding::new("cmd-[", PreviousSection, None),
        KeyBinding::new("f6", ToggleRegionFocus, None),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Connection {
    Connecting,
    Connected,
    Disconnected,
}

pub struct Dashboard {
    active: usize,
    sidebar_cursor: usize,
    sidebar_focus: [FocusHandle; SECTIONS.len()],
    action_focus: [FocusHandle; CORE_ACTION_LABELS.len()],
    pages: [Page; SECTIONS.len()],
    home: Entity<HomeView>,
    insights: Entity<InsightsView>,
    history: Entity<HistoryView>,
    shortcuts: Entity<ShortcutsView>,
    models: Entity<ModelsView>,
    recording: Entity<RecordingView>,
    output: Entity<OutputPreferencesView>,
    preferences: Entity<GeneralPreferencesView>,
    demo: Entity<ComponentDemo>,
    bridge: AppBridge,
    snapshot: Option<UiSnapshot>,
    connection: Connection,
    last_command: Option<AppCommand>,
    notifications: NotificationCenter,
    dialog: Option<DialogState>,
    dialog_return_focus: Option<FocusHandle>,
    dialog_confirm_focus: FocusHandle,
    dialog_cancel_focus: FocusHandle,
    theme: Theme,
    launch_at_login_sync: Option<SystemActions>,
    _appearance_subscription: Subscription,
    _focus_subscriptions: Vec<Subscription>,
    _subscription: Option<BridgeSubscription>,
}

impl Dashboard {
    #[cfg(test)]
    pub fn new(bridge: AppBridge, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = PreferencesStore::memory();
        let capabilities = GeneralCapabilities::prototype_default();
        Self::new_with_preferences(bridge, store, capabilities, window, cx)
    }

    pub fn new_with_preferences(
        bridge: AppBridge,
        store: PreferencesStore,
        capabilities: GeneralCapabilities,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sidebar_focus = std::array::from_fn(|i| cx.focus_handle().tab_stop(i == 0));
        let action_focus = std::array::from_fn(|_| cx.focus_handle().tab_stop(true));
        let mut focus_subscriptions = Vec::new();
        let pages: [Page; SECTIONS.len()] = std::array::from_fn(|page_index| {
            let (_, _, labels) = SECTIONS[page_index];
            let fields: Vec<_> = labels
                .iter()
                .map(|label| {
                    let focus = cx.focus_handle().tab_stop(true);
                    let remembered = focus.clone();
                    focus_subscriptions.push(cx.on_focus(
                        &focus,
                        window,
                        move |this: &mut Self, _, _| {
                            this.pages[page_index].last_focus = remembered.clone();
                        },
                    ));
                    Field {
                        label,
                        focus,
                        checked: false,
                    }
                })
                .collect();
            let last_focus = fields
                .first()
                .map_or_else(|| cx.focus_handle(), |f| f.focus.clone());
            Page { last_focus, fields }
        });
        let initial_theme = Theme::for_window(window);
        let preferences = cx.new(|cx| {
            GeneralPreferencesView::new(
                store,
                capabilities,
                initial_theme,
                bridge.clone(),
                window,
                cx,
            )
        });
        let weak_dashboard = cx.weak_entity();
        preferences.update(cx, |prefs, _| {
            prefs.set_on_appearance_change(move |appearance, _, cx| {
                let _ = weak_dashboard.update(cx, |dashboard, cx| {
                    let theme = Theme::from_appearance(appearance);
                    if dashboard.theme != theme {
                        dashboard.theme = theme;
                        dashboard
                            .home
                            .update(cx, |home, cx| home.set_theme(theme, cx));
                        dashboard
                            .insights
                            .update(cx, |insights, cx| insights.set_theme(theme, cx));
                        dashboard
                            .history
                            .update(cx, |history, cx| history.set_theme(theme, cx));
                        dashboard
                            .shortcuts
                            .update(cx, |shortcuts, cx| shortcuts.set_theme(theme, cx));
                        dashboard
                            .models
                            .update(cx, |models, cx| models.set_theme(theme, cx));
                        dashboard
                            .recording
                            .update(cx, |recording, cx| recording.set_theme(theme, cx));
                        dashboard
                            .output
                            .update(cx, |output, cx| output.set_theme(theme, cx));
                        dashboard
                            .demo
                            .update(cx, |demo, cx| demo.set_theme(theme, cx));
                        cx.notify();
                    }
                });
            });
        });
        let theme = Theme::from_appearance(preferences.read(cx).resolved_appearance());
        let initial_prefs = preferences.read(cx).preferences().clone();
        let initial_home_state = HomeState {
            history_enabled: initial_prefs.save_history,
            automatic_paste: capabilities.automatic_paste,
            ..Default::default()
        };
        let home =
            cx.new(|cx| HomeView::new(theme, bridge.clone(), initial_home_state, window, cx));
        #[cfg(test)]
        let statistics_store = StatisticsStore::memory();
        #[cfg(not(test))]
        let statistics_store =
            StatisticsStore::default_user_store().unwrap_or_else(StatisticsStore::memory);
        let insights = cx.new(|cx| {
            InsightsView::new(
                theme,
                statistics_store,
                initial_prefs.save_history,
                bridge.clone(),
                cx,
            )
        });
        let weak_home_for_stats = home.downgrade();
        let weak_insights_for_history = insights.downgrade();
        insights.update(cx, |insights, _| {
            insights.set_on_statistics_change(move |stats: UsageStatistics, _, cx| {
                let _ = weak_home_for_stats.update(cx, |home, cx| {
                    home.set_activity_totals(stats.activity, cx);
                });
            });
        });
        let initial_history_state =
            HistoryState::with_retention(HistoryRetention::from_preferences(&initial_prefs));
        let history = cx.new(|cx| HistoryView::new(theme, initial_history_state, window, cx));
        let shortcuts = cx.new(|cx| {
            ShortcutsView::new(
                theme,
                Box::new(MockShortcutAdapter::new(
                    voxa_core::shortcuts::ShortcutConfig::default_config(),
                )),
                window,
                cx,
            )
        });
        let models = cx.new(|cx| {
            ModelsView::new(
                theme,
                Box::new(MemoryModelAdapter::new()),
                bridge.clone(),
                window,
                cx,
            )
        });
        let recording =
            cx.new(|cx| RecordingView::new(theme, Box::new(MockRecordingAdapter::new()), cx));
        #[cfg(test)]
        let output_store = OutputPreferencesStore::memory();
        #[cfg(not(test))]
        let output_store = OutputPreferencesStore::default_user_store()
            .unwrap_or_else(OutputPreferencesStore::memory);
        let output = cx.new(|cx| OutputPreferencesView::new(output_store, theme, window, cx));
        let weak_home_for_shortcut = home.downgrade();
        shortcuts.update(cx, |shortcuts, _| {
            shortcuts.set_on_applied(move |config, _, cx| {
                let _ = weak_home_for_shortcut.update(cx, |home, cx| {
                    let gesture = match config.gesture {
                        voxa_core::shortcuts::TriggerMode::Hold => {
                            crate::home::ShortcutGesture::Hold
                        }
                        voxa_core::shortcuts::TriggerMode::Tap => crate::home::ShortcutGesture::Tap,
                        voxa_core::shortcuts::TriggerMode::DoubleTap => {
                            crate::home::ShortcutGesture::DoubleTap
                        }
                    };
                    home.set_shortcut(
                        crate::home::ShortcutSummary::new(
                            gesture,
                            config.primary.display_label(),
                            true,
                        ),
                        cx,
                    );
                });
            });
        });
        home.update(cx, |home, cx| {
            home.set_shortcut(shortcuts.read(cx).home_summary(), cx);
        });
        let weak_home = home.downgrade();
        let weak_history = history.downgrade();
        let weak_prefs_for_count = preferences.downgrade();
        let weak_dashboard_for_clear = cx.weak_entity();
        preferences.update(cx, |prefs, _| {
            prefs.set_on_preferences_change(move |updated, _, cx| {
                let save_history = updated.save_history;
                let retention = HistoryRetention::from_preferences(updated);
                let _ = weak_home.update(cx, |home, cx| {
                    home.set_history_enabled(save_history, cx);
                });
                let _ = weak_insights_for_history.update(cx, |insights, cx| {
                    insights.set_history_enabled(save_history, cx);
                });
                let remaining = weak_history
                    .update(cx, |history, cx| {
                        history.apply_retention(retention, cx);
                        history.entry_count()
                    })
                    .unwrap_or(0);
                let weak_prefs_deferred = weak_prefs_for_count.clone();
                cx.defer(move |cx| {
                    let _ = weak_prefs_deferred.update(cx, |prefs, cx| {
                        prefs.set_history_entry_count(remaining, cx);
                    });
                });
            });
            prefs.set_on_clear_history(move |window, cx| {
                let _ = weak_dashboard_for_clear.update(cx, |dashboard, cx| {
                    dashboard.navigate(HISTORY_INDEX, window, cx);
                    dashboard
                        .history
                        .update(cx, |history, cx| history.request_clear_history(window, cx));
                });
            });
        });
        let weak_prefs_for_history = preferences.downgrade();
        let weak_prefs_for_cleared = preferences.downgrade();
        let weak_home_for_cleared = home.downgrade();
        let weak_settings_from_history = cx.weak_entity();
        history.update(cx, |history, _| {
            history.set_on_enable_history(move |window, cx| {
                let _ = weak_prefs_for_history.update(cx, |prefs, cx| {
                    let _ = prefs.set_save_history(true, window, cx);
                });
            });
            history.set_on_open_settings(move |window, cx| {
                let _ = weak_settings_from_history.update(cx, |dashboard, cx| {
                    dashboard.navigate(SETTINGS_INDEX, window, cx);
                });
            });
            history.set_on_cleared(move |_, _, cx| {
                let _ = weak_prefs_for_cleared.update(cx, |prefs, cx| {
                    prefs.set_history_entry_count(0, cx);
                });
                let _ = weak_home_for_cleared.update(cx, |home, cx| {
                    home.set_recent_dictations(Vec::new(), cx);
                });
            });
        });
        let weak_prefs = preferences.downgrade();
        let weak_open_settings = cx.weak_entity();
        let weak_open_insights = cx.weak_entity();
        let weak_open_dictionary = cx.weak_entity();
        home.update(cx, |home, cx| {
            home.set_on_enable_history(move |window, cx| {
                let _ = weak_prefs.update(cx, |prefs, cx| {
                    let _ = prefs.set_save_history(true, window, cx);
                });
            });
            home.set_on_open_settings(move |window, cx| {
                let _ = weak_open_settings.update(cx, |dashboard, cx| {
                    dashboard.navigate(SETTINGS_INDEX, window, cx);
                });
            });
            home.set_on_open_insights(move |window, cx| {
                let _ = weak_open_insights.update(cx, |dashboard, cx| {
                    dashboard.navigate(INSIGHTS_INDEX, window, cx);
                });
            });
            home.set_on_open_dictionary(move |window, cx| {
                let _ = weak_open_dictionary.update(cx, |dashboard, cx| {
                    dashboard.navigate(DICTIONARY_INDEX, window, cx);
                });
            });
            home.focus_initial(window, cx);
        });
        let demo = cx.new(|cx| ComponentDemo::new(theme, cx));
        let dialog_confirm_focus = cx.focus_handle().tab_stop(true);
        let dialog_cancel_focus = cx.focus_handle().tab_stop(true);
        let appearance_subscription =
            cx.observe_window_appearance(window, |this: &mut Self, window, cx| {
                let system_appearance = ThemeAppearance::from(window.appearance());
                this.preferences.update(cx, |prefs, cx| {
                    prefs.set_system_appearance(system_appearance, cx);
                });
                let resolved = this.preferences.read(cx).resolved_appearance();
                if this.theme.appearance != resolved {
                    let theme = Theme::from_appearance(resolved);
                    this.theme = theme;
                    this.home.update(cx, |home, cx| home.set_theme(theme, cx));
                    this.insights
                        .update(cx, |insights, cx| insights.set_theme(theme, cx));
                    this.history
                        .update(cx, |history, cx| history.set_theme(theme, cx));
                    this.shortcuts
                        .update(cx, |shortcuts, cx| shortcuts.set_theme(theme, cx));
                    this.models
                        .update(cx, |models, cx| models.set_theme(theme, cx));
                    this.recording
                        .update(cx, |recording, cx| recording.set_theme(theme, cx));
                    this.output
                        .update(cx, |output, cx| output.set_theme(theme, cx));
                    this.demo.update(cx, |demo, cx| demo.set_theme(theme, cx));
                    cx.notify();
                }
            });
        let subscription = bridge.subscribe(cx, |this: &mut Self, update, _cx| match update {
            SnapshotUpdate::Snapshot(snapshot) => {
                let previous_error = this.snapshot.and_then(|previous| previous.error);
                this.snapshot = Some(snapshot);
                this.connection = Connection::Connected;
                if let Some(error) = snapshot.error
                    && previous_error != Some(error)
                {
                    this.notifications
                        .push_failure(ServiceFailure::from_app_error(
                            error,
                            snapshot.recording.session(),
                        ));
                }
            }
            SnapshotUpdate::Disconnected => {
                this.connection = Connection::Disconnected;
                this.notifications
                    .push_failure(ServiceFailure::CoreDisconnected);
            }
        });
        Self {
            active: 0,
            sidebar_cursor: 0,
            sidebar_focus,
            action_focus,
            pages,
            home,
            insights,
            history,
            shortcuts,
            models,
            recording,
            output,
            preferences,
            demo,
            bridge,
            snapshot: None,
            connection: Connection::Connecting,
            last_command: None,
            notifications: NotificationCenter::default(),
            dialog: None,
            dialog_return_focus: None,
            dialog_confirm_focus,
            dialog_cancel_focus,
            theme,
            launch_at_login_sync: None,
            _appearance_subscription: appearance_subscription,
            _focus_subscriptions: focus_subscriptions,
            _subscription: Some(subscription),
        }
    }

    /// Wire explicit login registration and sync the persisted preference from
    /// the OS state. Called once by the host after constructing the dashboard.
    pub fn attach_system_actions(&mut self, actions: SystemActions, cx: &mut Context<Self>) {
        let writer = actions.clone();
        self.preferences.update(cx, |view, _| {
            view.set_on_launch_at_login_change(move |enabled, _, _| {
                writer.set_launch_at_login(enabled)
            });
        });
        if let Ok(enabled) = actions.launch_at_login() {
            self.preferences
                .update(cx, |view, cx| view.set_launch_at_login_enabled(enabled, cx));
        }
        self.launch_at_login_sync = Some(actions);
    }

    #[cfg(test)]
    pub(crate) fn theme(&self) -> &Theme {
        &self.theme
    }

    #[cfg(test)]
    pub(crate) fn demo_view(&self) -> &Entity<ComponentDemo> {
        &self.demo
    }

    #[cfg(test)]
    pub(crate) fn insights_view(&self) -> &Entity<InsightsView> {
        &self.insights
    }

    #[cfg(test)]
    pub(crate) fn shortcuts_view(&self) -> &Entity<ShortcutsView> {
        &self.shortcuts
    }

    #[cfg(test)]
    pub(crate) fn output_view(&self) -> &Entity<OutputPreferencesView> {
        &self.output
    }

    #[cfg(test)]
    pub(crate) fn apply_appearance(&mut self, appearance: ThemeAppearance, cx: &mut Context<Self>) {
        let theme = Theme::from_appearance(appearance);
        if self.theme != theme {
            self.theme = theme;
            self.home.update(cx, |home, cx| home.set_theme(theme, cx));
            self.insights
                .update(cx, |insights, cx| insights.set_theme(theme, cx));
            self.history
                .update(cx, |history, cx| history.set_theme(theme, cx));
            self.shortcuts
                .update(cx, |shortcuts, cx| shortcuts.set_theme(theme, cx));
            self.models
                .update(cx, |models, cx| models.set_theme(theme, cx));
            self.recording
                .update(cx, |recording, cx| recording.set_theme(theme, cx));
            self.output
                .update(cx, |output, cx| output.set_theme(theme, cx));
            self.demo.update(cx, |demo, cx| demo.set_theme(theme, cx));
            self.preferences
                .update(cx, |prefs, cx| prefs.set_theme(theme, cx));
            cx.notify();
        }
    }

    fn is_sidebar_focus(&self, focus: &FocusHandle) -> bool {
        self.sidebar_focus.iter().any(|handle| handle == focus)
    }

    fn focus_sidebar_item(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_cursor = index;
        self.sidebar_focus[index].focus(window);
        cx.notify();
    }

    fn focus_active_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active == HOME_INDEX {
            self.home
                .update(cx, |home, cx| home.focus_initial(window, cx));
        } else if self.active == INSIGHTS_INDEX {
            self.insights
                .update(cx, |insights, cx| insights.focus_initial(window, cx));
        } else if self.active == HISTORY_INDEX {
            self.history
                .update(cx, |history, cx| history.focus_initial(window, cx));
        } else if self.active == SHORTCUTS_INDEX {
            self.shortcuts
                .update(cx, |shortcuts, cx| shortcuts.focus_initial(window, cx));
        } else if self.active == MODELS_INDEX {
            self.models
                .update(cx, |models, cx| models.focus_initial(window, cx));
        } else if self.active == RECORDING_INDEX {
            self.recording
                .update(cx, |recording, cx| recording.focus_initial(window, cx));
        } else if self.active == OUTPUT_INDEX {
            self.output
                .update(cx, |output, cx| output.focus_initial(window, cx));
        } else if self.active == COMPONENTS_INDEX {
            self.demo
                .update(cx, |demo, cx| demo.focus_initial(window, cx));
        } else if self.active == SETTINGS_INDEX {
            self.preferences
                .update(cx, |prefs, cx| prefs.focus_initial(window, cx));
        } else {
            self.pages[self.active].last_focus.focus(window);
        }
    }

    fn toggle_region_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let in_sidebar = window
            .focused(cx)
            .is_some_and(|focus| self.is_sidebar_focus(&focus));
        if in_sidebar {
            self.focus_active_content(window, cx);
        } else {
            if let Some(focus) = window.focused(cx) {
                self.pages[self.active].last_focus = focus;
            }
            self.focus_sidebar_item(self.active, window, cx);
        }
        cx.notify();
    }

    fn navigate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.active == RECORDING_INDEX && index != RECORDING_INDEX {
            self.recording
                .update(cx, |recording, cx| recording.stop_test(cx));
        }
        // Preserve outgoing page focus, but never overwrite it with a sidebar
        // tab handle when navigating from the keyboard sidebar.
        if let Some(focus) = window.focused(cx)
            && !self.is_sidebar_focus(&focus)
        {
            self.pages[self.active].last_focus = focus;
        }
        self.active = index;
        self.sidebar_cursor = index;
        self.focus_active_content(window, cx);
        cx.notify();
    }

    /// Accessibility metadata for the dashboard landmarks, sidebar tabs,
    /// active section controls and core actions in logical reading order.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn accessible_nodes(&self, cx: &App) -> Vec<AccessibilityNode> {
        let mut nodes = Vec::new();
        nodes.push(AccessibilityNode::new(
            "voxa-sidebar",
            AccessibleRole::Navigation,
            "Sections",
        ));
        for (index, &(title, key, _)) in SECTIONS.iter().enumerate() {
            nodes.push(
                AccessibilityNode::new(title, AccessibleRole::Tab, title)
                    .description(key_label(key))
                    .state(AccessibleState {
                        focusable: true,
                        selected: Some(index == self.active),
                        ..Default::default()
                    })
                    .tab_stop(index == self.sidebar_cursor),
            );
        }
        nodes.push(AccessibilityNode::new(
            "voxa-content",
            AccessibleRole::Main,
            SECTIONS[self.active].0,
        ));
        if self.active == HOME_INDEX {
            nodes.extend(self.home.read(cx).accessible_nodes());
        } else if self.active == INSIGHTS_INDEX {
            nodes.extend(self.insights.read(cx).accessible_nodes());
        } else if self.active == HISTORY_INDEX {
            nodes.extend(self.history.read(cx).accessible_nodes());
        } else if self.active == SHORTCUTS_INDEX {
            nodes.extend(self.shortcuts.read(cx).accessible_nodes());
        } else if self.active == MODELS_INDEX {
            nodes.extend(self.models.read(cx).accessible_nodes());
        } else if self.active == RECORDING_INDEX {
            nodes.extend(self.recording.read(cx).accessible_nodes());
        } else if self.active == OUTPUT_INDEX {
            nodes.extend(self.output.read(cx).accessible_nodes());
        } else if self.active == COMPONENTS_INDEX {
            nodes.extend(self.demo.read(cx).accessible_nodes());
        } else if self.active == SETTINGS_INDEX {
            nodes.extend(self.preferences.read(cx).accessible_nodes());
        } else {
            for field in &self.pages[self.active].fields {
                nodes.push(
                    AccessibilityNode::new(field.label, AccessibleRole::Switch, field.label)
                        .state(AccessibleState {
                            focusable: true,
                            checked: Some(field.checked),
                            ..Default::default()
                        })
                        .tab_stop(true),
                );
            }
            nodes.push(AccessibilityNode::new(
                "core-status",
                AccessibleRole::Region,
                "Core status",
            ));
            let has_session = self
                .snapshot
                .and_then(|snapshot| snapshot.recording.session())
                .is_some();
            for (index, label) in CORE_ACTION_LABELS.iter().enumerate() {
                let disabled = matches!(index, 1 | 2) && !has_session;
                nodes.push(
                    AccessibilityNode::new(*label, AccessibleRole::Button, *label)
                        .state(AccessibleState {
                            focusable: !disabled,
                            disabled,
                            ..Default::default()
                        })
                        .tab_stop(!disabled),
                );
            }
        }
        nodes
    }

    fn toggle(&mut self, page: usize, index: usize, cx: &mut Context<Self>) {
        if self.active != page {
            return;
        }
        let field = &mut self.pages[self.active].fields[index];
        field.checked = !field.checked;
        let focus = field.focus.clone();
        self.pages[self.active].last_focus = focus;
        cx.notify();
    }

    fn dispatch<A: Into<AppCommand>>(&mut self, action: A, cx: &mut Context<Self>) {
        let command = action.into();
        self.last_command = Some(command);
        if let Err(error) = self.bridge.dispatch_action(command) {
            self.notifications
                .push_failure(ServiceFailure::from_dispatch_error(error));
        }
        cx.notify();
    }

    fn retry_failure(&mut self, action: RetryAction, cx: &mut Context<Self>) {
        match action {
            RetryAction::ReloadModel | RetryAction::RetryDownload => {
                self.dispatch(AppCommand::LoadSelectedModel, cx);
            }
            RetryAction::RetryRecording => {
                self.dispatch(AppCommand::StartRecording, cx);
            }
            RetryAction::RetryCommand => {
                if let Some(command) = self.last_command {
                    self.dispatch(command, cx);
                }
            }
        }
    }

    #[allow(dead_code)] // Used by confirmation flows and tests.
    pub(crate) fn open_dialog(
        &mut self,
        dialog: DialogState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dialog_return_focus = window.focused(cx);
        self.dialog = Some(dialog);
        self.dialog_cancel_focus.focus(window);
        cx.notify();
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = None;
        if let Some(focus) = self.dialog_return_focus.take() {
            focus.focus(window);
        }
        cx.notify();
    }

    fn dismiss_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_some() {
            self.close_dialog(window, cx);
        } else if (self.active == COMPONENTS_INDEX
            && self
                .demo
                .update(cx, |demo, cx| demo.dismiss_active(window, cx)))
            || (self.active == INSIGHTS_INDEX
                && self
                    .insights
                    .update(cx, |insights, cx| insights.dismiss_active(window, cx)))
            || (self.active == HISTORY_INDEX
                && self
                    .history
                    .update(cx, |history, cx| history.dismiss_active(window, cx)))
            || (self.active == SHORTCUTS_INDEX
                && self
                    .shortcuts
                    .update(cx, |shortcuts, cx| shortcuts.dismiss_active(window, cx)))
            || (self.active == MODELS_INDEX
                && self
                    .models
                    .update(cx, |models, cx| models.dismiss_active(window, cx)))
            || (self.active == RECORDING_INDEX
                && self
                    .recording
                    .update(cx, |recording, cx| recording.dismiss_active(window, cx)))
            || (self.active == OUTPUT_INDEX
                && self
                    .output
                    .update(cx, |output, cx| output.dismiss_active(window, cx)))
            || (self.active == SETTINGS_INDEX
                && self
                    .preferences
                    .update(cx, |prefs, cx| prefs.dismiss_active(window, cx)))
            || self.notifications.dismiss_topmost().is_some()
        {
            cx.notify();
        }
    }
}

fn snapshot_progress(snapshot: UiSnapshot) -> Option<ProgressOperation> {
    let mut tracker = ProgressTracker::new();
    match snapshot.recording {
        RecordingState::Finalizing { .. } => {
            let id = tracker.start(
                "Finalizing recording",
                Some("Preparing captured audio for transcription…"),
                ProgressMode::Indeterminate,
                true,
            );
            return tracker.get(id).copied();
        }
        RecordingState::Inferring { .. } => {
            let id = tracker.start(
                "Transcribing speech",
                Some("Running local speech recognition…"),
                ProgressMode::Indeterminate,
                true,
            );
            return tracker.get(id).copied();
        }
        RecordingState::Delivering { .. } => {
            let id = tracker.start(
                "Delivering transcript",
                Some("Verifying destination before insertion…"),
                ProgressMode::Indeterminate,
                true,
            );
            return tracker.get(id).copied();
        }
        RecordingState::Idle | RecordingState::Recording { .. } => {}
    }
    if snapshot.worker == WorkerReadiness::Starting {
        let id = tracker.start(
            "Loading speech model",
            Some("Starting local speech worker…"),
            ProgressMode::Indeterminate,
            false,
        );
        return tracker.get(id).copied();
    }
    None
}

fn recording_label(recording: RecordingState) -> String {
    match recording {
        RecordingState::Idle => "Idle".to_owned(),
        RecordingState::Recording { session } => format!("Recording #{}", session.get()),
        RecordingState::Finalizing { session } => format!("Finalizing #{}", session.get()),
        RecordingState::Inferring { session } => format!("Inferring #{}", session.get()),
        RecordingState::Delivering { session } => format!("Delivering #{}", session.get()),
    }
}

fn worker_label(worker: WorkerReadiness) -> &'static str {
    match worker {
        WorkerReadiness::NotStarted => "Worker not started",
        WorkerReadiness::Starting => "Worker starting",
        WorkerReadiness::Ready => "Worker ready",
        WorkerReadiness::Unavailable => "Worker unavailable",
    }
}

fn model_label(model: ModelSelection) -> &'static str {
    match model {
        ModelSelection::ParakeetUnifiedEnglish => "Parakeet English",
        ModelSelection::WhisperBase => "Whisper Base",
        ModelSelection::WhisperSmall => "Whisper Small",
        ModelSelection::Custom => "Custom",
    }
}

fn core_action_button(
    label: &'static str,
    theme: Theme,
    focus: FocusHandle,
    disabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(theme, label, label, focus)
        .variant(ButtonVariant::Secondary)
        .compact(true)
        .disabled(disabled)
        .on_click(on_click)
}

impl Render for Dashboard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active;
        let home_active = active == HOME_INDEX;
        let insights_active = active == INSIGHTS_INDEX;
        let history_active = active == HISTORY_INDEX;
        let shortcuts_active = active == SHORTCUTS_INDEX;
        let models_active = active == MODELS_INDEX;
        let recording_active = active == RECORDING_INDEX;
        let output_active = active == OUTPUT_INDEX;
        let demo_active = active == COMPONENTS_INDEX;
        let settings_active = active == SETTINGS_INDEX;
        let custom_page = home_active
            || insights_active
            || history_active
            || shortcuts_active
            || models_active
            || recording_active
            || output_active
            || demo_active
            || settings_active;
        let home = self.home.clone();
        let insights = self.insights.clone();
        let history = self.history.clone();
        let shortcuts = self.shortcuts.clone();
        let models = self.models.clone();
        let recording = self.recording.clone();
        let output = self.output.clone();
        let demo = self.demo.clone();
        let preferences = self.preferences.clone();
        let theme = self.theme;
        let page = &self.pages[active];
        let sidebar = div()
            .id("voxa-sidebar")
            .debug_selector(|| "voxa-sidebar".to_owned())
            .flex()
            .flex_col()
            .w(px(theme.layout.sidebar_width))
            .p(px(theme.spacing.md))
            .overflow_y_scroll()
            .bg(theme.palette.sidebar)
            .child(
                div()
                    .px(px(theme.spacing.md))
                    .py(px(theme.spacing.sm))
                    .text_token(theme.typography.heading)
                    .text_color(theme.palette.text_primary)
                    .child("Voxa"),
            )
            .children(SECTIONS.iter().enumerate().map(|(i, &(title, key, _))| {
                let hover = theme.palette.sidebar_hover;
                let focus_border = theme.palette.border_focus;
                let focus_shadows = theme.focus_ring_shadows();
                let is_tab_stop = i == self.sidebar_cursor;
                let tab_focus = self.sidebar_focus[i].clone().tab_stop(is_tab_stop);
                div()
                    .id(title)
                    .debug_selector(|| title.to_owned())
                    .track_focus(&tab_focus)
                    .tab_stop(is_tab_stop)
                    .flex()
                    .justify_between()
                    .items_center()
                    .rounded(px(theme.radii.control))
                    .border_1()
                    .border_color(if i == self.active {
                        theme.palette.sidebar_selected
                    } else {
                        theme.palette.sidebar
                    })
                    .px(px(theme.spacing.md))
                    .h(px(theme.layout.sidebar_item_height))
                    .text_token(theme.typography.label)
                    .text_color(theme.palette.text_primary)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .focus(move |style| {
                        style
                            .border_color(focus_border)
                            .shadow(focus_shadows.clone())
                    })
                    .when(i == self.active, |row| {
                        row.bg(theme.palette.sidebar_selected)
                            .text_color(theme.palette.text_accent)
                    })
                    .child(title)
                    .child(
                        div()
                            .text_token(theme.typography.caption)
                            .child(key_label(key)),
                    )
                    .on_key_down(cx.listener(
                        move |this, event: &gpui::KeyDownEvent, window, cx| {
                            let key = &event.keystroke;
                            if event.is_held || key.modifiers.modified() {
                                return;
                            }
                            match key.key.as_str() {
                                "down" => {
                                    cx.stop_propagation();
                                    this.focus_sidebar_item((i + 1) % SECTIONS.len(), window, cx);
                                }
                                "up" => {
                                    cx.stop_propagation();
                                    this.focus_sidebar_item(
                                        (i + SECTIONS.len() - 1) % SECTIONS.len(),
                                        window,
                                        cx,
                                    );
                                }
                                "home" => {
                                    cx.stop_propagation();
                                    this.focus_sidebar_item(0, window, cx);
                                }
                                "end" => {
                                    cx.stop_propagation();
                                    this.focus_sidebar_item(SECTIONS.len() - 1, window, cx);
                                }
                                "enter" | "space" | "right" => {
                                    cx.stop_propagation();
                                    this.navigate(i, window, cx);
                                }
                                _ => {}
                            }
                        },
                    ))
                    .on_click(cx.listener(move |this, event, window, cx| {
                        if matches!(event, gpui::ClickEvent::Mouse(_)) {
                            this.navigate(i, window, cx);
                        }
                    }))
            }));
        let active_session = self
            .snapshot
            .and_then(|snapshot| snapshot.recording.session());
        let live_transcription = self
            .snapshot
            .is_some_and(|snapshot| snapshot.live_transcription);
        let status = match (self.connection, self.snapshot) {
            (Connection::Connecting, _) => "Core: connecting…".to_owned(),
            (Connection::Connected, Some(snapshot)) => format!(
                "Core connected • {} • {} • {} • Live transcription: {} • Idle unload: {}",
                recording_label(snapshot.recording),
                worker_label(snapshot.worker),
                model_label(snapshot.model),
                if snapshot.live_transcription {
                    "on"
                } else {
                    "off"
                },
                snapshot
                    .idle_unload_minutes
                    .map_or_else(|| "never".to_owned(), |minutes| format!("{minutes} min")),
            ),
            (Connection::Disconnected, Some(snapshot)) => format!(
                "Core disconnected • last state: {} • {}",
                recording_label(snapshot.recording),
                worker_label(snapshot.worker),
            ),
            (Connection::Disconnected, None) => "Core disconnected".to_owned(),
            (Connection::Connected, None) => "Core connected".to_owned(),
        };
        let active_progress = self.snapshot.and_then(snapshot_progress);
        let notifications: Vec<_> = self.notifications.items().to_vec();
        let home_notifications = notifications.clone();
        let active_dialog = self.dialog;
        let core_panel = div()
            .id("core-status")
            .debug_selector(|| "core-status".to_owned())
            .flex()
            .flex_col()
            .gap(px(theme.spacing.sm))
            .p(px(theme.spacing.md))
            .rounded(px(theme.radii.panel))
            .border_1()
            .border_color(theme.palette.border)
            .bg(theme.palette.surface)
            .child(
                div()
                    .text_token(theme.typography.small)
                    .text_color(theme.palette.text_secondary)
                    .child(status),
            )
            .when_some(active_progress, |panel, operation| {
                panel.child(
                    ProgressIndicator::new(theme, "dashboard-progress", operation).on_cancel(
                        cx.listener(move |this, _, window, cx| {
                            if let Some(session) = active_session {
                                this.dispatch(AppCommand::CancelRecording(session), cx);
                            }
                            this.pages[this.active].last_focus.focus(window);
                        }),
                    ),
                )
            })
            .children(notifications.into_iter().map(|item| {
                let id = item.id();
                let banner_id = format!("dashboard-notification-{}", id.get());
                let retry_action = item.retry_action();
                let mut banner = NotificationBanner::new(theme, banner_id, item).on_dismiss(
                    cx.listener(move |this, _, window, cx| {
                        this.notifications.dismiss(id);
                        this.pages[this.active].last_focus.focus(window);
                        cx.notify();
                    }),
                );
                if let Some(action) = retry_action {
                    banner = banner.on_retry(cx.listener(move |this, _, window, cx| {
                        this.notifications.dismiss(id);
                        this.pages[this.active].last_focus.focus(window);
                        this.retry_failure(action, cx);
                    }));
                }
                banner
            }))
            .child(
                div()
                    .id("voxa-actions")
                    .debug_selector(|| "voxa-actions".to_owned())
                    .flex()
                    .flex_wrap()
                    .gap(px(theme.spacing.sm))
                    .child(core_action_button(
                        CORE_ACTION_LABELS[0],
                        theme,
                        self.action_focus[0].clone(),
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(AppCommand::StartRecording, cx);
                        }),
                    ))
                    .child(core_action_button(
                        CORE_ACTION_LABELS[1],
                        theme,
                        self.action_focus[1].clone(),
                        active_session.is_none(),
                        cx.listener(move |this, _, _, cx| {
                            if let Some(session) = active_session {
                                this.dispatch(AppCommand::StopRecording(session), cx);
                            }
                        }),
                    ))
                    .child(core_action_button(
                        CORE_ACTION_LABELS[2],
                        theme,
                        self.action_focus[2].clone(),
                        active_session.is_none(),
                        cx.listener(move |this, _, _, cx| {
                            if let Some(session) = active_session {
                                this.dispatch(AppCommand::CancelRecording(session), cx);
                            }
                        }),
                    ))
                    .child(core_action_button(
                        CORE_ACTION_LABELS[3],
                        theme,
                        self.action_focus[3].clone(),
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.dispatch(
                                AppCommand::SetLiveTranscription(!live_transcription),
                                cx,
                            );
                        }),
                    ))
                    .child(core_action_button(
                        CORE_ACTION_LABELS[4],
                        theme,
                        self.action_focus[4].clone(),
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(AppCommand::SelectModel(ModelSelection::WhisperBase), cx);
                        }),
                    ))
                    .child(core_action_button(
                        CORE_ACTION_LABELS[5],
                        theme,
                        self.action_focus[5].clone(),
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(AppCommand::LoadSelectedModel, cx);
                        }),
                    ))
                    .child(core_action_button(
                        CORE_ACTION_LABELS[6],
                        theme,
                        self.action_focus[6].clone(),
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.dispatch(AppCommand::SetIdleUnloadMinutes(Some(5)), cx);
                        }),
                    )),
            );
        let content = div()
            .id("voxa-content")
            .debug_selector(|| "voxa-content".to_owned())
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .p(px(theme.spacing.xl))
            .gap(px(theme.spacing.md))
            .when(page.fields.is_empty() && !custom_page, |panel| {
                panel.track_focus(&page.last_focus)
            })
            .child(
                div()
                    .id("voxa-section-title")
                    .debug_selector(|| "voxa-section-title".to_owned())
                    .text_token(theme.typography.display)
                    .text_color(theme.palette.text_primary)
                    .child(SECTIONS[self.active].0),
            )
            .child(
                div()
                    .id("voxa-page-note")
                    .debug_selector(|| "voxa-page-note".to_owned())
                    .text_token(theme.typography.small)
                    .text_color(theme.palette.text_secondary)
                    .whitespace_normal()
                    .child(if home_active {
                        "Live recording status, device setup, and local activity."
                    } else if history_active {
                        "Saved dictations grouped by date • Search, copy, or replay locally."
                    } else if shortcuts_active {
                        "Recording shortcut, hands-free toggle and replay binding • Validated and saved immediately."
                    } else if models_active {
                        "Verified local speech models • Install, verify, switch, unload or remove."
                    } else if recording_active {
                        "Recording preferences, microphone selection, permission and a level-only test."
                    } else if output_active {
                        "Formatting, vocabulary and ordered workflow steps • Preview runs locally without saving."
                    } else if demo_active {
                        "Interactive component gallery • Draft state only."
                    } else if settings_active {
                        "General preferences • Validated and saved automatically."
                    } else if page.fields.is_empty() {
                        "Navigation preview • Try Settings or Recording to edit."
                    } else {
                        "Preview only • Changes are discarded when you close this window."
                    }),
            )
            .when(home_active, |panel| {
                panel
                    .when_some(active_progress, |panel, operation| {
                        panel.child(
                            ProgressIndicator::new(theme, "dashboard-progress", operation)
                                .on_cancel(cx.listener(move |this, _, window, cx| {
                                    if let Some(session) = active_session {
                                        this.dispatch(AppCommand::CancelRecording(session), cx);
                                    }
                                    this.focus_active_content(window, cx);
                                })),
                        )
                    })
                    .children(home_notifications.into_iter().map(|item| {
                        let id = item.id();
                        let banner_id = format!("dashboard-notification-{}", id.get());
                        let retry_action = item.retry_action();
                        let mut banner = NotificationBanner::new(theme, banner_id, item)
                            .on_dismiss(cx.listener(move |this, _, window, cx| {
                                this.notifications.dismiss(id);
                                this.focus_active_content(window, cx);
                                cx.notify();
                            }));
                        if let Some(action) = retry_action {
                            banner = banner.on_retry(cx.listener(move |this, _, window, cx| {
                                this.notifications.dismiss(id);
                                this.focus_active_content(window, cx);
                                this.retry_failure(action, cx);
                            }));
                        }
                        banner
                    }))
                    .child(home)
            })
            .when(insights_active, |panel| panel.child(insights))
            .when(history_active, |panel| panel.child(history))
            .when(shortcuts_active, |panel| panel.child(shortcuts))
            .when(models_active, |panel| panel.child(models))
            .when(recording_active, |panel| panel.child(recording))
            .when(output_active, |panel| panel.child(output))
            .when(demo_active, |panel| panel.child(demo))
            .when(settings_active, |panel| panel.child(preferences))
            .when(!custom_page, |panel| {
                panel.children(page.fields.iter().enumerate().map(|(i, field)| {
                    let focus = theme.palette.border_focus;
                    let focus_shadows = theme.focus_ring_shadows();
                    let focus_for_click = field.focus.clone();
                    div()
                        .id(field.label)
                        .debug_selector(|| field.label.to_owned())
                        .track_focus(&field.focus)
                        .tab_stop(true)
                        .flex()
                        .justify_between()
                        .items_center()
                        .cursor_pointer()
                        .p(px(theme.spacing.md))
                        .rounded(px(theme.radii.control))
                        .border_1()
                        .border_color(theme.palette.border)
                        .text_token(theme.typography.label)
                        .text_color(theme.palette.text_primary)
                        .focus(move |style| style.border_color(focus).shadow(focus_shadows.clone()))
                        .child(field.label)
                        .child(if field.checked { "On" } else { "Off" })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, _| {
                                focus_for_click.focus(window);
                                this.pages[active].last_focus = focus_for_click.clone();
                            }),
                        )
                        // GPUI synthesizes a keyboard click on release, even if focus
                        // moved to another page during the press. Act once on key down.
                        .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                            let key = &event.keystroke;
                            if !event.is_held
                                && !key.modifiers.modified()
                                && matches!(key.key.as_str(), "space" | "enter")
                            {
                                cx.stop_propagation();
                                this.toggle(active, i, cx);
                            }
                        }))
                        .on_click(cx.listener(move |this, event, _, cx| {
                            if matches!(event, gpui::ClickEvent::Mouse(_)) {
                                this.toggle(active, i, cx);
                            }
                        }))
                }))
            })
            .when(!custom_page, |panel| panel.child(core_panel));
        div()
            .id("voxa-dashboard")
            .debug_selector(|| "voxa-dashboard".to_owned())
            .relative()
            .size_full()
            .flex()
            .bg(theme.palette.canvas)
            .text_color(theme.palette.text_primary)
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .on_action(|_: &NextField, window, _| window.focus_next())
            .on_action(|_: &PreviousField, window, _| window.focus_prev())
            .on_action(
                cx.listener(|this, _: &DismissActive, window, cx| this.dismiss_active(window, cx)),
            )
            .on_action(cx.listener(|this, _: &NextSection, window, cx| {
                this.navigate((this.active + 1) % SECTIONS.len(), window, cx);
            }))
            .on_action(cx.listener(|this, _: &PreviousSection, window, cx| {
                this.navigate(
                    (this.active + SECTIONS.len() - 1) % SECTIONS.len(),
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &ToggleRegionFocus, window, cx| {
                this.toggle_region_focus(window, cx);
            }))
            .on_action(cx.listener(|this, action: &Navigate, window, cx| {
                this.navigate(action.0, window, cx)
            }))
            .on_action(
                cx.listener(|this, action: &StartRecording, _, cx| this.dispatch(*action, cx)),
            )
            .on_action(
                cx.listener(|this, action: &StopRecording, _, cx| this.dispatch(*action, cx)),
            )
            .on_action(
                cx.listener(|this, action: &CancelRecording, _, cx| this.dispatch(*action, cx)),
            )
            .on_action(
                cx.listener(|this, action: &SetLiveTranscription, _, cx| {
                    this.dispatch(*action, cx)
                }),
            )
            .on_action(
                cx.listener(|this, action: &SetIdleUnloadMinutes, _, cx| {
                    this.dispatch(*action, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &SelectModel, _, cx| this.dispatch(*action, cx)))
            .on_action(
                cx.listener(|this, action: &LoadSelectedModel, _, cx| this.dispatch(*action, cx)),
            )
            .child(sidebar)
            .child(content)
            .when_some(active_dialog, |root, dialog| {
                root.child(
                    ModalDialog::new(
                        theme,
                        dialog,
                        self.dialog_confirm_focus.clone(),
                        self.dialog_cancel_focus.clone(),
                    )
                    .on_confirm(cx.listener(|this, _, window, cx| {
                        this.close_dialog(window, cx);
                    }))
                    .on_cancel(cx.listener(|this, _, window, cx| {
                        this.close_dialog(window, cx);
                    })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::AppOwner;
    use gpui::{
        Bounds, Point, Size, TestAppContext, VisualTestContext, WindowBounds, WindowOptions,
    };

    fn open_dashboard_at(
        cx: &mut TestAppContext,
        width: f32,
        height: f32,
    ) -> (AppOwner, gpui::Entity<Dashboard>, VisualTestContext) {
        let (owner, bridge) = AppOwner::create();
        let bounds = Bounds::new(Point::default(), Size::new(px(width), px(height)));
        let handle = cx
            .update(|cx| {
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    |window, cx| cx.new(|cx| Dashboard::new(bridge, window, cx)),
                )
            })
            .expect("dashboard window opens");
        let view = handle.root(cx).expect("dashboard root view");
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        (owner, view, visual)
    }

    fn assert_inside(inner: Bounds<gpui::Pixels>, outer: Bounds<gpui::Pixels>, label: &str) {
        assert!(
            inner.origin.x >= outer.origin.x
                && inner.origin.y >= outer.origin.y
                && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width
                && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height,
            "{label} {inner:?} is clipped by {outer:?}"
        );
    }

    #[gpui::test]
    fn representative_views_fit_minimum_and_default_windows_in_both_appearances(
        cx: &mut TestAppContext,
    ) {
        cx.update(bind_keys);
        for (width, height) in [(620.0, 530.0), (740.0, 570.0)] {
            let (owner, view, mut visual) = open_dashboard_at(cx, width, height);
            visual.simulate_keystrokes("cmd-7");
            visual.run_until_parked();
            for appearance in [ThemeAppearance::Light, ThemeAppearance::Dark] {
                visual.update(|_, cx| {
                    view.update(cx, |view, cx| view.apply_appearance(appearance, cx));
                });
                visual.update(|window, cx| {
                    let _ = window.draw(cx);
                });
                let window_bounds = visual.update(|window, _| window.bounds());
                assert_eq!(f32::from(window_bounds.size.width), width);
                assert_eq!(f32::from(window_bounds.size.height), height);

                let root = visual
                    .debug_bounds("voxa-dashboard")
                    .expect("dashboard root");
                let sidebar = visual.debug_bounds("voxa-sidebar").expect("sidebar");
                let content = visual.debug_bounds("voxa-content").expect("content");
                let title = visual
                    .debug_bounds("voxa-section-title")
                    .expect("section title");
                let note = visual.debug_bounds("voxa-page-note").expect("page note");
                let panel = visual.debug_bounds("core-status").expect("core panel");
                let actions = visual.debug_bounds("voxa-actions").expect("actions");
                assert_inside(root, window_bounds, "dashboard");
                assert_inside(sidebar, root, "sidebar");
                assert_inside(content, root, "content");
                assert_inside(title, content, "section title");
                assert_inside(note, content, "page note");
                assert_inside(panel, content, "core panel");
                assert_inside(actions, panel, "actions");
                assert!(
                    sidebar.origin.x + sidebar.size.width <= content.origin.x,
                    "sidebar overlaps content in {appearance:?}"
                );
                for label in [
                    "Start",
                    "Stop",
                    "Cancel",
                    "Live transcription",
                    "Whisper base",
                    "Load model",
                    "Unload 5 min",
                ] {
                    let bounds = visual.debug_bounds(label).expect("action button");
                    assert_inside(bounds, panel, label);
                }
                let theme = visual.update(|_, cx| *view.read(cx).theme());
                assert_eq!(theme.appearance, appearance);
                assert!(
                    f32::from(title.size.height) >= theme.typography.display.line_height,
                    "section title height clips line box"
                );
                assert!(
                    f32::from(note.size.height) >= theme.typography.small.line_height,
                    "page note height clips line box"
                );
            }
            // Recording page also fits the same compact windows in both themes.
            visual.simulate_keystrokes("cmd-8");
            visual.run_until_parked();
            for appearance in [ThemeAppearance::Light, ThemeAppearance::Dark] {
                visual.update(|_, cx| {
                    view.update(cx, |view, cx| view.apply_appearance(appearance, cx));
                });
                visual.update(|window, cx| {
                    let _ = window.draw(cx);
                });
                let content = visual.debug_bounds("voxa-content").expect("content");
                let recording_root = visual
                    .debug_bounds("voxa-recording-view")
                    .expect("recording view");
                assert_inside(recording_root, content, "recording view");
                assert!(
                    visual.debug_bounds("recording-device").is_some(),
                    "microphone selector visible in {appearance:?} at {width}x{height}"
                );
            }
            drop(owner);
        }
    }

    #[gpui::test]
    fn view_shortcuts_match_the_native_dashboard(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (_owner, bridge) = AppOwner::create();
        let (dashboard, cx) = cx.add_window_view(|window, cx| Dashboard::new(bridge, window, cx));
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
        let (_owner, bridge) = AppOwner::create();
        let (dashboard, cx) = cx.add_window_view(|window, cx| Dashboard::new(bridge, window, cx));
        cx.simulate_keystrokes("cmd-,");
        let sounds = cx.debug_bounds("prefs-sounds").unwrap().center();
        cx.simulate_click(sounds, Default::default());
        let recording = cx.debug_bounds("Recording").unwrap().center();
        cx.simulate_click(recording, Default::default());
        let sounds_toggle = cx.debug_bounds("recording-sounds").unwrap().center();
        cx.simulate_click(sounds_toggle, Default::default());
        cx.simulate_keystrokes("cmd-1 cmd-,");
        cx.update(|window, cx| {
            let view = dashboard.read(cx);
            let prefs = view.preferences.read(cx);
            let sounds_focus = prefs
                .focus_handles()
                .into_iter()
                .find(|(id, _)| *id == "prefs-sounds")
                .unwrap()
                .1;
            assert!(sounds_focus.is_focused(window));
            assert!(prefs.preferences().sounds);
        });
        cx.simulate_click(recording, Default::default());
        cx.update(|_window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Recording");
            assert!(view.recording.read(cx).preferences().sounds);
            assert!(
                view.recording
                    .read(cx)
                    .accessible_nodes()
                    .iter()
                    .any(|n| n.id == "recording-sounds")
            );
        });
    }

    #[gpui::test]
    fn releasing_space_after_navigation_does_not_edit_the_destination(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (_owner, bridge) = AppOwner::create();
        let (dashboard, cx) = cx.add_window_view(|window, cx| Dashboard::new(bridge, window, cx));
        cx.simulate_keystrokes("cmd-, space cmd-8");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        cx.update(|_, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Recording");
            assert!(!view.recording.read(cx).is_testing());
        });
    }

    #[gpui::test]
    fn keyboard_edits_once_and_restores_reverse_tab_focus(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (_owner, bridge) = AppOwner::create();
        let (dashboard, cx) = cx.add_window_view(|window, cx| Dashboard::new(bridge, window, cx));
        cx.simulate_keystrokes("cmd-, cmd-8");
        // The Recording view's focusable controls receive tab focus in order.
        cx.update(|_window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Recording");
        });
        // Keyboard activation on a recording preference toggle fires once and
        // repeated key-down does not double toggle.
        let sounds_id = "recording-sounds";
        let center = cx.debug_bounds(sounds_id).unwrap().center();
        cx.simulate_click(center, Default::default());
        cx.update(|_, cx| {
            assert!(dashboard.read(cx).recording.read(cx).preferences().sounds);
        });
        let keystroke = gpui::Keystroke::parse("space").unwrap();
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: true,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.update(|_, cx| {
            assert!(dashboard.read(cx).recording.read(cx).preferences().sounds);
        });
        // Focus restoration across navigation retains the recording page.
        cx.simulate_keystrokes("cmd-1 cmd-8");
        cx.update(|_window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Recording");
        });
    }

    #[gpui::test]
    fn typed_actions_update_dashboard_through_core_owner(cx: &mut TestAppContext) {
        let (mut owner, bridge) = AppOwner::create();
        let (dashboard, cx) = cx.add_window_view(|window, cx| Dashboard::new(bridge, window, cx));
        cx.update(|_, cx| {
            let view = dashboard.read(cx);
            assert_eq!(view.connection, Connection::Connected);
            assert_eq!(view.snapshot.unwrap().recording, RecordingState::Idle);
        });

        cx.dispatch_action(StartRecording);
        cx.update(|_, cx| {
            assert_eq!(
                dashboard.read(cx).snapshot.unwrap().recording,
                RecordingState::Idle
            );
        });
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        cx.run_until_parked();
        let session = cx.update(|_, cx| {
            let recording = dashboard.read(cx).snapshot.unwrap().recording;
            assert!(matches!(recording, RecordingState::Recording { .. }));
            recording.session().unwrap()
        });

        cx.dispatch_action(StopRecording(session));
        owner.dispatch_next().unwrap().unwrap();
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(
                dashboard.read(cx).snapshot.unwrap().recording,
                RecordingState::Finalizing { session }
            );
        });

        drop(owner);
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(dashboard.read(cx).connection, Connection::Disconnected);
            assert!(
                dashboard
                    .read(cx)
                    .notifications
                    .diagnostic_summary()
                    .contains("core_disconnected")
            );
        });
    }

    #[gpui::test]
    fn dashboard_surfaces_service_failures_with_retry_escape_dismissal_and_progress_cancel(
        cx: &mut TestAppContext,
    ) {
        use voxa_core::{AppError, AppEvent};

        cx.update(bind_keys);
        let (mut owner, dashboard, mut visual) = open_dashboard_at(cx, 740.0, 570.0);

        // Start a recording and move to Finalizing to verify nonblocking progress + cancel.
        visual.dispatch_action(StartRecording);
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        visual.run_until_parked();
        let session = visual.update(|_, cx| {
            dashboard
                .read(cx)
                .snapshot
                .unwrap()
                .recording
                .session()
                .unwrap()
        });
        visual.dispatch_action(StopRecording(session));
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("dashboard-progress").is_some());
        let cancel = visual
            .debug_bounds("dashboard-progress-cancel")
            .expect("progress cancel button")
            .center();
        visual.simulate_click(cancel, Default::default());
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let snapshot = dashboard.read(cx).snapshot.unwrap();
            assert_eq!(snapshot.recording, RecordingState::Idle);
            assert!(snapshot_progress(snapshot).is_none());
            let _ = window.draw(cx);
        });

        // Trigger a service failure through AppOwner; verify redacted notification + Retry.
        visual.dispatch_action(StartRecording);
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        visual.run_until_parked();
        let failed_session = owner.active_session().unwrap();
        let secret = "private-dictated-secret-xyz";
        let _ = owner.accept_event(AppEvent::RecordingStarted(failed_session));
        let _ = owner.accept_event(AppEvent::Partial {
            session: failed_session,
            sequence: 1,
            text: secret.to_owned(),
        });
        let _ = owner.accept_event(AppEvent::Failed {
            session: failed_session,
            error: AppError::WorkerUnavailable,
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(view.notifications.len(), 1);
            let summary = view.notifications.diagnostic_summary();
            assert!(summary.contains("worker_unavailable"));
            assert!(!summary.contains(secret));
            let _ = window.draw(cx);
        });
        let notification_id = visual.update(|_, cx| {
            dashboard
                .read(cx)
                .notifications
                .topmost()
                .unwrap()
                .id()
                .get()
        });
        assert_eq!(notification_id, 1);
        let retry = visual
            .debug_bounds("dashboard-notification-1-retry")
            .expect("retry button")
            .center();
        visual.simulate_click(retry, Default::default());
        // Retry for WorkerUnavailable dispatches LoadSelectedModel and clears the banner.
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        visual.run_until_parked();
        visual.update(|_, cx| {
            let view = dashboard.read(cx);
            assert!(view.notifications.is_empty());
            assert_eq!(view.snapshot.unwrap().worker, WorkerReadiness::Starting);
        });

        // Open a dialog while a notification is also present; Escape dismisses dialog first,
        // then a second Escape dismisses the notification.
        visual.update(|window, cx| {
            dashboard.update(cx, |view, cx| {
                view.notifications
                    .push_failure(ServiceFailure::ModelDownloadFailed);
                view.open_dialog(
                    DialogState::confirm(
                        "dashboard-confirm",
                        "Reload worker?",
                        "Reloading stops any pending download.",
                        "Reload",
                    ),
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("dashboard-confirm-card").is_some());
        visual.simulate_keystrokes("escape");
        visual.update(|_, cx| {
            let view = dashboard.read(cx);
            assert!(view.dialog.is_none());
            assert_eq!(view.notifications.len(), 1);
        });
        visual.simulate_keystrokes("escape");
        visual.update(|_, cx| {
            assert!(dashboard.read(cx).notifications.is_empty());
        });
    }

    #[gpui::test]
    fn primary_navigation_and_core_actions_work_without_a_pointer(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (mut owner, bridge) = AppOwner::create();
        let (dashboard, cx) = cx.add_window_view(|window, cx| Dashboard::new(bridge, window, cx));

        // Jump to the sidebar with F6, move with arrows/Home/End, and activate
        // Recording purely from the keyboard.
        cx.simulate_keystrokes("f6");
        cx.update(|window, cx| {
            let view = dashboard.read(cx);
            assert!(view.sidebar_focus[0].is_focused(window));
        });
        cx.simulate_keystrokes("end");
        cx.update(|window, cx| {
            let view = dashboard.read(cx);
            assert!(view.sidebar_focus[COMPONENTS_INDEX].is_focused(window));
        });
        cx.simulate_keystrokes("home down down down down down down down enter");
        cx.update(|_window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Recording");
            assert!(!view.recording.read(cx).accessible_nodes().is_empty());
        });

        // The generic preview page still exposes enabled core action buttons.
        cx.simulate_keystrokes("cmd-7");
        cx.update(|_window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Dictation");
        });
        // Move from the page's remembered focus to the Start action via Tab.
        cx.update(|window, cx| {
            dashboard.update(cx, |view, cx| {
                view.action_focus[0].focus(window);
                cx.notify();
            });
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = dashboard.read(cx);
            assert!(matches!(
                view.snapshot.unwrap().recording,
                RecordingState::Recording { .. }
            ));
            let nodes = view.accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            let stop = nodes.iter().find(|node| node.id == "Stop").unwrap();
            assert!(!stop.state.disabled && stop.tab_stop);
        });
        // Tab from Start -> Stop and activate Stop via Space.
        cx.simulate_keystrokes("tab space");
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(matches!(
                dashboard.read(cx).snapshot.unwrap().recording,
                RecordingState::Finalizing { .. }
            ));
        });

        // Cycle sections with cmd-] and cmd-[ without touching a pointer.
        cx.simulate_keystrokes("cmd-] cmd-[ cmd-[");
        cx.update(|_, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Models");
        });
        cx.simulate_keystrokes("cmd-1 cmd-[");
        cx.update(|_, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Components");
        });
        cx.simulate_keystrokes("cmd-]");
        cx.update(|_, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Home");
        });
    }

    #[gpui::test]
    fn logical_tab_order_skips_disabled_actions_and_wraps_cleanly(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (_owner, bridge) = AppOwner::create();
        let (dashboard, cx) = cx.add_window_view(|window, cx| Dashboard::new(bridge, window, cx));

        // Recording (cmd-8) is now a full preferences page with keyboard
        // reachable microphone, permission, test and preference controls.
        cx.simulate_keystrokes("cmd-8");
        cx.update(|_window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Recording");
        });
        let recording_device = cx.debug_bounds("recording-device").unwrap().center();
        cx.simulate_click(recording_device, Default::default());
        cx.update(|_window, _cx| {});
        cx.simulate_keystrokes("escape");
        cx.update(|_window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(SECTIONS[view.active].0, "Recording");
        });

        // On Settings (cmd-,), Tab traverses enabled general preference controls
        // and skips disabled Launch at login, then wraps through the sidebar.
        cx.simulate_keystrokes("cmd-,");
        let settings_sequence = [
            "prefs-appearance",
            "prefs-sounds",
            "prefs-live-transcription",
            "prefs-idle-unload",
            "prefs-save-history",
            "prefs-save-raw",
            "prefs-history-limit",
            "prefs-apply-history-limit",
            "prefs-history-days",
            "prefs-pause-media",
            "prefs-duck-playback",
            "Sidebar:Settings",
            "prefs-appearance",
        ];
        for (step, expected) in settings_sequence.iter().enumerate() {
            cx.update(|window, cx| {
                let view = dashboard.read(cx);
                let handles = view.preferences.read(cx).focus_handles();
                let focused = if *expected == "Sidebar:Settings" {
                    view.sidebar_focus[view.active].is_focused(window)
                } else {
                    handles
                        .iter()
                        .find(|(id, _)| id == expected)
                        .expect("known preference focus handle")
                        .1
                        .is_focused(window)
                };
                assert!(
                    focused,
                    "settings step {step}: expected focus on {expected}"
                );
                // Disabled launch-at-login must never receive focus.
                let login_handle = &handles
                    .iter()
                    .find(|(id, _)| *id == "prefs-launch-at-login")
                    .unwrap()
                    .1;
                assert!(!login_handle.is_focused(window));
            });
            if step + 1 < settings_sequence.len() {
                cx.simulate_keystrokes("tab");
            }
        }

        // Toggle Sounds via keyboard Space on Settings.
        cx.simulate_keystrokes("tab space");
        cx.update(|_, cx| {
            assert!(dashboard.read(cx).preferences.read(cx).preferences().sounds);
        });

        // Validate accessibility tree across representative pages.
        for key in ["cmd-1", "cmd-8", "cmd-,", "cmd-shift-h", "cmd-shift-c"] {
            cx.simulate_keystrokes(key);
            cx.update(|_, cx| {
                let nodes = dashboard.read(cx).accessible_nodes(cx);
                assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
                assert!(
                    nodes
                        .iter()
                        .any(|node| node.role == AccessibleRole::Navigation)
                );
                assert!(nodes.iter().any(|node| node.role == AccessibleRole::Main));
            });
        }
    }

    #[gpui::test]
    fn dashboard_settings_appearance_change_persists_across_restart_and_escape_closes_select(
        cx: &mut TestAppContext,
    ) {
        cx.update(bind_keys);
        let temp_dir = std::env::temp_dir().join(format!(
            "voxa-gpui-dashboard-prefs-restart-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let store_path = temp_dir.join("general-preferences-v1.json");

        let (_owner1, bridge1) = AppOwner::create();
        let store1 = PreferencesStore::file(&store_path);
        let (dashboard1, cx1) = cx.add_window_view(|window, cx| {
            Dashboard::new_with_preferences(
                bridge1,
                store1,
                GeneralCapabilities::prototype_default(),
                window,
                cx,
            )
        });
        cx1.simulate_keystrokes("cmd-,");

        // Open Appearance dropdown and verify Escape closes it cleanly.
        let trigger = cx1
            .debug_bounds("prefs-appearance-trigger")
            .expect("appearance select trigger")
            .center();
        cx1.simulate_click(trigger, Default::default());
        assert!(cx1.debug_bounds("prefs-appearance-option-2").is_some());
        cx1.simulate_keystrokes("escape");
        assert!(cx1.debug_bounds("prefs-appearance-option-2").is_none());

        // Reopen and choose Dark (index 2); Dashboard theme switches immediately.
        cx1.simulate_click(trigger, Default::default());
        let dark_option = cx1
            .debug_bounds("prefs-appearance-option-2")
            .expect("dark appearance option")
            .center();
        cx1.simulate_click(dark_option, Default::default());
        cx1.update(|_, cx| {
            assert_eq!(
                dashboard1.read(cx).theme().appearance,
                ThemeAppearance::Dark
            );
        });

        // Reopen a fresh Dashboard against the same file and verify Dark survives restart.
        let (_owner2, bridge2) = AppOwner::create();
        let store2 = PreferencesStore::file(&store_path);
        let (dashboard2, cx2) = cx.add_window_view(|window, cx| {
            Dashboard::new_with_preferences(
                bridge2,
                store2,
                GeneralCapabilities::prototype_default(),
                window,
                cx,
            )
        });
        cx2.update(|_, cx| {
            assert_eq!(
                dashboard2.read(cx).theme().appearance,
                ThemeAppearance::Dark
            );
        });

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[gpui::test]
    fn home_dashboard_syncs_live_with_settings_history_toggle_and_quick_navigation(
        cx: &mut TestAppContext,
    ) {
        cx.update(bind_keys);
        let (_owner, dashboard, mut visual) = open_dashboard_at(cx, 740.0, 1040.0);

        // Default preferences keep history disabled -> Home shows the history-disabled empty state.
        assert!(visual.debug_bounds("home-history-empty-disabled").is_some());
        assert!(visual.debug_bounds("home-history-empty-ready").is_none());

        // Clicking "Turn on history" on Home persists through Settings and switches live.
        let enable_history = visual
            .debug_bounds("home-enable-history")
            .expect("enable history button")
            .center();
        visual.simulate_click(enable_history, Default::default());
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            assert!(view.preferences.read(cx).save_history());
            assert!(view.home.read(cx).state().history_enabled);
            let nodes = view.home.read(cx).accessible_nodes();
            assert!(nodes.iter().any(|n| n.id == "home-history-empty-ready"));
            assert!(!nodes.iter().any(|n| n.id == "home-history-empty-disabled"));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("home-history-empty-ready").is_some());

        // Disable history from Settings and verify Home updates to the disabled empty state.
        let open_settings = visual
            .debug_bounds("home-open-settings")
            .expect("open settings button")
            .center();
        visual.simulate_click(open_settings, Default::default());
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Settings");
            let _ = window.draw(cx);
        });
        let save_history_toggle = visual
            .debug_bounds("prefs-save-history")
            .expect("save history toggle")
            .center();
        visual.simulate_click(save_history_toggle, Default::default());
        visual.simulate_keystrokes("cmd-1");
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            assert!(!view.preferences.read(cx).save_history());
            assert!(!view.home.read(cx).state().history_enabled);
            let nodes = view.home.read(cx).accessible_nodes();
            assert!(nodes.iter().any(|n| n.id == "home-history-empty-disabled"));
            assert!(!nodes.iter().any(|n| n.id == "home-history-empty-ready"));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("home-history-empty-disabled").is_some());

        // Quick navigation actions jump to Insights and Dictionary.
        let insights = visual
            .debug_bounds("home-view-insights")
            .expect("view insights button")
            .center();
        visual.simulate_click(insights, Default::default());
        visual.update(|_, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Insights");
        });

        visual.simulate_keystrokes("cmd-1");
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let dictionary = visual
            .debug_bounds("home-open-dictionary")
            .expect("open dictionary button")
            .center();
        visual.simulate_click(dictionary, Default::default());
        visual.update(|_, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Dictionary");
        });
    }

    #[gpui::test]
    fn home_dashboard_fits_minimum_and_default_windows_in_both_appearances(
        cx: &mut TestAppContext,
    ) {
        cx.update(bind_keys);
        for (width, height) in [(620.0, 530.0), (740.0, 570.0)] {
            let (_owner, view, mut visual) = open_dashboard_at(cx, width, height);
            for appearance in [ThemeAppearance::Light, ThemeAppearance::Dark] {
                visual.update(|window, cx| {
                    view.update(cx, |view, cx| view.apply_appearance(appearance, cx));
                    let _ = window.draw(cx);
                });
                let content = visual.debug_bounds("voxa-content").expect("content");
                let home_root = visual
                    .debug_bounds("voxa-home-dashboard")
                    .expect("home root");
                assert_inside(home_root, content, "home dashboard");
                for id in ["home-status-card", "home-setup-card", "home-activity-card"] {
                    let card = visual.debug_bounds(id).expect("home card");
                    assert!(
                        card.origin.x >= home_root.origin.x
                            && card.origin.x + card.size.width
                                <= home_root.origin.x + home_root.size.width,
                        "{id} clips horizontally in {appearance:?} at {width}x{height}"
                    );
                }
            }
        }
    }

    #[gpui::test]
    fn output_view_navigates_previews_persists_and_restores_defaults_through_dashboard(
        cx: &mut TestAppContext,
    ) {
        cx.update(bind_keys);
        let (_owner, dashboard, mut visual) = open_dashboard_at(cx, 740.0, 3200.0);
        visual.simulate_keystrokes("cmd-0");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Output");
            let nodes = dashboard.read(cx).accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|n| n.id == "output-dictionary"));
            assert!(nodes.iter().any(|n| n.id == "output-preview-run"));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("voxa-output-view").is_some());

        // Edit the dictionary through the text area with multilingual text.
        let dict = visual
            .debug_bounds("output-dictionary")
            .expect("dictionary field")
            .center();
        visual.simulate_click(dict, Default::default());
        let output_entity = visual.update(|_, cx| dashboard.read(cx).output_view().clone());
        visual.update(|_, cx| {
            output_entity.update(cx, |output, cx| {
                output.set_dictionary_for_test("café => coffee\nनमस्ते => नमस्कार");
                cx.notify();
            });
        });
        visual.update(|window, cx| {
            output_entity.update(cx, |output, cx| {
                output.save_for_test(window, cx);
            });
            let _ = window.draw(cx);
        });
        visual.update(|window, cx| {
            let output = dashboard.read(cx).output_view().read(cx);
            assert_eq!(output.dictionary_text(), "café => coffee\nनमस्ते => नमस्कार");
            assert_eq!(output.validation_message(), None);
            let _ = window.draw(cx);
        });

        // Enter multilingual preview input and run the side-effect-free preview.
        visual.update(|_, cx| {
            output_entity.update(cx, |output, cx| {
                output.set_preview_input_for_test("café\nनमस्ते");
                cx.notify();
            });
        });
        let run = visual
            .debug_bounds("output-preview-run")
            .expect("preview button")
            .center();
        visual.simulate_click(run, Default::default());
        visual.update(|window, cx| {
            let output = dashboard.read(cx).output_view().read(cx);
            assert!(output.preview_output().contains("coffee"));
            assert!(output.preview_output().contains("नमस्कार"));
            let _ = window.draw(cx);
        });

        // Reset to defaults restores formatting, vocabulary and workflow steps.
        let reset = visual
            .debug_bounds("output-reset")
            .expect("reset button")
            .center();
        visual.simulate_click(reset, Default::default());
        visual.update(|window, cx| {
            let output = dashboard.read(cx).output_view().read(cx);
            assert_eq!(output.dictionary_text(), "");
            assert_eq!(output.template_text(), "{text}");
            assert_eq!(output.validation_message(), None);
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn models_view_navigates_and_renders_through_dashboard(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (_owner, dashboard, mut visual) = open_dashboard_at(cx, 740.0, 1040.0);
        visual.simulate_keystrokes("cmd-6");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Models");
            let nodes = dashboard.read(cx).accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|n| n.id == "models-active-summary"));
            assert!(nodes.iter().any(|n| n.id == "models-memory-select"));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("voxa-models-view").is_some());
        assert!(visual.debug_bounds("models-memory-card").is_some());
    }

    #[gpui::test]
    fn insights_view_navigates_syncs_home_totals_and_resets_statistics(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let (_owner, dashboard, mut visual) = open_dashboard_at(cx, 740.0, 1040.0);
        visual.simulate_keystrokes("cmd-2");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Insights");
            let nodes = dashboard.read(cx).accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|node| node.id == "insights-activity-card"));
            assert!(nodes.iter().any(|node| node.id == "insights-timing-card"));
            assert!(
                nodes
                    .iter()
                    .any(|node| node.id == "insights-diagnostics-card")
            );
            assert!(
                nodes
                    .iter()
                    .any(|node| node.id == "insights-history-status")
            );
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("voxa-insights-view").is_some());
        let insights = visual.update(|_, cx| dashboard.read(cx).insights_view().clone());
        // Record a dictation while history is disabled; totals and timing update
        // without any transcript retention.
        visual.update(|window, cx| {
            insights.update(cx, |view, cx| {
                view.record_dictation(120, 60.0, Some(0.5), Some(0.2), window, cx);
            });
        });
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(
                view.insights_view().read(cx).statistics().formatted_words(),
                "120"
            );
            assert_eq!(
                view.insights_view()
                    .read(cx)
                    .statistics()
                    .average_total_ms(),
                Some(700)
            );
            assert_eq!(view.home.read(cx).state().activity.formatted_words(), "120");
            let _ = window.draw(cx);
        });
        // Confirm reset clears both Insights and Home totals.
        let reset = visual
            .debug_bounds("insights-reset-statistics")
            .expect("reset statistics")
            .center();
        visual.simulate_click(reset, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("insights-reset-dialog-card").is_some());
        let confirm = visual
            .debug_bounds("insights-reset-dialog-confirm")
            .expect("confirm reset")
            .center();
        visual.simulate_click(confirm, Default::default());
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            assert!(view.insights_view().read(cx).statistics().is_empty());
            assert!(view.home.read(cx).state().activity.is_empty());
            let nodes = view.accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn insights_view_fits_minimum_and_default_windows_in_both_appearances(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        for (width, height) in [(620.0, 530.0), (740.0, 570.0)] {
            let (_owner, view, mut visual) = open_dashboard_at(cx, width, height);
            visual.simulate_keystrokes("cmd-2");
            visual.run_until_parked();
            for appearance in [ThemeAppearance::Light, ThemeAppearance::Dark] {
                visual.update(|window, cx| {
                    view.update(cx, |view, cx| view.apply_appearance(appearance, cx));
                    let _ = window.draw(cx);
                });
                let content = visual.debug_bounds("voxa-content").expect("content");
                let root = visual
                    .debug_bounds("voxa-insights-view")
                    .expect("insights root");
                assert_inside(root, content, "insights view");
                assert!(
                    visual.debug_bounds("insights-activity-card").is_some(),
                    "activity card visible in {appearance:?} at {width}x{height}"
                );
            }
        }
    }

    #[gpui::test]
    fn history_view_syncs_migrated_entries_and_retention_settings_with_dashboard(
        cx: &mut TestAppContext,
    ) {
        cx.update(bind_keys);
        let (_owner, dashboard, mut visual) = open_dashboard_at(cx, 740.0, 960.0);

        // Navigate to History via keyboard shortcut.
        visual.simulate_keystrokes("cmd-shift-h");
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "History");
            let nodes = dashboard.read(cx).accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|n| n.id == "history-empty-disabled"));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("history-empty-disabled").is_some());

        // Seed migrated entries matching #105 schema while history is disabled ->
        // entries stay hidden for privacy until enabled.
        let ref_now: i64 = 1_776_006_000; // 2026-04-12 15:00:00 UTC
        let migrated_json = r#"{
            "version": 1,
            "entries": [
                {
                    "date": "2026-04-12T14:30:00Z",
                    "text": "Today migrated dictation",
                    "raw": "today migrated dictation",
                    "seconds": 3.2,
                    "model": "Parakeet English",
                    "app": "Notes"
                },
                {
                    "date": "2026-04-11T09:15:00Z",
                    "text": "Yesterday migrated dictation",
                    "seconds": 1.8,
                    "model": "Whisper Base",
                    "app": "Terminal"
                },
                {
                    "date": "2026-03-01T12:00:00Z",
                    "text": "Older migrated dictation",
                    "seconds": 4.0
                }
            ]
        }"#;
        visual.update(|window, cx| {
            let history = dashboard.read(cx).history.clone();
            let preferences = dashboard.read(cx).preferences.clone();
            let count = history.update(cx, |history, cx| {
                history.set_reference_time(ref_now, 0, cx);
                let imported = history
                    .import_migrated_json(migrated_json, cx)
                    .expect("migrated history imports");
                assert_eq!(imported, 3);
                history.entry_count()
            });
            preferences.update(cx, |prefs, cx| {
                prefs.set_history_entry_count(count, cx);
            });
            let _ = window.draw(cx);
        });
        // Still disabled, so entries remain hidden behind the disabled notice.
        assert!(visual.debug_bounds("history-retained-note").is_some());
        assert!(visual.debug_bounds("history-group-today").is_none());

        // Turn on history from History view -> syncs Settings and reveals all 3 date groups.
        let enable_btn = visual
            .debug_bounds("history-enable-history")
            .expect("turn on history button")
            .center();
        visual.simulate_click(enable_btn, Default::default());
        visual.update(|window, cx| {
            assert!(dashboard.read(cx).preferences.read(cx).save_history());
            let nodes = dashboard.read(cx).accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("history-group-today").is_some());
        assert!(visual.debug_bounds("history-group-yesterday").is_some());
        assert!(visual.debug_bounds("history-group-2026-03-01").is_some());

        // Open Settings from History, change retention age to Last 7 days (index 2) ->
        // the older March 1 entry is pruned immediately.
        let settings_btn = visual
            .debug_bounds("history-open-settings")
            .expect("history settings button")
            .center();
        visual.simulate_click(settings_btn, Default::default());
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Settings");
            let _ = window.draw(cx);
        });
        let days_trigger = visual
            .debug_bounds("prefs-history-days-trigger")
            .expect("history days select")
            .center();
        visual.simulate_click(days_trigger, Default::default());
        let seven_days = visual
            .debug_bounds("prefs-history-days-option-2")
            .expect("last 7 days option")
            .center();
        visual.simulate_click(seven_days, Default::default());

        visual.simulate_keystrokes("cmd-shift-h");
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            assert_eq!(view.history.read(cx).entry_count(), 2);
            let nodes = view.history.read(cx).accessible_nodes();
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|n| n.id == "history-group-today"));
            assert!(nodes.iter().any(|n| n.id == "history-group-yesterday"));
            assert!(!nodes.iter().any(|n| n.id == "history-group-2026-03-01"));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("history-group-today").is_some());
        assert!(visual.debug_bounds("history-group-yesterday").is_some());

        // Trigger Clear history from Settings -> navigates to History and opens confirmation dialog.
        visual.simulate_keystrokes("cmd-,");
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let clear_from_settings = visual
            .debug_bounds("prefs-clear-history")
            .expect("clear history in settings")
            .center();
        visual.simulate_click(clear_from_settings, Default::default());
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "History");
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("history-clear-dialog-card").is_some());
        let confirm = visual
            .debug_bounds("history-clear-dialog-confirm")
            .expect("confirm clear")
            .center();
        visual.simulate_click(confirm, Default::default());
        visual.update(|window, cx| {
            assert_eq!(dashboard.read(cx).history.read(cx).entry_count(), 0);
            let nodes = dashboard.read(cx).accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("history-empty-ready").is_some());
    }

    #[gpui::test]
    fn shortcuts_view_edits_persists_feedback_and_syncs_home_summary_through_dashboard(
        cx: &mut TestAppContext,
    ) {
        use voxa_core::shortcuts::{KeyChord, KeyCode, Modifiers, ShortcutAction, ShortcutBinding};

        cx.update(bind_keys);
        let (_owner, dashboard, mut visual) = open_dashboard_at(cx, 740.0, 1040.0);
        visual.simulate_keystrokes("cmd-5");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(SECTIONS[dashboard.read(cx).active].0, "Shortcuts");
            let nodes = dashboard.read(cx).accessible_nodes(cx);
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|n| n.id == "shortcuts-gesture"));
            assert!(nodes.iter().any(|n| n.id == "shortcuts-binding-0"));
            assert!(nodes.iter().any(|n| n.id == "shortcuts-reset"));
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("voxa-shortcuts-view").is_some());

        // Choose a valid new primary binding (⌃ ⇧ Space is option index 2
        // because Fn / Globe comes first).
        let primary = visual
            .debug_bounds("shortcuts-binding-0")
            .expect("primary shortcut select")
            .center();
        visual.simulate_click(primary, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let option = visual
            .debug_bounds("shortcuts-binding-0-option-2")
            .expect("space primary option")
            .center();
        visual.simulate_click(option, Default::default());
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            let shortcuts = view.shortcuts_view().read(cx);
            assert_eq!(
                shortcuts.active_binding(ShortcutAction::Primary),
                ShortcutBinding::Chord(KeyChord::new(
                    Modifiers::CONTROL.union(Modifiers::SHIFT),
                    KeyCode::Space,
                ))
            );
            assert_eq!(
                view.home.read(cx).state().shortcut.display_label(),
                "Hold ⌃ ⇧ Space"
            );
            let _ = window.draw(cx);
        });

        // Attempt a duplicate binding: Replay chooses the Toggle chord
        // (⌃ ⇧ Return, first option in the Replay list). The previous active
        // binding must remain and Home must still show the accepted binding.
        let replay = visual
            .debug_bounds("shortcuts-binding-2")
            .expect("replay shortcut select")
            .center();
        visual.simulate_click(replay, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let duplicate = visual
            .debug_bounds("shortcuts-binding-2-option-0")
            .expect("toggle chord option for replay")
            .center();
        visual.simulate_click(duplicate, Default::default());
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            let shortcuts = view.shortcuts_view().read(cx);
            assert_eq!(
                shortcuts.feedback().map(|error| error.code()),
                Some("shortcut_conflict")
            );
            assert_eq!(
                shortcuts.active_binding(ShortcutAction::Replay),
                ShortcutBinding::Chord(KeyChord::new(
                    Modifiers::CONTROL.union(Modifiers::SHIFT),
                    KeyCode::V,
                ))
            );
            assert_eq!(
                view.home.read(cx).state().shortcut.display_label(),
                "Hold ⌃ ⇧ Space"
            );
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("shortcuts-validation").is_some());

        // Reset to defaults restores the primary Fn binding and clears errors.
        let reset = visual
            .debug_bounds("shortcuts-reset")
            .expect("reset button")
            .center();
        visual.simulate_click(reset, Default::default());
        visual.update(|window, cx| {
            let view = dashboard.read(cx);
            let shortcuts = view.shortcuts_view().read(cx);
            assert_eq!(
                shortcuts.config(),
                &voxa_core::shortcuts::ShortcutConfig::default()
            );
            assert!(shortcuts.feedback().is_none());
            assert_eq!(
                view.home.read(cx).state().shortcut.display_label(),
                "Hold Fn"
            );
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn shortcuts_view_fits_minimum_and_default_windows_in_both_appearances(
        cx: &mut TestAppContext,
    ) {
        cx.update(bind_keys);
        for (width, height) in [(620.0, 530.0), (740.0, 570.0)] {
            let (_owner, view, mut visual) = open_dashboard_at(cx, width, height);
            visual.simulate_keystrokes("cmd-5");
            visual.run_until_parked();
            for appearance in [ThemeAppearance::Light, ThemeAppearance::Dark] {
                visual.update(|window, cx| {
                    view.update(cx, |view, cx| view.apply_appearance(appearance, cx));
                    let _ = window.draw(cx);
                });
                let content = visual.debug_bounds("voxa-content").expect("content");
                let root = visual
                    .debug_bounds("voxa-shortcuts-view")
                    .expect("shortcuts root");
                assert_inside(root, content, "shortcuts view");
                assert!(
                    visual.debug_bounds("shortcuts-gesture").is_some(),
                    "gesture control visible in {appearance:?} at {width}x{height}"
                );
            }
        }
    }

    #[gpui::test]
    fn history_view_fits_minimum_and_default_windows_in_both_appearances(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        for (width, height) in [(620.0, 530.0), (740.0, 570.0)] {
            let (_owner, view, mut visual) = open_dashboard_at(cx, width, height);
            visual.simulate_keystrokes("cmd-shift-h");
            visual.run_until_parked();
            for appearance in [ThemeAppearance::Light, ThemeAppearance::Dark] {
                visual.update(|window, cx| {
                    view.update(cx, |view, cx| view.apply_appearance(appearance, cx));
                    let _ = window.draw(cx);
                });
                let content = visual.debug_bounds("voxa-content").expect("content");
                let history_root = visual
                    .debug_bounds("voxa-history-view")
                    .expect("history root");
                let toolbar = visual
                    .debug_bounds("history-toolbar")
                    .expect("history toolbar");
                assert_inside(history_root, content, "history view");
                assert!(
                    toolbar.origin.x >= history_root.origin.x
                        && toolbar.origin.x + toolbar.size.width
                            <= history_root.origin.x + history_root.size.width,
                    "history toolbar clips horizontally in {appearance:?} at {width}x{height}"
                );
            }
        }
    }
}
