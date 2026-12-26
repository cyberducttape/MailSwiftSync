//! Presentation primitives shared by the egui views.

use eframe::egui;

mod account;
mod activity;
mod app_state;
mod batch;
mod batch_confirmations;
mod batch_filter;
mod batch_queue;
mod batch_sheet;
pub(crate) mod bootstrap_failure;
mod command_center;
mod confidence;
mod folder_roles;
mod hold;
pub(crate) mod waves;
// Release-mode tests still use the deterministic debug scenes for the
// accessibility and scale audits. Keep these fixtures out of production
// binaries while making them available whenever the test harness is built.
#[cfg(any(debug_assertions, test))]
pub(crate) mod debug_scene;
pub(crate) mod engine;
pub(crate) mod fonts;
pub(crate) mod guide_preference;
mod keyring_ops;
mod language;
mod mailbox_evidence;
mod mismatch_inspector;
mod operations;
mod output;
pub(crate) mod overview;
mod plan;
mod qualification;
pub(crate) mod queue_model;
pub(crate) mod queue_read_worker;
mod recovery;
mod reports;
mod settings;
mod snapshot_worker;
mod status;
mod theme;
mod verification;
mod verification_filter;
mod workspace;

pub(crate) use app_state::BatchAdmissionCancel;

#[cfg(test)]
pub(crate) use account::password_reveal_allowed;
pub(crate) use app_state::spawn_oauth_cleanup_worker;
pub(crate) use app_state::{App, OAuthAuthorizationMessage};
#[cfg(test)]
pub(crate) use app_state::{
    OAuthAuthorizationPersisted, OAuthAuthorizationResult, OAuthAuthorizationStage,
};
pub(crate) use app_state::{
    report_oauth_cleanup_failure, report_oauth_cleanup_resolved, report_oauth_cleanup_review,
};
pub(crate) use batch_queue::mailbox_import_available;
pub(crate) use bootstrap_failure::StartupShell;
pub(crate) use language::UiLanguage;
pub(crate) use output::{
    contains_case_insensitive, fold_search_text, markdown_escape, push_visible_output,
    redact_secrets, truncate_utf8,
};
#[cfg(test)]
pub(crate) use status::recommended_next_action;
pub(crate) use status::{
    StatusMessage, StatusSeverity, customer_proof_ready, display_job_state, display_state_key,
    format_elapsed, format_phase_name, job_state_badge, needs_operator_review,
    project_health_state_counts, recommended_workspace_action, status_color,
    successful_run_severity, successful_run_status,
};
#[cfg(test)]
pub(crate) use theme::contrast_ratio;
#[cfg(test)]
pub(crate) use theme::next_ui_scale;
pub(crate) use theme::{AppearancePreferences, ThemeColors, ThemeKind, install_style};
pub(crate) use workspace::preferred_project_id;
pub(crate) use workspace::{OwnedRefreshOptions, WorkspaceSnapshot, WorkspaceView};
mod app;

/// An egui context with the app's fonts and styles installed, for tests that
/// render real views.
#[cfg(test)]
pub(crate) fn styled_test_context() -> egui::Context {
    let context = egui::Context::default();
    install_style(&context);
    context
}

/// Body of a dialog that can outgrow the viewport (a small screen, a long
/// translation, or a large interface size). The window still fits short
/// content; only when the body would run past the bottom of the viewport
/// does it scroll, so no control ends up unreachable below the screen edge.
pub(crate) fn dialog_body<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let max_height = (ui.ctx().content_rect().bottom() - ui.cursor().top() - 32.0).max(160.0);
    // Without a minimum, the scroll viewport is bounded by the window's
    // small default size and the window never grows toward the screen edge.
    egui::ScrollArea::vertical()
        .max_height(max_height)
        .min_scrolled_height(max_height)
        .show(ui, add_contents)
        .inner
}

/// A dialog window that opens centred near the top of the app at a readable
/// width, instead of egui's default of the top-left corner at content width.
pub(crate) fn dialog_window<'open>(
    ctx: &egui::Context,
    title: impl Into<egui::WidgetText>,
    width: f32,
) -> egui::Window<'open> {
    let screen = ctx.content_rect();
    egui::Window::new(title)
        .pivot(egui::Align2::CENTER_TOP)
        .default_pos(egui::pos2(screen.center().x, screen.top() + 64.0))
        .default_width(width.min(screen.width() - 48.0))
}

/// Grouped content on a raised, softly bordered surface. Every page and
/// dialog uses this instead of `Ui::group`, so the palette decides whether
/// cards are rounded and filled (modern) or square and outlined (retro).
pub(crate) fn card<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let visuals = ui.visuals();
    let radius = visuals.window_corner_radius.nw.min(8);
    egui::Frame::new()
        .fill(visuals.widgets.inactive.weak_bg_fill)
        .stroke(visuals.widgets.noninteractive.bg_stroke)
        .corner_radius(radius)
        .inner_margin(egui::Margin::symmetric(16, 14))
        .show(ui, |ui| {
            // Columns hand out justified layouts, which would stretch the
            // word spacing of wrapped text; cards always flow top-down.
            ui.set_min_width(ui.available_width());
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), add_contents)
                .inner
        })
}

/// Reflow summary cards using logical points, so larger text and narrow
/// windows get fewer columns without shrinking their content.
pub(crate) fn responsive_columns(
    ui: &mut egui::Ui,
    count: usize,
    minimum_width: f32,
    mut contents: impl FnMut(&mut egui::Ui, usize),
) {
    if count == 0 {
        return;
    }
    let spacing = ui.spacing().item_spacing.x;
    let columns =
        (((ui.available_width() + spacing) / (minimum_width + spacing)) as usize).clamp(1, count);
    for start in (0..count).step_by(columns) {
        if start > 0 {
            ui.add_space(10.0);
        }
        ui.columns(columns, |cells| {
            for (offset, cell) in cells.iter_mut().enumerate().take(count - start) {
                contents(cell, start + offset);
            }
        });
    }
}

/// The one emphasised action in a section, filled with the accent colour.
pub(crate) fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let visuals = ui.visuals();
    let fill = visuals.widgets.active.bg_fill;
    let dark = visuals.extreme_bg_color;
    let text_color =
        if theme::contrast_ratio(egui::Color32::WHITE, fill) >= theme::contrast_ratio(dark, fill) {
            egui::Color32::WHITE
        } else {
            dark
        };
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .color(text_color)
                .strong()
                .family(crate::ui::fonts::medium()),
        )
        .fill(fill)
        .stroke(egui::Stroke::NONE),
    )
}

/// Column heading in a data table: the overline style, so headers read as
/// structure rather than as data.
pub(crate) fn table_header(ui: &mut egui::Ui, text: &str) {
    section_label(ui, text);
}

/// Small uppercase label that introduces a section inside a card: medium
/// weight with open tracking, the way an overline reads in print.
pub(crate) fn section_label(ui: &mut egui::Ui, text: &str) {
    let color = ui.visuals().weak_text_color();
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .family(fonts::medium())
            .size(11.5)
            .extra_letter_spacing(0.8)
            .color(color),
    );
}

/// Left-navigation row: full-width hit area, icon, label, and an accent bar
/// on the selected entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceIcon {
    Overview,
    Plan,
    Mailboxes,
    Activity,
    Verification,
    Recovery,
    Projects,
    Settings,
}

fn paint_workspace_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    icon: WorkspaceIcon,
    color: egui::Color32,
    scale: f32,
) {
    use egui::{Pos2, Stroke, Vec2};
    let s = scale;
    let stroke = Stroke::new(1.55 * (s / 16.0), color);
    let line = |points: &[Pos2]| {
        painter.add(egui::Shape::line(points.to_vec(), stroke));
    };
    let p = |x: f32, y: f32| center + Vec2::new(x * s / 16.0, y * s / 16.0);
    match icon {
        WorkspaceIcon::Overview => {
            for (x, y) in [(-6.0, -6.0), (1.0, -6.0), (-6.0, 1.0), (1.0, 1.0)] {
                let a = p(x, y);
                let b = p(x + 5.0, y + 5.0);
                painter.line_segment([a, Pos2::new(b.x, a.y)], stroke);
                painter.line_segment([Pos2::new(b.x, a.y), b], stroke);
                painter.line_segment([b, Pos2::new(a.x, b.y)], stroke);
                painter.line_segment([Pos2::new(a.x, b.y), a], stroke);
            }
        }
        WorkspaceIcon::Plan => {
            line(&[
                p(-5.0, -7.0),
                p(2.0, -7.0),
                p(6.0, -3.0),
                p(6.0, 7.0),
                p(-5.0, 7.0),
                p(-5.0, -7.0),
            ]);
            line(&[p(2.0, -7.0), p(2.0, -3.0), p(6.0, -3.0)]);
            line(&[p(-2.0, 0.0), p(3.0, 0.0)]);
            line(&[p(-2.0, 3.0), p(3.0, 3.0)]);
        }
        WorkspaceIcon::Mailboxes => {
            line(&[
                p(-7.0, -5.0),
                p(7.0, -5.0),
                p(7.0, 5.0),
                p(-7.0, 5.0),
                p(-7.0, -5.0),
            ]);
            line(&[p(-7.0, -4.0), p(0.0, 1.0), p(7.0, -4.0)]);
        }
        WorkspaceIcon::Activity => {
            line(&[
                p(-7.0, 0.0),
                p(-4.0, 0.0),
                p(-2.0, -5.0),
                p(1.0, 5.0),
                p(3.0, -2.0),
                p(4.0, 0.0),
                p(7.0, 0.0),
            ]);
        }
        WorkspaceIcon::Verification => {
            line(&[
                p(0.0, -7.0),
                p(6.0, -5.0),
                p(5.0, 2.0),
                p(0.0, 7.0),
                p(-5.0, 2.0),
                p(-6.0, -5.0),
                p(0.0, -7.0),
            ]);
            line(&[p(-3.0, 0.0), p(-1.0, 2.0), p(3.0, -2.0)]);
        }
        WorkspaceIcon::Recovery => {
            // A circular arrow: recovery and retry.
            line(&[
                p(5.5, -3.5),
                p(3.5, -6.0),
                p(0.0, -7.0),
                p(-4.5, -5.5),
                p(-7.0, -1.0),
                p(-6.0, 3.5),
                p(-2.5, 6.5),
                p(2.0, 6.5),
                p(5.5, 4.0),
                p(7.0, 0.0),
            ]);
            line(&[p(7.0, -6.5), p(5.5, -3.5), p(2.5, -4.0)]);
        }
        WorkspaceIcon::Projects => {
            painter.circle_stroke(p(0.0, -5.0), 6.0 * s / 16.0, stroke);
            painter.circle_stroke(p(0.0, 0.0), 6.0 * s / 16.0, stroke);
            painter.circle_stroke(p(0.0, 5.0), 6.0 * s / 16.0, stroke);
            line(&[p(-6.0, -5.0), p(-6.0, 5.0)]);
            line(&[p(6.0, -5.0), p(6.0, 5.0)]);
        }
        WorkspaceIcon::Settings => {
            painter.circle_stroke(center, 5.5 * s / 16.0, stroke);
            painter.circle_stroke(center, 2.0 * s / 16.0, stroke);
            for (x, y) in [
                (0.0, -7.0),
                (0.0, 7.0),
                (-7.0, 0.0),
                (7.0, 0.0),
                (-5.0, -5.0),
                (5.0, -5.0),
                (-5.0, 5.0),
                (5.0, 5.0),
            ] {
                painter.line_segment(
                    [
                        center + Vec2::new(x * s / 16.0, y * s / 16.0),
                        center + Vec2::new(x * s / 16.0 * 0.78, y * s / 16.0 * 0.78),
                    ],
                    stroke,
                );
            }
        }
    }
}

pub(crate) fn nav_item(
    ui: &mut egui::Ui,
    selected: bool,
    icon: WorkspaceIcon,
    label: &str,
) -> egui::Response {
    let height = 32.0;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        let accent = visuals.widgets.active.bg_fill;
        let radius = visuals.widgets.inactive.corner_radius;
        if selected {
            ui.painter()
                .rect_filled(rect, radius, visuals.selection.bg_fill);
            let bar = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height()));
            ui.painter().rect_filled(bar, radius, accent);
        } else if response.hovered() {
            ui.painter()
                .rect_filled(rect, radius, visuals.widgets.hovered.weak_bg_fill);
        }
        let text_color = if selected {
            visuals.selection.stroke.color
        } else {
            visuals.text_color()
        };
        let icon_color = if selected {
            if theme::contrast_ratio(accent, visuals.selection.bg_fill) >= 3.0 {
                accent
            } else {
                text_color
            }
        } else {
            visuals.weak_text_color()
        };
        let center_y = rect.center().y;
        paint_workspace_icon(
            ui.painter(),
            egui::pos2(rect.left() + 20.0, center_y),
            icon,
            icon_color,
            16.0,
        );
        // Regular weight for the list, medium for the current page.
        let font = if selected {
            egui::FontId::new(14.0, fonts::medium())
        } else {
            egui::TextStyle::Body.resolve(ui.style())
        };
        ui.painter().text(
            egui::pos2(rect.left() + 38.0, center_y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            text_color,
        );
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
    });
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Compact navigation row for narrow windows. The tooltip retains the full
/// accessible name while the icon stays centered in the reduced rail.
pub(crate) fn nav_icon_item(
    ui: &mut egui::Ui,
    selected: bool,
    icon: WorkspaceIcon,
    label: &str,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        if selected {
            ui.painter().rect_filled(
                rect,
                visuals.widgets.inactive.corner_radius,
                visuals.selection.bg_fill,
            );
            ui.painter().rect_filled(
                egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
                visuals.widgets.inactive.corner_radius,
                visuals.widgets.active.bg_fill,
            );
        } else if response.hovered() {
            ui.painter().rect_filled(
                rect,
                visuals.widgets.inactive.corner_radius,
                visuals.widgets.hovered.weak_bg_fill,
            );
        }
        let color = if selected {
            visuals.selection.stroke.color
        } else {
            visuals.weak_text_color()
        };
        paint_workspace_icon(ui.painter(), rect.center(), icon, color, 17.0);
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
    });
    response
        .on_hover_text(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Compact rounded status tag. Drawn as one atomic widget so wrapped rows
/// can measure it and move it to the next line as a whole.
/// Lay out status text whose leading glyph (✓ ● ○ ↻ ≠ ! × ? ◌ ⚠) is drawn in
/// the symbols family, so status icons share one weight while the words stay
/// in the interface typeface. Text without a leading glyph is unchanged.
pub(crate) fn status_text(text: &str, color: egui::Color32, size: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let format = |family: egui::FontFamily| egui::TextFormat {
        font_id: egui::FontId::new(size, family),
        color,
        valign: egui::Align::Center,
        ..Default::default()
    };
    let glyph_end = text
        .char_indices()
        .next()
        .filter(|(_, first)| !first.is_alphanumeric() && !first.is_whitespace())
        .and_then(|(_, first)| {
            let after = first.len_utf8();
            text[after..].starts_with(' ').then_some(after)
        });
    match glyph_end {
        Some(end) => {
            job.append(&text[..end], 0.0, format(fonts::symbols()));
            job.append(&text[end..], 0.0, format(egui::FontFamily::Proportional));
        }
        None => job.append(text, 0.0, format(egui::FontFamily::Proportional)),
    }
    job
}

/// A status label: glyph in the symbols family, words in the UI typeface.
pub(crate) fn status_label(ui: &mut egui::Ui, text: &str, color: egui::Color32) -> egui::Response {
    let size = egui::TextStyle::Body.resolve(ui.style()).size;
    ui.label(status_text(text, color, size))
}

const PILL_PADDING: egui::Vec2 = egui::vec2(9.0, 3.0);

/// Width [`pill`] will take for `text`, for layouts that reserve room first.
pub(crate) fn pill_width(ui: &mut egui::Ui, text: &str) -> f32 {
    let color = ui.visuals().text_color();
    ui.fonts_mut(|fonts| fonts.layout_job(status_text(text, color, 11.5)))
        .size()
        .x
        + PILL_PADDING.x * 2.0
}

pub(crate) fn pill(ui: &mut egui::Ui, text: &str, color: egui::Color32) -> egui::Response {
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(status_text(text, color, 11.5)));
    let padding = PILL_PADDING;
    let size = galley.size() + padding * 2.0;
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let radius = size.y / 2.0;
        ui.painter().rect(
            rect,
            radius,
            color.gamma_multiply(0.16),
            egui::Stroke::new(1.0, color.gamma_multiply(0.55)),
            egui::StrokeKind::Inside,
        );
        ui.painter().galley(rect.min + padding, galley, color);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, text));
    response
}

/// Progress state of one step in a [`stepper`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    Done,
    Current,
    Pending,
}

/// Horizontal progress indicator: numbered markers joined by a connector,
/// with a title and optional detail under each marker. Steps share the
/// available width equally, so the row never wraps or overflows.
pub(crate) fn stepper(
    ui: &mut egui::Ui,
    steps: &[(&str, Option<&str>, StepState)],
    done: egui::Color32,
    current: egui::Color32,
) {
    if steps.is_empty() {
        return;
    }
    let pending = ui.visuals().weak_text_color();
    let line = ui.visuals().widgets.noninteractive.bg_stroke.color;
    let on_marker = ui.visuals().extreme_bg_color;
    let color_of = |state| match state {
        StepState::Done => done,
        StepState::Current => current,
        StepState::Pending => pending,
    };
    // A step title must never break mid-word. When the columns are too
    // narrow (large UI scale, long translations), list the steps vertically.
    let column_width = ui.available_width() / steps.len() as f32;
    let widest_title = steps
        .iter()
        .map(|(title, _, _)| {
            egui::WidgetText::from(
                egui::RichText::new(*title)
                    .strong()
                    .family(crate::ui::fonts::medium()),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Body,
            )
            .size()
            .x
        })
        .fold(0.0_f32, f32::max);
    if widest_title + 8.0 > column_width {
        for (index, (title, detail, state)) in steps.iter().enumerate() {
            let color = color_of(*state);
            let marker = match state {
                StepState::Done => "✔".to_owned(),
                StepState::Current => "▶".to_owned(),
                StepState::Pending => (index + 1).to_string(),
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(marker)
                        .strong()
                        .family(crate::ui::fonts::medium())
                        .color(color),
                );
                let title_text =
                    egui::RichText::new(*title).color(if *state == StepState::Pending {
                        pending
                    } else {
                        ui.visuals().strong_text_color()
                    });
                ui.label(if *state == StepState::Current {
                    title_text.strong().family(crate::ui::fonts::medium())
                } else {
                    title_text
                });
                if let Some(detail) = detail {
                    ui.label(
                        egui::RichText::new(format!("· {detail}"))
                            .small()
                            .color(pending),
                    );
                }
            });
        }
        return;
    }
    ui.columns(steps.len(), |columns| {
        for (index, (column, (title, detail, state))) in columns.iter_mut().zip(steps).enumerate() {
            column.vertical_centered(|ui| {
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 24.0),
                    egui::Sense::hover(),
                );
                let center = rect.center();
                let radius = 10.0;
                let painter = ui.painter();
                if index > 0 {
                    let previous = if *state == StepState::Pending {
                        line
                    } else {
                        done
                    };
                    painter.line_segment(
                        [
                            egui::pos2(rect.left() - 4.0, center.y),
                            egui::pos2(center.x - radius - 3.0, center.y),
                        ],
                        egui::Stroke::new(2.0, previous),
                    );
                }
                if index + 1 < steps.len() {
                    let next = if *state == StepState::Done {
                        done
                    } else {
                        line
                    };
                    painter.line_segment(
                        [
                            egui::pos2(center.x + radius + 3.0, center.y),
                            egui::pos2(rect.right() + 4.0, center.y),
                        ],
                        egui::Stroke::new(2.0, next),
                    );
                }
                let color = color_of(*state);
                let marker = if *state == StepState::Done {
                    "✔".to_owned()
                } else {
                    (index + 1).to_string()
                };
                if *state == StepState::Pending {
                    painter.circle_stroke(center, radius, egui::Stroke::new(1.5, color));
                    painter.text(
                        center,
                        egui::Align2::CENTER_CENTER,
                        marker,
                        egui::FontId::proportional(11.0),
                        color,
                    );
                } else {
                    painter.circle_filled(center, radius, color);
                    painter.text(
                        center,
                        egui::Align2::CENTER_CENTER,
                        marker,
                        egui::FontId::proportional(11.0),
                        on_marker,
                    );
                }
                let title_text =
                    egui::RichText::new(*title).color(if *state == StepState::Pending {
                        pending
                    } else {
                        ui.visuals().strong_text_color()
                    });
                ui.label(if *state == StepState::Current {
                    title_text.strong().family(crate::ui::fonts::medium())
                } else {
                    title_text
                });
                if let Some(detail) = detail {
                    ui.label(egui::RichText::new(*detail).small().color(pending));
                }
            });
        }
    });
}

/// Page title with a secondary description line.
/// Inner margin that gives a single-line field the same height as a button
/// or combo box beside it (egui's default is 4×2, a visibly shorter box).
pub(crate) const FIELD_MARGIN: egui::Margin = egui::Margin::symmetric(8, 5);

/// A single-line text field styled to line up with buttons in the same row.
pub(crate) fn field(text: &mut dyn egui::TextBuffer) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).margin(FIELD_MARGIN)
}

/// Add a default single-line text field (see [`field`]).
pub(crate) fn text_field(ui: &mut egui::Ui, text: &mut dyn egui::TextBuffer) -> egui::Response {
    ui.add(field(text))
}

pub(crate) fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(
        egui::RichText::new(title)
            .family(fonts::semibold())
            .size(24.0)
            .extra_letter_spacing(-0.2),
    );
    ui.add_space(2.0);
    ui.label(egui::RichText::new(subtitle).color(ui.visuals().weak_text_color()));
    ui.add_space(20.0);
}

/// Width of the label column in form rows, so fields line up across a card.
pub(crate) const FORM_LABEL_WIDTH: f32 = 160.0;

/// One labelled form row: a fixed-width, muted label followed by the field,
/// which may use the remaining width.
/// A field that can take its accessible name from a visible label.
pub(crate) trait LabelledField {
    fn link_label(&self, label: &egui::Response);
}

impl LabelledField for egui::Response {
    fn link_label(&self, label: &egui::Response) {
        let _ = self.clone().labelled_by(label.id);
    }
}

impl<T> LabelledField for egui::InnerResponse<T> {
    fn link_label(&self, label: &egui::Response) {
        self.response.link_label(label);
    }
}

/// Expose a modal's content as a named, modal dialog. egui renders modals
/// as plain containers, so without this a screen reader is never told that
/// a confirmation opened or what it is about.
pub(crate) fn name_modal(ui: &egui::Ui, heading: &egui::Response) {
    let heading_id = heading.id.accesskit_id();
    ui.ctx().accesskit_node_builder(ui.unique_id(), |builder| {
        builder.set_role(egui::accesskit::Role::Dialog);
        builder.set_modal();
        builder.push_labelled_by(heading_id);
    });
}

/// Give a control an accessible name when no visible label sits beside it.
pub(crate) fn name_control(response: &egui::Response, name: &str) {
    response
        .ctx
        .accesskit_node_builder(response.id, |builder| builder.set_label(name.to_owned()));
}

/// Keep important explanatory text available to screen readers. egui's
/// ordinary labels are not consistently emitted as standalone AccessKit
/// nodes across platforms, so assign the semantic role and name explicitly.
pub(crate) fn name_static_text(response: &egui::Response, text: &str) {
    response.ctx.accesskit_node_builder(response.id, |builder| {
        builder.set_role(egui::accesskit::Role::Label);
        builder.set_label(text.to_owned());
    });
}

/// Label column + field. The label is linked to the field so screen readers
/// announce it as the field's name; `add_field` must return the field's
/// response (there is deliberately no `()` implementation).
pub(crate) fn form_row<R: LabelledField>(
    ui: &mut egui::Ui,
    label: &str,
    add_field: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.horizontal(|ui| {
        let height = ui.spacing().interact_size.y;
        let color = ui.visuals().weak_text_color();
        let label = ui
            .allocate_ui_with_layout(
                egui::vec2(FORM_LABEL_WIDTH, height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(FORM_LABEL_WIDTH);
                    ui.add(egui::Label::new(egui::RichText::new(label).color(color)).truncate())
                },
            )
            .inner;
        let field = add_field(ui);
        field.link_label(&label);
        field
    })
    .inner
}

/// Give `response` keyboard focus the first frame a dialog is shown, so a
/// confirmation opens on its safe choice. Pair with `reset_initial_focus`
/// when the dialog closes.
pub(crate) fn focus_on_open(ui: &egui::Ui, response: &egui::Response, dialog: egui::Id) {
    let key = dialog.with("initial_focus_done");
    if !ui
        .ctx()
        .data(|data| data.get_temp::<bool>(key).unwrap_or(false))
    {
        response.request_focus();
        ui.ctx().data_mut(|data| data.insert_temp(key, true));
    }
}

pub(crate) fn reset_initial_focus(ctx: &egui::Context, dialog: egui::Id) {
    ctx.data_mut(|data| data.remove::<bool>(dialog.with("initial_focus_done")));
}

/// Two-line table cell: host on top, account muted below; both truncate
/// with an ellipsis and show the full value on hover.
pub(crate) fn endpoint_cell(ui: &mut egui::Ui, host: &str, user: &str) {
    let muted = ui.visuals().weak_text_color();
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.add(egui::Label::new(host).truncate())
            .on_hover_text(host);
        ui.add(egui::Label::new(egui::RichText::new(user).small().color(muted)).truncate())
            .on_hover_text(user);
    });
}

#[cfg(test)]
mod accessibility_audit;
#[cfg(test)]
mod account_identity_tests;

#[cfg(test)]
mod dialog_reachability_tests {
    /// Every dialog flag must be set somewhere in production UI code. A
    /// refactor once removed the only buttons that opened the credential
    /// and engine dialogs, leaving OAuth refresh configuration unreachable.
    #[test]
    fn every_dialog_has_a_production_opener() {
        let production = [
            include_str!("app.rs"),
            include_str!("overview.rs"),
            include_str!("plan.rs"),
            include_str!("batch.rs"),
            include_str!("activity.rs"),
            include_str!("verification.rs"),
            include_str!("settings.rs"),
            include_str!("workspace.rs"),
            include_str!("account.rs"),
            include_str!("engine.rs"),
        ]
        .concat();
        for flag in [
            "keyring_open = true",
            "engine_open = true",
            "settings_open = true",
            "projects_open = true",
            "advanced_open = true",
            "preview = true",
            "bulk_clear_confirm_open = true",
        ] {
            assert!(production.contains(flag), "no production UI sets `{flag}`");
        }
    }
}
