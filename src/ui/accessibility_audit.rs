//! Automated accessibility audit of the real desktop UI.
//!
//! Every workspace page and every dialog is rendered headlessly through the
//! same `eframe::App` entry points the desktop uses, with AccessKit enabled,
//! at 100% and 200% scale and in the high-contrast theme. The audit then
//! checks the emitted accessibility tree and keyboard focus traversal:
//!
//! - every interactive control (buttons, links, check boxes, radio buttons,
//!   text fields, combo boxes, sliders, spin buttons) has an accessible name,
//!   from its own label or an explicit labelled-by relation;
//! - Tab moves focus through every enabled control without trapping, and the
//!   primary action of each page is reachable by keyboard alone.
//!
//! This complements, and does not replace, the manual screen-reader passes
//! required by docs/release-readiness.md.

use crate::App;
use crate::ui::WorkspaceView;
use eframe::App as EframeApp;
use eframe::egui::{self, Context, Event, Key, Modifiers, Pos2, RawInput, Rect, accesskit};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

const SCREEN: egui::Vec2 = egui::Vec2::new(1_280.0, 900.0);

struct Harness {
    app: App,
    context: Context,
    frame: eframe::Frame,
    state_directory: std::path::PathBuf,
    screen: egui::Vec2,
}

impl Harness {
    fn new(scale: f32, high_contrast: bool) -> Self {
        let state_directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("mailswiftsync-a11y-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&state_directory).unwrap();
        crate::credentials::restrict_directory_permissions(&state_directory).unwrap();
        let mut app = App::from_state_path(Some(&state_directory.join("state.db")));
        app.ui_scale = scale;
        if high_contrast {
            app.theme = crate::ui::ThemeKind::HighContrast;
        }
        let context = crate::ui::styled_test_context();
        context.enable_accesskit();
        Self {
            app,
            context,
            frame: eframe::Frame::_new_kittest(),
            state_directory,
            screen: SCREEN,
        }
    }

    /// Close MailSwiftSync but keep its workspace, as quitting does. The
    /// application (and its instance lock) is dropped before this returns.
    fn close_keeping_state(mut self) -> std::path::PathBuf {
        // An empty path makes Drop's cleanup a harmless no-op.
        std::mem::take(&mut self.state_directory)
    }

    /// Start MailSwiftSync again on an existing workspace, as after a
    /// restart: a new application over the same state directory.
    fn reopen(state_directory: std::path::PathBuf) -> Self {
        let app = App::from_state_path(Some(&state_directory.join("state.db")));
        let context = crate::ui::styled_test_context();
        context.enable_accesskit();
        Self {
            app,
            context,
            frame: eframe::Frame::_new_kittest(),
            state_directory,
            screen: SCREEN,
        }
    }

    fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        let app = &mut self.app;
        let frame = &mut self.frame;
        self.context.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.screen)),
                events,
                ..Default::default()
            },
            |ui| {
                EframeApp::logic(app, ui.ctx(), frame);
                EframeApp::ui(app, ui, frame);
            },
        )
    }

    /// Render until layout settles and return the full accessibility tree.
    fn tree(&mut self) -> HashMap<accesskit::NodeId, accesskit::Node> {
        self.tree_and_focus().0
    }

    fn tree_and_focus(
        &mut self,
    ) -> (
        HashMap<accesskit::NodeId, accesskit::Node>,
        Option<accesskit::NodeId>,
    ) {
        let mut nodes = HashMap::new();
        let mut focus = None;
        for _ in 0..4 {
            if let Some(update) = self.frame(Vec::new()).platform_output.accesskit_update {
                nodes = update.nodes.into_iter().collect();
                focus = Some(update.focus);
            }
        }
        (nodes, focus)
    }

    /// Press the button whose accessible name is exactly `label`, the way a
    /// screen reader does, then run one more frame so the click is handled.
    fn click(&mut self, label: &str) {
        let nodes = self.tree();
        let target = nodes
            .iter()
            .find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(label))
            .map(|(id, _)| *id)
            .unwrap_or_else(|| {
                let buttons = nodes
                    .values()
                    .filter(|node| node.role() == accesskit::Role::Button)
                    .filter_map(|node| node.label())
                    .collect::<Vec<_>>();
                panic!(
                    "accessible button was not found ({} buttons available)",
                    buttons.len()
                )
            });
        self.frame(vec![Event::AccessKitActionRequest(
            accesskit::ActionRequest {
                action: accesskit::Action::Click,
                target_tree: accesskit::TreeId::ROOT,
                target_node: target,
                data: None,
            },
        )]);
        self.frame(Vec::new());
    }

    /// Focus an exposed text control and enter text through the same text
    /// input event delivered by a keyboard.
    fn type_into_input(&mut self, label: &str, value: &str, source: bool) {
        let nodes = self.tree();
        let mut target = nodes
            .iter()
            .filter(|(id, node)| {
                matches!(
                    node.role(),
                    accesskit::Role::TextInput
                        | accesskit::Role::PasswordInput
                        | accesskit::Role::SearchInput
                ) && (label_of(&nodes, **id) == label
                    || (label == "Password" && node.role() == accesskit::Role::PasswordInput)
                    || node
                        .placeholder()
                        .is_some_and(|placeholder| placeholder == label))
            })
            .collect::<Vec<_>>();
        target.sort_by(|(_, left), (_, right)| {
            let left = left.bounds().map(|bounds| bounds.x0).unwrap_or_default();
            let right = right.bounds().map(|bounds| bounds.x0).unwrap_or_default();
            left.total_cmp(&right)
        });
        let selected = if source {
            target.first()
        } else {
            target.last()
        };
        let Some((id, _)) = selected else {
            let available = nodes
                .values()
                .filter(|node| {
                    matches!(
                        node.role(),
                        accesskit::Role::TextInput
                            | accesskit::Role::PasswordInput
                            | accesskit::Role::SearchInput
                    )
                })
                .map(|node| (node.role(), node.label(), node.value(), node.placeholder()))
                .collect::<Vec<_>>();
            let mut visible = nodes
                .values()
                .filter_map(|node| node.label().or_else(|| node.value()))
                .map(|text| text.chars().take(80).collect::<String>())
                .collect::<Vec<_>>();
            visible.truncate(60);
            panic!(
                "no accessible text input named {label:?}; available: {available:?}; \
                 view: {:?}, profile available: {}, read-only workspace: {}, status ({:?}): {}; \
                 visible text: {visible:?}",
                self.app.active_view,
                self.app.profile_available,
                self.app.workspace_read_only,
                self.app.status.severity,
                self.app.status.text
            );
        };
        self.frame(vec![Event::AccessKitActionRequest(
            accesskit::ActionRequest {
                action: accesskit::Action::Focus,
                target_tree: accesskit::TreeId::ROOT,
                target_node: **id,
                data: None,
            },
        )]);
        self.frame(vec![
            Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                // Select all: egui reads the platform command key, not raw Ctrl.
                modifiers: Modifiers::COMMAND,
            },
            Event::Text(value.into()),
        ]);
        self.frame(Vec::new());
    }

    fn click_on_account(&mut self, label: &str, source: bool) {
        let nodes = self.tree();
        let mut buttons = nodes
            .iter()
            .filter(|(_, node)| {
                node.role() == accesskit::Role::Button && node.label() == Some(label)
            })
            .collect::<Vec<_>>();
        buttons.sort_by(|(_, left), (_, right)| {
            let left = left.bounds().map(|bounds| bounds.x0).unwrap_or_default();
            let right = right.bounds().map(|bounds| bounds.x0).unwrap_or_default();
            left.total_cmp(&right)
        });
        let selected = if source {
            buttons.first()
        } else {
            buttons.last()
        };
        let Some((id, _)) = selected else {
            panic!("no account control named {label:?}");
        };
        self.frame(vec![Event::AccessKitActionRequest(
            accesskit::ActionRequest {
                action: accesskit::Action::Click,
                target_tree: accesskit::TreeId::ROOT,
                target_node: **id,
                data: None,
            },
        )]);
        self.frame(Vec::new());
    }

    fn click_checkbox(&mut self, label: &str) {
        let nodes = self.tree();
        let target = nodes
            .iter()
            .find(|(_, node)| {
                node.role() == accesskit::Role::CheckBox && node.label() == Some(label)
            })
            .map(|(id, _)| *id)
            .unwrap_or_else(|| {
                let checkboxes = nodes
                    .values()
                    .filter(|node| node.role() == accesskit::Role::CheckBox)
                    .filter_map(|node| node.label())
                    .collect::<Vec<_>>();
                panic!("no checkbox named {label:?}; checkboxes: {checkboxes:?}")
            });
        self.frame(vec![Event::AccessKitActionRequest(
            accesskit::ActionRequest {
                action: accesskit::Action::Click,
                target_tree: accesskit::TreeId::ROOT,
                target_node: target,
                data: None,
            },
        )]);
        self.frame(Vec::new());
    }

    /// Run frames until `done` holds, as the app does while work is in flight.
    fn wait_until(&mut self, what: &str, limit: Duration, done: impl Fn(&App) -> bool) {
        let deadline = std::time::Instant::now() + limit;
        while !done(&self.app) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}; status: {}",
                self.app.status.text
            );
            self.frame(Vec::new());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Press Tab `count` times and record the focused node after each press.
    fn tab_order(&mut self, count: usize) -> Vec<Option<accesskit::NodeId>> {
        let tab = || Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        (0..count)
            .map(|_| {
                self.frame(vec![tab()])
                    .platform_output
                    .accesskit_update
                    .map(|update| update.focus)
            })
            .collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.state_directory);
    }
}

fn is_interactive(role: accesskit::Role) -> bool {
    use accesskit::Role;
    matches!(
        role,
        Role::Button
            | Role::DefaultButton
            | Role::Link
            | Role::CheckBox
            | Role::RadioButton
            | Role::Switch
            | Role::TextInput
            | Role::MultilineTextInput
            | Role::SearchInput
            | Role::PasswordInput
            | Role::ComboBox
            | Role::Slider
            | Role::SpinButton
            | Role::Tab
            | Role::MenuItem
    )
}

/// Interactive controls with no accessible name, as `role "value"` strings.
fn unnamed_controls(nodes: &HashMap<accesskit::NodeId, accesskit::Node>) -> Vec<String> {
    let has_text = |id: &accesskit::NodeId| {
        nodes.get(id).is_some_and(|node| {
            node.label().is_some_and(|label| !label.trim().is_empty())
                || node.value().is_some_and(|value| !value.trim().is_empty())
        })
    };
    let mut unnamed = nodes
        .values()
        .filter(|node| is_interactive(node.role()) && !node.is_hidden())
        .filter(|node| {
            let own = node.label().is_some_and(|label| !label.trim().is_empty());
            let related = node.labelled_by().iter().any(has_text);
            // A button whose visible text is a child label is named by it.
            let child = matches!(
                node.role(),
                accesskit::Role::Button | accesskit::Role::Link | accesskit::Role::MenuItem
            ) && node.children().iter().any(has_text);
            !(own || related || child)
        })
        .map(|node| {
            format!(
                "{:?} value={:?} placeholder={:?}",
                node.role(),
                node.value().unwrap_or_default(),
                node.placeholder().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>();
    unnamed.sort();
    unnamed
}

fn label_of(nodes: &HashMap<accesskit::NodeId, accesskit::Node>, id: accesskit::NodeId) -> String {
    let Some(node) = nodes.get(&id) else {
        return format!("<node {id:?} not in tree>");
    };
    node.label()
        .map(str::to_owned)
        .or_else(|| {
            node.labelled_by()
                .iter()
                .chain(node.children())
                .filter_map(|child| nodes.get(child))
                // A label widget carries its text as its value.
                .filter_map(|label| label.label().or_else(|| label.value()))
                .next()
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

type Setup = fn(&mut App);

fn scenes() -> Vec<(&'static str, Setup)> {
    fn view(app: &mut App, view: WorkspaceView) {
        app.active_view = view;
    }
    vec![
        ("overview first run", |app| {
            view(app, WorkspaceView::Overview)
        }),
        ("overview engine missing", |app| {
            app.engine_presence = crate::ui::engine::EnginePresence::Missing;
            view(app, WorkspaceView::Overview)
        }),
        ("plan engine unqualified", |app| {
            app.engine_presence =
                crate::ui::engine::EnginePresence::Unqualified("2.229".to_owned());
            view(app, WorkspaceView::Plan)
        }),
        ("overview batch", |app| {
            crate::ui::debug_scene::demo_data(app);
            view(app, WorkspaceView::Overview);
        }),
        ("plan generic", |app| {
            crate::ui::debug_scene::demo_data(app);
            view(app, WorkspaceView::Plan);
        }),
        ("plan google to microsoft with sign-in", |app| {
            crate::ui::debug_scene::providers_demo(app, true);
            view(app, WorkspaceView::Plan);
        }),
        ("mailboxes", |app| {
            crate::ui::debug_scene::demo_data(app);
            view(app, WorkspaceView::Mailboxes);
        }),
        ("activity running", |app| {
            crate::ui::debug_scene::telemetry_demo(app);
            view(app, WorkspaceView::Activity);
        }),
        ("verification", |app| {
            crate::ui::debug_scene::demo_data(app);
            view(app, WorkspaceView::Verification);
        }),
        ("recovery", |app| {
            crate::ui::debug_scene::demo_data(app);
            view(app, WorkspaceView::Recovery);
        }),
        ("held project", |app| {
            crate::ui::debug_scene::held_demo(app);
            view(app, WorkspaceView::Activity);
        }),
        ("hold dialog", |app| {
            crate::ui::debug_scene::demo_data(app);
            view(app, WorkspaceView::Activity);
            app.hold_draft = Some(String::new());
        }),
        ("settings dialog", |app| app.settings_open = true),
        ("projects dialog", |app| app.projects_open = true),
        ("credentials dialog", |app| app.keyring_open = true),
        ("engine dialog", |app| app.engine_open = true),
        ("advanced dialog", |app| app.advanced_open = true),
        ("command preview", |app| {
            crate::ui::debug_scene::demo_data(app);
            app.preview = true;
        }),
        ("clear queue confirmation", |app| {
            crate::ui::debug_scene::demo_data(app);
            app.bulk_clear_confirm_open = true;
        }),
        ("live migration confirmation", |app| {
            crate::ui::debug_scene::demo_data(app);
            app.live_confirm_open = true;
        }),
        ("stop confirmation", |app| {
            // The stop confirmation exists only while a run is active.
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            std::mem::forget(sender);
            app.receiver = Some(receiver);
            app.stop_confirm_open = true;
        }),
        ("credential delete confirmation", |app| {
            app.form.profile.source_credential_id = "source-entry".into();
            app.credential_delete_confirmation =
                Some(crate::ui::app_state::CredentialDeleteTarget::Password { source: true });
        }),
    ]
}

fn audit(scale: f32, high_contrast: bool) -> Vec<String> {
    let mut failures = Vec::new();
    for (name, setup) in scenes() {
        let mut harness = Harness::new(scale, high_contrast);
        setup(&mut harness.app);
        let nodes = harness.tree();
        assert!(!nodes.is_empty(), "{name}: no accessibility tree emitted");
        for control in unnamed_controls(&nodes) {
            failures.push(format!("[{name} @ {scale}x] unnamed {control}"));
        }
    }
    failures
}

#[test]
fn every_interactive_control_has_an_accessible_name() {
    let failures = audit(1.0, false);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn empty_workspace_overview_keeps_the_first_action_and_hides_empty_status_cards() {
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Overview;
    let nodes = harness.tree();
    let text = nodes
        .values()
        .filter_map(|node| node.label().or_else(|| node.value()))
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        text.contains("Configure first mailbox"),
        "first-run overview must expose its primary action:\n{text}"
    );
    assert!(
        text.contains("Read the step-by-step guide"),
        "first-run overview must link the beginner guide:\n{text}"
    );
    for empty_state in ["No project yet", "None configured", "Not available"] {
        assert!(
            !text.contains(empty_state),
            "empty workspace should not show redundant status {empty_state:?}:\n{text}"
        );
    }
}

#[test]
fn empty_workspace_overview_still_offers_the_process_review_gate() {
    // The gate is restored from the ledger at startup even when no project is
    // open. Every start is refused until it is cleared, so the simplified
    // first-run Overview must still show the only control that clears it.
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Overview;
    harness.app.process_review_required = true;
    let text = harness
        .tree()
        .values()
        .filter_map(|node| node.label().or_else(|| node.value()))
        .collect::<Vec<_>>()
        .join("\n");

    assert!(text.contains("Configure first mailbox"), "{text}");
    assert!(
        text.contains("I confirmed no unverified migration process remains"),
        "first-run overview must keep the process review control:\n{text}"
    );
}

#[test]
fn controls_stay_named_at_double_scale_in_high_contrast() {
    let failures = audit(2.0, true);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Tab reaches each page's primary action, never sticks on one control, and
/// in a confirmation dialog stays inside the modal.
#[test]
fn keyboard_tab_order_reaches_primary_actions_without_traps() {
    let cases: [(&str, Setup, &str); 4] = [
        (
            "overview first run",
            |app| app.active_view = WorkspaceView::Overview,
            "Configure first mailbox",
        ),
        (
            "plan",
            |app| {
                crate::ui::debug_scene::demo_data(app);
                app.active_view = WorkspaceView::Plan;
            },
            "Assess configuration",
        ),
        (
            "mailboxes",
            |app| {
                crate::ui::debug_scene::demo_data(app);
                app.active_view = WorkspaceView::Mailboxes;
            },
            "Select visible",
        ),
        (
            "engine dialog",
            |app| app.engine_open = true,
            "Continue to migration plan",
        ),
    ];
    for (name, setup, primary) in cases {
        let mut harness = Harness::new(1.0, false);
        setup(&mut harness.app);
        let nodes = harness.tree();
        let order = harness.tab_order(400);
        let focused = order.iter().flatten().copied().collect::<Vec<_>>();
        assert!(!focused.is_empty(), "{name}: Tab never moved focus");
        let distinct = focused.iter().collect::<BTreeSet<_>>();
        assert!(
            distinct.len() > 3,
            "{name}: Tab is trapped on {} control(s)",
            distinct.len()
        );
        let labels = focused
            .iter()
            .map(|id| label_of(&nodes, *id))
            .collect::<Vec<_>>();
        assert!(
            labels.iter().any(|label| label.contains(primary)),
            "{name}: Tab never reached \"{primary}\"; reached {:?}",
            labels.iter().collect::<BTreeSet<_>>()
        );
    }
}

/// Focus on the root window node means "no widget focused" in AccessKit.
fn widget_focus(
    nodes: &HashMap<accesskit::NodeId, accesskit::Node>,
    focus: Option<accesskit::NodeId>,
) -> Option<accesskit::NodeId> {
    focus.filter(|id| {
        nodes
            .get(id)
            .is_some_and(|node| node.role() != accesskit::Role::Window)
    })
}

/// Safety confirmations are announced as named modal dialogs, open with
/// focus on the safe choice, and keep Tab inside the modal so keyboard users
/// cannot act on the page behind it.
#[test]
fn confirmation_dialogs_are_named_start_safe_and_keep_focus_inside() {
    let cases: [(&str, Setup, &str, &[&str]); 4] = [
        (
            "stop confirmation",
            |app| {
                // The stop confirmation exists only while a run is active.
                let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                std::mem::forget(sender);
                app.receiver = Some(receiver);
                app.stop_confirm_open = true;
            },
            "Keep running",
            &["Keep running", "Stop migration"],
        ),
        (
            "clear queue confirmation",
            |app| {
                crate::ui::debug_scene::demo_data(app);
                app.bulk_clear_confirm_open = true;
            },
            "Keep queue",
            &["Keep queue", "Clear"],
        ),
        (
            "credential delete confirmation",
            |app| {
                app.form.profile.source_credential_id = "source-entry".into();
                app.credential_delete_confirmation =
                    Some(crate::ui::app_state::CredentialDeleteTarget::Password { source: true });
            },
            "Cancel",
            &["Cancel", "Delete"],
        ),
        (
            "live migration confirmation",
            |app| {
                crate::ui::debug_scene::demo_data(app);
                app.live_confirm_open = true;
            },
            "Cancel",
            &["Cancel", "Start", "I understand", "confirm"],
        ),
    ];
    for (name, setup, safe_choice, modal_words) in cases {
        let mut harness = Harness::new(1.0, false);
        setup(&mut harness.app);
        let (nodes, focus) = harness.tree_and_focus();
        let dialog = nodes
            .values()
            .find(|node| node.role() == accesskit::Role::Dialog && node.is_modal());
        let dialog_name = dialog
            .and_then(|node| node.labelled_by().first())
            .and_then(|id| nodes.get(id))
            .and_then(|node| node.label().or_else(|| node.value()))
            .unwrap_or_default();
        assert!(
            !dialog_name.trim().is_empty(),
            "{name}: no named modal dialog in the accessibility tree"
        );
        let initial = widget_focus(&nodes, focus)
            .map(|id| label_of(&nodes, id))
            .unwrap_or_default();
        assert!(
            initial.contains(safe_choice),
            "{name}: opened with focus on {initial:?}, not the safe choice {safe_choice:?}"
        );
        let focused = harness
            .tab_order(12)
            .into_iter()
            .filter_map(|focus| widget_focus(&nodes, focus))
            .map(|id| label_of(&nodes, id))
            .collect::<Vec<_>>();
        assert!(!focused.is_empty(), "{name}: Tab never focused a control");
        for label in &focused {
            assert!(
                modal_words.iter().any(|word| label.contains(word)),
                "{name}: Tab left the modal and focused {label:?} (sequence {focused:?})"
            );
        }
    }
}

#[test]
fn plan_page_exposes_provider_qualification_before_execution_controls() {
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Plan;
    harness.app.source_provider = crate::provider::ProviderPreset::CpanelDovecot;
    harness.app.destination_provider = crate::provider::ProviderPreset::CpanelDovecot;

    let nodes = harness.tree();
    let text = nodes
        .values()
        .filter_map(|node| node.label().or_else(|| node.value()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Provider path: cPanel/Dovecot → cPanel/Dovecot — NOT PRODUCTION-QUALIFIED"),
        "Plan page must expose the selected provider-pair qualification state:\n{text}"
    );
    assert!(
        text.contains("This route has not completed the live provider qualification suite."),
        "Plan page must distinguish provider qualification from generic support:\n{text}"
    );
}

#[test]
fn first_mailbox_setup_focuses_the_source_user_field() {
    let mut harness = Harness::new(1.0, false);
    harness.screen = egui::vec2(900.0, 640.0);
    harness.app.open_first_mailbox_setup();
    assert_eq!(harness.app.active_view, WorkspaceView::Plan);

    let (nodes, focus) = harness.tree_and_focus();
    let focused = focus.and_then(|id| nodes.get(&id));
    assert!(
        focused.is_some_and(|node| node.role() == accesskit::Role::TextInput),
        "first-run navigation should focus a text field; focused node: {:?}",
        focused.map(|node| (node.role(), node.label(), node.value()))
    );
    assert!(
        focused
            .and_then(accesskit::Node::bounds)
            .is_some_and(|bounds| { bounds.y0 >= 0.0 && bounds.y1 <= f64::from(harness.screen.y) }),
        "focused source field should be visible without scrolling; bounds: {:?}",
        focused.and_then(accesskit::Node::bounds)
    );
    assert!(!harness.app.focus_source_user_after_navigation);
}

#[test]
fn first_account_provider_discovery_uses_the_real_setup_controls() {
    let mut harness = Harness::new(1.0, false);
    let configure = harness
        .app
        .language
        .message("ui.configure-first-mailbox")
        .to_owned();
    harness.click(&configure);
    assert_eq!(harness.app.active_view, WorkspaceView::Plan);

    harness.type_into_input(
        "Email address or user name",
        "first-run-test@gmail.com",
        true,
    );
    let suggest = harness
        .app
        .language
        .message("ui.suggest-provider-settings")
        .replace(
            "{}",
            harness
                .app
                .language
                .text(crate::ProviderPreset::GoogleWorkspace.display_name()),
        );
    harness.click(&suggest);

    assert_eq!(
        harness.app.effective_provider(true),
        crate::ProviderPreset::GoogleWorkspace
    );
    assert_eq!(harness.app.form.profile.source_host, "imap.gmail.com");
    assert_eq!(
        harness.app.form.profile.source_user,
        "first-run-test@gmail.com"
    );
    assert_eq!(harness.app.form.profile.source_auth, "password");
    harness.type_into_input("Password", "first-run-app-password", true);
    assert_eq!(
        harness.app.form.source_password.as_str(),
        "first-run-app-password"
    );
}

#[test]
fn autoconfig_username_suggestion_is_accessible_after_server_discovery() {
    let mut harness = Harness::new(1.0, false);
    let configure = harness
        .app
        .language
        .message("ui.configure-first-mailbox")
        .to_owned();
    harness.click(&configure);
    harness.type_into_input("Email address or user name", "alice@example.org", true);
    // Complete the same request/result path as asynchronous discovery. It
    // fills the server before the username suggestion is rendered.
    let request = harness
        .app
        .autoconfig_identity(true, "example.org", "username-ui-test");
    harness.app.autoconfig_requests[0] = Some(request);
    harness.app.complete_autoconfig_lookup(
        "username-ui-test",
        true,
        "example.org",
        Ok(crate::mail_autoconfig::DiscoveredImap {
            host: "mail.example.org".into(),
            port: "993".into(),
            tls: "imaps",
            auth: "password",
            username: Some("alice".into()),
            unsupported_auth: Vec::new(),
        }),
    );
    assert_eq!(harness.app.form.profile.source_host, "mail.example.org");
    harness.type_into_input("Password", "example-password", true);
    harness.frame(Vec::new());

    let use_username = harness
        .app
        .language
        .message("ui.use-suggested-username")
        .to_owned();
    assert!(harness.tree().values().any(|node| {
        node.role() == accesskit::Role::Button && node.label() == Some(use_username.as_str())
    }));
    harness.click(&use_username);
    // A password was typed, so the new user name is shown for review first:
    // nothing changes and nothing is forgotten until the person confirms.
    assert_eq!(harness.app.form.profile.source_user, "alice@example.org");
    assert_eq!(
        harness.app.form.source_password.as_str(),
        "example-password"
    );
    let use_change = harness
        .app
        .language
        .message("ui.endpoint-review-use")
        .to_owned();
    harness.click(&use_change);
    assert_eq!(harness.app.form.profile.source_user, "alice");
    assert!(
        harness.app.form.source_password.is_empty(),
        "a password is never reused for a changed account"
    );
}

#[test]
fn editing_the_focused_source_address_clears_only_its_sign_in() {
    let mut harness = Harness::new(1.0, false);
    harness.app.open_first_mailbox_setup();
    harness.app.form.profile.source_user = "first@example.test".into();
    harness.app.form.source_password = ["source", "secret"].join("-").into();
    harness.app.form.profile.source_credential_id = "saved-source".into();
    harness.app.form.destination_password = ["destination", "secret"].join("-").into();
    harness.tree_and_focus();
    harness.frame(vec![Event::Text("x".into())]);
    assert_ne!(harness.app.form.profile.source_user, "first@example.test");
    assert!(harness.app.form.source_password.is_empty());
    assert!(harness.app.form.profile.source_credential_id.is_empty());
    assert_eq!(
        harness.app.form.destination_password.as_str(),
        "destination-secret"
    );
}

/// Two accounts on one server need the identity review before a live copy.
/// The live start then waits for the keyring load; stand in for that worker
/// with a channel the test answers.
fn confirm_identity_reviewed_live_start(
    harness: &mut Harness,
) -> std::sync::mpsc::Sender<Result<crate::Form, String>> {
    harness.app.form.dry_run = false;
    harness.app.form.profile.source_host = "imap.example.test".into();
    harness.app.form.profile.source_user = "first@example.test".into();
    harness.app.form.profile.source_credential_id = "saved-source".into();
    harness.app.form.profile.destination_host = "imap.example.test".into();
    harness.app.form.profile.destination_user = "second@example.test".into();
    let (keyring, receiver) = std::sync::mpsc::channel();
    harness.app.start_credentials_receiver = Some(receiver);
    harness.app.start_credentials_plan = Some(harness.app.start_credentials_plan_marker());
    harness.app.live_confirm_open = true;
    let identity_ack = harness
        .app
        .language
        .message("ui.mailbox-identity-confirm-different")
        .to_owned();
    harness.click_checkbox(&identity_ack);
    let confirm = harness
        .app
        .language
        .message("ui.i-understand-start-migration")
        .to_owned();
    harness.click(&confirm);
    assert!(!harness.app.live_confirm_open);
    assert!(!harness.app.running());
    assert!(
        harness.app.live_confirmed && harness.app.mailbox_identity_acknowledged,
        "the start waits for the keyring with the confirmation kept: {}",
        harness.app.status.text
    );
    keyring
}

#[test]
fn a_ticked_identity_review_survives_until_the_confirmed_start_resumes() {
    let mut harness = Harness::new(1.0, false);
    let keyring = confirm_identity_reviewed_live_start(&mut harness);
    // The keyring answers after the dialog closed; start() runs again.
    keyring.send(Ok(harness.app.form.clone())).unwrap();
    harness.frame(Vec::new());
    assert!(harness.app.start_credentials_receiver.is_none());
    assert!(
        !harness.app.status.text.contains("same-mailbox identity"),
        "the person already reviewed the identity: {}",
        harness.app.status.text
    );
    // This start stops later (there is no password), and that attempt's
    // confirmation is forgotten with it: the next Start asks again.
    assert!(!harness.app.running());
    assert!(!harness.app.live_confirmed);
    assert!(!harness.app.mailbox_identity_acknowledged);
    harness.app.start();
    assert!(harness.app.live_confirm_open, "{}", harness.app.status.text);

    // Cancelling the dialog forgets the answer too.
    let identity_ack = harness
        .app
        .language
        .message("ui.mailbox-identity-confirm-different")
        .to_owned();
    harness.click_checkbox(&identity_ack);
    assert!(harness.app.mailbox_identity_acknowledged);
    let cancel = harness.app.language.message("ui.cancel").to_owned();
    harness.click(&cancel);
    assert!(!harness.app.live_confirm_open);
    assert!(!harness.app.mailbox_identity_acknowledged);
}

#[test]
fn a_live_start_that_fails_to_load_credentials_asks_for_confirmation_again() {
    let mut harness = Harness::new(1.0, false);
    let keyring = confirm_identity_reviewed_live_start(&mut harness);
    keyring.send(Err("keyring locked".into())).unwrap();
    harness.frame(Vec::new());
    assert_eq!(harness.app.status.text, "keyring locked");
    assert!(!harness.app.live_confirmed);
    assert!(harness.app.live_confirmation_plan.is_none());
    assert!(!harness.app.mailbox_identity_acknowledged);
    harness.app.start();
    assert!(harness.app.live_confirm_open, "{}", harness.app.status.text);
}

#[test]
fn live_migration_confirmation_exposes_provider_qualification_boundary() {
    let mut harness = Harness::new(1.0, false);
    harness.app.source_provider = crate::provider::ProviderPreset::CpanelDovecot;
    harness.app.destination_provider = crate::provider::ProviderPreset::CpanelDovecot;
    harness.app.live_confirm_open = true;

    let nodes = harness.tree();
    let text = nodes
        .values()
        .filter_map(|node| node.label().or_else(|| node.value()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Provider path: cPanel/Dovecot → cPanel/Dovecot — NOT PRODUCTION-QUALIFIED"),
        "live confirmation must expose the provider-pair qualification state:\n{text}"
    );
    assert!(
        text.contains("This route has not completed the live provider qualification suite."),
        "live confirmation must explain that generic support is not qualification:\n{text}"
    );
}

#[test]
fn failed_preflight_remediation_opens_the_plan_from_the_keyboard() {
    let mut harness = Harness::new(1.0, false);
    harness.app.preflight = vec![(
        "Destination endpoint".into(),
        "Missing destination server".into(),
        crate::controller::PreflightCheckStatus::Blocked,
    )];
    harness.app.active_view = WorkspaceView::Overview;
    let nodes = harness.tree();
    let action_id = nodes
        .iter()
        .find(|(_, node)| {
            node.role() == accesskit::Role::Button
                && node.label().is_some_and(|label| label == "Fix in Plan")
        })
        .map(|(id, _)| *id)
        .expect("failed preflight should expose a named Plan remediation button");
    let tab = || Event::Key {
        key: Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    let mut focused_action = false;
    for _ in 0..128 {
        let focus = harness
            .frame(vec![tab()])
            .platform_output
            .accesskit_update
            .map(|update| update.focus);
        if focus == Some(action_id) {
            focused_action = true;
            break;
        }
    }
    assert!(focused_action, "Fix in Plan should be keyboard reachable");
    harness.frame(vec![Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    assert!(matches!(harness.app.active_view, WorkspaceView::Plan));
}

#[test]
fn recovery_read_failure_never_reports_nothing_to_recover() {
    let mut harness = Harness::new(1.0, false);
    crate::ui::debug_scene::demo_data(&mut harness.app);
    harness.app.active_view = WorkspaceView::Recovery;
    let connection = rusqlite::Connection::open(harness.state_directory.join("state.db")).unwrap();
    connection
        .execute_batch("ALTER TABLE mailbox_jobs RENAME TO unavailable_mailbox_jobs")
        .unwrap();
    let nodes = harness.tree();
    let labels = nodes
        .values()
        .filter_map(|node| node.label().or_else(|| node.value()))
        .collect::<Vec<_>>();
    assert!(
        labels
            .iter()
            .any(|label| label.contains("Could not read recovery state"))
    );
    assert!(labels.iter().any(|label| label.contains("Retry loading")));
    assert!(
        !labels
            .iter()
            .any(|label| label.contains(harness.app.language.message("ui.recovery-nothing")))
    );
}

#[test]
fn verification_summary_keeps_verified_total_and_review_counts_distinct() {
    let mut harness = Harness::new(1.0, false);
    crate::ui::debug_scene::demo_data(&mut harness.app);
    harness.app.active_view = WorkspaceView::Verification;
    let nodes = harness.tree();
    assert!(nodes.values().any(|node| {
        node.label()
            .or_else(|| node.value())
            .is_some_and(|label| label.contains("2 of 12 mailboxes verified · 2 require review"))
    }));
}

#[test]
fn live_batch_confirmation_shows_cutover_readiness() {
    let mut harness = Harness::new(1.0, false);
    crate::ui::debug_scene::demo_data(&mut harness.app);
    harness.app.select_all_bulk_rows();
    harness.app.bulk_mode = crate::controller::BatchExecutionMode::Live;
    harness.app.bulk_live_confirm_open = true;
    let nodes = harness.tree();
    let text = nodes
        .values()
        .filter_map(|node| node.label().or_else(|| node.value()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Outstanding in this queue:"),
        "the confirmation does not report outstanding queue review:\n{text}"
    );
    assert!(
        text.contains("does not establish projected or account-wide capacity"),
        "the confirmation does not state the capacity boundary:\n{text}"
    );
}

#[test]
fn typing_into_a_field_replaces_what_it_held() {
    // The live tests retype a refused password; appending would send the
    // old and new text together.
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Plan;
    harness.app.source_provider = crate::provider::ProviderPreset::GenericImap;
    harness.app.destination_provider = crate::provider::ProviderPreset::GenericImap;
    harness.type_into_input("Server", "first.example.org", true);
    harness.type_into_input("Server", "second.example.org", true);
    assert_eq!(harness.app.form.profile.source_host, "second.example.org");
}

#[test]
fn account_address_offers_server_settings_while_the_server_is_empty() {
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Plan;
    harness.app.source_provider = crate::provider::ProviderPreset::GenericImap;
    harness.app.destination_provider = crate::provider::ProviderPreset::GenericImap;
    harness.app.form.profile.source_host.clear();
    harness.app.form.profile.source_user = "ana@gmail.com".into();
    harness.app.form.profile.destination_host.clear();
    harness.app.form.profile.destination_user = "ops@example.org".into();

    let text = |harness: &mut Harness| {
        harness
            .tree()
            .values()
            .filter_map(|node| node.label().or_else(|| node.value()))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let shown = text(&mut harness);
    assert!(
        shown.contains("Use Gmail / Google Workspace settings"),
        "{shown}"
    );
    assert!(
        shown.contains("Try the usual server name imap.example.org"),
        "{shown}"
    );
    // A derived server name is labelled as a guess, not published settings.
    assert!(
        shown.contains("This server name is a guess from the address"),
        "{shown}"
    );
    // Custom domains also get the opt-in lookup; known providers do not.
    assert!(
        shown.contains("Look up settings for example.org"),
        "{shown}"
    );
    assert!(!shown.contains("Look up settings for gmail.com"), "{shown}");

    // A filled-in server wins: the hint never second-guesses it.
    harness.app.form.profile.destination_host = "mail.example.org".into();
    let shown = text(&mut harness);
    assert!(
        !shown.contains("Try the usual server name imap.example.org"),
        "{shown}"
    );
}

#[test]
fn provider_change_review_shows_every_current_and_proposed_connection_setting() {
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Plan;
    harness.app.form.profile.source_host = "mail.old.example.org".into();
    harness.app.form.profile.source_port = "143".into();
    harness.app.form.profile.source_tls = "starttls".into();
    harness.app.form.profile.source_auth = "password".into();
    harness.app.form.profile.source_user = "person@gmail.com".into();
    harness.app.form.source_password = format!("fixture-{}", uuid::Uuid::new_v4()).into();
    harness.app.request_endpoint_change(
        true,
        crate::ui::app_state::EndpointChange::Preset {
            preset: crate::ProviderPreset::GoogleWorkspace,
            auth: None,
        },
    );

    let shown = harness
        .tree()
        .values()
        .filter_map(|node| node.label().or_else(|| node.value()))
        .collect::<Vec<_>>()
        .join("\n");
    for (name, value) in [
        ("current server", "mail.old.example.org"),
        ("proposed server", "imap.gmail.com"),
        ("current port", "143"),
        ("proposed port", "993"),
        ("current encryption", "starttls"),
        ("proposed encryption", "imaps"),
        ("current authentication", "password"),
        ("proposed authentication", "oauth2"),
        ("username", "person@gmail.com"),
    ] {
        assert!(
            shown.contains(value),
            "missing {name} ({value}) in:\n{shown}"
        );
    }
    for key in [
        "ui.endpoint-review-current",
        "ui.endpoint-review-proposed",
        "ui.endpoint-review-server",
        "ui.endpoint-review-port",
        "ui.endpoint-review-encryption",
        "ui.endpoint-review-auth",
        "ui.endpoint-review-user",
        "ui.endpoint-review-sign-in-again",
    ] {
        let label = harness.app.language.message(key);
        assert!(
            shown.contains(label),
            "missing review label {label:?}:\n{shown}"
        );
    }
}

#[test]
fn the_support_summary_helps_without_identifying_the_accounts() {
    let mut harness = Harness::new(1.0, false);
    let app = &mut harness.app;
    app.form.profile.source_host = "imap.private-source.example".into();
    app.form.profile.source_user = "ana@private-source.example".into();
    app.form.profile.destination_host = "imap.private-destination.example".into();
    app.form.source_password = "correct horse battery staple".to_owned().into();
    app.engine_presence = crate::ui::engine::EnginePresence::Unqualified("2.229".into());

    let summary = app.support_summary();
    assert!(summary.contains(env!("CARGO_PKG_VERSION")), "{summary}");
    assert!(summary.contains(std::env::consts::OS), "{summary}");
    assert!(
        summary.contains("imapsync 2.229, not the qualified version"),
        "{summary}"
    );
    assert!(
        summary.contains("Next plan step: assess configuration"),
        "{summary}"
    );
    for private in ["private-source", "private-destination", "ana@", "battery"] {
        assert!(!summary.contains(private), "{private} leaked:\n{summary}");
    }
}

#[test]
fn google_accounts_can_switch_between_oauth_and_an_app_password() {
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Plan;
    harness.app.source_provider = crate::provider::ProviderPreset::GoogleWorkspace;
    harness
        .app
        .apply_provider_preset(true, crate::provider::ProviderPreset::GoogleWorkspace);
    harness.app.form.profile.source_user = "ana@gmail.com".into();
    harness
        .app
        .form
        .profile
        .source_oauth_refresh_credential_id
        .clear();
    let text = |harness: &mut Harness| {
        harness
            .tree()
            .values()
            .filter_map(|node| node.label().or_else(|| node.value()))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let before_switch = text(&mut harness);
    assert!(
        before_switch.contains("Use a Google app password instead"),
        "{before_switch}"
    );
    assert!(
        !before_switch.contains("Create a Google app password"),
        "{before_switch}"
    );

    harness.app.set_account_auth(true, "password");
    assert_eq!(harness.app.form.profile.source_auth, "password");
    let after_switch = text(&mut harness);
    assert!(
        after_switch.contains("Create a Google app password"),
        "{after_switch}"
    );
    assert!(after_switch.contains("App password"), "{after_switch}");
    assert!(
        after_switch.contains("Sign in with OAuth instead"),
        "{after_switch}"
    );
    assert!(
        !after_switch.contains("Use a Google app password instead"),
        "{after_switch}"
    );

    // A secret typed for one method never carries over to the other.
    harness.app.form.source_password = "abcd efgh ijkl mnop".to_owned().into();
    harness.app.set_account_auth(true, "oauth2");
    assert!(harness.app.form.source_password.is_empty());
    assert_eq!(harness.app.form.profile.source_auth, "oauth2");
}

#[test]
fn rejected_sign_ins_name_the_provider_requirement() {
    use crate::provider::ProviderPreset;
    let mut harness = Harness::new(1.0, false);
    let app = &mut harness.app;
    app.source_provider = ProviderPreset::GoogleWorkspace;
    app.apply_provider_preset(true, ProviderPreset::GoogleWorkspace);
    app.set_account_auth(true, "password");
    app.destination_provider = ProviderPreset::ICloud;
    app.apply_provider_preset(false, ProviderPreset::ICloud);

    let auth_error = |side: Option<bool>,
                      provider: ProviderPreset,
                      auth_method: &str|
     -> crate::controller::AccountProbeError {
        crate::controller::AccountProbeError {
            side,
            provider,
            auth_method: auth_method.into(),
            classification: crate::controller::failure::FailureClass::Authentication,
            detail: "authentication rejected".into(),
        }
    };
    let gmail_error = auth_error(Some(true), ProviderPreset::GoogleWorkspace, "password");
    let gmail = app
        .sign_in_failure_hint(&gmail_error)
        .expect("an authentication failure gets a hint");
    assert!(gmail.contains("Google app password"), "{gmail}");
    let icloud_error = auth_error(Some(false), ProviderPreset::ICloud, "password");
    let icloud = app
        .sign_in_failure_hint(&icloud_error)
        .expect("an authentication failure gets a hint");
    assert!(icloud.contains("needs an app password"), "{icloud}");
    // A side that signs in with OAuth is told to reconnect, not to use a password.
    app.set_account_auth(true, "oauth2");
    let token_error = auth_error(Some(true), ProviderPreset::GoogleWorkspace, "oauth2");
    let token_refused = app
        .sign_in_failure_hint(&token_error)
        .expect("an authentication failure gets a hint");
    assert!(
        token_refused.contains("Reconnect the account"),
        "{token_refused}"
    );
    // Unattributed rejections get the general hint; other failures none.
    let general_error = auth_error(None, ProviderPreset::GenericImap, "password");
    let general = app
        .sign_in_failure_hint(&general_error)
        .expect("an authentication failure gets a hint");
    assert!(
        general.contains("Check the user name and password"),
        "{general}"
    );
    let transport_error = crate::controller::AccountProbeError {
        side: Some(true),
        provider: ProviderPreset::GoogleWorkspace,
        auth_method: "password".into(),
        classification: crate::controller::failure::FailureClass::Transport,
        detail: "connection timed out".into(),
    };
    assert_eq!(app.sign_in_failure_hint(&transport_error), None);
}

/// UI-only first account setup and Test accounts check against a real,
/// disposable IMAPS server: enter both accounts through their visible
/// controls, observe a refused sign-in, correct it, and test again. Run it
/// with a throwaway server whose
/// leaf certificate (not itself a CA) covers both `localhost` and
/// `127.0.0.1`, issued by the CA in `MAILSWIFTSYNC_TEST_IMAPS_CA`:
///
/// ```text
/// MAILSWIFTSYNC_TEST_IMAPS_PORT=10993 MAILSWIFTSYNC_TEST_IMAPS_CA=ca.pem \
/// MAILSWIFTSYNC_TEST_IMAPS_USER=ana@example.test \
/// MAILSWIFTSYNC_TEST_IMAPS_PASSWORD=correct-app-password \
///   cargo test --bin mailswiftsync live_account_test -- --ignored
/// ```
#[test]
#[ignore = "needs a disposable IMAPS server; see the doc comment"]
fn live_account_test_explains_a_refused_sign_in() {
    let setting = |name: &str| {
        std::env::var(name).unwrap_or_else(|_| panic!("set {name} (see the doc comment)"))
    };
    let (port, ca, user, correct_login) = (
        setting("MAILSWIFTSYNC_TEST_IMAPS_PORT"),
        setting("MAILSWIFTSYNC_TEST_IMAPS_CA"),
        setting("MAILSWIFTSYNC_TEST_IMAPS_USER"),
        setting("MAILSWIFTSYNC_TEST_IMAPS_PASSWORD"),
    );
    let mut harness = Harness::new(1.0, false);
    let configure = harness
        .app
        .language
        .message("ui.configure-first-mailbox")
        .to_owned();
    harness.click(&configure);
    harness.type_into_input("Email address or user name", &user, true);
    harness.type_into_input("Email address or user name", &user, false);
    harness.type_into_input("Server", "localhost", true);
    harness.type_into_input("Server", "127.0.0.1", false);
    let advanced = harness
        .app
        .language
        .message("ui.advanced-connection-settings")
        .to_owned();
    harness.click_on_account(&advanced, true);
    harness.click_on_account(&advanced, false);
    harness.type_into_input("Port", &port, true);
    harness.type_into_input("Port", &port, false);
    harness.type_into_input("CA bundle", &ca, true);
    harness.type_into_input("CA bundle", &ca, false);
    let wrong_attempt = format!("{}-not-it", correct_login.len());
    harness.type_into_input("Password", &wrong_attempt, true);
    harness.type_into_input("Password", &correct_login, false);

    if harness.app.current_plan_workflow_step() == crate::ui::app::PlanWorkflowStep::Assess {
        let assess = harness
            .app
            .language
            .message("ui.assess-configuration")
            .to_owned();
        harness.click(&assess);
    }
    assert_eq!(
        harness.app.current_plan_workflow_step(),
        crate::ui::app::PlanWorkflowStep::TestAccounts,
        "the account setup should advance to Test both accounts"
    );

    let test_accounts = |harness: &mut Harness| {
        let button = harness
            .app
            .language
            .message("ui.test-both-accounts")
            .to_owned();
        harness.click(&button);
        harness.wait_until("account tests", Duration::from_secs(60), |app| {
            app.capability_receiver.is_none()
        });
        (harness.app.status.text.clone(), harness.app.status.severity)
    };

    // Not the account's login, derived so no credential-like literal exists.
    let (refused, severity) = test_accounts(&mut harness);
    assert_eq!(severity, crate::StatusSeverity::Error);
    assert!(refused.contains("authentication failed"));
    assert!(!refused.contains(&wrong_attempt));
    assert!(harness.app.destination_capabilities.is_some());

    harness.type_into_input("Password", &correct_login, true);
    let (_status, severity) = test_accounts(&mut harness);
    assert_eq!(
        severity,
        crate::StatusSeverity::Success,
        "account test should succeed"
    );
    assert!(harness.app.source_capabilities.is_some());
    assert!(harness.app.destination_capabilities.is_some());
}

/// The settings of the disposable first-user fixture; see
/// [`live_first_user_journey_from_setup_to_incremental_sync`].
struct JourneyFixture {
    port: String,
    ca: String,
    accounts: [String; 2],
    login: String,
    engine: String,
    maildirs: [std::path::PathBuf; 2],
}

impl JourneyFixture {
    fn from_env() -> Self {
        let setting = |name: &str| {
            std::env::var(name).unwrap_or_else(|_| panic!("set {name} (see the doc comment)"))
        };
        Self {
            port: setting("MAILSWIFTSYNC_TEST_IMAPS_PORT"),
            ca: setting("MAILSWIFTSYNC_TEST_IMAPS_CA"),
            accounts: [
                setting("MAILSWIFTSYNC_TEST_IMAPS_USER"),
                setting("MAILSWIFTSYNC_TEST_IMAPS_DEST_USER"),
            ],
            login: setting("MAILSWIFTSYNC_TEST_IMAPS_PASSWORD"),
            engine: setting("MAILSWIFTSYNC_TEST_IMAPSYNC"),
            maildirs: [
                setting("MAILSWIFTSYNC_TEST_SOURCE_MAILDIR").into(),
                setting("MAILSWIFTSYNC_TEST_DEST_MAILDIR").into(),
            ],
        }
    }

    /// Messages stored in one account's Maildir, in every folder.
    fn message_count(&self, source: bool) -> usize {
        self.message_files(source).len()
    }

    /// How many of the mailbox's messages carry this Message-ID.
    fn messages_with_id(&self, source: bool, message_id: &str) -> usize {
        let header = format!("message-id: {message_id}");
        self.message_files(source)
            .iter()
            .filter(|path| {
                std::fs::read(path).is_ok_and(|bytes| {
                    String::from_utf8_lossy(&bytes)
                        .lines()
                        .take_while(|line| !line.is_empty())
                        .any(|line| line.trim().eq_ignore_ascii_case(&header))
                })
            })
            .count()
    }

    fn message_files(&self, source: bool) -> Vec<std::path::PathBuf> {
        fn walk(directory: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(directory) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                if path.is_dir() {
                    walk(&path, files);
                } else if path
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .is_some_and(|parent| parent == "cur" || parent == "new")
                    && !name.to_string_lossy().starts_with('.')
                {
                    files.push(path);
                }
            }
        }
        let mut files = Vec::new();
        walk(&self.maildirs[usize::from(!source)], &mut files);
        files
    }
}

/// Fill in what the account cards do not already show, through the visible
/// controls only; the password is always typed, because it is kept only for
/// the session. Returns the fields that had to be typed.
fn enter_journey_accounts(
    harness: &mut Harness,
    fixture: &JourneyFixture,
    passwords: [&str; 2],
) -> Vec<&'static str> {
    let mut typed = Vec::new();
    let profile = harness.app.form.profile.clone();
    if profile.source_user.trim().is_empty() || profile.destination_user.trim().is_empty() {
        harness.type_into_input("Email address or user name", &fixture.accounts[0], true);
        harness.type_into_input("Email address or user name", &fixture.accounts[1], false);
        typed.push("users");
    }
    if profile.source_host.trim().is_empty() || profile.destination_host.trim().is_empty() {
        // The distinct names resolve to the same test server and are both
        // covered by its certificate, like two separate providers.
        harness.type_into_input("Server", "localhost", true);
        harness.type_into_input("Server", "127.0.0.1", false);
        typed.push("servers");
    }
    if profile.source_port.trim() != fixture.port
        || profile.destination_port.trim() != fixture.port
        || profile.source_ca_bundle.trim() != fixture.ca
        || profile.destination_ca_bundle.trim() != fixture.ca
    {
        let advanced = harness
            .app
            .language
            .message("ui.advanced-connection-settings")
            .to_owned();
        harness.click_on_account(&advanced, true);
        harness.click_on_account(&advanced, false);
        harness.type_into_input("Port", &fixture.port, true);
        harness.type_into_input("Port", &fixture.port, false);
        harness.type_into_input("CA bundle", &fixture.ca, true);
        harness.type_into_input("CA bundle", &fixture.ca, false);
        typed.push("connection settings");
    }
    harness.type_into_input("Password", passwords[0], true);
    harness.type_into_input("Password", passwords[1], false);
    if harness.app.form.profile.imapsync_path.trim() != fixture.engine {
        let advanced_engine = harness
            .app
            .language
            .message("ui.advanced-engine-options")
            .to_owned();
        harness.click(&advanced_engine);
        let engine_label = harness
            .app
            .language
            .message("ui.imapsync-executable")
            .to_owned();
        harness.type_into_input(&engine_label, &fixture.engine, true);
        typed.push("engine");
    }
    typed
}

fn plan_step_label(harness: &Harness, step: crate::ui::app::PlanWorkflowStep) -> String {
    use crate::ui::app::PlanWorkflowStep;
    match step {
        PlanWorkflowStep::Assess => harness.app.language.message("ui.assess-configuration"),
        PlanWorkflowStep::TestAccounts => harness.app.language.message("ui.test-both-accounts"),
        PlanWorkflowStep::DryPreflight => harness.app.language.message("ui.run-preflight-3cd0b7eb"),
        PlanWorkflowStep::StartLive => harness.app.language.message("ui.start-live-migration"),
    }
    .to_owned()
}

fn journey_idle(app: &App) -> bool {
    !app.running() && !app.background_work_pending()
}

/// Press the Plan page's primary button until it offers the live copy. Each
/// press must move the workflow forward; a step that repeats means it failed.
fn press_plan_button_until_live(harness: &mut Harness) -> Vec<crate::ui::app::PlanWorkflowStep> {
    use crate::ui::app::PlanWorkflowStep;
    let mut seen = Vec::new();
    loop {
        let step = harness.app.current_plan_workflow_step();
        assert!(
            !seen.contains(&step),
            "{step:?} repeated; status: {}",
            harness.app.status.text
        );
        seen.push(step);
        if step == PlanWorkflowStep::StartLive {
            return seen;
        }
        let name = plan_step_label(harness, step);
        harness.click(&name);
        harness.wait_until(&name, Duration::from_secs(180), journey_idle);
        // Every step must say what happened, not fall back to "Idle".
        assert_eq!(
            harness.app.status.severity,
            crate::StatusSeverity::Success,
            "{name}: {}",
            harness.app.status.text
        );
    }
}

/// Whether the live copy must wait for the mailbox identity review.
fn identity_review_required(app: &App) -> bool {
    crate::controller::mailbox_identity_acknowledgement_required(
        &app.form.profile.source_host,
        &app.form.profile.source_user,
        &app.form.profile.destination_host,
        &app.form.profile.destination_user,
        app.source_capabilities
            .as_ref()
            .zip(app.destination_capabilities.as_ref()),
    )
}

/// Start the live copy through its confirmation dialog, completing the
/// mailbox identity review when it is asked for, and wait for it to finish.
fn confirm_live_copy(harness: &mut Harness) {
    let start = plan_step_label(harness, crate::ui::app::PlanWorkflowStep::StartLive);
    harness.click(&start);
    assert!(
        harness.app.live_confirm_open,
        "live start must ask for confirmation"
    );
    assert!(!harness.app.running());
    let confirm = harness
        .app
        .language
        .message("ui.i-understand-start-migration")
        .to_owned();
    if identity_review_required(&harness.app) {
        // Without the review nothing starts and the dialog stays open.
        assert!(!harness.app.mailbox_identity_acknowledged);
        harness.click(&confirm);
        assert!(harness.app.live_confirm_open);
        assert!(
            !harness.app.running() && !harness.app.live_confirmed,
            "live migration started without identity review"
        );
        let identity_ack = harness
            .app
            .language
            .message("ui.mailbox-identity-confirm-different")
            .to_owned();
        harness.click_checkbox(&identity_ack);
        assert!(harness.app.mailbox_identity_acknowledged);
    }
    harness.click(&confirm);
    // Live execution first signs in to both encrypted endpoints again, in
    // the background; the copy starts once that succeeds.
    harness.wait_until("the live sign-in check", Duration::from_secs(60), |app| {
        app.running() || !app.background_work_pending()
    });
    assert!(
        harness.app.running(),
        "the confirmed live copy did not start; dialog open: {}, status ({:?}): {}",
        harness.app.live_confirm_open,
        harness.app.status.severity,
        harness.app.status.text
    );
    harness.wait_until("the live copy", Duration::from_secs(300), journey_idle);
    assert_eq!(
        harness.app.status.severity,
        crate::StatusSeverity::Success,
        "live copy: {}",
        harness.app.status.text
    );
}

/// The whole first-user journey as one test (MSS-003): start with an empty
/// configuration, enter both accounts through the visible controls, test
/// them with a wrong password, correct it, rehearse, copy, check that every
/// message arrived, then restart MailSwiftSync on the same workspace, add a
/// message to the old mailbox and run the copy again incrementally.
///
/// Installing the published application and its engine is done by the
/// `First-user journey` workflow before this test runs; the test itself
/// drives the source build through the same UI. It needs a disposable IMAPS
/// server whose leaf certificate covers `localhost` and `127.0.0.1` (issued
/// by the CA below), mail in the source account, an empty destination
/// account, both accounts' Maildir paths, and imapsync 2.314:
///
/// ```text
/// MAILSWIFTSYNC_TEST_IMAPS_PORT=10994 MAILSWIFTSYNC_TEST_IMAPS_CA=ca.pem \
/// MAILSWIFTSYNC_TEST_IMAPS_USER=ana@example.test \
/// MAILSWIFTSYNC_TEST_IMAPS_DEST_USER=bo@example.test \
/// MAILSWIFTSYNC_TEST_IMAPS_PASSWORD=the-shared-test-password \
/// MAILSWIFTSYNC_TEST_SOURCE_MAILDIR=/srv/lab/ana/Maildir \
/// MAILSWIFTSYNC_TEST_DEST_MAILDIR=/srv/lab/bo/Maildir \
/// MAILSWIFTSYNC_TEST_IMAPSYNC=/usr/bin/imapsync \
///   cargo test --bin mailswiftsync live_first_user_journey -- --ignored
/// ```
#[test]
#[ignore = "needs a disposable IMAPS server and imapsync 2.314; see the doc comment"]
fn live_first_user_journey_from_setup_to_incremental_sync() {
    use crate::ui::app::PlanWorkflowStep;
    let fixture = JourneyFixture::from_env();
    let seeded = fixture.message_count(true);
    assert!(seeded > 0, "the source fixture must contain mail");
    assert_eq!(
        fixture.message_count(false),
        0,
        "the destination fixture must start empty"
    );

    // 1. An empty configuration, then the Overview's first action.
    let mut harness = Harness::new(1.0, false);
    assert!(harness.app.form.profile.source_host.is_empty());
    // Startup checks finish in the background and can add lines above the
    // first action, which moves it; a click aimed at the moved button does
    // nothing. Click once the window has settled, as a person would.
    harness.wait_until("startup", Duration::from_secs(60), |app| {
        !app.background_work_pending()
    });
    let configure = harness
        .app
        .language
        .message("ui.configure-first-mailbox")
        .to_owned();
    harness.click(&configure);
    assert_eq!(
        harness.app.active_view,
        WorkspaceView::Plan,
        "Configure first mailbox should open the account setup"
    );

    // 2. Both accounts through the UI, with a wrong source password first.
    let wrong = format!("{}-not-it", fixture.login.len());
    enter_journey_accounts(&mut harness, &fixture, [&wrong, &fixture.login]);
    if harness.app.current_plan_workflow_step() == PlanWorkflowStep::Assess {
        let assess = plan_step_label(&harness, PlanWorkflowStep::Assess);
        harness.click(&assess);
    }
    assert_eq!(
        harness.app.current_plan_workflow_step(),
        PlanWorkflowStep::TestAccounts
    );
    let test_accounts = plan_step_label(&harness, PlanWorkflowStep::TestAccounts);
    harness.click(&test_accounts);
    harness.wait_until("account tests", Duration::from_secs(60), |app| {
        app.capability_receiver.is_none()
    });
    assert_eq!(harness.app.status.severity, crate::StatusSeverity::Error);
    assert!(harness.app.status.text.contains("authentication failed"));
    assert!(!harness.app.status.text.contains(&wrong));
    assert_eq!(
        harness.app.current_plan_workflow_step(),
        PlanWorkflowStep::TestAccounts,
        "a refused sign-in must not advance the plan"
    );

    // 3. Correct it, then test, rehearse and copy.
    harness.type_into_input("Password", &fixture.login, true);
    let seen = press_plan_button_until_live(&mut harness);
    assert!(seen.contains(&PlanWorkflowStep::TestAccounts), "{seen:?}");
    assert!(seen.contains(&PlanWorkflowStep::DryPreflight), "{seen:?}");
    assert_eq!(
        fixture.message_count(false),
        0,
        "testing and rehearsal must not write to the destination"
    );
    // Both lab accounts live on one server: the account test saw the same
    // address, so the live copy needs the identity review.
    assert!(identity_review_required(&harness.app));
    confirm_live_copy(&mut harness);
    let project = harness
        .app
        .active_project_id()
        .expect("the run created a project")
        .to_owned();
    let phase = harness
        .app
        .store
        .project(&project)
        .unwrap()
        .expect("project")
        .phase;
    assert_eq!(
        phase,
        crate::core::Phase::Complete,
        "a verified copy completes the project; status: {}",
        harness.app.status.text
    );

    // 4. Every message arrived; the source is unchanged.
    assert_eq!(fixture.message_count(true), seeded);
    assert_eq!(fixture.message_count(false), seeded);

    // 5. New mail arrives in the old mailbox while MailSwiftSync is closed.
    let state_directory = harness.close_keeping_state();
    let arrived = fixture.maildirs[0]
        .join("new")
        .join(format!("{}.journey.eml", uuid::Uuid::new_v4().simple()));
    std::fs::write(
        &arrived,
        "From: journey@example.test\r\nTo: ana@example.test\r\n\
         Subject: Arrived after the first copy\r\n\
         Message-ID: <journey-incremental@example.test>\r\n\
         Date: Wed, 02 Jan 2030 00:00:00 +0000\r\n\r\nIncremental pass fixture.\r\n",
    )
    .unwrap();

    // 6. Restart on the same workspace and copy again.
    let mut harness = Harness::reopen(state_directory.clone());
    harness.wait_until("startup", Duration::from_secs(60), |app| {
        !app.background_work_pending()
    });
    // The restarted window opens on the Overview; the accounts are on Plan.
    let plan = harness.app.language.text("Plan").to_owned();
    harness.click(&plan);
    assert_eq!(harness.app.active_view, WorkspaceView::Plan);
    enter_journey_accounts(&mut harness, &fixture, [&fixture.login, &fixture.login]);
    press_plan_button_until_live(&mut harness);
    confirm_live_copy(&mut harness);
    assert_eq!(fixture.message_count(true), seeded + 1);
    assert_eq!(
        fixture.message_count(false),
        seeded + 1,
        "the incremental pass must copy exactly the new message"
    );
    assert_eq!(
        fixture.messages_with_id(false, "<journey-incremental@example.test>"),
        1,
        "the new message must arrive once"
    );
    drop(harness);
    let _ = std::fs::remove_dir_all(&state_directory);
}

#[test]
fn assessing_the_plan_says_what_is_missing_or_what_comes_next() {
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Plan;
    harness.app.form.profile.source_host = "imap.source.example".into();
    harness.app.form.profile.destination_host.clear();
    harness.app.assess_plan_on_request();
    assert_eq!(harness.app.status.severity, crate::StatusSeverity::Warning);
    assert!(
        harness
            .app
            .status
            .text
            .contains("Missing destination server"),
        "{}",
        harness.app.status.text
    );

    harness.app.form.profile.destination_host = "imap.destination.example".into();
    harness.app.form.profile.source_user = "source@example.test".into();
    harness.app.form.profile.destination_user = "destination@example.test".into();
    harness.app.form.source_password = format!("test-{}", uuid::Uuid::new_v4()).into();
    harness.app.form.destination_password = format!("test-{}", uuid::Uuid::new_v4()).into();
    harness.app.assess_plan_on_request();
    assert_eq!(harness.app.status.severity, crate::StatusSeverity::Success);
    assert_eq!(
        harness.app.status.text,
        "The plan is complete. Next: Test both accounts"
    );
}

#[test]
fn a_fresh_plan_flags_required_account_fields_only_after_they_are_used() {
    let mut harness = Harness::new(1.0, false);
    harness.app.active_view = WorkspaceView::Plan;
    harness.app.source_provider = crate::provider::ProviderPreset::GenericImap;
    harness.app.destination_provider = crate::provider::ProviderPreset::GenericImap;
    for value in [
        &mut harness.app.form.profile.source_host,
        &mut harness.app.form.profile.source_user,
        &mut harness.app.form.profile.destination_host,
        &mut harness.app.form.profile.destination_user,
    ] {
        value.clear();
    }
    let text = |harness: &mut Harness| {
        harness
            .tree()
            .values()
            .filter_map(|node| node.label().or_else(|| node.value()))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let fresh = text(&mut harness);
    assert!(!fresh.contains("Server is required."), "{fresh}");
    assert!(!fresh.contains("User is required."), "{fresh}");
    assert!(!fresh.contains("⚠ Enter the password"), "{fresh}");

    // Once the source fields have been used, empty ones are flagged.
    harness.app.account_fields_touched[0] = [true, true];
    let used = text(&mut harness);
    assert!(used.contains("Server is required."), "{used}");
    assert!(used.contains("User is required."), "{used}");
    assert!(used.contains("⚠ Enter the password"), "{used}");
}
