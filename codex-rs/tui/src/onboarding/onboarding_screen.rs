//! Directory trust and provider guidance during startup and folder navigation.

use codex_app_server_client::AppServerEvent;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::RequestId;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::prelude::Widget;
use ratatui::style::Color;
use ratatui::widgets::Clear;
use ratatui::widgets::WidgetRef;

use crate::app_server_session::AppServerSession;
use crate::config_update::format_config_error;
use crate::config_update::replace_config_value;
use crate::config_update::write_trusted_project;
use crate::key_hint::KeyBindingListExt;
use crate::onboarding::bedrock::BedrockState;
use crate::onboarding::keys;
use crate::onboarding::trust_directory::TrustDirectorySelection;
use crate::onboarding::trust_directory::TrustDirectoryWidget;
use crate::startup_draft::StartupCancelled;
use crate::terminal_program_status::StartupDialog;
use crate::tui::FrameRequester;
use crate::tui::MouseCapture;
use crate::tui::Tui;
use crate::tui::TuiEvent;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use std::ops::ControlFlow;
use uuid::Uuid;

#[path = "directory_trust.rs"]
mod directory_trust;
pub(crate) use directory_trust::DirectoryTrustOptions;
pub(crate) use directory_trust::check_directory_trust;

#[allow(clippy::large_enum_variant)]
enum Step {
    GatewayDevice(codex_app_server_protocol::GatewayOAuthPrompt),
    TrustDirectory(TrustDirectoryWidget),
    GovCloudGuidance {
        state: BedrockState,
        acknowledged: bool,
    },
}

pub(crate) trait KeyboardHandler {
    fn handle_key_event(&mut self, key_event: KeyEvent);
    fn handle_paste(&mut self, _pasted: String) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    InProgress,
    Complete,
}

pub(crate) trait StepStateProvider {
    fn get_step_state(&self) -> StepState;
}

pub(crate) struct OnboardingScreen {
    request_frame: FrameRequester,
    steps: Vec<Step>,
    remote_trust_key: Option<String>,
    is_done: bool,
    should_exit: bool,
}

#[derive(Default)]
pub(crate) struct OnboardingResult {
    pub directory_trust_persisted: bool,
    pub should_exit: bool,
}

impl OnboardingScreen {
    fn current_steps_mut(&mut self) -> Vec<&mut Step> {
        let mut out: Vec<&mut Step> = Vec::new();
        for step in self.steps.iter_mut() {
            match step.get_step_state() {
                StepState::Complete => out.push(step),
                StepState::InProgress => {
                    out.push(step);
                    break;
                }
            }
        }
        out
    }

    fn current_steps(&self) -> Vec<&Step> {
        let mut out: Vec<&Step> = Vec::new();
        for step in self.steps.iter() {
            match step.get_step_state() {
                StepState::Complete => out.push(step),
                StepState::InProgress => {
                    out.push(step);
                    break;
                }
            }
        }
        out
    }

    pub(crate) fn is_done(&self) -> bool {
        self.is_done
            || !self
                .steps
                .iter()
                .any(|step| matches!(step.get_step_state(), StepState::InProgress))
    }

    pub fn should_exit(&self) -> bool {
        self.should_exit
    }

    /// Check whether the first unfinished onboarding step can grant directory trust.
    fn is_trust_step_active(&self) -> bool {
        self.steps
            .iter()
            .find(|step| matches!(step.get_step_state(), StepState::InProgress))
            .is_some_and(|step| matches!(step, Step::TrustDirectory(_)))
    }
}

impl KeyboardHandler for OnboardingScreen {
    /// Route keys to the active onboarding step.
    fn handle_key_event(&mut self, key_event: KeyEvent) {
        if !matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }
        let should_quit = key_event.kind == KeyEventKind::Press
            && (keys::QUIT.is_pressed(key_event)
                || matches!(self.steps.as_slice(), [Step::GatewayDevice(_)])
                    && keys::CANCEL.is_pressed(key_event));
        if should_quit {
            if self.is_trust_step_active()
                || self.steps.iter().any(|step| {
                    matches!(step, Step::GovCloudGuidance { .. } | Step::GatewayDevice(_))
                })
            {
                self.should_exit = true;
            }
            self.is_done = true;
        } else {
            if let Some(active_step) = self.current_steps_mut().into_iter().last() {
                active_step.handle_key_event(key_event);
            }
            if self.steps.iter().any(|step| {
                if let Step::TrustDirectory(widget) = step {
                    widget.should_quit()
                } else {
                    false
                }
            }) {
                self.should_exit = true;
                self.is_done = true;
            }
        }
        self.request_frame.schedule_frame();
    }

    fn handle_paste(&mut self, pasted: String) {
        if pasted.is_empty() {
            return;
        }

        if let Some(active_step) = self.current_steps_mut().into_iter().last() {
            active_step.handle_paste(pasted);
        }
        self.request_frame.schedule_frame();
    }
}

impl WidgetRef for &OnboardingScreen {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        Clear.render(area, buf);
        // Render steps top-to-bottom, measuring each step's height dynamically.
        let mut y = area.y;
        let bottom = area.y.saturating_add(area.height);
        let width = area.width;

        // Helper to scan a temporary buffer and return number of used rows.
        fn used_rows(tmp: &Buffer, width: u16, height: u16) -> u16 {
            if width == 0 || height == 0 {
                return 0;
            }
            let mut last_non_empty: Option<u16> = None;
            for yy in 0..height {
                let mut any = false;
                for xx in 0..width {
                    let cell = &tmp[(xx, yy)];
                    let has_symbol = !cell.symbol().trim().is_empty();
                    let has_style = cell.fg != Color::Reset
                        || cell.bg != Color::Reset
                        || !cell.modifier.is_empty();
                    if has_symbol || has_style {
                        any = true;
                        break;
                    }
                }
                if any {
                    last_non_empty = Some(yy);
                }
            }
            last_non_empty.map(|v| v + 2).unwrap_or(0)
        }

        let mut i = 0usize;
        let current_steps = self.current_steps();

        while i < current_steps.len() && y < bottom {
            let step = &current_steps[i];
            let max_h = bottom.saturating_sub(y);
            if max_h == 0 || width == 0 {
                break;
            }
            let scratch_area = Rect::new(0, 0, width, max_h);
            let mut scratch = Buffer::empty(scratch_area);
            step.render_ref(scratch_area, &mut scratch);
            let h = used_rows(&scratch, width, max_h).min(max_h);
            if h > 0 {
                let target = Rect {
                    x: area.x,
                    y,
                    width,
                    height: h,
                };
                Clear.render(target, buf);
                step.render_ref(target, buf);
                y = y.saturating_add(h);
            }
            i += 1;
        }
    }
}

impl KeyboardHandler for Step {
    fn handle_key_event(&mut self, key_event: KeyEvent) {
        match self {
            Step::GatewayDevice(_) => {}
            Step::TrustDirectory(widget) => widget.handle_key_event(key_event),
            Step::GovCloudGuidance {
                state,
                acknowledged,
            } => {
                *acknowledged = state.handle_guidance_key_event(&key_event);
            }
        }
    }

    fn handle_paste(&mut self, pasted: String) {
        match self {
            Step::GovCloudGuidance { .. } | Step::GatewayDevice(_) => {}
            Step::TrustDirectory(widget) => widget.handle_paste(pasted),
        }
    }
}

impl StepStateProvider for Step {
    fn get_step_state(&self) -> StepState {
        match self {
            Step::GatewayDevice(_) => StepState::InProgress,
            Step::TrustDirectory(w) => w.get_step_state(),
            Step::GovCloudGuidance { acknowledged, .. } => {
                if *acknowledged {
                    StepState::Complete
                } else {
                    StepState::InProgress
                }
            }
        }
    }
}

impl WidgetRef for Step {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        match self {
            Step::GatewayDevice(prompt) => render_gateway_device_prompt(prompt, area, buf),
            Step::TrustDirectory(widget) => {
                widget.render_ref(area, buf);
            }
            Step::GovCloudGuidance { state, .. } => state.render(area, buf, /*error*/ None),
        }
    }
}

pub(crate) fn render_gateway_device_prompt(
    prompt: &codex_app_server_protocol::GatewayOAuthPrompt,
    area: Rect,
    buf: &mut Buffer,
) {
    use ratatui::style::Stylize;
    use ratatui::text::Line;
    use ratatui::widgets::Paragraph;
    use ratatui::widgets::Wrap;
    let lines = vec![
        Line::from("Sign in to your configured gateway"),
        Line::from("Open this link in your browser:"),
        Line::from(prompt.verification_url.clone())
            .cyan()
            .underlined(),
        Line::from(format!("Enter this one-time code: {}", prompt.user_code)),
        Line::from("Esc to cancel"),
    ];
    Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .render(area, buf);
    crate::terminal_hyperlinks::mark_url_hyperlink(buf, area, &prompt.verification_url);
}

pub(crate) async fn run_gateway_device_login(
    tui: &mut Tui,
    server: &mut AppServerSession,
    prompt: codex_app_server_protocol::GatewayOAuthPrompt,
) -> Result<()> {
    let screen = OnboardingScreen {
        request_frame: tui.frame_requester(),
        steps: vec![Step::GatewayDevice(prompt)],
        remote_trust_key: None,
        is_done: false,
        should_exit: false,
    };
    let result = run_onboarding_screen(screen, None, Some(server), tui)
        .await
        .and_then(|result| {
            if result.should_exit {
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into())
            } else {
                Ok(())
            }
        });
    if result.is_err() {
        crate::device_login::cancel(server).await;
    }
    result
}

pub(crate) async fn run_gov_cloud_guidance(tui: &mut Tui) -> Result<()> {
    let screen = OnboardingScreen {
        request_frame: tui.frame_requester(),
        steps: vec![Step::GovCloudGuidance {
            state: BedrockState::guidance(),
            acknowledged: false,
        }],
        remote_trust_key: None,
        is_done: false,
        should_exit: false,
    };
    let result = run_onboarding_screen(
        screen, /*app_server_request_handle*/ None, /*app_server*/ None, tui,
    )
    .await?;
    if result.should_exit {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into());
    }
    Ok(())
}

async fn run_onboarding_screen(
    onboarding_screen: OnboardingScreen,
    app_server_request_handle: Option<AppServerRequestHandle>,
    app_server: Option<&mut AppServerSession>,
    tui: &mut Tui,
) -> Result<OnboardingResult> {
    // Use the onboarding input policy for folder consent and provider guidance.
    let previous_input = tui.mouse_capture;
    let result = match tui.set_mouse_capture(MouseCapture::Disabled) {
        Ok(()) => {
            run_onboarding_screen_inner(
                onboarding_screen,
                app_server_request_handle,
                app_server,
                tui,
            )
            .await
        }
        Err(error) => Err(error.into()),
    };
    let restore = tui.set_mouse_capture(previous_input);
    result.and_then(|result| restore.map(|()| result).map_err(Into::into))
}

// A queued confirmation must not accept a disconnected folder, even when opening
// restricted would complete without an RPC. Leave the disconnect event for the app.
async fn folder_input(
    closed: impl Future<Output = ()>,
    input: impl Future<Output = Option<TuiEvent>>,
) -> ControlFlow<(), Option<TuiEvent>> {
    tokio::select! {
        biased;
        () = closed => ControlFlow::Break(()),
        event = input => ControlFlow::Continue(event),
    }
}

async fn run_onboarding_screen_inner(
    mut onboarding_screen: OnboardingScreen,
    app_server_request_handle: Option<AppServerRequestHandle>,
    mut app_server: Option<&mut AppServerSession>,
    tui: &mut Tui,
) -> Result<OnboardingResult> {
    use tokio_stream::StreamExt;
    let mut directory_trust_persisted = false;

    tui.draw(u16::MAX, |frame| {
        frame.render_widget_ref(&onboarding_screen, frame.area());
    })?;

    tui.discard_pending_input_before_interactive_screen()?;
    let mut tui_events = tui.input_stream();
    let mut trust_step_was_active = onboarding_screen.is_trust_step_active();

    let folder_connection = match (
        &app_server_request_handle,
        onboarding_screen.steps.as_slice(),
    ) {
        (Some(AppServerRequestHandle::Remote(handle)), [Step::TrustDirectory(_)]) => Some(handle),
        _ => None,
    };

    while !onboarding_screen.is_done() {
        tui_events
            .dialog_status
            .set(trust_step_was_active.then_some(StartupDialog::Trust));
        tokio::select! {
            event = async {
                let input = tui_events.next();
                match folder_connection {
                    Some(handle) => folder_input(handle.closed(), input).await,
                    None => ControlFlow::Continue(input.await),
                }
            } => {
                let ControlFlow::Continue(event) = event else {
                    tui.discard_pending_input_before_interactive_screen()?;
                    return Ok(OnboardingResult {
                        should_exit: true,
                        ..Default::default()
                    });
                };
                if let Some(event) = event {
                    tui.screen_size_for_event(&event)?;
                    match event {
                        TuiEvent::Key(key_event) => {
                            let key_event = crate::key_hint::base_layout_shortcut(key_event).unwrap_or(key_event);
                            onboarding_screen.handle_key_event(key_event);
                            if !directory_trust_persisted {
                                directory_trust_persisted = persist_selected_trust(
                                    &mut onboarding_screen,
                                    app_server_request_handle.clone(),
                                )
                                .await;
                            }
                        }
                        TuiEvent::Paste(text) => {
                            onboarding_screen.handle_paste(text);
                        }
                        TuiEvent::Draw
                        | TuiEvent::Resume
                        | TuiEvent::Resize(_)
                        | TuiEvent::FocusGained
                        | TuiEvent::FocusLost => {
                            tui.draw(u16::MAX, |frame| {
                                frame.render_widget_ref(&onboarding_screen, frame.area());
                            })?;
                        }
                        TuiEvent::Mouse(_) => {}
                    }
                } else {
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into());
                }
            }
            event = async {
                match app_server.as_mut() {
                    Some(app_server) => app_server.next_event().await,
                    None => None,
                }
            }, if app_server.is_some() => {
                let Some(event) = event else {
                    return Err(color_eyre::eyre::eyre!(super::SETUP_CONNECTION_LOST));
                };
                if let (Some(server), [Step::GatewayDevice(prompt)]) = (app_server.as_deref(), onboarding_screen.steps.as_slice()) {
                    onboarding_screen.is_done = crate::device_login::handle_event_during_device_login(
                        prompt, event.event, &server.request_handle(),
                    ).await?;
                } else {
                    match event.event {
                        AppServerEvent::ServerNotification(_) => {},
                        AppServerEvent::Disconnected { message } => return Err(color_eyre::eyre::eyre!(message)),
                        AppServerEvent::CloudInventoryChanged(_) | AppServerEvent::ThreadStreamReconnected(_) | AppServerEvent::ThreadStreamDisconnected(_) | AppServerEvent::Lagged { .. } | AppServerEvent::ServerRequest(_) => {},
                    }
                }
            }
        }

        discard_pending_input_on_trust_step_transition(
            &onboarding_screen,
            &mut trust_step_was_active,
            |onboarding_screen| {
                tui.draw(u16::MAX, |frame| {
                    frame.render_widget_ref(onboarding_screen, frame.area());
                })?;
                tui.discard_pending_input_before_interactive_screen()?;
                Ok(())
            },
        )?;
    }
    // Quit shortcuts end onboarding directly. Esc and Back cancel through the folder widget.
    if onboarding_screen.should_exit()
        && let [Step::TrustDirectory(widget)] = onboarding_screen.steps.as_slice()
        && widget.cancel == super::TrustCancelAction::StartupOverview
        && !widget.should_quit()
    {
        if !tui.is_alt_screen_active()
            && let Err(err) = tui.terminal.clear()
        {
            tracing::warn!(%err, "failed to clear the cancelled folder prompt");
        }
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into());
    }
    Ok(OnboardingResult {
        directory_trust_persisted,
        should_exit: onboarding_screen.should_exit(),
    })
}

/// Render a newly activated trust step before discarding keys from the preceding screen.
///
/// Once the step is active, preserve fresh navigation and confirmation input.
fn discard_pending_input_on_trust_step_transition(
    onboarding_screen: &OnboardingScreen,
    trust_step_was_active: &mut bool,
    render_and_discard: impl FnOnce(&OnboardingScreen) -> Result<()>,
) -> Result<()> {
    let trust_step_is_active = onboarding_screen.is_trust_step_active();
    if trust_step_is_active && !*trust_step_was_active {
        render_and_discard(onboarding_screen)?;
    }
    *trust_step_was_active = trust_step_is_active;
    Ok(())
}

async fn persist_selected_trust(
    onboarding_screen: &mut OnboardingScreen,
    request_handle: Option<AppServerRequestHandle>,
) -> bool {
    let Some((trust_step_index, trust_target)) = onboarding_screen
        .steps
        .iter()
        .enumerate()
        .find_map(|(index, step)| {
            if let Step::TrustDirectory(widget) = step
                && widget.selection == Some(TrustDirectorySelection::Trust)
                && !widget.restricted
            {
                return Some((index, widget.trust_target.clone()));
            }
            None
        })
    else {
        return false;
    };

    let result = match (
        request_handle,
        onboarding_screen.remote_trust_key.as_deref(),
    ) {
        (Some(request_handle), Some(project_key)) => {
            let project_key = project_key.replace('\\', "\\\\").replace('"', "\\\"");
            request_handle
                .request_typed::<serde_json::Value>(ClientRequest::ConfigBatchWrite {
                    request_id: RequestId::String(format!(
                        "tui-project-trust-write-{}",
                        Uuid::new_v4()
                    )),
                    params: ConfigBatchWriteParams {
                        edits: vec![replace_config_value(
                            format!("projects.\"{project_key}\".trust_level"),
                            serde_json::json!("trusted"),
                        )],
                        file_path: None,
                        expected_version: None,
                        reload_user_config: true,
                    },
                })
                .await
                .map(|_| ())
                .wrap_err("config/batchWrite failed while persisting remote project trust")
        }
        (Some(request_handle), None) => write_trusted_project(request_handle, &trust_target)
            .await
            .map(|_| ()),
        (None, _) => Err(color_eyre::eyre::eyre!("app server unavailable")),
    };

    match result {
        Ok(()) => true,
        Err(error) => {
            let error = format_config_error(&error);
            tracing::error!(
                "failed to persist trusted project state for {}: {error}",
                trust_target.display()
            );
            if let Step::TrustDirectory(widget) = &mut onboarding_screen.steps[trust_step_index] {
                widget.selection = None;
                widget.error = Some(format!(
                    "Failed to set trust for {}: {error}",
                    trust_target.display()
                ));
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::OnboardingScreen;
    use super::Step;
    use super::StepStateProvider;
    use super::discard_pending_input_on_trust_step_transition;
    use super::persist_selected_trust;
    use crate::onboarding::onboarding_screen::KeyboardHandler;
    use crate::onboarding::trust_directory::TrustDirectorySelection;
    use crate::onboarding::trust_directory::TrustDirectoryWidget;
    use crate::tui::FrameRequester;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;

    #[tokio::test]
    async fn folder_disconnect_wins_over_queued_enter() {
        let enter = super::TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let event =
            super::folder_input(std::future::ready(()), std::future::ready(Some(enter))).await;
        assert!(event.is_break());
    }

    #[test]
    fn buffered_enter_is_discarded_when_trust_step_becomes_active() {
        let mut onboarding_screen = OnboardingScreen {
            request_frame: FrameRequester::test_dummy(),
            steps: vec![Step::TrustDirectory(TrustDirectoryWidget {
                restricted: false,
                existing_task: false,
                cancel: super::super::trust_directory::TrustCancelAction::Quit,
                cwd: PathBuf::from("/workspace/project"),
                trust_target: PathBuf::from("/workspace/project"),
                show_windows_create_sandbox_hint: false,
                should_quit: false,
                selection: None,
                highlighted: TrustDirectorySelection::Trust,
                error: None,
            })],
            remote_trust_key: None,
            is_done: false,
            should_exit: false,
        };

        let mut buffered_keys = vec![KeyEvent::from(KeyCode::Enter)];
        let mut trust_step_was_active = false;
        let mut drain_count = 0;
        discard_pending_input_on_trust_step_transition(
            &onboarding_screen,
            &mut trust_step_was_active,
            |_| {
                drain_count += 1;
                buffered_keys.clear();
                Ok(())
            },
        )
        .expect("discard buffered trust input");
        for key in buffered_keys {
            onboarding_screen.handle_key_event(key);
        }

        assert!(onboarding_screen.is_trust_step_active());
        let Step::TrustDirectory(widget) = &onboarding_screen.steps[0] else {
            panic!("trust step should remain present");
        };
        assert_eq!(widget.selection, None);
        assert_eq!(widget.highlighted, TrustDirectorySelection::Trust);

        let mut navigation_keys = vec![KeyEvent::from(KeyCode::Down)];
        discard_pending_input_on_trust_step_transition(
            &onboarding_screen,
            &mut trust_step_was_active,
            |_| {
                drain_count += 1;
                navigation_keys.clear();
                Ok(())
            },
        )
        .expect("retain fresh trust navigation");
        assert_eq!(drain_count, 1);
        onboarding_screen.handle_key_event(navigation_keys.remove(0));
        let Step::TrustDirectory(widget) = &onboarding_screen.steps[0] else {
            panic!("trust step should remain present");
        };
        assert_eq!(widget.highlighted, TrustDirectorySelection::Quit);
        onboarding_screen.handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(onboarding_screen.should_exit());
    }

    #[tokio::test]
    async fn restricted_acceptance_and_cancellation_do_not_persist_trust() {
        for key in [KeyCode::Enter, KeyCode::Esc] {
            let mut screen = OnboardingScreen {
                request_frame: FrameRequester::test_dummy(),
                steps: vec![Step::TrustDirectory(TrustDirectoryWidget {
                    restricted: true,
                    existing_task: false,
                    cancel: super::super::trust_directory::TrustCancelAction::AgentsOverview,
                    cwd: PathBuf::from("/workspace/project"),
                    trust_target: PathBuf::from("/workspace/project"),
                    show_windows_create_sandbox_hint: false,
                    should_quit: false,
                    selection: None,
                    highlighted: TrustDirectorySelection::Trust,
                    error: None,
                })],
                remote_trust_key: Some("/workspace/project".to_string()),
                is_done: false,
                should_exit: false,
            };
            screen.handle_key_event(key.into());
            assert!(!persist_selected_trust(&mut screen, /*request_handle*/ None).await);
            assert!(screen.is_done());
            assert_eq!(screen.should_exit(), key == KeyCode::Esc);
            let Step::TrustDirectory(widget) = &screen.steps[0] else {
                panic!("trust step")
            };
            assert_eq!(widget.error, None);
        }
    }

    #[tokio::test]
    async fn trust_persistence_failure_keeps_trust_step_in_progress() {
        let mut onboarding_screen = OnboardingScreen {
            request_frame: FrameRequester::test_dummy(),
            steps: vec![Step::TrustDirectory(TrustDirectoryWidget {
                restricted: false,
                existing_task: false,
                cancel: super::super::trust_directory::TrustCancelAction::Quit,
                cwd: PathBuf::from("/workspace/project"),
                trust_target: PathBuf::from("/workspace/project"),
                show_windows_create_sandbox_hint: false,
                should_quit: false,
                selection: Some(TrustDirectorySelection::Trust),
                highlighted: TrustDirectorySelection::Trust,
                error: None,
            })],
            remote_trust_key: None,
            is_done: false,
            should_exit: false,
        };

        let persisted =
            persist_selected_trust(&mut onboarding_screen, /*request_handle*/ None).await;

        assert!(!persisted);
        let Step::TrustDirectory(widget) = &onboarding_screen.steps[0] else {
            panic!("trust step should remain present");
        };
        assert_eq!(widget.selection, None);
        assert_eq!(widget.get_step_state(), super::StepState::InProgress);
        assert!(
            widget
                .error
                .as_deref()
                .is_some_and(|error| error.contains("app server unavailable"))
        );
    }
}
