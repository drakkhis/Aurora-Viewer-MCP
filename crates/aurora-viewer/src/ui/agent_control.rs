//! The agents' control bar & local Agent Chat drawer: several MCP agents share
//! this logged-in viewer by taking turns with the control lease
//! (`aurora_mcp::LeaseManager`), and the person at the viewer sees who is
//! working and why, is asked first (Allow / Not now), can take the viewer back,
//! chooses how it is shared (Ask me, Let agents in, or Hold), and can open a
//! local-only two-way chat drawer (`Ctrl+Shift+O` / `Cmd+Shift+O`) to ask
//! questions or give instructions to connected MCP agents.
//!
//! When `--mcp` is enabled and at least one MCP agent is actively interacting
//! (or there are unread agent replies) while no lease/approval is active, a
//! compact subtle `Agent` pill sits in the top bar (with an unread badge
//! whenever an agent posts a reply or question). When no agent is actively
//! interacting and everything is quiet, the pill stays hidden until an agent
//! interacts or the user opens the drawer with `Ctrl+Shift+O` / `Cmd+Shift+O`.
//! Chat, IMs and everything else keep working beneath it.

use super::fonts;
use super::scroll_area::ScrollArea;
use super::widgets::{self, ActionKind, CountSize, NoticeKind, UnreadCount, action_button};
use crate::theme::Palette;
use aurora_mcp::{
    ApprovalReason, ChatAuthor, ControlView, HumanChatSnapshot, HumanMode, MAX_HUMAN_CHAT_MESSAGE_BYTES, PendingApprovalView,
};
use egui::{Align2, RichText, Vec2};

const WIDTH: f32 = 380.0;
const BUTTON: Vec2 = Vec2::new(0.0, 28.0);
const SEND_BUTTON: Vec2 = Vec2::new(82.0, 26.0);
const CLEAR_BUTTON: Vec2 = Vec2::new(70.0, 22.0);
const PILL_BUTTON: Vec2 = Vec2::new(86.0, 24.0);
const MAX_TEXT_HEIGHT: f32 = 96.0;
const MAX_HEADING_HEIGHT: f32 = 52.0;
const TRANSCRIPT_MAX_HEIGHT: f32 = 180.0;
const INPUT_MAX_HEIGHT: f32 = 72.0;
const TOGGLE_SHORTCUT_LABEL: &str = if cfg!(target_os = "macos") { "Cmd+Shift+O" } else { "Ctrl+Shift+O" };

#[derive(Default)]
pub struct AgentChatUiState {
    pub open: bool,
    pub draft: String,
    pub error: Option<String>,
    pub target_agent: Option<String>,
    /// Tracks whether we already auto-opened for the current `awaiting_reply` wave
    /// so the user can still collapse the drawer without it snapping back open.
    pub auto_opened_for_await: bool,
    pub focus_input_next_frame: bool,
}

pub enum AgentControlAction {
    Allow(String),
    NotNow(String),
    ApproveAction(String),
    DenyAction(String),
    TakeBack,
    Mode(HumanMode),
    SendMessage { text: String, target_agent: Option<String> },
    ClearChat,
}

fn minutes(secs: u64) -> String {
    secs.div_ceil(60).max(1).to_string()
}

fn heading(ctx: &egui::Context, text: impl Into<String>, size: f32, color: egui::Color32) -> RichText {
    RichText::new(text)
        .size(size)
        .family(fonts::semibold(ctx))
        .variation(b"wght", 600.0)
        .color(color)
}

fn bounded_label(ui: &mut egui::Ui, id_salt: &str, text: impl Into<String>, size: f32, color: egui::Color32) {
    ScrollArea::vertical()
        .id_salt(id_salt)
        .max_height(MAX_TEXT_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(size).color(color));
        });
}

fn bounded_heading(ctx: &egui::Context, ui: &mut egui::Ui, id_salt: &str, text: impl Into<String>, size: f32, color: egui::Color32) {
    ScrollArea::vertical()
        .id_salt(id_salt)
        .max_height(MAX_HEADING_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.label(heading(ctx, text, size, color));
        });
}

fn localized_approval_summary(reason: &ApprovalReason) -> String {
    match reason {
        ApprovalReason::PayAvatar { amount } => aurora_i18n::tr!("agent-control-reason-pay-avatar", amount = aurora_i18n::integer(*amount)),
        ApprovalReason::PayObject { local_id, amount } => aurora_i18n::tr!(
            "agent-control-reason-pay-object",
            local_id = local_id.to_string(),
            amount = aurora_i18n::integer(*amount)
        ),
        ApprovalReason::AssetUpload => aurora_i18n::tr!("agent-control-reason-asset-upload").into(),
        ApprovalReason::AssetUploadUi => aurora_i18n::tr!("agent-control-reason-asset-upload-ui").into(),
        ApprovalReason::ViewerLoginMenu => aurora_i18n::tr!("agent-control-reason-viewer-login-menu").into(),
        ApprovalReason::ScriptPromptGrant => aurora_i18n::tr!("agent-control-reason-script-prompt-grant").into(),
        ApprovalReason::ParcelEject => aurora_i18n::tr!("agent-control-reason-parcel-eject").into(),
        ApprovalReason::ParcelAccessListModify => aurora_i18n::tr!("agent-control-reason-parcel-access").into(),
        ApprovalReason::ParcelSetProperties => aurora_i18n::tr!("agent-control-reason-parcel-properties").into(),
        ApprovalReason::GiveInventory => aurora_i18n::tr!("agent-control-reason-give-inventory").into(),
        ApprovalReason::InventoryDelete => aurora_i18n::tr!("agent-control-reason-inventory-delete").into(),
        ApprovalReason::TaskItemRemove => aurora_i18n::tr!("agent-control-reason-task-item-remove").into(),
        ApprovalReason::RlvaExecute => aurora_i18n::tr!("agent-control-reason-rlva-execute").into(),
        ApprovalReason::PrimDelete => aurora_i18n::tr!("agent-control-reason-prim-delete").into(),
        ApprovalReason::ViewerLogin => aurora_i18n::tr!("agent-control-reason-viewer-login").into(),
        ApprovalReason::ViewerShutdown => aurora_i18n::tr!("agent-control-reason-viewer-shutdown").into(),
        ApprovalReason::ObjectDelete => aurora_i18n::tr!("agent-control-reason-object-delete").into(),
        ApprovalReason::SocialOfferAccept => aurora_i18n::tr!("agent-control-reason-social-offer-accept").into(),
    }
}

fn consume_exact_key(ui: &egui::Ui, key: egui::Key, expected_mods: egui::Modifiers) -> bool {
    ui.input_mut(|i| {
        let mut matched = false;
        i.events.retain(|event| {
            if !matched
                && matches!(
                    event,
                    egui::Event::Key {
                        key: ev_key,
                        pressed: true,
                        modifiers,
                        ..
                    } if *ev_key == key && *modifiers == expected_mods
                )
            {
                matched = true;
                false
            } else {
                true
            }
        });
        matched
    })
}

fn collect_available_agents(view: &ControlView, chat: &HumanChatSnapshot) -> Vec<String> {
    let mut agents = Vec::new();
    let mut push = |name: &str| {
        if !name.is_empty() && !agents.iter().any(|existing| existing == name) {
            agents.push(name.to_owned());
        }
    };
    if let Some(active) = &view.active {
        push(&active.owner);
    }
    if let Some(ask) = &view.asking {
        push(&ask.owner);
    }
    for q in &view.queue {
        push(&q.owner);
    }
    for owner in &chat.known_agents {
        push(owner);
    }
    agents
}

pub fn show(
    ctx: &egui::Context,
    p: &Palette,
    view: &ControlView,
    pending_approval: Option<&PendingApprovalView>,
    chat: &HumanChatSnapshot,
    chat_ui: &mut AgentChatUiState,
    agent_connected: bool,
) -> Option<AgentControlAction> {
    if chat.awaiting_reply && !chat_ui.auto_opened_for_await {
        chat_ui.open = true;
        chat_ui.auto_opened_for_await = true;
        chat_ui.focus_input_next_frame = true;
    } else if !chat.awaiting_reply {
        chat_ui.auto_opened_for_await = false;
    }

    let shortcut_toggled = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::O));
    if shortcut_toggled {
        chat_ui.open = !chat_ui.open;
        if chat_ui.open {
            chat_ui.focus_input_next_frame = true;
        }
    }

    let available_agents = collect_available_agents(view, chat);
    if let Some(chosen) = &chat_ui.target_agent
        && !available_agents.iter().any(|a| a == chosen)
    {
        chat_ui.target_agent = None;
    }

    let quiet = view.active.is_none()
        && view.asking.is_none()
        && view.queue.is_empty()
        && view.mode != HumanMode::Hold
        && pending_approval.is_none();

    let mut out = None;
    let toggle_hint = aurora_i18n::tr!("agent-chat-toggle-hint", shortcut = TOGGLE_SHORTCUT_LABEL);

    // Stay completely hidden when idle, closed, no agent is connected, and no
    // unread replies are waiting for the human operator.
    if quiet && !chat_ui.open && !agent_connected && chat.unread_for_human == 0 {
        return None;
    }

    // Compact subtle pill when an agent is connected (or has unread replies)
    // and the chat drawer is closed.
    if quiet && !chat_ui.open {
        egui::Area::new(egui::Id::unique("agent_control_bar"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 44.0))
            .constrain(true)
            .show(ctx, |ui| {
                widgets::overlay(ui, p, egui::Margin::symmetric(6, 4), |ui| {
                    ui.horizontal(|ui| {
                        let resp = action_button(
                            ui,
                            p,
                            "message-circle-filled",
                            aurora_i18n::tr!("agent-chat-toggle"),
                            ActionKind::Flat,
                            PILL_BUTTON,
                        )
                        .on_hover_text(toggle_hint.clone());
                        if resp.clicked() {
                            chat_ui.open = true;
                            chat_ui.focus_input_next_frame = true;
                        }
                        if chat.unread_for_human > 0 {
                            let badge_anchor = egui::pos2(resp.rect.right() - 2.0, resp.rect.top() + 2.0);
                            UnreadCount::new(chat.unread_for_human, CountSize::Bar).paint(ui.painter(), p, badge_anchor, Align2::RIGHT_TOP);
                        }
                    });
                });
            });
        return None;
    }

    egui::Area::new(egui::Id::unique("agent_control_bar"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 44.0))
        .constrain(true)
        .show(ctx, |ui| {
            widgets::overlay(ui, p, egui::Margin::same(12), |ui| {
                ui.set_width(WIDTH);
                if !quiet {
                    draw_lease_and_approval_section(ctx, ui, p, view, pending_approval, &mut out);
                    widgets::divider(ui, p);
                }

                draw_agent_chat_section(ui, p, chat, &available_agents, chat_ui, &toggle_hint, &mut out);
            });
        });

    out
}

fn draw_lease_and_approval_section(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    p: &Palette,
    view: &ControlView,
    pending_approval: Option<&PendingApprovalView>,
    out: &mut Option<AgentControlAction>,
) {
    if let Some(req) = pending_approval {
        bounded_heading(
            ctx,
            ui,
            "agent_control_approval_heading",
            aurora_i18n::tr!("agent-control-approval", tool = req.tool.clone()),
            13.5,
            p.ink,
        );
        let summary = localized_approval_summary(&req.reason);
        if !summary.is_empty() {
            bounded_label(ui, "agent_control_approval_summary", summary, 12.0, p.ink);
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if action_button(ui, p, "check", aurora_i18n::tr!("agent-control-allow"), ActionKind::Primary, BUTTON).clicked() {
                *out = Some(AgentControlAction::ApproveAction(req.id.clone()));
            }
            if action_button(ui, p, "clock", aurora_i18n::tr!("agent-control-not-now"), ActionKind::Flat, BUTTON).clicked() {
                *out = Some(AgentControlAction::DenyAction(req.id.clone()));
            }
        });
        if view.asking.is_some() || view.active.is_some() || view.mode == HumanMode::Hold {
            widgets::divider(ui, p);
        }
    }
    if let Some(ask) = &view.asking {
        bounded_heading(
            ctx,
            ui,
            "agent_control_asks_heading",
            aurora_i18n::tr!("agent-control-asks", agent = ask.owner.clone()),
            14.0,
            p.ink,
        );
        let purpose = if ask.purpose.is_empty() {
            aurora_i18n::tr!("agent-control-no-purpose").to_owned()
        } else {
            ask.purpose.clone()
        };
        bounded_label(ui, "agent_control_ask_purpose", purpose, 12.5, p.ink);
        ui.label(
            RichText::new(aurora_i18n::tr!("agent-control-minutes", minutes = minutes(ask.ttl_seconds)))
                .size(11.5)
                .color(p.muted),
        );
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if action_button(ui, p, "check", aurora_i18n::tr!("agent-control-allow"), ActionKind::Primary, BUTTON).clicked() {
                *out = Some(AgentControlAction::Allow(ask.owner.clone()));
            }
            if action_button(ui, p, "clock", aurora_i18n::tr!("agent-control-not-now"), ActionKind::Flat, BUTTON).clicked() {
                *out = Some(AgentControlAction::NotNow(ask.owner.clone()));
            }
        });
        if let Some(secs) = view.asking_auto_in_secs {
            let msg = if view.ask_deny_on_timeout {
                aurora_i18n::tr!("agent-control-deny-in", seconds = secs.to_string())
            } else {
                aurora_i18n::tr!("agent-control-auto-in", seconds = secs.to_string())
            };
            ui.label(RichText::new(msg).size(11.0).color(p.muted_dim));
        }
        widgets::divider(ui, p);
    } else if let Some(active) = &view.active {
        let take_back_label = aurora_i18n::tr!("agent-control-take-back");
        let take_back_w = widgets::action_button_width(ui, "hand-stop", take_back_label);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width((WIDTH - take_back_w - 12.0).max(160.0));
                bounded_heading(
                    ctx,
                    ui,
                    "agent_control_working_heading",
                    aurora_i18n::tr!("agent-control-working", agent = active.owner.clone()),
                    13.5,
                    p.ink,
                );
                if !active.purpose.is_empty() {
                    bounded_label(ui, "agent_control_active_purpose", active.purpose.clone(), 12.0, p.ink);
                }
                ui.label(
                    RichText::new(aurora_i18n::tr!("agent-control-left", minutes = minutes(active.remaining_seconds)))
                        .size(11.0)
                        .color(p.muted),
                );
            });
            if action_button(ui, p, "hand-stop", take_back_label, ActionKind::Danger, BUTTON)
                .on_hover_text(aurora_i18n::tr!("agent-control-take-back-hint"))
                .clicked()
            {
                *out = Some(AgentControlAction::TakeBack);
            }
        });
        widgets::divider(ui, p);
    } else if view.mode == HumanMode::Hold {
        ui.label(heading(ctx, aurora_i18n::tr!("agent-control-held"), 13.0, p.ink));
    }
    let waiting: Vec<&str> = view
        .queue
        .iter()
        .filter(|q| view.asking.as_ref().is_none_or(|a| a.owner != q.owner))
        .map(|q| q.owner.as_str())
        .collect();
    if !waiting.is_empty() {
        bounded_label(
            ui,
            "agent_control_waiting",
            aurora_i18n::tr!("agent-control-waiting", agents = waiting.join(", ")),
            11.5,
            p.muted,
        );
    }
    ui.horizontal(|ui| {
        for (mode, label) in [
            (HumanMode::Ask, aurora_i18n::tr!("agent-control-mode-ask")),
            (HumanMode::Auto, aurora_i18n::tr!("agent-control-mode-auto")),
            (HumanMode::Hold, aurora_i18n::tr!("agent-control-mode-hold")),
        ] {
            if ui.selectable_label(view.mode == mode, label).clicked() && view.mode != mode {
                *out = Some(AgentControlAction::Mode(mode));
            }
        }
    });
}

fn draw_agent_chat_section(
    ui: &mut egui::Ui,
    p: &Palette,
    chat: &HumanChatSnapshot,
    available_agents: &[String],
    chat_ui: &mut AgentChatUiState,
    toggle_hint: &str,
    out: &mut Option<AgentControlAction>,
) {
    ui.horizontal(|ui| {
        let icon = if chat_ui.open { "chevron-up" } else { "chevron-down" };
        let toggle = action_button(
            ui,
            p,
            icon,
            aurora_i18n::tr!("agent-chat-title"),
            ActionKind::Flat,
            Vec2::new(136.0, 22.0),
        )
        .on_hover_text(toggle_hint);
        if toggle.clicked() {
            chat_ui.open = !chat_ui.open;
            if chat_ui.open {
                chat_ui.focus_input_next_frame = true;
            }
        }
        if !chat_ui.open && chat.unread_for_human > 0 {
            let anchor = egui::pos2(toggle.rect.right() + 6.0, toggle.rect.center().y);
            UnreadCount::new(chat.unread_for_human, CountSize::Bar).paint(ui.painter(), p, anchor, Align2::LEFT_CENTER);
        }
        if chat_ui.open && !chat.messages.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if action_button(
                    ui,
                    p,
                    "trash-filled",
                    aurora_i18n::tr!("agent-chat-clear"),
                    ActionKind::Flat,
                    CLEAR_BUTTON,
                )
                .clicked()
                {
                    chat_ui.error = None;
                    *out = Some(AgentControlAction::ClearChat);
                }
            });
        }
    });

    if !chat_ui.open {
        return;
    }

    ui.add_space(6.0);

    if chat.awaiting_reply {
        let prompt = match &chat.awaiting_owner {
            Some(owner) => aurora_i18n::tr!("agent-chat-waiting", agent = owner.clone()).to_owned(),
            None => aurora_i18n::tr!("agent-chat-waiting-generic").to_owned(),
        };
        widgets::notice(ui, p, NoticeKind::Question, |ui| {
            ui.label(RichText::new(prompt).size(12.0).strong().color(p.ink));
        });
        ui.add_space(6.0);
    }

    widgets::surface(ui, p, |ui| {
        ui.set_width((WIDTH - 24.0).max(160.0));
        if chat.messages.is_empty() {
            ui.add(egui::Label::new(RichText::new(aurora_i18n::tr!("agent-chat-empty")).size(11.5).color(p.muted)).wrap());
        } else {
            super::scroll_area::ScrollArea::vertical()
                .id_salt("agent_chat_transcript")
                .max_height(TRANSCRIPT_MAX_HEIGHT)
                .auto_shrink([false, true])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for (idx, msg) in chat.messages.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(6.0);
                        }
                        let (author_label, author_color) = match &msg.author {
                            ChatAuthor::Human => {
                                let label = match &msg.target_agent {
                                    Some(target) => aurora_i18n::tr!("agent-chat-you-to", agent = target.clone()).to_owned(),
                                    None => aurora_i18n::tr!("agent-chat-you").to_owned(),
                                };
                                (label, p.teal)
                            }
                            ChatAuthor::Agent { owner } => (owner.clone(), p.violet_light),
                        };
                        ui.label(RichText::new(author_label).size(11.5).strong().color(author_color));
                        ui.add(
                            egui::Label::new(RichText::new(&msg.text).size(12.0).color(p.ink))
                                .wrap()
                                .selectable(true),
                        );
                    }
                });
        }
    });

    ui.add_space(6.0);

    if available_agents.len() >= 2 {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(aurora_i18n::tr!("agent-chat-to")).size(11.5).color(p.muted));
            if ui
                .selectable_label(chat_ui.target_agent.is_none(), aurora_i18n::tr!("agent-chat-all-agents"))
                .clicked()
            {
                chat_ui.target_agent = None;
            }
            for agent in available_agents {
                if ui
                    .selectable_label(chat_ui.target_agent.as_deref() == Some(agent.as_str()), agent)
                    .clicked()
                {
                    chat_ui.target_agent = Some(agent.clone());
                }
            }
        });
        ui.add_space(4.0);
    }

    let mut submit = false;
    ui.horizontal(|ui| {
        let input_w = (WIDTH - SEND_BUTTON.x - 8.0).max(120.0);
        let input_id = ui.make_persistent_id("agent_chat_input");
        let has_focus = ui.memory(|m| m.has_focus(input_id));
        if has_focus {
            if consume_exact_key(ui, egui::Key::Enter, egui::Modifiers::NONE) {
                submit = true;
                chat_ui.focus_input_next_frame = true;
            } else if consume_exact_key(ui, egui::Key::Escape, egui::Modifiers::NONE) {
                ui.memory_mut(|m| m.surrender_focus(input_id));
            }
        }
        let resp = ui
            .vertical(|ui| {
                ui.set_width(input_w);
                super::scroll_area::ScrollArea::vertical()
                    .id_salt("agent_chat_input_scroll")
                    .max_height(INPUT_MAX_HEIGHT)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        widgets::text_field(ui, true, &mut chat_ui.draft, |buf, ui| {
                            egui::TextEdit::multiline(buf)
                                .id(input_id)
                                .desired_width(ui.available_width())
                                .desired_rows(1)
                                .lock_focus(true)
                                .hint_text(aurora_i18n::tr!("agent-chat-placeholder"))
                        })
                    })
                    .inner
            })
            .inner;
        if chat_ui.focus_input_next_frame {
            resp.request_focus();
            chat_ui.focus_input_next_frame = false;
        }
        if action_button(
            ui,
            p,
            "send-filled",
            aurora_i18n::tr!("agent-chat-send"),
            ActionKind::Primary,
            SEND_BUTTON,
        )
        .clicked()
        {
            submit = true;
        }
    });

    if submit {
        let trimmed = chat_ui.draft.trim();
        if trimmed.len() > MAX_HUMAN_CHAT_MESSAGE_BYTES {
            chat_ui.error = Some(aurora_i18n::tr!("agent-chat-too-long", max = MAX_HUMAN_CHAT_MESSAGE_BYTES.to_string()).to_owned());
        } else if !trimmed.is_empty() {
            let text = trimmed.to_owned();
            let target_agent = chat_ui.target_agent.clone();
            chat_ui.draft.clear();
            chat_ui.error = None;
            *out = Some(AgentControlAction::SendMessage { text, target_agent });
        }
    }

    if let Some(err) = &chat_ui.error {
        ui.add_space(4.0);
        ui.label(RichText::new(err).size(11.5).color(p.danger));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use aurora_mcp::LeaseSnapshot;

    fn idle_view() -> ControlView {
        ControlView {
            mode: HumanMode::Ask,
            active: None,
            asking: None,
            asking_auto_in_secs: None,
            ask_deny_on_timeout: false,
            queue: Vec::new(),
        }
    }

    fn empty_chat() -> HumanChatSnapshot {
        HumanChatSnapshot {
            messages: Vec::new(),
            unread_for_human: 0,
            awaiting_reply: false,
            awaiting_owner: None,
            known_agents: Vec::new(),
        }
    }

    fn run_frame_with_connected(
        ctx: &egui::Context,
        p: &Palette,
        events: Vec<egui::Event>,
        view: &ControlView,
        chat: &HumanChatSnapshot,
        chat_ui: &mut AgentChatUiState,
        agent_connected: bool,
    ) -> (Option<AgentControlAction>, usize) {
        let mut action = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            action = show(ui.ctx(), p, view, None, chat, chat_ui, agent_connected);
        });
        let shape_count = out.shapes.len();
        out.textures_delta.clear();
        (action, shape_count)
    }

    fn run_frame(
        ctx: &egui::Context,
        p: &Palette,
        events: Vec<egui::Event>,
        view: &ControlView,
        chat: &HumanChatSnapshot,
        chat_ui: &mut AgentChatUiState,
    ) -> Option<AgentControlAction> {
        run_frame_with_connected(ctx, p, events, view, chat, chat_ui, true).0
    }

    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn awaiting_reply_auto_opens_drawer_and_claims_keyboard_for_submit() {
        let ctx = egui::Context::default();
        let p = Theme::default().palette();
        let view = idle_view();
        let mut chat = empty_chat();
        let mut ui_state = AgentChatUiState::default();

        // Idle & closed stays closed.
        let _ = run_frame(&ctx, &p, vec![], &view, &chat, &mut ui_state);
        assert!(!ui_state.open);

        // Agent asks a question -> drawer auto-opens and requests input focus.
        chat.awaiting_reply = true;
        chat.awaiting_owner = Some("builder".into());
        let _ = run_frame(&ctx, &p, vec![], &view, &chat, &mut ui_state);
        assert!(ui_state.open);
        assert!(ui_state.auto_opened_for_await);

        // Next frame: input has focus so world movement keys (WASD) are suppressed.
        let _ = run_frame(&ctx, &p, vec![egui::Event::Text("go north".into())], &view, &chat, &mut ui_state);
        assert!(ctx.egui_wants_keyboard_input(), "typing in agent chat must block world WASD");
        assert_eq!(ui_state.draft, "go north");

        // Pressing Enter emits SendMessage and clears draft.
        let act = run_frame(
            &ctx,
            &p,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            &view,
            &chat,
            &mut ui_state,
        );
        assert!(matches!(act, Some(AgentControlAction::SendMessage { ref text, target_agent: None }) if text == "go north"));
        assert!(ui_state.draft.is_empty());
    }

    #[test]
    fn shortcut_toggles_drawer_and_multiline_shift_enter_escape_work() {
        let ctx = egui::Context::default();
        let p = Theme::default().palette();
        let view = idle_view();
        let chat = empty_chat();
        let mut ui_state = AgentChatUiState::default();

        let toggle_chord = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;

        // Closed -> Ctrl+Shift+O opens drawer and focuses input next frame.
        let _ = run_frame(&ctx, &p, vec![key_event(egui::Key::O, toggle_chord)], &view, &chat, &mut ui_state);
        assert!(ui_state.open);
        let _ = run_frame(&ctx, &p, vec![], &view, &chat, &mut ui_state);
        assert!(ctx.egui_wants_keyboard_input());

        // Type first line, press Shift+Enter for newline, type second line.
        let act = run_frame(
            &ctx,
            &p,
            vec![
                egui::Event::Text("line 1".into()),
                key_event(egui::Key::Enter, egui::Modifiers::SHIFT),
                egui::Event::Text("line 2".into()),
            ],
            &view,
            &chat,
            &mut ui_state,
        );
        assert!(act.is_none(), "Shift+Enter should insert a newline, not submit");
        assert_eq!(ui_state.draft, "line 1\nline 2");

        // Plain Enter submits multi-line text.
        let act = run_frame(
            &ctx,
            &p,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            &view,
            &chat,
            &mut ui_state,
        );
        assert!(matches!(act, Some(AgentControlAction::SendMessage { ref text, .. }) if text == "line 1\nline 2"));
        assert!(ui_state.draft.is_empty());

        // Escape surrenders focus back to the world.
        let _ = run_frame(
            &ctx,
            &p,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            &view,
            &chat,
            &mut ui_state,
        );
        assert!(!ctx.egui_wants_keyboard_input(), "Escape should surrender input focus");

        // Ctrl+Shift+O closes the drawer again.
        let _ = run_frame(&ctx, &p, vec![key_event(egui::Key::O, toggle_chord)], &view, &chat, &mut ui_state);
        assert!(!ui_state.open);
    }

    #[test]
    fn target_agent_selector_attaches_chosen_agent_and_resets_if_gone() {
        let ctx = egui::Context::default();
        let p = Theme::default().palette();
        let view = ControlView {
            mode: HumanMode::Auto,
            active: Some(LeaseSnapshot {
                lease_id: "l1".into(),
                owner: "builder".into(),
                purpose: "build".into(),
                ttl_seconds: 300,
                remaining_seconds: 300,
                expires_at_unix_ms: 0,
                rollback_count: 0,
            }),
            asking: None,
            asking_auto_in_secs: None,
            ask_deny_on_timeout: false,
            queue: Vec::new(),
        };
        let mut chat = empty_chat();
        chat.known_agents = vec!["builder".into(), "inspector".into()];
        let mut ui_state = AgentChatUiState {
            open: true,
            draft: "check north wall".into(),
            target_agent: Some("inspector".into()),
            focus_input_next_frame: true,
            ..Default::default()
        };

        let _ = run_frame(&ctx, &p, vec![], &view, &chat, &mut ui_state);
        let act = run_frame(
            &ctx,
            &p,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            &view,
            &chat,
            &mut ui_state,
        );
        assert!(
            matches!(
                act,
                Some(AgentControlAction::SendMessage { ref text, target_agent: Some(ref target) })
                if text == "check north wall" && target == "inspector"
            ),
            "expected targeted SendMessage for inspector"
        );

        // If inspector disappears, target_agent resets to None ("All agents").
        chat.known_agents = vec!["builder".into()];
        let _ = run_frame(&ctx, &p, vec![], &view, &chat, &mut ui_state);
        assert_eq!(ui_state.target_agent, None);
    }

    #[test]
    fn oversized_message_sets_inline_error_instead_of_sending() {
        let ctx = egui::Context::default();
        let p = Theme::default().palette();
        let view = idle_view();
        let chat = empty_chat();
        let mut ui_state = AgentChatUiState {
            open: true,
            draft: "x".repeat(MAX_HUMAN_CHAT_MESSAGE_BYTES + 10),
            focus_input_next_frame: true,
            ..Default::default()
        };

        let _ = run_frame(&ctx, &p, vec![], &view, &chat, &mut ui_state);
        let act = run_frame(
            &ctx,
            &p,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            &view,
            &chat,
            &mut ui_state,
        );
        assert!(act.is_none());
        assert!(ui_state.error.is_some());
    }

    #[test]
    fn idle_pill_is_hidden_when_no_agent_is_connected_and_shown_on_connect_or_unread() {
        let ctx = egui::Context::default();
        let p = Theme::default().palette();
        let view = idle_view();
        let mut chat = empty_chat();
        let mut ui_state = AgentChatUiState::default();

        // No agent connected, no unread, closed -> nothing drawn at all.
        let (_, shapes_disconnected) = run_frame_with_connected(&ctx, &p, vec![], &view, &chat, &mut ui_state, false);
        assert_eq!(
            shapes_disconnected, 0,
            "idle Agent pill must stay hidden when no agent is connected"
        );

        // Agent connects -> compact Agent pill appears.
        let (_, shapes_connected) = run_frame_with_connected(&ctx, &p, vec![], &view, &chat, &mut ui_state, true);
        assert!(shapes_connected > 0, "idle Agent pill should appear once an agent is connected");

        // Agent disconnects -> pill hides again.
        let (_, shapes_after_disconnect) = run_frame_with_connected(&ctx, &p, vec![], &view, &chat, &mut ui_state, false);
        assert_eq!(shapes_after_disconnect, 0, "idle Agent pill should hide again after disconnect");

        // Unread reply while disconnected -> pill stays visible so the human does not miss it.
        chat.unread_for_human = 1;
        let (_, shapes_unread) = run_frame_with_connected(&ctx, &p, vec![], &view, &chat, &mut ui_state, false);
        assert!(shapes_unread > 0, "Agent pill should stay visible while unread replies remain");
        chat.unread_for_human = 0;

        // Manual shortcut (Ctrl+Shift+O) still opens and closes the drawer when disconnected.
        let toggle_chord = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        let (_, shapes_opened) = run_frame_with_connected(
            &ctx,
            &p,
            vec![key_event(egui::Key::O, toggle_chord)],
            &view,
            &chat,
            &mut ui_state,
            false,
        );
        assert!(ui_state.open);
        assert!(shapes_opened > 0);

        let (_, shapes_reclosed) = run_frame_with_connected(
            &ctx,
            &p,
            vec![key_event(egui::Key::O, toggle_chord)],
            &view,
            &chat,
            &mut ui_state,
            false,
        );
        assert!(!ui_state.open);
        assert_eq!(shapes_reclosed, 0, "closing drawer while disconnected should hide the pill again");
    }
}
